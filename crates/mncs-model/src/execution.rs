//! Deterministic, bounded reference execution for the validated executable body subset.
//!
//! This module is deliberately not a runtime or backend. It executes only
//! semantics already represented by a validated `FunctionBody`, records a
//! bounded identity trace, and returns explicit results for unsupported or
//! resource-bounded cases.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
    time::Instant,
};

use serde::{Deserialize, Serialize};

use crate::canonical::{canonical_json_value, sha256_hex};
use crate::identity::{function_id, parameter_id, value_id, SemanticId};
use crate::process::{MAX_CAPTURE_BYTES, PROCESS_LAUNCH_VECTOR_CAPACITY};
use crate::structured::canonical_external_value;
use crate::{
    ArithmeticIntent, BodyBlock, BodyOperation, BodyOperationKind, BodyParameter, BodyTerminator,
    BodyType, BoundsEvidence, FiniteType, FiniteVariant, FloatType, Function, FunctionBody,
    IntegerType, Program, RecordField, RecordType, SequenceBound, SsaModule, MAX_SEQUENCE_BOUND,
    SUPPORTED_SCHEMA_VERSION,
};

/// Recover the `f64` of a float boundary value.
pub fn float_value(value: &ExecutionValue) -> Option<f64> {
    match value {
        ExecutionValue::Float { bits, .. } => Some(f64::from_bits(*bits)),
        _ => None,
    }
}

/// IEEE-754 binary64 arithmetic with the fail-closed trap rule: a
/// non-finite input or result evaluates to `None` (runtime failure),
/// so NaN payloads never cross backend boundaries and every backend
/// agrees on every produced value.
pub fn evaluate_float(operator: &str, left: f64, right: f64) -> Option<f64> {
    if !left.is_finite() || !right.is_finite() {
        return None;
    }
    let value = match operator {
        "add" => left + right,
        "sub" => left - right,
        "mul" => left * right,
        "div" => left / right,
        _ => return None,
    };
    value.is_finite().then_some(value)
}

/// Binary64 comparison with the fail-closed trap rule: non-finite
/// operands evaluate to `None` (runtime failure), since only `Float`
/// results (trapped) and finite constants otherwise reach this point —
/// except for float-typed parameters, which cross the boundary unchecked.
pub fn compare_floats(predicate: &str, left: f64, right: f64) -> Option<bool> {
    if !left.is_finite() || !right.is_finite() {
        return None;
    }
    Some(match predicate {
        "eq" => left == right,
        "ne" => left != right,
        "lt" => left < right,
        "le" => left <= right,
        "gt" => left > right,
        "ge" => left >= right,
        _ => return None,
    })
}
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use sha2::{Digest, Sha256};

pub const EXECUTION_REQUEST_SCHEMA_VERSION: &str = "0.1";
pub const EXECUTION_RESULT_SCHEMA_VERSION: &str = "0.1";
/// Versioned wrapper for a semantic execution plus an optional bounded
/// observation stream.  The semantic result remains the authority for the
/// execution verdict; observations are explanatory evidence.
pub const EXECUTION_OBSERVED_SCHEMA_VERSION: &str = "mncs.execution-observed/1";
/// Version of the language-owned bounded execution-observation stream.
pub const EXECUTION_OBSERVATION_SCHEMA_VERSION: &str = "mncs.execution-observation/1";
pub const EXECUTION_OBSERVATION_POLICY_SCHEMA_VERSION: &str = "mncs.execution-observation-policy/1";
pub const EXECUTION_CORPUS_SCHEMA_VERSION: &str = "0.1";
pub const EXECUTION_CORPUS_SCHEMA_VERSION_0_2: &str = "0.2";
pub const EXECUTION_CORPUS_SCHEMA_VERSION_0_3: &str = "0.3";
pub const EXECUTION_COMPARISON_SCHEMA_VERSION: &str = "0.1";
pub const STATEFUL_EXECUTION_SCHEMA_VERSION: &str = "0.1";
pub const STATEFUL_EXECUTION_COMPARISON_SCHEMA_VERSION: &str = "0.1";
/// Maximum bounded reference work for one request. Large aggregate model
/// finals may legitimately cross one million SSA instructions; the bound is
/// still finite and is surfaced as `BudgetExhausted` when exceeded.
/// A bounded document fold may consume sixteen former 8M-step requests.
/// This ceiling requires an explicit budget. Callers retain their defaults.
pub const MAX_EXECUTION_BUDGET: u64 = 128_000_000;
pub const MAX_STATEFUL_CALLS: u32 = 4096;
const MAX_TRACE_ENTRIES: usize = 256;
pub const MAX_OBSERVATION_EVENTS: usize = 4096;
pub const MAX_OBSERVATION_VALUES: usize = 2048;
pub const MAX_OBSERVATION_VALUE_BYTES: usize = 64 * 1024;
const BODY_RUNTIME_PROFILE_PROGRESS_INTERVAL_STEPS: u64 = 250_000;
const MIN_REUSED_SEQUENCE_VALIDATION_ITEMS: usize = 2048;
const MAX_REUSED_SEQUENCE_ESTIMATE_CHILDREN: usize = 64;

#[derive(Debug, Default, Serialize)]
struct BodyFunctionProfile {
    calls: u64,
    steps: u64,
    inclusive_ns: u128,
    exclusive_ns: u128,
    max_inclusive_ns: u128,
}

struct ActiveBodyProfileFrame {
    function: String,
    started: Instant,
    child_elapsed_ns: u128,
    child_steps: u64,
    last_progress_steps: u64,
}

impl ActiveBodyProfileFrame {
    fn progress_due(&mut self, frame_steps: u64) -> bool {
        if frame_steps.saturating_sub(self.last_progress_steps)
            < BODY_RUNTIME_PROFILE_PROGRESS_INTERVAL_STEPS
        {
            return false;
        }
        self.last_progress_steps = frame_steps;
        true
    }
}

/// Opt-in timing for the reference body executor. The normal execution path
/// keeps no frame samples; when enabled, each call boundary records one timer
/// and derives local step counts from the already accumulated result.
struct BodyExecutionProfile {
    enabled: bool,
    started: Option<Instant>,
    frames: Vec<ActiveBodyProfileFrame>,
    functions: BTreeMap<String, BodyFunctionProfile>,
}

impl BodyExecutionProfile {
    fn new() -> Self {
        let enabled = std::env::var_os("MNCS_RUNTIME_PROFILE").is_some();
        Self {
            enabled,
            started: enabled.then(Instant::now),
            frames: Vec::new(),
            functions: BTreeMap::new(),
        }
    }

    fn enter(&mut self, target: &ExecutionTarget) {
        if !self.enabled {
            return;
        }
        self.frames.push(ActiveBodyProfileFrame {
            function: function_id(&target.module, &target.function).0,
            started: Instant::now(),
            child_elapsed_ns: 0,
            child_steps: 0,
            last_progress_steps: 0,
        });
    }

    fn leave(&mut self, subtree_steps: u64) {
        if !self.enabled {
            return;
        }
        let Some(frame) = self.frames.pop() else {
            return;
        };
        let inclusive_ns = frame.started.elapsed().as_nanos();
        let exclusive_ns = inclusive_ns.saturating_sub(frame.child_elapsed_ns);
        let local_steps = subtree_steps.saturating_sub(frame.child_steps);
        let profile = self.functions.entry(frame.function).or_default();
        profile.calls = profile.calls.saturating_add(1);
        profile.steps = profile.steps.saturating_add(local_steps);
        profile.inclusive_ns = profile.inclusive_ns.saturating_add(inclusive_ns);
        profile.exclusive_ns = profile.exclusive_ns.saturating_add(exclusive_ns);
        profile.max_inclusive_ns = profile.max_inclusive_ns.max(inclusive_ns);
        if let Some(parent) = self.frames.last_mut() {
            parent.child_elapsed_ns = parent.child_elapsed_ns.saturating_add(inclusive_ns);
            parent.child_steps = parent.child_steps.saturating_add(subtree_steps);
        }
    }

    #[inline]
    fn progress(
        &mut self,
        module: &str,
        function: &str,
        block: &str,
        call_depth: u64,
        frame_steps: u64,
        step_budget: u64,
    ) {
        if !self.enabled {
            return;
        }
        let Some(frame) = self.frames.last_mut() else {
            return;
        };
        if !frame.progress_due(frame_steps) {
            return;
        }
        let function_identity = frame.function.clone();
        let elapsed_ns = self
            .started
            .map_or(0, |started| started.elapsed().as_nanos());
        eprintln!(
            "mncs-body-runtime-progress {}",
            serde_json::json!({
                "schema_version": "mncs.language.body-runtime-progress/1",
                "pid": std::process::id(),
                "step_scope": "current_function_frame",
                "function_identity": function_identity,
                "module": module,
                "function": function,
                "block": block,
                "call_depth": call_depth,
                "frame_steps": frame_steps,
                "step_budget": step_budget,
                "progress_interval_steps": BODY_RUNTIME_PROFILE_PROGRESS_INTERVAL_STEPS,
                "elapsed_ns": elapsed_ns,
            })
        );
    }

    fn emit(&self, request: &ExecutionRequest, result: &ExecutionResult) {
        if !self.enabled {
            return;
        }
        let profiled_steps = self
            .functions
            .values()
            .fold(0u64, |total, profile| total.saturating_add(profile.steps));
        eprintln!(
            "mncs-body-runtime-profile {}",
            serde_json::json!({
                "schema_version": "mncs.language.body-runtime-profile/1",
                "pid": std::process::id(),
                "program_identity": result.program_identity,
                "program_fingerprint": result.program_fingerprint,
                "target": request.target,
                "status": result.status,
                "steps": result.steps,
                "profiled_steps": profiled_steps,
                "step_count_matches_result": profiled_steps == result.steps,
                "elapsed_ns": self
                    .started
                    .map_or(0, |started| started.elapsed().as_nanos()),
                "functions": self.functions,
            })
        );
    }
}

pub fn execution_corpus_schema_supported(schema_version: &str) -> bool {
    matches!(
        schema_version,
        EXECUTION_CORPUS_SCHEMA_VERSION
            | EXECUTION_CORPUS_SCHEMA_VERSION_0_2
            | EXECUTION_CORPUS_SCHEMA_VERSION_0_3
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionTarget {
    pub module: String,
    pub function: String,
}

/// One explicit generic argument on an execution request (P1-013/P2-003:
/// host invocation of generic entrypoints).
///
/// A host names a concrete specialization exactly as source does, without
/// a hand-written wrapper: `{"kind": "nat", "value": 8}` selects `W = 8`
/// and `{"kind": "type", "type": "i64"}` selects `T = i64`. Type spellings
/// are canonical semantic names (`i64`, `[i64; 8]`, `[byte; up_to 16]`,
/// `vec<i64, 4>`, a declared record/finite name or nominal identity) and
/// resolve against the linked program exactly like an in-language
/// explicit `<...>` argument, so host spellings and source spellings name
/// one deterministic instantiation. Inferred (omitted) arguments are not
/// a boundary concept: the host always spells every parameter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExecutionTypeArgument {
    Type {
        #[serde(rename = "type")]
        ty: String,
    },
    Nat {
        value: u32,
    },
}

impl ExecutionTypeArgument {
    /// Program-independent normalization for artifact entrypoint lookup.
    /// Structural spellings canonicalize (`[i64;8]` and `[i64; 8]` agree);
    /// nominal spellings round-trip verbatim and resolve at compile time,
    /// so hosts must use the exact spellings `mncs abi` advertises.
    pub fn normalized_spelling(&self) -> String {
        match self {
            Self::Type { ty } => BodyType::from_semantic_name(ty.trim()).semantic_name(),
            Self::Nat { value } => value.to_string(),
        }
    }
}

/// A host request to instantiate one generic entrypoint, collected from
/// execution corpora before elaboration so the requested specializations
/// are compiled in (and lower on every backend) rather than invented at
/// execution time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostGenericSeedRequest {
    pub module: String,
    pub function: String,
    pub type_arguments: Vec<ExecutionTypeArgument>,
}

impl HostGenericSeedRequest {
    pub fn from_request(
        module: &str,
        function: &str,
        type_arguments: &[ExecutionTypeArgument],
    ) -> Self {
        Self {
            module: module.to_owned(),
            function: function.to_owned(),
            type_arguments: type_arguments.to_vec(),
        }
    }

    /// Deduplicated seed key: identical spellings against the same
    /// declaration name one instantiation.
    pub fn seed_key(&self) -> String {
        let spellings = self
            .type_arguments
            .iter()
            .map(ExecutionTypeArgument::normalized_spelling)
            .collect::<Vec<_>>()
            .join("|");
        format!("{}::{}|{spellings}", self.module, self.function)
    }
}

/// Collect the generic-instantiation seeds named anywhere in a corpus:
/// top-level case requests plus stateful step requests, deduplicated so
/// one specialization serves every case that names it. Requests without
/// type arguments seed nothing.
pub fn host_seed_requests(corpus: &ExecutionCorpus) -> Vec<HostGenericSeedRequest> {
    let mut seen = BTreeSet::new();
    let mut seeds = Vec::new();
    let mut push = |module: &str, function: &str, type_arguments: &[ExecutionTypeArgument]| {
        if type_arguments.is_empty() {
            return;
        }
        let seed = HostGenericSeedRequest::from_request(module, function, type_arguments);
        if seen.insert(seed.seed_key()) {
            seeds.push(seed);
        }
    };
    for case in &corpus.cases {
        push(
            &case.request.target.module,
            &case.request.target.function,
            &case.request.type_arguments,
        );
    }
    for case in &corpus.stateful_cases {
        for step in &case.steps {
            push(
                &step.target.module,
                &step.target.function,
                &step.type_arguments,
            );
        }
    }
    seeds
}

/// Why host type-argument parsing declined a seed. The `code` reuses the
/// in-language elaboration diagnostic for the same mistake (MNE221 arity,
/// MNE222 kind, MNE224 malformed Nat, MNE225 over-ceiling Nat, MNE105
/// unknown type, MNE131 unknown generic) so one taxonomy covers source
/// and boundary spellings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostSeedError {
    pub code: &'static str,
    pub message: String,
}

impl HostSeedError {
    fn named(code: &'static str, message: String) -> Self {
        Self { code, message }
    }
}

/// Parse host type arguments against a generic declaration into the same
/// [`crate::GenericArg`] values an in-language explicit `<...>` call
/// produces. Profile ceilings are NOT applied here: the elaborator checks
/// `Nat` values against the defining module's admitted ceiling (MNE225)
/// and the post-specialization sweep re-checks substituted traversal
/// bounds (MNE182), so execution-time parsing shares the argument shape
/// without owning profile policy.
pub fn parse_host_generic_args(
    program: &Program,
    generic: &Function,
    type_arguments: &[ExecutionTypeArgument],
) -> Result<Vec<crate::GenericArg>, HostSeedError> {
    use crate::{GenericArg, GenericParamKind};
    if type_arguments.len() != generic.generic_params.len() {
        return Err(HostSeedError::named(
            "MNE221",
            format!(
                "generic argument count mismatch for '{}': expected {}, got {}",
                generic.name,
                generic.generic_params.len(),
                type_arguments.len()
            ),
        ));
    }
    let mut args = Vec::with_capacity(type_arguments.len());
    for (param, arg) in generic.generic_params.iter().zip(type_arguments) {
        match (&param.kind, arg) {
            (GenericParamKind::Type, ExecutionTypeArgument::Type { ty }) => {
                if ty.trim().parse::<u32>().is_ok() {
                    return Err(HostSeedError::named(
                        "MNE222",
                        format!(
                            "generic type parameter '{}' received value argument '{}'",
                            param.name,
                            ty.trim()
                        ),
                    ));
                }
                let resolved = BodyType::from_program(program, ty.trim());
                if type_has_unresolved_name(&resolved) {
                    return Err(HostSeedError::named(
                        "MNE105",
                        format!(
                            "host type argument '{}' names an unknown type; source profile supports bool, byte, 8/16/32/64-bit integers, declared finite/record types, bounded sequences, and Profile 0.8 integer vec<T, N>/mask<N>",
                            ty.trim()
                        ),
                    ));
                }
                args.push(GenericArg::Type { ty: resolved });
            }
            (GenericParamKind::Nat, ExecutionTypeArgument::Nat { value }) => {
                args.push(GenericArg::Value { value: *value });
            }
            (GenericParamKind::Type, ExecutionTypeArgument::Nat { value }) => {
                return Err(HostSeedError::named(
                    "MNE222",
                    format!(
                        "generic type parameter '{}' received Nat value argument '{value}'",
                        param.name
                    ),
                ));
            }
            (GenericParamKind::Nat, ExecutionTypeArgument::Type { ty }) => {
                return Err(HostSeedError::named(
                    "MNE222",
                    format!(
                        "generic value parameter '{}' received type argument '{}'",
                        param.name,
                        ty.trim()
                    ),
                ));
            }
        }
    }
    Ok(args)
}

/// Whether a resolved type still carries an arbitrary name. Delegates to
/// [`BodyType::has_unresolved_named`]: `Bool` is semantic, every other
/// `Named` (including legacy spellings normalized elsewhere) is unresolved.
fn type_has_unresolved_name(ty: &BodyType) -> bool {
    ty.has_unresolved_named()
}

/// How an execution target resolved against generic declarations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GenericEntryTarget {
    /// A concrete function executed under its own name.
    Concrete { function_name: String },
    /// A compiled specialization of the named generic function.
    Specialization {
        generic_name: String,
        function_name: String,
        canonical_args: String,
    },
}

/// Why an execution target carrying (or missing) type arguments cannot
/// run. Rendered by each execution layer into its own diagnostic shape;
/// `NotFound` keeps the layer's historical message byte-identical.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GenericEntryFailure {
    NotFound,
    RequiresTypeArguments {
        function: String,
    },
    ArgsForConcreteFunction {
        function: String,
    },
    Seed(HostSeedError),
    NoCompiledSpecialization {
        function: String,
        canonical_args: String,
        available: Vec<String>,
    },
}

/// Resolve an execution target to the concrete function that runs: either
/// the named concrete function or the compiled specialization selected by
/// explicit type arguments. Specializations come only from
/// [`crate::generics::specialize_program`] (seeded from the corpus at
/// compile time); execution never invents one, so host-requested and
/// in-language instantiations share one identity by construction.
pub fn resolve_generic_entry(
    program: &Program,
    target_module: &str,
    target_function: &str,
    type_arguments: &[ExecutionTypeArgument],
) -> Result<GenericEntryTarget, GenericEntryFailure> {
    let Some(function) = program.functions.iter().find(|function| {
        function.name == target_function
            && function.identity_namespace(&program.module) == target_module
    }) else {
        return Err(GenericEntryFailure::NotFound);
    };
    if function.generic_params.is_empty() {
        if !type_arguments.is_empty() {
            return Err(GenericEntryFailure::ArgsForConcreteFunction {
                function: target_function.to_owned(),
            });
        }
        return Ok(GenericEntryTarget::Concrete {
            function_name: function.name.clone(),
        });
    }
    if type_arguments.is_empty() {
        return Err(GenericEntryFailure::RequiresTypeArguments {
            function: target_function.to_owned(),
        });
    }
    let args = parse_host_generic_args(program, function, type_arguments)
        .map_err(GenericEntryFailure::Seed)?;
    let canonical = args
        .iter()
        .map(|arg| arg.canonical_string())
        .collect::<Vec<_>>()
        .join("|");
    let generic_id = function_id(function.identity_namespace(&program.module), &function.name);
    let available = program
        .generic_specializations
        .iter()
        .filter(|record| record.generic_function == generic_id)
        .map(|record| record.canonical_args.clone())
        .collect::<Vec<_>>();
    let Some(record) = program
        .generic_specializations
        .iter()
        .find(|record| record.generic_function == generic_id && record.canonical_args == canonical)
    else {
        return Err(GenericEntryFailure::NoCompiledSpecialization {
            function: target_function.to_owned(),
            canonical_args: canonical,
            available,
        });
    };
    let Some(specialization) = program.functions.iter().find(|candidate| {
        function_id(
            candidate.identity_namespace(&program.module),
            &candidate.name,
        ) == record.specialization_function
    }) else {
        return Err(GenericEntryFailure::NoCompiledSpecialization {
            function: target_function.to_owned(),
            canonical_args: canonical,
            available,
        });
    };
    Ok(GenericEntryTarget::Specialization {
        generic_name: function.name.clone(),
        function_name: specialization.name.clone(),
        canonical_args: canonical,
    })
}

