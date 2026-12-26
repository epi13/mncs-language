//! Independent bounded execution of the validated SSA artifact.
//!
//! This is a reference evaluator for the experimental SSA subset, not a
//! backend.  It interprets SSA values, block parameters, instructions, and
//! terminators directly.  Agreement with body execution is bounded evidence
//! about the declared corpus and is not compiler correctness.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::execution::{
    compare_floats, compare_integers, evaluate_float, evaluate_integer, execution_value_summary,
    integer_operator_supported, ExecutionEffectEvent,
};
use crate::identity::{function_id, program_id};
use crate::{
    execute_with_policy, BodyType, EvidenceReceipt, EvidenceReceiptOutcome, ExecutionCorpus,
    ExecutionFailure, ExecutionResult, ExecutionStatus, ExecutionSubject, ExecutionValue,
    HostGrant, IntegerType, Program, SemanticId, SsaBlock, SsaFunction, SsaInstruction,
    SsaInstructionKind, SsaModule, SsaTerminator, MAX_EXECUTION_BUDGET,
};

pub const SSA_EXECUTION_RESULT_SCHEMA_VERSION: &str = "0.1";
pub const LOWERING_EXECUTION_COMPARISON_SCHEMA_VERSION: &str = "0.1";
const MAX_SSA_TRACE_ENTRIES: usize = 256;

type BlockIndex = HashMap<SemanticId, usize>;

/// Per-frame value storage. The immutable identity-to-slot map is prepared
/// once per SSA function; frames then store only values in a dense vector.
/// This keeps the language's identity-keyed semantics while avoiding a
/// fresh owned `SemanticId` allocation for every SSA output.
struct ValueMap<'a> {
    slots: &'a HashMap<SemanticId, usize>,
    values: Vec<Option<ExecutionValue>>,
    /// True when an input passed dynamic normalization or an output came
    /// from a successfully executed instruction in the validated SSA module.
    validated_values: Vec<bool>,
    overflow: HashMap<SemanticId, ExecutionValue>,
    current_output: Option<(*const SemanticId, usize)>,
}

impl<'a> ValueMap<'a> {
    fn new(slots: &'a HashMap<SemanticId, usize>) -> Self {
        Self {
            slots,
            values: (0..slots.len()).map(|_| None).collect(),
            validated_values: vec![false; slots.len()],
            overflow: HashMap::new(),
            current_output: None,
        }
    }

    #[inline(always)]
    fn set_instruction(&mut self, instruction: &SsaInstruction, output_slots: &[usize]) {
        self.current_output = instruction.outputs.first().and_then(|output| {
            output_slots
                .first()
                .map(|slot| (&output.identity as *const SemanticId, *slot))
        });
    }

    fn get(&self, key: &SemanticId) -> Option<&ExecutionValue> {
        self.slots
            .get(key)
            .and_then(|slot| self.values.get(*slot).and_then(Option::as_ref))
            .or_else(|| self.overflow.get(key))
    }

    #[inline(always)]
    fn get_slot(&self, slot: usize) -> Option<&ExecutionValue> {
        self.values.get(slot).and_then(Option::as_ref)
    }

    fn validated_slot(&self, slot: usize) -> bool {
        self.validated_values.get(slot).copied().unwrap_or(false)
    }

    fn validated(&self, key: &SemanticId) -> bool {
        self.slots
            .get(key)
            .is_some_and(|slot| self.validated_slot(*slot))
    }

    /// Carry the validated SSA type contract through successful instructions.
    fn mark_outputs_validated(&mut self, output_slots: &[usize]) {
        for slot in output_slots {
            if self.values.get(*slot).is_some_and(Option::is_some) {
                if let Some(validated) = self.validated_values.get_mut(*slot) {
                    *validated = true;
                }
            }
        }
    }

    fn insert_ref(&mut self, key: &SemanticId, value: ExecutionValue) {
        self.insert_ref_with_validation(key, value, false);
    }

    fn insert_ref_with_validation(
        &mut self,
        key: &SemanticId,
        value: ExecutionValue,
        validated: bool,
    ) {
        let key_pointer = key as *const SemanticId;
        if let Some((candidate, slot)) = self.current_output {
            if candidate == key_pointer {
                if let Some(cell) = self.values.get_mut(slot) {
                    *cell = Some(value);
                    if let Some(state) = self.validated_values.get_mut(slot) {
                        *state = validated;
                    }
                    return;
                }
            }
        }
        if let Some(slot) = self.slots.get(key).copied() {
            if let Some(cell) = self.values.get_mut(slot) {
                *cell = Some(value);
                if let Some(state) = self.validated_values.get_mut(slot) {
                    *state = validated;
                }
                return;
            }
        }
        self.overflow.insert(key.clone(), value);
    }

    fn remove(&mut self, key: &SemanticId) -> Option<ExecutionValue> {
        if let Some(slot) = self.slots.get(key).copied() {
            if let Some(cell) = self.values.get_mut(slot) {
                let removed = cell.take();
                if let Some(state) = self.validated_values.get_mut(slot) {
                    *state = false;
                }
                return removed;
            }
        }
        self.overflow.remove(key)
    }
}

impl<'a> crate::execution::SsaValueLookup for ValueMap<'a> {
    fn ssa_value(&self, key: &SemanticId) -> Option<&ExecutionValue> {
        self.get(key)
    }
}

impl<'a> crate::fs_resource::ExecutionValueLookup<SemanticId> for ValueMap<'a> {
    fn execution_value(&self, key: &SemanticId) -> Option<&ExecutionValue> {
        self.get(key)
    }
}

fn runtime_profile_stage(stage: &str, started: Instant) {
    if std::env::var_os("MNCS_RUNTIME_PROFILE").is_some() {
        eprintln!(
            "mncs-ssa-profile phase={} elapsed_ns={}",
            stage,
            started.elapsed().as_nanos()
        );
    }
}

const SSA_RUNTIME_PROFILE_PROGRESS_INTERVAL_STEPS: u64 = 250_000;

/// Optional bounded telemetry for one top-level SSA request. It is disabled
/// unless `MNCS_RUNTIME_PROFILE` is present, so normal execution does not
/// pay for timers or logging. The counters are generic executor evidence,
/// not semantic inputs and never affect a result.
#[derive(Debug, Serialize)]
struct RuntimeProfile {
    #[serde(skip)]
    enabled: bool,
    /// Diagnostic A/B switch; normal execution enables the validated-input
    /// fast path, while `MNCS_SSA_REUSE_VALIDATED_INPUTS=0` retains the
    /// previous per-call validation behavior for matched measurements.
    reuse_validated_inputs: bool,
    #[serde(skip)]
    started: Instant,
    #[serde(skip)]
    last_progress_steps: u64,
    execution_frames: u64,
    instructions: u64,
    scalar_arithmetic_instructions: u64,
    arithmetic_ns: u128,
    scalar_operator_ns: u128,
    instruction_dispatch_ns: u128,
    instruction_kind_ns: BTreeMap<String, u128>,
    non_call_instruction_ns: u128,
    frame_setup_ns: u128,
    frame_inputs: BTreeMap<String, FrameInputProfile>,
    nested_calls: u64,
    nested_call_setup_ns: u128,
    nested_call_execution_ns: u128,
    nested_call_merge_ns: u128,
    target_resolution_ns: u128,
    sequence_replace_count: u64,
    sequence_replace_elements_cloned: u64,
    sequence_replace_bytes_cloned: u64,
    sequence_replace_ns: u128,
    sequence_copy_count: u64,
    sequence_copy_elements_cloned: u64,
    sequence_copy_bytes_cloned: u64,
    sequence_copy_ns: u128,
    trace_entries: u64,
    trace_ns: u128,
}

#[derive(Debug, Default, Serialize)]
struct FrameInputProfile {
    frames: u64,
    arguments: u64,
    reused_validated_arguments: u64,
    value_slots: u64,
    value_map_init_ns: u128,
    validation_ns: u128,
    normalization_ns: u128,
}

#[derive(Debug, Default)]
struct FrameInputSample {
    arguments: usize,
    reused_validated_arguments: usize,
    value_slots: usize,
    value_map_init_ns: u128,
    validation_ns: u128,
    normalization_ns: u128,
}

impl RuntimeProfile {
    fn new() -> Self {
        Self {
            enabled: std::env::var_os("MNCS_RUNTIME_PROFILE").is_some(),
            reuse_validated_inputs: std::env::var("MNCS_SSA_REUSE_VALIDATED_INPUTS")
                .map_or(true, |value| value != "0"),
            started: Instant::now(),
            last_progress_steps: 0,
            execution_frames: 0,
            instructions: 0,
            scalar_arithmetic_instructions: 0,
            arithmetic_ns: 0,
            scalar_operator_ns: 0,
            instruction_dispatch_ns: 0,
            instruction_kind_ns: BTreeMap::new(),
            non_call_instruction_ns: 0,
            frame_setup_ns: 0,
            frame_inputs: BTreeMap::new(),
            nested_calls: 0,
            nested_call_setup_ns: 0,
            nested_call_execution_ns: 0,
            nested_call_merge_ns: 0,
            target_resolution_ns: 0,
            sequence_replace_count: 0,
            sequence_replace_elements_cloned: 0,
            sequence_replace_bytes_cloned: 0,
            sequence_replace_ns: 0,
            sequence_copy_count: 0,
            sequence_copy_elements_cloned: 0,
            sequence_copy_bytes_cloned: 0,
            sequence_copy_ns: 0,
            trace_entries: 0,
            trace_ns: 0,
        }
    }

    #[inline]
    fn mark(&self) -> Option<Instant> {
        self.enabled.then(Instant::now)
    }

    #[inline]
    fn add_elapsed(target: &mut u128, started: Option<Instant>) {
        if let Some(started) = started {
            *target += started.elapsed().as_nanos();
        }
    }

    fn record_instruction(&mut self, kind: &SsaInstructionKind) {
        if !self.enabled {
            return;
        }
        self.instructions += 1;
        // This map is diagnostic-only and is populated only when profiling
        // is explicitly enabled. It separates generic dispatch families
        // without putting a tag or timer in the normal executor path.
        if matches!(
            kind,
            SsaInstructionKind::Integer { .. }
                | SsaInstructionKind::IntegerCompare { .. }
                | SsaInstructionKind::Float { .. }
                | SsaInstructionKind::FloatCompare { .. }
                | SsaInstructionKind::FloatIntrinsic { .. }
                | SsaInstructionKind::BooleanOp { .. }
                | SsaInstructionKind::BooleanCompare { .. }
                | SsaInstructionKind::BooleanNot
                | SsaInstructionKind::ByteBitwise { .. }
                | SsaInstructionKind::ByteShift { .. }
                | SsaInstructionKind::ByteCompare { .. }
                | SsaInstructionKind::ByteSequenceCompare { .. }
                | SsaInstructionKind::VectorBinary { .. }
                | SsaInstructionKind::VectorCompare { .. }
                | SsaInstructionKind::VectorReduce { .. }
                | SsaInstructionKind::MaskBinary { .. }
                | SsaInstructionKind::MaskNot { .. }
                | SsaInstructionKind::MaskReduce { .. }
                | SsaInstructionKind::Convert { .. }
        ) {
            self.scalar_arithmetic_instructions += 1;
        }
    }

    #[inline]
    fn progress_due(&mut self, request_steps: u64) -> bool {
        if request_steps.saturating_sub(self.last_progress_steps)
            < SSA_RUNTIME_PROFILE_PROGRESS_INTERVAL_STEPS
        {
            return false;
        }
        self.last_progress_steps = request_steps;
        true
    }

    #[inline]
    fn progress(
        &mut self,
        frame_target: FrameTarget<'_>,
        function: &SsaFunction,
        block: &SsaBlock,
        call_depth: u64,
        request_steps: u64,
        step_budget: u64,
    ) {
        if !self.enabled || !self.progress_due(request_steps) {
            return;
        }
        eprintln!(
            "mncs-ssa-runtime-progress {}",
            serde_json::json!({
                "schema_version": "mncs.language.ssa-runtime-progress/1",
                "pid": std::process::id(),
                "step_scope": "top_level_request",
                "steps": request_steps,
                "step_budget": step_budget,
                "progress_interval_steps": SSA_RUNTIME_PROFILE_PROGRESS_INTERVAL_STEPS,
                "elapsed_ns": self.started.elapsed().as_nanos(),
                "execution_frames": self.execution_frames,
                "instructions": self.instructions,
                "module": frame_target.module,
                "function": frame_target.function,
                "function_identity": function.identity.0.as_str(),
                "block_identity": block.identity.0.as_str(),
                "call_depth": call_depth,
            })
        );
    }

    fn record_dispatch(&mut self, kind: &SsaInstructionKind, started: Option<Instant>) {
        if !self.enabled {
            return;
        }
        if let Some(started) = started {
            *self
                .instruction_kind_ns
                .entry(instruction_kind_name(kind).to_owned())
                .or_default() += started.elapsed().as_nanos();
        }
    }

    fn record_trace(&mut self, before: usize, after: usize, started: Option<Instant>) {
        if !self.enabled {
            return;
        }
        self.trace_entries += (after.saturating_sub(before)) as u64;
        Self::add_elapsed(&mut self.trace_ns, started);
    }

    fn record_sequence_replace(
        &mut self,
        elements_cloned: usize,
        bytes_cloned: usize,
        started: Option<Instant>,
    ) {
        if !self.enabled {
            return;
        }
        self.sequence_replace_count += 1;
        self.sequence_replace_elements_cloned += elements_cloned as u64;
        self.sequence_replace_bytes_cloned += bytes_cloned as u64;
        Self::add_elapsed(&mut self.sequence_replace_ns, started);
    }

    fn record_sequence_copy(
        &mut self,
        elements_cloned: usize,
        bytes_cloned: usize,
        started: Option<Instant>,
    ) {
        if !self.enabled {
            return;
        }
        self.sequence_copy_count += 1;
        self.sequence_copy_elements_cloned += elements_cloned as u64;
        self.sequence_copy_bytes_cloned += bytes_cloned as u64;
        Self::add_elapsed(&mut self.sequence_copy_ns, started);
    }

    fn record_frame_inputs(&mut self, target: FrameTarget<'_>, sample: FrameInputSample) {
        if !self.enabled {
            return;
        }
        let key = format!("{}::{}", target.module, target.function);
        let entry = self.frame_inputs.entry(key).or_default();
        entry.frames += 1;
        entry.arguments += sample.arguments as u64;
        entry.reused_validated_arguments += sample.reused_validated_arguments as u64;
        entry.value_slots += sample.value_slots as u64;
        entry.value_map_init_ns += sample.value_map_init_ns;
        entry.validation_ns += sample.validation_ns;
        entry.normalization_ns += sample.normalization_ns;
    }

    fn emit(&self, result: &SsaExecutionResult) {
        if !self.enabled {
            return;
        }
        let mut profile = serde_json::to_value(self).unwrap_or_default();
        if let Some(object) = profile.as_object_mut() {
            object.insert(
                "total_ns".to_owned(),
                serde_json::json!(self.started.elapsed().as_nanos()),
            );
            object.insert("steps".to_owned(), serde_json::json!(result.steps));
            object.insert(
                "status".to_owned(),
                serde_json::json!(format!("{:?}", result.status)),
            );
        }
        eprintln!("mncs-runtime-profile {}", profile);
    }
}

fn instruction_kind_name(kind: &SsaInstructionKind) -> &'static str {
    match kind {
        SsaInstructionKind::Constant { .. } => "constant",
        SsaInstructionKind::Integer { .. } => "integer",
        SsaInstructionKind::IntegerCompare { .. } => "integer_compare",
        SsaInstructionKind::FloatConstant { .. } => "float_constant",
        SsaInstructionKind::Float { .. } => "float",
        SsaInstructionKind::FloatCompare { .. } => "float_compare",
        SsaInstructionKind::FloatIntrinsic { .. } => "float_intrinsic",
        SsaInstructionKind::BooleanOp { .. } => "boolean_op",
        SsaInstructionKind::BooleanCompare { .. } => "boolean_compare",
        SsaInstructionKind::BooleanNot => "boolean_not",
        SsaInstructionKind::ByteBitwise { .. } => "byte_bitwise",
        SsaInstructionKind::ByteShift { .. } => "byte_shift",
        SsaInstructionKind::ByteCompare { .. } => "byte_compare",
        SsaInstructionKind::ByteSequenceCompare { .. } => "byte_sequence_compare",
        SsaInstructionKind::Select { .. } => "select",
        SsaInstructionKind::SequenceReplace { .. } => "sequence_replace",
        SsaInstructionKind::BoundCheck { .. } => "bound_check",
        SsaInstructionKind::SequenceCopy { .. } => "sequence_copy",
        SsaInstructionKind::VectorConstruct { .. } => "vector_construct",
        SsaInstructionKind::VectorSplat { .. } => "vector_splat",
        SsaInstructionKind::VectorExtract { .. } => "vector_extract",
        SsaInstructionKind::VectorReplace { .. } => "vector_replace",
        SsaInstructionKind::VectorBinary { .. } => "vector_binary",
        SsaInstructionKind::VectorCompare { .. } => "vector_compare",
        SsaInstructionKind::MaskBinary { .. } => "mask_binary",
        SsaInstructionKind::MaskNot { .. } => "mask_not",
        SsaInstructionKind::MaskReduce { .. } => "mask_reduce",
        SsaInstructionKind::VectorReduce { .. } => "vector_reduce",
        SsaInstructionKind::Convert { .. } => "convert",
        SsaInstructionKind::SequenceConstruct { .. } => "sequence_construct",
        SsaInstructionKind::SequenceProject { .. } => "sequence_project",
        SsaInstructionKind::SequenceLength { .. } => "sequence_length",
        SsaInstructionKind::ViewConstruct { .. } => "view_construct",
        SsaInstructionKind::ViewNarrow { .. } => "view_narrow",
        SsaInstructionKind::FiniteConstruct { .. } => "finite_construct",
        SsaInstructionKind::FinitePayloadProject { .. } => "finite_payload_project",
        SsaInstructionKind::FiniteIsVariant { .. } => "finite_is_variant",
        SsaInstructionKind::RecordConstruct { .. } => "record_construct",
        SsaInstructionKind::RecordProject { .. } => "record_project",
        SsaInstructionKind::Call { .. } => "call",
        SsaInstructionKind::Effect => "effect",
        SsaInstructionKind::HostCall { .. } => "host_call",
        SsaInstructionKind::RuntimeCheck { .. } => "runtime_check",
    }
}

/// Immutable execution preparation shared by every frame in a retained
/// session.  The identity maps are derived from the validated program/SSA
/// pair and are never used as an authority: the artifact identity and the
/// request checks remain the authority at the public boundary.
struct PreparedSsaProgram {
    functions: Vec<PreparedSsaFunction>,
    function_indices: HashMap<SemanticId, usize>,
}

struct PreparedSsaFunction {
    module_index: usize,
    input_types: Vec<BodyType>,
    value_types: HashMap<SemanticId, BodyType>,
    value_slots: HashMap<SemanticId, usize>,
    blocks: Vec<PreparedSsaBlock>,
    block_indices: BlockIndex,
}

struct PreparedSsaBlock {
    instructions: Vec<PreparedSsaInstruction>,
}

struct PreparedSsaInstruction {
    input_slots: Vec<usize>,
    output_slots: Vec<usize>,
    call_target: Option<PreparedCallTarget>,
}

#[derive(Clone, Copy)]
struct PreparedCallTarget {
    prepared_index: usize,
    program_index: Option<usize>,
    arguments_type_match: bool,
}

/// A value forwarded across an internal call. `validated` is set only after
/// a public request value passed the full dynamic check, or when that proof
/// is forwarded through a statically type-matched call/block parameter.
struct ForwardedSsaArgument {
    value: ExecutionValue,
    validated: bool,
}

struct SsaInputSpec<'a> {
    function: &'a SsaFunction,
    input_types: &'a [BodyType],
    value_slots: &'a HashMap<SemanticId, usize>,
}

#[derive(Clone, Copy)]
struct FrameTarget<'a> {
    module: &'a str,
    function: &'a str,
}

