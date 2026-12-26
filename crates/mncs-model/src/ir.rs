use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::canonical::{sha256_hex, CanonicalError, CanonicalForm};
use crate::identity::{
    assumption_id, capability_id, contract_id, effect_id, function_id, machine_intent_id,
    parameter_id, program_id,
};
use crate::{
    AlignmentCapability, BodyCyclePolicy, BodyOperation, BodyOperationKind, BodyTerminator,
    BodyType, ContractKind, FailureMode, Function, GraphError, HighLevelIrNode,
    MachineIntentExpression, ObligationRecord, Program, SemanticId, TargetIdentity,
    TransformationRecord, ValidationReport,
};

pub const HIGH_LEVEL_IR_SCHEMA_VERSION: &str = "0.5";
/// The previous HIR schema version. Artifacts carrying `"0.4"` store
/// non-nominal types as `IrType::Named` spellings; they deserialize via
/// the `BodyType` tag aliases and must pass through
/// [`HighLevelIr::normalize_legacy_types`] before validation or reuse.
pub const HIGH_LEVEL_IR_SCHEMA_VERSION_PRE_TYPED: &str = "0.4";

/// A canonical semantic form bound to the immutable Program that produced it.
/// Validation consumes this token so the canonical input can be reused without
/// accepting a fingerprint supplied for a different Program.
pub struct CanonicalizedProgram<'a> {
    program: &'a Program,
    canonical: CanonicalForm,
}

/// A validated, immutable Program whose canonical semantic identity is ready
/// for graph, evidence, obligation, and HIR construction.
pub struct ValidatedProgram<'a> {
    program: &'a Program,
    canonical: CanonicalForm,
}

impl<'a> CanonicalizedProgram<'a> {
    pub fn canonical_form(&self) -> &CanonicalForm {
        &self.canonical
    }

    pub fn validate(self) -> Result<ValidatedProgram<'a>, ValidationReport> {
        let validation_started = Instant::now();
        let report = self.program.validate();
        trace_timing("ir-prelude-validation", validation_started);
        if !report.valid {
            return Err(report);
        }
        Ok(ValidatedProgram {
            program: self.program,
            canonical: self.canonical,
        })
    }
}

impl ValidatedProgram<'_> {
    pub fn program(&self) -> &Program {
        self.program
    }

    pub fn canonical_form(&self) -> &CanonicalForm {
        &self.canonical
    }

    pub fn into_canonical_form(self) -> CanonicalForm {
        self.canonical
    }

    pub fn lower_to_ir(&self) -> Result<HighLevelIr, IrError> {
        let prelude_started = Instant::now();
        self.program
            .lower_to_ir_validated(&self.canonical, prelude_started)
    }
}