/// Render a [`GenericEntryFailure`] into an execution-layer refusal
/// reason. `NotFound` has no rendering: each layer keeps its historical
/// message byte-identical.
pub fn generic_entry_failure_reason(failure: &GenericEntryFailure) -> String {
    match failure {
        GenericEntryFailure::NotFound => "execution target function does not exist".to_owned(),
        GenericEntryFailure::RequiresTypeArguments { function } => format!(
            "generic function {function:?} requires explicit type_arguments selecting a compiled specialization; name the instantiation in the corpus so elaboration compiles it in"
        ),
        GenericEntryFailure::ArgsForConcreteFunction { function } => format!(
            "generic arguments supplied for non-generic function {function:?} (MNE222)"
        ),
        GenericEntryFailure::Seed(error) => {
            format!("host type arguments rejected ({}): {}", error.code, error.message)
        }
        GenericEntryFailure::NoCompiledSpecialization {
            function,
            canonical_args,
            available,
        } => {
            if available.is_empty() {
                format!(
                    "no compiled generic instantiation of {function:?} for arguments ({canonical_args}) matches this program: name the instantiation in the corpus so elaboration compiles it in"
                )
            } else {
                format!(
                    "no compiled specialization of generic function {function:?} for arguments ({canonical_args}); compiled instantiations: [{}]",
                    available.join(", ")
                )
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionValue {
    Integer {
        value: i128,
        #[serde(rename = "type")]
        ty: IntegerType,
    },
    /// IEEE-754 binary64 (Profile 0.12). Bits (not `f64`) keep `Eq` and
    /// make every serialization exact; boundary values are always finite
    /// by the float trap rule. `float_value` recovers the `f64`.
    Float {
        bits: u64,
        #[serde(rename = "type")]
        ty: FloatType,
    },
    Boolean {
        value: bool,
    },
    Finite {
        type_identity: SemanticId,
        variant_identity: SemanticId,
        discriminant: u32,
        /// Payload fields in canonical (sorted) name order (Profile 0.6).
        /// Absent/empty for payload-free variants; the serialized form of
        /// payload-free values is unchanged.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        payload: Arc<Vec<(String, ExecutionValue)>>,
    },
    /// A logical record value.  Fields are kept in canonical (sorted) name
    /// order; this is the *logical* value model — no physical layout, offset,
    /// or packing is part of its meaning.
    Record {
        type_identity: SemanticId,
        name: String,
        fields: Arc<Vec<(String, ExecutionValue)>>,
    },
    /// A byte-oriented logical value (Profile 0.7). The domain is 0..=255;
    /// no host pointer or storage shape participates in meaning.
    Byte {
        value: i128,
    },
    /// A bounded sequence's logical value: exactly its ordered element
    /// values. Length facts come from the type, not from the value.
    Sequence {
        values: Arc<Vec<ExecutionValue>>,
    },
    /// Logical vector lanes. No storage/register representation participates
    /// in this reference value.
    Vector {
        values: Arc<Vec<ExecutionValue>>,
    },
    /// Logical lane predicates. Backends may realize these as packed bits.
    Mask {
        lanes: Arc<Vec<bool>>,
    },
}

/// A host-facing, name-oriented value request.  This is deliberately a
/// request representation rather than a second semantic value model: the
/// language-owned ABI contract resolves it into [`ExecutionValue`] before an
/// executor sees it.  Scalars inherit their exact integer/float type from
/// the expected contract, while nominal aggregates name their type and
/// fields explicitly.  No positional encoding or host-side enum
/// discriminant is part of this wire form.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostExecutionValue {
    Integer {
        value: i128,
    },
    Float {
        value: f64,
    },
    Boolean {
        value: bool,
    },
    Byte {
        value: i128,
    },
    /// Compact transport for a bounded `byte` sequence. `base64` uses the
    /// canonical RFC 4648 alphabet and padding; the typed ABI expands it
    /// only after checking the declared sequence capacity. This avoids
    /// representing every input byte as a separate JSON object at host
    /// boundaries.
    ByteString {
        base64: String,
    },
    Finite {
        #[serde(rename = "type")]
        #[serde(default, skip_serializing_if = "String::is_empty")]
        type_name: String,
        variant: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        payload: BTreeMap<String, HostExecutionValue>,
    },
    Record {
        #[serde(rename = "type")]
        #[serde(default, skip_serializing_if = "String::is_empty")]
        type_name: String,
        fields: BTreeMap<String, HostExecutionValue>,
    },
    Sequence {
        values: Vec<HostExecutionValue>,
    },
    Vector {
        values: Vec<HostExecutionValue>,
    },
    Mask {
        lanes: Vec<bool>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EffectExecutionPolicy {
    #[default]
    Unsupported,
    Record,
    /// Realize host-granted effects from `ExecutionRequest.host_grants`.
    /// A value-producing host operation with no matching grant fails
    /// closed; grants never confer ambient authority.
    Realize,
}

/// One bounded host-granted input (HARNESS-PRESSURE-004). The executor
/// matches grants by capability name only; the bytes are an explicit
/// copy (at most 64) supplied with the request, never a live handle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostGrant {
    pub capability: String,
    /// Operator-supplied provenance for the grant (file path, fixture
    /// name, or test provider identity). Recorded into evidence.
    pub locator: String,
    pub bytes: Vec<u8>,
}

/// Maximum bytes in one host grant: the executor ABI's sequence bound.
pub const HOST_GRANT_MAX_BYTES: usize = 64;
pub const HOST_READ_PAGE_BYTES: usize = 4096;

pub(crate) fn host_grant_limit(operation: &str) -> usize {
    if operation == "blob_read_page" {
        HOST_READ_PAGE_BYTES
    } else {
        HOST_GRANT_MAX_BYTES
    }
}

/// Wall-clock epoch milliseconds observed from the host
/// (HARNESS-PRESSURE-005). `None` when the host clock is unavailable;
/// callers fail closed. This is wall time, not a monotonic tick: hosts
/// may adjust it, so programs must compare instants relationally with
/// wide margins (elapsed/expired), never pin absolute values in corpora.
pub(crate) fn host_epoch_millis() -> Option<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|elapsed| elapsed.as_millis().min(u128::from(u64::MAX)) as u64)
}

/// The runtime bytes of one crypto view operand (HARNESS-PRESSURE-006).
/// Coverage is exactly the view's runtime bytes — callers size views
/// exactly, since padding is covered, never stripped. Every element
/// must be a byte-domain value and the view must fit the 64-byte
/// executor bound; `None` fails the call closed at the call site.
pub(crate) fn host_view_bytes(value: &ExecutionValue) -> Option<Vec<u8>> {
    let ExecutionValue::Sequence { values } = value else {
        return None;
    };
    if values.len() > HOST_GRANT_MAX_BYTES {
        return None;
    }
    values
        .iter()
        .map(|element| match element {
            ExecutionValue::Byte { value } => u8::try_from(*value).ok(),
            _ => None,
        })
        .collect()
}

/// Read one crypto view operand by position. A missing binding or a
/// non-view value is InvalidRequest: elaboration pins the arity, so
/// anything else is a malformed request, never a default.
pub(crate) fn host_view_operand(
    operation: &BodyOperation,
    values: &BTreeMap<String, ExecutionValue>,
    position: usize,
) -> Option<Vec<u8>> {
    let binding = operation.operands.get(position)?;
    host_view_bytes(values.get(binding)?)
}

/// Read one byte-view operand for a generic structured effect.  Structured
/// paths use the larger bounded path ceiling while schema labels stay small;
/// the ordinary crypto view helper remains capped at one 64-byte view.
pub(crate) fn structured_view_operand(
    operation: &BodyOperation,
    values: &BTreeMap<String, ExecutionValue>,
    position: usize,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, String> {
    let binding = operation
        .operands
        .get(position)
        .ok_or_else(|| format!("structured {label} operand is missing"))?;
    let value = values
        .get(binding)
        .ok_or_else(|| format!("structured {label} operand value is unavailable"))?;
    let ExecutionValue::Sequence { values } = value else {
        return Err(format!("structured {label} operand must be a byte view"));
    };
    if values.len() > max_bytes {
        return Err(format!(
            "structured {label} operand exceeds the {max_bytes}-byte bound"
        ));
    }
    values
        .iter()
        .map(|element| match element {
            ExecutionValue::Byte { value } => u8::try_from(*value)
                .map_err(|_| format!("structured {label} operand contains a non-byte value")),
            _ => Err(format!(
                "structured {label} operand contains a non-byte value"
            )),
        })
        .collect()
}

/// SSA counterpart of [`structured_view_operand`].  The two executors share
/// the byte-view validation but keep their native operand containers.
pub(crate) fn structured_view_operand_ssa(
    operands: &[SemanticId],
    values: &impl SsaValueLookup,
    position: usize,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, String> {
    let binding = operands
        .get(position)
        .ok_or_else(|| format!("structured {label} operand is missing"))?;
    let value = values
        .ssa_value(binding)
        .ok_or_else(|| format!("structured {label} operand value is unavailable"))?;
    let ExecutionValue::Sequence { values } = value else {
        return Err(format!("structured {label} operand must be a byte view"));
    };
    if values.len() > max_bytes {
        return Err(format!(
            "structured {label} operand exceeds the {max_bytes}-byte bound"
        ));
    }
    values
        .iter()
        .map(|element| match element {
            ExecutionValue::Byte { value } => u8::try_from(*value)
                .map_err(|_| format!("structured {label} operand contains a non-byte value")),
            _ => Err(format!(
                "structured {label} operand contains a non-byte value"
            )),
        })
        .collect()
}

/// Value lookup used by the SSA structured-value helpers. The retained SSA
/// executor uses a dense identity-slot map; the generic helper deliberately
/// depends only on the lookup contract rather than its storage shape.
pub(crate) trait SsaValueLookup {
    fn ssa_value(&self, key: &SemanticId) -> Option<&ExecutionValue>;
}

impl SsaValueLookup for HashMap<SemanticId, ExecutionValue> {
    fn ssa_value(&self, key: &SemanticId) -> Option<&ExecutionValue> {
        self.get(key)
    }
}

/// Verify-only SHA-256 over raw bytes (HARNESS-PRESSURE-006). Pure
/// function of the input through the audited SHA-2 primitive; returns
/// the 32 digest bytes. Callers size the delivered sequence.
pub(crate) fn sha256_digest_bytes(view: &[u8]) -> [u8; 32] {
    Sha256::digest(view).into()
}

/// Validate each page independently and feed the existing SHA-256 provider
/// without building a second contiguous copy of the full input.
pub(crate) fn digest_operand(value: &ExecutionValue, paged: bool) -> Option<[u8; 32]> {
    if !paged {
        return Some(sha256_digest_bytes(&host_view_bytes(value)?));
    }
    let ExecutionValue::Sequence { values: pages } = value else {
        return None;
    };
    if pages.len() > 1024 {
        return None;
    }
    let mut digest = Sha256::new();
    let mut bytes = [0u8; 4096];
    for page in pages.iter() {
        let ExecutionValue::Sequence { values } = page else {
            return None;
        };
        let live = bytes.get_mut(..values.len())?;
        for (dest, element) in live.iter_mut().zip(values.iter()) {
            let ExecutionValue::Byte { value } = element else {
                return None;
            };
            *dest = u8::try_from(*value).ok()?;
        }
        digest.update(live);
    }
    Some(digest.finalize().into())
}

/// Whether a host operation mutates the external world (as opposed to a
/// read or pure observation whose replay is side-effect free). This is the
/// single predicate classifying mutating effects: validation layers may
/// observe intents for operations named here but must never realize them;
/// only the designated real execution phase realizes them, exactly once.
/// The Tranche A filesystem mutations joined here; future process,
/// network, persistent-store, and device effects join this predicate —
/// never a per-effect special case at each interpreter.
pub fn host_operation_mutates(operation_id: &str) -> bool {
    matches!(
        operation_id,
        "blob_append"
            | "process_run"
            | "fs_create_file"
            | "fs_write_bytes_at"
            | "fs_append_bytes_at"
            | "fs_mkdir"
            | "fs_delete_at"
            | "fs_rename_at"
            | "fs_sync_at"
    )
}

const STRUCTURED_DIGEST_MAX_BYTES: usize = 64 * 1024;

/// Canonical identity for one already-typed logical value. This is a generic
/// runtime primitive shared with structured publication: the resolved
/// language type drives the family-facing JSON projection, including fixed
/// digest strings, bounded text byte views, record fields, and finite
/// variants. The typed value model itself never becomes an external wire
/// format.
pub(crate) fn structured_digest_value(
    program: &Program,
    expected: &BodyType,
    value: &ExecutionValue,
) -> Result<[u8; 32], String> {
    let value = canonical_external_value(program, expected, value)?;
    let canonical = serde_json::to_string(&value)
        .map_err(|error| format!("structured value cannot be canonicalized: {error}"))?;
    if canonical.len() > STRUCTURED_DIGEST_MAX_BYTES {
        return Err(format!(
            "structured value exceeds the {}-byte digest bound",
            STRUCTURED_DIGEST_MAX_BYTES
        ));
    }
    Ok(Sha256::digest(canonical.as_bytes()).into())
}

/// Language-owned canonical digest over a typed value from a selected SSA
/// artifact. The SSA module carries the nominal type declarations needed to
/// produce the same external projection as source-level structured values.
/// Older SSA artifacts without finite-type declarations remain executable,
/// but cannot digest a value whose external representation needs those facts.
pub fn structured_digest_ssa_value(
    module: &SsaModule,
    expected: &BodyType,
    value: &ExecutionValue,
) -> Result<[u8; 32], String> {
    let program = Program {
        schema_version: SUPPORTED_SCHEMA_VERSION.to_owned(),
        module: module.semantic_identity.0.clone(),
        dependencies: Vec::new(),
        finite_types: module
            .finite_types
            .iter()
            .map(|finite| FiniteType {
                identity: finite.identity.clone(),
                name: finite.name.clone(),
                variants: finite
                    .variants
                    .iter()
                    .map(|variant| FiniteVariant {
                        identity: variant.identity.clone(),
                        name: variant.name.clone(),
                        discriminant: variant.discriminant,
                        payload: variant
                            .payload
                            .iter()
                            .map(|(name, ty)| RecordField {
                                name: name.clone(),
                                field_type: ssa_type_reference(ty),
                            })
                            .collect(),
                    })
                    .collect(),
            })
            .collect(),
        record_types: module
            .record_types
            .iter()
            .map(|record| RecordType {
                identity: record.identity.clone(),
                name: record.name.clone(),
                fields: record
                    .fields
                    .iter()
                    .map(|(name, ty)| RecordField {
                        name: name.clone(),
                        field_type: ssa_type_reference(ty),
                    })
                    .collect(),
            })
            .collect(),
        assumptions: Vec::new(),
        binding_table: module.binding_table.clone(),
        functions: Vec::new(),
        generic_specializations: module.generic_specializations.clone(),
    };
    structured_digest_value(&program, expected, value)
}

fn ssa_type_reference(ty: &BodyType) -> String {
    match ty {
        BodyType::Record { identity, .. } | BodyType::Finite { identity, .. } => identity.0.clone(),
        BodyType::Sequence { element, bound } => {
            format!(
                "[{}; {}]",
                ssa_type_reference(element),
                bound.canonical_text()
            )
        }
        BodyType::Vector { element, lanes } => {
            format!("vec<{}, {lanes}>", ssa_type_reference(element))
        }
        other => other.semantic_name(),
    }
}

fn record_field<'a>(value: &'a ExecutionValue, name: &str) -> Option<&'a ExecutionValue> {
    let ExecutionValue::Record { fields, .. } = value else {
        return None;
    };
    fields
        .iter()
        .find(|(field, _)| field == name)
        .map(|(_, value)| value)
}

fn process_bytes(value: &ExecutionValue, field: &str) -> Result<Vec<u8>, String> {
    let ExecutionValue::Sequence { values } = value else {
        return Err(format!(
            "process request field {field:?} must be a bounded byte view"
        ));
    };
    if values.len() > MAX_SEQUENCE_BOUND as usize {
        return Err(format!(
            "process request field {field:?} exceeds the {}-byte source bound",
            MAX_SEQUENCE_BOUND
        ));
    }
    values
        .iter()
        .map(|element| match element {
            ExecutionValue::Byte { value } => u8::try_from(*value)
                .map_err(|_| format!("process request field {field:?} contains a non-byte value")),
            _ => Err(format!(
                "process request field {field:?} contains a non-byte value"
            )),
        })
        .collect()
}

fn process_text(value: &ExecutionValue, field: &str) -> Result<String, String> {
    let bytes = process_bytes(value, field)?;
    if bytes.contains(&0) {
        return Err(format!("process request field {field:?} contains NUL"));
    }
    String::from_utf8(bytes)
        .map_err(|_| format!("process request field {field:?} is not valid UTF-8"))
}

fn process_u64(value: &ExecutionValue, field: &str) -> Result<u64, String> {
    match value {
        ExecutionValue::Integer { value, ty } if !ty.signed && ty.bits <= 64 && *value >= 0 => {
            u64::try_from(*value)
                .map_err(|_| format!("process request field {field:?} is outside u64"))
        }
        _ => Err(format!("process request field {field:?} must be u64")),
    }
}

pub(crate) fn process_request_from_value(
    program: &Program,
    value: &ExecutionValue,
) -> Result<crate::process_runtime::OwnedProcessRequest, String> {
    validate_standard_process_record(program, value, "ProcessRequest")?;
    let Some(program_value) = record_field(value, "program") else {
        return Err("process request is missing program".to_owned());
    };
    let request_program = process_text(program_value, "program")?;
    if request_program.is_empty() {
        return Err("process request program must not be empty".to_owned());
    }
    let argv_value =
        record_field(value, "argv").ok_or_else(|| "process request is missing argv".to_owned())?;
    let ExecutionValue::Sequence {
        values: argv_values,
    } = argv_value
    else {
        return Err("process request argv must be a bounded sequence".to_owned());
    };
    let argv_count = process_u64(
        record_field(value, "argv_count")
            .ok_or_else(|| "process request is missing argv_count".to_owned())?,
        "argv_count",
    )?;
    if argv_count as usize != argv_values.len()
        || argv_values.len() > PROCESS_LAUNCH_VECTOR_CAPACITY
    {
        return Err("process request argv_count does not match its bounded argv".to_owned());
    }
    let mut argv = Vec::with_capacity(argv_values.len());
    for (index, item) in argv_values.iter().enumerate() {
        argv.push(process_text(item, &format!("argv[{index}]"))?);
    }

    let environment_value = record_field(value, "environment")
        .ok_or_else(|| "process request is missing environment".to_owned())?;
    let ExecutionValue::Sequence {
        values: environment_values,
    } = environment_value
    else {
        return Err("process request environment must be a bounded sequence".to_owned());
    };
    let environment_count = process_u64(
        record_field(value, "environment_count")
            .ok_or_else(|| "process request is missing environment_count".to_owned())?,
        "environment_count",
    )?;
    if environment_count as usize != environment_values.len()
        || environment_values.len() > PROCESS_LAUNCH_VECTOR_CAPACITY
    {
        return Err(
            "process request environment_count does not match its bounded environment".to_owned(),
        );
    }
    let mut environment = BTreeMap::new();
    for item in environment_values.iter() {
        let key = process_text(
            record_field(item, "key")
                .ok_or_else(|| "environment entry is missing key".to_owned())?,
            "environment.key",
        )?;
        if key.is_empty() || key.contains('=') {
            return Err("environment key must be non-empty and contain no '='".to_owned());
        }
        let value = process_text(
            record_field(item, "value")
                .ok_or_else(|| "environment entry is missing value".to_owned())?,
            "environment.value",
        )?;
        if environment.insert(key, value).is_some() {
            return Err("environment contains a duplicate key".to_owned());
        }
    }

    let current_dir_bytes = process_bytes(
        record_field(value, "current_dir")
            .ok_or_else(|| "process request is missing current_dir".to_owned())?,
        "current_dir",
    )?;
    let current_dir = if current_dir_bytes.is_empty() {
        None
    } else {
        let text = String::from_utf8(current_dir_bytes)
            .map_err(|_| "process request current_dir is not valid UTF-8".to_owned())?;
        Some(std::path::PathBuf::from(text))
    };
    const PROCESS_STDIN_CHUNK_BYTES: usize = MAX_SEQUENCE_BOUND as usize;
    const PROCESS_STDIN_CHUNK_CAPACITY: usize = PROCESS_LAUNCH_VECTOR_CAPACITY;
    const PROCESS_STDIN_MAX_BYTES: usize =
        PROCESS_STDIN_CHUNK_BYTES * (PROCESS_STDIN_CHUNK_CAPACITY + 1);

    let initial_stdin = process_bytes(
        record_field(value, "stdin")
            .ok_or_else(|| "process request is missing stdin".to_owned())?,
        "stdin",
    )?;
    if initial_stdin.len() > PROCESS_STDIN_CHUNK_BYTES {
        return Err(format!(
            "process request initial stdin exceeds its {PROCESS_STDIN_CHUNK_BYTES}-byte bound"
        ));
    }
    let mut stdin_chunks = Vec::new();
    let mut stdin_total = initial_stdin.len();
    match (
        record_field(value, "stdin_chunks"),
        record_field(value, "stdin_chunk_count"),
    ) {
        (None, None) => {
            // Older compiled v1 callers have only the original single stdin
            // view. Preserve that request shape and behavior.
        }
        (Some(ExecutionValue::Sequence { values }), Some(count_value)) => {
            let declared_count = process_u64(count_value, "stdin_chunk_count")?;
            if declared_count != values.len() as u64 || values.len() > PROCESS_STDIN_CHUNK_CAPACITY
            {
                return Err(format!(
                    "process request stdin_chunk_count does not match its bounded {}-chunk stdin_chunks",
                    PROCESS_STDIN_CHUNK_CAPACITY
                ));
            }
            stdin_chunks.reserve(values.len());
            for (index, item) in values.iter().enumerate() {
                let chunk = process_bytes(item, &format!("stdin_chunks[{index}]"))?;
                if chunk.is_empty() {
                    return Err(format!(
                        "process request stdin_chunks[{index}] must not be empty"
                    ));
                }
                if chunk.len() > PROCESS_STDIN_CHUNK_BYTES {
                    return Err(format!(
                        "process request stdin_chunks[{index}] exceeds its {PROCESS_STDIN_CHUNK_BYTES}-byte bound"
                    ));
                }
                stdin_total = stdin_total
                    .checked_add(chunk.len())
                    .ok_or_else(|| "process request stdin byte count overflows".to_owned())?;
                if stdin_total > PROCESS_STDIN_MAX_BYTES {
                    return Err(format!(
                        "process request stdin exceeds its {PROCESS_STDIN_MAX_BYTES}-byte bound"
                    ));
                }
                stdin_chunks.push(chunk);
            }
        }
        (Some(_), Some(_)) => {
            return Err("process request stdin_chunks must be a bounded sequence".to_owned())
        }
        _ => {
            return Err(
                "process request stdin_chunks and stdin_chunk_count must be provided together"
                    .to_owned(),
            )
        }
    }
    let mut stdin = Vec::with_capacity(stdin_total);
    stdin.extend_from_slice(&initial_stdin);
    for chunk in stdin_chunks {
        stdin.extend_from_slice(&chunk);
    }
    let stdout_limit = process_u64(
        record_field(value, "stdout_limit")
            .ok_or_else(|| "process request is missing stdout_limit".to_owned())?,
        "stdout_limit",
    )?;
    let stderr_limit = process_u64(
        record_field(value, "stderr_limit")
            .ok_or_else(|| "process request is missing stderr_limit".to_owned())?,
        "stderr_limit",
    )?;
    // The capture budget is bounded by the runtime capture ceiling, not by
    // the typed observation window: materialization truncates observations
    // to the 1KB window and reports truncation.
    if stdout_limit > MAX_CAPTURE_BYTES as u64 || stderr_limit > MAX_CAPTURE_BYTES as u64 {
        return Err(format!(
            "process capture limit exceeds the {}-byte runtime capture bound",
            MAX_CAPTURE_BYTES
        ));
    }
    let deadline_ms = process_u64(
        record_field(value, "deadline_ms")
            .ok_or_else(|| "process request is missing deadline_ms".to_owned())?,
        "deadline_ms",
    )?;
    let request = crate::process::ProcessRequest {
        program: request_program,
        argv,
        current_dir,
        environment,
        stdin,
        stdout_limit: usize::try_from(stdout_limit)
            .map_err(|_| "stdout_limit does not fit the host usize".to_owned())?,
        stderr_limit: usize::try_from(stderr_limit)
            .map_err(|_| "stderr_limit does not fit the host usize".to_owned())?,
        deadline_ms,
    };
    let resources_value = record_field(value, "resources")
        .ok_or_else(|| "process request is missing its resource envelope".to_owned())?;
    validate_standard_process_record(program, resources_value, "ProcessResourceEnvelope")?;
    let optional_limit = |name: &str| -> Result<Option<u64>, String> {
        let value = process_u64(
            record_field(resources_value, name)
                .ok_or_else(|| format!("process resource envelope is missing {name}"))?,
            name,
        )?;
        Ok((value != 0).then_some(value))
    };
    let has_swap_max = match record_field(resources_value, "has_swap_max") {
        Some(ExecutionValue::Boolean { value }) => *value,
        _ => return Err("process resource envelope has invalid has_swap_max".to_owned()),
    };
    let swap_max_bytes = process_u64(
        record_field(resources_value, "swap_max_bytes")
            .ok_or_else(|| "process resource envelope is missing swap_max_bytes".to_owned())?,
        "swap_max_bytes",
    )?;
    Ok(crate::process_runtime::OwnedProcessRequest {
        process: request,
        resources: crate::process_runtime::ProcessResourceEnvelope {
            memory_high_bytes: optional_limit("memory_high_bytes")?,
            memory_max_bytes: optional_limit("memory_max_bytes")?,
            swap_max_bytes: has_swap_max.then_some(swap_max_bytes),
            process_max: optional_limit("process_max")?,
        },
    })
}

/// Bytes of captured output carried by one typed process observation.
///
/// The capture budget is request-driven (up to the runtime ceiling); this
/// window is the transport twin of the stdlib `up_to 1024` observation
/// bound. Materialization truncates to this window and reports truncation
/// instead of rejecting legitimately chatty executions.
pub const PROCESS_OBSERVATION_OUTPUT_WINDOW: usize = 1024;

fn process_observation_output(bytes: &[u8]) -> (&[u8], bool) {
    if bytes.len() > PROCESS_OBSERVATION_OUTPUT_WINDOW {
        (&bytes[..PROCESS_OBSERVATION_OUTPUT_WINDOW], true)
    } else {
        (bytes, false)
    }
}

fn process_bytes_value(bytes: &[u8]) -> ExecutionValue {
    ExecutionValue::Sequence {
        values: bytes
            .iter()
            .map(|byte| ExecutionValue::Byte {
                value: i128::from(*byte),
            })
            .collect::<Vec<_>>()
            .into(),
    }
}

pub(crate) fn process_handle_from_value(
    program: &Program,
    value: &ExecutionValue,
    runtime: &crate::process_runtime::ProcessRuntime,
) -> Result<crate::process_runtime::OwnedProcessHandle, String> {
    validate_standard_process_record(program, value, "ProcessHandle")?;
    let bytes = process_bytes(
        record_field(value, "token")
            .ok_or_else(|| "process handle is missing its opaque token".to_owned())?,
        "process handle token",
    )?;
    let token: [u8; 32] = bytes
        .try_into()
        .map_err(|_| "process handle token must contain exactly 32 bytes".to_owned())?;
    runtime
        .handle_from_token(token)
        .map_err(|error| error.to_string())
}

fn process_handle_value(
    program: &Program,
    result_type: &BodyType,
    token: [u8; 32],
) -> Result<ExecutionValue, String> {
    let BodyType::Record { identity, name } = result_type else {
        return Err("process handle result is not a nominal record type".to_owned());
    };
    validate_standard_process_record_type(program, identity, name, "ProcessHandle")?;
    Ok(ExecutionValue::Record {
        type_identity: identity.clone(),
        name: name.clone(),
        fields: vec![("token".to_owned(), process_bytes_value(&token))].into(),
    })
}

pub(crate) fn process_start_result_value(
    program: &Program,
    result_type: &BodyType,
    token: [u8; 32],
    has_handle: bool,
    observation: &crate::process_runtime::ProcessObservation,
) -> Result<ExecutionValue, String> {
    let BodyType::Record { identity, name } = result_type else {
        return Err("process_start result is not a nominal record type".to_owned());
    };
    validate_standard_process_record_type(program, identity, name, "ProcessStartResult")?;
    let declaration = program
        .record_types
        .iter()
        .find(|record| record.identity == *identity)
        .ok_or_else(|| "process_start result record declaration is unavailable".to_owned())?;
    let handle_type = standard_record_type(program, "ProcessHandle")
        .ok_or_else(|| "standard ProcessHandle type is not linked".to_owned())?;
    let observation_type = standard_record_type(program, "ProcessObservation")
        .ok_or_else(|| "standard ProcessObservation type is not linked".to_owned())?;
    let mut fields = Vec::with_capacity(declaration.fields.len());
    for field in &declaration.fields {
        let value = match field.name.as_str() {
            "handle" => process_handle_value(program, &handle_type, token)?,
            "has_handle" => ExecutionValue::Boolean { value: has_handle },
            "observation" => process_observation_value(program, &observation_type, observation)?,
            _ => {
                return Err(format!(
                    "ProcessStartResult has unknown field {:?}",
                    field.name
                ))
            }
        };
        fields.push((field.name.clone(), value));
    }
    Ok(ExecutionValue::Record {
        type_identity: identity.clone(),
        name: name.clone(),
        fields: fields.into(),
    })
}

pub(crate) fn process_observation_value(
    program: &Program,
    result_type: &BodyType,
    observation: &crate::process_runtime::ProcessObservation,
) -> Result<ExecutionValue, String> {
    let BodyType::Record { identity, name } = result_type else {
        return Err("process observation result is not a nominal record type".to_owned());
    };
    validate_standard_process_record_type(program, identity, name, "ProcessObservation")?;
    let declaration = program
        .record_types
        .iter()
        .find(|record| record.identity == *identity)
        .ok_or_else(|| "process observation record declaration is unavailable".to_owned())?;
    // Captured output beyond the transport window is truncated at
    // materialization with truncation reported; only the requested capture
    // budget bounds execution.
    let mut fields = Vec::with_capacity(declaration.fields.len());
    for field in &declaration.fields {
        let value =
            process_observation_field(program, &field.name, observation).ok_or_else(|| {
                format!(
                    "process observation contains unsupported field {:?}",
                    field.name
                )
            })?;
        fields.push((field.name.clone(), value));
    }
    Ok(ExecutionValue::Record {
        type_identity: identity.clone(),
        name: name.clone(),
        fields: fields.into(),
    })
}

fn process_observation_field(
    program: &Program,
    name: &str,
    observation: &crate::process_runtime::ProcessObservation,
) -> Option<ExecutionValue> {
    let unsigned = |value: u64| ExecutionValue::Integer {
        value: i128::from(value),
        ty: IntegerType {
            bits: 64,
            signed: false,
        },
    };
    let boolean = |value| ExecutionValue::Boolean { value };
    let optional_unsigned = |value: Option<u64>| (value.unwrap_or_default(), value.is_some());
    Some(match name {
        "status" => process_status_value(program, observation.status)?,
        "exit_code" => ExecutionValue::Integer {
            value: i128::from(observation.exit_code.unwrap_or_default()),
            ty: IntegerType {
                bits: 64,
                signed: true,
            },
        },
        "has_exit_code" => boolean(observation.exit_code.is_some()),
        "success" => boolean(
            observation.status == crate::process_runtime::ProcessLifecycleStatus::Exited
                && observation.exit_code == Some(0),
        ),
        "stdout" => process_bytes_value(process_observation_output(&observation.stdout).0),
        "stderr" => process_bytes_value(process_observation_output(&observation.stderr).0),
        "stdout_truncated" => boolean(
            observation.stdout_truncated || process_observation_output(&observation.stdout).1,
        ),
        "stderr_truncated" => boolean(
            observation.stderr_truncated || process_observation_output(&observation.stderr).1,
        ),
        "output_exhausted" => boolean(observation.output_exhausted),
        "timed_out" | "deadline_exceeded" => boolean(observation.deadline_exceeded),
        "cancellation_requested" => boolean(observation.cancellation_requested),
        "cancellation_complete" => boolean(observation.cancellation_complete),
        "memory_high_events" => unsigned(optional_unsigned(observation.memory_high_events).0),
        "has_memory_high_events" => boolean(optional_unsigned(observation.memory_high_events).1),
        "memory_max_events" => unsigned(optional_unsigned(observation.memory_max_events).0),
        "has_memory_max_events" => boolean(optional_unsigned(observation.memory_max_events).1),
        "oom_events" => unsigned(optional_unsigned(observation.oom_events).0),
        "has_oom_events" => boolean(optional_unsigned(observation.oom_events).1),
        "oom_kill_events" => unsigned(optional_unsigned(observation.oom_kill_events).0),
        "has_oom_kill_events" => boolean(optional_unsigned(observation.oom_kill_events).1),
        "process_limit_events" => unsigned(optional_unsigned(observation.process_limit_events).0),
        "has_process_limit_events" => {
            boolean(optional_unsigned(observation.process_limit_events).1)
        }
        "memory_peak_bytes" => unsigned(optional_unsigned(observation.memory_peak_bytes).0),
        "has_memory_peak_bytes" => boolean(optional_unsigned(observation.memory_peak_bytes).1),
        "swap_peak_bytes" => unsigned(optional_unsigned(observation.swap_peak_bytes).0),
        "has_swap_peak_bytes" => boolean(optional_unsigned(observation.swap_peak_bytes).1),
        "process_peak" => unsigned(optional_unsigned(observation.process_peak).0),
        "has_process_peak" => boolean(optional_unsigned(observation.process_peak).1),
        "containment_supported" => boolean(observation.containment_supported),
        "tree_empty" => boolean(observation.tree_empty.unwrap_or_default()),
        "has_tree_empty" => boolean(observation.tree_empty.is_some()),
        "launcher_reaped" => boolean(observation.launcher_reaped),
        "cleanup_complete" => boolean(observation.cleanup_complete.unwrap_or_default()),
        "has_cleanup_result" => boolean(observation.cleanup_complete.is_some()),
        "observation_complete" => boolean(observation.observation_complete),
        "duration_ms" => unsigned(observation.duration_ms),
        _ => return None,
    })
}

fn process_status_value(
    program: &Program,
    status: crate::process_runtime::ProcessLifecycleStatus,
) -> Option<ExecutionValue> {
    use crate::process_runtime::ProcessLifecycleStatus as Status;
    let variant_name = match status {
        Status::Running => "Running",
        Status::Exited => "Exited",
        Status::Cancelled => "Cancelled",
        Status::TimedOut => "TimedOut",
        Status::ResourceExhausted => "ResourceExhausted",
        Status::OutputExhausted => "OutputExhausted",
        Status::Unsupported => "Unsupported",
        Status::Unknown => "Unknown",
    };
    let finite = program.finite_types.iter().find(|finite| {
        finite.name == "ProcessStatus"
            && standard_finite_module(&finite.identity).as_deref() == Some("mncs.std.process.v1")
    })?;
    let variant = finite
        .variants
        .iter()
        .find(|variant| variant.name == variant_name)?;
    Some(ExecutionValue::Finite {
        type_identity: finite.identity.clone(),
        variant_identity: variant.identity.clone(),
        discriminant: variant.discriminant,
        payload: Vec::new().into(),
    })
}

fn standard_record_type(program: &Program, name: &str) -> Option<BodyType> {
    let record = program.record_types.iter().find(|record| {
        record.name == name
            && standard_record_module(&record.identity).as_deref() == Some("mncs.std.process.v1")
    })?;
    Some(BodyType::Record {
        identity: record.identity.clone(),
        name: record.name.clone(),
    })
}

// A separate nominal result lets consumers request the entire bounded
// capture without changing the legacy observation window or its flags.
const PROCESS_CAPTURE_PAGE: usize = 4096;
const PROCESS_CAPTURE_PAGES: usize =
    crate::process::MAX_CAPTURE_BYTES.div_ceil(PROCESS_CAPTURE_PAGE);

pub(crate) fn process_capture_pages(bytes: &[u8]) -> ExecutionValue {
    ExecutionValue::Sequence {
        values: bytes
            .chunks(PROCESS_CAPTURE_PAGE)
            .map(process_bytes_value)
            .collect::<Vec<_>>()
            .into(),
    }
}

fn process_result_field(
    name: &str,
    result: &crate::process::ProcessResult,
) -> Option<ExecutionValue> {
    match name {
        "exit_code" => Some(ExecutionValue::Integer {
            value: i128::from(result.status.code.unwrap_or_default()),
            ty: IntegerType {
                bits: 64,
                signed: true,
            },
        }),
        "has_exit_code" => Some(ExecutionValue::Boolean {
            value: result.status.code.is_some(),
        }),
        "success" => Some(ExecutionValue::Boolean {
            value: result.status.success,
        }),
        "timed_out" => Some(ExecutionValue::Boolean {
            value: result.timed_out,
        }),
        "stdout" => Some(process_bytes_value(
            process_observation_output(&result.stdout).0,
        )),
        "stderr" => Some(process_bytes_value(
            process_observation_output(&result.stderr).0,
        )),
        "stdout_truncated" => Some(ExecutionValue::Boolean {
            value: result.stdout_truncated || process_observation_output(&result.stdout).1,
        }),
        "stderr_truncated" => Some(ExecutionValue::Boolean {
            value: result.stderr_truncated || process_observation_output(&result.stderr).1,
        }),
        "duration_ms" => Some(ExecutionValue::Integer {
            value: i128::from(result.duration_ms),
            ty: IntegerType {
                bits: 64,
                signed: false,
            },
        }),
        _ => None,
    }
}

pub(crate) fn process_result_value(
    program: &Program,
    result_type: &BodyType,
    result: &crate::process::ProcessResult,
) -> Result<ExecutionValue, String> {
    let BodyType::Record { identity, name } = result_type else {
        return Err("process_run result is not a record type".to_owned());
    };
    let paged = name == "ProcessCapture";
    let contract = if paged {
        "ProcessCapture"
    } else {
        "ProcessResult"
    };
    validate_standard_process_record_type(program, identity, name, contract)?;
    let declaration = program
        .record_types
        .iter()
        .find(|record| record.identity == *identity)
        .ok_or_else(|| "process_run result record declaration is unavailable".to_owned())?;
    let mut fields = Vec::with_capacity(declaration.fields.len());
    for field in &declaration.fields {
        let value = match (paged, field.name.as_str()) {
            (true, "stdout") => process_capture_pages(&result.stdout),
            (true, "stderr") => process_capture_pages(&result.stderr),
            (true, "stdout_truncated") => ExecutionValue::Boolean {
                value: result.stdout_truncated,
            },
            (true, "stderr_truncated") => ExecutionValue::Boolean {
                value: result.stderr_truncated,
            },
            _ => process_result_field(&field.name, result).ok_or_else(|| {
                format!(
                    "process result record contains unsupported field {:?}",
                    field.name
                )
            })?,
        };
        fields.push((field.name.clone(), value));
    }
    Ok(ExecutionValue::Record {
        type_identity: identity.clone(),
        name: name.clone(),
        fields: fields.into(),
    })
}

/// The process effect is a nominal capability ABI, not a structural record
/// convention.  Keep the standard library declaration as the schema
/// authority and validate its module/name/field types here before any OS
/// effect is attempted.  A same-shaped record from an application module or
/// a field-type revision therefore fails closed instead of being accepted by
/// field-name duck typing.
fn validate_standard_process_record(
    program: &Program,
    value: &ExecutionValue,
    expected_name: &str,
) -> Result<(), String> {
    let ExecutionValue::Record {
        type_identity,
        name,
        ..
    } = value
    else {
        return Err(format!(
            "process request must be the nominal mncs.std.process.v1::{expected_name} record"
        ));
    };
    validate_standard_process_record_type(program, type_identity, name, expected_name)
}

fn validate_standard_process_record_type(
    program: &Program,
    identity: &SemanticId,
    name: &str,
    expected_name: &str,
) -> Result<(), String> {
    if name != expected_name
        || standard_record_module(identity).as_deref() != Some("mncs.std.process.v1")
    {
        return Err(format!(
            "process_run requires the nominal mncs.std.process.v1::{expected_name} record"
        ));
    }
    let declaration = program
        .record_types
        .iter()
        .find(|record| record.identity == *identity)
        .ok_or_else(|| format!("standard process record {expected_name} is not linked"))?;
    let expected_fields: &[&str] = match expected_name {
        "ProcessRequest" => &[
            "argv",
            "argv_count",
            "current_dir",
            "deadline_ms",
            "environment",
            "environment_count",
            "program",
            "resources",
            "stderr_limit",
            "stdin",
            "stdout_limit",
        ],
        "ProcessResourceEnvelope" => &[
            "has_swap_max",
            "memory_high_bytes",
            "memory_max_bytes",
            "process_max",
            "swap_max_bytes",
        ],
        "ProcessHandle" => &["token"],
        "ProcessStartResult" => &["handle", "has_handle", "observation"],
        "ProcessObservation" => &[
            "cancellation_complete",
            "cancellation_requested",
            "cleanup_complete",
            "containment_supported",
            "deadline_exceeded",
            "duration_ms",
            "exit_code",
            "has_cleanup_result",
            "has_exit_code",
            "has_memory_high_events",
            "has_memory_max_events",
            "has_memory_peak_bytes",
            "has_oom_events",
            "has_oom_kill_events",
            "has_process_limit_events",
            "has_process_peak",
            "has_swap_peak_bytes",
            "has_tree_empty",
            "launcher_reaped",
            "memory_high_events",
            "memory_max_events",
            "memory_peak_bytes",
            "observation_complete",
            "oom_events",
            "oom_kill_events",
            "output_exhausted",
            "process_limit_events",
            "process_peak",
            "status",
            "stderr",
            "stderr_truncated",
            "stdout",
            "stdout_truncated",
            "success",
            "swap_peak_bytes",
            "tree_empty",
        ],
        "ProcessResult" | "ProcessCapture" => &[
            "duration_ms",
            "exit_code",
            "has_exit_code",
            "stderr",
            "stderr_truncated",
            "stdout",
            "stdout_truncated",
            "success",
            "timed_out",
        ],
        _ => return Err(format!("unknown standard process record {expected_name:?}")),
    };
    let actual_fields = declaration
        .fields
        .iter()
        .map(|field| field.name.as_str())
        .collect::<BTreeSet<_>>();
    let expected_set = expected_fields.iter().copied().collect::<BTreeSet<_>>();
    let mut chunked_process_request_fields = expected_set.clone();
    chunked_process_request_fields.extend(["stdin_chunks", "stdin_chunk_count"]);
    let process_request_shape_matches = expected_name == "ProcessRequest"
        && (actual_fields == expected_set || actual_fields == chunked_process_request_fields);
    if declaration.fields.len() != actual_fields.len()
        || (!process_request_shape_matches && actual_fields != expected_set)
    {
        return Err(format!(
            "standard process {expected_name} field set does not match mncs.std.process.v1"
        ));
    }
    let u64_type = BodyType::Integer(IntegerType {
        bits: 64,
        signed: false,
    });
    let i64_type = BodyType::Integer(IntegerType {
        bits: 64,
        signed: true,
    });
    let bool_type = BodyType::Bool;
    let byte_view = |bound| BodyType::Sequence {
        element: Box::new(BodyType::Byte),
        bound,
    };
    let standard_record = |record_name: &str| {
        program
            .record_types
            .iter()
            .find(|record| {
                record.name == record_name
                    && standard_record_module(&record.identity).as_deref()
                        == Some("mncs.std.process.v1")
            })
            .map(|record| BodyType::Record {
                identity: record.identity.clone(),
                name: record.name.clone(),
            })
    };
    let status_type = program
        .finite_types
        .iter()
        .find(|finite| {
            finite.name == "ProcessStatus"
                && standard_finite_module(&finite.identity).as_deref()
                    == Some("mncs.std.process.v1")
        })
        .map(|finite| BodyType::Finite {
            identity: finite.identity.clone(),
            name: finite.name.clone(),
        });
    let expected_type = |field: &str| -> Option<BodyType> {
        match expected_name {
            "ProcessRequest" => match field {
                "program" | "current_dir" => Some(byte_view(SequenceBound::UpTo(1024))),
                "argv" => Some(BodyType::Sequence {
                    element: Box::new(byte_view(SequenceBound::UpTo(1024))),
                    bound: SequenceBound::UpTo(PROCESS_LAUNCH_VECTOR_CAPACITY as u32),
                }),
                "environment" => {
                    let identity = program
                        .record_types
                        .iter()
                        .find(|record| {
                            record.name == "EnvironmentEntry"
                                && standard_record_module(&record.identity).as_deref()
                                    == Some("mncs.std.process.v1")
                        })?
                        .identity
                        .clone();
                    Some(BodyType::Sequence {
                        element: Box::new(BodyType::Record {
                            identity,
                            name: "EnvironmentEntry".to_owned(),
                        }),
                        bound: SequenceBound::UpTo(PROCESS_LAUNCH_VECTOR_CAPACITY as u32),
                    })
                }
                "resources" => standard_record("ProcessResourceEnvelope"),
                "stdin" => Some(byte_view(SequenceBound::UpTo(MAX_SEQUENCE_BOUND))),
                "stdin_chunks" => Some(BodyType::Sequence {
                    element: Box::new(byte_view(SequenceBound::UpTo(MAX_SEQUENCE_BOUND))),
                    bound: SequenceBound::UpTo(PROCESS_LAUNCH_VECTOR_CAPACITY as u32),
                }),
                "argv_count" | "environment_count" | "stdin_chunk_count" | "stdout_limit"
                | "stderr_limit" | "deadline_ms" => Some(u64_type.clone()),
                _ => None,
            },
            "ProcessResourceEnvelope" => match field {
                "memory_high_bytes" | "memory_max_bytes" | "swap_max_bytes" | "process_max" => {
                    Some(u64_type.clone())
                }
                "has_swap_max" => Some(bool_type.clone()),
                _ => None,
            },
            "ProcessHandle" => match field {
                "token" => Some(byte_view(SequenceBound::Exact(32))),
                _ => None,
            },
            "ProcessStartResult" => match field {
                "handle" => standard_record("ProcessHandle"),
                "has_handle" => Some(bool_type.clone()),
                "observation" => standard_record("ProcessObservation"),
                _ => None,
            },
            "ProcessObservation" => match field {
                "status" => status_type.clone(),
                "exit_code" => Some(i64_type.clone()),
                "stdout" | "stderr" => Some(byte_view(SequenceBound::UpTo(1024))),
                "duration_ms"
                | "memory_high_events"
                | "memory_max_events"
                | "oom_events"
                | "oom_kill_events"
                | "process_limit_events"
                | "memory_peak_bytes"
                | "swap_peak_bytes"
                | "process_peak" => Some(u64_type.clone()),
                "success"
                | "has_exit_code"
                | "stdout_truncated"
                | "stderr_truncated"
                | "output_exhausted"
                | "deadline_exceeded"
                | "cancellation_requested"
                | "cancellation_complete"
                | "has_memory_high_events"
                | "has_memory_max_events"
                | "has_oom_events"
                | "has_oom_kill_events"
                | "has_process_limit_events"
                | "has_memory_peak_bytes"
                | "has_swap_peak_bytes"
                | "has_process_peak"
                | "containment_supported"
                | "tree_empty"
                | "has_tree_empty"
                | "launcher_reaped"
                | "cleanup_complete"
                | "has_cleanup_result"
                | "observation_complete" => Some(bool_type.clone()),
                _ => None,
            },
            "ProcessResult" | "ProcessCapture" => match field {
                "stdout" | "stderr" if expected_name == "ProcessCapture" => {
                    Some(BodyType::Sequence {
                        element: Box::new(byte_view(SequenceBound::UpTo(
                            PROCESS_CAPTURE_PAGE as u32,
                        ))),
                        bound: SequenceBound::UpTo(PROCESS_CAPTURE_PAGES as u32),
                    })
                }
                "exit_code" => Some(i64_type.clone()),
                "has_exit_code" | "success" | "timed_out" | "stdout_truncated"
                | "stderr_truncated" => Some(bool_type.clone()),
                "stdout" | "stderr" => Some(byte_view(SequenceBound::UpTo(1024))),
                "duration_ms" => Some(u64_type.clone()),
                _ => None,
            },
            _ => None,
        }
    };
    for field in &declaration.fields {
        let actual = BodyType::from_program_in_module(
            program,
            &field.field_type,
            standard_record_module(identity).as_deref().unwrap_or(""),
        );
        let Some(expected) = expected_type(&field.name) else {
            return Err(format!(
                "standard process {expected_name} has an unsupported field {:?}",
                field.name
            ));
        };
        if !actual.same_type(&expected) {
            return Err(format!(
                "standard process {expected_name} field {:?} type {} does not match {}",
                field.name,
                actual.semantic_name(),
                expected.semantic_name()
            ));
        }
    }
    Ok(())
}

fn standard_record_module(identity: &SemanticId) -> Option<String> {
    let prefix = "mncs:0.2:record-type:";
    let encoded = identity.0.strip_prefix(prefix)?.split("::").next()?;
    Some(crate::identity::decode_component(encoded)?)
}

fn standard_finite_module(identity: &SemanticId) -> Option<String> {
    let prefix = "mncs:0.2:finite-type:";
    let encoded = identity.0.strip_prefix(prefix)?.split("::").next()?;
    Some(crate::identity::decode_component(encoded)?)
}

/// Bounded append-only storage write (P-006 storage slice). Appends
/// `bytes` (at most 64 per call, enforced by the view helpers at the call
/// site) to the operator-granted path, creating it when absent. Returns
/// the appended byte count. There is no read-back, no truncation, and no
/// ambient path: the destination travels only in the capability grant.
/// Every IO error fails the call; callers record the realized effect with
/// the appended bytes' digest.
pub(crate) fn append_grant_bytes(path: &str, bytes: &[u8]) -> Result<u64, String> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| format!("host_write append to grant path {path:?} failed: {error}"))?;
    file.write_all(bytes)
        .map_err(|error| format!("host_write append to grant path {path:?} failed: {error}"))?;
    Ok(bytes.len() as u64)
}