impl PreparedSsaProgram {
    fn new(program: &Program, module: &SsaModule) -> Self {
        let program_indices = program
            .functions
            .iter()
            .enumerate()
            .map(|(index, function)| {
                (
                    function_id(function.identity_namespace(&program.module), &function.name),
                    index,
                )
            })
            .collect::<HashMap<_, _>>();
        let functions = module
            .functions
            .iter()
            .enumerate()
            .map(|(module_index, function)| {
                let input_types = function
                    .inputs
                    .iter()
                    .map(|input| ssa_input_type(program, &input.ty))
                    .collect::<Vec<_>>();
                let mut value_types = HashMap::new();
                for (input, ty) in function.inputs.iter().zip(&input_types) {
                    value_types.insert(input.identity.clone(), ty.clone());
                }
                for block in &function.blocks {
                    for parameter in &block.parameters {
                        value_types.insert(
                            parameter.identity.clone(),
                            ssa_input_type(program, &parameter.ty),
                        );
                    }
                    for instruction in &block.instructions {
                        for output in &instruction.outputs {
                            value_types.insert(
                                output.identity.clone(),
                                ssa_input_type(program, &output.ty),
                            );
                        }
                    }
                }
                let block_indices = function
                    .blocks
                    .iter()
                    .enumerate()
                    .map(|(index, block)| (block.identity.clone(), index))
                    .collect::<HashMap<_, _>>();
                let value_slots = value_types
                    .keys()
                    .enumerate()
                    .map(|(slot, identity)| (identity.clone(), slot))
                    .collect::<HashMap<_, _>>();
                let blocks = function
                    .blocks
                    .iter()
                    .map(|block| PreparedSsaBlock {
                        instructions: block
                            .instructions
                            .iter()
                            .map(|instruction| PreparedSsaInstruction {
                                input_slots: instruction
                                    .inputs
                                    .iter()
                                    .map(|identity| {
                                        value_slots.get(identity).copied().unwrap_or(usize::MAX)
                                    })
                                    .collect(),
                                output_slots: instruction
                                    .outputs
                                    .iter()
                                    .map(|output| {
                                        value_slots
                                            .get(&output.identity)
                                            .copied()
                                            .unwrap_or(usize::MAX)
                                    })
                                    .collect(),
                                call_target: match &instruction.kind {
                                    SsaInstructionKind::Call { function, .. } => module
                                        .functions
                                        .iter()
                                        .position(|candidate| {
                                            candidate.semantic_identity == *function
                                        })
                                        .map(|prepared_index| {
                                            let callee = &module.functions[prepared_index];
                                            let arguments_type_match = instruction.inputs.len()
                                                == callee.inputs.len()
                                                && instruction
                                                    .inputs
                                                    .iter()
                                                    .zip(&callee.inputs)
                                                    .all(|(argument, input)| {
                                                        value_types.get(argument).is_some_and(
                                                            |argument_type| {
                                                                argument_type
                                                                    == &ssa_input_type(
                                                                        program, &input.ty,
                                                                    )
                                                            },
                                                        )
                                                    });
                                            PreparedCallTarget {
                                                prepared_index,
                                                program_index: program_indices
                                                    .get(function)
                                                    .copied(),
                                                arguments_type_match,
                                            }
                                        }),
                                    _ => None,
                                },
                            })
                            .collect(),
                    })
                    .collect();
                PreparedSsaFunction {
                    module_index,
                    input_types,
                    value_types,
                    value_slots,
                    blocks,
                    block_indices,
                }
            })
            .collect::<Vec<_>>();
        let function_indices = module
            .functions
            .iter()
            .enumerate()
            .map(|(index, function)| (function.semantic_identity.clone(), index))
            .collect::<HashMap<_, _>>();
        Self {
            functions,
            function_indices,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SsaExecutionTraceEntry {
    pub step: u64,
    pub block: SemanticId,
    pub semantic_identity: Option<SemanticId>,
    pub hir_identities: Vec<SemanticId>,
    pub ssa_identity: Option<SemanticId>,
    pub event: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SsaExecutionResult {
    pub schema_version: String,
    pub status: ExecutionStatus,
    pub target: crate::ExecutionTarget,
    pub semantic_program_identity: Option<SemanticId>,
    pub semantic_function_identity: Option<SemanticId>,
    pub ssa_module_identity: Option<SemanticId>,
    pub ssa_module_fingerprint: Option<String>,
    pub hir_fingerprint: Option<String>,
    pub returned: Vec<ExecutionValue>,
    pub steps: u64,
    pub failure: Option<ExecutionFailure>,
    pub trace: Vec<SsaExecutionTraceEntry>,
    pub trace_truncated: bool,
    pub effects: Vec<ExecutionEffectEvent>,
}

impl SsaExecutionResult {
    fn empty(request: &crate::ExecutionRequest) -> Self {
        Self {
            schema_version: SSA_EXECUTION_RESULT_SCHEMA_VERSION.to_owned(),
            status: ExecutionStatus::InvalidRequest,
            target: request.target.clone(),
            semantic_program_identity: None,
            semantic_function_identity: None,
            ssa_module_identity: None,
            ssa_module_fingerprint: None,
            hir_fingerprint: None,
            returned: Vec::new(),
            steps: 0,
            failure: None,
            trace: Vec::new(),
            trace_truncated: false,
            effects: Vec::new(),
        }
    }

    fn invalid(request: &crate::ExecutionRequest, reason: impl Into<String>) -> Self {
        let mut result = Self::empty(request);
        result.failure = Some(ExecutionFailure {
            identity: None,
            reason: reason.into(),
        });
        result
    }

    fn fail(
        &mut self,
        status: ExecutionStatus,
        identity: Option<SemanticId>,
        reason: impl Into<String>,
    ) {
        self.status = status;
        self.failure = Some(ExecutionFailure {
            identity,
            reason: reason.into(),
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoweringExecutionStatus {
    ConsistentOverCorpus,
    MismatchDetected,
    Unsupported,
    InvalidInput,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoweringDivergenceContext {
    pub last_matching_semantic_identity: Option<SemanticId>,
    pub first_body_event: Option<String>,
    pub first_ssa_event: Option<String>,
    pub related_hir_identities: Vec<SemanticId>,
    pub related_ssa_identities: Vec<SemanticId>,
    pub uncertainty: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoweringExecutionMismatch {
    pub case_id: String,
    pub body: ExecutionResult,
    pub ssa: SsaExecutionResult,
    pub divergence: LoweringDivergenceContext,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoweringExecutionComparison {
    pub schema_version: String,
    pub status: LoweringExecutionStatus,
    pub epistemic_note: String,
    pub corpus_name: String,
    pub corpus_size: usize,
    pub matching_cases: usize,
    pub mismatching_cases: usize,
    pub mismatches_truncated: bool,
    pub program_identity: Option<SemanticId>,
    pub program_fingerprint: Option<String>,
    pub function_identity: Option<SemanticId>,
    pub ssa_module_identity: Option<SemanticId>,
    pub ssa_module_fingerprint: Option<String>,
    pub hir_fingerprint: Option<String>,
    pub body: ExecutionSubject,
    pub ssa: ExecutionSubject,
    pub mismatches: Vec<LoweringExecutionMismatch>,
}

/// Resolve the executable identity triple once per entry and hand it back
/// owned so each frame can re-share references with its nested calls.
///
/// Every fresh entry point arrives with `cached_identity == None`, and the
/// triple costs a full SSA-module serialization plus two hashes to build.
/// Threading the raw parameter through unchanged meant every nested MNCS
/// function call rebuilt it inside `module.fingerprint()` — quadratic
/// validation blowup (full canonical JSON + SHA-256 per call) that made
/// record-heavy observers with tens of thousands of calls unexecutable.
/// Callers keep a `None` result honest: identity stays unknown rather than
/// re-derived per call.
fn resolve_execution_cache(
    program: &Program,
    module: &SsaModule,
    cached_identity: Option<(&SemanticId, &String, &String)>,
) -> Option<(SemanticId, String, String)> {
    if let Some((identity, program_fingerprint, fingerprint)) = cached_identity {
        return Some((
            identity.clone(),
            program_fingerprint.clone(),
            fingerprint.clone(),
        ));
    }
    let fingerprint = module.fingerprint().ok()?;
    Some((
        program_id(&program.module),
        program.content_fingerprint().ok().unwrap_or_default(),
        fingerprint,
    ))
}

/// Lower the validated program once and independently interpret the resulting
/// SSA artifact for one request.
pub fn execute_ssa(program: &Program, request: &crate::ExecutionRequest) -> SsaExecutionResult {
    let module = match program.lower_to_ssa() {
        Ok(module) => module,
        Err(error) => return SsaExecutionResult::invalid(request, error.to_string()),
    };
    execute_ssa_module(program, &module, request)
}

/// Interpret an already materialized SSA artifact.  This entry point is kept
/// public so callers can test a mutated/loaded SSA artifact without silently
/// reconstructing the body representation.
pub fn execute_ssa_module(
    program: &Program,
    module: &SsaModule,
    request: &crate::ExecutionRequest,
) -> SsaExecutionResult {
    let mut profile = RuntimeProfile::new();
    let result = execute_ssa_module_with_validation(
        program,
        module,
        request,
        true,
        None,
        None,
        None,
        None,
        0,
        None,
        None,
        MAX_SSA_TRACE_ENTRIES,
        &mut profile,
    );
    profile.emit(&result);
    result
}

/// Interpret an SSA module after its immutable program/module validation has
/// already been performed by a trusted artifact boundary. Request-specific
/// checks still run for every call. This is used by bounded stateful backend
/// sessions to avoid validating the same deserialized artifact on every
/// transition without making the public one-shot API less strict.
pub fn execute_ssa_module_prevalidated(
    program: &Program,
    module: &SsaModule,
    request: &crate::ExecutionRequest,
) -> SsaExecutionResult {
    let mut profile = RuntimeProfile::new();
    let result = execute_ssa_module_with_validation(
        program,
        module,
        request,
        false,
        None,
        None,
        None,
        None,
        0,
        None,
        None,
        MAX_SSA_TRACE_ENTRIES,
        &mut profile,
    );
    profile.emit(&result);
    result
}

/// Reusable immutable execution preparation for a bounded stateful session.
/// The program and SSA validation, plus each function's block index, are
/// performed once; request schema, target, argument, and step-budget checks
/// continue to run at every transition.
pub struct SsaExecutionSession {
    /// The validated executable material is owned by the session. Keeping the
    /// pair together makes it impossible for a caller to supply a different
    /// program or SSA module after the receipt and block indexes were built.
    program: Arc<Program>,
    module: Arc<SsaModule>,
    prepared: PreparedSsaProgram,
    program_identity: SemanticId,
    program_fingerprint: String,
    module_fingerprint: String,
    validation_receipt: EvidenceReceipt,
    process_runtime: crate::process_runtime::ProcessRuntime,
}

impl SsaExecutionSession {
    pub fn new(program: &Program, module: &SsaModule) -> Result<Self, String> {
        Self::from_shared(Arc::new(program.clone()), Arc::new(module.clone()))
    }

    /// Construct a session from already-owned immutable artifact material.
    /// This is used by decoded backend payloads so the payload and session
    /// share one allocation for the validated pair.
    pub fn from_shared(program: Arc<Program>, module: Arc<SsaModule>) -> Result<Self, String> {
        // Legacy (0.4) modules normalize deterministically on the owned
        // clone: structural spellings become typed, unresolvable nominals
        // stay `Named` for validation to reject explicitly. Anything else
        // fails closed here, never by guessing.
        let module: Arc<SsaModule> = if module.schema_version == crate::SSA_SCHEMA_VERSION_PRE_TYPED
        {
            let mut owned = (*module).clone();
            owned.normalize_legacy_types();
            Arc::new(owned)
        } else {
            module
        };
        if !matches!(
            module.schema_version.as_str(),
            crate::SSA_SCHEMA_VERSION | crate::SSA_SCHEMA_VERSION_PRE_FINITE_TYPES
        ) {
            return Err("unsupported SSA schema version".to_owned());
        }
        let program_identity = program_id(&program.module);
        if module.semantic_identity != program_identity {
            return Err("SSA semantic program identity does not match program".to_owned());
        }
        let identity_started = Instant::now();
        let identity_valid = module.identity_is_valid();
        runtime_profile_stage("module_identity", identity_started);
        if !identity_valid {
            return Err("SSA module identity does not match semantic/HIR identity".to_owned());
        }
        let program_validation_started = Instant::now();
        let program_valid = program.validate().valid;
        runtime_profile_stage("program_validation", program_validation_started);
        if !program_valid {
            return Err("program validation failed".to_owned());
        }
        let module_validation_started = Instant::now();
        let module_valid = module.validate().valid;
        runtime_profile_stage("module_validation", module_validation_started);
        if !module_valid {
            return Err("SSA validation failed".to_owned());
        }
        let program_fingerprint_started = Instant::now();
        let program_fingerprint = program
            .content_fingerprint()
            .map_err(|error| format!("program fingerprint failed: {error}"))?;
        runtime_profile_stage("program_fingerprint", program_fingerprint_started);
        let module_fingerprint_started = Instant::now();
        let module_fingerprint = module
            .fingerprint()
            .map_err(|error| format!("SSA fingerprint failed: {error}"))?;
        runtime_profile_stage("module_fingerprint", module_fingerprint_started);
        let prepared_started = Instant::now();
        let prepared = PreparedSsaProgram::new(&program, &module);
        runtime_profile_stage("prepared_indexes", prepared_started);
        let validation_receipt = EvidenceReceipt::new(
            "SSA artifact validates against semantic program",
            module.identity.clone(),
            SemanticId("mncs:validator:ssa-execution-session:0.1".to_owned()),
            BTreeMap::from([
                ("ssa_schema".to_owned(), module.schema_version.clone()),
                (
                    "execution_contract".to_owned(),
                    SSA_EXECUTION_RESULT_SCHEMA_VERSION.to_owned(),
                ),
            ]),
            BTreeMap::from([
                (program_identity.clone(), program_fingerprint.clone()),
                (module.identity.clone(), module_fingerprint.clone()),
            ]),
            Vec::new(),
            EvidenceReceiptOutcome::Pass,
            vec![
                "semantic program identity changes".to_owned(),
                "SSA identity or content changes".to_owned(),
                "validator or execution contract changes".to_owned(),
            ],
        );
        Ok(Self {
            program,
            module,
            prepared,
            program_identity,
            program_fingerprint,
            module_fingerprint,
            validation_receipt,
            process_runtime: crate::process_runtime::ProcessRuntime::new(),
        })
    }

    pub fn validation_receipt(&self) -> &EvidenceReceipt {
        &self.validation_receipt
    }

    /// Execute only the exact immutable program/SSA pair validated by this
    /// session. Request-specific validation still runs for every transition.
    pub fn execute(&self, request: &crate::ExecutionRequest) -> SsaExecutionResult {
        let mut profile = RuntimeProfile::new();
        let result = execute_ssa_module_with_validation(
            &self.program,
            &self.module,
            request,
            false,
            Some(&self.prepared),
            None,
            Some((
                &self.program_identity,
                &self.program_fingerprint,
                &self.module_fingerprint,
            )),
            None,
            0,
            None,
            Some(&self.process_runtime),
            MAX_SSA_TRACE_ENTRIES,
            &mut profile,
        );
        profile.emit(&result);
        result
    }

    /// Execute with a host-supplied generic provider registry. Provider
    /// admission remains outside the SSA model; the registry is only made
    /// available to the explicit `provider_call` operation.
    pub fn execute_with_provider(
        &self,
        request: &crate::ExecutionRequest,
        provider_runtime: &dyn crate::ProviderRuntime,
    ) -> SsaExecutionResult {
        let mut profile = RuntimeProfile::new();
        let result = execute_ssa_module_with_validation(
            &self.program,
            &self.module,
            request,
            false,
            Some(&self.prepared),
            None,
            Some((
                &self.program_identity,
                &self.program_fingerprint,
                &self.module_fingerprint,
            )),
            None,
            0,
            Some(provider_runtime),
            Some(&self.process_runtime),
            MAX_SSA_TRACE_ENTRIES,
            &mut profile,
        );
        profile.emit(&result);
        result
    }

    /// Execute a stateful transition while transferring ownership of its
    /// logical arguments into the evaluator. This is equivalent to `execute`
    /// but avoids deep-cloning a large immutable checkpoint merely to validate
    /// and normalize it at the backend boundary.
    pub fn execute_owned(&self, request: crate::ExecutionRequest) -> SsaExecutionResult {
        let crate::ExecutionRequest {
            schema_version,
            target,
            arguments,
            type_arguments,
            step_budget,
            policy,
            host_grants,
            call_depth_budget,
        } = request;
        let request = crate::ExecutionRequest {
            schema_version,
            target,
            arguments: Vec::new(),
            type_arguments,
            step_budget,
            policy,
            host_grants,
            call_depth_budget,
        };
        let mut profile = RuntimeProfile::new();
        let result = execute_ssa_module_with_validation(
            &self.program,
            &self.module,
            &request,
            false,
            Some(&self.prepared),
            None,
            Some((
                &self.program_identity,
                &self.program_fingerprint,
                &self.module_fingerprint,
            )),
            Some(
                arguments
                    .into_iter()
                    .map(|value| ForwardedSsaArgument {
                        value,
                        validated: false,
                    })
                    .collect(),
            ),
            0,
            None,
            Some(&self.process_runtime),
            MAX_SSA_TRACE_ENTRIES,
            &mut profile,
        );
        profile.emit(&result);
        result
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_ssa_module_with_validation(
    program: &Program,
    module: &SsaModule,
    request: &crate::ExecutionRequest,
    validate_artifact: bool,
    prepared: Option<&PreparedSsaProgram>,
    direct_function: Option<&SemanticId>,
    cached_identity: Option<(&SemanticId, &String, &String)>,
    owned_arguments: Option<Vec<ForwardedSsaArgument>>,
    call_depth: u64,
    provider_runtime: Option<&dyn crate::ProviderRuntime>,
    process_runtime: Option<&crate::process_runtime::ProcessRuntime>,
    trace_limit: usize,
    profile: &mut RuntimeProfile,
) -> SsaExecutionResult {
    if request.schema_version != crate::EXECUTION_REQUEST_SCHEMA_VERSION {
        return SsaExecutionResult::invalid(
            request,
            format!(
                "unsupported execution request schema {:?}; expected {:?}",
                request.schema_version,
                crate::EXECUTION_REQUEST_SCHEMA_VERSION
            ),
        );
    }
    if validate_artifact
        && !matches!(
            module.schema_version.as_str(),
            crate::SSA_SCHEMA_VERSION | crate::SSA_SCHEMA_VERSION_PRE_FINITE_TYPES
        )
    {
        return SsaExecutionResult::invalid(request, "unsupported SSA schema version");
    }
    if validate_artifact && module.semantic_identity != program_id(&program.module) {
        return SsaExecutionResult::invalid(
            request,
            "SSA semantic program identity does not match program",
        );
    }
    if direct_function.is_none()
        && request.target.module != program.module
        && !program
            .functions
            .iter()
            .any(|function| function.home_module.as_deref() == Some(request.target.module.as_str()))
    {
        return SsaExecutionResult::invalid(
            request,
            "execution target module does not match program",
        );
    }
    if request.step_budget == 0 || request.step_budget > MAX_EXECUTION_BUDGET {
        return SsaExecutionResult::invalid(
            request,
            format!("step_budget must be between 1 and {MAX_EXECUTION_BUDGET}"),
        );
    }
    if request.call_depth_budget == Some(0) {
        return SsaExecutionResult::invalid(
            request,
            "call_depth_budget must be at least 1 when present",
        );
    }
    if request.call_depth_budget > Some(crate::MODEL_MAX_CALL_DEPTH) {
        return SsaExecutionResult::invalid(
            request,
            format!(
                "call_depth_budget must not exceed {}",
                crate::MODEL_MAX_CALL_DEPTH
            ),
        );
    }
    // RFC 0047 call-depth fuel, mirroring the body reference executor:
    // every nested module call consumes one unit of a budget defaulting
    // to the absolute model cap, so exhaustion is deterministic fuel
    // failure rather than unbounded host stacking.
    let depth_limit = request
        .call_depth_budget
        .unwrap_or(crate::MODEL_MAX_CALL_DEPTH);
    if call_depth > depth_limit {
        let mut exhausted = SsaExecutionResult::empty(request);
        exhausted.fail(
            ExecutionStatus::BudgetExhausted,
            None,
            format!("execution call depth {call_depth} exceeded budget {depth_limit}"),
        );
        return exhausted;
    }
    if validate_artifact {
        let validation = program.validate();
        if !validation.valid {
            return SsaExecutionResult::invalid(request, "program validation failed");
        }
        let module_validation = module.validate();
        if !module_validation.valid {
            return SsaExecutionResult::invalid(request, "SSA validation failed");
        }
    }
    let local_prepared;
    let prepared = if let Some(prepared) = prepared {
        prepared
    } else {
        local_prepared = PreparedSsaProgram::new(program, module);
        &local_prepared
    };
    let target_resolution_started = profile.mark();
    let semantic_function = if let Some(direct_function) = direct_function {
        direct_function.clone()
    } else {
        // P1-013: resolve a generic target through its explicit,
        // previously compiled specialization exactly like the body executor.
        // `NotFound` falls through to the historical SSA lookup so the
        // missing-entry message below stays byte-identical.
        let entry_name = match crate::resolve_generic_entry(
            program,
            &request.target.module,
            &request.target.function,
            &request.type_arguments,
        ) {
            Ok(crate::GenericEntryTarget::Concrete { function_name }) => function_name,
            Ok(crate::GenericEntryTarget::Specialization { function_name, .. }) => function_name,
            Err(crate::GenericEntryFailure::NotFound) => request.target.function.clone(),
            Err(failure) => {
                return SsaExecutionResult::invalid(
                    request,
                    crate::generic_entry_failure_reason(&failure),
                );
            }
        };
        // Resolve the target against its home module namespace when the target
        // names a linked declaration rather than a root-module function.
        let target_namespace = program
            .functions
            .iter()
            .find(|candidate| {
                candidate.name == entry_name
                    && candidate.identity_namespace(&program.module) == request.target.module
            })
            .map(|candidate| candidate.identity_namespace(&program.module).to_owned())
            .unwrap_or_else(|| program.module.clone());
        function_id(&target_namespace, &entry_name)
    };
    RuntimeProfile::add_elapsed(&mut profile.target_resolution_ns, target_resolution_started);
    let Some(prepared_index) = prepared.function_indices.get(&semantic_function).copied() else {
        return SsaExecutionResult::invalid(
            request,
            "execution target SSA function does not exist",
        );
    };
    let prepared_function = &prepared.functions[prepared_index];
    let function = &module.functions[prepared_function.module_index];
    // Re-share the resolved identity with nested calls (see
    // `resolve_execution_cache`): the raw parameter is `None` on every fresh
    // entry point, and passing it through unchanged would make every nested
    // MNCS call re-serialize and re-hash the whole SSA module.
    let owned_cache = cached_identity
        .is_none()
        .then(|| resolve_execution_cache(program, module, None))
        .flatten();
    let resolved_cache: Option<(&SemanticId, &String, &String)> = cached_identity.or_else(|| {
        owned_cache
            .as_ref()
            .map(|(identity, program_fingerprint, fingerprint)| {
                (identity, program_fingerprint, fingerprint)
            })
    });
    let (program_identity, module_fingerprint) = resolved_cache
        .map(
            |(program_identity, _program_fingerprint, module_fingerprint)| {
                (program_identity.clone(), Some(module_fingerprint.clone()))
            },
        )
        .unwrap_or_else(|| (program_id(&program.module), None));
    let mut result = SsaExecutionResult {
        schema_version: SSA_EXECUTION_RESULT_SCHEMA_VERSION.to_owned(),
        status: ExecutionStatus::InvalidRequest,
        target: request.target.clone(),
        semantic_program_identity: Some(program_identity),
        semantic_function_identity: Some(semantic_function),
        ssa_module_identity: Some(module.identity.clone()),
        ssa_module_fingerprint: module_fingerprint,
        hir_fingerprint: Some(module.hir_fingerprint.clone()),
        returned: Vec::new(),
        steps: 0,
        failure: None,
        trace: Vec::new(),
        trace_truncated: false,
        effects: Vec::new(),
    };
    let Some(returned) = execute_prepared_function(
        program,
        module,
        prepared,
        function,
        prepared_function,
        request,
        FrameTarget {
            module: &request.target.module,
            function: &request.target.function,
        },
        owned_arguments,
        &mut result,
        call_depth,
        trace_limit,
        provider_runtime,
        process_runtime,
        profile,
    ) else {
        return result;
    };
    result.returned = returned;
    result.status = ExecutionStatus::Returned;
    result
}

#[allow(clippy::too_many_arguments)]
fn execute_prepared_function(
    program: &Program,
    module: &SsaModule,
    prepared: &PreparedSsaProgram,
    function: &SsaFunction,
    prepared_function: &PreparedSsaFunction,
    request: &crate::ExecutionRequest,
    frame_target: FrameTarget<'_>,
    owned_arguments: Option<Vec<ForwardedSsaArgument>>,
    result: &mut SsaExecutionResult,
    call_depth: u64,
    trace_limit: usize,
    provider_runtime: Option<&dyn crate::ProviderRuntime>,
    process_runtime: Option<&crate::process_runtime::ProcessRuntime>,
    profile: &mut RuntimeProfile,
) -> Option<Vec<ExecutionValue>> {
    let depth_limit = request
        .call_depth_budget
        .unwrap_or(crate::MODEL_MAX_CALL_DEPTH);
    if call_depth > depth_limit {
        result.fail(
            ExecutionStatus::BudgetExhausted,
            None,
            format!("execution call depth {call_depth} exceeded budget {depth_limit}"),
        );
        return None;
    }
    if profile.enabled {
        profile.execution_frames += 1;
    }
    let frame_setup_started = profile.mark();
    let mut values = initialize_inputs(
        program,
        SsaInputSpec {
            function,
            input_types: &prepared_function.input_types,
            value_slots: &prepared_function.value_slots,
        },
        request,
        frame_target,
        result,
        owned_arguments,
        profile,
    )?;
    let value_types = &prepared_function.value_types;
    let block_indices = &prepared_function.block_indices;
    RuntimeProfile::add_elapsed(&mut profile.frame_setup_ns, frame_setup_started);
    let Some(entry) = function.blocks.first().map(|block| block.identity.clone()) else {
        result.fail(
            ExecutionStatus::InvalidRequest,
            None,
            "SSA function has no entry block",
        );
        return None;
    };
    let mut current = entry;
    loop {
        let Some(block_index) = block_indices.get(&current).copied() else {
            result.fail(
                ExecutionStatus::InvalidRequest,
                None,
                "SSA reached an unknown block",
            );
            return None;
        };
        let block = &function.blocks[block_index];
        let prepared_block = &prepared_function.blocks[block_index];
        let trace_started = profile.mark();
        let trace_before = result.trace.len();
        trace_block(result, block, "block_enter", trace_limit);
        profile.record_trace(trace_before, result.trace.len(), trace_started);
        for (instruction, prepared_instruction) in
            block.instructions.iter().zip(&prepared_block.instructions)
        {
            if !consume_step(result, request.step_budget) {
                result.fail(
                    ExecutionStatus::BudgetExhausted,
                    instruction
                        .semantic_identity
                        .clone()
                        .or_else(|| Some(instruction.identity.clone())),
                    "execution step budget exhausted",
                );
                return None;
            }
            profile.progress(
                frame_target,
                function,
                block,
                call_depth,
                result.steps,
                request.step_budget,
            );
            profile.record_instruction(&instruction.kind);
            let arithmetic_started = if matches!(
                &instruction.kind,
                SsaInstructionKind::Integer { .. }
                    | SsaInstructionKind::IntegerCompare { .. }
                    | SsaInstructionKind::Float { .. }
                    | SsaInstructionKind::FloatCompare { .. }
                    | SsaInstructionKind::FloatIntrinsic { .. }
                    | SsaInstructionKind::BooleanOp { .. }
                    | SsaInstructionKind::BooleanCompare { .. }
                    | SsaInstructionKind::BooleanNot
                    | SsaInstructionKind::ByteBitwise { .. }
                    | SsaInstructionKind::ByteShift { .. }
                    | SsaInstructionKind::ByteCompare { .. }
                    | SsaInstructionKind::ByteSequenceCompare { .. }
                    | SsaInstructionKind::VectorBinary { .. }
                    | SsaInstructionKind::VectorCompare { .. }
                    | SsaInstructionKind::VectorReduce { .. }
                    | SsaInstructionKind::MaskBinary { .. }
                    | SsaInstructionKind::MaskNot { .. }
                    | SsaInstructionKind::MaskReduce { .. }
                    | SsaInstructionKind::Convert { .. }
            ) {
                profile.mark()
            } else {
                None
            };
            let is_call = matches!(&instruction.kind, SsaInstructionKind::Call { .. });
            let trace_started = profile.mark();
            let trace_before = result.trace.len();
            trace_instruction(result, block, instruction, "instruction", trace_limit);
            profile.record_trace(trace_before, result.trace.len(), trace_started);
            let instruction_started = profile.mark();
            if execute_instruction(
                program,
                module,
                instruction,
                &mut values,
                &prepared_instruction.input_slots,
                &prepared_instruction.output_slots,
                prepared_instruction.call_target.as_ref(),
                value_types,
                result,
                request,
                frame_target,
                Some(prepared),
                call_depth,
                provider_runtime,
                process_runtime,
                trace_limit,
                profile,
            ) {
                profile.record_dispatch(&instruction.kind, instruction_started);
                RuntimeProfile::add_elapsed(
                    &mut profile.instruction_dispatch_ns,
                    instruction_started,
                );
                if !is_call {
                    RuntimeProfile::add_elapsed(
                        &mut profile.non_call_instruction_ns,
                        instruction_started,
                    );
                }
                RuntimeProfile::add_elapsed(&mut profile.arithmetic_ns, arithmetic_started);
                return None;
            }
            // The SSA module and its value/type map were validated before
            // execution. Successful typed operations therefore establish
            // their output types transitively from normalized entry inputs.
            values.mark_outputs_validated(&prepared_instruction.output_slots);
            profile.record_dispatch(&instruction.kind, instruction_started);
            RuntimeProfile::add_elapsed(&mut profile.instruction_dispatch_ns, instruction_started);
            if !is_call {
                RuntimeProfile::add_elapsed(
                    &mut profile.non_call_instruction_ns,
                    instruction_started,
                );
            }
            RuntimeProfile::add_elapsed(&mut profile.arithmetic_ns, arithmetic_started);
        }
        if !consume_step(result, request.step_budget) {
            result.fail(
                ExecutionStatus::BudgetExhausted,
                block.semantic_identity.clone(),
                "execution step budget exhausted",
            );
            return None;
        }
        profile.progress(
            frame_target,
            function,
            block,
            call_depth,
            result.steps,
            request.step_budget,
        );
        let trace_started = profile.mark();
        let trace_before = result.trace.len();
        trace_block(result, block, "terminator", trace_limit);
        profile.record_trace(trace_before, result.trace.len(), trace_started);
        match &block.terminator {
            SsaTerminator::Return { values: returned } => {
                let mut returned_values = Vec::with_capacity(returned.len());
                for value in returned {
                    let returned_value = if returned
                        .iter()
                        .filter(|candidate| *candidate == value)
                        .count()
                        == 1
                    {
                        values.remove(value)
                    } else {
                        values.get(value).cloned()
                    };
                    let Some(returned_value) = returned_value else {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            block.semantic_identity.clone(),
                            "return referenced an unavailable value",
                        );
                        return None;
                    };
                    returned_values.push(returned_value);
                }
                if returned_values.len() != returned.len() {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        block.semantic_identity.clone(),
                        "return referenced an unavailable value",
                    );
                    return None;
                }
                return Some(returned_values);
            }
            SsaTerminator::Branch { target, arguments } => {
                if !assign_block_arguments(
                    function,
                    block_indices,
                    value_types,
                    target,
                    arguments,
                    profile.reuse_validated_inputs,
                    &mut values,
                ) {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        block.semantic_identity.clone(),
                        "branch arguments did not match target parameters",
                    );
                    return None;
                }
                current = target.clone();
            }
            SsaTerminator::ConditionalBranch {
                condition,
                then_target,
                then_arguments,
                else_target,
                else_arguments,
            } => {
                let Some(ExecutionValue::Boolean { value }) = values.get(condition) else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        block.semantic_identity.clone(),
                        "conditional branch did not receive a boolean value",
                    );
                    return None;
                };
                let (target, arguments) = if *value {
                    (then_target, then_arguments)
                } else {
                    (else_target, else_arguments)
                };
                if !assign_block_arguments(
                    function,
                    block_indices,
                    value_types,
                    target,
                    arguments,
                    profile.reuse_validated_inputs,
                    &mut values,
                ) {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        block.semantic_identity.clone(),
                        "conditional branch arguments did not match target parameters",
                    );
                    return None;
                }
                current = target.clone();
            }
            SsaTerminator::Failure { mode } => {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    block.semantic_identity.clone(),
                    format!("failure terminator reached: {mode:?}"),
                );
                return None;
            }
        }
    }
}

/// Compare the body evaluator against a separately interpreted SSA artifact
/// over a declared finite corpus.
pub fn compare_body_and_ssa(
    program: &Program,
    corpus: &ExecutionCorpus,
) -> LoweringExecutionComparison {
    let module = match program.lower_to_ssa() {
        Ok(module) => module,
        Err(_) => return invalid_comparison(program, corpus),
    };
    let target = corpus
        .cases
        .first()
        .map(|case_| case_.request.target.clone());
    let function_identity = target.as_ref().map(|target| {
        program
            .functions
            .iter()
            .find(|candidate| {
                candidate.name == target.function
                    && candidate.identity_namespace(&program.module) == target.module
            })
            .map(|candidate| {
                function_id(
                    candidate.identity_namespace(&program.module),
                    &candidate.name,
                )
            })
            .unwrap_or_else(|| function_id(&target.module, &target.function))
    });
    let mut mismatches = Vec::new();
    let mut matching_cases = 0;
    let mut mismatching_cases = 0;
    let mut unsupported_case = false;
    let mut invalid_case = !crate::execution_corpus_schema_supported(&corpus.schema_version)
        || corpus.cases.is_empty();
    for case_ in &corpus.cases {
        invalid_case |= case_.id.trim().is_empty();
        let body = execute_with_policy(program, &case_.request);
        let ssa = execute_ssa_module(program, &module, &case_.request);
        let body_invalid = body.status == ExecutionStatus::InvalidRequest;
        let ssa_invalid = ssa.status == ExecutionStatus::InvalidRequest;
        unsupported_case |= body.status == ExecutionStatus::Unsupported
            || ssa.status == ExecutionStatus::Unsupported;
        if observable_body_ssa(&body, &ssa) {
            matching_cases += 1;
        } else {
            mismatching_cases += 1;
            if mismatches.is_empty() {
                mismatches.push(LoweringExecutionMismatch {
                    case_id: case_.id.clone(),
                    divergence: divergence_context(&body, &ssa),
                    body,
                    ssa,
                });
            }
        }
        invalid_case |= body_invalid || ssa_invalid;
    }
    let status = if invalid_case {
        LoweringExecutionStatus::InvalidInput
    } else if unsupported_case {
        LoweringExecutionStatus::Unsupported
    } else if mismatching_cases == 0 {
        LoweringExecutionStatus::ConsistentOverCorpus
    } else {
        LoweringExecutionStatus::MismatchDetected
    };
    let body_subject = execution_subject(program, target.as_ref());
    let ssa_subject = ExecutionSubject {
        module: body_subject.module.clone(),
        function: body_subject.function.clone(),
        program_identity: body_subject.program_identity.clone(),
        program_fingerprint: body_subject.program_fingerprint.clone(),
        function_identity: body_subject.function_identity.clone(),
    };
    LoweringExecutionComparison {
        schema_version: LOWERING_EXECUTION_COMPARISON_SCHEMA_VERSION.to_owned(),
        status,
        epistemic_note: "body/SSA agreement is bounded reference-execution evidence, not universal equivalence, backend validation, or formal compiler correctness; shared helpers can create common-mode defects".to_owned(),
        corpus_name: corpus.name.clone(),
        corpus_size: corpus.cases.len(),
        matching_cases,
        mismatching_cases,
        mismatches_truncated: mismatching_cases > mismatches.len(),
        program_identity: body_subject.program_identity.clone(),
        program_fingerprint: body_subject.program_fingerprint.clone(),
        function_identity,
        ssa_module_identity: Some(module.identity.clone()),
        ssa_module_fingerprint: module.fingerprint().ok(),
        hir_fingerprint: Some(module.hir_fingerprint.clone()),
        body: body_subject,
        ssa: ssa_subject,
        mismatches,
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_instruction(
    program: &Program,
    module: &SsaModule,
    instruction: &SsaInstruction,
    values: &mut ValueMap,
    input_slots: &[usize],
    output_slots: &[usize],
    call_target: Option<&PreparedCallTarget>,
    value_types: &HashMap<SemanticId, BodyType>,
    result: &mut SsaExecutionResult,
    request: &crate::ExecutionRequest,
    frame_target: FrameTarget<'_>,
    prepared: Option<&PreparedSsaProgram>,
    call_depth: u64,
    provider_runtime: Option<&dyn crate::ProviderRuntime>,
    process_runtime: Option<&crate::process_runtime::ProcessRuntime>,
    trace_limit: usize,
    profile: &mut RuntimeProfile,
) -> bool {
    values.set_instruction(instruction, output_slots);
    match &instruction.kind {
        SsaInstructionKind::Constant { value, ty } => {
            let Some(value) = constant_value(*value, ty) else {
                result.fail(
                    ExecutionStatus::Unsupported,
                    instruction_identity(instruction),
                    "constant type or value is outside the reference subset",
                );
                return true;
            };
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(&output.identity, value);
            }
        }
        SsaInstructionKind::RecordConstruct {
            type_identity,
            field_names,
        } => {
            let Some(output) = instruction.outputs.first() else {
                return true;
            };
            if field_names.len() != instruction.inputs.len() {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "record construction field count does not match its operands",
                );
                return true;
            }
            let mut fields = Vec::new();
            for (name, input_slot) in field_names.iter().zip(input_slots) {
                let Some(value) = values.get_slot(*input_slot) else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "record construction operand was unavailable",
                    );
                    return true;
                };
                fields.push((name.clone(), value.clone()));
            }
            fields.sort_by(|left, right| left.0.cmp(&right.0));
            let name = output.ty.semantic_name();
            values.insert_ref(
                &output.identity,
                ExecutionValue::Record {
                    type_identity: type_identity.clone(),
                    name,
                    fields: fields.into(),
                },
            );
        }
        SsaInstructionKind::RecordProject { field, .. } => {
            let Some(input_slot) = input_slots.first() else {
                return true;
            };
            let Some(ExecutionValue::Record { fields, .. }) = values.get_slot(*input_slot) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "record projection operand is not a record value",
                );
                return true;
            };
            match fields.iter().find(|(name, _)| name == field) {
                Some((_, value)) => {
                    if let Some(output) = instruction.outputs.first() {
                        values.insert_ref(&output.identity, value.clone());
                    }
                }
                None => {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "record has no such field",
                    );
                    return true;
                }
            }
        }
        SsaInstructionKind::Integer {
            operator,
            operand_type,
            intent,
        } => {
            if !integer_operator_supported(operator, *intent) {
                result.fail(
                    ExecutionStatus::Unsupported,
                    instruction_identity(instruction),
                    format!("unsupported integer operator or intent {operator:?}/{intent:?}"),
                );
                return true;
            }
            let Some((left, right)) = integer_operands(input_slots, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "integer operation operands were unavailable",
                );
                return true;
            };
            let operator_started = profile.mark();
            let evaluated = evaluate_integer(operator, *operand_type, *intent, left, right);
            RuntimeProfile::add_elapsed(&mut profile.scalar_operator_ns, operator_started);
            let Some(value) = evaluated else {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    instruction_identity(instruction),
                    format!("integer {operator} overflow or did not produce a value"),
                );
                return true;
            };
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(
                    &output.identity,
                    ExecutionValue::Integer {
                        value,
                        ty: match &output.ty {
                            crate::BodyType::Integer(ty) => *ty,
                            _ => *operand_type,
                        },
                    },
                );
            }
        }
        SsaInstructionKind::IntegerCompare {
            predicate,
            operand_type,
        } => {
            let Some((left, right)) = integer_operands(input_slots, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "integer comparison operands were unavailable",
                );
                return true;
            };
            let operator_started = profile.mark();
            let compared = compare_integers(predicate, *operand_type, left, right);
            RuntimeProfile::add_elapsed(&mut profile.scalar_operator_ns, operator_started);
            let Some(value) = compared else {
                result.fail(
                    ExecutionStatus::Unsupported,
                    instruction_identity(instruction),
                    format!("unsupported integer comparison predicate {predicate:?}"),
                );
                return true;
            };
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(&output.identity, ExecutionValue::Boolean { value });
            }
        }
        SsaInstructionKind::FloatConstant { bits, ty } => {
            if !ty.is_supported() {
                result.fail(
                    ExecutionStatus::Unsupported,
                    instruction_identity(instruction),
                    "only binary64 float constants are supported",
                );
                return true;
            }
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(
                    &output.identity,
                    ExecutionValue::Float {
                        bits: *bits,
                        ty: *ty,
                    },
                );
            }
        }
        SsaInstructionKind::Float { operator } => {
            if !matches!(operator.as_str(), "add" | "sub" | "mul" | "div") {
                result.fail(
                    ExecutionStatus::Unsupported,
                    instruction_identity(instruction),
                    format!("unsupported float operator {operator:?}"),
                );
                return true;
            }
            let Some((left, right)) = float_operands(input_slots, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "float operation operands were unavailable or not float values",
                );
                return true;
            };
            let operator_started = profile.mark();
            let evaluated = evaluate_float(operator, left, right);
            RuntimeProfile::add_elapsed(&mut profile.scalar_operator_ns, operator_started);
            let Some(value) = evaluated else {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    instruction_identity(instruction),
                    format!("float {operator} trapped on a non-finite input or result"),
                );
                return true;
            };
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(
                    &output.identity,
                    ExecutionValue::Float {
                        bits: value.to_bits(),
                        ty: crate::FloatType::f64(),
                    },
                );
            }
        }
        SsaInstructionKind::FloatCompare { predicate } => {
            let Some((left, right)) = float_operands(input_slots, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "float comparison operands were unavailable or not float values",
                );
                return true;
            };
            if !left.is_finite() || !right.is_finite() {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    instruction_identity(instruction),
                    "float comparison trapped on a non-finite input",
                );
                return true;
            }
            let operator_started = profile.mark();
            let compared = compare_floats(predicate, left, right);
            RuntimeProfile::add_elapsed(&mut profile.scalar_operator_ns, operator_started);
            let Some(value) = compared else {
                result.fail(
                    ExecutionStatus::Unsupported,
                    instruction_identity(instruction),
                    format!("unsupported float comparison predicate {predicate:?}"),
                );
                return true;
            };
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(&output.identity, ExecutionValue::Boolean { value });
            }
        }
        SsaInstructionKind::FloatIntrinsic { function } => {
            let Some(input) = float_operand(input_slots, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "float intrinsic operand was unavailable or not a float value",
                );
                return true;
            };
            if !input.is_finite() {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    instruction_identity(instruction),
                    format!("float {function} trapped on a non-finite input"),
                );
                return true;
            }
            let operator_started = profile.mark();
            let value = match function.as_str() {
                "sin" => input.sin(),
                "cos" => input.cos(),
                // Exact IEEE-754 negation (total on finite inputs;
                // non-finite inputs already trapped above, and the
                // result of negating a finite input is finite, so the
                // non-finite-result trap below cannot fire for neg).
                "neg" => -input,
                _ => {
                    result.fail(
                        ExecutionStatus::Unsupported,
                        instruction_identity(instruction),
                        format!("unsupported float intrinsic {function:?}"),
                    );
                    return true;
                }
            };
            RuntimeProfile::add_elapsed(&mut profile.scalar_operator_ns, operator_started);
            if !value.is_finite() {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    instruction_identity(instruction),
                    format!("float {function} trapped on a non-finite result"),
                );
                return true;
            }
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(
                    &output.identity,
                    ExecutionValue::Float {
                        bits: value.to_bits(),
                        ty: crate::FloatType::f64(),
                    },
                );
            }
        }
        SsaInstructionKind::BooleanOp { operator } => {
            let Some((left, right)) = boolean_operands(input_slots, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "boolean operation operands were unavailable or not boolean",
                );
                return true;
            };
            let operator_started = profile.mark();
            let value = match operator.as_str() {
                "and" => left && right,
                "or" => left || right,
                _ => {
                    result.fail(
                        ExecutionStatus::Unsupported,
                        instruction_identity(instruction),
                        format!("unsupported boolean operator {operator:?}"),
                    );
                    return true;
                }
            };
            RuntimeProfile::add_elapsed(&mut profile.scalar_operator_ns, operator_started);
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(&output.identity, ExecutionValue::Boolean { value });
            }
        }
        SsaInstructionKind::BooleanCompare { predicate } => {
            let Some((left, right)) = boolean_operands(input_slots, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "boolean comparison operands were unavailable or not boolean",
                );
                return true;
            };
            let operator_started = profile.mark();
            let value = match predicate.as_str() {
                "eq" => left == right,
                "ne" => left != right,
                _ => {
                    result.fail(
                        ExecutionStatus::Unsupported,
                        instruction_identity(instruction),
                        format!("unsupported boolean comparison predicate {predicate:?}"),
                    );
                    return true;
                }
            };
            RuntimeProfile::add_elapsed(&mut profile.scalar_operator_ns, operator_started);
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(&output.identity, ExecutionValue::Boolean { value });
            }
        }
        SsaInstructionKind::BooleanNot => {
            let [input_slot] = input_slots else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "boolean negation requires one operand",
                );
                return true;
            };
            let Some(ExecutionValue::Boolean { value }) = values.get_slot(*input_slot) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "boolean negation operand was unavailable or not boolean",
                );
                return true;
            };
            let operator_started = profile.mark();
            let negated = !value;
            RuntimeProfile::add_elapsed(&mut profile.scalar_operator_ns, operator_started);
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(&output.identity, ExecutionValue::Boolean { value: negated });
            }
        }
        SsaInstructionKind::ByteBitwise { operator } => {
            let Some((left, right)) = byte_operands(input_slots, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "byte bitwise operands were unavailable or not byte values",
                );
                return true;
            };
            let operator_started = profile.mark();
            let evaluated = crate::execution::evaluate_byte_bitwise(operator, left, right);
            RuntimeProfile::add_elapsed(&mut profile.scalar_operator_ns, operator_started);
            let Some(value) = evaluated else {
                result.fail(
                    ExecutionStatus::Unsupported,
                    instruction_identity(instruction),
                    format!("unsupported byte bitwise operator {operator:?}"),
                );
                return true;
            };
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(&output.identity, ExecutionValue::Byte { value });
            }
        }
        SsaInstructionKind::ByteShift { operator } => {
            let Some((byte, count)) = byte_shift_operands(input_slots, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "byte shift operands were unavailable or mistyped",
                );
                return true;
            };
            let operator_started = profile.mark();
            let evaluated = crate::execution::evaluate_byte_shift(operator, byte, count);
            RuntimeProfile::add_elapsed(&mut profile.scalar_operator_ns, operator_started);
            let Some(value) = evaluated else {
                result.fail(
                    ExecutionStatus::Unsupported,
                    instruction_identity(instruction),
                    format!("unsupported byte shift operator {operator:?}"),
                );
                return true;
            };
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(&output.identity, ExecutionValue::Byte { value });
            }
        }
        SsaInstructionKind::ByteSequenceCompare { predicate } => {
            let compared = match &input_slots[..] {
                [a, b] => values
                    .get_slot(*a)
                    .zip(values.get_slot(*b))
                    .and_then(|(a, b)| crate::execution::compare_byte_sequences(predicate, a, b)),
                _ => None,
            };
            let (Some(value), Some(output)) = (compared, instruction.outputs.first()) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "invalid byte sequence comparison",
                );
                return true;
            };
            values.insert_ref(&output.identity, ExecutionValue::Boolean { value });
        }
        SsaInstructionKind::ByteCompare { predicate } => {
            let Some((left, right)) = byte_operands(input_slots, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "byte comparison operands were unavailable or not byte values",
                );
                return true;
            };
            let operator_started = profile.mark();
            let compared = crate::execution::compare_bytes(predicate, left, right);
            RuntimeProfile::add_elapsed(&mut profile.scalar_operator_ns, operator_started);
            let Some(value) = compared else {
                result.fail(
                    ExecutionStatus::Unsupported,
                    instruction_identity(instruction),
                    format!("unsupported byte comparison predicate {predicate:?}"),
                );
                return true;
            };
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(&output.identity, ExecutionValue::Boolean { value });
            }
        }
        SsaInstructionKind::Convert { from, to } => {
            let Some(operand_slot) = input_slots.first() else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "conversion operand was unavailable",
                );
                return true;
            };
            let Some(operand_value) = values.get_slot(*operand_slot) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "conversion operand was unavailable",
                );
                return true;
            };
            let operator_started = profile.mark();
            let converted = crate::execution::convert_scalar_value(operand_value, from, to);
            RuntimeProfile::add_elapsed(&mut profile.scalar_operator_ns, operator_started);
            match converted {
                Ok(converted) => {
                    if let Some(output) = instruction.outputs.first() {
                        values.insert_ref(&output.identity, converted);
                    }
                }
                Err(ExecutionStatus::RuntimeFailure) => {
                    result.fail(
                        ExecutionStatus::RuntimeFailure,
                        instruction_identity(instruction),
                        "float conversion trapped on a non-finite or out-of-range input",
                    );
                    return true;
                }
                Err(_) => {
                    result.fail(
                        ExecutionStatus::Unsupported,
                        instruction_identity(instruction),
                        "conversion operands do not match the declared conversion",
                    );
                    return true;
                }
            }
        }
        SsaInstructionKind::SequenceConstruct { length, .. } => {
            let Some(output) = instruction.outputs.first() else {
                return true;
            };
            if *length as usize != instruction.inputs.len() {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "sequence construction element count does not match its operands",
                );
                return true;
            }
            let mut element_values = Vec::with_capacity(instruction.inputs.len());
            for input_slot in input_slots {
                let Some(value) = values.get_slot(*input_slot) else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "sequence construction operand was unavailable",
                    );
                    return true;
                };
                element_values.push(value.clone());
            }
            values.insert_ref(
                &output.identity,
                ExecutionValue::Sequence {
                    values: element_values.into(),
                },
            );
        }
        SsaInstructionKind::VectorConstruct { lanes, .. } => {
            let Some(output) = instruction.outputs.first() else {
                return true;
            };
            let collected: Option<Vec<_>> = input_slots
                .iter()
                .map(|input_slot| values.get_slot(*input_slot).cloned())
                .collect();
            let Some(collected) = collected else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "vector construction operand was unavailable",
                );
                return true;
            };
            if collected.len() != *lanes as usize {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "vector construction lane count mismatch",
                );
                return true;
            }
            values.insert_ref(
                &output.identity,
                ExecutionValue::Vector {
                    values: collected.into(),
                },
            );
        }
        SsaInstructionKind::VectorSplat { lanes, .. } => {
            let Some(output) = instruction.outputs.first() else {
                return true;
            };
            let Some(input_slot) = input_slots.first() else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "vector splat operand was unavailable",
                );
                return true;
            };
            let Some(value) = values.get_slot(*input_slot).cloned() else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "vector splat operand was unavailable",
                );
                return true;
            };
            values.insert_ref(
                &output.identity,
                ExecutionValue::Vector {
                    values: vec![value; *lanes as usize].into(),
                },
            );
        }
        SsaInstructionKind::VectorExtract {
            lanes, evidence, ..
        } => {
            let Some(input_slot) = input_slots.first() else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "vector extraction operand was unavailable",
                );
                return true;
            };
            let Some(ExecutionValue::Vector { values: vector }) = values.get_slot(*input_slot)
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "vector extraction operand was unavailable",
                );
                return true;
            };
            let Some(index) = ssa_integer_operand(input_slots, values, 1) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "vector lane index was unavailable",
                );
                return true;
            };
            if index < 0 || index as u128 >= u128::from(*lanes) {
                let status = if matches!(evidence, crate::BoundsEvidence::RuntimeChecked { .. }) {
                    ExecutionStatus::RuntimeFailure
                } else {
                    ExecutionStatus::InvalidRequest
                };
                result.fail(
                    status,
                    instruction_identity(instruction),
                    "vector lane index is out of bounds",
                );
                return true;
            }
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(&output.identity, vector[index as usize].clone());
            }
        }
        SsaInstructionKind::VectorReplace {
            lanes, evidence, ..
        } => {
            let Some(input_slot) = input_slots.first() else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "vector replacement source was unavailable",
                );
                return true;
            };
            let Some(ExecutionValue::Vector { values: source }) = values.get_slot(*input_slot)
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "vector replacement source was unavailable",
                );
                return true;
            };
            let Some(index) = ssa_integer_operand(input_slots, values, 1) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "vector lane index was unavailable",
                );
                return true;
            };
            let Some(element_slot) = input_slots.get(2) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "vector replacement element was unavailable",
                );
                return true;
            };
            let Some(element) = values.get_slot(*element_slot).cloned() else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "vector replacement element was unavailable",
                );
                return true;
            };
            if index < 0 || index as u128 >= u128::from(*lanes) {
                let status = if matches!(evidence, crate::BoundsEvidence::RuntimeChecked { .. }) {
                    ExecutionStatus::RuntimeFailure
                } else {
                    ExecutionStatus::InvalidRequest
                };
                result.fail(
                    status,
                    instruction_identity(instruction),
                    "vector lane index is out of bounds",
                );
                return true;
            }
            let mut updated = source.as_ref().clone();
            updated[index as usize] = element;
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(
                    &output.identity,
                    ExecutionValue::Vector {
                        values: updated.into(),
                    },
                );
            }
        }
        SsaInstructionKind::VectorBinary {
            operator,
            element_type,
            intent,
            ..
        } => {
            let Some((left, right)) = ssa_vector_operands(input_slots, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "vector binary operands were unavailable",
                );
                return true;
            };
            let Some(produced) = crate::execution::evaluate_vector_binary(
                operator,
                element_type,
                *intent,
                left,
                right,
            ) else {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    instruction_identity(instruction),
                    "vector arithmetic failed in at least one lane",
                );
                return true;
            };
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(
                    &output.identity,
                    ExecutionValue::Vector {
                        values: produced.into(),
                    },
                );
            }
        }
        SsaInstructionKind::VectorCompare {
            predicate,
            element_type,
            ..
        } => {
            let Some((left, right)) = ssa_vector_operands(input_slots, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "vector comparison operands were unavailable",
                );
                return true;
            };
            let Some(lanes) =
                crate::execution::evaluate_vector_compare(predicate, element_type, left, right)
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "vector comparison operands violated their element type",
                );
                return true;
            };
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(
                    &output.identity,
                    ExecutionValue::Mask {
                        lanes: lanes.into(),
                    },
                );
            }
        }
        SsaInstructionKind::MaskBinary { operator, .. } => {
            let Some((left, right)) = ssa_mask_operands(input_slots, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "mask operands were unavailable",
                );
                return true;
            };
            let lanes: Vec<bool> = left
                .iter()
                .zip(right)
                .map(|(left, right)| match operator.as_str() {
                    "and" => *left && *right,
                    "or" => *left || *right,
                    _ => *left != *right,
                })
                .collect();
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(
                    &output.identity,
                    ExecutionValue::Mask {
                        lanes: lanes.into(),
                    },
                );
            }
        }
        SsaInstructionKind::MaskNot { .. } => {
            let Some(input_slot) = input_slots.first() else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "mask not operand was unavailable",
                );
                return true;
            };
            let Some(ExecutionValue::Mask { lanes }) = values.get_slot(*input_slot) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "mask not operand was unavailable",
                );
                return true;
            };
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(
                    &output.identity,
                    ExecutionValue::Mask {
                        lanes: lanes.iter().map(|lane| !lane).collect::<Vec<_>>().into(),
                    },
                );
            }
        }
        SsaInstructionKind::MaskReduce { operator, .. } => {
            let Some(input_slot) = input_slots.first() else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "mask reduction operand was unavailable",
                );
                return true;
            };
            let Some(ExecutionValue::Mask { lanes }) = values.get_slot(*input_slot) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "mask reduction operand was unavailable",
                );
                return true;
            };
            let value = match operator.as_str() {
                "any" => lanes.iter().any(|lane| *lane),
                "all" => lanes.iter().all(|lane| *lane),
                _ => !lanes.iter().any(|lane| *lane),
            };
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(&output.identity, ExecutionValue::Boolean { value });
            }
        }
        SsaInstructionKind::VectorReduce {
            operator,
            element_type,
            intent,
            ..
        } => {
            let Some(input_slot) = input_slots.first() else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "vector reduction operand was unavailable",
                );
                return true;
            };
            let Some(ExecutionValue::Vector { values: lanes }) = values.get_slot(*input_slot)
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "vector reduction operand was unavailable",
                );
                return true;
            };
            let Some(value) =
                crate::execution::evaluate_vector_reduce(operator, element_type, *intent, lanes)
            else {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    instruction_identity(instruction),
                    "vector reduction failed",
                );
                return true;
            };
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(&output.identity, value);
            }
        }
        SsaInstructionKind::SequenceProject { bound: _, evidence } => {
            let Some(input_slot) = input_slots.first() else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "sequence projection operand was unavailable or not a sequence",
                );
                return true;
            };
            let Some(ExecutionValue::Sequence { values: elements }) = values.get_slot(*input_slot)
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "sequence projection operand was unavailable or not a sequence",
                );
                return true;
            };
            let Some(index) = ssa_integer_operand(input_slots, values, 1) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "sequence index operand was unavailable or not a u64",
                );
                return true;
            };
            if index < 0 {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "sequence index is outside the u64 domain",
                );
                return true;
            }
            let length = elements.len() as u128;
            let index = index as u128;
            match evidence {
                crate::BoundsEvidence::StaticExact
                | crate::BoundsEvidence::TraversalDomain
                | crate::BoundsEvidence::CheckedBound => {
                    if index >= length {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            instruction_identity(instruction),
                            "statically established sequence bounds were violated",
                        );
                        return true;
                    }
                }
                crate::BoundsEvidence::RuntimeChecked { failure: _ } => {
                    if index >= length {
                        result.fail(
                            ExecutionStatus::RuntimeFailure,
                            instruction_identity(instruction),
                            "sequence index out of bounds",
                        );
                        return true;
                    }
                }
            }
            if let Some(output) = instruction.outputs.first() {
                if let Some(value) = elements.get(index as usize) {
                    values.insert_ref(&output.identity, value.clone());
                }
            }
        }
        SsaInstructionKind::Select { operand_type: _ } => {
            let Some(condition_slot) = input_slots.first() else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "selection condition was unavailable",
                );
                return true;
            };
            let Some(condition) = values.get_slot(*condition_slot) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "selection condition was unavailable",
                );
                return true;
            };
            if let ExecutionValue::Mask { lanes } = condition {
                let Some(ExecutionValue::Vector { values: true_lanes }) =
                    values.get_slot(*input_slots.get(1).unwrap_or(&usize::MAX))
                else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "masked selection true candidate was not a vector",
                    );
                    return true;
                };
                let Some(ExecutionValue::Vector {
                    values: false_lanes,
                }) = values.get_slot(*input_slots.get(2).unwrap_or(&usize::MAX))
                else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "masked selection false candidate was not a vector",
                    );
                    return true;
                };
                if lanes.len() != true_lanes.len() || lanes.len() != false_lanes.len() {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "masked selection lane count mismatch",
                    );
                    return true;
                }
                let selected = lanes
                    .iter()
                    .enumerate()
                    .map(|(index, lane)| {
                        if *lane {
                            true_lanes[index].clone()
                        } else {
                            false_lanes[index].clone()
                        }
                    })
                    .collect::<Vec<_>>();
                if let Some(output) = instruction.outputs.first() {
                    values.insert_ref(
                        &output.identity,
                        ExecutionValue::Vector {
                            values: selected.into(),
                        },
                    );
                }
                return false;
            }
            let ExecutionValue::Boolean { value: chosen_true } = condition else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "selection condition was neither bool nor mask",
                );
                return true;
            };
            let candidate_index = if *chosen_true { 1 } else { 2 };
            let Some(selected) = input_slots
                .get(candidate_index)
                .and_then(|slot| values.get_slot(*slot))
                .cloned()
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "selection candidate was unavailable",
                );
                return true;
            };
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(&output.identity, selected);
            }
        }
        SsaInstructionKind::SequenceReplace {
            bound, evidence, ..
        } => {
            let sequence_started = profile.mark();
            let crate::SequenceBound::Exact(length) = bound else {
                result.fail(
                    ExecutionStatus::Unsupported,
                    instruction_identity(instruction),
                    "functional sequence update requires an exact bound",
                );
                return true;
            };
            let Some(input_slot) = input_slots.first() else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "functional update source was unavailable or not a sequence",
                );
                return true;
            };
            let Some(ExecutionValue::Sequence { values: source }) = values.get_slot(*input_slot)
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "functional update source was unavailable or not a sequence",
                );
                return true;
            };
            let source = source.clone();
            let Some(index) = ssa_integer_operand(input_slots, values, 1) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "functional update index was unavailable or not a u64",
                );
                return true;
            };
            let Some(element_slot) = input_slots.get(2) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "functional update element was unavailable",
                );
                return true;
            };
            let Some(element) = values.get_slot(*element_slot).cloned() else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "functional update element was unavailable",
                );
                return true;
            };
            if index < 0 || index as u128 >= u128::from(*length) {
                match evidence {
                    crate::BoundsEvidence::RuntimeChecked { .. } => {
                        result.fail(
                            ExecutionStatus::RuntimeFailure,
                            instruction_identity(instruction),
                            format!(
                                "functional update index {index} is outside the exact bound {length}"
                            ),
                        );
                    }
                    _ => {
                        result.fail(
                            ExecutionStatus::RuntimeFailure,
                            instruction_identity(instruction),
                            "statically established update index violated the declared bound",
                        );
                    }
                }
                return true;
            }
            let mut updated = source.as_ref().clone();
            updated[index as usize] = element;
            let bytes_cloned = if updated
                .iter()
                .all(|value| matches!(value, ExecutionValue::Byte { .. }))
            {
                updated.len()
            } else {
                0
            };
            profile.record_sequence_replace(updated.len(), bytes_cloned, sequence_started);
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(
                    &output.identity,
                    ExecutionValue::Sequence {
                        values: updated.into(),
                    },
                );
            }
        }
        SsaInstructionKind::BoundCheck { .. } => {
            let Some(input_slot) = input_slots.first() else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "checked-index sequence was unavailable or not a sequence",
                );
                return true;
            };
            let Some(ExecutionValue::Sequence { values: sequence }) = values.get_slot(*input_slot)
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "checked-index sequence was unavailable or not a sequence",
                );
                return true;
            };
            let Some(index) = ssa_integer_operand(input_slots, values, 1) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "checked-index candidate was unavailable or not u64",
                );
                return true;
            };
            if index < 0 || index as u128 >= sequence.len() as u128 {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    instruction_identity(instruction),
                    format!(
                        "checked index {index} escapes the sequence length {}",
                        sequence.len()
                    ),
                );
                return true;
            }
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(
                    &output.identity,
                    ExecutionValue::Integer {
                        value: index,
                        ty: IntegerType {
                            bits: 64,
                            signed: false,
                        },
                    },
                );
            }
        }
        SsaInstructionKind::SequenceCopy {
            dst_bound,
            src_bound: _,
            evidence,
            ..
        } => {
            let sequence_started = profile.mark();
            let crate::SequenceBound::Exact(dst_length) = dst_bound else {
                result.fail(
                    ExecutionStatus::Unsupported,
                    instruction_identity(instruction),
                    "functional span copy requires an exact-bound destination",
                );
                return true;
            };
            let Some(destination_slot) = input_slots.first() else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "span copy destination was unavailable or not a sequence",
                );
                return true;
            };
            let Some(ExecutionValue::Sequence {
                values: destination,
            }) = values.get_slot(*destination_slot)
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "span copy destination was unavailable or not a sequence",
                );
                return true;
            };
            let destination = destination.clone();
            let Some(source_slot) = input_slots.get(2) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "span copy source was unavailable or not a sequence",
                );
                return true;
            };
            let Some(ExecutionValue::Sequence { values: source }) = values.get_slot(*source_slot)
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "span copy source was unavailable or not a sequence",
                );
                return true;
            };
            let source = source.clone();
            let (Some(dst_at), Some(src_at), Some(len)) = (
                ssa_integer_operand(input_slots, values, 1),
                ssa_integer_operand(input_slots, values, 3),
                ssa_integer_operand(input_slots, values, 4),
            ) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "span copy offsets or length were unavailable or not u64",
                );
                return true;
            };
            let windows_valid = [dst_at, src_at, len].iter().all(|v| *v >= 0)
                && (dst_at as u128) + (len as u128) <= u128::from(*dst_length)
                && (src_at as u128) + (len as u128) <= source.len() as u128;
            if !windows_valid {
                match evidence {
                    crate::BoundsEvidence::RuntimeChecked { .. } => {
                        result.fail(
                            ExecutionStatus::RuntimeFailure,
                            instruction_identity(instruction),
                            format!(
                                "span copy range (dst_at {dst_at}, src_at {src_at}, len {len}) exceeds dst bound {dst_length} or src length {}",
                                source.len()
                            ),
                        );
                    }
                    _ => {
                        result.fail(
                            ExecutionStatus::RuntimeFailure,
                            instruction_identity(instruction),
                            "statically established span copy range violated the declared bounds",
                        );
                    }
                }
                return true;
            }
            let mut updated = destination.as_ref().clone();
            updated[(dst_at as usize)..((dst_at as usize) + (len as usize))]
                .clone_from_slice(&source[(src_at as usize)..((src_at as usize) + (len as usize))]);
            let bytes_cloned = if updated
                .iter()
                .all(|value| matches!(value, ExecutionValue::Byte { .. }))
            {
                updated.len()
            } else {
                0
            };
            profile.record_sequence_copy(
                updated.len() + len as usize,
                bytes_cloned,
                sequence_started,
            );
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(
                    &output.identity,
                    ExecutionValue::Sequence {
                        values: updated.into(),
                    },
                );
            }
        }
        SsaInstructionKind::SequenceLength { bound: _ } => {
            let Some(input_slot) = input_slots.first() else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "length observation operand was unavailable or not a sequence",
                );
                return true;
            };
            let Some(ExecutionValue::Sequence { values: elements }) = values.get_slot(*input_slot)
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "length observation operand was unavailable or not a sequence",
                );
                return true;
            };
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(
                    &output.identity,
                    ExecutionValue::Integer {
                        value: elements.len() as i128,
                        ty: IntegerType {
                            bits: 64,
                            signed: false,
                        },
                    },
                );
            }
        }
        SsaInstructionKind::ViewConstruct {
            source_bound: _,
            view_bound,
        } => {
            let crate::SequenceBound::UpTo(capacity) = view_bound else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "view construction must produce an UpTo-bounded view",
                );
                return true;
            };
            let Some(input_slot) = input_slots.first() else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "view construction source was unavailable or not a sequence",
                );
                return true;
            };
            let Some(ExecutionValue::Sequence { values: source }) = values.get_slot(*input_slot)
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "view construction source was unavailable or not a sequence",
                );
                return true;
            };
            let (Some(start), Some(end)) = (
                ssa_integer_operand(input_slots, values, 1),
                ssa_integer_operand(input_slots, values, 2),
            ) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "view range endpoints were unavailable or not u64 values",
                );
                return true;
            };
            if start < 0 || end < 0 || end < start {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    instruction_identity(instruction),
                    "view range is not a valid half-open range",
                );
                return true;
            }
            if end as u128 > source.len() as u128 {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    instruction_identity(instruction),
                    "view range end exceeds the source length",
                );
                return true;
            }
            if (end - start) as u128 > u128::from(*capacity) {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    instruction_identity(instruction),
                    "view range exceeds the declared view capacity",
                );
                return true;
            }
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(
                    &output.identity,
                    ExecutionValue::Sequence {
                        values: source[start as usize..end as usize].to_vec().into(),
                    },
                );
            }
        }
        SsaInstructionKind::ViewNarrow {
            source_cap: _,
            new_cap,
        } => {
            let Some(input_slot) = input_slots.first() else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "view narrowing source was unavailable or not a sequence",
                );
                return true;
            };
            let Some(ExecutionValue::Sequence { values: source }) = values.get_slot(*input_slot)
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "view narrowing source was unavailable or not a sequence",
                );
                return true;
            };
            if source.len() as u128 > u128::from(*new_cap) {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    instruction_identity(instruction),
                    format!(
                        "view span {} exceeds the narrowed capacity {new_cap}",
                        source.len()
                    ),
                );
                return true;
            }
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(
                    &output.identity,
                    ExecutionValue::Sequence {
                        values: source.clone(),
                    },
                );
            }
        }
        SsaInstructionKind::FiniteConstruct {
            type_identity,
            variant_identity,
            discriminant,
            payload_fields,
        } => {
            if let Some(output) = instruction.outputs.first() {
                let mut payload = Vec::new();
                let mut available = true;
                for (index, field) in payload_fields.iter().enumerate() {
                    match input_slots
                        .get(index)
                        .and_then(|slot| values.get_slot(*slot))
                    {
                        Some(value) => payload.push((field.clone(), value.clone())),
                        None => available = false,
                    }
                }
                if !available || instruction.inputs.len() != payload_fields.len() {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "finite constructor payload operand was unavailable",
                    );
                    return true;
                }
                values.insert_ref(
                    &output.identity,
                    ExecutionValue::Finite {
                        type_identity: type_identity.clone(),
                        variant_identity: variant_identity.clone(),
                        discriminant: *discriminant,
                        payload: payload.into(),
                    },
                );
            }
        }
        SsaInstructionKind::FinitePayloadProject {
            type_identity,
            variant_identity,
            discriminant,
            field,
        } => {
            let Some(ExecutionValue::Finite {
                type_identity: actual_type,
                variant_identity: actual_variant,
                discriminant: actual_discriminant,
                payload,
            }) = input_slots.first().and_then(|slot| values.get_slot(*slot))
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "payload projection operand was unavailable or not a finite value",
                );
                return true;
            };
            if actual_type != type_identity
                || actual_variant != variant_identity
                || actual_discriminant != discriminant
            {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "payload projection operand has an invalid type/variant/discriminant",
                );
                return true;
            }
            match payload.iter().find(|(name, _)| name == field) {
                Some((_, value)) => {
                    if let Some(output) = instruction.outputs.first() {
                        let output_identity = &output.identity;
                        values.insert_ref(output_identity, value.clone());
                    }
                }
                None => {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        format!("payload projection field {field:?} was not carried by the value"),
                    );
                    return true;
                }
            }
        }
        SsaInstructionKind::FiniteIsVariant {
            type_identity,
            variant_identity,
            discriminant,
        } => {
            let Some(ExecutionValue::Finite {
                type_identity: actual_type,
                variant_identity: actual_variant,
                discriminant: actual_discriminant,
                ..
            }) = input_slots.first().and_then(|slot| values.get_slot(*slot))
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "finite variant test operand was unavailable",
                );
                return true;
            };
            if actual_type != type_identity
                || !crate::execution::valid_finite_value(
                    program,
                    actual_type,
                    actual_variant,
                    *actual_discriminant,
                )
            {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "finite value has an invalid type/variant/discriminant",
                );
                return true;
            }
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(
                    &output.identity,
                    ExecutionValue::Boolean {
                        value: actual_variant == variant_identity
                            && actual_discriminant == discriminant,
                    },
                );
            }
        }
        SsaInstructionKind::Call { .. } => {
            let call_started = profile.mark();
            let Some(prepared) = prepared else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "SSA call preparation is unavailable",
                );
                return true;
            };
            let Some(call_target) = call_target else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "SSA call target does not exist",
                );
                return true;
            };
            let Some(program_index) = call_target.program_index else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "SSA call target semantic function does not exist",
                );
                return true;
            };
            let program_callee = &program.functions[program_index];
            let Some(prepared_callee) = prepared.functions.get(call_target.prepared_index) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "SSA call target preparation is unavailable",
                );
                return true;
            };
            let callee = &module.functions[prepared_callee.module_index];
            let Some(arguments) = input_slots
                .iter()
                .map(|input_slot| {
                    values
                        .get_slot(*input_slot)
                        .cloned()
                        .map(|value| ForwardedSsaArgument {
                            value,
                            validated: profile.reuse_validated_inputs
                                && call_target.arguments_type_match
                                && values.validated_slot(*input_slot),
                        })
                })
                .collect::<Option<Vec<_>>>()
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "SSA call operands were unavailable",
                );
                return true;
            };
            if request.step_budget.saturating_sub(result.steps) == 0 {
                result.fail(
                    ExecutionStatus::BudgetExhausted,
                    instruction_identity(instruction),
                    "execution step budget exhausted before SSA call",
                );
                return true;
            }
            if profile.enabled {
                profile.nested_calls += 1;
            }
            RuntimeProfile::add_elapsed(&mut profile.nested_call_setup_ns, call_started);
            let nested_execution_started = profile.mark();
            let nested = execute_prepared_function(
                program,
                module,
                prepared,
                callee,
                prepared_callee,
                request,
                FrameTarget {
                    module: program_callee.identity_namespace(&program.module),
                    function: &program_callee.name,
                },
                Some(arguments),
                result,
                call_depth + 1,
                trace_limit,
                provider_runtime,
                process_runtime,
                profile,
            );
            RuntimeProfile::add_elapsed(
                &mut profile.nested_call_execution_ns,
                nested_execution_started,
            );
            let merge_started = profile.mark();
            RuntimeProfile::add_elapsed(&mut profile.nested_call_merge_ns, merge_started);
            let Some(returned_values) = nested else {
                return true;
            };
            let Some(returned) = returned_values.first().cloned() else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    "SSA callee returned no value",
                );
                return true;
            };
            if let Some(output) = instruction.outputs.first() {
                values.insert_ref(&output.identity, returned);
            }
        }
        SsaInstructionKind::Effect => {
            if !matches!(request.policy.effects, crate::EffectExecutionPolicy::Record) {
                result.fail(ExecutionStatus::Unsupported, instruction_identity(instruction), "effect execution requires explicit record policy; no external side effect was performed");
                return true;
            }
            for effect in &instruction.effects {
                let declared = declared_effect(program, frame_target.function, effect);
                result.effects.push(ExecutionEffectEvent {
                    operation: instruction_identity(instruction).unwrap_or_else(|| effect.clone()),
                    kind: declared
                        .as_ref()
                        .map(|effect| effect.kind.clone())
                        .unwrap_or_else(|| format!("effect:{}", effect.0)),
                    target: declared
                        .as_ref()
                        .map(|effect| effect.target.clone())
                        .unwrap_or_else(|| effect.0.clone()),
                    capability: declared
                        .as_ref()
                        .map(|effect| effect.capability.clone())
                        .or_else(|| {
                            instruction
                                .capability_uses
                                .first()
                                .map(|use_| use_.capability.0.clone())
                        })
                        .unwrap_or_default(),
                    // Record-only observations realize nothing.
                    provenance: None,
                });
            }
        }
        SsaInstructionKind::HostCall {
            capability,
            operation,
        } => {
            // Host-realized value-producing operation, mirroring the body
            // reference executor (HARNESS-PRESSURE-004/005/006). Same
            // fail-closed discipline: explicit realize policy, explicit
            // grant for the declared capability, bounded operand views
            // (or a host clock observation for `clock_read`), recorded
            // provenance.
            if crate::host_call_arity(operation).is_none() {
                result.fail(
                    ExecutionStatus::Unsupported,
                    instruction_identity(instruction),
                    format!("unknown host operation {operation:?}; fail closed"),
                );
                return true;
            }
            // Observation versus realization, mirroring the body
            // reference executor: `Record` observes mutating intents
            // without performing them; only `Realize` mutates.
            let observing = matches!(request.policy.effects, crate::EffectExecutionPolicy::Record);
            if !observing
                && !matches!(
                    request.policy.effects,
                    crate::EffectExecutionPolicy::Realize
                )
            {
                result.fail(ExecutionStatus::Unsupported, instruction_identity(instruction), "host call requires the explicit realize policy with a matching grant; no external access was performed");
                return true;
            }
            // Provider admission is a distinct authority from ordinary host
            // grants. Once the caller supplies an admitted provider
            // registry, the provider-call capability is fulfilled by that
            // identity-keyed registry; it must not be forgeable by adding a
            // string-only host grant. Other host operations retain the
            // ordinary explicit-grant requirement.
            let admitted_provider_grant = HostGrant {
                capability: capability.clone(),
                locator: "admitted-provider".to_owned(),
                bytes: Vec::new(),
            };
            let grant = if operation == "provider_call" && provider_runtime.is_some() {
                &admitted_provider_grant
            } else {
                let Some(grant) = request
                    .host_grants
                    .iter()
                    .find(|grant| grant.capability == *capability)
                else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        format!("no host grant for capability {capability:?}; declared authority was not fulfilled"),
                    );
                    return true;
                };
                grant
            };
            let limit = crate::execution::host_grant_limit(operation);
            if grant.bytes.len() > limit {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    instruction_identity(instruction),
                    format!(
                        "host grant for capability {capability:?} exceeds the {}-byte bound",
                        limit
                    ),
                );
                return true;
            }
            if matches!(
                operation.as_str(),
                "fs_list_files"
                    | "fs_list_count"
                    | "fs_entry_name_at"
                    | "fs_entry_kind_at"
                    | "fs_entry_size_at"
                    | "fs_entry_mtime_at"
                    | "fs_generation"
                    | "fs_read_bytes_at"
            ) {
                match crate::fs_resource::fs_read_by(operation, grant, &instruction.inputs, values)
                {
                    Ok((value, effect)) => {
                        // Success stores the value and records the effect,
                        // then returns `false` (continue with the next
                        // instruction): falling through would re-enter the
                        // host-call chain below and let the `blob_read`
                        // default overwrite this value.
                        if let Some(output) = instruction.outputs.first() {
                            values.insert_ref(&output.identity, value);
                        }
                        result.effects.push(ExecutionEffectEvent {
                            operation: instruction_identity(instruction).unwrap_or_else(|| {
                                crate::identity::SemanticId(format!("host-call:{capability}"))
                            }),
                            kind: effect.kind,
                            target: effect.target,
                            capability: capability.clone(),
                            provenance: Some(effect.provenance),
                        });
                        return false;
                    }
                    Err(crate::fs_resource::FsFail::InvalidRequest(reason)) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            instruction_identity(instruction),
                            reason,
                        );
                        return true;
                    }
                    Err(crate::fs_resource::FsFail::RuntimeFailure(reason)) => {
                        result.fail(
                            ExecutionStatus::RuntimeFailure,
                            instruction_identity(instruction),
                            reason,
                        );
                        return true;
                    }
                }
            }
            if matches!(
                operation.as_str(),
                "fs_create_file"
                    | "fs_write_bytes_at"
                    | "fs_append_bytes_at"
                    | "fs_mkdir"
                    | "fs_delete_at"
                    | "fs_rename_at"
                    | "fs_sync_at"
            ) {
                // Granted-filesystem mutations (Tranche A), mirroring the
                // body reference executor arm-for-arm: same grant
                // matching, same scalar/view split through
                // `fs_view_positions`, same realization, same intent-only
                // path under `Record`, so the layered
                // `check-backend-execution` comparison agrees.
                let arity = crate::host_call_arity(operation).unwrap_or(0);
                let view_positions = crate::fs_resource::fs_view_positions(operation);
                let mut ints: Vec<u64> = Vec::new();
                let mut views: Vec<Vec<u8>> = Vec::new();
                for position in 0..arity {
                    if view_positions.contains(&position) {
                        let Some(view) = instruction.inputs.get(position).and_then(|input| {
                            crate::execution::host_view_bytes(values.get(input)?)
                        }) else {
                            result.fail(
                                ExecutionStatus::InvalidRequest,
                                instruction_identity(instruction),
                                format!(
                                    "{operation} requires byte-view operands at view positions, not a non-view value"
                                ),
                            );
                            return true;
                        };
                        views.push(view);
                    } else {
                        let Some(arg) =
                            crate::fs_resource::host_u64_by(&instruction.inputs, values, position)
                        else {
                            result.fail(
                                ExecutionStatus::InvalidRequest,
                                instruction_identity(instruction),
                                format!(
                                    "{operation} requires u64 index/offset operands, not a non-u64 value"
                                ),
                            );
                            return true;
                        };
                        ints.push(arg);
                    }
                }
                let intent_only = observing;
                debug_assert!(crate::execution::host_operation_mutates(operation));
                match crate::fs_resource::fs_mutate(operation, grant, &ints, &views, !intent_only) {
                    Ok((value, effect)) => {
                        if let Some(output) = instruction.outputs.first() {
                            values.insert_ref(&output.identity, value);
                        }
                        result.effects.push(ExecutionEffectEvent {
                            operation: instruction_identity(instruction).unwrap_or_else(|| {
                                crate::identity::SemanticId(format!("host-call:{capability}"))
                            }),
                            kind: effect.kind,
                            target: effect.target,
                            capability: capability.clone(),
                            provenance: (!intent_only).then_some(effect.provenance),
                        });
                        return false;
                    }
                    Err(crate::fs_resource::FsFail::InvalidRequest(reason)) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            instruction_identity(instruction),
                            reason,
                        );
                        return true;
                    }
                    Err(crate::fs_resource::FsFail::RuntimeFailure(reason)) => {
                        result.fail(
                            ExecutionStatus::RuntimeFailure,
                            instruction_identity(instruction),
                            reason,
                        );
                        return true;
                    }
                }
            }
            if operation == "provider_call" {
                let Some(output) = instruction.outputs.first() else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "provider_call has no result binding",
                    );
                    return true;
                };
                let provider_identity = match crate::execution::structured_view_operand_ssa(
                    &instruction.inputs,
                    values,
                    0,
                    32,
                    "provider identity",
                ) {
                    Ok(provider_identity) if provider_identity.len() == 32 => provider_identity,
                    Ok(_) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            instruction_identity(instruction),
                            "provider identity must be exactly 32 bytes",
                        );
                        return true;
                    }
                    Err(reason) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            instruction_identity(instruction),
                            reason,
                        );
                        return true;
                    }
                };
                let Some(argument_input) = instruction.inputs.get(1) else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "provider_call request operand is missing",
                    );
                    return true;
                };
                let Some(argument) = values.get(argument_input).cloned() else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "provider_call request value is unavailable",
                    );
                    return true;
                };
                let Some(provider_runtime) = provider_runtime else {
                    result.fail(
                        ExecutionStatus::Unsupported,
                        instruction_identity(instruction),
                        "provider_call requires an admitted provider runtime",
                    );
                    return true;
                };
                let remaining = request.step_budget.saturating_sub(result.steps);
                if remaining == 0 {
                    result.fail(
                        ExecutionStatus::BudgetExhausted,
                        instruction_identity(instruction),
                        "execution step budget exhausted before provider_call",
                    );
                    return true;
                }
                let invocation = match provider_runtime.invoke(
                    &provider_identity,
                    argument,
                    &output.ty,
                    remaining,
                ) {
                    Ok(invocation) => invocation,
                    Err(reason) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            instruction_identity(instruction),
                            format!("provider_call refused: {reason}"),
                        );
                        return true;
                    }
                };
                if !crate::execution::value_matches_type(program, &invocation.value, &output.ty) {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "admitted provider returned a value outside the declared result type",
                    );
                    return true;
                }
                values.insert_ref(&output.identity, invocation.value);
                result.effects.push(ExecutionEffectEvent {
                    operation: instruction_identity(instruction).unwrap_or_else(|| {
                        crate::identity::SemanticId(format!("host-call:{capability}"))
                    }),
                    kind: "provider_call".to_owned(),
                    target: format!(
                        "mncs:provider:{}",
                        provider_identity
                            .iter()
                            .map(|byte| format!("{byte:02x}"))
                            .collect::<String>()
                    ),
                    capability: capability.clone(),
                    provenance: None,
                });
                result.effects.extend(invocation.effects);
                return false;
            }
            if operation == "structured_encode" {
                let input = instruction
                    .inputs
                    .first()
                    .and_then(|id| value_types.get(id).zip(values.get(id)));
                let (Some(output), Some((ty, value))) = (instruction.outputs.first(), input) else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "missing structured_encode binding".to_owned(),
                    );
                    return true;
                };
                match crate::structured::encode_pages(program, ty, value) {
                    Ok(value) => {
                        values.insert_ref(&output.identity, value);
                        return false;
                    }
                    Err(reason) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            instruction_identity(instruction),
                            reason,
                        );
                        return true;
                    }
                }
            }
            if operation == "structured_decode" || operation == "structured_decode_project" {
                let Some(output) = instruction.outputs.first() else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "missing structured_decode result".to_owned(),
                    );
                    return true;
                };
                let pages = instruction.inputs.first().and_then(|id| values.get(id));
                let pointer = crate::execution::structured_view_operand_ssa(
                    &instruction.inputs,
                    values,
                    1,
                    1024,
                    "JSON pointer",
                );
                let policy = (operation == "structured_decode_project").then(|| {
                    crate::execution::structured_view_operand_ssa(
                        &instruction.inputs,
                        values,
                        2,
                        crate::structured::STRUCTURED_PROJECTION_MAX_BYTES,
                        "projection policy",
                    )
                });
                match crate::structured::decode_pages(program, &output.ty, pages, pointer, policy) {
                    Ok(value) => {
                        values.insert_ref(&output.identity, value);
                        return false;
                    }
                    Err(reason) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            instruction_identity(instruction),
                            reason,
                        );
                        return true;
                    }
                }
            }
            if matches!(
                operation.as_str(),
                "structured_read" | "structured_read_identity" | "structured_project"
            ) {
                let Some(output) = instruction.outputs.first() else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "structured_read has no result binding",
                    );
                    return true;
                };
                let path = match crate::execution::structured_view_operand_ssa(
                    &instruction.inputs,
                    values,
                    0,
                    crate::structured::STRUCTURED_PATH_MAX_BYTES,
                    "artifact path",
                ) {
                    Ok(path) => path,
                    Err(reason) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            instruction_identity(instruction),
                            reason,
                        );
                        return true;
                    }
                };
                let schema = match crate::execution::structured_view_operand_ssa(
                    &instruction.inputs,
                    values,
                    1,
                    crate::structured::STRUCTURED_SCHEMA_MAX_BYTES,
                    "schema",
                ) {
                    Ok(schema) => schema,
                    Err(reason) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            instruction_identity(instruction),
                            reason,
                        );
                        return true;
                    }
                };
                let extension_policy = if operation != "structured_read" {
                    match crate::execution::structured_view_operand_ssa(
                        &instruction.inputs,
                        values,
                        2,
                        if operation == "structured_project" {
                            crate::structured::STRUCTURED_PROJECTION_MAX_BYTES
                        } else {
                            256
                        },
                        "structured read policy",
                    ) {
                        Ok(policy) => Some(policy),
                        Err(reason) => {
                            result.fail(
                                ExecutionStatus::InvalidRequest,
                                instruction_identity(instruction),
                                reason,
                            );
                            return true;
                        }
                    }
                } else {
                    None
                };
                let read = extension_policy.as_deref().map_or_else(
                    || {
                        crate::structured::structured_read_value(
                            program, &output.ty, grant, &path, &schema,
                        )
                    },
                    |policy| {
                        if operation == "structured_project" {
                            crate::structured::structured_project_value(
                                program, &output.ty, grant, &path, &schema, policy,
                            )
                        } else {
                            crate::structured::structured_read_identity_value(
                                program, &output.ty, grant, &path, &schema, policy,
                            )
                        }
                    },
                );
                match read {
                    Ok((value, effect)) => {
                        values.insert_ref(&output.identity, value);
                        result.effects.push(ExecutionEffectEvent {
                            operation: instruction_identity(instruction).unwrap_or_else(|| {
                                crate::identity::SemanticId(format!("host-call:{capability}"))
                            }),
                            kind: effect.kind,
                            target: effect.target,
                            capability: capability.clone(),
                            provenance: Some(effect.provenance),
                        });
                        return false;
                    }
                    Err(crate::structured::StructuredFail::InvalidRequest(reason)) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            instruction_identity(instruction),
                            reason,
                        );
                        return true;
                    }
                    Err(crate::structured::StructuredFail::RuntimeFailure(reason)) => {
                        result.fail(
                            ExecutionStatus::RuntimeFailure,
                            instruction_identity(instruction),
                            reason,
                        );
                        return true;
                    }
                }
            }
            if operation == "structured_write" || operation == "structured_publish" {
                let Some(output) = instruction.outputs.first() else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "structured_write has no result binding",
                    );
                    return true;
                };
                let Some(value_input) = instruction.inputs.get(2) else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "structured_write has no value operand",
                    );
                    return true;
                };
                let Some(value_type) = value_types.get(value_input) else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "structured_write value type is unavailable",
                    );
                    return true;
                };
                let Some(value) = values.get(value_input).cloned() else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "structured_write value is unavailable",
                    );
                    return true;
                };
                let path = match crate::execution::structured_view_operand_ssa(
                    &instruction.inputs,
                    values,
                    0,
                    crate::structured::STRUCTURED_PATH_MAX_BYTES,
                    "artifact path",
                ) {
                    Ok(path) => path,
                    Err(reason) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            instruction_identity(instruction),
                            reason,
                        );
                        return true;
                    }
                };
                let schema = match crate::execution::structured_view_operand_ssa(
                    &instruction.inputs,
                    values,
                    1,
                    crate::structured::STRUCTURED_SCHEMA_MAX_BYTES,
                    "schema",
                ) {
                    Ok(schema) => schema,
                    Err(reason) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            instruction_identity(instruction),
                            reason,
                        );
                        return true;
                    }
                };
                let publication = if operation == "structured_publish" {
                    let pointer = crate::execution::structured_view_operand_ssa(
                        &instruction.inputs,
                        values,
                        3,
                        1024,
                        "JSON pointer",
                    );
                    crate::structured::publish_pages(
                        grant, &path, &schema, &value, pointer, !observing,
                    )
                } else {
                    crate::structured::structured_write_value(
                        program, value_type, &value, grant, &path, &schema, !observing,
                    )
                };
                match publication {
                    Ok((returned, effect)) => {
                        values.insert_ref(&output.identity, returned);
                        result.effects.push(ExecutionEffectEvent {
                            operation: instruction_identity(instruction).unwrap_or_else(|| {
                                crate::identity::SemanticId(format!("host-call:{capability}"))
                            }),
                            kind: effect.kind,
                            target: effect.target,
                            capability: capability.clone(),
                            provenance: (!observing).then_some(effect.provenance),
                        });
                        return false;
                    }
                    Err(crate::structured::StructuredFail::InvalidRequest(reason)) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            instruction_identity(instruction),
                            reason,
                        );
                        return true;
                    }
                    Err(crate::structured::StructuredFail::RuntimeFailure(reason)) => {
                        result.fail(
                            ExecutionStatus::RuntimeFailure,
                            instruction_identity(instruction),
                            reason,
                        );
                        return true;
                    }
                }
            }
            if matches!(
                operation.as_str(),
                "process_start" | "process_observe" | "process_cancel" | "process_reap"
            ) {
                if observing {
                    result.fail(
                        ExecutionStatus::Unsupported,
                        instruction_identity(instruction),
                        "owned process lifecycle requires the explicit realize policy",
                    );
                    return true;
                }
                let Some(argument) = instruction
                    .inputs
                    .first()
                    .and_then(|input| values.get(input))
                else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        format!("{operation} requires one typed process argument"),
                    );
                    return true;
                };
                let Some(output) = instruction.outputs.first() else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        format!("{operation} has no result binding"),
                    );
                    return true;
                };
                let returned = if operation == "process_start" {
                    let owned_request =
                        match crate::execution::process_request_from_value(program, argument) {
                            Ok(request) => request,
                            Err(reason) => {
                                result.fail(
                                    ExecutionStatus::InvalidRequest,
                                    instruction_identity(instruction),
                                    reason,
                                );
                                return true;
                            }
                        };
                    let target = owned_request.process.program.clone();
                    if !grant.locator.is_empty() && grant.locator != target {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            instruction_identity(instruction),
                            "process capability grant does not authorize the requested executable",
                        );
                        return true;
                    }
                    let (token, has_handle, observation, detail) = if let Some(runtime) =
                        process_runtime
                    {
                        match runtime.start(owned_request) {
                                Ok((handle, observation)) => {
                                    (handle.opaque_token(), true, observation, String::new())
                                }
                                Err(crate::process_runtime::ProcessRuntimeError::Invalid(reason)) => {
                                    result.fail(
                                        ExecutionStatus::InvalidRequest,
                                        instruction_identity(instruction),
                                        reason,
                                    );
                                    return true;
                                }
                                Err(crate::process_runtime::ProcessRuntimeError::Limit(reason)) => (
                                    [0; 32],
                                    false,
                                    crate::process_runtime::ProcessObservation::incomplete(
                                        crate::process_runtime::ProcessLifecycleStatus::ResourceExhausted,
                                    ),
                                    reason,
                                ),
                                Err(crate::process_runtime::ProcessRuntimeError::Unsupported(reason)) => (
                                    [0; 32],
                                    false,
                                    crate::process_runtime::ProcessObservation::incomplete(
                                        crate::process_runtime::ProcessLifecycleStatus::Unsupported,
                                    ),
                                    reason,
                                ),
                                Err(error) => (
                                    [0; 32],
                                    false,
                                    crate::process_runtime::ProcessObservation::incomplete(
                                        crate::process_runtime::ProcessLifecycleStatus::Unknown,
                                    ),
                                    error.to_string(),
                                ),
                            }
                    } else {
                        (
                            [0; 32],
                            false,
                            crate::process_runtime::ProcessObservation::incomplete(
                                crate::process_runtime::ProcessLifecycleStatus::Unsupported,
                            ),
                            "retained process lifecycle is unavailable in a one-shot session"
                                .to_owned(),
                        )
                    };
                    match crate::execution::process_start_result_value(
                        program,
                        &output.ty,
                        token,
                        has_handle,
                        &observation,
                    ) {
                        Ok(value) => {
                            result.effects.push(ExecutionEffectEvent {
                                operation: instruction_identity(instruction).unwrap_or_else(|| {
                                    SemanticId(format!("host-call:{capability}"))
                                }),
                                kind: "process_start".to_owned(),
                                target,
                                capability: capability.clone(),
                                provenance: Some(format!(
                                    "process:start:status={:?}:has_handle={has_handle}:detail={detail}",
                                    observation.status
                                )),
                            });
                            value
                        }
                        Err(reason) => {
                            result.fail(
                                ExecutionStatus::InvalidRequest,
                                instruction_identity(instruction),
                                reason,
                            );
                            return true;
                        }
                    }
                } else {
                    let handle = process_runtime.and_then(|runtime| {
                        crate::execution::process_handle_from_value(program, argument, runtime)
                            .ok()
                            .map(|handle| (runtime, handle))
                    });
                    let (target, observation) = if let Some((runtime, handle)) = handle {
                        let target = runtime
                            .program_for_handle(&handle)
                            .unwrap_or_else(|_| "unknown-owned-process".to_owned());
                        if !grant.locator.is_empty() && grant.locator != target {
                            result.fail(
                                ExecutionStatus::InvalidRequest,
                                instruction_identity(instruction),
                                "process capability grant does not authorize the owned executable",
                            );
                            return true;
                        }
                        let observation = match operation.as_str() {
                            "process_observe" => runtime.observe(&handle),
                            "process_cancel" => runtime.request_cancel(&handle),
                            "process_reap" => runtime.wait(&handle),
                            _ => unreachable!(),
                        }
                        .unwrap_or_else(|_| {
                            crate::process_runtime::ProcessObservation::incomplete(
                                crate::process_runtime::ProcessLifecycleStatus::Unknown,
                            )
                        });
                        (target, observation)
                    } else {
                        (
                            "unknown-owned-process".to_owned(),
                            crate::process_runtime::ProcessObservation::incomplete(
                                crate::process_runtime::ProcessLifecycleStatus::Unknown,
                            ),
                        )
                    };
                    match crate::execution::process_observation_value(
                        program,
                        &output.ty,
                        &observation,
                    ) {
                        Ok(value) => {
                            result.effects.push(ExecutionEffectEvent {
                                operation: instruction_identity(instruction).unwrap_or_else(|| {
                                    SemanticId(format!("host-call:{capability}"))
                                }),
                                kind: operation.clone(),
                                target,
                                capability: capability.clone(),
                                provenance: Some(format!(
                                    "process:{operation}:status={:?}:cleanup={:?}",
                                    observation.status, observation.cleanup_complete
                                )),
                            });
                            value
                        }
                        Err(reason) => {
                            result.fail(
                                ExecutionStatus::InvalidRequest,
                                instruction_identity(instruction),
                                reason,
                            );
                            return true;
                        }
                    }
                };
                values.insert_ref(&output.identity, returned);
                return false;
            }
            if operation == "process_run" {
                if observing {
                    result.fail(
                        ExecutionStatus::Unsupported,
                        instruction_identity(instruction),
                        "process_run requires the explicit realize policy; record-only validation never spawns a process",
                    );
                    return true;
                }
                let Some(request_value) = instruction
                    .inputs
                    .first()
                    .and_then(|input| values.get(input))
                else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "process_run requires one typed process request",
                    );
                    return true;
                };
                let process_request =
                    match crate::execution::process_request_from_value(program, request_value) {
                        Ok(request) => request,
                        Err(reason) => {
                            result.fail(
                                ExecutionStatus::InvalidRequest,
                                instruction_identity(instruction),
                                reason,
                            );
                            return true;
                        }
                    };
                let program_name = process_request.process.program.clone();
                if !grant.locator.is_empty() && grant.locator != program_name {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "process capability grant does not authorize the requested executable",
                    );
                    return true;
                }
                let temporary_runtime = process_runtime
                    .is_none()
                    .then(crate::process_runtime::ProcessRuntime::new);
                let runtime = process_runtime
                    .or(temporary_runtime.as_ref())
                    .expect("one of the process runtimes is present");
                let process_result = match runtime.start(process_request) {
                    Ok((handle, _)) => match runtime.wait(&handle) {
                        Ok(observation) if observation.cleanup_complete == Some(true) => {
                            crate::process::ProcessResult {
                                status: crate::process::ExitStatus {
                                    code: observation.exit_code,
                                    success: observation.status
                                        == crate::process_runtime::ProcessLifecycleStatus::Exited
                                        && observation.exit_code == Some(0),
                                },
                                stdout: observation.stdout,
                                stderr: observation.stderr,
                                stdout_truncated: observation.stdout_truncated,
                                stderr_truncated: observation.stderr_truncated,
                                timed_out: observation.deadline_exceeded,
                                duration_ms: observation.duration_ms,
                            }
                        }
                        Ok(_) => {
                            result.fail(
                                ExecutionStatus::Unsupported,
                                instruction_identity(instruction),
                                "process completion or cleanup could not be established",
                            );
                            return true;
                        }
                        Err(error) => {
                            result.fail(
                                ExecutionStatus::Unsupported,
                                instruction_identity(instruction),
                                error.to_string(),
                            );
                            return true;
                        }
                    },
                    Err(crate::process_runtime::ProcessRuntimeError::Invalid(reason))
                    | Err(crate::process_runtime::ProcessRuntimeError::Limit(reason)) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            instruction_identity(instruction),
                            reason,
                        );
                        return true;
                    }
                    Err(error) => {
                        result.fail(
                            ExecutionStatus::Unsupported,
                            instruction_identity(instruction),
                            error.to_string(),
                        );
                        return true;
                    }
                };
                let Some(output) = instruction.outputs.first() else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "process_run has no result binding",
                    );
                    return true;
                };
                let returned = match crate::execution::process_result_value(
                    program,
                    &output.ty,
                    &process_result,
                ) {
                    Ok(returned) => returned,
                    Err(reason) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            instruction_identity(instruction),
                            reason,
                        );
                        return true;
                    }
                };
                values.insert_ref(&output.identity, returned);
                result.effects.push(ExecutionEffectEvent {
                    operation: instruction_identity(instruction).unwrap_or_else(|| {
                        crate::identity::SemanticId(format!("host-call:{capability}"))
                    }),
                    kind: "process_run".to_owned(),
                    target: program_name,
                    capability: capability.clone(),
                    provenance: Some(format!(
                        "process:exit={:?}:stdout_sha256:{}:stderr_sha256:{}",
                        process_result.status.code,
                        crate::canonical::sha256_hex(&process_result.stdout),
                        crate::canonical::sha256_hex(&process_result.stderr)
                    )),
                });
            } else if operation == "structured_digest" {
                let Some(operand_name) = instruction.inputs.first() else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "structured_digest requires one typed value operand",
                    );
                    return true;
                };
                let Some(operand) = values.get(operand_name) else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "structured_digest operand value is unavailable",
                    );
                    return true;
                };
                let Some(operand_type) = value_types.get(operand_name) else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "structured_digest operand type is unavailable",
                    );
                    return true;
                };
                let digest =
                    match crate::execution::structured_digest_value(program, operand_type, operand)
                    {
                        Ok(digest) => digest,
                        Err(reason) => {
                            result.fail(
                                ExecutionStatus::InvalidRequest,
                                instruction_identity(instruction),
                                reason,
                            );
                            return true;
                        }
                    };
                if let Some(output) = instruction.outputs.first() {
                    values.insert_ref(
                        &output.identity,
                        ExecutionValue::Sequence {
                            values: digest
                                .iter()
                                .map(|byte| ExecutionValue::Byte {
                                    value: i128::from(*byte),
                                })
                                .collect::<Vec<_>>()
                                .into(),
                        },
                    );
                }
                result.effects.push(ExecutionEffectEvent {
                    operation: instruction_identity(instruction).unwrap_or_else(|| {
                        crate::identity::SemanticId(format!("host-call:{capability}"))
                    }),
                    kind: "structured_digest".to_owned(),
                    target: "canonical-value".to_owned(),
                    capability: capability.clone(),
                    provenance: Some(format!("sha256:{}", crate::canonical::sha256_hex(&digest))),
                });
            } else if operation == "clock_read" {
                let Some(millis) = crate::execution::host_epoch_millis() else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "host clock is unavailable; no instant was observed",
                    );
                    return true;
                };
                if let Some(output) = instruction.outputs.first() {
                    values.insert_ref(
                        &output.identity,
                        ExecutionValue::Integer {
                            value: millis as i128,
                            ty: IntegerType {
                                bits: 64,
                                signed: false,
                            },
                        },
                    );
                }
                result.effects.push(ExecutionEffectEvent {
                    operation: instruction_identity(instruction).unwrap_or_else(|| {
                        crate::identity::SemanticId(format!("host-call:{capability}"))
                    }),
                    kind: "clock_read".to_owned(),
                    target: operation.clone(),
                    capability: capability.clone(),
                    provenance: Some("host-clock:wall".to_owned()),
                });
            } else if operation == "sha256_digest" || operation == "sha256_pages" {
                let Some(digest) = instruction
                    .inputs
                    .first()
                    .and_then(|id| values.get(id))
                    .and_then(|v| crate::execution::digest_operand(v, operation == "sha256_pages"))
                else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        format!("{operation} received an invalid byte sequence"),
                    );
                    return true;
                };
                if let Some(output) = instruction.outputs.first() {
                    values.insert_ref(
                        &output.identity,
                        ExecutionValue::Sequence {
                            values: digest
                                .iter()
                                .map(|byte| ExecutionValue::Byte {
                                    value: i128::from(*byte),
                                })
                                .collect::<Vec<_>>()
                                .into(),
                        },
                    );
                }
                result.effects.push(ExecutionEffectEvent {
                    operation: instruction_identity(instruction).unwrap_or_else(|| {
                        crate::identity::SemanticId(format!("host-call:{capability}"))
                    }),
                    kind: "sha256_digest".to_owned(),
                    target: operation.clone(),
                    capability: capability.clone(),
                    provenance: Some("crypto:sha256".to_owned()),
                });
            } else if operation == "ed25519_verify" {
                let view_at = |position: usize| {
                    instruction
                        .inputs
                        .get(position)
                        .and_then(|input| crate::execution::host_view_bytes(values.get(input)?))
                };
                let (Some(key_bytes), Some(message), Some(signature_bytes)) =
                    (view_at(0), view_at(1), view_at(2))
                else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "ed25519_verify requires byte-view public key, message, and signature",
                    );
                    return true;
                };
                let Some(valid) =
                    crate::execution::ed25519_verify_bytes(&key_bytes, &message, &signature_bytes)
                else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "ed25519_verify requires a 32-byte public key and a 64-byte signature",
                    );
                    return true;
                };
                if let Some(output) = instruction.outputs.first() {
                    values.insert_ref(&output.identity, ExecutionValue::Boolean { value: valid });
                }
                result.effects.push(ExecutionEffectEvent {
                    operation: instruction_identity(instruction).unwrap_or_else(|| {
                        crate::identity::SemanticId(format!("host-call:{capability}"))
                    }),
                    kind: "ed25519_verify".to_owned(),
                    target: operation.clone(),
                    capability: capability.clone(),
                    provenance: Some("crypto:ed25519".to_owned()),
                });
            } else if operation == "blob_append" {
                let view = instruction
                    .inputs
                    .first()
                    .and_then(|input| crate::execution::host_view_bytes(values.get(input)?));
                let Some(view) = view else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        instruction_identity(instruction),
                        "host_write requires one byte-view operand",
                    );
                    return true;
                };
                // Mutating intent observed without realizing under
                // `Record` (mirrors the body executor): authority and view
                // validated, would-be count returned, intent recorded with
                // absent provenance, file untouched.
                debug_assert!(crate::execution::host_operation_mutates(operation));
                let (appended, intent_only) = if observing {
                    (view.len() as u64, true)
                } else {
                    match crate::execution::append_grant_bytes(&grant.locator, &view) {
                        Ok(count) => (count, false),
                        Err(reason) => {
                            result.fail(
                                ExecutionStatus::RuntimeFailure,
                                instruction_identity(instruction),
                                reason,
                            );
                            return true;
                        }
                    }
                };
                if let Some(output) = instruction.outputs.first() {
                    values.insert_ref(
                        &output.identity,
                        ExecutionValue::Integer {
                            value: appended as i128,
                            ty: IntegerType {
                                bits: 64,
                                signed: false,
                            },
                        },
                    );
                }
                result.effects.push(ExecutionEffectEvent {
                    operation: instruction_identity(instruction).unwrap_or_else(|| {
                        crate::identity::SemanticId(format!("host-call:{capability}"))
                    }),
                    kind: "host_write".to_owned(),
                    target: operation.clone(),
                    capability: capability.clone(),
                    provenance: (!intent_only).then(|| {
                        format!(
                            "grant:{} sha256:{}",
                            grant.locator,
                            crate::canonical::sha256_hex(&view)
                        )
                    }),
                });
            } else {
                if let Some(output) = instruction.outputs.first() {
                    let delivered: Vec<ExecutionValue> = grant
                        .bytes
                        .iter()
                        .map(|byte| ExecutionValue::Byte {
                            value: *byte as i128,
                        })
                        .collect();
                    values.insert_ref(
                        &output.identity,
                        ExecutionValue::Sequence {
                            values: delivered.into(),
                        },
                    );
                }
                result.effects.push(ExecutionEffectEvent {
                    operation: instruction_identity(instruction).unwrap_or_else(|| {
                        crate::identity::SemanticId(format!("host-call:{capability}"))
                    }),
                    kind: "host_read".to_owned(),
                    target: operation.clone(),
                    capability: capability.clone(),
                    provenance: Some(format!(
                        "grant:{} sha256:{}",
                        grant.locator,
                        crate::canonical::sha256_hex(&grant.bytes)
                    )),
                });
            }
        }
        SsaInstructionKind::RuntimeCheck { .. } => {
            result.fail(
                ExecutionStatus::Unsupported,
                instruction_identity(instruction),
                "runtime checks have no executable condition in the current body representation",
            );
            return true;
        }
    }
    false
}