fn trace_timing(stage: &str, started: Instant) {
    crate::record_stage(stage, started.elapsed());
    if std::env::var_os("MNCS_TIMINGS").is_some() {
        eprintln!(
            "mncs-timing stage={} elapsed_ms={}",
            stage,
            started.elapsed().as_millis()
        );
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrValue {
    pub identity: SemanticId,
    pub semantic_identity: Option<SemanticId>,
    pub ty: BodyType,
    pub producer: Option<SemanticId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StateRegionKind {
    Local,
    External,
    Storage,
    CapabilityControlled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrStateRegion {
    pub identity: SemanticId,
    pub semantic_identity: Option<SemanticId>,
    pub name: String,
    pub kind: StateRegionKind,
    pub capability: Option<SemanticId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathKind {
    Normal,
    Error,
    Compensation,
    Fatal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailurePathKind {
    Error,
    Compensation,
    Fatal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityUse {
    pub capability: SemanticId,
    pub semantic_declaration: Option<SemanticId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IrOperationKind {
    FunctionEntry,
    Constant {
        value: i128,
        ty: BodyType,
    },
    Integer {
        operator: String,
        operand_type: crate::IntegerType,
        intent: crate::ArithmeticIntent,
    },
    IntegerCompare {
        predicate: String,
        operand_type: crate::IntegerType,
    },
    FloatConstant {
        bits: u64,
        ty: crate::FloatType,
    },
    Float {
        operator: String,
    },
    FloatCompare {
        predicate: String,
    },
    FloatIntrinsic {
        function: String,
    },
    BooleanOp {
        operator: String,
    },
    /// Boolean equality comparison (CP-0004): `eq` | `ne` over bools.
    BooleanCompare {
        predicate: String,
    },
    /// Boolean negation (CP-0004) over one bool.
    BooleanNot,
    /// Byte-oriented bitwise op (Profile 0.7): `and` | `or` | `xor`.
    ByteBitwise {
        operator: String,
    },
    /// Byte shift (Profile 0.7): `shl` | `shr`; count taken modulo 8.
    ByteShift {
        operator: String,
    },
    /// Unsigned byte comparison (Profile 0.7).
    ByteCompare {
        predicate: String,
    },
    /// Lexicographic comparison of two equal-typed byte sequences (0.19).
    ByteSequenceCompare {
        predicate: String,
    },
    /// Semantic conditional selection (Profile 0.8).
    Select {
        operand_type: Box<crate::BodyType>,
    },
    /// Total functional sequence update over an exact bound (Profile 0.8).
    SequenceReplace {
        element_type: Box<crate::BodyType>,
        bound: crate::SequenceBound,
        evidence: crate::BoundsEvidence,
    },
    /// Checked index against a sequence length (Profile 0.14). Operand
    /// order matches the body operation: sequence, candidate index. The
    /// carried bound resolves the runtime length on every backend.
    BoundCheck {
        bound: crate::SequenceBound,
    },
    /// Total functional bounded span copy (Profile 0.14). Operand order
    /// matches the body operation: destination, dst offset, source, src
    /// offset, length.
    SequenceCopy {
        element_type: Box<crate::BodyType>,
        dst_bound: crate::SequenceBound,
        src_bound: crate::SequenceBound,
        evidence: crate::BoundsEvidence,
    },
    VectorConstruct {
        element_type: Box<crate::BodyType>,
        lanes: u32,
    },
    VectorSplat {
        element_type: Box<crate::BodyType>,
        lanes: u32,
    },
    VectorExtract {
        element_type: Box<crate::BodyType>,
        lanes: u32,
        evidence: crate::BoundsEvidence,
    },
    VectorReplace {
        element_type: Box<crate::BodyType>,
        lanes: u32,
        evidence: crate::BoundsEvidence,
    },
    VectorBinary {
        operator: String,
        element_type: Box<crate::BodyType>,
        lanes: u32,
        intent: crate::ArithmeticIntent,
    },
    VectorCompare {
        predicate: String,
        element_type: Box<crate::BodyType>,
        lanes: u32,
    },
    MaskBinary {
        operator: String,
        lanes: u32,
    },
    MaskNot {
        lanes: u32,
    },
    MaskReduce {
        operator: String,
        lanes: u32,
    },
    VectorReduce {
        operator: String,
        element_type: Box<crate::BodyType>,
        lanes: u32,
        intent: crate::ArithmeticIntent,
    },
    /// Explicit total scalar conversion (Profile 0.7).
    Convert {
        from: crate::BodyType,
        to: crate::BodyType,
    },
    /// Construct an exact-length sequence (Profile 0.7).
    SequenceConstruct {
        element_type: Box<crate::BodyType>,
        length: u32,
    },
    /// Project an element with recorded bounds evidence (Profile 0.7).
    SequenceProject {
        bound: crate::SequenceBound,
        evidence: crate::BoundsEvidence,
    },
    /// Observe a bounded sequence's length as u64 (Profile 0.7).
    SequenceLength {
        bound: crate::SequenceBound,
    },
    /// Derive a checked bounded view over a half-open range (Profile 0.7).
    ViewConstruct {
        source_bound: crate::SequenceBound,
        view_bound: crate::SequenceBound,
    },
    /// Narrow a bounded view to a smaller static capacity (Profile 0.14).
    ViewNarrow {
        source_cap: u32,
        new_cap: u32,
    },
    FiniteConstruct {
        type_identity: SemanticId,
        variant_identity: SemanticId,
        discriminant: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        payload_fields: Vec<String>,
    },
    FinitePayloadProject {
        type_identity: SemanticId,
        variant_identity: SemanticId,
        discriminant: u32,
        field: String,
    },
    FiniteIsVariant {
        type_identity: SemanticId,
        variant_identity: SemanticId,
        discriminant: u32,
    },
    RecordConstruct {
        type_identity: SemanticId,
        field_names: Vec<String>,
    },
    RecordProject {
        type_identity: SemanticId,
        field: String,
    },
    Call {
        function: SemanticId,
        required_capabilities: Vec<SemanticId>,
    },
    ContractCheck {
        kind: ContractKind,
    },
    Effect,
    /// A value-producing host-realized operation. Authority was checked at
    /// the body layer; the IR carries the capability and operation names so
    /// every lowering either realizes them from an explicit grant or
    /// refuses with Unsupported.
    HostCall {
        capability: String,
        operation: String,
    },
    RuntimeCheck {
        obligation: SemanticId,
        fact: SemanticId,
        failure: FailureMode,
    },
    MachineIntent,
    Return,
    Failure {
        path: FailurePathKind,
        mode: FailureMode,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrOperation {
    pub identity: SemanticId,
    pub semantic_identity: Option<SemanticId>,
    pub kind: IrOperationKind,
    pub inputs: Vec<IrValue>,
    pub outputs: Vec<IrValue>,
    pub state_region: Option<SemanticId>,
    pub effects: Vec<SemanticId>,
    pub capability_uses: Vec<CapabilityUse>,
    pub contracts: Vec<SemanticId>,
    pub assumptions: Vec<SemanticId>,
    pub evidence: Vec<SemanticId>,
    pub machine_intent: Option<MachineIntentLinks>,
    pub obligations: Vec<SemanticId>,
    pub lowering: Option<crate::LoweringEnvelope>,
    pub portability: Option<crate::PortabilityEnvelope>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrBlock {
    pub identity: SemanticId,
    pub path: PathKind,
    pub operations: Vec<IrOperation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrTransition {
    pub identity: SemanticId,
    pub from: SemanticId,
    pub to: SemanticId,
    pub path: PathKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrFunction {
    pub identity: SemanticId,
    pub semantic_identity: SemanticId,
    pub inputs: Vec<IrValue>,
    pub outputs: Vec<IrValue>,
    #[serde(default, skip_serializing_if = "BodyCyclePolicy::is_legacy")]
    pub cycle_policy: BodyCyclePolicy,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bounded_iterations: Vec<IrBoundedIteration>,
    pub blocks: Vec<IrBlock>,
    pub transitions: Vec<IrTransition>,
    pub contracts: Vec<SemanticId>,
    pub assumptions: Vec<SemanticId>,
    pub capabilities: Vec<SemanticId>,
    pub failure: FailureMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrBoundedIteration {
    pub identity: SemanticId,
    pub bound: u32,
    /// What the iteration counts over; absent (legacy attempts) forms
    /// serialize unchanged.
    #[serde(default)]
    pub domain: crate::IterationDomain,
    pub state_type: BodyType,
    pub preheader: SemanticId,
    pub header: SemanticId,
    pub body_entry: SemanticId,
    pub backedge: SemanticId,
    pub exit: SemanticId,
    pub body_blocks: Vec<SemanticId>,
    pub callees: Vec<SemanticId>,
    pub required_capabilities: Vec<SemanticId>,
    pub completion_modes: Vec<crate::BoundedIterationCompletion>,
    pub obligations: Vec<SemanticId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceEntry {
    pub semantic_identity: SemanticId,
    pub graph_node: Option<SemanticId>,
    pub ir_identities: Vec<SemanticId>,
    pub related: Vec<SemanticId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceMap {
    pub entries: Vec<TraceEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineIntentLinks {
    pub operation_identity: SemanticId,
    pub intent_identity: SemanticId,
    pub fact_identities: Vec<SemanticId>,
    pub preference_identities: Vec<SemanticId>,
    pub requirement_identities: Vec<SemanticId>,
    pub obligation_identities: Vec<SemanticId>,
    pub capability_identities: Vec<SemanticId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HighLevelIr {
    pub schema_version: String,
    pub semantic_identity: SemanticId,
    pub semantic_fingerprint: String,
    /// Content binding for the complete reusable HIR artifact.  This is
    /// deliberately separate from `semantic_fingerprint`: a caller may not
    /// mutate public/deserializable HIR contents while retaining only the
    /// semantic-program header and still obtain SSA from it.
    #[serde(default)]
    pub content_fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding_table: Option<crate::SemanticBindingTable>,
    pub functions: Vec<IrFunction>,
    pub state_regions: Vec<IrStateRegion>,
    pub obligations: Vec<ObligationRecord>,
    pub trace: TraceMap,
    pub transformations: Vec<TransformationRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub generic_specializations: Vec<crate::GenericSpecializationRecord>,
    /// Admitted tranche-0.2 proof relationships validated against this HIR.
    /// Skipped when empty so proof-free fingerprints are unchanged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proof_relationships: Vec<crate::ProofRelationship>,
}

#[derive(Debug, Error)]
pub enum IrError {
    #[error("cannot lower an invalid program to high-level IR")]
    InvalidProgram(ValidationReport),
    #[error("semantic graph construction failed during IR lowering: {0}")]
    Graph(#[from] GraphError),
    #[error("proof relationship refused by current HIR state: {0}")]
    ProofTransport(String),
}

impl HighLevelIr {
    pub fn canonical_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    pub fn fingerprint(&self) -> Result<String, serde_json::Error> {
        Ok(sha256_hex(self.canonical_json()?.as_bytes()))
    }

    pub fn content_binding(&self) -> Result<String, serde_json::Error> {
        let mut material = self.clone();
        material.content_fingerprint.clear();
        Ok(sha256_hex(material.canonical_json()?.as_bytes()))
    }

    pub fn integrity_is_valid(&self) -> bool {
        self.schema_version == HIGH_LEVEL_IR_SCHEMA_VERSION
            && !self.semantic_fingerprint.is_empty()
            && !self.content_fingerprint.is_empty()
            && self
                .content_binding()
                .is_ok_and(|expected| expected == self.content_fingerprint)
    }

    pub fn trace_for(&self, semantic_identity: &SemanticId) -> Option<&TraceEntry> {
        self.trace
            .entries
            .iter()
            .find(|entry| &entry.semantic_identity == semantic_identity)
    }

    /// Normalize every type carried by this HIR module from its legacy
    /// (pre-0.5) `IrType::Named` spelling to the resolved semantic type.
    /// Structural spellings normalize deterministically; nominal short names
    /// that cannot resolve stay `Named` so validation rejects them
    /// explicitly. Idempotent: current typed modules are unchanged except
    /// for the schema upgrade stamp. Current emitters never produce legacy
    /// spellings; this exists only at the compatibility boundary for
    /// artifacts emitted under schema 0.4.
    pub fn normalize_legacy_types(&mut self) {
        fn normalize_value(value: &mut IrValue) {
            value.ty.normalize_legacy_ir_named();
        }
        for function in &mut self.functions {
            for value in function
                .inputs
                .iter_mut()
                .chain(function.outputs.iter_mut())
            {
                normalize_value(value);
            }
            for iteration in &mut function.bounded_iterations {
                iteration.state_type.normalize_legacy_ir_named();
                if let crate::IterationDomain::OverSequence { element_type } = &mut iteration.domain
                {
                    element_type.normalize_legacy_ir_named();
                }
            }
            for block in &mut function.blocks {
                for operation in &mut block.operations {
                    for value in operation
                        .inputs
                        .iter_mut()
                        .chain(operation.outputs.iter_mut())
                    {
                        normalize_value(value);
                    }
                    if let IrOperationKind::Constant { ty, .. } = &mut operation.kind {
                        ty.normalize_legacy_ir_named();
                    }
                }
            }
        }
        self.schema_version = HIGH_LEVEL_IR_SCHEMA_VERSION.to_owned();
    }
}

impl Program {
    /// Canonicalize this immutable Program and retain the source binding so a
    /// later validation step can issue a token tied to this exact value.
    pub fn canonicalize_for_hir(&self) -> Result<CanonicalizedProgram<'_>, CanonicalError> {
        let started = Instant::now();
        let canonical = self.canonical_form()?;
        trace_timing("hir-prelude-canonicalization", started);
        Ok(CanonicalizedProgram {
            program: self,
            canonical,
        })
    }

    pub fn lower_to_ir(&self) -> Result<HighLevelIr, IrError> {
        let prelude_started = Instant::now();
        let validation_started = Instant::now();
        let report = self.validate();
        trace_timing("ir-prelude-validation", validation_started);
        if !report.valid {
            return Err(IrError::InvalidProgram(report));
        }
        let canonical = self
            .canonicalize_for_hir()
            .expect("canonical form after successful validation")
            .canonical;
        self.lower_to_ir_validated(&canonical, prelude_started)
    }

    pub(crate) fn lower_to_ir_validated(
        &self,
        canonical: &CanonicalForm,
        prelude_started: Instant,
    ) -> Result<HighLevelIr, IrError> {
        crate::record_counter("hir_build");
        let started = prelude_started;
        let phase_started = Instant::now();
        let identities = self.semantic_identities_with_program_fingerprint(&canonical.fingerprint);
        trace_timing("ir-prelude-semantic-identities", phase_started);

        let phase_started = Instant::now();
        let graph = crate::graph::semantic_graph_with_identities(self, &identities);
        trace_timing("ir-prelude-semantic-graph", phase_started);

        let phase_started = Instant::now();
        let evidence = crate::evidence::evidence_manifest_with_identities(
            self,
            &identities,
            crate::EvidenceFreshness::Current,
        );
        trace_timing("ir-prelude-evidence-manifest", phase_started);

        let phase_started = Instant::now();
        let obligations = self.generate_obligations().obligations;
        trace_timing("ir-prelude-obligations", phase_started);
        trace_timing("ir-prelude", prelude_started);
        let mut functions = Vec::new();
        let mut state_regions = Vec::new();
        let mut transformations = Vec::new();
        let mut trace = BTreeMap::<SemanticId, TraceEntry>::new();

        let program_identity = program_id(&self.module);
        trace_entry(
            &mut trace,
            &program_identity,
            &graph,
            ir_identity("module", &program_identity, 0),
            Vec::new(),
        );

        let functions_by_identity: BTreeMap<_, _> = self
            .functions
            .iter()
            .map(|function| {
                (
                    function_id(function.identity_namespace(&self.module), &function.name),
                    function,
                )
            })
            .collect();
        let mut semantic_functions = self.functions.iter().collect::<Vec<_>>();
        semantic_functions.sort_by(|left, right| left.name.cmp(&right.name));
        for function in semantic_functions {
            if !function.generic_params.is_empty() {
                // Generic definitions are elaborated to specializations before lowering;
                // the generic template itself is not directly lowered.
                continue;
            }
            let namespace = function.identity_namespace(&self.module);
            if let Some(body) = &function.body {
                let (lowered, regions, body_transformations) = lower_executable_body(
                    self,
                    &functions_by_identity,
                    function,
                    body,
                    &graph,
                    &evidence,
                    &obligations,
                    &mut trace,
                );
                functions.push(lowered);
                state_regions.extend(regions);
                transformations.extend(body_transformations);
                continue;
            }
            let semantic_function =
                function_id(function.identity_namespace(&self.module), &function.name);
            let ir_function = ir_identity("function", &semantic_function, 0);
            trace_entry(
                &mut trace,
                &semantic_function,
                &graph,
                ir_function.clone(),
                Vec::new(),
            );
            let inputs = function
                .inputs
                .iter()
                .enumerate()
                .map(|(index, value)| IrValue {
                    identity: ir_value_identity(&semantic_function, "input", index, &value.name),
                    semantic_identity: None,
                    ty: crate::TypeSyntax::from(value.value_type.as_str()).resolve_against(self),
                    producer: None,
                })
                .collect::<Vec<_>>();
            let outputs = function
                .outputs
                .iter()
                .enumerate()
                .map(|(index, value)| IrValue {
                    identity: ir_value_identity(&semantic_function, "output", index, &value.name),
                    semantic_identity: None,
                    ty: crate::TypeSyntax::from(value.value_type.as_str()).resolve_against(self),
                    producer: None,
                })
                .collect::<Vec<_>>();
            let contracts = function
                .contracts
                .iter()
                .map(|contract| {
                    let identity = contract_id(namespace, &function.name, &contract.id);
                    trace_entry(
                        &mut trace,
                        &identity,
                        &graph,
                        ir_identity("contract", &identity, 0),
                        Vec::new(),
                    );
                    identity
                })
                .collect::<Vec<_>>();
            let assumptions = function
                .assumptions
                .iter()
                .map(|assumption| assumption_id(namespace, assumption))
                .collect::<Vec<_>>();
            let capabilities = function
                .capabilities
                .iter()
                .map(|capability| capability_id(namespace, &function.name, capability))
                .collect::<Vec<_>>();
            for assumption in &assumptions {
                trace_entry(
                    &mut trace,
                    assumption,
                    &graph,
                    ir_identity("assumption", assumption, 0),
                    Vec::new(),
                );
            }
            for capability in &capabilities {
                trace_entry(
                    &mut trace,
                    capability,
                    &graph,
                    ir_identity("capability", capability, 0),
                    Vec::new(),
                );
            }

            let mut normal_operations = Vec::new();
            let entry_identity = ir_identity("operation", &semantic_function, 0);
            normal_operations.push(IrOperation {
                identity: entry_identity,
                semantic_identity: Some(semantic_function.clone()),
                kind: IrOperationKind::FunctionEntry,
                inputs: inputs.clone(),
                outputs: Vec::new(),
                state_region: None,
                effects: Vec::new(),
                capability_uses: Vec::new(),
                contracts: contracts.clone(),
                assumptions: assumptions.clone(),
                evidence: Vec::new(),
                machine_intent: None,
                obligations: Vec::new(),
                lowering: None,
                portability: None,
            });
            for (index, contract) in function.contracts.iter().enumerate() {
                let contract_identity = contract_id(namespace, &function.name, &contract.id);
                let operation_identity = ir_identity("contract-check", &contract_identity, index);
                let evidence_refs = evidence
                    .evidence
                    .iter()
                    .filter(|record| record.property == contract_identity)
                    .map(|record| record.identity.clone())
                    .collect::<Vec<_>>();
                for evidence_identity in &evidence_refs {
                    trace_entry(
                        &mut trace,
                        evidence_identity,
                        &graph,
                        operation_identity.clone(),
                        vec![contract_identity.clone()],
                    );
                }
                normal_operations.push(IrOperation {
                    identity: operation_identity.clone(),
                    semantic_identity: Some(contract_identity.clone()),
                    kind: IrOperationKind::ContractCheck {
                        kind: contract.kind.clone(),
                    },
                    inputs: inputs.clone(),
                    outputs: Vec::new(),
                    state_region: None,
                    effects: Vec::new(),
                    capability_uses: Vec::new(),
                    contracts: vec![contract_identity.clone()],
                    assumptions: assumptions.clone(),
                    evidence: evidence_refs,
                    machine_intent: None,
                    obligations: Vec::new(),
                    lowering: None,
                    portability: None,
                });
                trace_entry(
                    &mut trace,
                    &contract_identity,
                    &graph,
                    operation_identity,
                    Vec::new(),
                );
            }
            let mut effect_occurrences = BTreeMap::<String, usize>::new();
            for effect in &function.effects {
                let canonical = serde_json::to_string(&crate::canonical::canonical_effect(effect))
                    .expect("canonical effect");
                let occurrence = effect_occurrences.entry(canonical.clone()).or_default();
                let effect_identity = effect_id(namespace, &function.name, &canonical, *occurrence);
                let capability_identity =
                    capability_id(namespace, &function.name, &effect.capability);
                let state_identity = ir_identity("state", &effect_identity, 0);
                state_regions.push(IrStateRegion {
                    identity: state_identity.clone(),
                    semantic_identity: Some(effect_identity.clone()),
                    name: effect.target.clone(),
                    kind: state_region_kind(&effect.kind),
                    capability: Some(capability_identity.clone()),
                });
                let operation_identity = ir_identity("effect", &effect_identity, *occurrence);
                normal_operations.push(IrOperation {
                    identity: operation_identity.clone(),
                    semantic_identity: Some(effect_identity.clone()),
                    kind: IrOperationKind::Effect,
                    inputs: Vec::new(),
                    outputs: Vec::new(),
                    state_region: Some(state_identity),
                    effects: vec![effect_identity.clone()],
                    capability_uses: vec![CapabilityUse {
                        capability: capability_identity.clone(),
                        semantic_declaration: Some(capability_identity),
                    }],
                    contracts: contracts.clone(),
                    assumptions: assumptions.clone(),
                    evidence: Vec::new(),
                    machine_intent: None,
                    obligations: vec![effect_obligation_identity(&effect_identity)],
                    lowering: None,
                    portability: None,
                });
                trace_entry(
                    &mut trace,
                    &effect_identity,
                    &graph,
                    operation_identity,
                    vec![effect_obligation_identity(&effect_identity)],
                );
                *occurrence += 1;
            }
            let return_identity = ir_identity("return", &semantic_function, 0);
            normal_operations.push(IrOperation {
                identity: return_identity,
                semantic_identity: Some(semantic_function.clone()),
                kind: IrOperationKind::Return,
                inputs: outputs.clone(),
                outputs: Vec::new(),
                state_region: None,
                effects: Vec::new(),
                capability_uses: Vec::new(),
                contracts: contracts.clone(),
                assumptions: assumptions.clone(),
                evidence: Vec::new(),
                machine_intent: None,
                obligations: Vec::new(),
                lowering: None,
                portability: None,
            });
            let normal_block = IrBlock {
                identity: ir_identity("block", &semantic_function, 0),
                path: PathKind::Normal,
                operations: normal_operations,
            };
            let error_block = failure_block(function, &semantic_function, PathKind::Error);
            let mut blocks = vec![normal_block.clone(), error_block.clone()];
            let mut transitions = vec![IrTransition {
                identity: ir_identity("transition", &semantic_function, 0),
                from: normal_block.identity.clone(),
                to: error_block.identity.clone(),
                path: PathKind::Error,
            }];
            if function.failure == FailureMode::Compensating {
                let compensation =
                    failure_block(function, &semantic_function, PathKind::Compensation);
                transitions.push(IrTransition {
                    identity: ir_identity("transition", &semantic_function, 1),
                    from: error_block.identity.clone(),
                    to: compensation.identity.clone(),
                    path: PathKind::Compensation,
                });
                blocks.push(compensation);
            }
            if function.failure == FailureMode::Fatal {
                let fatal = failure_block(function, &semantic_function, PathKind::Fatal);
                transitions.push(IrTransition {
                    identity: ir_identity("transition", &semantic_function, 2),
                    from: error_block.identity.clone(),
                    to: fatal.identity.clone(),
                    path: PathKind::Fatal,
                });
                blocks.push(fatal);
            }
            functions.push(IrFunction {
                identity: ir_function,
                semantic_identity: semantic_function,
                inputs,
                outputs,
                cycle_policy: BodyCyclePolicy::Legacy,
                bounded_iterations: Vec::new(),
                blocks,
                transitions,
                contracts,
                assumptions,
                capabilities,
                failure: function.failure.clone(),
            });
        }
        trace_timing("ir-functions", started);
        functions.sort_by(|left, right| left.identity.cmp(&right.identity));
        state_regions.sort_by(|left, right| left.identity.cmp(&right.identity));
        transformations.sort_by(|left, right| left.identity.cmp(&right.identity));
        let trace = TraceMap {
            entries: trace
                .into_values()
                .map(|mut entry| {
                    entry.ir_identities.sort();
                    entry.related.sort();
                    entry
                })
                .collect(),
        };
        let mut module = HighLevelIr {
            schema_version: HIGH_LEVEL_IR_SCHEMA_VERSION.to_owned(),
            semantic_identity: program_identity,
            semantic_fingerprint: canonical.fingerprint.clone(),
            content_fingerprint: String::new(),
            binding_table: self.binding_table.clone(),
            functions,
            state_regions,
            obligations,
            trace,
            transformations,
            generic_specializations: self.generic_specializations.clone(),
            proof_relationships: Vec::new(),
        };
        module.content_fingerprint = module
            .content_binding()
            .expect("validated HIR is canonicalizable");
        trace_timing("ir-total", started);
        Ok(module)
    }

    /// Lower HIR and attach admitted tranche-0.2 proof relationships,
    /// validated against the lowered HIR with the exact current dependency
    /// fingerprints. Any refusal fails the whole lowering (fail-closed):
    /// a stale relationship never survives into SSA.
    pub fn lower_to_ir_with_proofs(
        &self,
        relationships: &[crate::ProofRelationship],
        dependencies: &[String],
    ) -> Result<HighLevelIr, IrError> {
        let mut hir = self.lower_to_ir()?;
        for relationship in relationships {
            hir.attach_proof_relationship(relationship.clone(), dependencies)
                .map_err(|mismatch| IrError::ProofTransport(mismatch.to_string()))?;
        }
        Ok(hir)
    }
}

fn lower_executable_body(
    program: &Program,
    functions_by_identity: &BTreeMap<SemanticId, &Function>,
    function: &Function,
    body: &crate::FunctionBody,
    graph: &crate::SemanticGraph,
    evidence: &crate::EvidenceManifest,
    obligations: &[ObligationRecord],
    trace: &mut BTreeMap<SemanticId, TraceEntry>,
) -> (IrFunction, Vec<IrStateRegion>, Vec<TransformationRecord>) {
    let namespace = function.identity_namespace(&program.module);
    let semantic_function = function_id(namespace, &function.name);
    let body_identity = SemanticId(format!(
        "{}",
        crate::identity::body_id(namespace, &function.name)
    ));
    trace_entry(
        trace,
        &body_identity,
        graph,
        ir_identity("body", &body_identity, 0),
        Vec::new(),
    );
    let mut values = BTreeMap::<String, IrValue>::new();
    let inputs = body
        .parameters
        .iter()
        .map(|parameter| {
            let identity = parameter_id(namespace, &function.name, &parameter.id);
            let value = IrValue {
                identity: identity.clone(),
                semantic_identity: Some(identity),
                ty: parameter.ty.clone(),
                producer: None,
            };
            values.insert(parameter.id.clone(), value.clone());
            trace_entry(
                trace,
                value
                    .semantic_identity
                    .as_ref()
                    .expect("parameter identity"),
                graph,
                value.identity.clone(),
                Vec::new(),
            );
            value
        })
        .collect::<Vec<_>>();
    let outputs = function
        .outputs
        .iter()
        .enumerate()
        .map(|(index, value)| IrValue {
            identity: ir_value_identity(&semantic_function, "output", index, &value.name),
            semantic_identity: None,
            ty: crate::TypeSyntax::from(value.value_type.as_str()).resolve_against(program),
            producer: None,
        })
        .collect::<Vec<_>>();
    let contracts = function
        .contracts
        .iter()
        .map(|contract| contract_id(namespace, &function.name, &contract.id))
        .collect::<Vec<_>>();
    let assumptions = function
        .assumptions
        .iter()
        .map(|assumption| assumption_id(namespace, assumption))
        .collect::<Vec<_>>();
    let capabilities = function
        .capabilities
        .iter()
        .map(|capability| capability_id(namespace, &function.name, capability))
        .collect::<Vec<_>>();
    let mut blocks = Vec::new();
    let mut transitions = Vec::new();
    let mut regions = Vec::new();
    let mut transformations = Vec::new();
    for block in &body.blocks {
        let block_identity = body.block_identity(namespace, &function.name, &block.id);
        trace_entry(
            trace,
            &block_identity,
            graph,
            ir_identity("body-block", &block_identity, 0),
            vec![body_identity.clone()],
        );
        for parameter in &block.parameters {
            let identity = crate::identity::value_id(
                namespace,
                &function.name,
                &block.id,
                "parameter",
                &parameter.id,
            );
            values.insert(
                parameter.id.clone(),
                IrValue {
                    identity: identity.clone(),
                    semantic_identity: Some(identity.clone()),
                    ty: parameter.ty.clone(),
                    producer: None,
                },
            );
            trace_entry(
                trace,
                &identity,
                graph,
                ir_identity("body-value", &identity, 0),
                vec![block_identity.clone()],
            );
        }
        let mut operations = Vec::new();
        for operation in &block.operations {
            let semantic_operation = operation.identity(namespace, &function.name, &block.id);
            let ir_operation_identity = ir_identity("body-operation", &semantic_operation, 0);
            trace_entry(
                trace,
                &semantic_operation,
                graph,
                ir_operation_identity.clone(),
                vec![block_identity.clone()],
            );
            let inputs = operation
                .operands
                .iter()
                .filter_map(|operand| values.get(operand).cloned())
                .collect::<Vec<_>>();
            let outputs_for_operation = operation
                .results
                .iter()
                .map(|result| {
                    let identity =
                        operation.result_identity(namespace, &function.name, &block.id, &result.id);
                    let value = IrValue {
                        identity: identity.clone(),
                        semantic_identity: Some(identity.clone()),
                        ty: result.ty.clone(),
                        producer: Some(ir_operation_identity.clone()),
                    };
                    trace_entry(
                        trace,
                        &identity,
                        graph,
                        value.identity.clone(),
                        vec![semantic_operation.clone()],
                    );
                    (result.id.clone(), value)
                })
                .collect::<Vec<_>>();
            for (local, value) in &outputs_for_operation {
                values.insert(local.clone(), value.clone());
            }
            let operation_obligations = obligations
                .iter()
                .filter(|obligation| obligation.subject == semantic_operation)
                .map(|obligation| obligation.identity.clone())
                .collect::<Vec<_>>();
            let (kind, effects, capability_uses, machine_intent, state_region) = match &operation
                .kind
            {
                BodyOperationKind::Constant { value, ty } => (
                    IrOperationKind::Constant {
                        value: *value,
                        ty: ty.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::Integer {
                    operator,
                    operand_type,
                    intent,
                } => (
                    IrOperationKind::Integer {
                        operator: operator.clone(),
                        operand_type: *operand_type,
                        intent: *intent,
                    },
                    Vec::new(),
                    Vec::new(),
                    Some(machine_intent_links(program, function, block, operation)),
                    None,
                ),
                BodyOperationKind::IntegerCompare {
                    predicate,
                    operand_type,
                } => (
                    IrOperationKind::IntegerCompare {
                        predicate: predicate.clone(),
                        operand_type: *operand_type,
                    },
                    Vec::new(),
                    Vec::new(),
                    Some(machine_intent_links(program, function, block, operation)),
                    None,
                ),
                BodyOperationKind::FloatConstant { bits, ty } => (
                    IrOperationKind::FloatConstant {
                        bits: *bits,
                        ty: *ty,
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::Float { operator } => (
                    IrOperationKind::Float {
                        operator: operator.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    Some(machine_intent_links(program, function, block, operation)),
                    None,
                ),
                BodyOperationKind::FloatCompare { predicate } => (
                    IrOperationKind::FloatCompare {
                        predicate: predicate.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    Some(machine_intent_links(program, function, block, operation)),
                    None,
                ),
                BodyOperationKind::FloatIntrinsic {
                    function: intrinsic,
                } => (
                    IrOperationKind::FloatIntrinsic {
                        function: intrinsic.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    Some(machine_intent_links(program, function, block, operation)),
                    None,
                ),
                BodyOperationKind::BooleanOp { operator } => (
                    IrOperationKind::BooleanOp {
                        operator: operator.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::BooleanCompare { predicate } => (
                    IrOperationKind::BooleanCompare {
                        predicate: predicate.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::BooleanNot => (
                    IrOperationKind::BooleanNot,
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::ByteBitwise { operator } => (
                    IrOperationKind::ByteBitwise {
                        operator: operator.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::ByteShift { operator } => (
                    IrOperationKind::ByteShift {
                        operator: operator.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::ByteCompare { predicate } => (
                    IrOperationKind::ByteCompare {
                        predicate: predicate.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::ByteSequenceCompare { predicate } => (
                    IrOperationKind::ByteSequenceCompare {
                        predicate: predicate.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::Select { operand_type } => (
                    IrOperationKind::Select {
                        operand_type: operand_type.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::SequenceReplace {
                    element_type,
                    bound,
                    evidence,
                } => (
                    IrOperationKind::SequenceReplace {
                        element_type: element_type.clone(),
                        bound: bound.clone(),
                        evidence: evidence.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::BoundCheck { bound } => (
                    IrOperationKind::BoundCheck {
                        bound: bound.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::SequenceCopy {
                    element_type,
                    dst_bound,
                    src_bound,
                    evidence,
                } => (
                    IrOperationKind::SequenceCopy {
                        element_type: element_type.clone(),
                        dst_bound: dst_bound.clone(),
                        src_bound: src_bound.clone(),
                        evidence: evidence.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::VectorConstruct {
                    element_type,
                    lanes,
                } => (
                    IrOperationKind::VectorConstruct {
                        element_type: element_type.clone(),
                        lanes: *lanes,
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::VectorSplat {
                    element_type,
                    lanes,
                } => (
                    IrOperationKind::VectorSplat {
                        element_type: element_type.clone(),
                        lanes: *lanes,
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::VectorExtract {
                    element_type,
                    lanes,
                    evidence,
                } => (
                    IrOperationKind::VectorExtract {
                        element_type: element_type.clone(),
                        lanes: *lanes,
                        evidence: evidence.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::VectorReplace {
                    element_type,
                    lanes,
                    evidence,
                } => (
                    IrOperationKind::VectorReplace {
                        element_type: element_type.clone(),
                        lanes: *lanes,
                        evidence: evidence.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::VectorBinary {
                    operator,
                    element_type,
                    lanes,
                    intent,
                } => (
                    IrOperationKind::VectorBinary {
                        operator: operator.clone(),
                        element_type: element_type.clone(),
                        lanes: *lanes,
                        intent: *intent,
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::VectorCompare {
                    predicate,
                    element_type,
                    lanes,
                } => (
                    IrOperationKind::VectorCompare {
                        predicate: predicate.clone(),
                        element_type: element_type.clone(),
                        lanes: *lanes,
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::MaskBinary { operator, lanes } => (
                    IrOperationKind::MaskBinary {
                        operator: operator.clone(),
                        lanes: *lanes,
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::MaskNot { lanes } => (
                    IrOperationKind::MaskNot { lanes: *lanes },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::MaskReduce { operator, lanes } => (
                    IrOperationKind::MaskReduce {
                        operator: operator.clone(),
                        lanes: *lanes,
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::VectorReduce {
                    operator,
                    element_type,
                    lanes,
                    intent,
                } => (
                    IrOperationKind::VectorReduce {
                        operator: operator.clone(),
                        element_type: element_type.clone(),
                        lanes: *lanes,
                        intent: *intent,
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::Convert { from, to } => (
                    IrOperationKind::Convert {
                        from: from.clone(),
                        to: to.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::SequenceConstruct {
                    element_type,
                    length,
                } => (
                    IrOperationKind::SequenceConstruct {
                        element_type: element_type.clone(),
                        length: *length,
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::SequenceProject { bound, evidence } => (
                    IrOperationKind::SequenceProject {
                        bound: bound.clone(),
                        evidence: evidence.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::SequenceLength { bound } => (
                    IrOperationKind::SequenceLength {
                        bound: bound.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::ViewConstruct {
                    source_bound,
                    view_bound,
                } => (
                    IrOperationKind::ViewConstruct {
                        source_bound: source_bound.clone(),
                        view_bound: view_bound.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::ViewNarrow {
                    source_cap,
                    new_cap,
                } => (
                    IrOperationKind::ViewNarrow {
                        source_cap: *source_cap,
                        new_cap: *new_cap,
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::FiniteConstruct {
                    type_identity,
                    variant_identity,
                    discriminant,
                    payload_fields,
                } => (
                    IrOperationKind::FiniteConstruct {
                        type_identity: type_identity.clone(),
                        variant_identity: variant_identity.clone(),
                        discriminant: *discriminant,
                        payload_fields: payload_fields.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::FinitePayloadProject {
                    type_identity,
                    variant_identity,
                    discriminant,
                    field,
                } => (
                    IrOperationKind::FinitePayloadProject {
                        type_identity: type_identity.clone(),
                        variant_identity: variant_identity.clone(),
                        discriminant: *discriminant,
                        field: field.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::FiniteIsVariant {
                    type_identity,
                    variant_identity,
                    discriminant,
                } => (
                    IrOperationKind::FiniteIsVariant {
                        type_identity: type_identity.clone(),
                        variant_identity: variant_identity.clone(),
                        discriminant: *discriminant,
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::RecordConstruct {
                    type_identity,
                    field_names,
                } => (
                    IrOperationKind::RecordConstruct {
                        type_identity: type_identity.clone(),
                        field_names: field_names.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::RecordProject {
                    type_identity,
                    field,
                } => (
                    IrOperationKind::RecordProject {
                        type_identity: type_identity.clone(),
                        field: field.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
                BodyOperationKind::Call {
                    function: callee_identity,
                    function_name,
                    required_capabilities,
                    effects,
                    ..
                } => {
                    let simple_name = function_name.rsplit('.').next().unwrap_or(function_name);
                    let callee = functions_by_identity
                        .get(callee_identity)
                        .copied()
                        .filter(|candidate| candidate.name == simple_name)
                        .expect("validated call target");
                    (
                        IrOperationKind::Call {
                            function: callee_identity.clone(),
                            required_capabilities: required_capabilities
                                .iter()
                                .map(|capability| {
                                    capability_id(namespace, &function.name, capability)
                                })
                                .collect(),
                        },
                        effects
                            .iter()
                            .map(|effect| declared_effect_identity(program, callee, effect))
                            .collect(),
                        required_capabilities
                            .iter()
                            .map(|capability| {
                                let identity = capability_id(namespace, &function.name, capability);
                                CapabilityUse {
                                    capability: identity.clone(),
                                    semantic_declaration: Some(identity),
                                }
                            })
                            .collect(),
                        None,
                        None,
                    )
                }
                BodyOperationKind::Effect { effect, .. } => {
                    let effect_identity = declared_effect_identity(program, function, effect);
                    let capability = capability_id(namespace, &function.name, &effect.capability);
                    let state_identity = ir_identity("state", &effect_identity, 0);
                    regions.push(IrStateRegion {
                        identity: state_identity.clone(),
                        semantic_identity: Some(effect_identity.clone()),
                        name: effect.target.clone(),
                        kind: state_region_kind(&effect.kind),
                        capability: Some(capability.clone()),
                    });
                    (
                        IrOperationKind::Effect,
                        vec![effect_identity],
                        vec![CapabilityUse {
                            capability: capability.clone(),
                            semantic_declaration: Some(capability),
                        }],
                        None,
                        Some(state_identity),
                    )
                }
                BodyOperationKind::HostCall {
                    capability,
                    operation,
                } => {
                    // The declared host effect is the authority record;
                    // the call carries no other effects. The target
                    // mirrors declaration elaboration, which anchors
                    // declared effects to the function name.
                    let declared = crate::Effect {
                        kind: crate::host_call_effect_kind(operation).to_owned(),
                        target: function.name.clone(),
                        capability: capability.clone(),
                    };
                    let effect_identity = declared_effect_identity(program, function, &declared);
                    let capability_identity = capability_id(namespace, &function.name, capability);
                    let state_identity = ir_identity("state", &effect_identity, 0);
                    regions.push(IrStateRegion {
                        identity: state_identity.clone(),
                        semantic_identity: Some(effect_identity.clone()),
                        name: operation.clone(),
                        kind: StateRegionKind::CapabilityControlled,
                        capability: Some(capability_identity.clone()),
                    });
                    (
                        IrOperationKind::HostCall {
                            capability: capability.clone(),
                            operation: operation.clone(),
                        },
                        vec![effect_identity],
                        vec![CapabilityUse {
                            capability: capability_identity.clone(),
                            semantic_declaration: Some(capability_identity),
                        }],
                        None,
                        Some(state_identity),
                    )
                }
                BodyOperationKind::RuntimeCheck {
                    obligation,
                    fact,
                    failure,
                } => (
                    IrOperationKind::RuntimeCheck {
                        obligation: obligation.clone(),
                        fact: fact.identity.clone(),
                        failure: failure.clone(),
                    },
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
            };
            let operation = IrOperation {
                identity: ir_operation_identity,
                semantic_identity: Some(semantic_operation.clone()),
                kind,
                inputs,
                outputs: outputs_for_operation
                    .into_iter()
                    .map(|(_, value)| value)
                    .collect(),
                state_region,
                effects,
                capability_uses,
                contracts: operation
                    .contracts
                    .iter()
                    .map(|contract| contract_id(namespace, &function.name, contract))
                    .collect(),
                assumptions: operation
                    .assumptions
                    .iter()
                    .map(|assumption| assumption_id(namespace, assumption))
                    .collect(),
                evidence: operation_evidence(evidence, program, function, operation),
                machine_intent,
                obligations: operation_obligations,
                lowering: operation.lowering.clone(),
                portability: operation.portability.clone(),
            };
            let mut transformation = TransformationRecord::new(
                semantic_operation.clone(),
                operation.identity.clone(),
                "semantic-body-to-high-level-ir".to_owned(),
                semantic_operation.clone(),
                TargetIdentity {
                    identity: SemanticId("mncs:0.3:target:portable".to_owned()),
                    family: "portable".to_owned(),
                    features: Vec::new(),
                    integer_widths: vec![8, 16, 32, 64, 128],
                    abi: None,
                },
                SemanticId("mncs:0.3:lowering:executable-body".to_owned()),
            );
            transformation
                .obligations_required
                .clone_from(&operation.obligations);
            transformation
                .evidence_consumed
                .clone_from(&operation.evidence);
            if let IrOperationKind::RuntimeCheck { fact, .. } = &operation.kind {
                transformation
                    .runtime_checks_inserted
                    .push(operation.identity.clone());
                transformation.facts_established.push(fact.clone());
            }
            if matches!(operation.kind, IrOperationKind::Integer { .. }) {
                transformation
                    .backend_promises_withheld
                    .push("no-overflow".to_owned());
            }
            transformations.push(transformation);
            operations.push(operation);
        }
        let block_ir_identity = ir_identity("body-block", &block_identity, 0);
        match &block.terminator {
            BodyTerminator::Failure { .. } => {}
            BodyTerminator::Return { values: returned } => {
                let return_operation = IrOperation {
                    identity: ir_identity("body-return", &block_identity, 0),
                    semantic_identity: None,
                    kind: IrOperationKind::Return,
                    inputs: returned
                        .iter()
                        .filter_map(|value| values.get(value).cloned())
                        .collect(),
                    outputs: Vec::new(),
                    state_region: None,
                    effects: Vec::new(),
                    capability_uses: Vec::new(),
                    contracts: contracts.clone(),
                    assumptions: assumptions.clone(),
                    evidence: Vec::new(),
                    machine_intent: None,
                    obligations: Vec::new(),
                    lowering: None,
                    portability: None,
                };
                operations.push(return_operation);
            }
            BodyTerminator::Branch { target, .. } => transitions.push(IrTransition {
                identity: ir_identity("body-transition", &block_identity, transitions.len()),
                from: block_ir_identity.clone(),
                to: ir_identity(
                    "body-block",
                    &body.block_identity(namespace, &function.name, target),
                    0,
                ),
                path: PathKind::Normal,
            }),
            BodyTerminator::ConditionalBranch {
                then_target,
                else_target,
                ..
            } => {
                for target in [then_target, else_target] {
                    transitions.push(IrTransition {
                        identity: ir_identity(
                            "body-transition",
                            &block_identity,
                            transitions.len(),
                        ),
                        from: block_ir_identity.clone(),
                        to: ir_identity(
                            "body-block",
                            &body.block_identity(namespace, &function.name, target),
                            0,
                        ),
                        path: PathKind::Normal,
                    });
                }
            }
        }
        blocks.push(IrBlock {
            identity: block_ir_identity,
            path: PathKind::Normal,
            operations,
        });
    }
    let error_block = failure_block(function, &semantic_function, PathKind::Error);
    blocks.push(error_block.clone());
    if let Some(last) = blocks.iter().rev().nth(1) {
        transitions.push(IrTransition {
            identity: ir_identity("body-error-transition", &last.identity, 0),
            from: last.identity.clone(),
            to: error_block.identity.clone(),
            path: PathKind::Error,
        });
    }
    if function.failure == FailureMode::Compensating {
        let compensation = failure_block(function, &semantic_function, PathKind::Compensation);
        transitions.push(IrTransition {
            identity: ir_identity("body-compensation-transition", &error_block.identity, 0),
            from: error_block.identity.clone(),
            to: compensation.identity.clone(),
            path: PathKind::Compensation,
        });
        blocks.push(compensation);
    }
    if function.failure == FailureMode::Fatal {
        let fatal = failure_block(function, &semantic_function, PathKind::Fatal);
        transitions.push(IrTransition {
            identity: ir_identity("body-fatal-transition", &error_block.identity, 0),
            from: error_block.identity.clone(),
            to: fatal.identity.clone(),
            path: PathKind::Fatal,
        });
        blocks.push(fatal);
    }
    let bounded_iterations = body
        .bounded_iterations
        .iter()
        .map(|iteration| {
            let identity = crate::identity::iteration_id(namespace, &function.name, &iteration.id);
            let block_identity = |block: &str| {
                ir_identity(
                    "body-block",
                    &body.block_identity(namespace, &function.name, block),
                    0,
                )
            };
            let obligations = [
                "iteration-bound-valid",
                "iteration-resource-ceiling",
                "iteration-exact-resource-cost",
                "iteration-authority-closure",
                "iteration-state-preservation",
                "iteration-completion-modes",
            ]
            .into_iter()
            .map(|kind| crate::obligations::body_obligation_id(kind, &identity))
            .collect();
            IrBoundedIteration {
                domain: iteration.domain.clone(),
                identity,
                bound: iteration.bound,
                state_type: iteration.state_type.clone(),
                preheader: block_identity(&iteration.preheader),
                header: block_identity(&iteration.header),
                body_entry: block_identity(&iteration.body_entry),
                backedge: block_identity(&iteration.backedge),
                exit: block_identity(&iteration.exit),
                body_blocks: iteration
                    .body_blocks
                    .iter()
                    .map(|block| block_identity(block))
                    .collect(),
                callees: iteration.callees.clone(),
                required_capabilities: iteration
                    .required_capabilities
                    .iter()
                    .map(|capability| capability_id(namespace, &function.name, capability))
                    .collect(),
                completion_modes: iteration.completion_modes.clone(),
                obligations,
            }
        })
        .collect();
    (
        IrFunction {
            identity: ir_identity("function", &semantic_function, 0),
            semantic_identity: semantic_function,
            inputs,
            outputs,
            cycle_policy: body.cycle_policy,
            bounded_iterations,
            blocks,
            transitions,
            contracts,
            assumptions,
            capabilities,
            failure: function.failure.clone(),
        },
        regions,
        transformations,
    )
}

impl MachineIntentExpression {
    pub fn lower_to_ir_operation(&self) -> IrOperation {
        let node: HighLevelIrNode = self.lower_to_high_level_ir();
        let links = MachineIntentLinks {
            operation_identity: node.operation_identity.clone(),
            intent_identity: node.intent_identity,
            fact_identities: node.fact_identities,
            preference_identities: self
                .preferences
                .iter()
                .map(|preference| preference.identity.clone())
                .collect(),
            requirement_identities: node.requirement_identities,
            obligation_identities: node.obligation_identities,
            capability_identities: Vec::new(),
        };
        IrOperation {
            identity: ir_identity("machine-intent", &links.operation_identity, 0),
            semantic_identity: Some(links.operation_identity.clone()),
            kind: IrOperationKind::MachineIntent,
            inputs: Vec::new(),
            outputs: Vec::new(),
            state_region: None,
            effects: Vec::new(),
            capability_uses: Vec::new(),
            contracts: Vec::new(),
            assumptions: Vec::new(),
            evidence: Vec::new(),
            machine_intent: Some(links.clone()),
            obligations: links.obligation_identities,
            lowering: None,
            portability: None,
        }
    }
}

impl AlignmentCapability {
    pub fn to_ir_capability_use(&self) -> CapabilityUse {
        CapabilityUse {
            capability: self.identity.clone(),
            semantic_declaration: Some(self.subject.clone()),
        }
    }
}

fn trace_entry(
    trace: &mut BTreeMap<SemanticId, TraceEntry>,
    semantic_identity: &SemanticId,
    graph: &crate::SemanticGraph,
    ir_identity: SemanticId,
    related: Vec<SemanticId>,
) {
    let graph_node = graph
        .nodes
        .iter()
        .find(|node| node.identity == *semantic_identity)
        .map(|node| node.identity.clone());
    let entry = trace
        .entry(semantic_identity.clone())
        .or_insert_with(|| TraceEntry {
            semantic_identity: semantic_identity.clone(),
            graph_node,
            ir_identities: Vec::new(),
            related: Vec::new(),
        });
    entry.ir_identities.push(ir_identity);
    entry.related.extend(related);
}

fn declared_effect_identity(
    program: &Program,
    function: &Function,
    effect: &crate::Effect,
) -> SemanticId {
    let canonical =
        serde_json::to_string(&crate::canonical::canonical_effect(effect)).expect("body effect");
    let occurrence = function
        .effects
        .iter()
        .position(|declared| declared == effect)
        .unwrap_or(0);
    effect_id(
        function.identity_namespace(&program.module),
        &function.name,
        &canonical,
        occurrence,
    )
}

fn operation_evidence(
    evidence: &crate::EvidenceManifest,
    program: &Program,
    function: &Function,
    operation: &BodyOperation,
) -> Vec<SemanticId> {
    let contracts = operation
        .contracts
        .iter()
        .map(|contract| {
            contract_id(
                function.identity_namespace(&program.module),
                &function.name,
                contract,
            )
        })
        .collect::<BTreeSet<_>>();
    evidence
        .evidence
        .iter()
        .filter(|record| contracts.contains(&record.property))
        .map(|record| record.identity.clone())
        .collect()
}

fn machine_intent_links(
    program: &Program,
    function: &Function,
    block: &crate::BodyBlock,
    operation: &BodyOperation,
) -> MachineIntentLinks {
    let namespace = function.identity_namespace(&program.module);
    let operation_identity = operation.identity(namespace, &function.name, &block.id);
    let machine_identity = operation
        .machine_intent_identity(namespace, &function.name, &block.id)
        .unwrap_or_else(|| machine_intent_id(namespace, &function.name, &block.id, &operation.id));
    let spec = operation.machine_intent.as_ref();
    MachineIntentLinks {
        operation_identity,
        intent_identity: spec
            .map(|spec| spec.intent.identity.clone())
            .unwrap_or_else(|| SemanticId(format!("{}:intent", machine_identity.0))),
        fact_identities: spec
            .map(|spec| {
                spec.facts
                    .iter()
                    .map(|fact| fact.identity.clone())
                    .collect()
            })
            .unwrap_or_default(),
        preference_identities: spec
            .map(|spec| {
                spec.preferences
                    .iter()
                    .map(|preference| preference.identity.clone())
                    .collect()
            })
            .unwrap_or_default(),
        requirement_identities: spec
            .map(|spec| {
                spec.requirements
                    .iter()
                    .map(|requirement| requirement.identity.clone())
                    .collect()
            })
            .unwrap_or_default(),
        obligation_identities: spec
            .map(|spec| {
                spec.obligations
                    .iter()
                    .map(|obligation| obligation.identity.clone())
                    .collect()
            })
            .unwrap_or_default(),
        capability_identities: Vec::new(),
    }
}

fn failure_block(function: &Function, semantic_function: &SemanticId, path: PathKind) -> IrBlock {
    let path_kind = match path {
        PathKind::Error => FailurePathKind::Error,
        PathKind::Compensation => FailurePathKind::Compensation,
        PathKind::Fatal => FailurePathKind::Fatal,
        PathKind::Normal => FailurePathKind::Error,
    };
    let identity = ir_identity("block", semantic_function, path as usize + 1);
    IrBlock {
        identity: identity.clone(),
        path,
        operations: vec![IrOperation {
            identity: ir_identity("failure", semantic_function, path as usize + 1),
            semantic_identity: Some(semantic_function.clone()),
            kind: IrOperationKind::Failure {
                path: path_kind,
                mode: function.failure.clone(),
            },
            inputs: Vec::new(),
            outputs: Vec::new(),
            state_region: None,
            effects: Vec::new(),
            capability_uses: Vec::new(),
            contracts: Vec::new(),
            assumptions: Vec::new(),
            evidence: Vec::new(),
            machine_intent: None,
            obligations: Vec::new(),
            lowering: None,
            portability: None,
        }],
    }
}

fn state_region_kind(kind: &str) -> StateRegionKind {
    match kind.to_ascii_lowercase().as_str() {
        "write" | "append" | "storage" => StateRegionKind::Storage,
        "read" | "observe" => StateRegionKind::External,
        _ => StateRegionKind::CapabilityControlled,
    }
}

fn ir_identity(kind: &str, semantic_identity: &SemanticId, ordinal: usize) -> SemanticId {
    SemanticId(format!(
        "mncs:0.3:ir:{kind}:{}:{ordinal}",
        sha256_hex(semantic_identity.0.as_bytes())
    ))
}

fn ir_value_identity(function: &SemanticId, role: &str, ordinal: usize, name: &str) -> SemanticId {
    SemanticId(format!(
        "mncs:0.3:ir:value:{}:{role}:{ordinal}:{}",
        sha256_hex(function.0.as_bytes()),
        sha256_hex(name.as_bytes())
    ))
}

pub(crate) fn effect_obligation_identity(effect: &SemanticId) -> SemanticId {
    SemanticId(format!(
        "mncs:0.2:obligation:effect-authorized:{}",
        sha256_hex(effect.0.as_bytes())
    ))
}

#[cfg(test)]
mod tests {
    use crate::validation::tests::valid_program;
    use crate::{
        ArithmeticIntent, EvidenceFreshness, IntegerOperation, IntegerType, Intent,
        MachineIntentExpression, Obligation, ObligationStatus, Requirement, SemanticId,
    };

    #[test]
    fn semantic_program_lowers_to_deterministic_ir_with_failure_and_authority_paths() {
        let program = valid_program();
        let left = program.lower_to_ir().expect("IR");
        let right = program.lower_to_ir().expect("IR");
        assert_eq!(left, right);
        assert_eq!(left.fingerprint().unwrap(), right.fingerprint().unwrap());
        let function = &left.functions[0];
        assert_eq!(function.blocks.len(), 2);
        assert!(function.blocks[0].operations.iter().any(|operation| {
            operation
                .capability_uses
                .iter()
                .any(|usage| usage.semantic_declaration.is_some())
        }));
        assert!(left.trace_for(&function.semantic_identity).is_some());
    }

    #[test]
    fn validated_hir_prelude_reuses_canonical_identity_and_preserves_facts() {
        let program = valid_program();
        let canonical = program.canonical_form().expect("canonical form");
        let public_identities = program.semantic_identities();
        let reused_identities =
            program.semantic_identities_with_program_fingerprint(&canonical.fingerprint);
        assert_eq!(public_identities, reused_identities);

        let public_graph = program.semantic_graph().expect("semantic graph");
        let reused_graph =
            crate::graph::semantic_graph_with_identities(&program, &reused_identities);
        assert_eq!(public_graph, reused_graph);

        let public_manifest = program.evidence_manifest().expect("evidence manifest");
        let reused_manifest = crate::evidence::evidence_manifest_with_identities(
            &program,
            &reused_identities,
            EvidenceFreshness::Current,
        );
        assert_eq!(public_manifest, reused_manifest);

        let public_ir = program.lower_to_ir().expect("public HIR lowering");
        let validated = program
            .canonicalize_for_hir()
            .expect("bound canonical form")
            .validate()
            .expect("valid Program");
        let validated_ir = validated.lower_to_ir().expect("validated HIR lowering");
        assert_eq!(public_ir, validated_ir);
        assert_eq!(
            public_ir.fingerprint().expect("HIR fingerprint"),
            validated_ir.fingerprint().expect("HIR fingerprint")
        );
    }

    #[test]
    fn canonicalized_program_preserves_invalid_report() {
        let mut invalid = valid_program();
        invalid.schema_version = "unsupported".to_owned();
        let expected = invalid.validate();
        let actual = match invalid
            .canonicalize_for_hir()
            .expect("canonical form remains representable")
            .validate()
        {
            Ok(_) => panic!("invalid Program was accepted"),
            Err(report) => report,
        };
        assert_eq!(actual, expected);
    }

    #[test]
    fn machine_intent_lowering_keeps_requirements_and_unknown_obligations() {
        let operation = IntegerOperation {
            operator: "add".to_owned(),
            operand_type: IntegerType {
                bits: 8,
                signed: true,
            },
            left: 1,
            right: 2,
            intent: ArithmeticIntent::Checked,
        };
        let expression = MachineIntentExpression {
            operation: operation.clone(),
            intent: Intent {
                identity: SemanticId("intent:checked".to_owned()),
                statement: "retain overflow behavior".to_owned(),
            },
            preferences: vec![],
            facts: vec![],
            requirements: vec![Requirement {
                identity: SemanticId("requirement:no-overflow".to_owned()),
                subject: operation.identity(),
                statement: "no overflow".to_owned(),
            }],
            obligations: vec![Obligation {
                identity: SemanticId("obligation:no-overflow".to_owned()),
                subject: operation.identity(),
                requirement: SemanticId("requirement:no-overflow".to_owned()),
                status: ObligationStatus::Unknown,
                freshness: EvidenceFreshness::Current,
                method: "not-yet-verified".to_owned(),
            }],
        };
        let ir = expression.lower_to_ir_operation();
        let links = ir.machine_intent.expect("links");
        assert_eq!(links.operation_identity, operation.identity());
        assert_eq!(
            links.obligation_identities,
            vec![SemanticId("obligation:no-overflow".to_owned())]
        );
        assert_eq!(ir.obligations, links.obligation_identities);
    }
}