/// Verify-only Ed25519 over raw parts (HARNESS-PRESSURE-006).
/// `Some(valid)` reports the dalek verdict: a forged signature is
/// `Some(false)`, never a failure status. `None` marks malformed shapes
/// (a key that is not 32 bytes, a signature that is not 64, or bytes no
/// curve point accepts): the authority was granted but the request is
/// ill-formed. No signing API exists on this path.
pub(crate) fn ed25519_verify_bytes(key: &[u8], message: &[u8], signature: &[u8]) -> Option<bool> {
    let key_bytes: [u8; 32] = key.try_into().ok()?;
    let signature_bytes: [u8; 64] = signature.try_into().ok()?;
    let verifying = VerifyingKey::from_bytes(&key_bytes).ok()?;
    let signature = Signature::from_slice(&signature_bytes).ok()?;
    Some(verifying.verify(message, &signature).is_ok())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionPolicy {
    #[serde(default)]
    pub effects: EffectExecutionPolicy,
}

impl Default for ExecutionPolicy {
    fn default() -> Self {
        Self {
            effects: EffectExecutionPolicy::Unsupported,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionRequest {
    pub schema_version: String,
    pub target: ExecutionTarget,
    pub arguments: Vec<ExecutionValue>,
    /// Explicit generic arguments selecting a concrete specialization of a
    /// generic entrypoint (P1-013/P2-003). Empty for concrete targets, so
    /// every existing corpus parses unchanged: the field is additive like
    /// `host_grants` and `call_depth_budget` before it, and the request
    /// schema version stays `0.1`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_arguments: Vec<ExecutionTypeArgument>,
    pub step_budget: u64,
    #[serde(default)]
    pub policy: ExecutionPolicy,
    /// Bounded host-granted inputs, matched by capability name. Empty by
    /// default, so every existing corpus and request stays Unsupported.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_grants: Vec<HostGrant>,
    /// Call-depth fuel override (RFC 0047). `None` selects the absolute
    /// model cap; an explicit budget is honored up to that cap and
    /// rejected above it, exactly like `step_budget` against its maximum.
    /// Nested calls inherit the request's budget; only the depth grows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_depth_budget: Option<u64>,
}

impl ExecutionRequest {
    /// Attach explicit host authority to one request for REAL execution
    /// (HARNESS-PRESSURE-004). Requests without grants are returned
    /// unchanged; otherwise the effect policy switches to Realize and the
    /// grants travel with the request, still bounded and still matched by
    /// capability name. Only the designated real execution phase uses
    /// this: mutating effects realize exactly once here.
    pub fn with_host_grants(&self, grants: &[HostGrant]) -> Self {
        if grants.is_empty() {
            return self.clone();
        }
        let mut granted = self.clone();
        granted.policy.effects = EffectExecutionPolicy::Realize;
        granted.host_grants = grants.to_vec();
        granted
    }

    /// Attach explicit host authority to one request for VALIDATION
    /// observation. Like [`Self::with_host_grants`] but the effect policy
    /// switches to Record: reads and pure observations behave identically,
    /// while mutating effects ([`host_operation_mutates`]) validate
    /// authority, record the intent, and return the would-be value WITHOUT
    /// performing the external mutation. Layered validation uses this so
    /// body, SSA, and backend observations stay comparable while the
    /// external world is mutated exactly once, by the real phase.
    pub fn with_host_grants_observed(&self, grants: &[HostGrant]) -> Self {
        if grants.is_empty() {
            return self.clone();
        }
        let mut observed = self.clone();
        observed.policy.effects = EffectExecutionPolicy::Record;
        observed.host_grants = grants.to_vec();
        observed
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStatus {
    Returned,
    RuntimeFailure,
    Unsupported,
    BudgetExhausted,
    InvalidRequest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionFailure {
    pub identity: Option<SemanticId>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionTraceEntry {
    pub step: u64,
    pub block: SemanticId,
    pub operation: Option<SemanticId>,
    pub event: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionEffectEvent {
    pub operation: SemanticId,
    pub kind: String,
    pub target: String,
    pub capability: String,
    /// Provenance of the realized payload: the grant locator plus the
    /// hex sha256 of the exact bytes delivered. Absent for record-only
    /// observations, which realize nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<String>,
}

/// Result of a generic typed provider invocation.  The language/runtime owns
/// only this transport-neutral shape; provider identity, interface, revision,
/// and inventory admission are established by the implementation of
/// [`ProviderRuntime`].  Provider-specific request/result contracts remain in
/// the provider family library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderCall {
    pub value: ExecutionValue,
    /// Effects realized by the admitted provider are carried through the
    /// consumer session so the evidence lineage remains one native session.
    pub effects: Vec<ExecutionEffectEvent>,
}

/// Generic same-session provider boundary.  This is intentionally narrower
/// than first-class callable values: a consumer supplies one admitted
/// provider identity and one already-typed argument, and receives the
/// expected nominal result.  No provider name or family policy appears in the
/// language model.
pub trait ProviderRuntime: Send + Sync {
    fn invoke(
        &self,
        provider_identity: &[u8],
        argument: ExecutionValue,
        expected: &BodyType,
        step_budget: u64,
    ) -> Result<ProviderCall, String>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionResult {
    pub schema_version: String,
    pub status: ExecutionStatus,
    pub target: ExecutionTarget,
    pub program_identity: Option<SemanticId>,
    pub program_fingerprint: Option<String>,
    pub function_identity: Option<SemanticId>,
    pub returned: Vec<ExecutionValue>,
    pub steps: u64,
    pub failure: Option<ExecutionFailure>,
    pub trace: Vec<ExecutionTraceEntry>,
    pub trace_truncated: bool,
    pub effects: Vec<ExecutionEffectEvent>,
}

/// Capture policy for a bounded observation run.  This is deliberately not
/// part of [`ExecutionRequest`]: changing how an execution is observed must
/// not change the semantic subject that was requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationCapturePolicy {
    None,
    FailureOnly,
    Selected,
    Bounded,
    Diagnostic,
}

impl Default for ObservationCapturePolicy {
    fn default() -> Self {
        Self::None
    }
}

/// Explicit bounds and selectors for one observation run.  Limits are
/// defensive-capped by the runtime; callers cannot turn this stream into an
/// unbounded execution log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionObservationPolicy {
    pub schema_version: String,
    #[serde(default)]
    pub capture: ObservationCapturePolicy,
    #[serde(default = "default_observation_events")]
    pub max_events: usize,
    #[serde(default = "default_observation_values")]
    pub max_values: usize,
    #[serde(default = "default_observation_value_bytes")]
    pub max_value_bytes: usize,
    #[serde(default = "default_true")]
    pub include_frames: bool,
    #[serde(default = "default_true")]
    pub include_effects: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub selected_operations: BTreeSet<SemanticId>,
}

fn default_observation_events() -> usize {
    256
}

fn default_observation_values() -> usize {
    128
}

fn default_observation_value_bytes() -> usize {
    4096
}

fn default_true() -> bool {
    true
}

impl Default for ExecutionObservationPolicy {
    fn default() -> Self {
        Self {
            schema_version: EXECUTION_OBSERVATION_POLICY_SCHEMA_VERSION.to_owned(),
            capture: ObservationCapturePolicy::None,
            max_events: default_observation_events(),
            max_values: default_observation_values(),
            max_value_bytes: default_observation_value_bytes(),
            include_frames: true,
            include_effects: true,
            selected_operations: BTreeSet::new(),
        }
    }
}

impl ExecutionObservationPolicy {
    pub fn bounded(capture: ObservationCapturePolicy) -> Self {
        Self {
            capture,
            ..Self::default()
        }
    }

    fn normalized(&self) -> Self {
        let mut normalized = self.clone();
        normalized.schema_version = EXECUTION_OBSERVATION_POLICY_SCHEMA_VERSION.to_owned();
        normalized.max_events = normalized.max_events.min(MAX_OBSERVATION_EVENTS);
        normalized.max_values = normalized.max_values.min(MAX_OBSERVATION_VALUES);
        normalized.max_value_bytes = normalized.max_value_bytes.min(MAX_OBSERVATION_VALUE_BYTES);
        normalized
    }

    fn captures_events(&self) -> bool {
        !matches!(self.capture, ObservationCapturePolicy::None)
    }

    fn captures_operation(&self, operation: Option<&SemanticId>) -> bool {
        match self.capture {
            ObservationCapturePolicy::None => false,
            ObservationCapturePolicy::Selected => {
                operation.is_some_and(|identity| self.selected_operations.contains(identity))
            }
            ObservationCapturePolicy::FailureOnly
            | ObservationCapturePolicy::Bounded
            | ObservationCapturePolicy::Diagnostic => true,
        }
    }
}

/// Completeness status for an observation stream.  `not_captured` means the
/// policy intentionally retained no stream (for example a passing run under
/// `failure_only`), not that the runtime failed to observe a fact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationCompletenessStatus {
    Disabled,
    NotCaptured,
    Complete,
    Truncated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionObservationCompleteness {
    pub status: ObservationCompletenessStatus,
    pub captured_events: usize,
    pub dropped_events: usize,
    pub captured_values: usize,
    pub dropped_values: usize,
    pub captured_effects: usize,
    pub truncated: bool,
}

/// A value projection is intentionally explicit about what crossed the
/// observation boundary.  A digest or truncation marker is never presented
/// as the value itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExecutionValueCapture {
    Full { value: ExecutionValue },
    Truncated { sha256: String, bytes: usize },
    DigestOnly { sha256: String, bytes: usize },
    Unavailable { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionObservedValue {
    pub identity: SemanticId,
    /// The compiler/runtime logical binding or operation-result identity
    /// whose version was observed.  This is not a host address.
    pub logical_identity: SemanticId,
    pub binding: String,
    pub version: u64,
    pub type_name: String,
    pub observation: String,
    pub frame: SemanticId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<SemanticId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<SemanticId>,
    pub capture: ExecutionValueCapture,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionObservedFrame {
    pub identity: SemanticId,
    pub function: SemanticId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<SemanticId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_operation: Option<SemanticId>,
    pub depth: u64,
    pub arguments: Vec<SemanticId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionObservedEffect {
    pub identity: SemanticId,
    pub operation: SemanticId,
    pub frame: SemanticId,
    pub kind: String,
    pub target: String,
    pub capability: String,
    pub input_values: Vec<SemanticId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_value: Option<SemanticId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<String>,
    /// This classifies what the stream knows about replay; it does not claim
    /// deterministic replay of the external world.
    pub replayability: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionObservationEvent {
    pub identity: SemanticId,
    pub sequence: u64,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<SemanticId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<SemanticId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<SemanticId>,
    pub inputs: Vec<SemanticId>,
    pub outputs: Vec<SemanticId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<SemanticId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<SemanticId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

/// One bounded, compiler/runtime-owned execution observation stream.  The
/// stream references semantic operation and value identities; source spans
/// are joined from the compiler-owned source map by consumers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionObservationStream {
    pub schema_version: String,
    pub identity: SemanticId,
    pub execution_identity: SemanticId,
    pub policy: ExecutionObservationPolicy,
    pub completeness: ExecutionObservationCompleteness,
    pub frames: Vec<ExecutionObservedFrame>,
    pub values: Vec<ExecutionObservedValue>,
    pub effects: Vec<ExecutionObservedEffect>,
    pub events: Vec<ExecutionObservationEvent>,
}

/// Explicit composition of the semantic execution result and explanatory
/// observations.  Consumers must evaluate the two layers independently.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedExecutionResult {
    pub schema_version: String,
    pub execution: ExecutionResult,
    pub observation: ExecutionObservationStream,
}

/// Stable identity for a semantic execution request.  Observation policy is
/// intentionally absent from the material: one request observed twice has
/// one subject identity and distinct observation identities.
pub fn semantic_execution_identity(
    program_identity: Option<&SemanticId>,
    program_fingerprint: Option<&str>,
    request: &ExecutionRequest,
) -> SemanticId {
    let material = (
        program_identity,
        program_fingerprint,
        &request.schema_version,
        &request.target,
        &request.arguments,
        &request.type_arguments,
        request.step_budget,
        &request.policy,
        &request.host_grants,
        request.call_depth_budget,
    );
    let canonical = canonical_json_value(&material).expect("execution identity is serializable");
    SemanticId(format!(
        "mncs:language:execution:{}",
        sha256_hex(canonical.as_bytes())
    ))
}

impl ExecutionObservationStream {
    pub fn identity_is_valid(&self) -> bool {
        if self.schema_version != EXECUTION_OBSERVATION_SCHEMA_VERSION {
            return false;
        }
        let mut copy = self.clone();
        let identity = copy.identity.clone();
        copy.identity = SemanticId(String::new());
        let material = (
            &copy.schema_version,
            &copy.execution_identity,
            &copy.policy,
            &copy.completeness,
            &copy.frames,
            &copy.values,
            &copy.effects,
            &copy.events,
        );
        let canonical = match canonical_json_value(&material) {
            Ok(value) => value,
            Err(_) => return false,
        };
        identity
            == SemanticId(format!(
                "mncs:language:observation:{}",
                sha256_hex(canonical.as_bytes())
            ))
    }
}

struct ObservationRecorder {
    stream: ExecutionObservationStream,
    next_sequence: u64,
    next_frame_ordinal: BTreeMap<(SemanticId, SemanticId), u64>,
    next_effect_ordinal: BTreeMap<(SemanticId, SemanticId), u64>,
    next_value_version: BTreeMap<(SemanticId, String), u64>,
    current_values: BTreeMap<(SemanticId, String), SemanticId>,
    pending_effects: BTreeMap<(SemanticId, SemanticId), Vec<SemanticId>>,
    child_frames: BTreeMap<(SemanticId, SemanticId), Vec<SemanticId>>,
    frame_returns: BTreeMap<SemanticId, Vec<SemanticId>>,
    dropped_events: usize,
    dropped_values: usize,
    root_frame: Option<SemanticId>,
    recorded_failures: BTreeSet<(Option<SemanticId>, String)>,
}

impl ObservationRecorder {
    fn new(
        program_identity: Option<&SemanticId>,
        program_fingerprint: Option<&str>,
        request: &ExecutionRequest,
        policy: ExecutionObservationPolicy,
    ) -> Self {
        let policy = policy.normalized();
        Self {
            stream: ExecutionObservationStream {
                schema_version: EXECUTION_OBSERVATION_SCHEMA_VERSION.to_owned(),
                identity: SemanticId(String::new()),
                execution_identity: semantic_execution_identity(
                    program_identity,
                    program_fingerprint,
                    request,
                ),
                policy,
                completeness: ExecutionObservationCompleteness {
                    status: ObservationCompletenessStatus::Disabled,
                    captured_events: 0,
                    dropped_events: 0,
                    captured_values: 0,
                    dropped_values: 0,
                    captured_effects: 0,
                    truncated: false,
                },
                frames: Vec::new(),
                values: Vec::new(),
                effects: Vec::new(),
                events: Vec::new(),
            },
            next_sequence: 0,
            next_frame_ordinal: BTreeMap::new(),
            next_effect_ordinal: BTreeMap::new(),
            next_value_version: BTreeMap::new(),
            current_values: BTreeMap::new(),
            pending_effects: BTreeMap::new(),
            child_frames: BTreeMap::new(),
            frame_returns: BTreeMap::new(),
            dropped_events: 0,
            dropped_values: 0,
            root_frame: None,
            recorded_failures: BTreeSet::new(),
        }
    }

    fn enabled(&self) -> bool {
        self.stream.policy.captures_events()
    }

    fn hash_identity(label: &str, material: impl Serialize) -> SemanticId {
        let canonical =
            canonical_json_value(&material).expect("observation identity is serializable");
        SemanticId(format!(
            "mncs:language:{label}:{}",
            sha256_hex(canonical.as_bytes())
        ))
    }

    fn frame_identity(
        &mut self,
        function: &SemanticId,
        parent: Option<&SemanticId>,
        call_operation: Option<&SemanticId>,
    ) -> SemanticId {
        let ordinal_key = (
            parent
                .cloned()
                .unwrap_or_else(|| SemanticId("root".to_owned())),
            call_operation
                .cloned()
                .unwrap_or_else(|| SemanticId("entry".to_owned())),
        );
        let ordinal = self
            .next_frame_ordinal
            .entry(ordinal_key.clone())
            .or_default();
        let current = *ordinal;
        *ordinal = ordinal.saturating_add(1);
        Self::hash_identity(
            "frame",
            (
                &self.stream.execution_identity,
                function,
                parent,
                call_operation,
                current,
            ),
        )
    }

    fn enter_frame(
        &mut self,
        function: &SemanticId,
        function_namespace: &str,
        function_name: &str,
        parent: Option<&SemanticId>,
        call_operation: Option<&SemanticId>,
        depth: u64,
        parameters: &[BodyParameter],
        arguments: &[ExecutionValue],
        argument_sources: &[Option<SemanticId>],
    ) -> SemanticId {
        let frame = self.frame_identity(function, parent, call_operation);
        if parent.is_none() {
            self.root_frame = Some(frame.clone());
        } else if let Some(call_operation) = call_operation {
            self.child_frames
                .entry((
                    parent.cloned().expect("parent frame"),
                    call_operation.clone(),
                ))
                .or_default()
                .push(frame.clone());
        }
        let mut argument_refs = Vec::new();
        for (index, parameter) in parameters.iter().enumerate() {
            let Some(value) = arguments.get(index) else {
                continue;
            };
            let origin = argument_sources.get(index).cloned().flatten();
            if let Some(identity) = self.observe_value(
                &frame,
                &parameter.id,
                parameter_id(function_namespace, function_name, &parameter.id),
                0,
                &parameter.ty.semantic_name(),
                "argument",
                None,
                origin,
                value,
            ) {
                argument_refs.push(identity);
            }
        }
        if self.stream.policy.include_frames && self.enabled() {
            self.stream.frames.push(ExecutionObservedFrame {
                identity: frame.clone(),
                function: function.clone(),
                parent: parent.cloned(),
                call_operation: call_operation.cloned(),
                depth,
                arguments: argument_refs.clone(),
            });
        }
        if parent.is_none() {
            self.emit_event(
                "execution_enter",
                Some(&frame),
                None,
                None,
                Vec::new(),
                Vec::new(),
                None,
                None,
                Some("running"),
            );
        }
        self.emit_event(
            "frame_enter",
            Some(&frame),
            None,
            None,
            argument_refs,
            Vec::new(),
            None,
            None,
            Some("running"),
        );
        frame
    }

    fn child_frame(&self, parent: &SemanticId, operation: &SemanticId) -> Option<SemanticId> {
        self.child_frames
            .get(&(parent.clone(), operation.clone()))
            .and_then(|frames| frames.last().cloned())
    }

    fn exit_frame(&mut self, frame: &SemanticId, status: ExecutionStatus) {
        self.emit_event(
            "frame_exit",
            Some(frame),
            None,
            None,
            Vec::new(),
            Vec::new(),
            None,
            None,
            Some(format_execution_status(status).as_str()),
        );
        if self.root_frame.as_ref() == Some(frame) {
            self.emit_event(
                "execution_exit",
                Some(frame),
                None,
                None,
                Vec::new(),
                Vec::new(),
                None,
                None,
                Some(format_execution_status(status).as_str()),
            );
        }
    }

    fn observe_value(
        &mut self,
        frame: &SemanticId,
        binding: &str,
        logical_identity: SemanticId,
        version_hint: u64,
        type_name: &str,
        observation: &str,
        operation: Option<&SemanticId>,
        origin: Option<SemanticId>,
        value: &ExecutionValue,
    ) -> Option<SemanticId> {
        if !self.enabled() {
            return None;
        }
        let key = (frame.clone(), binding.to_owned());
        let version = self
            .next_value_version
            .entry(key.clone())
            .or_insert(version_hint);
        let current_version = *version;
        *version = version.saturating_add(1);
        if self.stream.values.len() >= self.stream.policy.max_values {
            self.dropped_values = self.dropped_values.saturating_add(1);
            return None;
        }
        let identity = Self::hash_identity(
            "value",
            (
                &self.stream.execution_identity,
                frame,
                binding,
                current_version,
            ),
        );
        let capture = capture_execution_value(value, self.stream.policy.max_value_bytes);
        self.stream.values.push(ExecutionObservedValue {
            identity: identity.clone(),
            logical_identity,
            binding: binding.to_owned(),
            version: current_version,
            type_name: type_name.to_owned(),
            observation: observation.to_owned(),
            frame: frame.clone(),
            operation: operation.cloned(),
            origin,
            capture,
        });
        self.current_values.insert(key, identity.clone());
        Some(identity)
    }

    fn read_value(
        &mut self,
        frame: &SemanticId,
        binding: &str,
        logical_identity: SemanticId,
        type_name: &str,
        value: Option<&ExecutionValue>,
        operation: &SemanticId,
    ) -> Option<SemanticId> {
        let key = (frame.clone(), binding.to_owned());
        if let Some(identity) = self.current_values.get(&key) {
            return Some(identity.clone());
        }
        let value = value?;
        self.observe_value(
            frame,
            binding,
            logical_identity,
            0,
            type_name,
            "read",
            Some(operation),
            None,
            value,
        )
    }

    fn current_reference(&self, frame: &SemanticId, binding: &str) -> Option<SemanticId> {
        self.current_values
            .get(&(frame.clone(), binding.to_owned()))
            .cloned()
    }

    fn operation_inputs(
        &mut self,
        frame: &SemanticId,
        operation: &BodyOperation,
        operation_identity: &SemanticId,
        values: &BTreeMap<String, ExecutionValue>,
        value_types: &BTreeMap<String, BodyType>,
        function_namespace: &str,
        function_name: &str,
        block_id: &str,
        block_identity: &SemanticId,
    ) -> (Vec<Option<SemanticId>>, Option<SemanticId>) {
        let inputs = operation
            .operands
            .iter()
            .map(|binding| {
                self.read_value(
                    frame,
                    binding,
                    SemanticId(format!(
                        "mncs:0.2:value:{}::{}::{}::{}",
                        function_namespace, function_name, block_id, binding
                    )),
                    value_types
                        .get(binding)
                        .map(BodyType::semantic_name)
                        .unwrap_or_else(|| "unknown".to_owned())
                        .as_str(),
                    values.get(binding),
                    operation_identity,
                )
            })
            .collect::<Vec<_>>();
        let effect = self.record_effect_invoke(frame, operation, operation_identity, &inputs);
        self.emit_event(
            "operation_enter",
            Some(frame),
            Some(block_identity),
            Some(operation_identity),
            inputs.iter().flatten().cloned().collect(),
            Vec::new(),
            effect.clone(),
            None,
            Some("running"),
        );
        (inputs, effect)
    }

    fn operation_result(
        &mut self,
        frame: &SemanticId,
        operation: &BodyOperation,
        operation_identity: &SemanticId,
        values: &BTreeMap<String, ExecutionValue>,
        value_types: &BTreeMap<String, BodyType>,
        function_namespace: &str,
        function_name: &str,
        block_id: &str,
        block_identity: &SemanticId,
        inputs: &[Option<SemanticId>],
        result: &ExecutionResult,
    ) -> Vec<SemanticId> {
        let call_origin = if matches!(&operation.kind, BodyOperationKind::Call { .. }) {
            self.child_frame(frame, operation_identity)
                .and_then(|child| {
                    self.frame_returns
                        .get(&child)
                        .and_then(|values| values.first())
                        .cloned()
                })
        } else {
            None
        };
        let outputs = operation
            .results
            .iter()
            .filter_map(|output| {
                let value = values.get(&output.id)?;
                self.observe_value(
                    frame,
                    &output.id,
                    operation.result_identity(
                        function_namespace,
                        function_name,
                        block_id,
                        &output.id,
                    ),
                    0,
                    value_types
                        .get(&output.id)
                        .unwrap_or(&output.ty)
                        .semantic_name()
                        .as_str(),
                    "result",
                    Some(operation_identity),
                    call_origin.clone(),
                    value,
                )
            })
            .collect::<Vec<_>>();
        let failure = result.failure.as_ref().map(|failure| {
            failure.identity.clone().unwrap_or_else(|| {
                Self::hash_identity(
                    "failure",
                    (
                        &self.stream.execution_identity,
                        frame,
                        operation_identity,
                        &failure.reason,
                    ),
                )
            })
        });
        let effect =
            self.finish_effect(frame, operation_identity, outputs.first().cloned(), result);
        let operation_status = if result.failure.is_some() {
            format_execution_status(result.status)
        } else {
            "completed".to_owned()
        };
        self.emit_event(
            "operation_result",
            Some(frame),
            Some(block_identity),
            Some(operation_identity),
            inputs.iter().flatten().cloned().collect(),
            outputs.clone(),
            effect,
            failure,
            Some(operation_status.as_str()),
        );
        outputs
    }

    fn record_block(&mut self, frame: &SemanticId, block: &SemanticId) {
        self.emit_event(
            "block_enter",
            Some(frame),
            Some(block),
            None,
            Vec::new(),
            Vec::new(),
            None,
            None,
            Some("running"),
        );
    }

    fn record_block_arguments(
        &mut self,
        frame: &SemanticId,
        function_namespace: &str,
        function_name: &str,
        block: &BodyBlock,
        values: &BTreeMap<String, ExecutionValue>,
        origins: &[Option<SemanticId>],
        value_types: &BTreeMap<String, BodyType>,
    ) {
        for (index, parameter) in block.parameters.iter().enumerate() {
            let Some(value) = values.get(&parameter.id) else {
                continue;
            };
            self.observe_value(
                frame,
                &parameter.id,
                value_id(
                    function_namespace,
                    function_name,
                    &block.id,
                    "parameter",
                    &parameter.id,
                ),
                0,
                value_types
                    .get(&parameter.id)
                    .unwrap_or(&parameter.ty)
                    .semantic_name()
                    .as_str(),
                "block_argument",
                None,
                origins.get(index).cloned().flatten(),
                value,
            );
        }
    }

    fn record_return(
        &mut self,
        frame: &SemanticId,
        value_refs: Vec<SemanticId>,
        status: ExecutionStatus,
    ) {
        self.frame_returns.insert(frame.clone(), value_refs.clone());
        self.emit_event(
            "return",
            Some(frame),
            None,
            None,
            Vec::new(),
            value_refs,
            None,
            None,
            Some(format_execution_status(status).as_str()),
        );
    }

    fn record_failure(&mut self, frame: Option<&SemanticId>, result: &ExecutionResult) {
        let Some(failure) = result.failure.as_ref() else {
            return;
        };
        // A failure is reported at the operation boundary, then may bubble
        // through a nested call and finally reach the root execution. Keep
        // one native failure fact for that semantic failure instead of
        // making the debugger deduplicate a projection artifact. When the
        // runtime has no operation identity (for example a failure
        // terminator), the reason is the only stable key available in this
        // bounded execution.
        let failure_key = (failure.identity.clone(), failure.reason.clone());
        if !self.recorded_failures.insert(failure_key) {
            return;
        }
        let identity = failure.identity.clone().unwrap_or_else(|| {
            Self::hash_identity(
                "failure",
                (&self.stream.execution_identity, frame, &failure.reason),
            )
        });
        self.emit_event(
            "failure",
            frame,
            None,
            failure.identity.as_ref(),
            Vec::new(),
            Vec::new(),
            None,
            Some(identity),
            Some(format_execution_status(result.status).as_str()),
        );
    }

    fn record_effect_invoke(
        &mut self,
        frame: &SemanticId,
        operation: &BodyOperation,
        operation_identity: &SemanticId,
        inputs: &[Option<SemanticId>],
    ) -> Option<SemanticId> {
        if !self.stream.policy.include_effects || !self.enabled() {
            return None;
        }
        let (kind, target, capability) = match &operation.kind {
            BodyOperationKind::Effect { effect, capability } => (
                effect.kind.clone(),
                effect.target.clone(),
                capability.clone(),
            ),
            BodyOperationKind::HostCall {
                capability,
                operation,
            } => (
                "host_call".to_owned(),
                operation.clone(),
                capability.clone(),
            ),
            _ => return None,
        };
        let key = (frame.clone(), operation_identity.clone());
        let ordinal = self.next_effect_ordinal.entry(key.clone()).or_default();
        let current = *ordinal;
        *ordinal = ordinal.saturating_add(1);
        let identity = Self::hash_identity(
            "effect",
            (
                &self.stream.execution_identity,
                frame,
                operation_identity,
                current,
            ),
        );
        self.pending_effects
            .entry(key)
            .or_default()
            .push(identity.clone());
        self.stream.effects.push(ExecutionObservedEffect {
            identity: identity.clone(),
            operation: operation_identity.clone(),
            frame: frame.clone(),
            kind,
            target,
            capability,
            input_values: inputs.iter().flatten().cloned().collect(),
            result_value: None,
            provenance: None,
            replayability: "lineage_only".to_owned(),
            status: "invoked".to_owned(),
        });
        self.emit_event(
            "effect_invoke",
            Some(frame),
            None,
            Some(operation_identity),
            inputs.iter().flatten().cloned().collect(),
            Vec::new(),
            Some(identity.clone()),
            None,
            Some("invoked"),
        );
        Some(identity)
    }

    fn finish_effect(
        &mut self,
        frame: &SemanticId,
        operation: &SemanticId,
        result_value: Option<SemanticId>,
        result: &ExecutionResult,
    ) -> Option<SemanticId> {
        let key = (frame.clone(), operation.clone());
        let identity = self.pending_effects.get_mut(&key).and_then(Vec::pop)?;
        let provenance = result
            .effects
            .iter()
            .rev()
            .find(|effect| effect.operation == *operation)
            .and_then(|effect| effect.provenance.clone());
        let effect_status = if result.failure.is_some() {
            format_execution_status(result.status)
        } else if result
            .effects
            .iter()
            .rev()
            .any(|candidate| candidate.operation == *operation)
        {
            "realized_or_recorded".to_owned()
        } else {
            "completed".to_owned()
        };
        if let Some(effect) = self
            .stream
            .effects
            .iter_mut()
            .find(|effect| effect.identity == identity)
        {
            effect.result_value = result_value.clone();
            effect.provenance = provenance;
            effect.status = effect_status.clone();
        }
        self.emit_event(
            "effect_result",
            Some(frame),
            None,
            Some(operation),
            Vec::new(),
            result_value.into_iter().collect(),
            Some(identity.clone()),
            result
                .failure
                .as_ref()
                .and_then(|failure| failure.identity.clone()),
            Some(effect_status.as_str()),
        );
        Some(identity)
    }

    fn emit_event(
        &mut self,
        kind: &str,
        frame: Option<&SemanticId>,
        block: Option<&SemanticId>,
        operation: Option<&SemanticId>,
        inputs: Vec<SemanticId>,
        outputs: Vec<SemanticId>,
        effect: Option<SemanticId>,
        failure: Option<SemanticId>,
        status: Option<&str>,
    ) {
        if !self.stream.policy.captures_operation(operation) {
            return;
        }
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.saturating_add(1);
        if self.stream.events.len() >= self.stream.policy.max_events {
            self.dropped_events = self.dropped_events.saturating_add(1);
            return;
        }
        let identity = Self::hash_identity(
            "event",
            (
                &self.stream.execution_identity,
                sequence,
                kind,
                frame,
                block,
                operation,
                &inputs,
                &outputs,
                &effect,
                &failure,
                status,
            ),
        );
        self.stream.events.push(ExecutionObservationEvent {
            identity,
            sequence,
            kind: kind.to_owned(),
            frame: frame.cloned(),
            block: block.cloned(),
            operation: operation.cloned(),
            inputs,
            outputs,
            effect,
            failure,
            status: status.map(str::to_owned),
        });
    }

    fn finish(mut self, result: &ExecutionResult) -> ExecutionObservationStream {
        if matches!(self.stream.policy.capture, ObservationCapturePolicy::None) {
            self.stream.frames.clear();
            self.stream.values.clear();
            self.stream.effects.clear();
            self.stream.events.clear();
        } else if matches!(
            self.stream.policy.capture,
            ObservationCapturePolicy::FailureOnly
        ) && result.status == ExecutionStatus::Returned
        {
            self.stream.frames.clear();
            self.stream.values.clear();
            self.stream.effects.clear();
            self.stream.events.clear();
        }
        let not_captured = matches!(self.stream.policy.capture, ObservationCapturePolicy::None)
            || (matches!(
                self.stream.policy.capture,
                ObservationCapturePolicy::FailureOnly
            ) && result.status == ExecutionStatus::Returned);
        let truncated = self.dropped_events > 0 || self.dropped_values > 0;
        self.stream.completeness = ExecutionObservationCompleteness {
            status: if not_captured {
                if matches!(self.stream.policy.capture, ObservationCapturePolicy::None) {
                    ObservationCompletenessStatus::Disabled
                } else {
                    ObservationCompletenessStatus::NotCaptured
                }
            } else if truncated {
                ObservationCompletenessStatus::Truncated
            } else {
                ObservationCompletenessStatus::Complete
            },
            captured_events: self.stream.events.len(),
            dropped_events: self.dropped_events,
            captured_values: self.stream.values.len(),
            dropped_values: self.dropped_values,
            captured_effects: self.stream.effects.len(),
            truncated,
        };
        self.stream.identity = SemanticId(String::new());
        let material = (
            &self.stream.schema_version,
            &self.stream.execution_identity,
            &self.stream.policy,
            &self.stream.completeness,
            &self.stream.frames,
            &self.stream.values,
            &self.stream.effects,
            &self.stream.events,
        );
        let canonical =
            canonical_json_value(&material).expect("observation stream is serializable");
        self.stream.identity = SemanticId(format!(
            "mncs:language:observation:{}",
            sha256_hex(canonical.as_bytes())
        ));
        self.stream
    }
}

fn capture_execution_value(value: &ExecutionValue, max_bytes: usize) -> ExecutionValueCapture {
    let Ok(encoded) = serde_json::to_vec(value) else {
        return ExecutionValueCapture::Unavailable {
            reason: "value serialization failed".to_owned(),
        };
    };
    let digest = sha256_hex(&encoded);
    if max_bytes == 0 {
        ExecutionValueCapture::DigestOnly {
            sha256: digest,
            bytes: encoded.len(),
        }
    } else if encoded.len() > max_bytes {
        ExecutionValueCapture::Truncated {
            sha256: digest,
            bytes: encoded.len(),
        }
    } else {
        ExecutionValueCapture::Full {
            value: value.clone(),
        }
    }
}

fn format_execution_status(status: ExecutionStatus) -> String {
    match status {
        ExecutionStatus::Returned => "returned",
        ExecutionStatus::RuntimeFailure => "runtime_failure",
        ExecutionStatus::Unsupported => "unsupported",
        ExecutionStatus::BudgetExhausted => "budget_exhausted",
        ExecutionStatus::InvalidRequest => "invalid_request",
    }
    .to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionCase {
    pub id: String,
    pub request: ExecutionRequest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<Vec<ExecutionValue>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_status: Option<ExecutionStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximum_steps: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expected_effects: Vec<ExpectedEffectObservation>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub prohibit_unexpected_effects: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ExpectedEffectObservation {
    pub kind: String,
    pub target: String,
    pub capability: String,
}

/// A bounded, exhaustive property check over the supplied finite value set.
/// The language runner interprets the named law; Forge only stores observations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionProperty {
    pub id: String,
    pub law: String,
    pub values: Vec<ExecutionValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distinguished: Option<ExecutionValue>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclusions: Vec<ExecutionValue>,
}

/// An argument in a bounded stateful trace.  A previous result is a logical
/// value reference, not a host pointer or a backend-specific handle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatefulArgument {
    Literal(ExecutionValue),
    PreviousResult { step_id: String, result_index: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatefulExecutionStep {
    pub id: String,
    pub target: ExecutionTarget,
    pub arguments: Vec<StatefulArgument>,
    /// Explicit generic arguments for a generic step target, resolved
    /// exactly like top-level request type arguments.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_arguments: Vec<ExecutionTypeArgument>,
    pub step_budget: u64,
    #[serde(default)]
    pub policy: ExecutionPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<Vec<ExecutionValue>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_status: Option<ExecutionStatus>,
    /// Keep the complete logical return only for selected observations.  A
    /// digest is retained for every successful transition, allowing large
    /// states to be compared without serializing the same state at every
    /// chunk boundary.
    #[serde(default)]
    pub observe_returned: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatefulExecutionCase {
    pub id: String,
    pub steps: Vec<StatefulExecutionStep>,
    pub maximum_calls: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximum_total_steps: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_final: Option<Vec<ExecutionValue>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_final_status: Option<ExecutionStatus>,
}

impl StatefulExecutionCase {
    pub fn validate(&self) -> Vec<String> {
        let mut errors = Vec::new();
        if self.id.trim().is_empty() {
            errors.push("stateful case id must not be empty".to_owned());
        }
        if self.steps.is_empty() {
            errors.push("stateful case must contain at least one step".to_owned());
        }
        if self.maximum_calls == 0 || self.maximum_calls > MAX_STATEFUL_CALLS {
            errors.push(format!(
                "maximum_calls must be between 1 and {MAX_STATEFUL_CALLS}"
            ));
        }
        if self.steps.len() > self.maximum_calls as usize {
            errors.push("stateful step count exceeds maximum_calls".to_owned());
        }
        if self.maximum_total_steps == Some(0) {
            errors.push("maximum_total_steps must be greater than zero".to_owned());
        }
        let mut ids = std::collections::BTreeSet::new();
        for (index, step) in self.steps.iter().enumerate() {
            if step.id.trim().is_empty() || !ids.insert(step.id.clone()) {
                errors.push(format!(
                    "stateful step {index} has a missing or duplicate id"
                ));
            }
            if step.step_budget == 0 || step.step_budget > MAX_EXECUTION_BUDGET {
                errors.push(format!(
                    "stateful step {:?} has an invalid step budget",
                    step.id
                ));
            }
            for argument in &step.arguments {
                if let StatefulArgument::PreviousResult { step_id, .. } = argument {
                    if !ids.contains(step_id) {
                        errors.push(format!(
                            "stateful step {:?} references a later or unknown step {:?}",
                            step.id, step_id
                        ));
                    }
                }
            }
        }
        errors
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatefulCallResult {
    pub status: ExecutionStatus,
    pub returned: Vec<ExecutionValue>,
    pub steps: u64,
    pub effects: Vec<ExecutionEffectEvent>,
    pub failure: Option<ExecutionFailure>,
    pub program_identity: Option<SemanticId>,
    pub program_fingerprint: Option<String>,
}

impl From<&ExecutionResult> for StatefulCallResult {
    fn from(result: &ExecutionResult) -> Self {
        Self {
            status: result.status,
            returned: result.returned.clone(),
            steps: result.steps,
            effects: result.effects.clone(),
            failure: result.failure.clone(),
            program_identity: result.program_identity.clone(),
            program_fingerprint: result.program_fingerprint.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatefulStepObservation {
    pub step_id: String,
    pub target: ExecutionTarget,
    pub status: ExecutionStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub returned: Option<Vec<ExecutionValue>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub returned_digest: Option<String>,
    pub steps: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<ExecutionEffectEvent>,
    pub failure: Option<ExecutionFailure>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatefulExecutionResult {
    pub schema_version: String,
    pub case_id: String,
    pub corpus_identity: String,
    pub trace_identity: SemanticId,
    pub status: ExecutionStatus,
    pub observations: Vec<StatefulStepObservation>,
    pub returned: Vec<ExecutionValue>,
    pub steps: u64,
    pub calls: u32,
    pub failure: Option<ExecutionFailure>,
    pub program_identity: Option<SemanticId>,
    pub program_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_identity: Option<SemanticId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_identity: Option<SemanticId>,
}

impl StatefulExecutionResult {
    pub fn seal(&mut self) {
        self.trace_identity = SemanticId(String::new());
        self.trace_identity = stateful_trace_identity(self);
    }

    pub fn identity_is_valid(&self) -> bool {
        self.schema_version == STATEFUL_EXECUTION_SCHEMA_VERSION
            && !self.case_id.trim().is_empty()
            && !self.corpus_identity.trim().is_empty()
            && self.trace_identity == stateful_trace_identity(self)
            && self.calls == self.observations.len() as u32
    }
}

/// An in-process checkpoint for a validated stateful prefix. The checkpoint
/// is deliberately opaque to backend adapters: its prefix identity covers the
/// corpus name, case bounds, and exact step definitions, while the backend
/// session that stores it must additionally bind it to an artifact identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatefulExecutionCheckpoint {
    schema_version: String,
    /// The artifact/backend session scope is present for backend-owned
    /// checkpoints. A checkpoint without a scope remains available to the
    /// model-only helper, which has no executable artifact to bind.
    session_scope: Option<SemanticId>,
    prefix_identity: SemanticId,
    next_step_index: usize,
    previous: BTreeMap<String, Vec<ExecutionValue>>,
    observations: Vec<StatefulStepObservation>,
    returned: Vec<ExecutionValue>,
    steps: u64,
    calls: u32,
    program_identity: Option<SemanticId>,
    program_fingerprint: Option<String>,
    checkpoint_identity: SemanticId,
}

impl StatefulExecutionCheckpoint {
    #[allow(clippy::too_many_arguments)]
    fn new(
        corpus_name: &str,
        case: &StatefulExecutionCase,
        session_scope: Option<SemanticId>,
        next_step_index: usize,
        previous: BTreeMap<String, Vec<ExecutionValue>>,
        observations: Vec<StatefulStepObservation>,
        returned: Vec<ExecutionValue>,
        steps: u64,
        calls: u32,
        program_identity: Option<SemanticId>,
        program_fingerprint: Option<String>,
    ) -> Self {
        let mut checkpoint = Self {
            schema_version: STATEFUL_EXECUTION_SCHEMA_VERSION.to_owned(),
            session_scope,
            prefix_identity: stateful_prefix_identity(corpus_name, case, next_step_index),
            next_step_index,
            previous,
            observations,
            returned,
            steps,
            calls,
            program_identity,
            program_fingerprint,
            checkpoint_identity: SemanticId(String::new()),
        };
        checkpoint.seal();
        checkpoint
    }

    fn seal(&mut self) {
        self.checkpoint_identity = SemanticId(String::new());
        let material = (
            &self.schema_version,
            &self.session_scope,
            &self.prefix_identity,
            self.next_step_index,
            &self.previous,
            &self.observations,
            &self.returned,
            self.steps,
            self.calls,
            &self.program_identity,
            &self.program_fingerprint,
        );
        let canonical = canonical_json_value(&material).expect("checkpoint is serializable");
        self.checkpoint_identity = SemanticId(format!(
            "mncs:language:stateful-checkpoint:{}",
            sha256_hex(canonical.as_bytes())
        ));
    }

    pub fn next_step_index(&self) -> usize {
        self.next_step_index
    }

    pub fn identity_is_valid_for(&self, corpus_name: &str, case: &StatefulExecutionCase) -> bool {
        self.identity_is_valid_for_scope(corpus_name, case, None)
    }

    pub fn identity_is_valid_for_scope(
        &self,
        corpus_name: &str,
        case: &StatefulExecutionCase,
        session_scope: Option<&SemanticId>,
    ) -> bool {
        if self.next_step_index > case.steps.len() || self.session_scope.as_ref() != session_scope {
            return false;
        }
        let prefix_step_ids = case.steps[..self.next_step_index]
            .iter()
            .map(|step| step.id.as_str())
            .collect::<BTreeSet<_>>();
        self.schema_version == STATEFUL_EXECUTION_SCHEMA_VERSION
            && self.next_step_index <= case.steps.len()
            && self.prefix_identity
                == stateful_prefix_identity(corpus_name, case, self.next_step_index)
            && self.observations.len() == self.next_step_index
            && self.calls == self.next_step_index as u32
            && self.checkpoint_identity == {
                let mut copy = self.clone();
                copy.seal();
                copy.checkpoint_identity
            }
            && case.steps[self.next_step_index..].iter().all(|step| {
                step.arguments.iter().all(|argument| match argument {
                    StatefulArgument::Literal(_) => true,
                    StatefulArgument::PreviousResult {
                        step_id,
                        result_index,
                    } => {
                        !prefix_step_ids.contains(step_id.as_str())
                            || self
                                .previous
                                .get(step_id)
                                .and_then(|values| values.get(*result_index as usize))
                                .is_some()
                    }
                })
            })
    }
}

/// Stable identity for an executable stateful prefix. Expected observations
/// are included in the step definitions, so a checkpoint cannot silently
/// cross an observation-policy or bound change.
pub fn stateful_prefix_identity(
    corpus_name: &str,
    case: &StatefulExecutionCase,
    next_step_index: usize,
) -> SemanticId {
    let end = next_step_index.min(case.steps.len());
    let material = (
        STATEFUL_EXECUTION_SCHEMA_VERSION,
        corpus_name,
        case.maximum_calls,
        case.maximum_total_steps,
        &case.steps[..end],
    );
    let canonical = canonical_json_value(&material).expect("stateful prefix is serializable");
    SemanticId(format!(
        "mncs:language:stateful-prefix:{}",
        sha256_hex(canonical.as_bytes())
    ))
}

/// Execute a bounded sequence while retaining only logical returned values.
/// The closure is the backend boundary; all sequencing, reference resolution,
/// bounds, and trace identity remain language-owned.
pub fn execute_stateful_case<F>(
    corpus_name: &str,
    case: &StatefulExecutionCase,
    mut execute: F,
) -> StatefulExecutionResult
where
    F: FnMut(&ExecutionRequest) -> StatefulCallResult,
{
    execute_stateful_case_owned(corpus_name, case, |request| execute(&request))
}

/// Owned-request variant for backend sessions. The request is constructed by
/// the language-owned runner and transferred into the session, so large
/// immutable checkpoint values are not deep-cloned at the call boundary.
pub fn execute_stateful_case_owned<F>(
    corpus_name: &str,
    case: &StatefulExecutionCase,
    mut execute: F,
) -> StatefulExecutionResult
where
    F: FnMut(ExecutionRequest) -> StatefulCallResult,
{
    let mut checkpoints = Vec::new();
    execute_stateful_case_inner(
        corpus_name,
        case,
        &mut execute,
        None,
        None,
        &[],
        &mut checkpoints,
    )
}

/// Execute a stateful trace from an identity-checked prefix checkpoint and
/// optionally capture selected successful prefixes for later sibling traces.
/// Checkpoints never bypass per-step request execution after the selected
/// prefix, and an invalid checkpoint fails closed as an invalid request.
pub fn execute_stateful_case_with_checkpoint<F>(
    corpus_name: &str,
    case: &StatefulExecutionCase,
    checkpoint: Option<&StatefulExecutionCheckpoint>,
    checkpoint_indices: &[usize],
    execute: F,
) -> (StatefulExecutionResult, Vec<StatefulExecutionCheckpoint>)
where
    F: FnMut(ExecutionRequest) -> StatefulCallResult,
{
    execute_stateful_case_with_checkpoint_scoped(
        None,
        corpus_name,
        case,
        checkpoint,
        checkpoint_indices,
        execute,
    )
}

/// Scoped checkpoint variant used by reusable backend sessions. The scope
/// must identify the exact immutable artifact/backend session that owns the
/// retained logical values.
pub fn execute_stateful_case_with_checkpoint_scoped<F>(
    session_scope: Option<&SemanticId>,
    corpus_name: &str,
    case: &StatefulExecutionCase,
    checkpoint: Option<&StatefulExecutionCheckpoint>,
    checkpoint_indices: &[usize],
    mut execute: F,
) -> (StatefulExecutionResult, Vec<StatefulExecutionCheckpoint>)
where
    F: FnMut(ExecutionRequest) -> StatefulCallResult,
{
    let mut checkpoints = Vec::new();
    let result = execute_stateful_case_inner(
        corpus_name,
        case,
        &mut execute,
        checkpoint,
        session_scope,
        checkpoint_indices,
        &mut checkpoints,
    );
    (result, checkpoints)
}

fn execute_stateful_case_inner<F>(
    corpus_name: &str,
    case: &StatefulExecutionCase,
    execute: &mut F,
    checkpoint: Option<&StatefulExecutionCheckpoint>,
    session_scope: Option<&SemanticId>,
    checkpoint_indices: &[usize],
    captured_checkpoints: &mut Vec<StatefulExecutionCheckpoint>,
) -> StatefulExecutionResult
where
    F: FnMut(ExecutionRequest) -> StatefulCallResult,
{
    crate::record_counter("stateful_trace");
    let corpus_identity = canonical_json_value(&(corpus_name, case))
        .map(|json| sha256_hex(json.as_bytes()))
        .unwrap_or_default();
    let mut result = StatefulExecutionResult {
        schema_version: STATEFUL_EXECUTION_SCHEMA_VERSION.to_owned(),
        case_id: case.id.clone(),
        corpus_identity,
        trace_identity: SemanticId(String::new()),
        status: ExecutionStatus::InvalidRequest,
        observations: Vec::new(),
        returned: Vec::new(),
        steps: 0,
        calls: 0,
        failure: None,
        program_identity: None,
        program_fingerprint: None,
        backend_identity: None,
        artifact_identity: None,
    };
    let validation = case.validate();
    if !validation.is_empty() {
        result.failure = Some(ExecutionFailure {
            identity: None,
            reason: validation.join("; "),
        });
        result.seal();
        return result;
    }

    let start_index = checkpoint.map_or(0, StatefulExecutionCheckpoint::next_step_index);
    if checkpoint.is_some_and(|checkpoint| {
        !checkpoint.identity_is_valid_for_scope(corpus_name, case, session_scope)
    }) {
        result.failure = Some(ExecutionFailure {
            identity: None,
            reason: "stateful prefix checkpoint identity or retained references are invalid"
                .to_owned(),
        });
        result.seal();
        return result;
    }
    if let Some(checkpoint) = checkpoint {
        result.status = ExecutionStatus::Returned;
        result.observations = checkpoint.observations.clone();
        result.returned = checkpoint.returned.clone();
        result.steps = checkpoint.steps;
        result.calls = checkpoint.calls;
        result.program_identity = checkpoint.program_identity.clone();
        result.program_fingerprint = checkpoint.program_fingerprint.clone();
    }
    let mut remaining_references = BTreeMap::<String, u32>::new();
    for step in &case.steps[start_index..] {
        for argument in &step.arguments {
            if let StatefulArgument::PreviousResult { step_id, .. } = argument {
                *remaining_references.entry(step_id.clone()).or_default() += 1;
            }
        }
    }
    let mut previous = checkpoint
        .map(|checkpoint| checkpoint.previous.clone())
        .unwrap_or_default();
    for (index, step) in case.steps.iter().enumerate().skip(start_index) {
        crate::record_counter("stateful_call");
        let arguments = (|| {
            let mut arguments = Vec::with_capacity(step.arguments.len());
            for argument in &step.arguments {
                let value = match argument {
                    StatefulArgument::Literal(value) => value.clone(),
                    StatefulArgument::PreviousResult {
                        step_id,
                        result_index,
                    } => {
                        let remaining = remaining_references
                            .get_mut(step_id)
                            .expect("validated stateful reference count");
                        *remaining = remaining.saturating_sub(1);
                        if *remaining == 0 {
                            let mut values = previous.remove(step_id).ok_or_else(|| {
                                format!(
                                    "stateful step {:?} references unavailable result {} from {:?}",
                                    step.id, result_index, step_id
                                )
                            })?;
                            values
                                .get(*result_index as usize)
                                .is_some()
                                .then(|| values.swap_remove(*result_index as usize))
                                .ok_or_else(|| {
                                    format!(
                                        "stateful step {:?} references unavailable result {} from {:?}",
                                        step.id, result_index, step_id
                                    )
                                })?
                        } else {
                            previous
                                .get(step_id)
                                .and_then(|values| values.get(*result_index as usize))
                                .cloned()
                                .ok_or_else(|| {
                                    format!(
                                        "stateful step {:?} references unavailable result {} from {:?}",
                                        step.id, result_index, step_id
                                    )
                                })?
                        }
                    }
                };
                arguments.push(value);
            }
            Ok::<Vec<ExecutionValue>, String>(arguments)
        })();
        let arguments = match arguments {
            Ok(arguments) => arguments,
            Err(reason) => {
                result.status = ExecutionStatus::InvalidRequest;
                result.failure = Some(ExecutionFailure {
                    identity: None,
                    reason,
                });
                break;
            }
        };
        let request = ExecutionRequest {
            schema_version: EXECUTION_REQUEST_SCHEMA_VERSION.to_owned(),
            target: step.target.clone(),
            arguments,
            type_arguments: step.type_arguments.clone(),
            step_budget: step.step_budget,
            policy: step.policy.clone(),
            host_grants: Vec::new(),
            call_depth_budget: None,
        };
        let call = execute(request);
        result.calls += 1;
        result.steps = match result.steps.checked_add(call.steps) {
            Some(steps) => steps,
            None => {
                result.status = ExecutionStatus::BudgetExhausted;
                result.failure = Some(ExecutionFailure {
                    identity: None,
                    reason: "stateful aggregate step count overflowed".to_owned(),
                });
                break;
            }
        };
        result.program_identity = result.program_identity.or(call.program_identity.clone());
        result.program_fingerprint = result
            .program_fingerprint
            .clone()
            .or(call.program_fingerprint.clone());
        let returned_digest = (call.status == ExecutionStatus::Returned)
            .then(|| canonical_json_value(&call.returned).map(|json| sha256_hex(json.as_bytes())))
            .transpose()
            .unwrap_or(None);
        let terminal = call.status != ExecutionStatus::Returned || index + 1 == case.steps.len();
        let checkpoint_returned = checkpoint_indices
            .binary_search(&(index + 1))
            .is_ok()
            .then(|| call.returned.clone());
        let retain_returned = terminal || step.observe_returned || step.expected.is_some();
        result.observations.push(StatefulStepObservation {
            step_id: step.id.clone(),
            target: step.target.clone(),
            status: call.status,
            returned: retain_returned.then(|| call.returned.clone()),
            returned_digest,
            steps: call.steps,
            effects: call.effects,
            failure: call.failure.clone(),
        });
        if call.status != ExecutionStatus::Returned {
            result.status = call.status;
            result.failure = call.failure;
            break;
        }
        if let Some(maximum) = case.maximum_total_steps {
            if result.steps > maximum {
                result.status = ExecutionStatus::BudgetExhausted;
                result.failure = Some(ExecutionFailure {
                    identity: None,
                    reason: format!(
                        "stateful aggregate step bound {maximum} was exceeded after {:?}",
                        step.id
                    ),
                });
                break;
            }
        }
        if terminal {
            result.returned = call.returned;
        } else if remaining_references
            .get(&step.id)
            .copied()
            .unwrap_or_default()
            > 0
        {
            previous.insert(step.id.clone(), call.returned);
        }
        result.status = ExecutionStatus::Returned;
        if let Some(returned) = checkpoint_returned {
            let mut checkpoint_previous = previous.clone();
            checkpoint_previous
                .entry(step.id.clone())
                .or_insert_with(|| returned.clone());
            captured_checkpoints.push(StatefulExecutionCheckpoint::new(
                corpus_name,
                case,
                session_scope.cloned(),
                index + 1,
                checkpoint_previous,
                result.observations.clone(),
                returned,
                result.steps,
                result.calls,
                result.program_identity.clone(),
                result.program_fingerprint.clone(),
            ));
        }
    }
    if result.calls > case.maximum_calls {
        result.status = ExecutionStatus::BudgetExhausted;
        result.failure = Some(ExecutionFailure {
            identity: None,
            reason: "stateful call bound was exceeded".to_owned(),
        });
    }
    result.seal();
    result
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatefulExecutionMismatch {
    pub case_id: String,
    pub baseline: StatefulExecutionResult,
    pub candidate: StatefulExecutionResult,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatefulExecutionComparison {
    pub schema_version: String,
    pub status: ComparisonStatus,
    pub corpus_name: String,
    pub corpus_size: usize,
    pub matching_cases: usize,
    pub mismatching_cases: usize,
    pub mismatches: Vec<StatefulExecutionMismatch>,
    pub interpretation: String,
}

pub fn compare_stateful_results(
    corpus_name: impl Into<String>,
    baseline: &[StatefulExecutionResult],
    candidate: &[StatefulExecutionResult],
) -> StatefulExecutionComparison {
    let corpus_name = corpus_name.into();
    if baseline.len() != candidate.len()
        || baseline.is_empty()
        || baseline.iter().any(|result| !result.identity_is_valid())
        || candidate.iter().any(|result| !result.identity_is_valid())
    {
        return StatefulExecutionComparison {
            schema_version: STATEFUL_EXECUTION_COMPARISON_SCHEMA_VERSION.to_owned(),
            status: ComparisonStatus::InvalidInput,
            corpus_name,
            corpus_size: baseline.len().max(candidate.len()),
            matching_cases: 0,
            mismatching_cases: 0,
            mismatches: Vec::new(),
            interpretation: "stateful comparison refused invalid or incomplete trace evidence"
                .to_owned(),
        };
    }
    let mut matching_cases = 0;
    let mut mismatches = Vec::new();
    for left in baseline {
        let Some(right) = candidate.iter().find(|right| right.case_id == left.case_id) else {
            mismatches.push(StatefulExecutionMismatch {
                case_id: left.case_id.clone(),
                baseline: left.clone(),
                candidate: StatefulExecutionResult {
                    schema_version: STATEFUL_EXECUTION_SCHEMA_VERSION.to_owned(),
                    case_id: left.case_id.clone(),
                    corpus_identity: String::new(),
                    trace_identity: SemanticId(String::new()),
                    status: ExecutionStatus::InvalidRequest,
                    observations: Vec::new(),
                    returned: Vec::new(),
                    steps: 0,
                    calls: 0,
                    failure: None,
                    program_identity: None,
                    program_fingerprint: None,
                    backend_identity: None,
                    artifact_identity: None,
                },
            });
            continue;
        };
        let equivalent = left.corpus_identity == right.corpus_identity
            && left.status == right.status
            && left.returned == right.returned
            && left
                .observations
                .iter()
                .map(|observation| {
                    (
                        &observation.step_id,
                        observation.status,
                        &observation.returned_digest,
                        &observation.effects,
                    )
                })
                .eq(right.observations.iter().map(|observation| {
                    (
                        &observation.step_id,
                        observation.status,
                        &observation.returned_digest,
                        &observation.effects,
                    )
                }));
        if equivalent {
            matching_cases += 1;
        } else if mismatches.is_empty() {
            mismatches.push(StatefulExecutionMismatch {
                case_id: left.case_id.clone(),
                baseline: left.clone(),
                candidate: right.clone(),
            });
        }
    }
    let mismatching_cases = baseline.len() - matching_cases;
    StatefulExecutionComparison {
        schema_version: STATEFUL_EXECUTION_COMPARISON_SCHEMA_VERSION.to_owned(),
        status: if mismatching_cases == 0 {
            ComparisonStatus::EquivalentOverCorpus
        } else {
            ComparisonStatus::MismatchDetected
        },
        corpus_name,
        corpus_size: baseline.len(),
        matching_cases,
        mismatching_cases,
        mismatches,
        interpretation: "stateful agreement is bounded logical trace evidence, not universal semantic equivalence or compiler correctness".to_owned(),
    }
}

fn stateful_trace_identity(result: &StatefulExecutionResult) -> SemanticId {
    let material = (
        &result.schema_version,
        &result.case_id,
        &result.corpus_identity,
        &result.status,
        &result.observations,
        &result.returned,
        result.steps,
        result.calls,
        &result.program_identity,
        &result.program_fingerprint,
        &result.backend_identity,
        &result.artifact_identity,
    );
    let canonical = canonical_json_value(&material).expect("stateful trace is serializable");
    SemanticId(format!(
        "mncs:language:execution-trace:{}",
        sha256_hex(canonical.as_bytes())
    ))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionCorpus {
    pub schema_version: String,
    pub name: String,
    pub cases: Vec<ExecutionCase>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub properties: Vec<ExecutionProperty>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stateful_cases: Vec<StatefulExecutionCase>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionSubject {
    pub module: String,
    pub function: String,
    pub program_identity: Option<SemanticId>,
    pub program_fingerprint: Option<String>,
    pub function_identity: Option<SemanticId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonStatus {
    EquivalentOverCorpus,
    MismatchDetected,
    InvalidInput,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionMismatch {
    pub case_id: String,
    pub baseline: ExecutionResult,
    pub candidate: ExecutionResult,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionComparison {
    pub schema_version: String,
    pub status: ComparisonStatus,
    pub epistemic_note: String,
    pub corpus_name: String,
    pub corpus_size: usize,
    pub matching_cases: usize,
    pub mismatching_cases: usize,
    pub mismatches_truncated: bool,
    pub baseline: ExecutionSubject,
    pub candidate: ExecutionSubject,
    pub mismatches: Vec<ExecutionMismatch>,
}

impl ExecutionResult {
    fn empty(request: &ExecutionRequest) -> Self {
        Self {
            schema_version: EXECUTION_RESULT_SCHEMA_VERSION.to_owned(),
            status: ExecutionStatus::InvalidRequest,
            target: request.target.clone(),
            program_identity: None,
            program_fingerprint: None,
            function_identity: None,
            returned: Vec::new(),
            steps: 0,
            failure: None,
            trace: Vec::new(),
            trace_truncated: false,
            effects: Vec::new(),
        }
    }

    fn invalid(request: &ExecutionRequest, reason: impl Into<String>) -> Self {
        let mut result = Self::empty(request);
        result.failure = Some(ExecutionFailure {
            identity: None,
            reason: reason.into(),
        });
        result
    }

    fn with_session(
        request: &ExecutionRequest,
        program: &Program,
        function: &Function,
        session: &BodyExecutionSession,
    ) -> Self {
        Self {
            schema_version: EXECUTION_RESULT_SCHEMA_VERSION.to_owned(),
            status: ExecutionStatus::InvalidRequest,
            target: request.target.clone(),
            program_identity: session.program_identity.clone(),
            program_fingerprint: session.program_fingerprint.clone(),
            function_identity: Some(function_id(
                function.identity_namespace(&program.module),
                &function.name,
            )),
            returned: Vec::new(),
            steps: 0,
            failure: None,
            trace: Vec::new(),
            trace_truncated: false,
            effects: Vec::new(),
        }
    }

    fn fail(&mut self, status: ExecutionStatus, identity: Option<SemanticId>, reason: String) {
        self.status = status;
        self.failure = Some(ExecutionFailure { identity, reason });
    }
}

/// Reusable body-execution preparation for a bounded run over one immutable
/// program (issue #112). Program validation, identity, and fingerprint are
/// established once; every (nested) call still runs all request-specific
/// checks. Results are observationally identical to calling [`execute`]
/// once per request.
pub struct BodyExecutionSession<'a> {
    program: BodyProgram<'a>,
    valid: bool,
    program_identity: Option<SemanticId>,
    program_fingerprint: Option<String>,
    process_runtime: crate::process_runtime::ProcessRuntime,
    lifecycle_enabled: bool,
}

enum BodyProgram<'a> {
    Borrowed(&'a Program),
    Shared(Arc<Program>),
}

impl BodyProgram<'_> {
    fn as_ref(&self) -> &Program {
        match self {
            Self::Borrowed(program) => program,
            Self::Shared(program) => program,
        }
    }
}

impl<'a> BodyExecutionSession<'a> {
    pub fn new(program: &'a Program) -> Self {
        Self::prepare(BodyProgram::Borrowed(program))
    }

    /// Own immutable program material alongside its validated preparation,
    /// allowing native verification sessions to retain the body oracle.
    pub fn from_shared(program: Arc<Program>) -> BodyExecutionSession<'static> {
        BodyExecutionSession::prepare(BodyProgram::Shared(program))
    }

    fn prepare(program: BodyProgram<'a>) -> Self {
        let source = program.as_ref();
        let valid = source.validate().valid;
        let (program_identity, program_fingerprint) = if valid {
            (
                source
                    .semantic_identities()
                    .objects
                    .into_iter()
                    .find(|record| record.kind == crate::IdentityKind::Program)
                    .map(|record| record.identity),
                source.content_fingerprint().ok(),
            )
        } else {
            (None, None)
        };
        Self {
            program,
            valid,
            program_identity,
            program_fingerprint,
            process_runtime: crate::process_runtime::ProcessRuntime::new(),
            lifecycle_enabled: true,
        }
    }

    /// Execute one request against the validated program. Nested MNCS calls
    /// share this session's memoized program facts; step budgets, targets,
    /// and argument checks remain per-call.
    pub fn execute(&self, request: &ExecutionRequest) -> ExecutionResult {
        let mut profile = BodyExecutionProfile::new();
        let result = execute_inner(
            self,
            request,
            matches!(request.policy.effects, EffectExecutionPolicy::Record),
            0,
            None,
            None,
            None,
            Vec::new(),
            None,
            &mut profile,
            None,
        );
        profile.emit(request, &result);
        result
    }

    /// Execute with a host-supplied generic provider registry. Provider
    /// admission remains outside the semantic model; this method only makes
    /// the already-admitted typed boundary available to `provider_call`.
    pub fn execute_with_provider(
        &self,
        request: &ExecutionRequest,
        provider_runtime: &dyn ProviderRuntime,
    ) -> ExecutionResult {
        let mut profile = BodyExecutionProfile::new();
        let result = execute_inner(
            self,
            request,
            matches!(request.policy.effects, EffectExecutionPolicy::Record),
            0,
            None,
            None,
            None,
            Vec::new(),
            Some(provider_runtime),
            &mut profile,
            None,
        );
        profile.emit(request, &result);
        result
    }
}

pub fn execute(program: &Program, request: &ExecutionRequest) -> ExecutionResult {
    let mut session = BodyExecutionSession::new(program);
    session.lifecycle_enabled = false;
    session.execute(request)
}

/// Execute one semantic request and retain a bounded, native observation
/// stream.  The semantic result is produced by the same body executor as
/// [`execute`]; the capture policy is never folded into the request and
/// therefore cannot alter the execution subject.
pub fn execute_observed(
    program: &Program,
    request: &ExecutionRequest,
    policy: &ExecutionObservationPolicy,
) -> ObservedExecutionResult {
    let mut session = BodyExecutionSession::new(program);
    session.lifecycle_enabled = false;
    let mut recorder = ObservationRecorder::new(
        session.program_identity.as_ref(),
        session.program_fingerprint.as_deref(),
        request,
        policy.clone(),
    );
    let mut profile = BodyExecutionProfile::new();
    let result = execute_inner(
        &session,
        request,
        matches!(request.policy.effects, EffectExecutionPolicy::Record),
        0,
        Some(&mut recorder),
        None,
        None,
        Vec::new(),
        None,
        &mut profile,
        None,
    );
    if recorder.enabled() {
        let root_frame = recorder.root_frame.clone();
        recorder.record_failure(root_frame.as_ref(), &result);
        if let Some(frame) = root_frame.as_ref() {
            recorder.exit_frame(frame, result.status);
        }
    }
    let observation = recorder.finish(&result);
    profile.emit(request, &result);
    ObservedExecutionResult {
        schema_version: EXECUTION_OBSERVED_SCHEMA_VERSION.to_owned(),
        execution: result,
        observation,
    }
}

fn execute_inner(
    session: &BodyExecutionSession,
    request: &ExecutionRequest,
    record_effects: bool,
    call_depth: u64,
    observer: Option<&mut ObservationRecorder>,
    parent_frame: Option<SemanticId>,
    call_operation: Option<SemanticId>,
    argument_sources: Vec<Option<SemanticId>>,
    provider_runtime: Option<&dyn ProviderRuntime>,
    profile: &mut BodyExecutionProfile,
    trusted_arguments: Option<Vec<bool>>,
) -> ExecutionResult {
    profile.enter(&request.target);
    let result = execute_inner_body(
        session,
        request,
        record_effects,
        call_depth,
        observer,
        parent_frame,
        call_operation,
        argument_sources,
        provider_runtime,
        profile,
        trusted_arguments,
    );
    profile.leave(result.steps);
    result
}

#[allow(clippy::too_many_arguments)]
fn execute_inner_body(
    session: &BodyExecutionSession,
    request: &ExecutionRequest,
    record_effects: bool,
    call_depth: u64,
    mut observer: Option<&mut ObservationRecorder>,
    parent_frame: Option<SemanticId>,
    call_operation: Option<SemanticId>,
    argument_sources: Vec<Option<SemanticId>>,
    provider_runtime: Option<&dyn ProviderRuntime>,
    profile: &mut BodyExecutionProfile,
    trusted_arguments: Option<Vec<bool>>,
) -> ExecutionResult {
    let program = session.program.as_ref();
    if request.schema_version != EXECUTION_REQUEST_SCHEMA_VERSION {
        return ExecutionResult::invalid(
            request,
            format!(
                "unsupported execution request schema {:?}; expected {:?}",
                request.schema_version, EXECUTION_REQUEST_SCHEMA_VERSION
            ),
        );
    }
    if !session.valid {
        return ExecutionResult::invalid(request, "program validation failed");
    }
    // The target may name the program's own module or the home module of
    // any linked declaration: multi-module programs keep per-module
    // identities, and every function is executable at its own address.
    if request.target.module != program.module
        && !program
            .functions
            .iter()
            .any(|function| function.home_module.as_deref() == Some(request.target.module.as_str()))
    {
        return ExecutionResult::invalid(request, "execution target module does not match program");
    }
    if request.step_budget == 0 || request.step_budget > MAX_EXECUTION_BUDGET {
        return ExecutionResult::invalid(
            request,
            format!("step_budget must be between 1 and {MAX_EXECUTION_BUDGET}"),
        );
    }
    if request.call_depth_budget == Some(0) {
        return ExecutionResult::invalid(
            request,
            "call_depth_budget must be at least 1 when present",
        );
    }
    if request.call_depth_budget > Some(crate::MODEL_MAX_CALL_DEPTH) {
        return ExecutionResult::invalid(
            request,
            format!(
                "call_depth_budget must not exceed {}",
                crate::MODEL_MAX_CALL_DEPTH
            ),
        );
    }
    // P1-013: a generic target runs only through an explicit,
    // previously compiled specialization selected by `type_arguments`.
    // Execution never invents an instantiation: host-requested and
    // in-language specializations share one identity by construction.
    let entry_name = match resolve_generic_entry(
        program,
        &request.target.module,
        &request.target.function,
        &request.type_arguments,
    ) {
        Ok(GenericEntryTarget::Concrete { function_name }) => function_name,
        Ok(GenericEntryTarget::Specialization { function_name, .. }) => function_name,
        Err(GenericEntryFailure::NotFound) => {
            return ExecutionResult::invalid(request, "execution target function does not exist");
        }
        Err(failure) => {
            return ExecutionResult::invalid(request, generic_entry_failure_reason(&failure));
        }
    };
    let Some(function) = program.functions.iter().find(|function| {
        function.name == entry_name
            && function.identity_namespace(&program.module) == request.target.module
    }) else {
        return ExecutionResult::invalid(request, "execution target function does not exist");
    };
    let Some(body) = &function.body else {
        return ExecutionResult::invalid(
            request,
            "execution target function has no executable body",
        );
    };
    let namespace = function.identity_namespace(&program.module);
    // RFC 0047 call-depth fuel: every nested call consumes one unit of a
    // budget that defaults to the absolute model cap. Structural recursion
    // is statically terminating, but native-stack recursion still needs
    // deterministic accounting, so exhaustion is a fuel failure, never
    // unbounded host stacking. The check lives at every function entry
    // (including the top level, for hand-built requests) rather than only
    // at call sites.
    let depth_limit = request
        .call_depth_budget
        .unwrap_or(crate::MODEL_MAX_CALL_DEPTH);
    if call_depth > depth_limit {
        let mut exhausted = ExecutionResult::with_session(request, program, function, session);
        exhausted.fail(
            ExecutionStatus::BudgetExhausted,
            None,
            format!("execution call depth {call_depth} exceeded budget {depth_limit}"),
        );
        return exhausted;
    }
    if let Err(reason) = validate_arguments(program, body, request, trusted_arguments.as_deref()) {
        return ExecutionResult::invalid(request, reason);
    }

    let mut result = ExecutionResult::with_session(request, program, function, session);
    let mut values = BTreeMap::new();
    for (index, (parameter, argument)) in body.parameters.iter().zip(&request.arguments).enumerate()
    {
        let trusted = trusted_arguments
            .as_ref()
            .and_then(|arguments| arguments.get(index))
            .copied()
            .unwrap_or(false);
        let normalized = if trusted {
            Some(argument.clone())
        } else {
            normalize_value(program, argument, &parameter.ty)
        };
        let Some(argument) = normalized else {
            return ExecutionResult::invalid(request, "argument could not be normalized");
        };
        values.insert(parameter.id.clone(), argument);
    }
    let reusable_sequence_parameters = body
        .parameters
        .iter()
        .enumerate()
        .filter_map(|(index, parameter)| {
            let already_reusable = trusted_arguments
                .as_ref()
                .and_then(|arguments| arguments.get(index))
                .copied()
                .unwrap_or(false);
            let reusable = already_reusable
                || values
                    .get(&parameter.id)
                    .is_some_and(sequence_validation_work_is_large);
            reusable.then_some(parameter)
        })
        .collect::<Vec<_>>();
    let mut value_types = BTreeMap::new();
    for parameter in &body.parameters {
        value_types.insert(parameter.id.clone(), parameter.ty.clone());
    }
    for block in &body.blocks {
        for parameter in &block.parameters {
            value_types.insert(parameter.id.clone(), parameter.ty.clone());
        }
        for operation in &block.operations {
            for output in &operation.results {
                value_types.insert(output.id.clone(), output.ty.clone());
            }
        }
    }
    let frame_id = observer.as_deref_mut().map(|recorder| {
        recorder.enter_frame(
            &function_id(namespace, &function.name),
            namespace,
            &function.name,
            parent_frame.as_ref(),
            call_operation.as_ref(),
            call_depth,
            &body.parameters,
            &request.arguments,
            &argument_sources,
        )
    });
    let blocks = body
        .blocks
        .iter()
        .map(|block| (block.id.as_str(), block))
        .collect::<BTreeMap<_, _>>();
    let mut current = body.entry.as_str();

    loop {
        let Some(block) = blocks.get(current).copied() else {
            result.fail(
                ExecutionStatus::InvalidRequest,
                None,
                format!("runtime reached unknown block {current:?}"),
            );
            if let Some(recorder) = observer.as_deref_mut() {
                recorder.record_failure(frame_id.as_ref(), &result);
            }
            return result;
        };
        record_trace(
            &mut result,
            program,
            body,
            function,
            block,
            None,
            "block_enter",
        );
        if let Some(recorder) = observer.as_deref_mut() {
            let block_identity = body.block_identity(namespace, &function.name, &block.id);
            recorder.record_block(
                frame_id.as_ref().expect("observed frame exists"),
                &block_identity,
            );
        }
        for operation in &block.operations {
            if !consume_step(&mut result, request.step_budget) {
                result.fail(
                    ExecutionStatus::BudgetExhausted,
                    Some(operation.identity(namespace, &function.name, &block.id)),
                    "execution step budget exhausted".to_owned(),
                );
                return result;
            }
            profile.progress(
                namespace,
                &function.name,
                &block.id,
                call_depth,
                result.steps,
                request.step_budget,
            );
            let identity = operation.identity(namespace, &function.name, &block.id);
            record_trace(
                &mut result,
                program,
                body,
                function,
                block,
                Some(operation),
                "operation",
            );
            let (input_sources, _effect_identity) = if let (Some(recorder), Some(frame)) =
                (observer.as_deref_mut(), frame_id.as_ref())
            {
                let block_identity = body.block_identity(namespace, &function.name, &block.id);
                recorder.operation_inputs(
                    frame,
                    operation,
                    &identity,
                    &values,
                    &value_types,
                    namespace,
                    &function.name,
                    &block.id,
                    &block_identity,
                )
            } else {
                (Vec::new(), None)
            };
            if let Some(stop) = execute_operation(
                session,
                operation,
                &identity,
                &mut values,
                &value_types,
                &mut result,
                request,
                record_effects,
                call_depth,
                frame_id.as_ref(),
                observer.as_deref_mut(),
                &input_sources,
                provider_runtime,
                profile,
                &reusable_sequence_parameters,
            ) {
                if let (Some(recorder), Some(frame)) = (observer.as_deref_mut(), frame_id.as_ref())
                {
                    let block_identity = body.block_identity(namespace, &function.name, &block.id);
                    recorder.operation_result(
                        frame,
                        operation,
                        &identity,
                        &values,
                        &value_types,
                        namespace,
                        &function.name,
                        &block.id,
                        &block_identity,
                        &input_sources,
                        &stop,
                    );
                    recorder.record_failure(Some(frame), &stop);
                }
                return stop;
            }
            if let (Some(recorder), Some(frame)) = (observer.as_deref_mut(), frame_id.as_ref()) {
                recorder.operation_result(
                    frame,
                    operation,
                    &identity,
                    &values,
                    &value_types,
                    namespace,
                    &function.name,
                    &block.id,
                    &body.block_identity(namespace, &function.name, &block.id),
                    &input_sources,
                    &result,
                );
            }
        }
        if !consume_step(&mut result, request.step_budget) {
            result.fail(
                ExecutionStatus::BudgetExhausted,
                None,
                "execution step budget exhausted".to_owned(),
            );
            return result;
        }
        profile.progress(
            namespace,
            &function.name,
            &block.id,
            call_depth,
            result.steps,
            request.step_budget,
        );
        record_trace(
            &mut result,
            program,
            body,
            function,
            block,
            None,
            "terminator",
        );
        match &block.terminator {
            BodyTerminator::Failure { mode } => {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    None,
                    format!("failure terminator reached: {mode:?}"),
                );
                return result;
            }
            BodyTerminator::Return { values: returned } => {
                result.returned = match returned
                    .iter()
                    .map(|value| values.get(value).cloned())
                    .collect::<Option<Vec<_>>>()
                {
                    Some(values) => values,
                    None => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            None,
                            "return referenced an unavailable value".to_owned(),
                        );
                        return result;
                    }
                };
                result.status = ExecutionStatus::Returned;
                if let (Some(recorder), Some(frame)) = (observer.as_deref_mut(), frame_id.as_ref())
                {
                    let returned_refs = returned
                        .iter()
                        .filter_map(|value| recorder.current_reference(frame, value))
                        .collect::<Vec<_>>();
                    recorder.record_return(frame, returned_refs, result.status);
                }
                return result;
            }
            BodyTerminator::Branch { target, arguments } => {
                let incoming = values.clone();
                let incoming_sources = if let (Some(recorder), Some(frame)) =
                    (observer.as_deref(), frame_id.as_ref())
                {
                    arguments
                        .iter()
                        .map(|argument| recorder.current_reference(frame, argument))
                        .collect::<Vec<_>>()
                } else {
                    Vec::new()
                };
                if !assign_block_arguments(&blocks, target, arguments, &incoming, &mut values) {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        None,
                        "branch arguments did not match target parameters".to_owned(),
                    );
                    return result;
                }
                if let (Some(recorder), Some(frame), Some(target_block)) = (
                    observer.as_deref_mut(),
                    frame_id.as_ref(),
                    blocks.get(target.as_str()),
                ) {
                    recorder.record_block_arguments(
                        frame,
                        namespace,
                        &function.name,
                        target_block,
                        &values,
                        &incoming_sources,
                        &value_types,
                    );
                }
                current = target;
            }
            BodyTerminator::ConditionalBranch {
                condition,
                then_target,
                then_arguments,
                else_target,
                else_arguments,
            } => {
                let Some(ExecutionValue::Boolean { value }) = values.get(condition) else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        None,
                        "conditional branch did not receive a boolean value".to_owned(),
                    );
                    return result;
                };
                let (target, arguments) = if *value {
                    (then_target, then_arguments)
                } else {
                    (else_target, else_arguments)
                };
                let incoming = values.clone();
                let incoming_sources = if let (Some(recorder), Some(frame)) =
                    (observer.as_deref(), frame_id.as_ref())
                {
                    arguments
                        .iter()
                        .map(|argument| recorder.current_reference(frame, argument))
                        .collect::<Vec<_>>()
                } else {
                    Vec::new()
                };
                if !assign_block_arguments(&blocks, target, arguments, &incoming, &mut values) {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        None,
                        "conditional branch arguments did not match target parameters".to_owned(),
                    );
                    return result;
                }
                if let (Some(recorder), Some(frame), Some(target_block)) = (
                    observer.as_deref_mut(),
                    frame_id.as_ref(),
                    blocks.get(target.as_str()),
                ) {
                    recorder.record_block_arguments(
                        frame,
                        namespace,
                        &function.name,
                        target_block,
                        &values,
                        &incoming_sources,
                        &value_types,
                    );
                }
                current = target;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_operation(
    session: &BodyExecutionSession,
    operation: &BodyOperation,
    identity: &SemanticId,
    values: &mut BTreeMap<String, ExecutionValue>,
    value_types: &BTreeMap<String, BodyType>,
    result: &mut ExecutionResult,
    request: &ExecutionRequest,
    record_effects: bool,
    call_depth: u64,
    frame: Option<&SemanticId>,
    mut observer: Option<&mut ObservationRecorder>,
    input_sources: &[Option<SemanticId>],
    provider_runtime: Option<&dyn ProviderRuntime>,
    profile: &mut BodyExecutionProfile,
    reusable_sequence_parameters: &[&BodyParameter],
) -> Option<ExecutionResult> {
    let program = session.program.as_ref();
    match &operation.kind {
        BodyOperationKind::Constant { value, ty } => {
            let Some(value) = constant_value(*value, ty) else {
                result.fail(
                    ExecutionStatus::Unsupported,
                    Some(identity.clone()),
                    "constant type or value is outside the reference subset".to_owned(),
                );
                return Some(result.clone());
            };
            values.insert(operation.results[0].id.clone(), value);
        }
        BodyOperationKind::RecordConstruct {
            type_identity,
            field_names,
        } => {
            let mut fields = Vec::new();
            for (name, operand) in field_names.iter().zip(&operation.operands) {
                match values.get(operand) {
                    Some(value) => fields.push((name.clone(), value.clone())),
                    None => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            Some(identity.clone()),
                            "record construction operand was unavailable".to_owned(),
                        );
                        return Some(result.clone());
                    }
                }
            }
            let output = operation.results.first()?;
            values.insert(
                output.id.clone(),
                ExecutionValue::Record {
                    type_identity: type_identity.clone(),
                    name: output.ty.semantic_name(),
                    fields: fields.into(),
                },
            );
        }
        BodyOperationKind::RecordProject { field, .. } => {
            let operand = operation.operands.first()?;
            match values.get(operand) {
                Some(ExecutionValue::Record { fields, .. }) => {
                    match fields.iter().find(|(name, _)| name == field) {
                        Some((_, value)) => {
                            if let Some(output) = operation.results.first() {
                                values.insert(output.id.clone(), value.clone());
                            }
                        }
                        None => {
                            result.fail(
                                ExecutionStatus::InvalidRequest,
                                Some(identity.clone()),
                                format!("record has no field {field:?}"),
                            );
                            return Some(result.clone());
                        }
                    }
                }
                _ => {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "record projection operand is not a record value".to_owned(),
                    );
                    return Some(result.clone());
                }
            }
        }
        BodyOperationKind::Integer {
            operator,
            operand_type,
            intent,
        } => {
            let Some((left, right)) = integer_operands(operation, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "integer operation operands were unavailable".to_owned(),
                );
                return Some(result.clone());
            };
            if !integer_operator_supported(operator, *intent) {
                result.fail(
                    ExecutionStatus::Unsupported,
                    Some(identity.clone()),
                    format!("unsupported integer operator or intent {operator:?}/{intent:?}"),
                );
                return Some(result.clone());
            }
            let Some(value) = evaluate_integer(operator, *operand_type, *intent, left, right)
            else {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    Some(identity.clone()),
                    format!("integer {operator} overflow or did not produce a value"),
                );
                return Some(result.clone());
            };
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Integer {
                    value,
                    ty: match &operation.results[0].ty {
                        BodyType::Integer(ty) => *ty,
                        _ => *operand_type,
                    },
                },
            );
        }
        BodyOperationKind::IntegerCompare {
            predicate,
            operand_type,
        } => {
            let Some((left, right)) = integer_operands(operation, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "integer comparison operands were unavailable".to_owned(),
                );
                return Some(result.clone());
            };
            let Some(value) = compare_integers(predicate, *operand_type, left, right) else {
                result.fail(
                    ExecutionStatus::Unsupported,
                    Some(identity.clone()),
                    format!("unsupported integer comparison predicate {predicate:?}"),
                );
                return Some(result.clone());
            };
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Boolean { value },
            );
        }
        BodyOperationKind::FloatConstant { bits, ty } => {
            if !ty.is_supported() {
                result.fail(
                    ExecutionStatus::Unsupported,
                    Some(identity.clone()),
                    "only binary64 float constants are supported".to_owned(),
                );
                return Some(result.clone());
            }
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Float {
                    bits: *bits,
                    ty: *ty,
                },
            );
        }
        BodyOperationKind::Float { operator } => {
            let Some((left, right)) = float_operands(operation, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "float operation operands were unavailable or not float values".to_owned(),
                );
                return Some(result.clone());
            };
            let Some(value) = evaluate_float(operator, left, right) else {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    Some(identity.clone()),
                    format!("float {operator} trapped on a non-finite input or result"),
                );
                return Some(result.clone());
            };
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Float {
                    bits: value.to_bits(),
                    ty: FloatType::f64(),
                },
            );
        }
        BodyOperationKind::FloatCompare { predicate } => {
            let Some((left, right)) = float_operands(operation, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "float comparison operands were unavailable or not float values".to_owned(),
                );
                return Some(result.clone());
            };
            if !left.is_finite() || !right.is_finite() {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    Some(identity.clone()),
                    "float comparison trapped on a non-finite input".to_owned(),
                );
                return Some(result.clone());
            }
            let Some(value) = compare_floats(predicate, left, right) else {
                result.fail(
                    ExecutionStatus::Unsupported,
                    Some(identity.clone()),
                    format!("unsupported float comparison predicate {predicate:?}"),
                );
                return Some(result.clone());
            };
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Boolean { value },
            );
        }
        BodyOperationKind::FloatIntrinsic { function } => {
            let Some(input) = float_operand(operation, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "float intrinsic operand was unavailable or not a float value".to_owned(),
                );
                return Some(result.clone());
            };
            if !input.is_finite() {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    Some(identity.clone()),
                    format!("float {function} trapped on a non-finite input"),
                );
                return Some(result.clone());
            }
            // Same-process libm: the reference evaluation every backend
            // must agree with bit-exactly.
            let value = match function.as_str() {
                "sin" => input.sin(),
                "cos" => input.cos(),
                // Exact IEEE-754 negation (total on finite inputs;
                // non-finite inputs already trapped above).
                "neg" => -input,
                _ => {
                    result.fail(
                        ExecutionStatus::Unsupported,
                        Some(identity.clone()),
                        format!("unsupported float intrinsic {function:?}"),
                    );
                    return Some(result.clone());
                }
            };
            if !value.is_finite() {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    Some(identity.clone()),
                    format!("float {function} trapped on a non-finite result"),
                );
                return Some(result.clone());
            }
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Float {
                    bits: value.to_bits(),
                    ty: FloatType::f64(),
                },
            );
        }
        BodyOperationKind::BooleanOp { operator } => {
            let Some((left, right)) = boolean_operands(operation, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "boolean operation operands were unavailable or not boolean".to_owned(),
                );
                return Some(result.clone());
            };
            let value = match operator.as_str() {
                "and" => left && right,
                "or" => left || right,
                _ => {
                    result.fail(
                        ExecutionStatus::Unsupported,
                        Some(identity.clone()),
                        format!("unsupported boolean operator {operator:?}"),
                    );
                    return Some(result.clone());
                }
            };
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Boolean { value },
            );
        }
        BodyOperationKind::BooleanCompare { predicate } => {
            let Some((left, right)) = boolean_operands(operation, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "boolean comparison operands were unavailable or not boolean".to_owned(),
                );
                return Some(result.clone());
            };
            let value = match predicate.as_str() {
                "eq" => left == right,
                "ne" => left != right,
                _ => {
                    result.fail(
                        ExecutionStatus::Unsupported,
                        Some(identity.clone()),
                        format!("unsupported boolean comparison predicate {predicate:?}"),
                    );
                    return Some(result.clone());
                }
            };
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Boolean { value },
            );
        }
        BodyOperationKind::BooleanNot => {
            let [input] = operation.operands.as_slice() else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "boolean negation requires one operand".to_owned(),
                );
                return Some(result.clone());
            };
            let Some(ExecutionValue::Boolean { value }) = values.get(input) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "boolean negation operand was unavailable or not boolean".to_owned(),
                );
                return Some(result.clone());
            };
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Boolean { value: !value },
            );
        }
        BodyOperationKind::ByteBitwise { operator } => {
            let Some((left, right)) = byte_operands(operation, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "byte bitwise operands were unavailable or not byte values".to_owned(),
                );
                return Some(result.clone());
            };
            let Some(value) = evaluate_byte_bitwise(operator, left, right) else {
                result.fail(
                    ExecutionStatus::Unsupported,
                    Some(identity.clone()),
                    format!("unsupported byte bitwise operator {operator:?}"),
                );
                return Some(result.clone());
            };
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Byte { value },
            );
        }
        BodyOperationKind::ByteShift { operator } => {
            let Some((byte, count)) = byte_shift_operands(operation, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "byte shift operands were unavailable or mistyped".to_owned(),
                );
                return Some(result.clone());
            };
            let Some(value) = evaluate_byte_shift(operator, byte, count) else {
                result.fail(
                    ExecutionStatus::Unsupported,
                    Some(identity.clone()),
                    format!("unsupported byte shift operator {operator:?}"),
                );
                return Some(result.clone());
            };
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Byte { value },
            );
        }
        BodyOperationKind::ByteSequenceCompare { predicate } => {
            let compared = match operation.operands.as_slice() {
                [a, b] => values
                    .get(a)
                    .zip(values.get(b))
                    .and_then(|(a, b)| compare_byte_sequences(predicate, a, b)),
                _ => None,
            };
            let Some(value) = compared else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "invalid byte sequence comparison".to_owned(),
                );
                return Some(result.clone());
            };
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Boolean { value },
            );
        }
        BodyOperationKind::ByteCompare { predicate } => {
            let Some((left, right)) = byte_operands(operation, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "byte comparison operands were unavailable or not byte values".to_owned(),
                );
                return Some(result.clone());
            };
            let Some(value) = compare_bytes(predicate, left, right) else {
                result.fail(
                    ExecutionStatus::Unsupported,
                    Some(identity.clone()),
                    format!("unsupported byte comparison predicate {predicate:?}"),
                );
                return Some(result.clone());
            };
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Boolean { value },
            );
        }
        BodyOperationKind::Convert { from, to } => {
            let Some(operand_value) = operation
                .operands
                .first()
                .and_then(|operand| values.get(operand))
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "conversion operand was unavailable".to_owned(),
                );
                return Some(result.clone());
            };
            match convert_scalar_value(operand_value, from, to) {
                Ok(converted) => {
                    values.insert(operation.results[0].id.clone(), converted);
                }
                Err(ExecutionStatus::RuntimeFailure) => {
                    result.fail(
                        ExecutionStatus::RuntimeFailure,
                        Some(identity.clone()),
                        "float conversion trapped on a non-finite or out-of-range input".to_owned(),
                    );
                    return Some(result.clone());
                }
                Err(_) => {
                    result.fail(
                        ExecutionStatus::Unsupported,
                        Some(identity.clone()),
                        "conversion operands do not match the declared conversion".to_owned(),
                    );
                    return Some(result.clone());
                }
            }
        }
        BodyOperationKind::SequenceConstruct { length, .. } => {
            let mut element_values = Vec::with_capacity(operation.operands.len());
            for operand in &operation.operands {
                match values.get(operand) {
                    Some(value) => element_values.push(value.clone()),
                    None => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            Some(identity.clone()),
                            "sequence construction operand was unavailable".to_owned(),
                        );
                        return Some(result.clone());
                    }
                }
            }
            if element_values.len() != *length as usize {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "sequence construction element count does not match the declared length"
                        .to_owned(),
                );
                return Some(result.clone());
            }
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Sequence {
                    values: element_values.into(),
                },
            );
        }
        BodyOperationKind::VectorConstruct { lanes, .. } => {
            let Some(vector) = collect_operands(operation, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "vector construction operand was unavailable".to_owned(),
                );
                return Some(result.clone());
            };
            if vector.len() != *lanes as usize {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "vector construction lane count mismatch".to_owned(),
                );
                return Some(result.clone());
            }
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Vector {
                    values: vector.into(),
                },
            );
        }
        BodyOperationKind::VectorSplat { lanes, .. } => {
            let Some(value) = values
                .get(operation.operands.first().unwrap_or(&String::new()))
                .cloned()
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "vector splat operand was unavailable".to_owned(),
                );
                return Some(result.clone());
            };
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Vector {
                    values: vec![value; *lanes as usize].into(),
                },
            );
        }
        BodyOperationKind::VectorExtract {
            lanes, evidence, ..
        } => {
            let Some(ExecutionValue::Vector { values: vector }) =
                values.get(operation.operands.first().unwrap_or(&String::new()))
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "vector extraction operand was unavailable".to_owned(),
                );
                return Some(result.clone());
            };
            let Some(index) = integer_operand(operation, values, 1) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "vector lane index was unavailable".to_owned(),
                );
                return Some(result.clone());
            };
            if index < 0 || index as u128 >= u128::from(*lanes) {
                let status = if matches!(evidence, BoundsEvidence::RuntimeChecked { .. }) {
                    ExecutionStatus::RuntimeFailure
                } else {
                    ExecutionStatus::InvalidRequest
                };
                result.fail(
                    status,
                    Some(identity.clone()),
                    "vector lane index is out of bounds".to_owned(),
                );
                return Some(result.clone());
            }
            values.insert(
                operation.results[0].id.clone(),
                vector[index as usize].clone(),
            );
        }
        BodyOperationKind::VectorReplace {
            lanes, evidence, ..
        } => {
            let Some(ExecutionValue::Vector { values: source }) =
                values.get(operation.operands.first().unwrap_or(&String::new()))
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "vector replacement source was unavailable".to_owned(),
                );
                return Some(result.clone());
            };
            let Some(index) = integer_operand(operation, values, 1) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "vector lane index was unavailable".to_owned(),
                );
                return Some(result.clone());
            };
            let Some(element) = values
                .get(operation.operands.get(2).unwrap_or(&String::new()))
                .cloned()
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "vector replacement element was unavailable".to_owned(),
                );
                return Some(result.clone());
            };
            if index < 0 || index as u128 >= u128::from(*lanes) {
                let status = if matches!(evidence, BoundsEvidence::RuntimeChecked { .. }) {
                    ExecutionStatus::RuntimeFailure
                } else {
                    ExecutionStatus::InvalidRequest
                };
                result.fail(
                    status,
                    Some(identity.clone()),
                    "vector lane index is out of bounds".to_owned(),
                );
                return Some(result.clone());
            }
            let mut updated = source.as_ref().clone();
            updated[index as usize] = element;
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Vector {
                    values: updated.into(),
                },
            );
        }
        BodyOperationKind::VectorBinary {
            operator,
            element_type,
            intent,
            ..
        } => {
            let Some((left, right)) = vector_operands(operation, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "vector binary operands were unavailable".to_owned(),
                );
                return Some(result.clone());
            };
            let Some(produced) =
                evaluate_vector_binary(operator, element_type, *intent, left, right)
            else {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    Some(identity.clone()),
                    "vector arithmetic failed in at least one lane".to_owned(),
                );
                return Some(result.clone());
            };
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Vector {
                    values: produced.into(),
                },
            );
        }
        BodyOperationKind::VectorCompare {
            predicate,
            element_type,
            ..
        } => {
            let Some((left, right)) = vector_operands(operation, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "vector comparison operands were unavailable".to_owned(),
                );
                return Some(result.clone());
            };
            let Some(lanes) = evaluate_vector_compare(predicate, element_type, left, right) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "vector comparison operands violated their element type".to_owned(),
                );
                return Some(result.clone());
            };
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Mask {
                    lanes: lanes.into(),
                },
            );
        }
        BodyOperationKind::MaskBinary { operator, .. } => {
            let Some((left, right)) = mask_operands(operation, values) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "mask operands were unavailable".to_owned(),
                );
                return Some(result.clone());
            };
            let lanes = left
                .iter()
                .zip(right)
                .map(|(left, right)| match operator.as_str() {
                    "and" => *left && *right,
                    "or" => *left || *right,
                    _ => *left != *right,
                })
                .collect::<Vec<_>>()
                .into();
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Mask { lanes },
            );
        }
        BodyOperationKind::MaskNot { .. } => {
            let Some(ExecutionValue::Mask { lanes }) =
                values.get(operation.operands.first().unwrap_or(&String::new()))
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "mask not operand was unavailable".to_owned(),
                );
                return Some(result.clone());
            };
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Mask {
                    lanes: lanes.iter().map(|lane| !lane).collect::<Vec<_>>().into(),
                },
            );
        }
        BodyOperationKind::MaskReduce { operator, .. } => {
            let Some(ExecutionValue::Mask { lanes }) =
                values.get(operation.operands.first().unwrap_or(&String::new()))
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "mask reduction operand was unavailable".to_owned(),
                );
                return Some(result.clone());
            };
            let value = match operator.as_str() {
                "any" => lanes.iter().any(|lane| *lane),
                "all" => lanes.iter().all(|lane| *lane),
                _ => !lanes.iter().any(|lane| *lane),
            };
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Boolean { value },
            );
        }
        BodyOperationKind::VectorReduce {
            operator,
            element_type,
            intent,
            ..
        } => {
            let Some(ExecutionValue::Vector { values: lanes }) =
                values.get(operation.operands.first().unwrap_or(&String::new()))
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "vector reduction operand was unavailable".to_owned(),
                );
                return Some(result.clone());
            };
            let Some(value) = evaluate_vector_reduce(operator, element_type, *intent, lanes) else {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    Some(identity.clone()),
                    "vector reduction failed".to_owned(),
                );
                return Some(result.clone());
            };
            values.insert(operation.results[0].id.clone(), value);
        }
        BodyOperationKind::Select { operand_type: _ } => {
            let Some(condition) = values.get(operation.operands.first().unwrap_or(&String::new()))
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "selection condition was unavailable".to_owned(),
                );
                return Some(result.clone());
            };
            if let ExecutionValue::Mask { lanes } = condition {
                let Some(ExecutionValue::Vector { values: true_lanes }) =
                    values.get(&operation.operands[1])
                else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "masked selection true candidate was not a vector".to_owned(),
                    );
                    return Some(result.clone());
                };
                let Some(ExecutionValue::Vector {
                    values: false_lanes,
                }) = values.get(&operation.operands[2])
                else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "masked selection false candidate was not a vector".to_owned(),
                    );
                    return Some(result.clone());
                };
                if lanes.len() != true_lanes.len() || lanes.len() != false_lanes.len() {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "masked selection lane count mismatch".to_owned(),
                    );
                    return Some(result.clone());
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
                    .collect::<Vec<_>>()
                    .into();
                values.insert(
                    operation.results[0].id.clone(),
                    ExecutionValue::Vector { values: selected },
                );
                return None;
            }
            let ExecutionValue::Boolean { value: chosen_true } = condition else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "selection condition was neither bool nor mask".to_owned(),
                );
                return Some(result.clone());
            };
            // Both candidates are read as values; neither branch "executes".
            // This is the semantic distinction a branchless realization
            // preserves at the machine level.
            let candidate_index = if *chosen_true { 1 } else { 2 };
            let Some(selected) = values.get(
                operation
                    .operands
                    .get(candidate_index)
                    .unwrap_or(&String::new()),
            ) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "selection candidate was unavailable".to_owned(),
                );
                return Some(result.clone());
            };
            let selected = selected.clone();
            values.insert(operation.results[0].id.clone(), selected);
        }
        BodyOperationKind::SequenceReplace {
            element_type: _,
            bound,
            evidence,
        } => {
            let SequenceBound::Exact(length) = bound else {
                result.fail(
                    ExecutionStatus::Unsupported,
                    Some(identity.clone()),
                    "functional sequence update requires an exact bound".to_owned(),
                );
                return Some(result.clone());
            };
            let Some(source) = sequence_operand(operation, values, 0) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "functional update source was unavailable or not a sequence".to_owned(),
                );
                return Some(result.clone());
            };
            let source = source.to_vec();
            let Some(index) = integer_operand(operation, values, 1) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "functional update index was unavailable or not a u64 value".to_owned(),
                );
                return Some(result.clone());
            };
            let Some(element) = values.get(operation.operands.get(2).unwrap_or(&String::new()))
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "functional update element was unavailable".to_owned(),
                );
                return Some(result.clone());
            };
            let element = element.clone();
            if index < 0 || index as u128 >= u128::from(*length) {
                match evidence {
                    BoundsEvidence::RuntimeChecked { .. } => {
                        result.fail(
                            ExecutionStatus::RuntimeFailure,
                            Some(identity.clone()),
                            format!("functional update index {index} is outside the exact bound {length}"),
                        );
                    }
                    _ => {
                        result.fail(
                            ExecutionStatus::RuntimeFailure,
                            Some(identity.clone()),
                            format!("statically established update index {index} violated the declared bound; elaboration invariant broken"),
                        );
                    }
                }
                return Some(result.clone());
            }
            let mut updated = source;
            updated[index as usize] = element;
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Sequence {
                    values: updated.into(),
                },
            );
        }
        BodyOperationKind::BoundCheck { .. } => {
            let Some(sequence) = sequence_operand(operation, values, 0) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "checked-index sequence was unavailable or not a sequence".to_owned(),
                );
                return Some(result.clone());
            };
            let Some(index) = integer_operand(operation, values, 1) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "checked-index candidate was unavailable or not u64".to_owned(),
                );
                return Some(result.clone());
            };
            // The retained check: discharge never removes it, it only moves
            // the proof obligation into this operation's own semantics.
            if index < 0 || index as u128 >= sequence.len() as u128 {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    Some(identity.clone()),
                    format!(
                        "checked index {index} escapes the sequence length {}",
                        sequence.len()
                    ),
                );
                return Some(result.clone());
            }
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Integer {
                    value: index,
                    ty: IntegerType {
                        bits: 64,
                        signed: false,
                    },
                },
            );
        }
        BodyOperationKind::SequenceCopy {
            element_type: _,
            dst_bound,
            src_bound: _,
            evidence,
        } => {
            let SequenceBound::Exact(dst_length) = dst_bound else {
                result.fail(
                    ExecutionStatus::Unsupported,
                    Some(identity.clone()),
                    "functional span copy requires an exact-bound destination".to_owned(),
                );
                return Some(result.clone());
            };
            let Some(destination) = sequence_operand(operation, values, 0) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "span copy destination was unavailable or not a sequence".to_owned(),
                );
                return Some(result.clone());
            };
            let destination = destination.to_vec();
            let Some(source) = sequence_operand(operation, values, 2) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "span copy source was unavailable or not a sequence".to_owned(),
                );
                return Some(result.clone());
            };
            let source = source.to_vec();
            let (Some(dst_at), Some(src_at), Some(len)) = (
                integer_operand(operation, values, 1),
                integer_operand(operation, values, 3),
                integer_operand(operation, values, 4),
            ) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "span copy offsets or length were unavailable or not u64 values".to_owned(),
                );
                return Some(result.clone());
            };
            // Checked u64 window arithmetic first: a wrapping offset sum is
            // a range failure, never an address computation.
            let windows_valid = [dst_at, src_at, len].iter().all(|v| *v >= 0)
                && (dst_at as u128) + (len as u128) <= u128::from(*dst_length)
                && (src_at as u128) + (len as u128) <= source.len() as u128;
            if !windows_valid {
                match evidence {
                    BoundsEvidence::RuntimeChecked { .. } => {
                        result.fail(
                            ExecutionStatus::RuntimeFailure,
                            Some(identity.clone()),
                            format!(
                                "span copy range (dst_at {dst_at}, src_at {src_at}, len {len}) exceeds dst bound {dst_length} or src length {}",
                                source.len()
                            ),
                        );
                    }
                    _ => {
                        result.fail(
                            ExecutionStatus::RuntimeFailure,
                            Some(identity.clone()),
                            "statically established span copy range violated the declared bounds; elaboration invariant broken".to_owned(),
                        );
                    }
                }
                return Some(result.clone());
            }
            let mut updated = destination;
            updated[(dst_at as usize)..((dst_at as usize) + (len as usize))]
                .clone_from_slice(&source[(src_at as usize)..((src_at as usize) + (len as usize))]);
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Sequence {
                    values: updated.into(),
                },
            );
        }
        BodyOperationKind::SequenceProject { bound: _, evidence } => {
            let Some(sequence_value) = sequence_operand(operation, values, 0) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "sequence projection operand was unavailable or not a sequence".to_owned(),
                );
                return Some(result.clone());
            };
            let Some(index) = integer_operand(operation, values, 1) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "sequence index operand was unavailable or not a u64".to_owned(),
                );
                return Some(result.clone());
            };
            if !(0..=u64::MAX as i128).contains(&index) {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "sequence index is outside the u64 domain".to_owned(),
                );
                return Some(result.clone());
            }
            let length = sequence_value.len() as u128;
            let index = index as u128;
            match evidence {
                BoundsEvidence::StaticExact
                | BoundsEvidence::TraversalDomain
                | BoundsEvidence::CheckedBound => {
                    // The evidence claims validity; a violation would be a
                    // compiler defect, so fail closed without pretending it
                    // was a runtime check. CheckedBound joins this arm: the
                    // retained check lives in the bound-check operation, so
                    // a violation here means the linkage broke upstream.
                    if index >= length {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            Some(identity.clone()),
                            "statically established sequence bounds were violated".to_owned(),
                        );
                        return Some(result.clone());
                    }
                }
                BoundsEvidence::RuntimeChecked { failure: _ } => {
                    if index >= length {
                        result.fail(
                            ExecutionStatus::RuntimeFailure,
                            Some(identity.clone()),
                            "sequence index out of bounds".to_owned(),
                        );
                        return Some(result.clone());
                    }
                }
            }
            if let Some(value) = sequence_value.get(index as usize) {
                values.insert(operation.results[0].id.clone(), value.clone());
            }
        }
        BodyOperationKind::SequenceLength { bound: _ } => {
            let Some(sequence_value) = sequence_operand(operation, values, 0) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "length observation operand was unavailable or not a sequence".to_owned(),
                );
                return Some(result.clone());
            };
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Integer {
                    value: sequence_value.len() as i128,
                    ty: IntegerType {
                        bits: 64,
                        signed: false,
                    },
                },
            );
        }
        BodyOperationKind::ViewConstruct {
            source_bound: _,
            view_bound,
        } => {
            let SequenceBound::UpTo(capacity) = view_bound else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "view construction must produce an UpTo-bounded view".to_owned(),
                );
                return Some(result.clone());
            };
            let Some(source) = sequence_operand(operation, values, 0) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "view construction source was unavailable or not a sequence".to_owned(),
                );
                return Some(result.clone());
            };
            let (Some(start), Some(end)) = (
                integer_operand(operation, values, 1),
                integer_operand(operation, values, 2),
            ) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "view range endpoints were unavailable or not u64 values".to_owned(),
                );
                return Some(result.clone());
            };
            if start < 0 || end < 0 || end < start {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    Some(identity.clone()),
                    "view range is not a valid half-open range".to_owned(),
                );
                return Some(result.clone());
            }
            if end as u128 > source.len() as u128 {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    Some(identity.clone()),
                    "view range end exceeds the source length".to_owned(),
                );
                return Some(result.clone());
            }
            if (end - start) as u128 > u128::from(*capacity) {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    Some(identity.clone()),
                    "view range exceeds the declared view capacity".to_owned(),
                );
                return Some(result.clone());
            }
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Sequence {
                    values: source[start as usize..end as usize].to_vec().into(),
                },
            );
        }
        BodyOperationKind::ViewNarrow {
            source_cap: _,
            new_cap,
        } => {
            let Some(source) = sequence_operand(operation, values, 0) else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "view narrowing source was unavailable or not a sequence".to_owned(),
                );
                return Some(result.clone());
            };
            // Materialized views carry their runtime length directly: the
            // narrow succeeds exactly when the live span fits the new
            // capacity, and the value passes through untouched.
            if source.len() as u128 > u128::from(*new_cap) {
                result.fail(
                    ExecutionStatus::RuntimeFailure,
                    Some(identity.clone()),
                    format!(
                        "view span {} exceeds the narrowed capacity {new_cap}",
                        source.len()
                    ),
                );
                return Some(result.clone());
            }
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Sequence {
                    values: source.to_vec().into(),
                },
            );
        }
        BodyOperationKind::FiniteConstruct {
            type_identity,
            variant_identity,
            discriminant,
            payload_fields,
        } => {
            // Payload values arrive in canonical field order via operands.
            let mut payload = Vec::new();
            let mut valid = true;
            for (index, field) in payload_fields.iter().enumerate() {
                match operation
                    .operands
                    .get(index)
                    .and_then(|operand| values.get(operand))
                {
                    Some(value) => payload.push((field.clone(), value.clone())),
                    None => valid = false,
                }
            }
            if !valid || operation.operands.len() != payload_fields.len() {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "finite constructor payload operand was unavailable".to_owned(),
                );
                return Some(result.clone());
            }
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Finite {
                    type_identity: type_identity.clone(),
                    variant_identity: variant_identity.clone(),
                    discriminant: *discriminant,
                    payload: payload.into(),
                },
            );
        }
        BodyOperationKind::FinitePayloadProject {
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
            }) = operation
                .operands
                .first()
                .and_then(|operand| values.get(operand))
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "payload projection operand was unavailable or not a finite value".to_owned(),
                );
                return Some(result.clone());
            };
            if actual_type != type_identity
                || actual_variant != variant_identity
                || actual_discriminant != discriminant
                || !valid_finite_value(program, actual_type, actual_variant, *actual_discriminant)
            {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "payload projection operand has an invalid type/variant/discriminant"
                        .to_owned(),
                );
                return Some(result.clone());
            }
            match payload.iter().find(|(name, _)| name == field) {
                Some((_, value)) => {
                    values.insert(operation.results[0].id.clone(), value.clone());
                }
                None => {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        format!("payload projection field {field:?} was not carried by the value"),
                    );
                    return Some(result.clone());
                }
            }
        }
        BodyOperationKind::FiniteIsVariant {
            type_identity,
            variant_identity,
            discriminant,
        } => {
            let Some(ExecutionValue::Finite {
                type_identity: actual_type,
                variant_identity: actual_variant,
                discriminant: actual_discriminant,
                ..
            }) = operation
                .operands
                .first()
                .and_then(|operand| values.get(operand))
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "finite variant test operand was unavailable".to_owned(),
                );
                return Some(result.clone());
            };
            if actual_type != type_identity
                || !valid_finite_value(program, actual_type, actual_variant, *actual_discriminant)
            {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "finite value has an invalid type/variant/discriminant".to_owned(),
                );
                return Some(result.clone());
            }
            values.insert(
                operation.results[0].id.clone(),
                ExecutionValue::Boolean {
                    value: actual_variant == variant_identity
                        && actual_discriminant == discriminant,
                },
            );
        }
        BodyOperationKind::Call {
            function,
            function_name,
            ..
        } => {
            let Some(arguments) = operation
                .operands
                .iter()
                .map(|operand| values.get(operand).cloned())
                .collect::<Option<Vec<_>>>()
            else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "call operands were unavailable".to_owned(),
                );
                return Some(result.clone());
            };
            let remaining = request.step_budget.saturating_sub(result.steps);
            if remaining == 0 {
                result.fail(
                    ExecutionStatus::BudgetExhausted,
                    Some(identity.clone()),
                    "execution step budget exhausted before call".to_owned(),
                );
                return Some(result.clone());
            }
            // Most calls are small scalars or small aggregates. Check the
            // cheap source-side size gate first so those calls do not need a
            // callee signature lookup or trusted-argument bitmap.
            let target_function = program.functions.iter().find(|candidate| {
                function_id(
                    candidate.identity_namespace(&program.module),
                    &candidate.name,
                ) == *function
            });
            let trusted_arguments = if reusable_sequence_parameters.is_empty() {
                None
            } else {
                let target_parameters = target_function
                    .and_then(|candidate| candidate.body.as_ref())
                    .map(|body| body.parameters.as_slice())
                    .unwrap_or(&[]);
                let mut trusted_arguments = vec![false; operation.operands.len()];
                for (index, operand) in operation.operands.iter().enumerate() {
                    if reusable_sequence_parameters
                        .iter()
                        .any(|parameter| parameter.id == *operand)
                    {
                        let target_type =
                            target_parameters.get(index).map(|parameter| &parameter.ty);
                        if argument_validation_can_be_reused(
                            operand,
                            value_types.get(operand),
                            target_type,
                            reusable_sequence_parameters,
                        ) {
                            trusted_arguments[index] = true;
                        }
                    }
                }
                trusted_arguments
                    .iter()
                    .any(|trusted| *trusted)
                    .then_some(trusted_arguments)
            };
            let nested_request = ExecutionRequest {
                schema_version: request.schema_version.clone(),
                target: {
                    ExecutionTarget {
                        module: target_function
                            .map(|candidate| {
                                candidate.identity_namespace(&program.module).to_owned()
                            })
                            .unwrap_or_else(|| request.target.module.clone()),
                        function: target_function
                            .map(|candidate| candidate.name.clone())
                            .unwrap_or_else(|| {
                                function_name
                                    .rsplit('.')
                                    .next()
                                    .unwrap_or(function_name)
                                    .to_owned()
                            }),
                    }
                },
                arguments,
                // Nested callees are specialization-rewritten concrete
                // targets, never host-selected instantiations: a nested
                // call that still names a generic template fails closed
                // in the uniform refusal below instead of inheriting the
                // outer request's arguments.
                type_arguments: Vec::new(),
                step_budget: remaining,
                policy: request.policy.clone(),
                // Authority flows explicitly to callees within one
                // execution: nested calls inherit the request's grants,
                // still bounded and still matched by capability name.
                host_grants: request.host_grants.clone(),
                // Depth fuel flows the same way: nested calls inherit the
                // request's budget while the depth grows by one (RFC 0047).
                call_depth_budget: request.call_depth_budget,
            };
            let nested = execute_inner(
                session,
                &nested_request,
                record_effects,
                call_depth + 1,
                observer.as_deref_mut(),
                frame.cloned(),
                Some(identity.clone()),
                input_sources.to_vec(),
                provider_runtime,
                profile,
                trusted_arguments,
            );
            if let (Some(recorder), Some(parent)) = (observer.as_deref_mut(), frame) {
                if let Some(child) = recorder.child_frame(parent, identity) {
                    recorder.record_failure(Some(&child), &nested);
                    recorder.exit_frame(&child, nested.status);
                }
            }
            let trace_offset = result.steps;
            result.steps = result.steps.saturating_add(nested.steps);
            result.effects.extend(nested.effects.clone());
            for mut entry in nested.trace.clone() {
                entry.step = entry.step.saturating_add(trace_offset);
                if result.trace.len() < MAX_TRACE_ENTRIES {
                    result.trace.push(entry);
                } else {
                    result.trace_truncated = true;
                }
            }
            if nested.status != ExecutionStatus::Returned {
                result.status = nested.status;
                result.failure = nested.failure;
                return Some(result.clone());
            }
            let Some(returned) = nested.returned.first().cloned() else {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    "callee returned no value".to_owned(),
                );
                return Some(result.clone());
            };
            values.insert(operation.results[0].id.clone(), returned);
        }
        BodyOperationKind::Effect { effect, capability } => {
            if !record_effects {
                result.fail(
                    ExecutionStatus::Unsupported,
                    Some(identity.clone()),
                    "effect execution requires explicit record policy; no external side effect was performed".to_owned(),
                );
                return Some(result.clone());
            }
            result.effects.push(ExecutionEffectEvent {
                operation: identity.clone(),
                kind: effect.kind.clone(),
                target: effect.target.clone(),
                capability: capability.clone(),
                // Record-only observations realize nothing.
                provenance: None,
            });
        }
        BodyOperationKind::HostCall {
            capability,
            operation: operation_id,
        } => {
            // Host-realized value-producing operation
            // (HARNESS-PRESSURE-004/005/006). Authority is the declared
            // capability, already checked at validation; realization
            // needs an explicit grant for that capability. `blob_read`
            // delivers the grant's bounded bytes with their digest;
            // `clock_read` observes epoch milliseconds from the host
            // clock (granted via `--grant-time`, no file backs it);
            // `sha256_digest` and `ed25519_verify` are verify-only
            // crypto over operand views (granted via `--grant-crypto`).
            // Anything missing fails closed: no ambient access, no
            // synthesized values, no silent empty reads.
            if crate::host_call_arity(operation_id).is_none() {
                result.fail(
                    ExecutionStatus::Unsupported,
                    Some(identity.clone()),
                    format!("unknown host operation {operation_id:?}; fail closed"),
                );
                return Some(result.clone());
            }
            // Observation versus realization (effect-replay discipline):
            // `Realize` performs mutating effects; `Record` observes them.
            // Under `Record` with a matching grant, reads and pure
            // observations behave exactly as under `Realize` (replay is
            // side-effect free), while mutating operations validate
            // authority, record the intent, and return the would-be value
            // WITHOUT performing the external mutation. Only the
            // designated real execution phase uses `Realize`, so one
            // logical mutating effect realizes exactly once no matter how
            // many validation layers observe it.
            let observing = matches!(request.policy.effects, EffectExecutionPolicy::Record);
            if !observing && !matches!(request.policy.effects, EffectExecutionPolicy::Realize) {
                result.fail(
                    ExecutionStatus::Unsupported,
                    Some(identity.clone()),
                    "host call requires the explicit realize policy with a matching grant; no external access was performed".to_owned(),
                );
                return Some(result.clone());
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
            let grant = if operation_id == "provider_call" && provider_runtime.is_some() {
                &admitted_provider_grant
            } else {
                let Some(grant) = request
                    .host_grants
                    .iter()
                    .find(|grant| grant.capability == *capability)
                else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        format!("no host grant for capability {capability:?}; declared authority was not fulfilled"),
                    );
                    return Some(result.clone());
                };
                grant
            };
            let limit = host_grant_limit(operation_id);
            if grant.bytes.len() > limit {
                result.fail(
                    ExecutionStatus::InvalidRequest,
                    Some(identity.clone()),
                    format!(
                        "host grant for capability {capability:?} exceeds the {}-byte bound",
                        limit
                    ),
                );
                return Some(result.clone());
            }
            if matches!(
                operation_id.as_str(),
                "fs_list_files"
                    | "fs_list_count"
                    | "fs_entry_name_at"
                    | "fs_entry_kind_at"
                    | "fs_entry_size_at"
                    | "fs_entry_mtime_at"
                    | "fs_generation"
                    | "fs_read_bytes_at"
            ) {
                match crate::fs_resource::fs_read_by(
                    operation_id,
                    grant,
                    &operation.operands,
                    values,
                ) {
                    Ok((value, effect)) => {
                        // Success stores the value and records the effect,
                        // then returns `None` (continue with the next
                        // operation): falling through would re-enter the
                        // host-call chain below and let the `blob_read`
                        // default overwrite this value.
                        values.insert(operation.results[0].id.clone(), value);
                        result.effects.push(ExecutionEffectEvent {
                            operation: identity.clone(),
                            kind: effect.kind,
                            target: effect.target,
                            capability: capability.clone(),
                            provenance: Some(effect.provenance),
                        });
                        return None;
                    }
                    Err(crate::fs_resource::FsFail::InvalidRequest(reason)) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            Some(identity.clone()),
                            reason,
                        );
                        return Some(result.clone());
                    }
                    Err(crate::fs_resource::FsFail::RuntimeFailure(reason)) => {
                        result.fail(
                            ExecutionStatus::RuntimeFailure,
                            Some(identity.clone()),
                            reason,
                        );
                        return Some(result.clone());
                    }
                }
            }
            if matches!(
                operation_id.as_str(),
                "fs_create_file"
                    | "fs_write_bytes_at"
                    | "fs_append_bytes_at"
                    | "fs_mkdir"
                    | "fs_delete_at"
                    | "fs_rename_at"
                    | "fs_sync_at"
            ) {
                // Granted-filesystem mutations (Tranche A, effect
                // `fs_write`): scalar operands are u64 data, view
                // positions (names, content) carry bytes; the split rule
                // is `fs_view_positions`, shared with the SSA executor.
                // Under `Record` the call is intent-only — validated and
                // valued, never realized — so replay stays side-effect
                // free; `host_operation_mutates` names exactly these
                // operations for that path.
                let arity = crate::host_call_arity(operation_id).unwrap_or(0);
                let view_positions = crate::fs_resource::fs_view_positions(operation_id);
                let mut ints: Vec<u64> = Vec::new();
                let mut views: Vec<Vec<u8>> = Vec::new();
                for position in 0..arity {
                    if view_positions.contains(&position) {
                        let Some(view) = host_view_operand(operation, values, position) else {
                            result.fail(
                                ExecutionStatus::InvalidRequest,
                                Some(identity.clone()),
                                format!(
                                    "{operation_id} requires byte-view operands at view positions, not a non-view value"
                                ),
                            );
                            return Some(result.clone());
                        };
                        views.push(view);
                    } else {
                        let Some(arg) =
                            crate::fs_resource::host_u64_by(&operation.operands, values, position)
                        else {
                            result.fail(
                                ExecutionStatus::InvalidRequest,
                                Some(identity.clone()),
                                format!(
                                    "{operation_id} requires u64 index/offset operands, not a non-u64 value"
                                ),
                            );
                            return Some(result.clone());
                        };
                        ints.push(arg);
                    }
                }
                let intent_only = observing;
                debug_assert!(host_operation_mutates(operation_id));
                match crate::fs_resource::fs_mutate(
                    operation_id,
                    grant,
                    &ints,
                    &views,
                    !intent_only,
                ) {
                    Ok((value, effect)) => {
                        values.insert(operation.results[0].id.clone(), value);
                        result.effects.push(ExecutionEffectEvent {
                            operation: identity.clone(),
                            kind: effect.kind,
                            target: effect.target,
                            capability: capability.clone(),
                            provenance: (!intent_only).then_some(effect.provenance),
                        });
                        return None;
                    }
                    Err(crate::fs_resource::FsFail::InvalidRequest(reason)) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            Some(identity.clone()),
                            reason,
                        );
                        return Some(result.clone());
                    }
                    Err(crate::fs_resource::FsFail::RuntimeFailure(reason)) => {
                        result.fail(
                            ExecutionStatus::RuntimeFailure,
                            Some(identity.clone()),
                            reason,
                        );
                        return Some(result.clone());
                    }
                }
            }
            if operation_id == "provider_call" {
                let Some(result_type) = operation.results.first().map(|value| &value.ty) else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "provider_call has no result binding".to_owned(),
                    );
                    return Some(result.clone());
                };
                let provider_identity =
                    match structured_view_operand(operation, &values, 0, 32, "provider identity") {
                        Ok(provider_identity) if provider_identity.len() == 32 => provider_identity,
                        Ok(_) => {
                            result.fail(
                                ExecutionStatus::InvalidRequest,
                                Some(identity.clone()),
                                "provider identity must be exactly 32 bytes".to_owned(),
                            );
                            return Some(result.clone());
                        }
                        Err(reason) => {
                            result.fail(
                                ExecutionStatus::InvalidRequest,
                                Some(identity.clone()),
                                reason,
                            );
                            return Some(result.clone());
                        }
                    };
                let Some(argument_binding) = operation.operands.get(1) else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "provider_call request operand is missing".to_owned(),
                    );
                    return Some(result.clone());
                };
                let Some(argument) = values.get(argument_binding).cloned() else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "provider_call request value is unavailable".to_owned(),
                    );
                    return Some(result.clone());
                };
                let Some(provider_runtime) = provider_runtime else {
                    result.fail(
                        ExecutionStatus::Unsupported,
                        Some(identity.clone()),
                        "provider_call requires an admitted provider runtime".to_owned(),
                    );
                    return Some(result.clone());
                };
                let remaining = request.step_budget.saturating_sub(result.steps);
                if remaining == 0 {
                    result.fail(
                        ExecutionStatus::BudgetExhausted,
                        Some(identity.clone()),
                        "execution step budget exhausted before provider_call".to_owned(),
                    );
                    return Some(result.clone());
                }
                let invocation = match provider_runtime.invoke(
                    &provider_identity,
                    argument,
                    result_type,
                    remaining,
                ) {
                    Ok(invocation) => invocation,
                    Err(reason) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            Some(identity.clone()),
                            format!("provider_call refused: {reason}"),
                        );
                        return Some(result.clone());
                    }
                };
                if !value_matches_type(program, &invocation.value, result_type) {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "admitted provider returned a value outside the declared result type"
                            .to_owned(),
                    );
                    return Some(result.clone());
                }
                values.insert(operation.results[0].id.clone(), invocation.value);
                result.effects.push(ExecutionEffectEvent {
                    operation: identity.clone(),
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
                return None;
            }
            if operation_id == "structured_encode" {
                let input = operation
                    .operands
                    .first()
                    .and_then(|id| value_types.get(id).zip(values.get(id)));
                let (Some(output), Some((ty, value))) = (operation.results.first(), input) else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "missing structured_encode binding".to_owned(),
                    );
                    return Some(result.clone());
                };
                match crate::structured::encode_pages(program, ty, value) {
                    Ok(value) => {
                        values.insert(output.id.clone(), value);
                        return None;
                    }
                    Err(reason) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            Some(identity.clone()),
                            reason,
                        );
                        return Some(result.clone());
                    }
                }
            }
            if operation_id == "structured_decode" || operation_id == "structured_decode_project" {
                let Some(output) = operation.results.first() else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "missing structured_decode result".to_owned(),
                    );
                    return Some(result.clone());
                };
                let pages = operation.operands.first().and_then(|id| values.get(id));
                let pointer = structured_view_operand(operation, &values, 1, 1024, "JSON pointer");
                let policy = (operation_id == "structured_decode_project").then(|| {
                    structured_view_operand(
                        operation,
                        &values,
                        2,
                        crate::structured::STRUCTURED_PROJECTION_MAX_BYTES,
                        "projection policy",
                    )
                });
                match crate::structured::decode_pages(program, &output.ty, pages, pointer, policy) {
                    Ok(value) => {
                        values.insert(output.id.clone(), value);
                        return None;
                    }
                    Err(reason) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            Some(identity.clone()),
                            reason,
                        );
                        return Some(result.clone());
                    }
                }
            }
            if matches!(
                operation_id.as_str(),
                "structured_read" | "structured_read_identity" | "structured_project"
            ) {
                let Some(result_type) = operation.results.first().map(|value| &value.ty) else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "structured_read has no result binding".to_owned(),
                    );
                    return Some(result.clone());
                };
                let path = match structured_view_operand(
                    operation,
                    &values,
                    0,
                    crate::structured::STRUCTURED_PATH_MAX_BYTES,
                    "artifact path",
                ) {
                    Ok(path) => path,
                    Err(reason) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            Some(identity.clone()),
                            reason,
                        );
                        return Some(result.clone());
                    }
                };
                let schema = match structured_view_operand(
                    operation,
                    &values,
                    1,
                    crate::structured::STRUCTURED_SCHEMA_MAX_BYTES,
                    "schema",
                ) {
                    Ok(schema) => schema,
                    Err(reason) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            Some(identity.clone()),
                            reason,
                        );
                        return Some(result.clone());
                    }
                };
                let extension_policy = if operation_id != "structured_read" {
                    match structured_view_operand(
                        operation,
                        &values,
                        2,
                        if operation_id == "structured_project" {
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
                                Some(identity.clone()),
                                reason,
                            );
                            return Some(result.clone());
                        }
                    }
                } else {
                    None
                };
                let read = extension_policy.as_deref().map_or_else(
                    || {
                        crate::structured::structured_read_value(
                            program,
                            result_type,
                            grant,
                            &path,
                            &schema,
                        )
                    },
                    |policy| {
                        if operation_id == "structured_project" {
                            crate::structured::structured_project_value(
                                program,
                                result_type,
                                grant,
                                &path,
                                &schema,
                                policy,
                            )
                        } else {
                            crate::structured::structured_read_identity_value(
                                program,
                                result_type,
                                grant,
                                &path,
                                &schema,
                                policy,
                            )
                        }
                    },
                );
                match read {
                    Ok((value, effect)) => {
                        values.insert(operation.results[0].id.clone(), value);
                        result.effects.push(ExecutionEffectEvent {
                            operation: identity.clone(),
                            kind: effect.kind,
                            target: effect.target,
                            capability: capability.clone(),
                            provenance: Some(effect.provenance),
                        });
                        return None;
                    }
                    Err(crate::structured::StructuredFail::InvalidRequest(reason)) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            Some(identity.clone()),
                            reason,
                        );
                        return Some(result.clone());
                    }
                    Err(crate::structured::StructuredFail::RuntimeFailure(reason)) => {
                        result.fail(
                            ExecutionStatus::RuntimeFailure,
                            Some(identity.clone()),
                            reason,
                        );
                        return Some(result.clone());
                    }
                }
            }
            if operation_id == "structured_write" || operation_id == "structured_publish" {
                let Some(value_binding) = operation.operands.get(2) else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "structured_write has no value operand".to_owned(),
                    );
                    return Some(result.clone());
                };
                let Some(value_type) = value_types.get(value_binding) else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "structured_write value type is unavailable".to_owned(),
                    );
                    return Some(result.clone());
                };
                let Some(value) = values.get(value_binding).cloned() else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "structured_write value is unavailable".to_owned(),
                    );
                    return Some(result.clone());
                };
                let path = match structured_view_operand(
                    operation,
                    &values,
                    0,
                    crate::structured::STRUCTURED_PATH_MAX_BYTES,
                    "artifact path",
                ) {
                    Ok(path) => path,
                    Err(reason) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            Some(identity.clone()),
                            reason,
                        );
                        return Some(result.clone());
                    }
                };
                let schema = match structured_view_operand(
                    operation,
                    &values,
                    1,
                    crate::structured::STRUCTURED_SCHEMA_MAX_BYTES,
                    "schema",
                ) {
                    Ok(schema) => schema,
                    Err(reason) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            Some(identity.clone()),
                            reason,
                        );
                        return Some(result.clone());
                    }
                };
                let publication = if operation_id == "structured_publish" {
                    let pointer =
                        structured_view_operand(operation, &values, 3, 1024, "JSON pointer");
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
                        values.insert(operation.results[0].id.clone(), returned);
                        result.effects.push(ExecutionEffectEvent {
                            operation: identity.clone(),
                            kind: effect.kind,
                            target: effect.target,
                            capability: capability.clone(),
                            provenance: (!observing).then_some(effect.provenance),
                        });
                        return None;
                    }
                    Err(crate::structured::StructuredFail::InvalidRequest(reason)) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            Some(identity.clone()),
                            reason,
                        );
                        return Some(result.clone());
                    }
                    Err(crate::structured::StructuredFail::RuntimeFailure(reason)) => {
                        result.fail(
                            ExecutionStatus::RuntimeFailure,
                            Some(identity.clone()),
                            reason,
                        );
                        return Some(result.clone());
                    }
                }
            }
            if matches!(
                operation_id.as_str(),
                "process_start" | "process_observe" | "process_cancel" | "process_reap"
            ) {
                if !session.lifecycle_enabled {
                    result.fail(
                        ExecutionStatus::Unsupported,
                        Some(identity.clone()),
                        "owned process lifecycle requires a retained execution session".to_owned(),
                    );
                    return Some(result.clone());
                }
                if observing {
                    result.fail(
                        ExecutionStatus::Unsupported,
                        Some(identity.clone()),
                        "owned process lifecycle requires the explicit realize policy".to_owned(),
                    );
                    return Some(result.clone());
                }
                let Some(argument) = operation
                    .operands
                    .first()
                    .and_then(|operand| values.get(operand))
                else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        format!("{operation_id} requires one typed process argument"),
                    );
                    return Some(result.clone());
                };
                let Some(result_type) = operation.results.first().map(|value| &value.ty) else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        format!("{operation_id} has no result binding"),
                    );
                    return Some(result.clone());
                };
                let (returned, target, provenance) = if operation_id == "process_start" {
                    let request = match process_request_from_value(program, argument) {
                        Ok(request) => request,
                        Err(reason) => {
                            result.fail(
                                ExecutionStatus::InvalidRequest,
                                Some(identity.clone()),
                                reason,
                            );
                            return Some(result.clone());
                        }
                    };
                    let target = request.process.program.clone();
                    if !grant.locator.is_empty() && grant.locator != target {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            Some(identity.clone()),
                            "process capability grant does not authorize the requested executable"
                                .to_owned(),
                        );
                        return Some(result.clone());
                    }
                    let (token, has_handle, observation, reason) = match session
                        .process_runtime
                        .start(request)
                    {
                        Ok((handle, observation)) => {
                            (handle.opaque_token(), true, observation, None)
                        }
                        Err(crate::process_runtime::ProcessRuntimeError::Invalid(reason)) => {
                            result.fail(
                                ExecutionStatus::InvalidRequest,
                                Some(identity.clone()),
                                reason,
                            );
                            return Some(result.clone());
                        }
                        Err(crate::process_runtime::ProcessRuntimeError::Unsupported(reason)) => (
                            [0; 32],
                            false,
                            crate::process_runtime::ProcessObservation::incomplete(
                                crate::process_runtime::ProcessLifecycleStatus::Unsupported,
                            ),
                            Some(reason),
                        ),
                        Err(crate::process_runtime::ProcessRuntimeError::Limit(reason)) => (
                            [0; 32],
                            false,
                            crate::process_runtime::ProcessObservation::incomplete(
                                crate::process_runtime::ProcessLifecycleStatus::ResourceExhausted,
                            ),
                            Some(reason),
                        ),
                        Err(error) => (
                            [0; 32],
                            false,
                            crate::process_runtime::ProcessObservation::incomplete(
                                crate::process_runtime::ProcessLifecycleStatus::Unknown,
                            ),
                            Some(error.to_string()),
                        ),
                    };
                    let value = match process_start_result_value(
                        program,
                        result_type,
                        token,
                        has_handle,
                        &observation,
                    ) {
                        Ok(value) => value,
                        Err(reason) => {
                            result.fail(
                                ExecutionStatus::InvalidRequest,
                                Some(identity.clone()),
                                reason,
                            );
                            return Some(result.clone());
                        }
                    };
                    (
                        value,
                        target,
                        format!(
                            "process:start:status={:?}:has_handle={has_handle}:detail={}",
                            observation.status,
                            reason.unwrap_or_default()
                        ),
                    )
                } else {
                    match process_handle_from_value(program, argument, &session.process_runtime) {
                        Err(_) => {
                            let observation =
                                crate::process_runtime::ProcessObservation::incomplete(
                                    crate::process_runtime::ProcessLifecycleStatus::Unknown,
                                );
                            let value =
                                match process_observation_value(program, result_type, &observation)
                                {
                                    Ok(value) => value,
                                    Err(reason) => {
                                        result.fail(
                                            ExecutionStatus::InvalidRequest,
                                            Some(identity.clone()),
                                            reason,
                                        );
                                        return Some(result.clone());
                                    }
                                };
                            (
                                value,
                                "unknown-owned-process".to_owned(),
                                "process:unknown-handle".to_owned(),
                            )
                        }
                        Ok(handle) => {
                            let target = match session.process_runtime.program_for_handle(&handle) {
                                Ok(program_name) => program_name,
                                Err(_) => "unknown-owned-process".to_owned(),
                            };
                            if !grant.locator.is_empty() && grant.locator != target {
                                result.fail(
                                    ExecutionStatus::InvalidRequest,
                                    Some(identity.clone()),
                                    "process capability grant does not authorize the owned executable"
                                        .to_owned(),
                                );
                                return Some(result.clone());
                            }
                            let observation = match operation_id.as_str() {
                                "process_observe" => session.process_runtime.observe(&handle),
                                "process_cancel" => session.process_runtime.request_cancel(&handle),
                                "process_reap" => session.process_runtime.wait(&handle),
                                _ => unreachable!(),
                            }
                            .unwrap_or_else(|_| {
                                crate::process_runtime::ProcessObservation::incomplete(
                                    crate::process_runtime::ProcessLifecycleStatus::Unknown,
                                )
                            });
                            let value =
                                match process_observation_value(program, result_type, &observation)
                                {
                                    Ok(value) => value,
                                    Err(reason) => {
                                        result.fail(
                                            ExecutionStatus::InvalidRequest,
                                            Some(identity.clone()),
                                            reason,
                                        );
                                        return Some(result.clone());
                                    }
                                };
                            (
                                value,
                                target,
                                format!(
                                    "process:{operation_id}:status={:?}:cleanup={:?}",
                                    observation.status, observation.cleanup_complete
                                ),
                            )
                        }
                    }
                };
                let output_id = operation.results[0].id.clone();
                values.insert(output_id, returned);
                result.effects.push(ExecutionEffectEvent {
                    operation: identity.clone(),
                    kind: operation_id.to_owned(),
                    target,
                    capability: capability.clone(),
                    provenance: Some(provenance),
                });
                return None;
            }
            if operation_id == "process_run" {
                if observing {
                    result.fail(
                        ExecutionStatus::Unsupported,
                        Some(identity.clone()),
                        "process_run requires the explicit realize policy; record-only validation never spawns a process".to_owned(),
                    );
                    return Some(result.clone());
                }
                let Some(request_value) = operation
                    .operands
                    .first()
                    .and_then(|operand| values.get(operand))
                else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "process_run requires one typed process request".to_owned(),
                    );
                    return Some(result.clone());
                };
                let process_request = match process_request_from_value(program, request_value) {
                    Ok(request) => request,
                    Err(reason) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            Some(identity.clone()),
                            reason,
                        );
                        return Some(result.clone());
                    }
                };
                let process_target = process_request.process.program.clone();
                if !grant.locator.is_empty() && grant.locator != process_target {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "process capability grant does not authorize the requested executable"
                            .to_owned(),
                    );
                    return Some(result.clone());
                }
                let process_result = match session.process_runtime.start(process_request) {
                    Ok((handle, _started)) => match session.process_runtime.wait(&handle) {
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
                                Some(identity.clone()),
                                "process completion or cleanup could not be established".to_owned(),
                            );
                            return Some(result.clone());
                        }
                        Err(error) => {
                            result.fail(
                                ExecutionStatus::Unsupported,
                                Some(identity.clone()),
                                error.to_string(),
                            );
                            return Some(result.clone());
                        }
                    },
                    Err(crate::process_runtime::ProcessRuntimeError::Invalid(reason))
                    | Err(crate::process_runtime::ProcessRuntimeError::Limit(reason)) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            Some(identity.clone()),
                            reason,
                        );
                        return Some(result.clone());
                    }
                    Err(error) => {
                        result.fail(
                            ExecutionStatus::Unsupported,
                            Some(identity.clone()),
                            error.to_string(),
                        );
                        return Some(result.clone());
                    }
                };
                let result_type = operation.results.first().map(|value| &value.ty);
                let Some(result_type) = result_type else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "process_run has no result binding".to_owned(),
                    );
                    return Some(result.clone());
                };
                let returned = match process_result_value(program, result_type, &process_result) {
                    Ok(returned) => returned,
                    Err(reason) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            Some(identity.clone()),
                            reason,
                        );
                        return Some(result.clone());
                    }
                };
                values.insert(operation.results[0].id.clone(), returned);
                result.effects.push(ExecutionEffectEvent {
                    operation: identity.clone(),
                    kind: "process_run".to_owned(),
                    target: process_target,
                    capability: capability.clone(),
                    provenance: Some(format!(
                        "process:exit={:?}:stdout_sha256:{}:stderr_sha256:{}",
                        process_result.status.code,
                        sha256_hex(&process_result.stdout),
                        sha256_hex(&process_result.stderr)
                    )),
                });
                return None;
            } else if operation_id == "structured_digest" {
                let Some(operand_name) = operation.operands.first() else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "structured_digest requires one typed value operand".to_owned(),
                    );
                    return Some(result.clone());
                };
                let Some(operand) = values.get(operand_name) else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "structured_digest operand value is unavailable".to_owned(),
                    );
                    return Some(result.clone());
                };
                let Some(operand_type) = value_types.get(operand_name) else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "structured_digest operand type is unavailable".to_owned(),
                    );
                    return Some(result.clone());
                };
                let digest = match structured_digest_value(program, operand_type, operand) {
                    Ok(digest) => digest,
                    Err(reason) => {
                        result.fail(
                            ExecutionStatus::InvalidRequest,
                            Some(identity.clone()),
                            reason,
                        );
                        return Some(result.clone());
                    }
                };
                values.insert(
                    operation.results[0].id.clone(),
                    process_bytes_value(&digest),
                );
                result.effects.push(ExecutionEffectEvent {
                    operation: identity.clone(),
                    kind: "structured_digest".to_owned(),
                    target: "canonical-value".to_owned(),
                    capability: capability.clone(),
                    provenance: Some(format!("sha256:{}", sha256_hex(&digest))),
                });
            } else if operation_id == "clock_read" {
                let Some(millis) = host_epoch_millis() else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "host clock is unavailable; no instant was observed".to_owned(),
                    );
                    return Some(result.clone());
                };
                values.insert(
                    operation.results[0].id.clone(),
                    ExecutionValue::Integer {
                        value: millis as i128,
                        ty: IntegerType {
                            bits: 64,
                            signed: false,
                        },
                    },
                );
                result.effects.push(ExecutionEffectEvent {
                    operation: identity.clone(),
                    kind: "clock_read".to_owned(),
                    target: operation_id.clone(),
                    capability: capability.clone(),
                    provenance: Some("host-clock:wall".to_owned()),
                });
            } else if operation_id == "sha256_digest" || operation_id == "sha256_pages" {
                let Some(digest) = operation
                    .operands
                    .first()
                    .and_then(|id| values.get(id))
                    .and_then(|v| {
                        crate::execution::digest_operand(v, operation_id == "sha256_pages")
                    })
                else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        format!("{operation_id} received an invalid byte sequence"),
                    );
                    return Some(result.clone());
                };
                values.insert(
                    operation.results[0].id.clone(),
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
                result.effects.push(ExecutionEffectEvent {
                    operation: identity.clone(),
                    kind: "sha256_digest".to_owned(),
                    target: operation_id.clone(),
                    capability: capability.clone(),
                    provenance: Some("crypto:sha256".to_owned()),
                });
            } else if operation_id == "ed25519_verify" {
                let Some(key_bytes) = host_view_operand(operation, values, 0) else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "ed25519_verify requires a byte-view public key".to_owned(),
                    );
                    return Some(result.clone());
                };
                let Some(message) = host_view_operand(operation, values, 1) else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "ed25519_verify requires a byte-view message".to_owned(),
                    );
                    return Some(result.clone());
                };
                let Some(signature_bytes) = host_view_operand(operation, values, 2) else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "ed25519_verify requires a byte-view signature".to_owned(),
                    );
                    return Some(result.clone());
                };
                let valid = ed25519_verify_bytes(&key_bytes, &message, &signature_bytes);
                let Some(valid) = valid else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "ed25519_verify requires a 32-byte public key and a 64-byte signature"
                            .to_owned(),
                    );
                    return Some(result.clone());
                };
                values.insert(
                    operation.results[0].id.clone(),
                    ExecutionValue::Boolean { value: valid },
                );
                result.effects.push(ExecutionEffectEvent {
                    operation: identity.clone(),
                    kind: "ed25519_verify".to_owned(),
                    target: operation_id.clone(),
                    capability: capability.clone(),
                    provenance: Some("crypto:ed25519".to_owned()),
                });
            } else if operation_id == "blob_append" {
                let Some(view) = host_view_operand(operation, values, 0) else {
                    result.fail(
                        ExecutionStatus::InvalidRequest,
                        Some(identity.clone()),
                        "host_write requires one byte-view operand".to_owned(),
                    );
                    return Some(result.clone());
                };
                // Mutating effects observe intent without realizing under
                // `Record`: the grant, view bounds, and ordering are all
                // validated, the would-be count is returned, and the intent
                // is recorded with absent provenance — but the file is not
                // touched. `host_operation_mutates` is the single predicate
                // classifying mutating operations; the granted-filesystem
                // mutations join the same path through their own arm below
                // (validated and valued, never realized under `Record`).
                debug_assert!(host_operation_mutates(operation_id));
                let (appended, intent_only) = if observing {
                    (view.len() as u64, true)
                } else {
                    match append_grant_bytes(&grant.locator, &view) {
                        Ok(count) => (count, false),
                        Err(reason) => {
                            result.fail(
                                ExecutionStatus::RuntimeFailure,
                                Some(identity.clone()),
                                reason,
                            );
                            return Some(result.clone());
                        }
                    }
                };
                values.insert(
                    operation.results[0].id.clone(),
                    ExecutionValue::Integer {
                        value: appended as i128,
                        ty: IntegerType {
                            bits: 64,
                            signed: false,
                        },
                    },
                );
                result.effects.push(ExecutionEffectEvent {
                    operation: identity.clone(),
                    kind: "host_write".to_owned(),
                    target: operation_id.clone(),
                    capability: capability.clone(),
                    provenance: (!intent_only)
                        .then(|| format!("grant:{} sha256:{}", grant.locator, sha256_hex(&view))),
                });
            } else {
                let delivered: Vec<ExecutionValue> = grant
                    .bytes
                    .iter()
                    .map(|byte| ExecutionValue::Byte {
                        value: *byte as i128,
                    })
                    .collect();
                values.insert(
                    operation.results[0].id.clone(),
                    ExecutionValue::Sequence {
                        values: delivered.into(),
                    },
                );
                result.effects.push(ExecutionEffectEvent {
                    operation: identity.clone(),
                    kind: "host_read".to_owned(),
                    target: operation_id.clone(),
                    capability: capability.clone(),
                    provenance: Some(format!(
                        "grant:{} sha256:{}",
                        grant.locator,
                        sha256_hex(&grant.bytes)
                    )),
                });
            }
        }
        BodyOperationKind::RuntimeCheck { .. } => {
            result.fail(
                ExecutionStatus::Unsupported,
                Some(identity.clone()),
                "runtime checks have no executable condition in the current body representation"
                    .to_owned(),
            );
            return Some(result.clone());
        }
    }
    None
}