fn declared_effect(
    program: &Program,
    _function_name: &str,
    identity: &SemanticId,
) -> Option<crate::Effect> {
    program.functions.iter().find_map(|function| {
        function
            .effects
            .iter()
            .enumerate()
            .find_map(|(occurrence, effect)| {
                let canonical =
                    serde_json::to_string(&crate::canonical::canonical_effect(effect)).ok()?;
                let candidate = crate::identity::effect_id(
                    function.identity_namespace(&program.module),
                    &function.name,
                    &canonical,
                    occurrence,
                );
                (candidate == *identity).then(|| effect.clone())
            })
    })
}

/// Full ABI mismatch diagnostic: function/entrypoint identity, argument
/// position, expected SSA input type (name + canonical identity), and the
/// received value summary. Keeps the historical message prefix so existing
/// consumers keep matching.
fn abi_mismatch_reason(
    program: &Program,
    frame_target: FrameTarget<'_>,
    function: &SsaFunction,
    index: usize,
    expected: &BodyType,
    received: &ExecutionValue,
) -> String {
    let mut reason = format!(
        "argument does not match SSA input type: function {}::{} (ssa function {}), argument index {index}, expected {} ({}) but received {}",
        frame_target.module,
        frame_target.function,
        function.identity.0,
        expected.semantic_name(),
        expected.canonical_identity(),
        execution_value_summary(received)
    );
    // Name-based field mismatches carry the actionable detail: which field
    // disagrees and the expected-vs-received lists (WEB-P-011).
    if let Some(note) =
        aggregate_shape_note(program, received, expected, &format!("argument {index}"))
    {
        reason.push_str("; ");
        reason.push_str(&note);
    }
    reason
}