pub fn execute_with_policy(program: &Program, request: &ExecutionRequest) -> ExecutionResult {
    execute(program, request)
}

/// Machine-readable summary of a received corpus value for ABI mismatch
/// diagnostics (P-002). Carries the value kind plus the identity that
/// decides nominal matches, so a `::` typo is visible without dumping
/// artifact bytes.
pub(crate) fn execution_value_summary(value: &ExecutionValue) -> String {
    match value {
        ExecutionValue::Integer { value, ty } => {
            format!(
                "integer(value={value}, type={}{})",
                if ty.signed { "i" } else { "u" },
                ty.bits
            )
        }
        ExecutionValue::Float { ty, .. } => format!("float(f{})", ty.bits),
        ExecutionValue::Boolean { value } => format!("boolean(value={value})"),
        ExecutionValue::Finite {
            type_identity,
            variant_identity,
            discriminant,
            ..
        } => format!(
            "finite(type_identity=\"{}\", variant=\"{}\", discriminant={discriminant})",
            type_identity.0, variant_identity.0
        ),
        ExecutionValue::Record {
            type_identity,
            name,
            ..
        } => format!(
            "record(name=\"{name}\", type_identity=\"{}\")",
            type_identity.0
        ),
        ExecutionValue::Byte { value } => format!("byte(value={value})"),
        ExecutionValue::Sequence { values } => format!("sequence(len={})", values.len()),
        ExecutionValue::Vector { values } => format!("vector(lanes={})", values.len()),
        ExecutionValue::Mask { lanes } => format!("mask(lanes={})", lanes.len()),
    }
}

/// One case verdict from toolchain-owned corpus linting (P-003). `ok` is
/// true when the case would pass every authoring-time check the executor
/// applies before running: target resolution, budgets, and the exact same
/// canonical argument validation execution uses. `notes` carry non-failing
/// observations such as caller-judged expectations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorpusLintCase {
    pub case_id: String,
    pub target: ExecutionTarget,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// Toolchain-owned corpus lint report (P-003): every case of an execution
/// corpus checked against the actual program ABI without executing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorpusLintReport {
    pub schema_version: String,
    pub corpus_name: String,
    pub cases: Vec<CorpusLintCase>,
    pub error_count: usize,
}

pub const CORPUS_LINT_REPORT_SCHEMA_VERSION: &str = "0.1";

/// Validate a corpus against a program ABI using the same canonical
/// type/identity logic as execution (`validate_arguments`), so malformed
/// arguments fail at authoring time instead of after expensive execution.
/// Expected-value arity is checked structurally (every MNCS function returns
/// exactly one value); missing/empty `expected` is caller-judged, never an
/// error. This lints authoring shape only: budgets still bound execution,
/// and effects/grants are an execution-time concern.
pub fn lint_corpus(program: &Program, corpus: &ExecutionCorpus) -> CorpusLintReport {
    let mut cases = Vec::with_capacity(corpus.cases.len());
    for case in &corpus.cases {
        let mut errors = Vec::new();
        let mut notes = Vec::new();
        let request = &case.request;
        if request.schema_version != EXECUTION_REQUEST_SCHEMA_VERSION {
            errors.push(format!(
                "unsupported execution request schema {:?}; expected {:?}",
                request.schema_version, EXECUTION_REQUEST_SCHEMA_VERSION
            ));
        }
        if request.target.module != program.module
            && !program.functions.iter().any(|function| {
                function.home_module.as_deref() == Some(request.target.module.as_str())
            })
        {
            errors.push(format!(
                "execution target module {:?} does not match program {:?}",
                request.target.module, program.module
            ));
        }
        if request.step_budget == 0 || request.step_budget > MAX_EXECUTION_BUDGET {
            errors.push(format!(
                "step_budget must be between 1 and {MAX_EXECUTION_BUDGET}"
            ));
        }
        // P1-013: lint resolves the entry exactly like execution, so a
        // corpus naming a generic instantiation it never seeded fails at
        // authoring time with the same reason execution would report.
        let lint_body = match resolve_generic_entry(
            program,
            &request.target.module,
            &request.target.function,
            &request.type_arguments,
        ) {
            Ok(GenericEntryTarget::Concrete { function_name }) => Some(function_name),
            Ok(GenericEntryTarget::Specialization { function_name, .. }) => Some(function_name),
            Err(GenericEntryFailure::NotFound) => {
                errors.push(format!(
                    "execution target function {:?} does not exist in module {:?}",
                    request.target.function, request.target.module
                ));
                None
            }
            Err(failure) => {
                errors.push(generic_entry_failure_reason(&failure));
                None
            }
        };
        if let Some(entry_name) = lint_body {
            match program.functions.iter().find(|function| {
                function.name == entry_name
                    && function.identity_namespace(&program.module) == request.target.module
            }) {
                None => errors.push(format!(
                    "execution target function {:?} does not exist in module {:?}",
                    request.target.function, request.target.module
                )),
                Some(function) => match &function.body {
                    None => errors.push(format!(
                        "execution target function {:?} has no executable body",
                        request.target.function
                    )),
                    Some(body) => {
                        if let Err(reason) = validate_arguments(program, body, request, None) {
                            errors.push(reason);
                        }
                    }
                },
            }
        }
        match &case.expected {
            None => notes.push("caller-judged case: no expected values declared".to_owned()),
            Some(expected) if expected.is_empty() => {
                notes.push("caller-judged case: empty expected list".to_owned());
            }
            Some(expected) if expected.len() != 1 => {
                errors.push(format!(
                    "expected holds {} values but every MNCS function returns exactly one value",
                    expected.len()
                ));
            }
            Some(_) => {}
        }
        let ok = errors.is_empty();
        cases.push(CorpusLintCase {
            case_id: case.id.clone(),
            target: request.target.clone(),
            ok,
            errors,
            notes,
        });
    }
    for stateful in &corpus.stateful_cases {
        let errors = stateful.validate();
        let ok = errors.is_empty();
        cases.push(CorpusLintCase {
            case_id: stateful.id.clone(),
            target: ExecutionTarget {
                module: String::new(),
                function: String::new(),
            },
            ok,
            errors,
            notes: Vec::new(),
        });
    }
    let error_count = cases.iter().map(|case| case.errors.len()).sum();
    CorpusLintReport {
        schema_version: CORPUS_LINT_REPORT_SCHEMA_VERSION.to_owned(),
        corpus_name: corpus.name.clone(),
        cases,
        error_count,
    }
}