/// Field-identity detail for a rejected aggregate SSA argument, shared with
/// the reference interpreter so both paths diagnose identically.
fn aggregate_shape_note(
    program: &Program,
    value: &ExecutionValue,
    ty: &BodyType,
    path: &str,
) -> Option<String> {
    crate::value_contract::first_aggregate_mismatch(program, value, ty, path)
}

fn initialize_inputs<'a>(
    program: &Program,
    input_spec: SsaInputSpec<'a>,
    request: &crate::ExecutionRequest,
    frame_target: FrameTarget<'_>,
    result: &mut SsaExecutionResult,
    owned_arguments: Option<Vec<ForwardedSsaArgument>>,
    profile: &mut RuntimeProfile,
) -> Option<ValueMap<'a>> {
    let SsaInputSpec {
        function,
        input_types,
        value_slots,
    } = input_spec;
    let argument_count = owned_arguments
        .as_ref()
        .map_or(request.arguments.len(), Vec::len);
    if function.inputs.len() != argument_count {
        result.fail(
            ExecutionStatus::InvalidRequest,
            None,
            "argument count does not match SSA inputs",
        );
        return None;
    }
    let mut owned_arguments =
        owned_arguments.map(|arguments| arguments.into_iter().map(Some).collect::<Vec<_>>());
    let value_map_started = profile.mark();
    let mut values = ValueMap::new(value_slots);
    let value_map_init_ns = value_map_started.map_or(0, |started| started.elapsed().as_nanos());
    let mut validation_ns = 0;
    let mut normalization_ns = 0;
    let mut reused_validated_arguments = 0;
    for (index, input) in function.inputs.iter().enumerate() {
        let ty = input_types.get(index)?;
        if owned_arguments.is_some() {
            let argument = owned_arguments
                .as_ref()
                .and_then(|arguments| arguments.get(index).and_then(Option::as_ref))?;
            if argument.validated {
                reused_validated_arguments += 1;
            } else {
                let validation_started = profile.mark();
                if !value_matches_type(program, &argument.value, ty) {
                    let reason = abi_mismatch_reason(
                        program,
                        frame_target,
                        function,
                        index,
                        ty,
                        &argument.value,
                    );
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(input.identity.clone()),
                        reason,
                    );
                    return None;
                }
                validation_ns +=
                    validation_started.map_or(0, |started| started.elapsed().as_nanos());
                if let ExecutionValue::Finite {
                    type_identity,
                    variant_identity,
                    discriminant,
                    ..
                } = &argument.value
                {
                    if !crate::execution::valid_finite_value(
                        program,
                        type_identity,
                        variant_identity,
                        *discriminant,
                    ) {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            Some(input.identity.clone()),
                            "finite argument has an invalid variant/discriminant",
                        );
                        return None;
                    }
                }
            }
        } else {
            let argument = request.arguments.get(index)?;
            let validation_started = profile.mark();
            if !value_matches_type(program, argument, ty) {
                let reason =
                    abi_mismatch_reason(program, frame_target, function, index, ty, argument);
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(input.identity.clone()),
                    reason,
                );
                return None;
            }
            validation_ns += validation_started.map_or(0, |started| started.elapsed().as_nanos());
            if let ExecutionValue::Finite {
                type_identity,
                variant_identity,
                discriminant,
                ..
            } = argument
            {
                if !crate::execution::valid_finite_value(
                    program,
                    type_identity,
                    variant_identity,
                    *discriminant,
                ) {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(input.identity.clone()),
                        "finite argument has an invalid variant/discriminant",
                    );
                    return None;
                }
            }
        }
        let normalized = if owned_arguments.is_some() {
            let argument = owned_arguments.as_mut()?.get_mut(index)?.take()?;
            if argument.validated {
                argument.value
            } else {
                let normalization_started = profile.mark();
                let normalized = normalize_value_owned(program, Some(argument.value), ty)?;
                normalization_ns +=
                    normalization_started.map_or(0, |started| started.elapsed().as_nanos());
                normalized
            }
        } else {
            let argument = request.arguments.get(index)?;
            let normalization_started = profile.mark();
            let normalized = normalize_value(program, argument, ty)?;
            normalization_ns +=
                normalization_started.map_or(0, |started| started.elapsed().as_nanos());
            normalized
        };
        values.insert_ref_with_validation(&input.identity, normalized, true);
    }
    profile.record_frame_inputs(
        frame_target,
        FrameInputSample {
            arguments: argument_count,
            reused_validated_arguments,
            value_slots: value_slots.len(),
            value_map_init_ns,
            validation_ns,
            normalization_ns,
        },
    );
    Some(values)
}