fn validate_arguments(
    program: &Program,
    body: &FunctionBody,
    request: &ExecutionRequest,
    trusted_arguments: Option<&[bool]>,
) -> Result<(), String> {
    if body.parameters.len() != request.arguments.len() {
        return Err(format!(
            "argument count does not match executable body parameters for {}::{}: expected {} parameter(s), received {} argument(s)",
            request.target.module,
            request.target.function,
            body.parameters.len(),
            request.arguments.len()
        ));
    }
    for (index, (parameter, argument)) in body.parameters.iter().zip(&request.arguments).enumerate()
    {
        if trusted_arguments
            .and_then(|arguments| arguments.get(index))
            .copied()
            .unwrap_or(false)
        {
            continue;
        }
        if !value_matches_type(program, argument, &parameter.ty) {
            let mut message = format!(
                "argument does not match parameter {:?} (function {}::{}, argument index {index}): expected {} ({}) but received {}",
                parameter.name,
                request.target.module,
                request.target.function,
                parameter.ty.semantic_name(),
                parameter.ty.canonical_identity(),
                execution_value_summary(argument)
            );
            // Name-based field mismatches carry the actionable detail:
            // which field disagrees and the expected-vs-received lists.
            if let Some(note) = aggregate_shape_note(
                program,
                argument,
                &parameter.ty,
                &format!("argument {index}"),
            ) {
                message.push_str("; ");
                message.push_str(&note);
            }
            return Err(message);
        }
    }
    Ok(())
}