fn normalize_value_owned(
    program: &Program,
    value: Option<ExecutionValue>,
    ty: &BodyType,
) -> Option<ExecutionValue> {
    let value = value?;
    match (&value, ty) {
        (ExecutionValue::Finite { type_identity, .. }, BodyType::Finite { identity, .. })
            if type_identity == identity =>
        {
            Some(value)
        }
        (ExecutionValue::Record { type_identity, .. }, BodyType::Record { identity, .. })
            if type_identity == identity =>
        {
            Some(value)
        }
        (ExecutionValue::Record { name, .. }, BodyType::Named(named)) if name == named => {
            Some(value)
        }
        _ => normalize_value(program, &value, ty),
    }
}

fn assign_block_arguments(
    function: &SsaFunction,
    block_indices: &BlockIndex,
    value_types: &HashMap<SemanticId, BodyType>,
    target: &SemanticId,
    arguments: &[SemanticId],
    reuse_validated_inputs: bool,
    values: &mut ValueMap,
) -> bool {
    let Some(block_index) = block_indices.get(target).copied() else {
        return false;
    };
    let Some(block) = function.blocks.get(block_index) else {
        return false;
    };
    if block.parameters.len() != arguments.len() {
        return false;
    }
    let Some(incoming) = arguments
        .iter()
        .zip(&block.parameters)
        .map(|(argument, parameter)| {
            let value = values.get(argument)?.clone();
            let same_type = value_types
                .get(argument)
                .zip(value_types.get(&parameter.identity))
                .is_some_and(|(source, target)| source == target);
            Some((
                value,
                reuse_validated_inputs && same_type && values.validated(argument),
            ))
        })
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    for (parameter, (value, validated)) in block.parameters.iter().zip(incoming) {
        values.insert_ref_with_validation(&parameter.identity, value, validated);
    }
    true
}

fn boolean_operands(input_slots: &[usize], values: &ValueMap) -> Option<(bool, bool)> {
    let [left, right] = input_slots else {
        return None;
    };
    let Some(ExecutionValue::Boolean { value: left }) = values.get_slot(*left) else {
        return None;
    };
    let Some(ExecutionValue::Boolean { value: right }) = values.get_slot(*right) else {
        return None;
    };
    Some((*left, *right))
}

fn float_operand(input_slots: &[usize], values: &ValueMap) -> Option<f64> {
    let [input] = input_slots else {
        return None;
    };
    let ExecutionValue::Float { bits, .. } = values.get_slot(*input)? else {
        return None;
    };
    Some(f64::from_bits(*bits))
}

fn float_operands(input_slots: &[usize], values: &ValueMap) -> Option<(f64, f64)> {
    let [left, right] = input_slots else {
        return None;
    };
    let ExecutionValue::Float { bits: left, .. } = values.get_slot(*left)? else {
        return None;
    };
    let ExecutionValue::Float { bits: right, .. } = values.get_slot(*right)? else {
        return None;
    };
    Some((f64::from_bits(*left), f64::from_bits(*right)))
}

fn integer_operands(input_slots: &[usize], values: &ValueMap) -> Option<(i128, i128)> {
    let [left, right] = input_slots else {
        return None;
    };
    let ExecutionValue::Integer { value: left, .. } = values.get_slot(*left)? else {
        return None;
    };
    let ExecutionValue::Integer { value: right, .. } = values.get_slot(*right)? else {
        return None;
    };
    Some((*left, *right))
}