fn argument_validation_can_be_reused(
    source_id: &str,
    source_type: Option<&BodyType>,
    target_type: Option<&BodyType>,
    reusable_sequence_parameters: &[&BodyParameter],
) -> bool {
    reusable_sequence_parameters
        .iter()
        .any(|parameter| parameter.id == source_id)
        && target_type.is_some()
        && source_type == target_type
}

fn sequence_validation_work_is_large(value: &ExecutionValue) -> bool {
    let ExecutionValue::Sequence { values } = value else {
        return false;
    };
    let mut estimated_items = values.len();
    if estimated_items >= MIN_REUSED_SEQUENCE_VALIDATION_ITEMS {
        return true;
    }
    for item in values.iter().take(MAX_REUSED_SEQUENCE_ESTIMATE_CHILDREN) {
        let nested_items = match item {
            ExecutionValue::Sequence { values } | ExecutionValue::Vector { values } => values.len(),
            ExecutionValue::Finite { payload, .. } => payload.len(),
            ExecutionValue::Record { fields, .. } => fields.len(),
            _ => 0,
        };
        estimated_items = estimated_items.saturating_add(nested_items);
        if estimated_items >= MIN_REUSED_SEQUENCE_VALIDATION_ITEMS {
            return true;
        }
    }
    false
}

/// Field-identity detail for a rejected aggregate argument, shared with the
/// SSA interpreter so both paths diagnose identically: the deepest field,
/// length, or capacity disagreement with expected-vs-received detail.
fn aggregate_shape_note(
    program: &Program,
    value: &ExecutionValue,
    ty: &BodyType,
    path: &str,
) -> Option<String> {
    crate::value_contract::first_aggregate_mismatch(program, value, ty, path)
}

pub(crate) fn value_matches_type(program: &Program, value: &ExecutionValue, ty: &BodyType) -> bool {
    match (value, ty) {
        (ExecutionValue::Integer { value, ty: actual }, BodyType::Integer(expected)) => {
            actual == expected && in_range(*value, *expected)
        }
        (ExecutionValue::Boolean { .. }, BodyType::Bool) => true,
        (ExecutionValue::Boolean { .. }, BodyType::Named(name)) if name == "bool" => true,
        (ExecutionValue::Boolean { .. }, BodyType::Integer(integer)) => {
            integer.bits == 1 && !integer.signed
        }
        (ExecutionValue::Byte { value }, BodyType::Byte) => (0..=255).contains(value),
        (
            ExecutionValue::Sequence { values },
            BodyType::Sequence {
                element,
                bound: SequenceBound::Exact(length),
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
                bound: SequenceBound::UpTo(capacity),
            },
        ) => {
            values.len() <= *capacity as usize
                && values
                    .iter()
                    .all(|element_value| value_matches_type(program, element_value, element))
        }
        (
            ExecutionValue::Finite {
                type_identity,
                variant_identity,
                discriminant,
                payload,
            },
            BodyType::Finite { identity, name },
        ) => {
            // The expected declaration pins (identity, name), so a
            // name-spelled request resolves to exactly this declaration —
            // never to a different type sharing the name. Payload and
            // variant checks below run against the pinned identity.
            nominal_identity_matches(identity, name, type_identity)
                && valid_finite_value(program, identity, variant_identity, *discriminant)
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
            // Same pinning as finite: a name-spelled request resolves to
            // exactly the expected declaration.
            nominal_identity_matches(identity, name, type_identity)
                && record_fields_match(program, identity, fields)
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
/// resolves by name against the canonical declaration (external field order
/// is insignificant) and every field value matches its declared semantic
/// type. Duplicate, unknown, or missing fields never match: a malformed
/// value is rejected rather than bound positionally (WEB-P-011).
fn record_fields_match(
    program: &Program,
    record_identity: &SemanticId,
    fields: &[(String, ExecutionValue)],
) -> bool {
    let Some(declaration) = program
        .record_types
        .iter()
        .find(|decl| nominal_identity_matches(&decl.identity, &decl.name, record_identity))
    else {
        return false;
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

/// A finite value's payload matches its declared variant when every received
/// payload field resolves by name against the canonical variant declaration
/// (external field order is insignificant) and every payload value matches
/// its declared semantic type (WEB-P-011).
fn finite_payload_matches(
    program: &Program,
    type_identity: &SemanticId,
    variant_identity: &SemanticId,
    payload: &[(String, ExecutionValue)],
) -> bool {
    let Some((declared_payload, module)) = program
        .finite_types
        .iter()
        .find(|decl| nominal_identity_matches(&decl.identity, &decl.name, type_identity))
        .and_then(|finite_type| {
            finite_type
                .variants
                .iter()
                .find(|variant| {
                    nominal_identity_matches(&variant.identity, &variant.name, variant_identity)
                })
                .map(|variant| {
                    (
                        variant.payload.clone(),
                        finite_type.identity.declaring_module().unwrap_or_default(),
                    )
                })
        })
    else {
        return payload.is_empty();
    };
    let declared_names: Vec<String> = declared_payload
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
            let declared = &declared_payload[declared_index];
            value_matches_named_type(
                program,
                &payload[*received_index].1,
                &declared.field_type,
                &module,
            )
        })
}

fn value_matches_named_type(
    program: &Program,
    value: &ExecutionValue,
    name: &str,
    module: &str,
) -> bool {
    // Resolve every nested field in the namespace that declared its parent
    // nominal type. A linked program may contain several records with the
    // same short name, so a global first-match can reject a valid imported
    // value when the caller declares a same-named local record.
    let derived = BodyType::from_program_in_module(program, name, module);
    !matches!(derived, BodyType::Named(_)) && value_matches_type(program, value, &derived)
}

fn constant_value(value: i128, ty: &BodyType) -> Option<ExecutionValue> {
    match ty {
        BodyType::Integer(integer)
            if integer.bits == 1 && !integer.signed && matches!(value, 0 | 1) =>
        {
            Some(ExecutionValue::Boolean { value: value == 1 })
        }
        BodyType::Integer(integer) if in_range(value, *integer) => Some(ExecutionValue::Integer {
            value,
            ty: *integer,
        }),
        BodyType::Bool if matches!(value, 0 | 1) => {
            Some(ExecutionValue::Boolean { value: value == 1 })
        }
        BodyType::Named(name) if name == "bool" && matches!(value, 0 | 1) => {
            Some(ExecutionValue::Boolean { value: value == 1 })
        }
        BodyType::Byte if (0..=255).contains(&value) => Some(ExecutionValue::Byte { value }),
        _ => None,
    }
}

/// Applies the Language-owned scalar conversion rules (Profile 0.12 adds
/// the float edges). Downstream runtimes use this contract to preserve
/// conversion meaning without defining a second version. `Ok` is the
/// converted value; `Err(status)` is either `Unsupported` (no such
/// conversion) or `RuntimeFailure` (the float fail-closed trap: non-finite
/// or out-of-range).
pub fn convert_scalar_value(
    operand_value: &ExecutionValue,
    from: &BodyType,
    to: &BodyType,
) -> Result<ExecutionValue, ExecutionStatus> {
    if matches!(from, BodyType::Float(_)) || matches!(to, BodyType::Float(_)) {
        return convert_float_edge(operand_value, from, to);
    }
    convert_scalar_inner(operand_value, from, to).ok_or(ExecutionStatus::Unsupported)
}

/// Float conversion edges. Int/byte/bool to float rounds per IEEE-754;
/// float to int/byte truncates toward zero and traps on non-finite or
/// out-of-range inputs. Same-width float to float is identity.
fn convert_float_edge(
    operand_value: &ExecutionValue,
    from: &BodyType,
    to: &BodyType,
) -> Result<ExecutionValue, ExecutionStatus> {
    let unsupported = Err(ExecutionStatus::Unsupported);
    let trap = Err(ExecutionStatus::RuntimeFailure);
    match (operand_value, from, to) {
        (ExecutionValue::Integer { value, .. }, BodyType::Integer(_), BodyType::Float(ty))
            if ty.is_supported() =>
        {
            let rounded = *value as f64;
            if rounded.is_finite() {
                Ok(ExecutionValue::Float {
                    bits: rounded.to_bits(),
                    ty: *ty,
                })
            } else {
                trap
            }
        }
        (ExecutionValue::Byte { value }, BodyType::Byte, BodyType::Float(ty))
            if ty.is_supported() =>
        {
            Ok(ExecutionValue::Float {
                bits: (*value as f64).to_bits(),
                ty: *ty,
            })
        }
        (ExecutionValue::Boolean { value }, BodyType::Bool, BodyType::Float(ty))
            if ty.is_supported() =>
        {
            Ok(ExecutionValue::Float {
                bits: (if *value { 1.0 } else { 0.0f64 }).to_bits(),
                ty: *ty,
            })
        }
        (ExecutionValue::Boolean { value }, BodyType::Named(name), BodyType::Float(ty))
            if name == "bool" && ty.is_supported() =>
        {
            Ok(ExecutionValue::Float {
                bits: (if *value { 1.0 } else { 0.0f64 }).to_bits(),
                ty: *ty,
            })
        }
        (ExecutionValue::Float { bits, .. }, BodyType::Float(_), BodyType::Float(to))
            if to.is_supported() =>
        {
            Ok(ExecutionValue::Float {
                bits: *bits,
                ty: *to,
            })
        }
        (ExecutionValue::Float { bits, .. }, BodyType::Float(_), BodyType::Integer(target)) => {
            let truncated = f64::from_bits(*bits);
            if !truncated.is_finite() {
                return trap;
            }
            let truncated = truncated.trunc();
            // Range-check in f64 before casting: `as` saturates instead of
            // trapping, which would hide the failure the rule requires.
            let (lo, hi_exclusive) = integer_domain_bounds(target.bits, target.signed);
            if truncated < lo || truncated >= hi_exclusive {
                return trap;
            }
            Ok(ExecutionValue::Integer {
                value: truncated as i128,
                ty: *target,
            })
        }
        (ExecutionValue::Float { bits, .. }, BodyType::Float(_), BodyType::Byte) => {
            let truncated = f64::from_bits(*bits);
            if !truncated.is_finite() {
                return trap;
            }
            let truncated = truncated.trunc();
            if !(0.0..256.0).contains(&truncated) {
                return trap;
            }
            Ok(ExecutionValue::Byte {
                value: truncated as i128,
            })
        }
        _ => unsupported,
    }
}

/// Exclusive-upper-bound domain of an integer type as exact `f64`
/// bounds. All supported widths are exactly representable.
fn integer_domain_bounds(bits: u16, signed: bool) -> (f64, f64) {
    if signed {
        let half = 2f64.powi(i32::from(bits) - 1);
        (-half, half)
    } else {
        (0.0, 2f64.powi(i32::from(bits)))
    }
}

fn convert_scalar_inner(
    operand_value: &ExecutionValue,
    from: &BodyType,
    to: &BodyType,
) -> Option<ExecutionValue> {
    match (operand_value, from, to) {
        (
            ExecutionValue::Integer { value, .. },
            BodyType::Integer(_),
            BodyType::Integer(target),
        ) => wrap_to_bits(*value, target.bits, target.signed)
            .map(|value| ExecutionValue::Integer { value, ty: *target }),
        (ExecutionValue::Integer { value, .. }, BodyType::Integer(_), BodyType::Byte) => {
            wrap_to_bits(*value, 8, false).map(|value| ExecutionValue::Byte { value })
        }
        (ExecutionValue::Byte { value }, BodyType::Byte, BodyType::Integer(target)) => {
            wrap_to_bits(*value, target.bits, target.signed)
                .map(|value| ExecutionValue::Integer { value, ty: *target })
        }
        (ExecutionValue::Byte { value }, BodyType::Byte, BodyType::Byte) => {
            Some(ExecutionValue::Byte { value: *value })
        }
        // Booleans convert outward as 0/1; never inward.
        (ExecutionValue::Boolean { value }, BodyType::Bool, BodyType::Integer(target)) => {
            wrap_to_bits(i128::from(*value), target.bits, target.signed)
                .map(|value| ExecutionValue::Integer { value, ty: *target })
        }
        (ExecutionValue::Boolean { value }, BodyType::Named(name), BodyType::Integer(target))
            if name == "bool" =>
        {
            wrap_to_bits(i128::from(*value), target.bits, target.signed)
                .map(|value| ExecutionValue::Integer { value, ty: *target })
        }
        (ExecutionValue::Boolean { value }, BodyType::Bool, BodyType::Byte) => {
            Some(ExecutionValue::Byte {
                value: i128::from(*value),
            })
        }
        (ExecutionValue::Boolean { value }, BodyType::Named(name), BodyType::Byte)
            if name == "bool" =>
        {
            Some(ExecutionValue::Byte {
                value: i128::from(*value),
            })
        }
        _ => None,
    }
}

fn normalize_value(
    program: &Program,
    value: &ExecutionValue,
    ty: &BodyType,
) -> Option<ExecutionValue> {
    match (value, ty) {
        (ExecutionValue::Integer { value, ty: actual }, BodyType::Integer(expected))
            if actual == expected && in_range(*value, *expected) =>
        {
            if expected.bits == 1 && !expected.signed {
                Some(ExecutionValue::Boolean { value: *value == 1 })
            } else {
                Some(ExecutionValue::Integer {
                    value: *value,
                    ty: *actual,
                })
            }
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
        ) if type_identity == identity
            && valid_finite_value(program, type_identity, variant_identity, *discriminant)
            && finite_payload_matches(program, type_identity, variant_identity, payload) =>
        {
            Some(value.clone())
        }
        (
            ExecutionValue::Record {
                type_identity,
                fields,
                ..
            },
            BodyType::Record { identity, .. },
        ) if type_identity == identity && record_fields_match(program, type_identity, fields) => {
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
                bound: SequenceBound::Exact(length),
            },
        ) if values.len() == *length as usize => normalize_sequence(program, values, element),
        (
            ExecutionValue::Sequence { values },
            BodyType::Sequence {
                element,
                bound: SequenceBound::UpTo(capacity),
            },
        ) if values.len() <= *capacity as usize => normalize_sequence(program, values, element),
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

fn normalize_sequence(
    program: &Program,
    values: &[ExecutionValue],
    element_type: &BodyType,
) -> Option<ExecutionValue> {
    let mut normalized = Vec::with_capacity(values.len());
    for value in values {
        normalized.push(normalize_value(program, value, element_type)?);
    }
    Some(ExecutionValue::Sequence {
        values: normalized.into(),
    })
}

pub(crate) fn valid_finite_value(
    program: &Program,
    type_identity: &SemanticId,
    variant_identity: &SemanticId,
    discriminant: u32,
) -> bool {
    program
        .finite_types
        .iter()
        .find(|finite_type| {
            nominal_identity_matches(&finite_type.identity, &finite_type.name, type_identity)
        })
        .is_some_and(|finite_type| {
            finite_type.variants.iter().any(|variant| {
                nominal_identity_matches(&variant.identity, &variant.name, variant_identity)
                    && variant.discriminant == discriminant
            })
        })
}

/// Host-facing nominal resolution (P1-014): a request-supplied identity
/// matches when it is the exact internal semantic identity OR the
/// declaration's ABI-visible name. Internal interpreter values always
/// carry exact identities, so this only ever admits more request shapes;
/// unknown names never match (fail closed). The discriminant still has to
/// agree — a name never aliases across variants.
pub(crate) fn nominal_identity_matches(
    identity: &SemanticId,
    name: &str,
    actual: &SemanticId,
) -> bool {
    actual == identity || actual.0 == name
}

fn boolean_operands(
    operation: &BodyOperation,
    values: &BTreeMap<String, ExecutionValue>,
) -> Option<(bool, bool)> {
    let [left, right] = operation.operands.as_slice() else {
        return None;
    };
    let Some(ExecutionValue::Boolean { value: left }) = values.get(left) else {
        return None;
    };
    let Some(ExecutionValue::Boolean { value: right }) = values.get(right) else {
        return None;
    };
    Some((*left, *right))
}

fn integer_operands(
    operation: &BodyOperation,
    values: &BTreeMap<String, ExecutionValue>,
) -> Option<(i128, i128)> {
    let [left, right] = operation.operands.as_slice() else {
        return None;
    };
    let Some(ExecutionValue::Integer { value: left, .. }) = values.get(left) else {
        return None;
    };
    let Some(ExecutionValue::Integer { value: right, .. }) = values.get(right) else {
        return None;
    };
    Some((*left, *right))
}

fn float_operand(
    operation: &BodyOperation,
    values: &BTreeMap<String, ExecutionValue>,
) -> Option<f64> {
    let [input] = operation.operands.as_slice() else {
        return None;
    };
    let Some(ExecutionValue::Float { bits, .. }) = values.get(input) else {
        return None;
    };
    Some(f64::from_bits(*bits))
}

fn float_operands(
    operation: &BodyOperation,
    values: &BTreeMap<String, ExecutionValue>,
) -> Option<(f64, f64)> {
    let [left, right] = operation.operands.as_slice() else {
        return None;
    };
    let Some(ExecutionValue::Float { bits: left, .. }) = values.get(left) else {
        return None;
    };
    let Some(ExecutionValue::Float { bits: right, .. }) = values.get(right) else {
        return None;
    };
    Some((f64::from_bits(*left), f64::from_bits(*right)))
}

fn byte_operands(
    operation: &BodyOperation,
    values: &BTreeMap<String, ExecutionValue>,
) -> Option<(i128, i128)> {
    let [left, right] = operation.operands.as_slice() else {
        return None;
    };
    let Some(ExecutionValue::Byte { value: left }) = values.get(left) else {
        return None;
    };
    let Some(ExecutionValue::Byte { value: right }) = values.get(right) else {
        return None;
    };
    Some((*left, *right))
}

fn byte_shift_operands(
    operation: &BodyOperation,
    values: &BTreeMap<String, ExecutionValue>,
) -> Option<(i128, i128)> {
    let [left, right] = operation.operands.as_slice() else {
        return None;
    };
    let Some(ExecutionValue::Byte { value: left }) = values.get(left) else {
        return None;
    };
    let Some(ExecutionValue::Integer { value: right, .. }) = values.get(right) else {
        return None;
    };
    if *right < 0 {
        return None;
    }
    Some((*left, *right))
}

fn sequence_operand<'a>(
    operation: &BodyOperation,
    values: &'a BTreeMap<String, ExecutionValue>,
    index: usize,
) -> Option<&'a [ExecutionValue]> {
    match values.get(operation.operands.get(index)?)? {
        ExecutionValue::Sequence { values } => Some(values),
        _ => None,
    }
}

fn integer_operand(
    operation: &BodyOperation,
    values: &BTreeMap<String, ExecutionValue>,
    index: usize,
) -> Option<i128> {
    match values.get(operation.operands.get(index)?)? {
        ExecutionValue::Integer { value, .. } => Some(*value),
        _ => None,
    }
}

/// Compare logical bytes without allocating temporary strings. Values
/// are validated even past the first difference on malformed IR inputs.
pub(crate) fn compare_byte_sequences(
    predicate: &str,
    left: &ExecutionValue,
    right: &ExecutionValue,
) -> Option<bool> {
    let (ExecutionValue::Sequence { values: a }, ExecutionValue::Sequence { values: b }) =
        (left, right)
    else {
        return None;
    };
    let byte = |v: &ExecutionValue| match v {
        ExecutionValue::Byte { value } => u8::try_from(*value).ok(),
        _ => None,
    };
    if !a.iter().chain(b.iter()).all(|v| byte(v).is_some()) {
        return None;
    }
    let order = a.iter().map(byte).cmp(b.iter().map(byte));
    Some(match predicate {
        "eq" => order.is_eq(),
        "ne" => order.is_ne(),
        "lt" => order.is_lt(),
        "le" => order.is_le(),
        "gt" => order.is_gt(),
        "ge" => order.is_ge(),
        _ => return None,
    })
}

pub(crate) fn compare_bytes(predicate: &str, left: i128, right: i128) -> Option<bool> {
    if !(0..=255).contains(&left) || !(0..=255).contains(&right) {
        return None;
    }
    Some(match predicate {
        "eq" => left == right,
        "ne" => left != right,
        // Byte ordering is unsigned by definition.
        "lt" => left < right,
        "le" => left <= right,
        "gt" => left > right,
        "ge" => left >= right,
        _ => return None,
    })
}

pub(crate) fn evaluate_byte_bitwise(operator: &str, left: i128, right: i128) -> Option<i128> {
    if !(0..=255).contains(&left) || !(0..=255).contains(&right) {
        return None;
    }
    match operator {
        "and" => Some(left & right),
        "or" => Some(left | right),
        "xor" => Some(left ^ right),
        _ => None,
    }
}

/// Byte shifts are total: the count is taken modulo 8 and both shifts are
/// logical (bytes are unsigned by definition).
pub(crate) fn evaluate_byte_shift(operator: &str, byte: i128, count: i128) -> Option<i128> {
    if !(0..=255).contains(&byte) || count < 0 {
        return None;
    }
    let count = (count % 8) as u32;
    match operator {
        "shl" => Some((byte << count) & 0xFF),
        "shr" => Some(byte >> count),
        _ => None,
    }
}

/// Total two's-complement truncation/extension into `bits` width.
/// Widening extends by the declared signedness of the target; narrowing
/// truncates high bits. Total for 1..=126 bits.
pub(crate) fn wrap_to_bits(value: i128, bits: u16, signed: bool) -> Option<i128> {
    if !(1..=126).contains(&bits) {
        return None;
    }
    let modulus = 1_i128.checked_shl(u32::from(bits))?;
    let truncated = value.rem_euclid(modulus);
    if signed {
        let sign = 1_i128.checked_shl(u32::from(bits - 1))?;
        Some(if truncated >= sign {
            truncated - modulus
        } else {
            truncated
        })
    } else {
        Some(truncated)
    }
}

pub(crate) fn compare_integers(
    predicate: &str,
    ty: IntegerType,
    left: i128,
    right: i128,
) -> Option<bool> {
    if !in_range(left, ty) || !in_range(right, ty) {
        return None;
    }
    Some(match predicate {
        "eq" => left == right,
        "ne" => left != right,
        "lt" => left < right,
        "le" => left <= right,
        "gt" => left > right,
        "ge" => left >= right,
        _ => return None,
    })
}

fn collect_operands(
    operation: &BodyOperation,
    values: &BTreeMap<String, ExecutionValue>,
) -> Option<Vec<ExecutionValue>> {
    operation
        .operands
        .iter()
        .map(|operand| values.get(operand).cloned())
        .collect()
}

fn vector_operands<'a>(
    operation: &BodyOperation,
    values: &'a BTreeMap<String, ExecutionValue>,
) -> Option<(&'a [ExecutionValue], &'a [ExecutionValue])> {
    let ExecutionValue::Vector { values: left } = values.get(operation.operands.first()?)? else {
        return None;
    };
    let ExecutionValue::Vector { values: right } = values.get(operation.operands.get(1)?)? else {
        return None;
    };
    (left.len() == right.len()).then_some((left, right))
}

fn mask_operands<'a>(
    operation: &BodyOperation,
    values: &'a BTreeMap<String, ExecutionValue>,
) -> Option<(&'a [bool], &'a [bool])> {
    let ExecutionValue::Mask { lanes: left } = values.get(operation.operands.first()?)? else {
        return None;
    };
    let ExecutionValue::Mask { lanes: right } = values.get(operation.operands.get(1)?)? else {
        return None;
    };
    (left.len() == right.len()).then_some((left, right))
}

pub(crate) fn evaluate_vector_binary(
    operator: &str,
    element_type: &BodyType,
    intent: ArithmeticIntent,
    left: &[ExecutionValue],
    right: &[ExecutionValue],
) -> Option<Vec<ExecutionValue>> {
    let BodyType::Integer(ty) = element_type else {
        return None;
    };
    left.iter()
        .zip(right)
        .map(|(left, right)| {
            let (
                ExecutionValue::Integer {
                    value: left_value,
                    ty: left_ty,
                },
                ExecutionValue::Integer {
                    value: right_value,
                    ty: right_ty,
                },
            ) = (left, right)
            else {
                return None;
            };
            if left_ty != ty || right_ty != ty {
                return None;
            }
            let value = match operator {
                "min" => (*left_value).min(*right_value),
                "max" => (*left_value).max(*right_value),
                _ => evaluate_integer(operator, *ty, intent, *left_value, *right_value)?,
            };
            Some(ExecutionValue::Integer { value, ty: *ty })
        })
        .collect()
}

pub(crate) fn evaluate_vector_compare(
    predicate: &str,
    element_type: &BodyType,
    left: &[ExecutionValue],
    right: &[ExecutionValue],
) -> Option<Vec<bool>> {
    let BodyType::Integer(ty) = element_type else {
        return None;
    };
    left.iter()
        .zip(right)
        .map(|(left, right)| {
            let (
                ExecutionValue::Integer {
                    value: left_value,
                    ty: left_ty,
                },
                ExecutionValue::Integer {
                    value: right_value,
                    ty: right_ty,
                },
            ) = (left, right)
            else {
                return None;
            };
            if left_ty != ty || right_ty != ty {
                return None;
            }
            compare_integers(predicate, *ty, *left_value, *right_value)
        })
        .collect()
}

pub(crate) fn evaluate_vector_reduce(
    operator: &str,
    element_type: &BodyType,
    intent: ArithmeticIntent,
    lanes: &[ExecutionValue],
) -> Option<ExecutionValue> {
    let BodyType::Integer(ty) = element_type else {
        return None;
    };
    let mut values = lanes.iter().map(|lane| match lane {
        ExecutionValue::Integer { value, ty: lane_ty } if lane_ty == ty => Some(*value),
        _ => None,
    });
    let mut reduced = values.next()??;
    for value in values {
        let value = value?;
        reduced = match operator {
            "min" => reduced.min(value),
            "max" => reduced.max(value),
            "sum" => evaluate_integer("add", *ty, intent, reduced, value)?,
            _ => return None,
        };
    }
    Some(ExecutionValue::Integer {
        value: reduced,
        ty: *ty,
    })
}

pub(crate) fn integer_operator_supported(operator: &str, intent: ArithmeticIntent) -> bool {
    matches!(operator, "add" | "sub" | "mul" | "div" | "mod")
        || (matches!(operator, "and" | "or" | "xor" | "shl" | "shr")
            && matches!(intent, ArithmeticIntent::Wrapping))
}