fn byte_operands(input_slots: &[usize], values: &ValueMap) -> Option<(i128, i128)> {
    let [left, right] = input_slots else {
        return None;
    };
    let ExecutionValue::Byte { value: left } = values.get_slot(*left)? else {
        return None;
    };
    let ExecutionValue::Byte { value: right } = values.get_slot(*right)? else {
        return None;
    };
    Some((*left, *right))
}

fn byte_shift_operands(input_slots: &[usize], values: &ValueMap) -> Option<(i128, i128)> {
    let [left, right] = input_slots else {
        return None;
    };
    let ExecutionValue::Byte { value: left } = values.get_slot(*left)? else {
        return None;
    };
    let ExecutionValue::Integer { value: right, .. } = values.get_slot(*right)? else {
        return None;
    };
    if *right < 0 {
        return None;
    }
    Some((*left, *right))
}

fn ssa_integer_operand(input_slots: &[usize], values: &ValueMap, index: usize) -> Option<i128> {
    match values.get_slot(*input_slots.get(index)?)? {
        ExecutionValue::Integer { value, .. } => Some(*value),
        _ => None,
    }
}

fn ssa_vector_operands<'a>(
    input_slots: &[usize],
    values: &'a ValueMap,
) -> Option<(&'a [ExecutionValue], &'a [ExecutionValue])> {
    let ExecutionValue::Vector { values: left } = values.get_slot(*input_slots.first()?)? else {
        return None;
    };
    let ExecutionValue::Vector { values: right } = values.get_slot(*input_slots.get(1)?)? else {
        return None;
    };
    (left.len() == right.len()).then_some((left, right))
}

fn ssa_mask_operands<'a>(
    input_slots: &[usize],
    values: &'a ValueMap,
) -> Option<(&'a [bool], &'a [bool])> {
    let ExecutionValue::Mask { lanes: left } = values.get_slot(*input_slots.first()?)? else {
        return None;
    };
    let ExecutionValue::Mask { lanes: right } = values.get_slot(*input_slots.get(1)?)? else {
        return None;
    };
    (left.len() == right.len()).then_some((left, right))
}

fn constant_value(value: i128, ty: &BodyType) -> Option<ExecutionValue> {
    match ty.clone() {
        BodyType::Integer(integer)
            if integer.bits == 1 && !integer.signed && matches!(value, 0 | 1) =>
        {
            Some(ExecutionValue::Boolean { value: value == 1 })
        }
        BodyType::Integer(integer) if in_range(value, integer) => {
            Some(ExecutionValue::Integer { value, ty: integer })
        }
        BodyType::Bool if matches!(value, 0 | 1) => {
            Some(ExecutionValue::Boolean { value: value == 1 })
        }
        BodyType::Named(name) if name == "bool" && matches!(value, 0 | 1) => {
            Some(ExecutionValue::Boolean { value: value == 1 })
        }
        // Byte literals materialize through their unsigned 8-bit domain.
        BodyType::Byte if (0..=255).contains(&value) => Some(ExecutionValue::Byte { value }),
        _ => None,
    }
}

/// Rehydrates nominal leaves of an SSA input type against the module's
/// declarations. Current typed SSA already carries identity-bearing nominals;
/// this only affects legacy (pre-0.5) artifacts whose nominal references
/// survived normalization as `Named` spellings, resolving them through the
/// program exactly as declaration-time resolution would. Anything still
/// unresolvable stays `Named` for value matching to reject explicitly.
fn ssa_input_type(program: &Program, ty: &BodyType) -> BodyType {
    match ty {
        BodyType::Named(name) => BodyType::from_program(program, name),
        BodyType::Sequence { element, bound } => BodyType::Sequence {
            element: Box::new(ssa_input_type(program, element)),
            bound: bound.clone(),
        },
        BodyType::Vector { element, lanes } => BodyType::Vector {
            element: Box::new(ssa_input_type(program, element)),
            lanes: *lanes,
        },
        other => other.clone(),
    }
}

fn value_matches_type(program: &Program, value: &ExecutionValue, ty: &BodyType) -> bool {
    match (value, ty) {
        (ExecutionValue::Integer { value, ty: actual }, BodyType::Integer(expected)) => {
            actual == expected && in_range(*value, *expected)
        }
        (ExecutionValue::Boolean { .. }, BodyType::Bool) => true,
        (ExecutionValue::Boolean { .. }, BodyType::Named(name)) if name == "bool" => true,
        (ExecutionValue::Boolean { .. }, BodyType::Integer(integer)) => {
            integer.bits == 1 && !integer.signed
        }
        (
            ExecutionValue::Finite {
                type_identity,
                variant_identity,
                payload,
                ..
            },
            BodyType::Finite { identity, name },
        ) => {
            // Host-facing nominal resolution (P1-014): a name-spelled
            // request resolves to exactly the expected declaration. The
            // leniency profile below is unchanged.
            crate::execution::nominal_identity_matches(identity, name, type_identity)
                && finite_payload_matches(program, identity, variant_identity, payload)
        }
        (
            ExecutionValue::Record {
                type_identity,
                fields,
                ..
            },
            BodyType::Record { identity, name },
        ) => {
            crate::execution::nominal_identity_matches(identity, name, type_identity)
                && record_fields_match(program, identity, fields)
        }
        // Sequence spellings reconstructed without a program leave record
        // elements as Named; admit them when the value's record name matches.
        // Field order is still resolved by name downstream, so a known
        // declaration is shape-checked here as well.
        (ExecutionValue::Record { name, .. }, BodyType::Named(named)) if name == named => {
            match program.record_types.iter().find(|decl| &decl.name == named) {
                Some(declaration) => {
                    let ExecutionValue::Record { fields, .. } = value else {
                        return false;
                    };
                    record_fields_match(program, &declaration.identity, fields)
                }
                None => true,
            }
        }
        (ExecutionValue::Byte { value }, BodyType::Byte) => (0..=255).contains(value),
        (
            ExecutionValue::Sequence { values },
            BodyType::Sequence {
                element,
                bound: crate::SequenceBound::Exact(length),
            },
        ) => {
            values.len() == *length as usize
                && values
                    .iter()
                    .all(|element_value| value_matches_type(program, element_value, element))
        }
        (
            ExecutionValue::Sequence { values },
            BodyType::Sequence {
                element,
                bound: crate::SequenceBound::UpTo(capacity),
            },
        ) => {
            values.len() <= *capacity as usize
                && values
                    .iter()
                    .all(|element_value| value_matches_type(program, element_value, element))
        }
        (ExecutionValue::Vector { values }, BodyType::Vector { element, lanes }) => {
            values.len() == *lanes as usize
                && values
                    .iter()
                    .all(|lane| value_matches_type(program, lane, element))
        }
        (ExecutionValue::Mask { lanes: bits }, BodyType::Mask { lanes }) => {
            bits.len() == *lanes as usize
        }
        // Binary64 arguments match by type only: finiteness is a runtime
        // trap (the guards check inputs), not a request rejection.
        (ExecutionValue::Float { ty: actual, .. }, BodyType::Float(expected)) => actual == expected,
        _ => false,
    }
}

/// A logical record value matches its declaration when every received field
/// resolves by name against the canonical declaration. Unknown declarations
/// stay lenient (identity was already checked by the caller); every known
/// declaration rejects duplicate, unknown, or missing fields (WEB-P-011).
fn record_fields_match(
    program: &Program,
    record_identity: &SemanticId,
    fields: &[(String, ExecutionValue)],
) -> bool {
    let Some(declaration) = program.record_types.iter().find(|decl| {
        crate::execution::nominal_identity_matches(&decl.identity, &decl.name, record_identity)
    }) else {
        return true;
    };
    let declared_names: Vec<String> = declaration
        .fields
        .iter()
        .map(|field| field.name.clone())
        .collect();
    let context = format!("record {:?}", declaration.name);
    let Ok(order) = crate::value_contract::order_fields_by_name(&context, &declared_names, fields)
    else {
        return false;
    };
    order
        .iter()
        .enumerate()
        .all(|(declared_index, received_index)| {
            let declared = &declaration.fields[declared_index];
            value_matches_named_type(
                program,
                &fields[*received_index].1,
                &declared.field_type,
                &declaration.identity.declaring_module().unwrap_or_default(),
            )
        })
}

/// A finite payload matches when every received field resolves by name
/// against the canonical variant declaration (WEB-P-011).
fn finite_payload_matches(
    program: &Program,
    type_identity: &SemanticId,
    variant_identity: &SemanticId,
    payload: &[(String, ExecutionValue)],
) -> bool {
    let Some((variant, module)) = program
        .finite_types
        .iter()
        .find(|decl| {
            crate::execution::nominal_identity_matches(&decl.identity, &decl.name, type_identity)
        })
        .and_then(|finite_type| {
            finite_type
                .variants
                .iter()
                .find(|variant| {
                    crate::execution::nominal_identity_matches(
                        &variant.identity,
                        &variant.name,
                        variant_identity,
                    )
                })
                .map(|variant| {
                    (
                        variant,
                        finite_type.identity.declaring_module().unwrap_or_default(),
                    )
                })
        })
    else {
        return true;
    };
    let declared_names: Vec<String> = variant
        .payload
        .iter()
        .map(|field| field.name.clone())
        .collect();
    let context = format!("finite payload {variant_identity:?}");
    let Ok(order) = crate::value_contract::order_fields_by_name(&context, &declared_names, payload)
    else {
        return false;
    };
    order
        .iter()
        .enumerate()
        .all(|(declared_index, received_index)| {
            let declared = &variant.payload[declared_index];
            value_matches_named_type(
                program,
                &payload[*received_index].1,
                &declared.field_type,
                &module,
            )
        })
}

/// Resolve one declared field semantic type against the linked program so
/// nested nominal values validate recursively. Unknown spellings stay
/// lenient; every known spelling checks exactly.
fn value_matches_named_type(
    program: &Program,
    value: &ExecutionValue,
    name: &str,
    module: &str,
) -> bool {
    let derived = BodyType::from_program_in_module(program, name, module);
    !matches!(derived, BodyType::Named(_)) && value_matches_type(program, value, &derived)
}

fn normalize_value(
    program: &Program,
    value: &ExecutionValue,
    ty: &BodyType,
) -> Option<ExecutionValue> {
    match (value, ty) {
        (ExecutionValue::Integer { value, ty: actual }, BodyType::Integer(expected))
            if actual == expected
                && in_range(*value, *expected)
                && expected.bits == 1
                && !expected.signed =>
        {
            Some(ExecutionValue::Boolean { value: *value == 1 })
        }
        (ExecutionValue::Integer { value, ty: actual }, BodyType::Integer(expected))
            if actual == expected && in_range(*value, *expected) =>
        {
            Some(ExecutionValue::Integer {
                value: *value,
                ty: *actual,
            })
        }
        (ExecutionValue::Boolean { value }, BodyType::Bool) => {
            Some(ExecutionValue::Boolean { value: *value })
        }
        (ExecutionValue::Boolean { value }, BodyType::Named(name)) if name == "bool" => {
            Some(ExecutionValue::Boolean { value: *value })
        }
        (ExecutionValue::Boolean { value }, BodyType::Integer(integer))
            if integer.bits == 1 && !integer.signed =>
        {
            Some(ExecutionValue::Boolean { value: *value })
        }
        (
            ExecutionValue::Finite {
                type_identity,
                variant_identity,
                discriminant,
                payload,
            },
            BodyType::Finite { identity, .. },
        ) if type_identity == identity => {
            normalize_finite_payload(program, type_identity, variant_identity, payload).map(
                |normalized_payload| ExecutionValue::Finite {
                    type_identity: type_identity.clone(),
                    variant_identity: variant_identity.clone(),
                    discriminant: *discriminant,
                    payload: normalized_payload.into(),
                },
            )
        }
        (
            ExecutionValue::Record {
                type_identity,
                name,
                fields,
            },
            BodyType::Record { identity, .. },
        ) if type_identity == identity => normalize_record_fields(program, type_identity, fields)
            .map(|normalized_fields| ExecutionValue::Record {
                type_identity: type_identity.clone(),
                name: name.clone(),
                fields: normalized_fields.into(),
            }),
        (ExecutionValue::Record { name, .. }, BodyType::Named(named)) if name == named => {
            Some(value.clone())
        }
        (ExecutionValue::Byte { value }, BodyType::Byte) if (0..=255).contains(value) => {
            Some(ExecutionValue::Byte { value: *value })
        }
        // Binary64 arguments normalize to themselves: bits are already the
        // canonical form, and finiteness is enforced by runtime guards.
        (ExecutionValue::Float { bits, ty: actual }, BodyType::Float(expected))
            if actual == expected =>
        {
            Some(ExecutionValue::Float {
                bits: *bits,
                ty: *actual,
            })
        }
        (
            ExecutionValue::Sequence { values },
            BodyType::Sequence {
                element,
                bound: crate::SequenceBound::Exact(length),
            },
        ) if values.len() == *length as usize => {
            let mut normalized = Vec::with_capacity(values.len());
            for value in values.iter() {
                normalized.push(normalize_value(program, value, element)?);
            }
            Some(ExecutionValue::Sequence {
                values: normalized.into(),
            })
        }
        (
            ExecutionValue::Sequence { values },
            BodyType::Sequence {
                element,
                bound: crate::SequenceBound::UpTo(capacity),
            },
        ) if values.len() <= *capacity as usize => {
            let mut normalized = Vec::with_capacity(values.len());
            for value in values.iter() {
                normalized.push(normalize_value(program, value, element)?);
            }
            Some(ExecutionValue::Sequence {
                values: normalized.into(),
            })
        }
        (ExecutionValue::Vector { values }, BodyType::Vector { element, lanes })
            if values.len() == *lanes as usize =>
        {
            let mut normalized = Vec::with_capacity(values.len());
            for value in values.iter() {
                normalized.push(normalize_value(program, value, element)?);
            }
            Some(ExecutionValue::Vector {
                values: normalized.into(),
            })
        }
        (ExecutionValue::Mask { lanes: bits }, BodyType::Mask { lanes })
            if bits.len() == *lanes as usize =>
        {
            Some(ExecutionValue::Mask {
                lanes: bits.clone(),
            })
        }
        _ => None,
    }
}

/// Reorder received record fields into canonical declaration order,
/// normalizing each field value against its declared semantic type. Unknown
/// declarations keep the legacy clone (identity was already checked); every
/// known declaration resolves strictly by name (WEB-P-011).
fn normalize_record_fields(
    program: &Program,
    record_identity: &SemanticId,
    fields: &[(String, ExecutionValue)],
) -> Option<Vec<(String, ExecutionValue)>> {
    let Some(declaration) = program
        .record_types
        .iter()
        .find(|decl| &decl.identity == record_identity)
    else {
        return Some(fields.to_vec());
    };
    let declared_names: Vec<String> = declaration
        .fields
        .iter()
        .map(|field| field.name.clone())
        .collect();
    let context = format!("record {:?}", declaration.name);
    let order =
        crate::value_contract::order_fields_by_name(&context, &declared_names, fields).ok()?;
    let mut normalized = Vec::with_capacity(declaration.fields.len());
    for (declared_index, received_index) in order.iter().enumerate() {
        let declared = &declaration.fields[declared_index];
        let field_ty = BodyType::from_program_in_module(
            program,
            &declared.field_type,
            &declaration.identity.declaring_module().unwrap_or_default(),
        );
        // Unresolvable spellings cannot occur after successful validation;
        // the Named fallback keeps them verbatim instead of failing.
        let field_value = match &field_ty {
            BodyType::Named(_) => fields[*received_index].1.clone(),
            _ => normalize_value(program, &fields[*received_index].1, &field_ty)?,
        };
        normalized.push((declared.name.clone(), field_value));
    }
    Some(normalized)
}

/// Reorder finite payload fields into canonical variant order (WEB-P-011).
fn normalize_finite_payload(
    program: &Program,
    type_identity: &SemanticId,
    variant_identity: &SemanticId,
    payload: &[(String, ExecutionValue)],
) -> Option<Vec<(String, ExecutionValue)>> {
    let Some(variant) = program
        .finite_types
        .iter()
        .find(|decl| &decl.identity == type_identity)
        .and_then(|finite_type| {
            finite_type
                .variants
                .iter()
                .find(|variant| &variant.identity == variant_identity)
        })
    else {
        return Some(payload.to_vec());
    };
    let declared_names: Vec<String> = variant
        .payload
        .iter()
        .map(|field| field.name.clone())
        .collect();
    let context = format!("finite payload {variant_identity:?}");
    let order =
        crate::value_contract::order_fields_by_name(&context, &declared_names, payload).ok()?;
    let mut normalized = Vec::with_capacity(variant.payload.len());
    for (declared_index, received_index) in order.iter().enumerate() {
        let declared = &variant.payload[declared_index];
        let field_ty = BodyType::from_program_in_module(
            program,
            &declared.field_type,
            &program
                .finite_types
                .iter()
                .find(|candidate| &candidate.identity == type_identity)
                .and_then(|candidate| candidate.identity.declaring_module())
                .unwrap_or_default(),
        );
        let field_value = match &field_ty {
            BodyType::Named(_) => payload[*received_index].1.clone(),
            _ => normalize_value(program, &payload[*received_index].1, &field_ty)?,
        };
        normalized.push((declared.name.clone(), field_value));
    }
    Some(normalized)
}

fn integer_limits(bits: u16, signed: bool) -> Option<(i128, i128)> {
    if !(1..=126).contains(&bits) {
        return None;
    }
    if signed {
        let top = 1_i128.checked_shl(u32::from(bits - 1))?;
        Some((-top, top - 1))
    } else {
        Some((0, 1_i128.checked_shl(u32::from(bits))?.checked_sub(1)?))
    }
}

fn in_range(value: i128, ty: crate::IntegerType) -> bool {
    integer_limits(ty.bits, ty.signed)
        .is_some_and(|(minimum, maximum)| (minimum..=maximum).contains(&value))
}

fn instruction_identity(instruction: &SsaInstruction) -> Option<SemanticId> {
    instruction
        .semantic_identity
        .clone()
        .or_else(|| Some(instruction.identity.clone()))
}

fn trace_block(result: &mut SsaExecutionResult, block: &SsaBlock, event: &str, trace_limit: usize) {
    if result.trace.len() >= trace_limit {
        result.trace_truncated = true;
        return;
    }
    result.trace.push(SsaExecutionTraceEntry {
        step: result.steps,
        block: block
            .semantic_identity
            .clone()
            .unwrap_or_else(|| block.identity.clone()),
        semantic_identity: block.semantic_identity.clone(),
        hir_identities: Vec::new(),
        ssa_identity: Some(block.identity.clone()),
        event: event.to_owned(),
    });
}

fn trace_instruction(
    result: &mut SsaExecutionResult,
    block: &SsaBlock,
    instruction: &SsaInstruction,
    event: &str,
    trace_limit: usize,
) {
    if result.trace.len() >= trace_limit {
        result.trace_truncated = true;
        return;
    }
    result.trace.push(SsaExecutionTraceEntry {
        step: result.steps,
        block: block
            .semantic_identity
            .clone()
            .unwrap_or_else(|| block.identity.clone()),
        semantic_identity: instruction.semantic_identity.clone(),
        hir_identities: instruction.hir_identity.clone().into_iter().collect(),
        ssa_identity: Some(instruction.identity.clone()),
        event: event.to_owned(),
    });
}

fn consume_step(result: &mut SsaExecutionResult, budget: u64) -> bool {
    if result.steps >= budget {
        false
    } else {
        result.steps += 1;
        true
    }
}

fn observable_body_ssa(body: &ExecutionResult, ssa: &SsaExecutionResult) -> bool {
    body.status == ssa.status
        && body.returned == ssa.returned
        && body
            .failure
            .as_ref()
            .map(|failure| (&failure.identity, &failure.reason))
            == ssa
                .failure
                .as_ref()
                .map(|failure| (&failure.identity, &failure.reason))
        && body
            .effects
            .iter()
            .map(|effect| (&effect.kind, &effect.target, &effect.capability))
            .collect::<Vec<_>>()
            == ssa
                .effects
                .iter()
                .map(|effect| (&effect.kind, &effect.target, &effect.capability))
                .collect::<Vec<_>>()
}

fn divergence_context(
    body: &ExecutionResult,
    ssa: &SsaExecutionResult,
) -> LoweringDivergenceContext {
    let mut last_matching = None;
    let mut body_event = None;
    let mut ssa_event = None;
    for (left, right) in body.trace.iter().zip(&ssa.trace) {
        if left.operation == right.semantic_identity
            || (left.operation.is_none()
                && right.semantic_identity.is_none()
                && left.block == right.block
                && left.event == right.event)
        {
            last_matching.clone_from(&left.operation);
        } else {
            body_event = Some(left.event.clone());
            ssa_event = Some(right.event.clone());
            break;
        }
    }
    let related_hir_identities = ssa
        .trace
        .iter()
        .flat_map(|entry| entry.hir_identities.clone())
        .take(8)
        .collect();
    let related_ssa_identities = ssa
        .trace
        .iter()
        .filter_map(|entry| entry.ssa_identity.clone())
        .take(8)
        .collect();
    LoweringDivergenceContext {
        last_matching_semantic_identity: last_matching,
        first_body_event: body_event,
        first_ssa_event: ssa_event,
        related_hir_identities,
        related_ssa_identities,
        uncertainty: "bounded trace alignment is divergence context, not a causal-root proof"
            .to_owned(),
    }
}

fn execution_subject(
    program: &Program,
    target: Option<&crate::ExecutionTarget>,
) -> ExecutionSubject {
    let (module, function) = target
        .map(|target| (target.module.clone(), target.function.clone()))
        .unwrap_or_else(|| (program.module.clone(), String::new()));
    ExecutionSubject {
        module: module.clone(),
        function: function.clone(),
        program_identity: Some(program_id(&program.module)),
        program_fingerprint: program.content_fingerprint().ok(),
        function_identity: (!function.is_empty()).then(|| {
            program
                .functions
                .iter()
                .find(|candidate| {
                    candidate.name == function
                        && candidate.identity_namespace(&program.module) == module
                })
                .map(|candidate| {
                    function_id(
                        candidate.identity_namespace(&program.module),
                        &candidate.name,
                    )
                })
                .unwrap_or_else(|| function_id(&program.module, &function))
        }),
    }
}

fn invalid_comparison(program: &Program, corpus: &ExecutionCorpus) -> LoweringExecutionComparison {
    let subject = execution_subject(
        program,
        corpus.cases.first().map(|case_| &case_.request.target),
    );
    LoweringExecutionComparison {
        schema_version: LOWERING_EXECUTION_COMPARISON_SCHEMA_VERSION.to_owned(),
        status: LoweringExecutionStatus::InvalidInput,
        epistemic_note: "SSA lowering or validation failed before bounded comparison".to_owned(),
        corpus_name: corpus.name.clone(),
        corpus_size: corpus.cases.len(),
        matching_cases: 0,
        mismatching_cases: 0,
        mismatches_truncated: false,
        program_identity: subject.program_identity.clone(),
        program_fingerprint: subject.program_fingerprint.clone(),
        function_identity: subject.function_identity.clone(),
        ssa_module_identity: None,
        ssa_module_fingerprint: None,
        hir_fingerprint: None,
        body: subject.clone(),
        ssa: subject,
        mismatches: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BodyBlock, BodyCyclePolicy, BodyOperation, BodyOperationKind, BodyParameter,
        BodyTerminator, BodyValue, ExecutionTraceEntry, FunctionBody, SequenceBound, Value,
    };

    #[test]
    fn ssa_runtime_profile_progress_due_is_bounded_by_request_steps() {
        let mut profile = RuntimeProfile::new();

        assert!(!profile.progress_due(249_999));
        assert!(profile.progress_due(250_000));
        assert!(!profile.progress_due(400_000));
        assert!(profile.progress_due(500_000));
    }

    fn request_for(program: &Program, amount: i128) -> crate::ExecutionRequest {
        crate::ExecutionRequest {
            schema_version: crate::EXECUTION_REQUEST_SCHEMA_VERSION.to_owned(),
            target: crate::ExecutionTarget {
                module: program.module.clone(),
                function: program.functions[0].name.clone(),
            },
            arguments: vec![ExecutionValue::Integer {
                value: amount,
                ty: IntegerType {
                    bits: 32,
                    signed: true,
                },
            }],
            step_budget: 64,
            type_arguments: Vec::new(),
            policy: crate::ExecutionPolicy::default(),
            host_grants: Vec::new(),
            call_depth_budget: None,
        }
    }

    fn aggregate_call_program() -> (Program, SsaModule) {
        let mut program = crate::body::tests::executable_program();
        let sequence_type = BodyType::Sequence {
            element: Box::new(BodyType::Byte),
            bound: SequenceBound::Exact(4),
        };
        let length_type = BodyType::Integer(IntegerType {
            bits: 64,
            signed: false,
        });
        let identity_function_id = crate::identity::function_id(&program.module, "identity");
        let helper_function_id = crate::identity::function_id(&program.module, "helper");

        let caller = &mut program.functions[0];
        caller.name = "caller".to_owned();
        caller.inputs = vec![Value {
            name: "items".to_owned(),
            value_type: sequence_type.semantic_name(),
        }];
        caller.outputs = vec![Value {
            name: "length".to_owned(),
            value_type: length_type.semantic_name(),
        }];
        caller.body = Some(FunctionBody {
            schema_version: crate::body::EXECUTABLE_BODY_SCHEMA_VERSION.to_owned(),
            entry: "entry".to_owned(),
            parameters: vec![BodyParameter {
                id: "items".to_owned(),
                name: "items".to_owned(),
                ty: sequence_type.clone(),
            }],
            generic_params: Vec::new(),
            cycle_policy: BodyCyclePolicy::Legacy,
            bounded_iterations: Vec::new(),
            blocks: vec![BodyBlock {
                id: "entry".to_owned(),
                parameters: Vec::new(),
                operations: vec![
                    BodyOperation {
                        id: "call_identity".to_owned(),
                        kind: BodyOperationKind::Call {
                            function: identity_function_id,
                            function_name: "identity".to_owned(),
                            required_capabilities: Vec::new(),
                            effects: Vec::new(),
                            generic_args: Vec::new(),
                            instantiation: None,
                            specialization: None,
                        },
                        operands: vec!["items".to_owned()],
                        results: vec![BodyValue {
                            id: "items_after_identity".to_owned(),
                            ty: sequence_type.clone(),
                        }],
                        contracts: Vec::new(),
                        assumptions: Vec::new(),
                        machine_intent: None,
                        lowering: None,
                        portability: None,
                    },
                    BodyOperation {
                        id: "call_helper".to_owned(),
                        kind: BodyOperationKind::Call {
                            function: helper_function_id,
                            function_name: "helper".to_owned(),
                            required_capabilities: Vec::new(),
                            effects: Vec::new(),
                            generic_args: Vec::new(),
                            instantiation: None,
                            specialization: None,
                        },
                        operands: vec!["items_after_identity".to_owned()],
                        results: vec![BodyValue {
                            id: "length".to_owned(),
                            ty: length_type.clone(),
                        }],
                        contracts: Vec::new(),
                        assumptions: Vec::new(),
                        machine_intent: None,
                        lowering: None,
                        portability: None,
                    },
                ],
                terminator: BodyTerminator::Return {
                    values: vec!["length".to_owned()],
                },
            }],
        });

        let mut helper = program.functions[0].clone();
        helper.name = "helper".to_owned();
        helper.body = Some(FunctionBody {
            schema_version: crate::body::EXECUTABLE_BODY_SCHEMA_VERSION.to_owned(),
            entry: "entry".to_owned(),
            parameters: vec![BodyParameter {
                id: "items".to_owned(),
                name: "items".to_owned(),
                ty: sequence_type.clone(),
            }],
            generic_params: Vec::new(),
            cycle_policy: BodyCyclePolicy::Legacy,
            bounded_iterations: Vec::new(),
            blocks: vec![BodyBlock {
                id: "entry".to_owned(),
                parameters: Vec::new(),
                operations: vec![BodyOperation {
                    id: "length".to_owned(),
                    kind: BodyOperationKind::SequenceLength {
                        bound: SequenceBound::Exact(4),
                    },
                    operands: vec!["items".to_owned()],
                    results: vec![BodyValue {
                        id: "length".to_owned(),
                        ty: length_type.clone(),
                    }],
                    contracts: Vec::new(),
                    assumptions: Vec::new(),
                    machine_intent: None,
                    lowering: None,
                    portability: None,
                }],
                terminator: BodyTerminator::Return {
                    values: vec!["length".to_owned()],
                },
            }],
        });
        helper.inputs = vec![Value {
            name: "items".to_owned(),
            value_type: sequence_type.semantic_name(),
        }];
        helper.outputs = vec![Value {
            name: "length".to_owned(),
            value_type: length_type.semantic_name(),
        }];
        let mut identity = program.functions[0].clone();
        identity.name = "identity".to_owned();
        identity.body = Some(FunctionBody {
            schema_version: crate::body::EXECUTABLE_BODY_SCHEMA_VERSION.to_owned(),
            entry: "entry".to_owned(),
            parameters: vec![BodyParameter {
                id: "items".to_owned(),
                name: "items".to_owned(),
                ty: sequence_type.clone(),
            }],
            generic_params: Vec::new(),
            cycle_policy: BodyCyclePolicy::Legacy,
            bounded_iterations: Vec::new(),
            blocks: vec![BodyBlock {
                id: "entry".to_owned(),
                parameters: Vec::new(),
                operations: Vec::new(),
                terminator: BodyTerminator::Return {
                    values: vec!["items".to_owned()],
                },
            }],
        });
        identity.inputs = vec![Value {
            name: "items".to_owned(),
            value_type: sequence_type.semantic_name(),
        }];
        identity.outputs = vec![Value {
            name: "items".to_owned(),
            value_type: sequence_type.semantic_name(),
        }];
        program.functions.push(identity);
        program.functions.push(helper);

        let module = program.lower_to_ssa().expect("aggregate call SSA");
        (program, module)
    }

    fn four_bytes_request(program: &Program) -> crate::ExecutionRequest {
        crate::ExecutionRequest {
            schema_version: crate::EXECUTION_REQUEST_SCHEMA_VERSION.to_owned(),
            target: crate::ExecutionTarget {
                module: program.module.clone(),
                function: "caller".to_owned(),
            },
            arguments: vec![ExecutionValue::Sequence {
                values: Arc::new((0..4).map(|value| ExecutionValue::Byte { value }).collect()),
            }],
            step_budget: 16,
            type_arguments: Vec::new(),
            policy: crate::ExecutionPolicy::default(),
            host_grants: Vec::new(),
            call_depth_budget: None,
        }
    }

    #[test]
    fn ssa_internal_call_reuses_validated_aggregate_input() {
        let (program, module) = aggregate_call_program();
        let request = four_bytes_request(&program);
        let mut profile = RuntimeProfile::new();
        profile.enabled = true;
        let result = execute_ssa_module_with_validation(
            &program,
            &module,
            &request,
            true,
            None,
            None,
            None,
            None,
            0,
            None,
            None,
            MAX_SSA_TRACE_ENTRIES,
            &mut profile,
        );

        assert_eq!(result.status, ExecutionStatus::Returned, "{result:#?}");
        assert_eq!(result.returned.len(), 1);
        assert!(matches!(
            result.returned[0],
            ExecutionValue::Integer {
                value: 4,
                ty: IntegerType {
                    bits: 64,
                    signed: false,
                }
            }
        ));
        assert_eq!(
            execute_with_policy(&program, &request).returned,
            result.returned
        );

        let helper = &program.functions[1];
        let helper_profile = profile
            .frame_inputs
            .get(&format!(
                "{}::helper",
                helper.identity_namespace(&program.module)
            ))
            .expect("helper input profile");
        assert_eq!(helper_profile.frames, 1);
        assert_eq!(helper_profile.arguments, 1);
        assert_eq!(helper_profile.reused_validated_arguments, 1);
        assert_eq!(helper_profile.validation_ns, 0);
        assert_eq!(helper_profile.normalization_ns, 0);
    }

    #[test]
    fn ssa_owned_external_arguments_remain_untrusted() {
        let (program, module) = aggregate_call_program();
        let mut request = four_bytes_request(&program);
        request.arguments[0] = ExecutionValue::Sequence {
            values: Arc::new(vec![ExecutionValue::Integer {
                value: 4,
                ty: IntegerType {
                    bits: 32,
                    signed: true,
                },
            }]),
        };
        let session = SsaExecutionSession::new(&program, &module).expect("session");
        let result = session.execute_owned(request);
        assert_eq!(result.status, ExecutionStatus::InvalidRequest);
        assert!(result.failure.as_ref().is_some_and(|failure| {
            failure
                .reason
                .contains("argument does not match SSA input type")
        }));
    }

    #[test]
    fn raw_value_map_insert_does_not_claim_validation() {
        let identity = SemanticId("output".to_owned());
        let slots = HashMap::from([(identity.clone(), 0)]);
        let mut values = ValueMap::new(&slots);
        values.insert_ref_with_validation(
            &identity,
            ExecutionValue::Integer {
                value: 1,
                ty: IntegerType {
                    bits: 32,
                    signed: true,
                },
            },
            true,
        );
        assert!(values.validated(&identity));

        values.insert_ref(
            &identity,
            ExecutionValue::Integer {
                value: 2,
                ty: IntegerType {
                    bits: 32,
                    signed: true,
                },
            },
        );
        assert!(!values.validated(&identity));
    }

    #[test]
    fn ssa_session_is_bound_to_one_owned_program_and_module_pair() {
        let program_a = crate::body::tests::executable_program();
        let module_a = program_a.lower_to_ssa().expect("SSA A");
        let mut caller_owned_program = program_a.clone();
        let session = SsaExecutionSession::new(&caller_owned_program, &module_a).expect("session");
        // NOTE: no global cost-counter assertion here. `cost_report()` is a
        // process-wide static shared by every test thread, so asserting it
        // is unchanged across these executes only proves the scheduler was
        // quiet, not that the session skipped validation (CI failed once
        // with 59 vs 58 from one concurrent validation). The receipt and
        // determinism assertions below carry the binding property.

        // Mutating the caller's copy cannot launder a different program into
        // the receipt-bound session: the session owns its immutable pair.
        if let Some(function) = caller_owned_program.functions.first_mut() {
            if let Some(body) = function.body.as_mut() {
                if let Some(operation) = body.blocks[0].operations.first_mut() {
                    if let BodyOperationKind::Constant { value, .. } = &mut operation.kind {
                        *value = 99;
                    }
                }
            }
        }
        let first = session.execute(&request_for(&program_a, 4));
        let second = session.execute(&request_for(&program_a, 4));
        assert_eq!(first.status, ExecutionStatus::Returned);
        assert_eq!(
            first.returned,
            vec![ExecutionValue::Integer {
                value: 5,
                ty: IntegerType {
                    bits: 32,
                    signed: true,
                },
            }]
        );
        assert_eq!(first, second);

        let mut program_b = program_a.clone();
        let operation = program_b.functions[0].body.as_mut().expect("body").blocks[0]
            .operations
            .first_mut()
            .expect("constant");
        if let BodyOperationKind::Constant { value, .. } = &mut operation.kind {
            *value = 2;
        } else {
            panic!("fixture constant changed shape");
        }
        let module_b = program_b.lower_to_ssa().expect("SSA B");
        assert_ne!(
            program_a
                .content_fingerprint()
                .expect("program A fingerprint"),
            program_b
                .content_fingerprint()
                .expect("program B fingerprint")
        );
        assert_ne!(
            module_a.fingerprint().expect("SSA A fingerprint"),
            module_b.fingerprint().expect("SSA B fingerprint")
        );
        let direct_b = execute_ssa_module(&program_b, &module_b, &request_for(&program_b, 4));
        assert_eq!(direct_b.status, ExecutionStatus::Returned);
        assert_eq!(
            direct_b.returned[0],
            ExecutionValue::Integer {
                value: 6,
                ty: IntegerType {
                    bits: 32,
                    signed: true,
                },
            }
        );
        assert_ne!(
            first.ssa_module_fingerprint,
            direct_b.ssa_module_fingerprint
        );

        let receipt = session.validation_receipt();
        assert!(receipt.identity_is_valid());
        assert!(receipt
            .dependencies
            .contains_key(&program_id(&program_a.module)));
        let mut tampered_receipt = receipt.clone();
        tampered_receipt
            .scope
            .insert("tampered".to_owned(), "true".to_owned());
        assert!(!tampered_receipt.identity_is_valid());
    }

    #[test]
    fn ssa_session_rejects_schema_identity_and_reordered_block_mutations() {
        let program = crate::body::tests::executable_program();
        let module = program.lower_to_ssa().expect("SSA");

        let mut wrong_schema = module.clone();
        wrong_schema.schema_version = "0.3".to_owned();
        assert!(SsaExecutionSession::new(&program, &wrong_schema).is_err());

        let mut wrong_identity = module.clone();
        wrong_identity.identity = SemanticId("mncs:tampered:ssa".to_owned());
        assert!(SsaExecutionSession::new(&program, &wrong_identity).is_err());

        let mut reordered_blocks = module;
        reordered_blocks.functions[0].blocks.reverse();
        assert!(!reordered_blocks.validate().valid);
        assert!(SsaExecutionSession::new(&program, &reordered_blocks).is_err());
    }

    #[test]
    fn divergence_context_is_bounded_and_explicit() {
        let body = ExecutionResult {
            schema_version: crate::EXECUTION_RESULT_SCHEMA_VERSION.to_owned(),
            status: ExecutionStatus::Returned,
            target: crate::ExecutionTarget {
                module: "m".to_owned(),
                function: "f".to_owned(),
            },
            program_identity: None,
            program_fingerprint: None,
            function_identity: None,
            returned: Vec::new(),
            steps: 1,
            failure: None,
            trace: vec![ExecutionTraceEntry {
                step: 1,
                block: SemanticId("b".to_owned()),
                operation: Some(SemanticId("op".to_owned())),
                event: "operation".to_owned(),
            }],
            trace_truncated: false,
            effects: Vec::new(),
        };
        let ssa = SsaExecutionResult {
            schema_version: SSA_EXECUTION_RESULT_SCHEMA_VERSION.to_owned(),
            status: ExecutionStatus::RuntimeFailure,
            target: body.target.clone(),
            semantic_program_identity: None,
            semantic_function_identity: None,
            ssa_module_identity: None,
            ssa_module_fingerprint: None,
            hir_fingerprint: None,
            returned: Vec::new(),
            steps: 1,
            failure: None,
            trace: Vec::new(),
            trace_truncated: false,
            effects: Vec::new(),
        };
        let context = divergence_context(&body, &ssa);
        assert_eq!(context.last_matching_semantic_identity, None);
        assert!(context.uncertainty.contains("not a causal-root proof"));
    }
}