pub(crate) fn evaluate_integer(
    operator: &str,
    ty: IntegerType,
    intent: ArithmeticIntent,
    left: i128,
    right: i128,
) -> Option<i128> {
    if !in_range(left, ty) || !in_range(right, ty) || !(1..=126).contains(&ty.bits) {
        return None;
    }
    if !integer_operator_supported(operator, intent) {
        return None;
    }
    if matches!(intent, ArithmeticIntent::Wrapping) {
        return evaluate_wrapping_integer(operator, ty, left, right);
    }
    if matches!(operator, "and" | "or" | "xor") {
        return evaluate_bitwise(operator, ty, left, right);
    }
    let result_bits = match intent {
        ArithmeticIntent::Widening { bits } => bits,
        _ => ty.bits,
    };
    if crate::arithmetic_result_type(operator, ty, intent)
        != Some(IntegerType {
            bits: result_bits,
            signed: ty.signed,
        })
    {
        return None;
    }
    if !(1..=126).contains(&result_bits) {
        return None;
    }
    crate::IntegerOperation {
        operator: operator.to_owned(),
        operand_type: ty,
        left,
        right,
        intent,
    }
    .evaluate()
    .value
}

/// Allocation-free wrapping integer evaluation for the dominant SSA scalar
/// path. The general `IntegerOperation` model remains authoritative for
/// checked, saturating, trapping, and widening intent; wrapping operations
/// use the same formulas directly without constructing a temporary owned
/// operator string on every instruction.
fn evaluate_wrapping_integer(
    operator: &str,
    ty: IntegerType,
    left: i128,
    right: i128,
) -> Option<i128> {
    match operator {
        "add" => wrap_to_bits(left.wrapping_add(right), ty.bits, ty.signed),
        "sub" => wrap_to_bits(left.wrapping_sub(right), ty.bits, ty.signed),
        "mul" => wrap_to_bits(left.wrapping_mul(right), ty.bits, ty.signed),
        "div" => (right != 0)
            .then(|| left.wrapping_div(right))
            .and_then(|value| wrap_to_bits(value, ty.bits, ty.signed)),
        "mod" => (right != 0)
            .then(|| left.wrapping_rem(right))
            .and_then(|value| wrap_to_bits(value, ty.bits, ty.signed)),
        "and" | "or" | "xor" => evaluate_bitwise(operator, ty, left, right),
        "shl" | "shr" if right >= 0 => {
            let bits = u32::from(ty.bits);
            let count = (right as u128 % u128::from(bits)) as u32;
            let mask = (1_u128 << bits) - 1;
            let unsigned = (left as u128) & mask;
            let shifted = match operator {
                "shl" => (unsigned << count) & mask,
                "shr" if !ty.signed => unsigned >> count,
                "shr" => (left >> count) as u128 & mask,
                _ => return None,
            };
            wrap_to_bits(i128::try_from(shifted).ok()?, ty.bits, ty.signed)
        }
        "shl" | "shr" => None,
        _ => None,
    }
}

fn evaluate_bitwise(operator: &str, ty: IntegerType, left: i128, right: i128) -> Option<i128> {
    let (_, maximum) = integer_limits(ty.bits, false)?;
    let left = left.rem_euclid(maximum.checked_add(1)?);
    let right = right.rem_euclid(maximum.checked_add(1)?);
    let value = match operator {
        "and" => left & right,
        "or" => left | right,
        "xor" => left ^ right,
        _ => return None,
    };
    if ty.signed {
        let sign = 1_i128.checked_shl(u32::from(ty.bits - 1))?;
        let modulus = maximum.checked_add(1)?;
        Some(if value >= sign {
            value - modulus
        } else {
            value
        })
    } else {
        Some(value)
    }
}

fn integer_limits(bits: u16, signed: bool) -> Option<(i128, i128)> {
    if !(1..=126).contains(&bits) {
        return None;
    }
    if signed {
        let top = 1_i128.checked_shl(u32::from(bits - 1))?;
        Some((-top, top - 1))
    } else {
        let maximum = 1_i128.checked_shl(u32::from(bits))?.checked_sub(1)?;
        Some((0, maximum))
    }
}

fn in_range(value: i128, ty: IntegerType) -> bool {
    integer_limits(ty.bits, ty.signed)
        .is_some_and(|(minimum, maximum)| (minimum..=maximum).contains(&value))
}

fn assign_block_arguments(
    blocks: &BTreeMap<&str, &BodyBlock>,
    target: &str,
    arguments: &[String],
    values: &BTreeMap<String, ExecutionValue>,
    destination: &mut BTreeMap<String, ExecutionValue>,
) -> bool {
    let Some(block) = blocks.get(target).copied() else {
        return false;
    };
    if block.parameters.len() != arguments.len() {
        return false;
    }
    let resolved = arguments
        .iter()
        .map(|argument| values.get(argument).cloned())
        .collect::<Option<Vec<_>>>();
    let Some(resolved) = resolved else {
        return false;
    };
    for (parameter, value) in block.parameters.iter().zip(resolved) {
        destination.insert(parameter.id.clone(), value);
    }
    true
}

fn consume_step(result: &mut ExecutionResult, budget: u64) -> bool {
    if result.steps >= budget {
        false
    } else {
        result.steps += 1;
        true
    }
}

fn record_trace(
    result: &mut ExecutionResult,
    program: &Program,
    body: &FunctionBody,
    function: &Function,
    block: &BodyBlock,
    operation: Option<&BodyOperation>,
    event: &str,
) {
    if result.trace.len() >= MAX_TRACE_ENTRIES {
        result.trace_truncated = true;
        return;
    }
    result.trace.push(ExecutionTraceEntry {
        step: result.steps,
        block: body.block_identity(
            function.identity_namespace(&program.module),
            &function.name,
            &block.id,
        ),
        operation: operation.map(|operation| {
            operation.identity(
                function.identity_namespace(&program.module),
                &function.name,
                &block.id,
            )
        }),
        event: event.to_owned(),
    });
}

fn observable_result(result: &ExecutionResult) -> String {
    let effects = result
        .effects
        .iter()
        .map(|effect| (&effect.kind, &effect.target, &effect.capability))
        .collect::<Vec<_>>();
    serde_json::to_string(&(
        result.status,
        &result.returned,
        result.failure.as_ref().map(|failure| &failure.reason),
        effects,
    ))
    .expect("execution result is serializable")
}

pub fn compare(
    baseline: &Program,
    candidate: &Program,
    corpus: &ExecutionCorpus,
) -> ExecutionComparison {
    let baseline_subject = subject(
        baseline,
        &corpus
            .cases
            .first()
            .map(|case_| case_.request.target.clone()),
    );
    let candidate_subject = subject(
        candidate,
        &corpus
            .cases
            .first()
            .map(|case_| case_.request.target.clone()),
    );
    let mut mismatches = Vec::new();
    let mut matching_cases = 0;
    let mut mismatching_cases = 0;
    let mut invalid_case = false;
    for case_ in &corpus.cases {
        let left = execute_with_policy(baseline, &case_.request);
        let right = execute_with_policy(candidate, &case_.request);
        invalid_case |= left.status == ExecutionStatus::InvalidRequest
            || right.status == ExecutionStatus::InvalidRequest;
        if observable_result(&left) == observable_result(&right) {
            matching_cases += 1;
        } else {
            mismatching_cases += 1;
            if mismatches.is_empty() {
                mismatches.push(ExecutionMismatch {
                    case_id: case_.id.clone(),
                    baseline: left,
                    candidate: right,
                });
            }
        }
    }
    let invalid = invalid_case
        || !execution_corpus_schema_supported(&corpus.schema_version)
        || corpus.cases.is_empty()
        || corpus.cases.iter().any(|case_| case_.id.trim().is_empty());
    let status = if invalid {
        ComparisonStatus::InvalidInput
    } else if mismatching_cases == 0 {
        ComparisonStatus::EquivalentOverCorpus
    } else {
        ComparisonStatus::MismatchDetected
    };
    ExecutionComparison {
        schema_version: EXECUTION_COMPARISON_SCHEMA_VERSION.to_owned(),
        status,
        epistemic_note: "agreement is bounded corpus behavioral evidence, not universal semantic equivalence or compiler correctness".to_owned(),
        corpus_name: corpus.name.clone(),
        corpus_size: corpus.cases.len(),
        matching_cases,
        mismatching_cases,
        mismatches_truncated: mismatching_cases > mismatches.len(),
        baseline: baseline_subject,
        candidate: candidate_subject,
        mismatches,
    }
}

fn subject(program: &Program, target: &Option<ExecutionTarget>) -> ExecutionSubject {
    let (module, function) = target
        .as_ref()
        .map(|target| (target.module.clone(), target.function.clone()))
        .unwrap_or_else(|| (program.module.clone(), String::new()));
    let function_identity = (!function.is_empty()).then(|| {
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
    });
    let program_identity = program
        .semantic_identities()
        .objects
        .into_iter()
        .find(|record| record.kind == crate::IdentityKind::Program)
        .map(|record| record.identity);
    ExecutionSubject {
        module,
        function,
        program_identity,
        program_fingerprint: program.content_fingerprint().ok(),
        function_identity,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RecordType, SsaFiniteType, SsaFiniteVariant, SsaTraceMap};

    #[test]
    fn selected_ssa_digest_uses_language_owned_finite_projection() {
        let finite_identity = SemanticId("mncs:0.2:finite-type:test::Verdict::".to_owned());
        let pass_identity = SemanticId("mncs:0.2:finite-variant:test::Verdict::PASS::".to_owned());
        let finite_type = FiniteType {
            identity: finite_identity.clone(),
            name: "Verdict".to_owned(),
            variants: vec![FiniteVariant {
                identity: pass_identity.clone(),
                name: "PASS".to_owned(),
                discriminant: 0,
                payload: Vec::new(),
            }],
        };
        let module = SsaModule {
            schema_version: crate::SSA_SCHEMA_VERSION.to_owned(),
            identity: SemanticId("mncs:test:ssa".to_owned()),
            semantic_identity: SemanticId("mncs:test:program".to_owned()),
            hir_fingerprint: "00".repeat(32),
            binding_table: None,
            record_types: Vec::new(),
            finite_types: vec![SsaFiniteType {
                identity: finite_identity.clone(),
                name: "Verdict".to_owned(),
                variants: vec![SsaFiniteVariant {
                    identity: pass_identity.clone(),
                    name: "PASS".to_owned(),
                    discriminant: 0,
                    payload: Vec::new(),
                }],
            }],
            functions: Vec::new(),
            obligations: Vec::new(),
            trace: SsaTraceMap {
                entries: Vec::new(),
            },
            transformations: Vec::new(),
            generic_specializations: Vec::new(),
            proof_relationships: Vec::new(),
        };
        let program = Program {
            schema_version: crate::SUPPORTED_SCHEMA_VERSION.to_owned(),
            module: "test".to_owned(),
            dependencies: Vec::new(),
            finite_types: vec![finite_type],
            record_types: Vec::new(),
            assumptions: Vec::new(),
            binding_table: None,
            functions: Vec::new(),
            generic_specializations: Vec::new(),
        };
        let expected = BodyType::Finite {
            identity: finite_identity.clone(),
            name: "Verdict".to_owned(),
        };
        let value = ExecutionValue::Finite {
            type_identity: finite_identity,
            variant_identity: pass_identity,
            discriminant: 0,
            payload: Arc::new(Vec::new()),
        };

        assert_eq!(
            structured_digest_ssa_value(&module, &expected, &value).unwrap(),
            structured_digest_value(&program, &expected, &value).unwrap(),
        );
        let legacy_module = SsaModule {
            schema_version: crate::SSA_SCHEMA_VERSION_PRE_FINITE_TYPES.to_owned(),
            finite_types: Vec::new(),
            ..module
        };
        assert!(
            structured_digest_ssa_value(&legacy_module, &expected, &value)
                .unwrap_err()
                .contains("is not linked")
        );
    }

    #[test]
    fn body_runtime_profile_attributes_nested_steps_to_the_callee() {
        let mut profile = BodyExecutionProfile {
            enabled: true,
            started: Some(Instant::now()),
            frames: Vec::new(),
            functions: BTreeMap::new(),
        };
        let parent = ExecutionTarget {
            module: "test.profile".to_owned(),
            function: "parent".to_owned(),
        };
        let child = ExecutionTarget {
            module: "test.profile".to_owned(),
            function: "child".to_owned(),
        };

        profile.enter(&parent);
        profile.enter(&child);
        profile.leave(3);
        profile.leave(7);

        let parent_profile = &profile.functions[&function_id("test.profile", "parent").0];
        let child_profile = &profile.functions[&function_id("test.profile", "child").0];
        assert_eq!(parent_profile.calls, 1);
        assert_eq!(parent_profile.steps, 4);
        assert_eq!(child_profile.calls, 1);
        assert_eq!(child_profile.steps, 3);
        assert!(parent_profile.exclusive_ns <= parent_profile.inclusive_ns);
        assert!(child_profile.exclusive_ns <= child_profile.inclusive_ns);
        assert!(profile.frames.is_empty());
    }

    #[test]
    fn body_runtime_progress_is_bounded_by_frame_step_interval() {
        let mut frame = ActiveBodyProfileFrame {
            function: function_id("test.profile", "loop").0,
            started: Instant::now(),
            child_elapsed_ns: 0,
            child_steps: 0,
            last_progress_steps: 0,
        };

        assert!(!frame.progress_due(249_999));
        assert!(frame.progress_due(250_000));
        assert!(!frame.progress_due(400_000));
        assert!(frame.progress_due(500_000));
    }

    #[test]
    fn disabled_body_runtime_profile_keeps_no_frame_or_function_samples() {
        let mut profile = BodyExecutionProfile {
            enabled: false,
            started: None,
            frames: Vec::new(),
            functions: BTreeMap::new(),
        };
        let target = ExecutionTarget {
            module: "test.profile".to_owned(),
            function: "parent".to_owned(),
        };

        profile.enter(&target);
        profile.progress("test.profile", "parent", "entry", 0, 250_000, 500_000);
        profile.leave(7);

        assert!(profile.frames.is_empty());
        assert!(profile.functions.is_empty());
    }

    #[test]
    fn body_call_reuses_only_same_typed_validated_parameters() {
        let sequence = BodyType::Sequence {
            element: Box::new(BodyType::Sequence {
                element: Box::new(BodyType::Byte),
                bound: SequenceBound::UpTo(1024),
            }),
            bound: SequenceBound::UpTo(1024),
        };
        let different_sequence = BodyType::Sequence {
            element: Box::new(BodyType::Sequence {
                element: Box::new(BodyType::Byte),
                bound: SequenceBound::UpTo(512),
            }),
            bound: SequenceBound::UpTo(512),
        };
        let trusted_values = vec![BodyParameter {
            id: "pages".to_owned(),
            name: "pages".to_owned(),
            ty: sequence.clone(),
        }];
        let page = ExecutionValue::Sequence {
            values: Arc::new(vec![ExecutionValue::Byte { value: 32 }; 1024]),
        };
        let small_pages = ExecutionValue::Sequence {
            values: Arc::new(vec![page.clone()]),
        };
        let large_pages = ExecutionValue::Sequence {
            values: Arc::new(vec![page.clone(), page]),
        };
        let reusable_parameters = trusted_values.iter().collect::<Vec<_>>();
        assert!(sequence_validation_work_is_large(&large_pages));
        assert!(!sequence_validation_work_is_large(&small_pages));

        assert!(argument_validation_can_be_reused(
            "pages",
            Some(&sequence),
            Some(&sequence),
            &reusable_parameters,
        ));
        assert!(!argument_validation_can_be_reused(
            "pages",
            Some(&sequence),
            Some(&different_sequence),
            &reusable_parameters,
        ));
        assert!(!argument_validation_can_be_reused(
            "computed_pages",
            Some(&sequence),
            Some(&sequence),
            &reusable_parameters,
        ));
        assert!(!argument_validation_can_be_reused(
            "pages",
            None,
            Some(&sequence),
            &reusable_parameters,
        ));
        assert!(!argument_validation_can_be_reused(
            "pages",
            Some(&sequence),
            Some(&sequence),
            &[],
        ));
    }

    #[test]
    fn abi_validation_resolves_nominal_records_inside_bounded_sequences() {
        let point_identity = SemanticId("mncs:0.2:record-type:test::Point::".to_owned());
        let program = Program {
            schema_version: "0.1".to_owned(),
            module: "test".to_owned(),
            dependencies: Vec::new(),
            finite_types: Vec::new(),
            record_types: vec![RecordType {
                identity: point_identity.clone(),
                name: "Point".to_owned(),
                fields: Vec::new(),
            }],
            assumptions: Vec::new(),
            binding_table: None,
            functions: Vec::new(),
            generic_specializations: Vec::new(),
        };
        let point = || ExecutionValue::Record {
            type_identity: point_identity.clone(),
            name: "Point".to_owned(),
            fields: Arc::new(Vec::new()),
        };
        let value = ExecutionValue::Sequence {
            values: Arc::new(vec![point(), point()]),
        };

        assert!(value_matches_named_type(
            &program,
            &value,
            "[Point; 2]",
            "test"
        ));
    }

    #[test]
    fn arc_backed_aggregate_values_preserve_json_round_trip_and_equality() {
        let integer = ExecutionValue::Integer {
            value: 7,
            ty: IntegerType {
                bits: 32,
                signed: true,
            },
        };
        let sequence = ExecutionValue::Sequence {
            values: Arc::new(vec![
                integer.clone(),
                ExecutionValue::Boolean { value: true },
            ]),
        };
        let record = ExecutionValue::Record {
            type_identity: SemanticId("mncs:test:record".to_owned()),
            name: "Pair".to_owned(),
            fields: Arc::new(vec![
                ("left".to_owned(), integer.clone()),
                ("items".to_owned(), sequence.clone()),
            ]),
        };
        let values = vec![
            ExecutionValue::Finite {
                type_identity: SemanticId("mncs:test:finite".to_owned()),
                variant_identity: SemanticId("mncs:test:finite:Some".to_owned()),
                discriminant: 1,
                payload: Arc::new(vec![("pair".to_owned(), record)]),
            },
            sequence,
            ExecutionValue::Vector {
                values: Arc::new(vec![integer]),
            },
            ExecutionValue::Mask {
                lanes: Arc::new(vec![true, false, true]),
            },
        ];
        let encoded = serde_json::to_string(&values).expect("aggregate JSON");
        let decoded: Vec<ExecutionValue> = serde_json::from_str(&encoded).expect("round trip");
        assert_eq!(decoded, values);
        assert_eq!(
            serde_json::to_string(&decoded).expect("canonical JSON"),
            encoded
        );
    }

    #[test]
    fn comparison_predicates_use_signed_and_unsigned_domains() {
        let signed = IntegerType {
            bits: 8,
            signed: true,
        };
        let unsigned = IntegerType {
            bits: 8,
            signed: false,
        };
        assert!(compare_integers("lt", signed, -1, 1).unwrap());
        assert!(!compare_integers("lt", unsigned, 255, 1).unwrap());
    }

    #[test]
    fn arithmetic_edges_are_explicit_and_host_safe() {
        let ty = IntegerType {
            bits: 8,
            signed: true,
        };
        assert_eq!(
            evaluate_integer("add", ty, ArithmeticIntent::Wrapping, 127, 1),
            Some(-128)
        );
        assert_eq!(
            evaluate_integer("add", ty, ArithmeticIntent::Checked, 127, 1),
            None
        );
        assert_eq!(
            evaluate_integer("add", ty, ArithmeticIntent::Saturating, 127, 1),
            Some(127)
        );
        assert_eq!(
            evaluate_integer("sub", ty, ArithmeticIntent::Wrapping, -128, 1),
            Some(127)
        );
        assert_eq!(
            evaluate_integer("mul", ty, ArithmeticIntent::Saturating, 64, 2),
            Some(127)
        );
        assert_eq!(
            evaluate_integer("xor", ty, ArithmeticIntent::Wrapping, -1, 1),
            Some(-2)
        );
        let unsigned = IntegerType {
            bits: 8,
            signed: false,
        };
        assert_eq!(
            evaluate_integer("mul", unsigned, ArithmeticIntent::Wrapping, 255, 2),
            Some(254)
        );
        assert_eq!(
            evaluate_integer("mul", unsigned, ArithmeticIntent::Checked, 255, 2),
            None
        );
        assert_eq!(
            evaluate_integer("mul", unsigned, ArithmeticIntent::Saturating, 255, 2),
            Some(255)
        );
    }

    #[test]
    fn trace_is_bounded() {
        let mut result = ExecutionResult::empty(&ExecutionRequest {
            schema_version: EXECUTION_REQUEST_SCHEMA_VERSION.to_owned(),
            target: ExecutionTarget {
                module: "m".to_owned(),
                function: "f".to_owned(),
            },
            arguments: Vec::new(),
            step_budget: 1,
            type_arguments: Vec::new(),
            policy: ExecutionPolicy::default(),
            host_grants: Vec::new(),
            call_depth_budget: None,
        });
        result.trace = (0..MAX_TRACE_ENTRIES)
            .map(|step| ExecutionTraceEntry {
                step: step as u64,
                block: SemanticId("b".to_owned()),
                operation: None,
                event: "x".to_owned(),
            })
            .collect();
        record_trace(
            &mut result,
            &Program {
                schema_version: "0.1".to_owned(),
                module: "m".to_owned(),
                dependencies: Vec::new(),
                finite_types: Vec::new(),
                record_types: Vec::new(),
                assumptions: Vec::new(),
                binding_table: None,
                generic_specializations: Vec::new(),
                functions: Vec::new(),
            },
            &FunctionBody {
                schema_version: "0.2".to_owned(),
                entry: "b".to_owned(),
                parameters: Vec::new(),
                generic_params: Vec::new(),
                cycle_policy: crate::BodyCyclePolicy::Legacy,
                bounded_iterations: Vec::new(),
                blocks: Vec::new(),
            },
            &Function {
                home_module: None,
                is_test: false,
                generic_params: Vec::new(),
                name: "f".to_owned(),
                inputs: Vec::new(),
                outputs: Vec::new(),
                contracts: Vec::new(),
                effects: Vec::new(),
                capabilities: Vec::new(),
                assumptions: Vec::new(),
                evidence: Vec::new(),
                failure: crate::FailureMode::Isolated,
                body: None,
            },
            &BodyBlock {
                id: "b".to_owned(),
                parameters: Vec::new(),
                operations: Vec::new(),
                terminator: BodyTerminator::Return { values: Vec::new() },
            },
            None,
            "block_enter",
        );
        assert!(result.trace_truncated);
    }

    #[test]
    fn stateful_trace_threads_previous_logical_results_and_hashes_every_transition() {
        let integer = |value| ExecutionValue::Integer {
            value,
            ty: IntegerType {
                bits: 64,
                signed: true,
            },
        };
        let case = StatefulExecutionCase {
            id: "increment-sequence".to_owned(),
            steps: vec![
                StatefulExecutionStep {
                    id: "init".to_owned(),
                    target: ExecutionTarget {
                        module: "m".to_owned(),
                        function: "init".to_owned(),
                    },
                    arguments: Vec::new(),
                    step_budget: 4,
                    type_arguments: Vec::new(),
                    policy: ExecutionPolicy::default(),
                    expected: None,
                    expected_status: Some(ExecutionStatus::Returned),
                    observe_returned: false,
                },
                StatefulExecutionStep {
                    id: "next".to_owned(),
                    target: ExecutionTarget {
                        module: "m".to_owned(),
                        function: "next".to_owned(),
                    },
                    arguments: vec![StatefulArgument::PreviousResult {
                        step_id: "init".to_owned(),
                        result_index: 0,
                    }],
                    step_budget: 4,
                    type_arguments: Vec::new(),
                    policy: ExecutionPolicy::default(),
                    expected: None,
                    expected_status: Some(ExecutionStatus::Returned),
                    observe_returned: true,
                },
            ],
            maximum_calls: 2,
            maximum_total_steps: Some(8),
            expected_final: Some(vec![integer(2)]),
            expected_final_status: Some(ExecutionStatus::Returned),
        };
        let result = execute_stateful_case("test-corpus", &case, |request| {
            assert_eq!(
                request.target.function,
                if request.arguments.is_empty() {
                    "init"
                } else {
                    "next"
                }
            );
            let value = request
                .arguments
                .first()
                .and_then(|value| match value {
                    ExecutionValue::Integer { value, .. } => Some(*value + 1),
                    _ => None,
                })
                .unwrap_or(1);
            StatefulCallResult {
                status: ExecutionStatus::Returned,
                returned: vec![integer(value)],
                steps: 1,
                effects: Vec::new(),
                failure: None,
                program_identity: Some(SemanticId("program".to_owned())),
                program_fingerprint: Some("fingerprint".to_owned()),
            }
        });
        assert_eq!(result.status, ExecutionStatus::Returned);
        assert_eq!(result.returned, vec![integer(2)]);
        assert_eq!(result.observations.len(), 2);
        assert!(result.observations[0].returned_digest.is_some());
        assert!(result.observations[0].returned.is_none());
        assert!(result.observations[1].returned.is_some());
        assert!(result.identity_is_valid());
        let mut mutant = result.clone();
        mutant.observations[0].returned_digest = Some("mutated-transition".to_owned());
        mutant.seal();
        let comparison = compare_stateful_results("test-corpus", &[result], &[mutant]);
        assert_eq!(comparison.status, ComparisonStatus::MismatchDetected);
        assert_eq!(comparison.mismatching_cases, 1);
    }

    #[test]
    fn stateful_trace_rejects_forward_result_references_before_execution() {
        let case = StatefulExecutionCase {
            id: "forward-reference".to_owned(),
            steps: vec![StatefulExecutionStep {
                id: "first".to_owned(),
                target: ExecutionTarget {
                    module: "m".to_owned(),
                    function: "f".to_owned(),
                },
                arguments: vec![StatefulArgument::PreviousResult {
                    step_id: "later".to_owned(),
                    result_index: 0,
                }],
                step_budget: 1,
                type_arguments: Vec::new(),
                policy: ExecutionPolicy::default(),
                expected: None,
                expected_status: None,
                observe_returned: false,
            }],
            maximum_calls: 1,
            maximum_total_steps: None,
            expected_final: None,
            expected_final_status: None,
        };
        let mut called = false;
        let result = execute_stateful_case("test-corpus", &case, |_| {
            called = true;
            panic!("invalid stateful case must not reach the backend");
        });
        assert_eq!(result.status, ExecutionStatus::InvalidRequest);
        assert!(!called);
        assert!(result.failure.is_some());
        assert!(result.identity_is_valid());
    }

    #[test]
    fn stateful_prefix_checkpoint_reuses_only_the_verified_prefix() {
        let integer = |value| ExecutionValue::Integer {
            value,
            ty: IntegerType {
                bits: 64,
                signed: true,
            },
        };
        let previous = |step_id: &str| StatefulArgument::PreviousResult {
            step_id: step_id.to_owned(),
            result_index: 0,
        };
        let step =
            |id: &str, function: &str, arguments: Vec<StatefulArgument>| StatefulExecutionStep {
                id: id.to_owned(),
                target: ExecutionTarget {
                    module: "m".to_owned(),
                    function: function.to_owned(),
                },
                arguments,
                step_budget: 4,
                type_arguments: Vec::new(),
                policy: ExecutionPolicy::default(),
                expected: None,
                expected_status: Some(ExecutionStatus::Returned),
                observe_returned: false,
            };
        let case = StatefulExecutionCase {
            id: "checkpointed-sequence".to_owned(),
            steps: vec![
                step("init", "init", Vec::new()),
                step("next", "next", vec![previous("init")]),
                step("finish", "finish", vec![previous("next")]),
            ],
            maximum_calls: 3,
            maximum_total_steps: Some(12),
            expected_final: None,
            expected_final_status: Some(ExecutionStatus::Returned),
        };
        let mut first_requests = 0;
        let (_first, checkpoints) =
            execute_stateful_case_with_checkpoint("test-corpus", &case, None, &[1], |request| {
                first_requests += 1;
                let value = request
                    .arguments
                    .first()
                    .and_then(|value| match value {
                        ExecutionValue::Integer { value, .. } => Some(*value + 1),
                        _ => None,
                    })
                    .unwrap_or(1);
                StatefulCallResult {
                    status: ExecutionStatus::Returned,
                    returned: vec![integer(value)],
                    steps: 1,
                    effects: Vec::new(),
                    failure: None,
                    program_identity: Some(SemanticId("program".to_owned())),
                    program_fingerprint: Some("fingerprint".to_owned()),
                }
            });
        assert_eq!(first_requests, 3);
        assert_eq!(checkpoints.len(), 1);
        assert!(checkpoints[0].identity_is_valid_for("test-corpus", &case));

        let mut resumed_requests = 0;
        let (resumed, no_checkpoints) = execute_stateful_case_with_checkpoint(
            "test-corpus",
            &case,
            checkpoints.first(),
            &[],
            |request| {
                resumed_requests += 1;
                let value = request
                    .arguments
                    .first()
                    .and_then(|value| match value {
                        ExecutionValue::Integer { value, .. } => Some(*value + 1),
                        _ => None,
                    })
                    .unwrap_or(1);
                StatefulCallResult {
                    status: ExecutionStatus::Returned,
                    returned: vec![integer(value)],
                    steps: 1,
                    effects: Vec::new(),
                    failure: None,
                    program_identity: Some(SemanticId("program".to_owned())),
                    program_fingerprint: Some("fingerprint".to_owned()),
                }
            },
        );
        assert_eq!(resumed_requests, 2);
        assert!(no_checkpoints.is_empty());
        assert_eq!(resumed.returned, vec![integer(3)]);
        assert!(resumed.identity_is_valid());

        let scope_a = SemanticId("mncs:test:artifact:a".to_owned());
        let scope_b = SemanticId("mncs:test:artifact:b".to_owned());
        let (_scoped, scoped_checkpoints) = execute_stateful_case_with_checkpoint_scoped(
            Some(&scope_a),
            "test-corpus",
            &case,
            None,
            &[1],
            |_request| StatefulCallResult {
                status: ExecutionStatus::Returned,
                returned: vec![integer(1)],
                steps: 1,
                effects: Vec::new(),
                failure: None,
                program_identity: Some(SemanticId("program".to_owned())),
                program_fingerprint: Some("fingerprint".to_owned()),
            },
        );
        let scoped_checkpoint = scoped_checkpoints.first().expect("scoped checkpoint");
        assert!(scoped_checkpoint.identity_is_valid_for_scope(
            "test-corpus",
            &case,
            Some(&scope_a)
        ));
        assert!(!scoped_checkpoint.identity_is_valid_for_scope(
            "test-corpus",
            &case,
            Some(&scope_b)
        ));

        // The exact prefix may be shared with a sibling whose suffix
        // diverges, but state, policy, bounds, and the checkpoint seal may
        // not be laundered across mutations.
        let mut sibling = case.clone();
        sibling.steps[2].target.function = "different-finish".to_owned();
        assert!(scoped_checkpoint.identity_is_valid_for_scope(
            "test-corpus",
            &sibling,
            Some(&scope_a)
        ));
        let mut changed_policy = case.clone();
        changed_policy.steps[0].step_budget += 1;
        assert!(!scoped_checkpoint.identity_is_valid_for_scope(
            "test-corpus",
            &changed_policy,
            Some(&scope_a)
        ));
        let mut changed_result_index = case.clone();
        changed_result_index.steps[1].arguments = vec![StatefulArgument::PreviousResult {
            step_id: "init".to_owned(),
            result_index: 1,
        }];
        assert!(!scoped_checkpoint.identity_is_valid_for_scope(
            "test-corpus",
            &changed_result_index,
            Some(&scope_a)
        ));
        let mut out_of_range = scoped_checkpoint.clone();
        out_of_range.next_step_index = case.steps.len() + 1;
        assert!(!out_of_range.identity_is_valid_for_scope("test-corpus", &case, Some(&scope_a)));
        let mut changed_state = scoped_checkpoint.clone();
        changed_state.returned.push(integer(99));
        assert!(!changed_state.identity_is_valid_for_scope("test-corpus", &case, Some(&scope_a)));
    }

    #[test]
    fn host_seed_requests_collect_top_level_and_stateful_instantiations_once() {
        let typed =
            |module: &str, function: &str, args: Vec<ExecutionTypeArgument>| ExecutionRequest {
                schema_version: EXECUTION_REQUEST_SCHEMA_VERSION.to_owned(),
                target: ExecutionTarget {
                    module: module.to_owned(),
                    function: function.to_owned(),
                },
                arguments: Vec::new(),
                type_arguments: args,
                step_budget: 8,
                policy: ExecutionPolicy::default(),
                host_grants: Vec::new(),
                call_depth_budget: None,
            };
        let nat8 = vec![ExecutionTypeArgument::Nat { value: 8 }];
        let corpus = ExecutionCorpus {
            schema_version: "0.1".to_owned(),
            name: "seed-probe".to_owned(),
            cases: vec![
                ExecutionCase {
                    id: "bare".to_owned(),
                    request: typed("m", "concrete", Vec::new()),
                    expected: None,
                    expected_status: None,
                    maximum_steps: None,
                    expected_effects: Vec::new(),
                    prohibit_unexpected_effects: false,
                },
                ExecutionCase {
                    id: "host".to_owned(),
                    request: typed("m", "fill", nat8.clone()),
                    expected: None,
                    expected_status: None,
                    maximum_steps: None,
                    expected_effects: Vec::new(),
                    prohibit_unexpected_effects: false,
                },
                // A duplicate spelling of the same instantiation seeds once.
                ExecutionCase {
                    id: "host-again".to_owned(),
                    request: typed("m", "fill", nat8.clone()),
                    expected: None,
                    expected_status: None,
                    maximum_steps: None,
                    expected_effects: Vec::new(),
                    prohibit_unexpected_effects: false,
                },
            ],
            properties: Vec::new(),
            stateful_cases: vec![StatefulExecutionCase {
                id: "steps".to_owned(),
                steps: vec![StatefulExecutionStep {
                    id: "grow".to_owned(),
                    target: ExecutionTarget {
                        module: "m".to_owned(),
                        function: "fill".to_owned(),
                    },
                    arguments: Vec::new(),
                    type_arguments: nat8.clone(),
                    step_budget: 8,
                    policy: ExecutionPolicy::default(),
                    expected: None,
                    expected_status: None,
                    observe_returned: false,
                }],
                maximum_calls: 1,
                maximum_total_steps: None,
                expected_final: None,
                expected_final_status: None,
            }],
        };
        let seeds = host_seed_requests(&corpus);
        assert_eq!(
            seeds.len(),
            1,
            "one instantiation, however named: {seeds:?}"
        );
        assert_eq!(seeds[0].module, "m");
        assert_eq!(seeds[0].function, "fill");
        assert_eq!(seeds[0].type_arguments, nat8);
    }

    #[test]
    fn stateful_steps_carry_type_arguments_into_backend_requests() {
        let case = StatefulExecutionCase {
            id: "generic-step".to_owned(),
            steps: vec![StatefulExecutionStep {
                id: "grow".to_owned(),
                target: ExecutionTarget {
                    module: "m".to_owned(),
                    function: "fill".to_owned(),
                },
                arguments: Vec::new(),
                type_arguments: vec![ExecutionTypeArgument::Nat { value: 8 }],
                step_budget: 8,
                policy: ExecutionPolicy::default(),
                expected: None,
                expected_status: Some(ExecutionStatus::Returned),
                observe_returned: false,
            }],
            maximum_calls: 1,
            maximum_total_steps: None,
            expected_final: None,
            expected_final_status: Some(ExecutionStatus::Returned),
        };
        let result = execute_stateful_case("test-corpus", &case, |request| {
            assert_eq!(
                request.type_arguments,
                vec![ExecutionTypeArgument::Nat { value: 8 }],
                "step type arguments reach the backend request"
            );
            assert_eq!(request.target.function, "fill");
            StatefulCallResult {
                status: ExecutionStatus::Returned,
                returned: Vec::new(),
                steps: 1,
                effects: Vec::new(),
                failure: None,
                program_identity: None,
                program_fingerprint: None,
            }
        });
        assert_eq!(result.status, ExecutionStatus::Returned);
    }
}
