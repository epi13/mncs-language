//! Replaceable backend adapters for MNCS selected SSA.
//!
//! The language owns legality. Adapters consume an explicit target/backend
//! envelope and produce identity-bound realizations. No adapter is the
//! definition of MNCS.

mod c11;
mod composite;
mod cranelift_backend;
mod external;
mod llvm;
mod lower;
mod matrix;
mod native;
mod promises;
mod scalar;
mod support;
mod wasm;

use std::collections::BTreeMap;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Instant;

use mncs_model::{
    execute_ssa_module, execute_ssa_module_prevalidated,
    execute_stateful_case_with_checkpoint_scoped, stateful_prefix_identity, ArtifactRepresentation,
    BackendArtifact, BackendCapabilityManifest, BackendConfiguration, BackendEvidence,
    BackendFunctionValueContract, BackendIdentity, BackendResult, BackendValueContract,
    BodyExecutionSession, BodyType, CompilerArtifactRef, CompilerDiagnostic,
    CompilerDiagnosticKind, ExecutionCorpus, ExecutionFailure, ExecutionRequest, ExecutionResult,
    ExecutionStatus, ExecutionTarget, ExecutionValue, HostExecutionValue, HostGrant, IntegerType,
    Program, SemanticId, SsaExecutionSession, SsaModule, StatefulCallResult, StatefulExecutionCase,
    StatefulExecutionCheckpoint, StatefulExecutionResult, TargetContractRef, TargetLoweringPlan,
    TransformationStatus, BACKEND_ARTIFACT_SCHEMA_VERSION, COMPILER_ARTIFACT_SCHEMA_VERSION,
    LAYERED_EXECUTION_COMPARISON_INTERPRETATION, PORTABLE_WASM_MVP_BACKEND_NAME,
    PORTABLE_WASM_MVP_BACKEND_VERSION, PORTABLE_WASM_MVP_TARGET, SSA_SCHEMA_VERSION,
};
use serde::{Deserialize, Serialize};

use crate::lower::lower_module;
use crate::support::{function_value_contracts, validate_realizable_ssa};
use crate::wasm::{decode_module, encode_module, execute_function_typed, WASM_MAGIC, WASM_VERSION};

pub const PORTABLE_WASM_FORMAT: &str = "application/wasm; mncs-portable-wasm-mvp-0.1";
pub const PORTABLE_WASM_ARTIFACT_KIND: &str = "wasm_module";
/// Version of the language-owned host calling contract in
/// `spec/host-abi.md`. Hosts must check this version (surfaced by
/// `mncs abi` as `host_abi_version`) before applying that document: the
/// contract evolves independently of any single backend's artifact format.
pub const HOST_ABI_VERSION: &str = "1";
/// Schema for the name-oriented host request accepted by `mncs execute` and
/// the embedded session.  Its resolver is driven by the artifact/program
/// value contracts, so changing a record field or enum variant changes the
/// interface identity instead of silently changing positional meaning.
pub const TYPED_CALL_SCHEMA_VERSION: &str = "mncs.typed-call/1";
pub const LANGUAGE_OWNED_ABI_SCHEMA_VERSION: &str = "0.1";
pub const RESEARCH_BYTECODE_BACKEND_NAME: &str = "mncs-research-bytecode";
pub const RESEARCH_BYTECODE_BACKEND_VERSION: &str = "0.1";
pub const RESEARCH_BYTECODE_TARGET: &str = "mncs:target:research-bytecode-0.1";
pub const RESEARCH_BYTECODE_FORMAT: &str =
    "application/vnd.mncs.research-bytecode+json; version=0.1";
pub const RESEARCH_BYTECODE_ARTIFACT_KIND: &str = "research_bytecode";
pub const BACKEND_EXECUTION_RESULT_SCHEMA_VERSION: &str = "0.1";
pub const LAYERED_EXECUTION_COMPARISON_SCHEMA_VERSION: &str = "0.1";
const MAX_STATEFUL_PREFIX_CHECKPOINTS: usize = 32;

/// Return the language-owned value contracts used by backend artifacts.
///
/// External consumers that need to cross the typed execution boundary can
/// inspect this metadata without reconstructing the compiler's nominal type
/// graph. Backend lowering and source-level ABI inspection therefore share the
/// same contract builder.
pub fn language_owned_value_contracts(
    program: &Program,
) -> (
    BTreeMap<String, BackendFunctionValueContract>,
    BTreeMap<String, BackendValueContract>,
) {
    (
        support::function_value_contracts(program),
        support::composite_value_contracts(program),
    )
}

/// Language-owned ABI metadata for one exported function.
///
/// The value contract describes the transport shape.  The additional
/// declaration metadata lets a consumer bind that shape to the semantic
/// function identity without reimplementing module/linking identity rules.
/// One compiled instantiation of a generic function visible in the ABI.
#[derive(Debug, Clone, Serialize)]
pub struct CompiledInstantiationAbi {
    /// Identity shared with the in-language instantiation of the same
    /// arguments (`GenericArg::canonical_string` joined by `|`).
    pub canonical_args: String,
    /// Concrete entry this artifact (or program) realizes.
    pub entry_module: String,
    pub entry_function: String,
    /// Normalized host spellings that address this instantiation
    /// (`ExecutionTypeArgument::normalized_spelling`); empty for
    /// in-language-only instantiations, which a host cannot name until
    /// it seeds them through a corpus.
    pub spellings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LanguageOwnedFunctionAbi {
    pub function_identity: SemanticId,
    pub declaration_identity: SemanticId,
    pub signature_identity: String,
    pub declaring_module: String,
    pub name: String,
    pub inputs: Vec<BackendValueContract>,
    pub outputs: Vec<BackendValueContract>,
    pub input_names: Vec<String>,
    pub output_names: Vec<String>,
    /// Generic parameters in declaration order; empty for concrete
    /// functions. A host calls a generic entry by spelling one
    /// `type_arguments` element per parameter (`{"kind": "nat",
    /// "value": N}` for `Nat`, `{"kind": "type", "type": "<semantic
    /// name>"}` for `Type`) against the `target` module and this `name`.
    pub generic_params: Vec<mncs_model::GenericParam>,
    pub effects: Vec<mncs_model::Effect>,
    pub capabilities: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test_case_identity: Option<SemanticId>,
    /// True exactly when `generic_params` is non-empty: the entry runs
    /// only through a compiled specialization selected by explicit
    /// `type_arguments`, never bare.
    pub requires_type_arguments: bool,
    /// Instantiations compiled into this program, in-language and
    /// host-seeded alike.
    pub compiled_instantiations: Vec<CompiledInstantiationAbi>,
}

#[derive(Serialize)]
struct LanguageOwnedAbiMaterial<'a> {
    schema_version: &'static str,
    host_abi_version: &'a str,
    typed_call_schema_version: &'a str,
    module: &'a str,
    functions: &'a BTreeMap<String, LanguageOwnedFunctionIdentityMaterial<'a>>,
    composites: &'a BTreeMap<String, BackendValueContract>,
}

/// The aggregate interface identity preserves its established contract
/// material. Per-callable declaration, effect, and signature metadata is
/// exposed alongside the ABI for identity-bound calls, while each callable's
/// own `signature_identity` protects those additional facts independently.
#[derive(Serialize)]
struct LanguageOwnedFunctionIdentityMaterial<'a> {
    function_identity: &'a SemanticId,
    declaring_module: &'a str,
    name: &'a str,
    inputs: &'a [BackendValueContract],
    outputs: &'a [BackendValueContract],
    input_names: &'a [String],
    output_names: &'a [String],
    generic_params: &'a [mncs_model::GenericParam],
    requires_type_arguments: bool,
    compiled_instantiations: &'a [CompiledInstantiationAbi],
}

/// Return the identity of the language-owned callable interface for a
/// validated program. The aggregate hash keeps the established `mncs abi`
/// contract fields stable; supplemental compiler identity/effect metadata is
/// protected by each callable's `signature_identity`. Every host binding and
/// fresh backend artifact therefore shares one aggregate interface identity
/// and one precise per-callable boundary.
pub fn language_owned_interface_identity(program: &Program) -> String {
    let (functions, composites) = language_owned_abi_contracts(program);
    let identity_functions = functions
        .iter()
        .map(|(key, function)| {
            (
                key.clone(),
                LanguageOwnedFunctionIdentityMaterial {
                    function_identity: &function.function_identity,
                    declaring_module: &function.declaring_module,
                    name: &function.name,
                    inputs: &function.inputs,
                    outputs: &function.outputs,
                    input_names: &function.input_names,
                    output_names: &function.output_names,
                    requires_type_arguments: function.requires_type_arguments,
                    generic_params: &function.generic_params,
                    compiled_instantiations: &function.compiled_instantiations,
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
    let material = LanguageOwnedAbiMaterial {
        schema_version: LANGUAGE_OWNED_ABI_SCHEMA_VERSION,
        host_abi_version: HOST_ABI_VERSION,
        typed_call_schema_version: TYPED_CALL_SCHEMA_VERSION,
        module: &program.module,
        functions: &identity_functions,
        composites: &composites,
    };
    mncs_model::sha256_hex(
        &serde_json::to_vec(&material).expect("language-owned ABI metadata is serializable"),
    )
}

fn language_test_case_identities(program: &Program) -> Vec<SemanticId> {
    if !program.functions.iter().any(|function| function.is_test) {
        return Vec::new();
    }
    program
        .semantic_identities()
        .objects
        .into_iter()
        .filter(|record| record.kind == mncs_model::IdentityKind::TestCase)
        .map(|record| record.identity)
        .collect()
}

/// Return language-owned ABI contracts with qualified declaration identity.
///
/// This uses the same root-wrapper precedence as
/// [`language_owned_value_contracts`]: when a linked declaration collides with
/// a root-module entrypoint, the root declaration owns the exported short-name
/// slot.
pub fn language_owned_abi_contracts(
    program: &Program,
) -> (
    BTreeMap<String, LanguageOwnedFunctionAbi>,
    BTreeMap<String, BackendValueContract>,
) {
    let (value_contracts, composites) = language_owned_value_contracts(program);
    let mut functions = BTreeMap::new();
    let test_cases = language_test_case_identities(program);

    for function in &program.functions {
        let Some(contract) = value_contracts.get(&function.name) else {
            continue;
        };
        let function_identity =
            mncs_model::function_id(function.identity_namespace(&program.module), &function.name);
        let declaring_module = function.identity_namespace(&program.module).to_owned();
        let declaration_identity = if function.is_test {
            mncs_model::test_declaration_id(&declaring_module, &function.name)
        } else {
            function_identity.clone()
        };
        let test_case_identity = function.is_test.then(|| {
            let prefix = format!("mncs:0.2:test-case:{declaring_module}::{}::", function.name);
            test_cases
                .iter()
                .find(|identity| identity.0.starts_with(&prefix))
                .expect("compiler test declaration has one test-case identity")
                .clone()
        });
        let mut effects = function.effects.clone();
        effects.sort_by(|left, right| {
            (&left.kind, &left.target, &left.capability).cmp(&(
                &right.kind,
                &right.target,
                &right.capability,
            ))
        });
        effects.dedup();
        let mut capabilities = function.capabilities.clone();
        capabilities.sort();
        capabilities.dedup();
        let signature_identity = mncs_model::BackendCallableBinding::signature_identity_for(
            &function_identity,
            &declaration_identity,
            &declaring_module,
            &function.name,
            contract,
            &function.generic_params,
            &effects,
            &capabilities,
        );
        // Instantiations of this declaration, in declaration-independent
        // order: the host addresses them through `type_arguments`, never
        // by guessing specialization entry names.
        let mut compiled_instantiations = program
            .generic_specializations
            .iter()
            .filter(|record| record.generic_function == function_identity)
            .flat_map(|record| {
                let (entry_module, entry_function) = program
                    .functions
                    .iter()
                    .find(|candidate| {
                        mncs_model::function_id(
                            candidate.identity_namespace(&program.module),
                            &candidate.name,
                        ) == record.specialization_function
                    })
                    .map(|candidate| {
                        (
                            candidate.identity_namespace(&program.module).to_owned(),
                            candidate.name.clone(),
                        )
                    })
                    .unwrap_or_default();
                // One ABI row per distinct positional spelling address:
                // every address that named the instantiation stays
                // host-addressable, while the shared canonical identity
                // keeps the single-specialization contract.
                // In-language-only instantiations keep their historical
                // single row with empty spellings.
                let addresses = if record.host_spellings.is_empty() {
                    vec![Vec::new()]
                } else {
                    record.host_spellings.clone()
                };
                addresses
                    .into_iter()
                    .map(|spellings| CompiledInstantiationAbi {
                        canonical_args: record.canonical_args.clone(),
                        entry_module: entry_module.clone(),
                        entry_function: entry_function.clone(),
                        spellings,
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        compiled_instantiations.sort_by(|left, right| {
            (
                &left.canonical_args,
                &left.entry_module,
                &left.entry_function,
                &left.spellings,
            )
                .cmp(&(
                    &right.canonical_args,
                    &right.entry_module,
                    &right.entry_function,
                    &right.spellings,
                ))
        });
        let declaration = LanguageOwnedFunctionAbi {
            function_identity,
            declaration_identity,
            signature_identity,
            declaring_module,
            name: function.name.clone(),
            inputs: contract.inputs.clone(),
            outputs: contract.outputs.clone(),
            input_names: contract.input_names.clone(),
            output_names: contract.output_names.clone(),
            requires_type_arguments: !function.generic_params.is_empty(),
            generic_params: function.generic_params.clone(),
            effects,
            capabilities,
            test_case_identity,
            compiled_instantiations,
        };

        if function.home_module.is_none() {
            functions.insert(function.name.clone(), declaration);
        } else {
            functions
                .entry(function.name.clone())
                .or_insert(declaration);
        }
    }

    (functions, composites)
}

/// Build the compiler-owned identity map embedded in each artifact. Generated
/// generic specialization bodies are deliberately omitted: generic
/// declarations keep one stable callable identity and use the artifact's
/// generic-entrypoint table for type-argument binding.
pub fn language_owned_callable_bindings(
    program: &Program,
) -> Vec<mncs_model::BackendCallableBinding> {
    let contracts = function_value_contracts(program);
    let test_cases = language_test_case_identities(program);
    let specialization_ids = program
        .generic_specializations
        .iter()
        .map(|record| record.specialization_function.clone())
        .collect::<std::collections::BTreeSet<_>>();
    let mut bindings = Vec::new();
    for function in &program.functions {
        let module = function.identity_namespace(&program.module).to_owned();
        let callable_identity = mncs_model::function_id(&module, &function.name);
        if specialization_ids.contains(&callable_identity) {
            continue;
        }
        let Some(contract) = contracts.get(&format!("{module}::{}", function.name)) else {
            continue;
        };
        let declaration_identity = if function.is_test {
            mncs_model::test_declaration_id(&module, &function.name)
        } else {
            callable_identity.clone()
        };
        let test_case_identity = function.is_test.then(|| {
            let prefix = format!("mncs:0.2:test-case:{module}::{}::", function.name);
            test_cases
                .iter()
                .find(|identity| identity.0.starts_with(&prefix))
                .expect("compiler test declaration has one test-case identity")
                .clone()
        });
        let mut effects = function.effects.clone();
        effects.sort_by(|left, right| {
            (&left.kind, &left.target, &left.capability).cmp(&(
                &right.kind,
                &right.target,
                &right.capability,
            ))
        });
        effects.dedup();
        let mut capabilities = function.capabilities.clone();
        capabilities.sort();
        capabilities.dedup();
        let signature_identity = mncs_model::BackendCallableBinding::signature_identity_for(
            &callable_identity,
            &declaration_identity,
            &module,
            &function.name,
            contract,
            &function.generic_params,
            &effects,
            &capabilities,
        );
        bindings.push(mncs_model::BackendCallableBinding {
            callable_identity,
            declaration_identity,
            signature_identity,
            module,
            function: function.name.clone(),
            test_case_identity,
            generic_params: function.generic_params.clone(),
            effects,
            capabilities,
        });
    }
    bindings.sort_by(|left, right| left.callable_identity.cmp(&right.callable_identity));
    bindings
}

/// Resolve name-oriented host values against a function contract.  This is
/// the general typed invocation membrane used by both the CLI and embedded
/// hosts; callers never need to construct integer widths, nominal identities,
/// or enum discriminants themselves.
pub fn resolve_typed_arguments(
    contract: &BackendFunctionValueContract,
    composites: &BTreeMap<String, BackendValueContract>,
    values: &[HostExecutionValue],
) -> Result<Vec<ExecutionValue>, String> {
    support::resolve_host_arguments(contract, composites, values)
}

/// Project bounded structured transport material into a declared composite
/// carried by one verified compiler artifact. The semantic target is the
/// exact compiler-issued nominal identity; the artifact supplies the field
/// types, enum variants, bounds, and canonical representation.
pub fn project_structured_value_for_artifact(
    artifact: &BackendArtifact,
    type_identity: &SemanticId,
    value: &serde_json::Value,
) -> Result<ExecutionValue, String> {
    if !artifact.identity_is_valid() {
        return Err("MNCS_STRUCTURED_PROJECTION artifact identity is invalid".to_owned());
    }
    support::project_structured_composite(artifact, type_identity, value)
}

/// Project bounded structured transport material against an artifact whose
/// identity was already verified during session admission.
pub fn project_structured_value_for_admitted_artifact(
    artifact: &BackendArtifact,
    type_identity: &SemanticId,
    value: &serde_json::Value,
) -> Result<ExecutionValue, String> {
    support::project_structured_composite(artifact, type_identity, value)
}

/// Resolve the existing typed host value representation directly against one
/// nominal composite in a verified artifact. This shares the same resolver
/// and value-contract validation as typed callable arguments.
pub fn project_host_value_for_artifact(
    artifact: &BackendArtifact,
    type_identity: &SemanticId,
    value: &HostExecutionValue,
) -> Result<ExecutionValue, String> {
    if !artifact.identity_is_valid() {
        return Err("MNCS_STRUCTURED_PROJECTION artifact identity is invalid".to_owned());
    }
    support::project_host_composite(artifact, type_identity, value)
}

/// Resolve the typed host value representation against an artifact whose
/// identity was already verified during session admission.
pub fn project_host_value_for_admitted_artifact(
    artifact: &BackendArtifact,
    type_identity: &SemanticId,
    value: &HostExecutionValue,
) -> Result<ExecutionValue, String> {
    support::project_host_composite(artifact, type_identity, value)
}

/// Serialize a checked nominal value through its compiler-owned contract.
/// This is the inverse publication boundary for structured projection and
/// uses compiler-emitted record fields and finite variant names.
pub fn serialize_composite_value_for_artifact(
    artifact: &BackendArtifact,
    type_identity: &SemanticId,
    value: &ExecutionValue,
) -> Result<serde_json::Value, String> {
    if !artifact.identity_is_valid() {
        return Err("MNCS_STRUCTURED_PROJECTION artifact identity is invalid".to_owned());
    }
    support::serialize_composite_value(artifact, type_identity, value)
}

/// Serialize a checked nominal value against an artifact whose identity was
/// already verified during session admission.
pub fn serialize_composite_value_for_admitted_artifact(
    artifact: &BackendArtifact,
    type_identity: &SemanticId,
    value: &ExecutionValue,
) -> Result<serde_json::Value, String> {
    support::serialize_composite_value(artifact, type_identity, value)
}

/// Resolve a typed call against a verified artifact, including generic entry
/// resolution.  The artifact's own metadata is the sole authority for the
/// callable signature.
pub fn resolve_typed_arguments_for_artifact(
    artifact: &BackendArtifact,
    module: &str,
    function: &str,
    type_arguments: &[mncs_model::ExecutionTypeArgument],
    values: &[HostExecutionValue],
) -> Result<Vec<ExecutionValue>, String> {
    let (entry_module, entry_function) =
        support::resolve_request_entry(artifact, module, function, type_arguments)?;
    let Some(contract) = support::entry_value_contract(
        &artifact.function_value_contracts,
        &entry_module,
        &entry_function,
    ) else {
        return Err(format!(
            "typed host call target {entry_module}::{entry_function} has no language-owned value contract"
        ));
    };
    resolve_typed_arguments(contract, &artifact.composite_value_contracts, values)
}

/// Resolve a compiled callable entry and validate canonical runtime values
/// against its artifact-owned typed contract before the executor starts the
/// function body.
pub fn validate_execution_arguments_for_artifact(
    artifact: &BackendArtifact,
    module: &str,
    function: &str,
    type_arguments: &[mncs_model::ExecutionTypeArgument],
    values: &[ExecutionValue],
) -> Result<(String, String), String> {
    let (entry_module, entry_function) =
        support::resolve_request_entry(artifact, module, function, type_arguments)?;
    let Some(contract) = support::entry_value_contract(
        &artifact.function_value_contracts,
        &entry_module,
        &entry_function,
    ) else {
        return Err(format!(
            "typed call target {entry_module}::{entry_function} has no language-owned value contract"
        ));
    };
    support::validate_execution_arguments(contract, &artifact.composite_value_contracts, values)?;
    Ok((entry_module, entry_function))
}

/// Resolve a typed call against a validated source program.  This path is
/// used by the reference `mncs execute` command before the program executor
/// runs, while frozen-artifact callers use
/// [`resolve_typed_arguments_for_artifact`].
pub fn resolve_typed_arguments_for_program(
    program: &Program,
    module: &str,
    function: &str,
    values: &[HostExecutionValue],
) -> Result<Vec<ExecutionValue>, String> {
    let contracts = support::function_value_contracts(program);
    let composites = support::composite_value_contracts(program);
    let Some(contract) = support::entry_value_contract(&contracts, module, function) else {
        return Err(format!(
            "typed host call target {module}::{function} has no language-owned value contract"
        ));
    };
    resolve_typed_arguments(contract, &composites, values)
}

fn trace_timing(stage: &str, started: Instant) {
    mncs_model::record_stage(stage, started.elapsed());
    if std::env::var_os("MNCS_TIMINGS").is_some() {
        eprintln!(
            "mncs-timing stage={} elapsed_ms={}",
            stage,
            started.elapsed().as_millis()
        );
    }
}

fn trace_phase_begin(stage: &str) {
    if std::env::var_os("MNCS_TIMINGS").is_some() {
        eprintln!("mncs-phase-begin phase={stage}");
    }
}

fn trace_stage<T>(stage: &str, build: impl FnOnce() -> T) -> T {
    trace_phase_begin(stage);
    let started = Instant::now();
    let value = build();
    trace_timing(stage, started);
    value
}

pub trait BackendAdapter {
    fn capabilities(&self) -> BackendCapabilityManifest;
    fn target(&self) -> TargetContractRef;
    fn configuration(&self) -> BackendConfiguration;
    fn plan(&self, selected_ssa: CompilerArtifactRef) -> TargetLoweringPlan;
    fn lower(
        &self,
        program: &Program,
        ssa: &SsaModule,
        selected_ssa: CompilerArtifactRef,
        plan: &TargetLoweringPlan,
    ) -> BackendResult;
    /// Execute one request against a lowered artifact.
    ///
    /// Effect contract: `request.policy.effects` distinguishes observation
    /// from realization. Under `Record` (layered validation), adapters
    /// that realize mutating effects MUST observe intents without external
    /// mutation — validate authority, record the intent, return the
    /// would-be value. Only `Realize` (the designated real phase) mutates.
    /// Adapters that cannot observe (today: none realize mutating effects
    /// except through the reference interpreters) must refuse explicitly.
    fn execute(
        &self,
        artifact: &BackendArtifact,
        request: &ExecutionRequest,
    ) -> BackendExecutionResult;
}

pub struct PortableWasmAdapter;
pub struct ResearchBytecodeAdapter;

pub use c11::{
    emit_verified_native_ssa_c11, C11Adapter, NativeSsaScalarModule, C11_ARTIFACT_KIND,
    C11_BACKEND_NAME,
};
pub use cranelift_backend::{CraneliftAdapter, CRANELIFT_ARTIFACT_KIND, CRANELIFT_BACKEND_NAME};
pub use llvm::{LlvmAdapter, LLVM_ARTIFACT_KIND, LLVM_BACKEND_NAME};
pub use matrix::{
    backend_family_matrix, profile_support_for, with_experiment_status, BackendFamilyMatrix,
    BackendMatrixRow, BackendProfileSupport,
};
pub use promises::{
    integer_no_overflow_promise, proof_backed_no_overflow_certificate, LoweringPromise,
    PROOF_RANGE_METHOD,
};

pub fn backend_names() -> Vec<&'static str> {
    vec![
        PORTABLE_WASM_MVP_BACKEND_NAME,
        RESEARCH_BYTECODE_BACKEND_NAME,
        LLVM_BACKEND_NAME,
        C11_BACKEND_NAME,
        CRANELIFT_BACKEND_NAME,
        external::RISCV32_SPEC.backend_name,
        external::EBPF_SPEC.backend_name,
        external::PTX64_SPEC.backend_name,
    ]
}

pub fn backend_adapter(name: &str) -> Option<Box<dyn BackendAdapter>> {
    match name {
        PORTABLE_WASM_MVP_BACKEND_NAME | "portable-wasm" => Some(Box::new(PortableWasmAdapter)),
        RESEARCH_BYTECODE_BACKEND_NAME | "research-bytecode" => {
            Some(Box::new(ResearchBytecodeAdapter))
        }
        LLVM_BACKEND_NAME | "llvm" | "llvm-ir" => Some(Box::new(LlvmAdapter)),
        C11_BACKEND_NAME | "c11" | "portable-c" => Some(Box::new(C11Adapter)),
        CRANELIFT_BACKEND_NAME | "cranelift" => Some(Box::new(CraneliftAdapter)),
        "mncs-riscv32" | "riscv32" => Some(Box::new(external::ExternalAdapter {
            spec: &external::RISCV32_SPEC,
        })),
        "mncs-ebpf" | "ebpf" => Some(Box::new(external::ExternalAdapter {
            spec: &external::EBPF_SPEC,
        })),
        "mncs-ptx64" | "ptx64" => Some(Box::new(external::ExternalAdapter {
            spec: &external::PTX64_SPEC,
        })),
        _ => None,
    }
}

pub fn backend_capabilities(name: &str) -> Option<BackendCapabilityManifest> {
    backend_adapter(name).map(|adapter| adapter.capabilities())
}

pub fn target_for_backend(name: &str) -> Option<TargetContractRef> {
    backend_adapter(name).map(|adapter| adapter.target())
}

pub fn configuration_for_backend(name: &str) -> Option<BackendConfiguration> {
    backend_adapter(name).map(|adapter| adapter.configuration())
}

pub fn plan_for_backend(
    name: &str,
    selected_ssa: CompilerArtifactRef,
) -> Option<TargetLoweringPlan> {
    backend_adapter(name).map(|adapter| adapter.plan(selected_ssa))
}

pub fn lower_with_backend(
    name: &str,
    program: &Program,
    ssa: &SsaModule,
    selected_ssa: CompilerArtifactRef,
    plan: &TargetLoweringPlan,
) -> BackendResult {
    backend_adapter(name).map_or_else(
        || {
            failed(vec![CompilerDiagnostic::new(
                "CGN001",
                CompilerDiagnosticKind::UnavailableBackendCapability,
                format!("unknown backend adapter {name:?}"),
            )])
        },
        |adapter| adapter.lower(program, ssa, selected_ssa, plan),
    )
}

pub fn portable_wasm_backend() -> BackendIdentity {
    BackendIdentity::new(
        PORTABLE_WASM_MVP_BACKEND_NAME,
        PORTABLE_WASM_MVP_BACKEND_VERSION,
    )
}

pub fn portable_wasm_backend_configuration() -> BackendConfiguration {
    BackendConfiguration {
        backend: portable_wasm_backend(),
        options: BTreeMap::from([("format".to_owned(), PORTABLE_WASM_FORMAT.to_owned())]),
        target_features: [
            "mvp".to_owned(),
            "linear-memory-arena".to_owned(),
            "no-wasi".to_owned(),
        ]
        .into_iter()
        .collect(),
        linker_toolchain: None,
        assumptions: vec![
            "composites (records and payload-bearing finite variants) are immutable cells in linear memory allocated from a bump arena".to_owned(),
            "checked overflow traps as unreachable; checked division traps on zero and MIN/-1".to_owned(),
            "saturating uses explicit bounded-width clamp logic; widening uses exact i64 intermediates".to_owned(),
        ],
    }
}

pub fn portable_wasm_capabilities() -> BackendCapabilityManifest {
    BackendCapabilityManifest::new(
        portable_wasm_backend(),
        "mncs:selected-ssa-to-portable-wasm-mvp:0.1",
        [PORTABLE_WASM_MVP_TARGET.to_owned()].into_iter().collect(),
        [SSA_SCHEMA_VERSION.to_owned()].into_iter().collect(),
        ["data-layout", "abi", "integer", "trap"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        [
            "checked_integer",
            "wrapping_integer",
            "saturating_integer_bounded_width",
            "widening_integer_bounded_width",
            "explicit_failure",
            "semantic_bounded_iteration",
            "immutable_record_values",
            "payload_bearing_finite_variants",
            "strict_boolean_operators",
            "byte_operations",
            "explicit_scalar_conversion",
            "integer_shifts",
            "bounded_sequences_internal",
            "bounded_views_internal",
            "sequence_or_view_boundary_crossing",
            "nested_composite_sequence_elements",
            "boolean_sequence_elements",
            "vector_or_mask_boundary_crossing",
            "sequence_traversal",
            "semantic_branchless_select",
            "semantic_integer_vectors",
            "semantic_masks",
            "packed_mask_realization",
            "scalarized_vector_realization",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        [
            "memory",
            "effects",
            "saturating_integer_above_bounded_width",
            "widening_integer_above_64_bits",
            "unbounded_sequences",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        [PORTABLE_WASM_ARTIFACT_KIND.to_owned()]
            .into_iter()
            .collect(),
        ["bounded_execution_agreement".to_owned()]
            .into_iter()
            .collect(),
        [
            "embedded_mncs_wasm_interpreter".to_owned(),
            "language_stateful_trace_runner".to_owned(),
        ]
            .into_iter()
            .collect(),
        [
            "scalar_parameter_result_abi".to_owned(),
            "composite_pointer_abi".to_owned(),
        ]
        .into_iter()
        .collect(),
        "checked overflow, declared failure, division by zero, and MIN/-1 trap through WASM unreachable",
        true,
    )
}

pub fn portable_wasm_target() -> TargetContractRef {
    TargetContractRef::new(
        PORTABLE_WASM_MVP_TARGET,
        BTreeMap::from([
            (
                "data-layout".to_owned(),
                "scalar two's-complement; i8/i16/i32 in wasm i32; i64 in wasm i64; composites are immutable 8-byte-slot cells in linear memory addressed by i32 pointers".to_owned(),
            ),
            (
                "abi".to_owned(),
                "one exported wasm function per MNCS function; scalars pass directly, composites pass as pointers to arena cells".to_owned(),
            ),
            (
                "integer".to_owned(),
                "wrapping=wasm wrapping; checked=explicit overflow test then trap; saturating=explicit clamp; widening=exact extended-width arithmetic".to_owned(),
            ),
            (
                "trap".to_owned(),
                "failure terminators and checked overflow map to wasm unreachable".to_owned(),
            ),
            (
                "bounded-iteration".to_owned(),
                "language-owned bounded SSA backedges use the private dispatcher loop; iteration metadata remains selected-SSA-bound".to_owned(),
            ),
        ]),
        vec![SemanticId(
            "mncs:target-evidence:portable-wasm-mvp-0.1:declared-research-contract".to_owned(),
        )],
        vec![
            "portable WASM MVP is a research execution envelope, not a native ABI".to_owned(),
            "the embedded interpreter defines research execution, not a host wasm CLI".to_owned(),
        ],
    )
}

pub fn portable_wasm_plan(selected_ssa: CompilerArtifactRef) -> TargetLoweringPlan {
    TargetLoweringPlan::with_explicit_facts(
        selected_ssa,
        portable_wasm_target(),
        Some(portable_wasm_backend_configuration()),
        vec![
            "scalar two's-complement integers".to_owned(),
            "no aggregate or pointer layout".to_owned(),
            "bounded iteration metadata remains in the selected SSA identity".to_owned(),
        ],
        vec![
            "wasm function parameters and a single result".to_owned(),
            "no memory, tables, or imported host functions".to_owned(),
        ],
        BTreeMap::from([
            (
                "wrapping".to_owned(),
                "wasm wrapping add/sub/mul/and/or/xor".to_owned(),
            ),
            (
                "checked".to_owned(),
                "explicit overflow test then unreachable".to_owned(),
            ),
            (
                "saturating".to_owned(),
                "explicit bounded-width clamp".to_owned(),
            ),
            (
                "widening".to_owned(),
                "exact extended-width arithmetic".to_owned(),
            ),
            (
                "unsupported".to_owned(),
                "saturating, widening, effects, runtime-check".to_owned(),
            ),
        ]),
        BTreeMap::from([
            ("overflow".to_owned(), "unreachable".to_owned()),
            ("failure_terminator".to_owned(), "unreachable".to_owned()),
        ]),
        Vec::new(),
        vec!["preserve public return and declared failure".to_owned()],
        TransformationStatus::Pass,
    )
}

pub fn target_is_portable_wasm(target: &TargetContractRef) -> bool {
    target.candidate == PORTABLE_WASM_MVP_TARGET
        && target.facts.contains_key("data-layout")
        && target.facts.contains_key("abi")
        && target.facts.contains_key("integer")
        && target.facts.contains_key("trap")
        && !target.evidence.is_empty()
}

/// Whether a target contract is the external PTX64 target. Kernel entries
/// (`--entry`) are only meaningful here: no other backend honors them.
pub fn target_is_ptx64(target: &TargetContractRef) -> bool {
    target.candidate == external::PTX64_SPEC.target_id
        && target
            .facts
            .get("triple")
            .is_some_and(|triple| triple == "nvptx64")
}

pub fn research_bytecode_backend() -> BackendIdentity {
    BackendIdentity::new(
        RESEARCH_BYTECODE_BACKEND_NAME,
        RESEARCH_BYTECODE_BACKEND_VERSION,
    )
}

pub fn research_bytecode_configuration() -> BackendConfiguration {
    BackendConfiguration {
        backend: research_bytecode_backend(),
        options: BTreeMap::from([("encoding".to_owned(), "canonical-json".to_owned())]),
        target_features: ["bounded-ssa-interpreter".to_owned()].into_iter().collect(),
        linker_toolchain: None,
        assumptions: vec![
            "execution uses the bounded MNCS SSA interpreter".to_owned(),
            "artifact serialization is not native machine code".to_owned(),
        ],
    }
}

pub fn research_bytecode_capabilities() -> BackendCapabilityManifest {
    BackendCapabilityManifest::new(
        research_bytecode_backend(),
        "mncs:selected-ssa-to-research-bytecode:0.1",
        [RESEARCH_BYTECODE_TARGET.to_owned()].into_iter().collect(),
        [SSA_SCHEMA_VERSION.to_owned()].into_iter().collect(),
        ["serialization", "integer", "failure", "runtime"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        [
            "checked_integer",
            "wrapping_integer",
            "saturating_integer",
            "widening_integer",
            "explicit_failure",
            "bounded_control_flow",
            "semantic_bounded_iteration",
            "immutable_record_values",
            "byte_operations",
            "explicit_scalar_conversion",
            "integer_shifts",
            "bounded_sequences",
            "bounded_views",
            "nested_composite_sequence_elements",
            "boolean_sequence_elements",
            "sequence_traversal",
            "semantic_branchless_select",
            "semantic_integer_vectors",
            "semantic_masks",
            "reference_vector_realization",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        ["host_effects", "foreign_calls", "unbounded_execution"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        [RESEARCH_BYTECODE_ARTIFACT_KIND.to_owned()]
            .into_iter()
            .collect(),
        ["bounded_execution_agreement".to_owned()]
            .into_iter()
            .collect(),
        [
            "mncs_ssa_interpreter".to_owned(),
            "language_stateful_trace_runner".to_owned(),
        ]
        .into_iter()
        .collect(),
        ["language_level_call_signature".to_owned()]
            .into_iter()
            .collect(),
        "preserves SSA returned values and explicit bounded failure observations",
        true,
    )
}

pub fn research_bytecode_target() -> TargetContractRef {
    TargetContractRef::new(
        RESEARCH_BYTECODE_TARGET,
        BTreeMap::from([
            (
                "serialization".to_owned(),
                "canonical JSON payload".to_owned(),
            ),
            (
                "integer".to_owned(),
                "MNCS SSA integer semantics".to_owned(),
            ),
            (
                "failure".to_owned(),
                "MNCS SSA explicit failure semantics".to_owned(),
            ),
            (
                "runtime".to_owned(),
                "bounded MNCS SSA interpreter".to_owned(),
            ),
            (
                "bounded-iteration".to_owned(),
                "preserve language-owned bounded iteration regions and backedges".to_owned(),
            ),
        ]),
        vec![SemanticId(
            "mncs:target-evidence:research-bytecode-0.1:declared-research-contract".to_owned(),
        )],
        vec!["research bytecode is an inspectable interpreter realization".to_owned()],
    )
}

pub fn research_bytecode_plan(selected_ssa: CompilerArtifactRef) -> TargetLoweringPlan {
    TargetLoweringPlan::with_explicit_facts(
        selected_ssa,
        research_bytecode_target(),
        Some(research_bytecode_configuration()),
        vec!["SSA value types remain explicit in the payload".to_owned()],
        vec!["language-level function signature".to_owned()],
        BTreeMap::from([(
            "integer".to_owned(),
            "execute exact SSA integer intent".to_owned(),
        )]),
        BTreeMap::from([(
            "failure".to_owned(),
            "retain explicit SSA failure status".to_owned(),
        )]),
        Vec::new(),
        vec!["preserve selected SSA without rewriting".to_owned()],
        TransformationStatus::Pass,
    )
}

pub fn target_is_research_bytecode(target: &TargetContractRef) -> bool {
    target.candidate == RESEARCH_BYTECODE_TARGET
        && ["serialization", "integer", "failure", "runtime"]
            .iter()
            .all(|fact| target.facts.contains_key(*fact))
        && !target.evidence.is_empty()
}

pub fn lower_selected_ssa(
    program: &Program,
    ssa: &SsaModule,
    selected_ssa: CompilerArtifactRef,
    plan: &TargetLoweringPlan,
) -> BackendResult {
    mncs_model::record_counter("backend_lowering");
    let started = Instant::now();
    let mut diagnostics = Vec::new();
    if selected_ssa.representation != ArtifactRepresentation::SelectedSsa
        || !selected_ssa.identity_is_valid()
    {
        diagnostics.push(CompilerDiagnostic::new(
            "CGN101",
            CompilerDiagnosticKind::InvalidRequest,
            "backend lowering requires an exact selected SSA identity",
        ));
        return failed(diagnostics);
    }
    let expected = ssa.fingerprint().unwrap_or_default();
    if selected_ssa.fingerprint != expected {
        diagnostics.push(CompilerDiagnostic::new(
            "CGN102",
            CompilerDiagnosticKind::InvalidRequest,
            "selected SSA fingerprint does not match the supplied SSA module",
        ));
        return failed(diagnostics);
    }
    if let Err(result) = validate_realizable_ssa(program, ssa, "CGN103") {
        return *result;
    }
    trace_timing("backend-validate", started);
    if !target_is_portable_wasm(&plan.target) {
        diagnostics.push(CompilerDiagnostic::new(
            "CGN201",
            CompilerDiagnosticKind::MissingTargetEvidence,
            "portable WASM lowering requires explicit layout, ABI, integer, and trap facts",
        ));
        return BackendResult {
            status: TransformationStatus::Unknown,
            artifact: None,
            artifact_ref: None,
            evidence: None,
            diagnostics,
        };
    }
    if plan.status != TransformationStatus::Pass {
        diagnostics.push(CompilerDiagnostic::new(
            "CGN202",
            CompilerDiagnosticKind::MissingTargetEvidence,
            "target lowering plan is not PASS; the backend will not invent target facts",
        ));
        return BackendResult {
            status: TransformationStatus::Unknown,
            artifact: None,
            artifact_ref: None,
            evidence: None,
            diagnostics,
        };
    }
    // WASM exports carry module-qualified native symbols, exactly like the
    // native backends, so same-named functions from distinct modules stay
    // distinct exports (ENG-PRESSURE-0017).
    let names = support::function_names(program, ssa);
    let mut outcome = lower_module(program, ssa, &names);
    trace_timing("backend-lower-module", started);
    if let Some(module) = outcome.module.as_mut() {
        crate::lower::emit_alloc_helpers(module);
    }
    // Per-entrypoint admission (P1-B02 partial realization): refused
    // functions become dead stubs that are never exported, so the module
    // materializes whenever at least one entrypoint lowered. Refusals ride
    // in the artifact's `unsupported` admission report; drivers gate entry
    // lookup on `exports`. Whole-program refusal survives only when nothing
    // is realizable.
    if outcome.module.is_none() {
        diagnostics.push(CompilerDiagnostic {
            code: "CGN301".to_owned(),
            kind: CompilerDiagnosticKind::UnavailableBackendCapability,
            path: None,
            message: "selected SSA is outside the portable WASM MVP subset".to_owned(),
            related_artifacts: vec![selected_ssa.identity.clone()],
            obligations: Vec::new(),
        });
        return BackendResult {
            status: TransformationStatus::Unknown,
            artifact: None,
            artifact_ref: None,
            evidence: None,
            diagnostics: {
                let mut extra = diagnostics;
                for reason in outcome.unsupported {
                    extra.push(CompilerDiagnostic::new(
                        "CGN302",
                        CompilerDiagnosticKind::UnavailableBackendCapability,
                        reason,
                    ));
                }
                extra
            },
        };
    }
    let module = outcome.module.expect("checked above");
    let bytes = encode_module(&module);
    trace_timing("backend-encode", started);
    if decode_module(&bytes).is_err() {
        diagnostics.push(CompilerDiagnostic::new(
            "CGN303",
            CompilerDiagnosticKind::InternalCompilerDefect,
            "encoded WASM module could not be decoded by the research interpreter",
        ));
        return failed(diagnostics);
    }
    let backend = plan
        .backend
        .as_ref()
        .map(|configuration| configuration.backend.clone())
        .unwrap_or_else(portable_wasm_backend);
    let mut assumptions = plan.assumptions_introduced.clone();
    assumptions.extend(plan.target.assumptions.clone());
    let artifact = BackendArtifact::new_with_kind(
        backend.clone(),
        selected_ssa.clone(),
        plan.target.clone(),
        PORTABLE_WASM_ARTIFACT_KIND,
        PORTABLE_WASM_FORMAT,
        &bytes,
        outcome.exports,
        assumptions.clone(),
        Vec::new(),
        ssa.proof_binding_refs(),
        vec![
            "embedded mncs-portable-wasm-mvp interpreter".to_owned(),
            "no host CLI".to_owned(),
            "no WASI".to_owned(),
        ],
        plan.target.evidence.clone(),
        outcome.unsupported,
        TransformationStatus::Pass,
    )
    .with_function_value_contracts(function_value_contracts(program))
    .with_callable_bindings(language_owned_callable_bindings(program))
    .with_composite_value_contracts(crate::support::composite_value_contracts(program))
    .with_interface_identity(crate::language_owned_interface_identity(program))
    .with_generic_entrypoints(crate::support::generic_entrypoint_records(program));
    let artifact_ref = CompilerArtifactRef::new(
        ArtifactRepresentation::BackendArtifact,
        BACKEND_ARTIFACT_SCHEMA_VERSION,
        artifact.bytes_sha256.clone(),
    );
    let evidence = BackendEvidence::new(
        backend,
        selected_ssa,
        artifact_ref.clone(),
        assumptions,
        plan.target.evidence.clone(),
        TransformationStatus::Pass,
    );
    trace_timing("backend-total", started);
    BackendResult {
        status: TransformationStatus::Pass,
        artifact: Some(artifact),
        artifact_ref: Some(artifact_ref),
        evidence: Some(evidence),
        diagnostics,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ResearchBytecodePayload {
    schema_version: String,
    program: Arc<Program>,
    ssa: Arc<SsaModule>,
}

#[derive(Serialize)]
struct ResearchBytecodePayloadRef<'a> {
    schema_version: &'static str,
    program: &'a Program,
    ssa: &'a SsaModule,
}

struct ArtifactHexReader<'a> {
    encoded: &'a [u8],
    offset: usize,
}

impl<'a> ArtifactHexReader<'a> {
    fn new(encoded: &'a str) -> Self {
        Self {
            encoded: encoded.as_bytes(),
            offset: 0,
        }
    }
}

impl std::io::Read for ArtifactHexReader<'_> {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        if output.is_empty() || self.offset == self.encoded.len() {
            return Ok(0);
        }
        let start = self.offset;
        let available = (self.encoded.len() - start) / 2;
        let count = output.len().min(available);
        for index in 0..count {
            let position = start + index * 2;
            let high = match decode_hex_nibble(self.encoded[position]) {
                Some(value) => value,
                None => {
                    self.offset = position;
                    return if index == 0 {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "backend artifact contains non-hexadecimal bytes",
                        ))
                    } else {
                        Ok(index)
                    };
                }
            };
            let low = match decode_hex_nibble(self.encoded[position + 1]) {
                Some(value) => value,
                None => {
                    self.offset = position;
                    return if index == 0 {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "backend artifact contains non-hexadecimal bytes",
                        ))
                    } else {
                        Ok(index)
                    };
                }
            };
            output[index] = (high << 4) | low;
        }
        self.offset = start + count * 2;
        if count == 0 && self.offset < self.encoded.len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "backend artifact hex encoding has an odd length",
            ));
        }
        Ok(count)
    }
}

fn decode_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode_research_bytecode_payload(
    artifact: &BackendArtifact,
) -> Result<ResearchBytecodePayload, String> {
    trace_phase_begin("research-bytecode-payload-stream-decode");
    let started = Instant::now();
    mncs_model::record_counter("artifact_decode");
    let reader =
        std::io::BufReader::with_capacity(64 * 1024, ArtifactHexReader::new(&artifact.bytes_hex));
    let decoded = serde_json::from_reader::<_, ResearchBytecodePayload>(reader)
        .map_err(|error| format!("invalid research bytecode payload: {error}"));
    trace_timing("research-bytecode-payload-stream-decode", started);
    decoded
}

fn build_research_bytecode_session(
    payload: ResearchBytecodePayload,
) -> Option<(ResearchBytecodePayload, SsaExecutionSession)> {
    trace_phase_begin("research-bytecode-session-build");
    let started = Instant::now();
    let result =
        SsaExecutionSession::from_shared(Arc::clone(&payload.program), Arc::clone(&payload.ssa))
            .ok()
            .map(|session| (payload, session));
    trace_timing("research-bytecode-session-build", started);
    result
}

pub fn lower_research_bytecode(
    program: &Program,
    ssa: &SsaModule,
    selected_ssa: CompilerArtifactRef,
    plan: &TargetLoweringPlan,
) -> BackendResult {
    mncs_model::record_counter("backend_lowering");
    let mut diagnostics = Vec::new();
    trace_phase_begin("research-bytecode-ssa-fingerprint");
    let started = Instant::now();
    if selected_ssa.representation != ArtifactRepresentation::SelectedSsa
        || !selected_ssa.identity_is_valid()
        || selected_ssa.fingerprint != ssa.fingerprint().unwrap_or_default()
    {
        diagnostics.push(CompilerDiagnostic::new(
            "CGR101",
            CompilerDiagnosticKind::InvalidRequest,
            "research bytecode requires the exact selected SSA identity",
        ));
        return failed(diagnostics);
    }
    trace_timing("research-bytecode-ssa-fingerprint", started);

    trace_phase_begin("research-bytecode-ssa-validation");
    let started = Instant::now();
    if let Err(result) = validate_realizable_ssa(program, ssa, "CGR102") {
        return *result;
    }
    trace_timing("research-bytecode-ssa-validation", started);
    if !target_is_research_bytecode(&plan.target) {
        diagnostics.push(CompilerDiagnostic::new(
            "CGR201",
            CompilerDiagnosticKind::MissingTargetEvidence,
            "research bytecode requires serialization, integer, failure, and runtime facts",
        ));
        return BackendResult {
            status: TransformationStatus::Unknown,
            artifact: None,
            artifact_ref: None,
            evidence: None,
            diagnostics,
        };
    }
    if plan.status != TransformationStatus::Pass {
        diagnostics.push(CompilerDiagnostic::new(
            "CGR202",
            CompilerDiagnosticKind::MissingTargetEvidence,
            "research bytecode will not realize a non-PASS target plan",
        ));
        return BackendResult {
            status: TransformationStatus::Unknown,
            artifact: None,
            artifact_ref: None,
            evidence: None,
            diagnostics,
        };
    }
    let payload = ResearchBytecodePayloadRef {
        schema_version: "0.1",
        program,
        ssa,
    };
    let backend = research_bytecode_backend();
    let assumptions = plan.assumptions_introduced.clone();
    trace_phase_begin("research-bytecode-artifact-construction");
    let started = Instant::now();
    let exports = trace_stage("research-bytecode-export-names", || {
        program
            .functions
            .iter()
            .map(|function| function.name.clone())
            .collect()
    });
    let proof_bindings = trace_stage("research-bytecode-proof-binding-refs", || {
        ssa.proof_binding_refs()
    });
    let function_value_contracts =
        trace_stage("research-bytecode-function-value-contracts", || {
            function_value_contracts(program)
        });
    let callable_bindings = trace_stage("research-bytecode-callable-bindings", || {
        language_owned_callable_bindings(program)
    });
    let composite_value_contracts =
        trace_stage("research-bytecode-composite-value-contracts", || {
            crate::support::composite_value_contracts(program)
        });
    let interface_identity = trace_stage("research-bytecode-interface-identity", || {
        crate::language_owned_interface_identity(program)
    });
    let generic_entrypoints = trace_stage("research-bytecode-generic-entrypoints", || {
        crate::support::generic_entrypoint_records(program)
    });
    let artifact = match BackendArtifact::new_with_serialized_payload_and_compiler_metadata(
        backend.clone(),
        selected_ssa.clone(),
        plan.target.clone(),
        RESEARCH_BYTECODE_ARTIFACT_KIND,
        RESEARCH_BYTECODE_FORMAT,
        &payload,
        exports,
        assumptions.clone(),
        Vec::new(),
        proof_bindings,
        vec![
            "bounded MNCS SSA interpreter".to_owned(),
            "no host process execution".to_owned(),
        ],
        plan.target.evidence.clone(),
        Vec::new(),
        TransformationStatus::Pass,
        mncs_model::BackendArtifactCompilerMetadata {
            function_value_contracts,
            callable_bindings,
            composite_value_contracts,
            interface_identity: Some(interface_identity),
            generic_entrypoints,
        },
    ) {
        Ok(artifact) => artifact,
        Err(error) => {
            diagnostics.push(CompilerDiagnostic::new(
                "CGR301",
                CompilerDiagnosticKind::InternalCompilerDefect,
                format!("research bytecode serialization failed: {error}"),
            ));
            return failed(diagnostics);
        }
    };
    trace_timing("research-bytecode-artifact-construction", started);
    let artifact_ref = CompilerArtifactRef::new(
        ArtifactRepresentation::BackendArtifact,
        BACKEND_ARTIFACT_SCHEMA_VERSION,
        artifact.bytes_sha256.clone(),
    );
    let evidence = BackendEvidence::new(
        backend,
        selected_ssa,
        artifact_ref.clone(),
        assumptions,
        plan.target.evidence.clone(),
        TransformationStatus::Pass,
    );
    BackendResult {
        status: TransformationStatus::Pass,
        artifact: Some(artifact),
        artifact_ref: Some(artifact_ref),
        evidence: Some(evidence),
        diagnostics,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendExecutionResult {
    pub schema_version: String,
    pub status: ExecutionStatus,
    pub target: ExecutionTarget,
    pub backend: BackendIdentity,
    pub artifact_identity: Option<SemanticId>,
    pub artifact_sha256: Option<String>,
    pub returned: Vec<ExecutionValue>,
    pub steps: u64,
    pub effects: Vec<mncs_model::ExecutionEffectEvent>,
    pub failure: Option<ExecutionFailure>,
}

fn execute_portable_wasm(
    artifact: &BackendArtifact,
    request: &ExecutionRequest,
) -> BackendExecutionResult {
    let mut result = BackendExecutionResult {
        schema_version: BACKEND_EXECUTION_RESULT_SCHEMA_VERSION.to_owned(),
        status: ExecutionStatus::InvalidRequest,
        target: request.target.clone(),
        backend: artifact.backend.clone(),
        artifact_identity: Some(artifact.identity.clone()),
        artifact_sha256: Some(artifact.bytes_sha256.clone()),
        returned: Vec::new(),
        steps: 0,
        effects: Vec::new(),
        failure: None,
    };
    if !artifact.identity_is_valid() {
        result.failure = Some(ExecutionFailure {
            identity: Some(artifact.identity.clone()),
            reason: "backend artifact identity is stale or laundered".to_owned(),
        });
        return result;
    }
    let bytes = match artifact.bytes() {
        Ok(bytes) => bytes,
        Err(reason) => {
            result.failure = Some(ExecutionFailure {
                identity: Some(artifact.identity.clone()),
                reason,
            });
            return result;
        }
    };
    if bytes.len() < 8 || bytes[..4] != WASM_MAGIC || bytes[4..8] != WASM_VERSION {
        result.failure = Some(ExecutionFailure {
            identity: Some(artifact.identity.clone()),
            reason: "backend artifact is not a WASM MVP module".to_owned(),
        });
        return result;
    }
    let module = match decode_module(&bytes) {
        Ok(module) => module,
        Err(trap) => {
            result.status = trap.status;
            result.failure = Some(ExecutionFailure {
                identity: Some(artifact.identity.clone()),
                reason: trap.reason,
            });
            return result;
        }
    };
    execute_portable_wasm_decoded(artifact, &module, request)
}

fn execute_portable_wasm_decoded(
    artifact: &BackendArtifact,
    module: &crate::wasm::WasmModule,
    request: &ExecutionRequest,
) -> BackendExecutionResult {
    let mut result = BackendExecutionResult {
        schema_version: BACKEND_EXECUTION_RESULT_SCHEMA_VERSION.to_owned(),
        status: ExecutionStatus::InvalidRequest,
        target: request.target.clone(),
        backend: artifact.backend.clone(),
        artifact_identity: Some(artifact.identity.clone()),
        artifact_sha256: Some(artifact.bytes_sha256.clone()),
        returned: Vec::new(),
        steps: 0,
        effects: Vec::new(),
        failure: None,
    };
    // P1-013: a request naming a compiled generic instantiation resolves
    // to the emitted specialization entry; requests without type
    // arguments pass through untouched.
    let (entry_module, entry_function) = match support::resolve_request_entry(
        artifact,
        &request.target.module,
        &request.target.function,
        &request.type_arguments,
    ) {
        Ok(entry) => entry,
        Err(reason) => {
            result.failure = Some(ExecutionFailure {
                identity: Some(artifact.identity.clone()),
                reason,
            });
            result.status = ExecutionStatus::InvalidRequest;
            return result;
        }
    };
    let value_contract = support::entry_value_contract(
        &artifact.function_value_contracts,
        &entry_module,
        &entry_function,
    );
    if let Some(contract) = value_contract {
        if contract.inputs.len() != request.arguments.len() {
            result.failure = Some(ExecutionFailure {
                identity: Some(artifact.identity.clone()),
                reason: format!(
                    "backend request violates the language-owned value contract: expected {} argument(s), received {}",
                    contract.inputs.len(),
                    request.arguments.len()
                ),
            });
            return result;
        }
        // Records resolve by name at every nesting level (WEB-P-011); the
        // first disagreement names the argument, the field path, and the
        // expected-vs-received shapes.
        let mut mismatch: Option<String> = None;
        for (index, (contract, value)) in contract.inputs.iter().zip(&request.arguments).enumerate()
        {
            if let Err(reason) = support::check_contract_value(
                contract,
                value,
                &artifact.composite_value_contracts,
                &format!("argument {index}"),
            ) {
                mismatch = Some(reason);
                break;
            }
        }
        if let Some(reason) = mismatch {
            result.failure = Some(ExecutionFailure {
                identity: Some(artifact.identity.clone()),
                reason: format!(
                    "backend request violates the language-owned value contract: {reason}"
                ),
            });
            return result;
        }
    }
    let entry_contracts = support::entry_value_contract(
        &artifact.function_value_contracts,
        &entry_module,
        &entry_function,
    );
    let (input_contracts, output_contracts) = entry_contracts
        .map(|contracts| (contracts.inputs.as_slice(), contracts.outputs.as_slice()))
        .unwrap_or((&[], &[]));
    let param_tys = input_contracts
        .iter()
        .map(|contract| marshal_ty(contract, &artifact.composite_value_contracts))
        .collect::<Vec<_>>();
    let result_tys = output_contracts
        .iter()
        .map(|contract| marshal_ty(contract, &artifact.composite_value_contracts))
        .collect::<Vec<_>>();
    // WASM exports are module-qualified; fall back to the legacy short
    // export only for artifacts emitted before qualified lowering. A
    // refused entrypoint (P1-B02 admission: omitted from the artifact
    // `exports`, dead stub in the module) fails closed as Unsupported
    // here instead of executing the stub, so the gate reads the artifact
    // admission list — never the module's function names, which still
    // carry the refused slots.
    // The gate reads the artifact admission list (`exports`), never the
    // module's function names: refused slots keep their names as dead
    // stubs, so a module-name match would execute `unreachable`.
    let Some(entry) =
        support::resolve_entry_export(&artifact.exports, &entry_module, &entry_function).or_else(
            || {
                // Legacy short-name fallback for artifacts emitted before
                // qualified lowering: the artifact's own export list decides, so
                // a short match is a real legacy entry.
                if artifact
                    .exports
                    .iter()
                    .any(|export| export == &entry_function)
                {
                    Some(entry_function.clone())
                } else {
                    None
                }
            },
        )
    else {
        result.status = ExecutionStatus::Unsupported;
        result.failure = Some(ExecutionFailure {
            identity: Some(artifact.identity.clone()),
            reason: support::unrealized_entry_reason(&entry_module, &entry_function),
        });
        return result;
    };
    // RFC 0047 §5 uniform fuel: seed the interpreter entry depth from
    // the request budget so an explicit budget means the same fuel here
    // as on the reference interpreters (zero seed is the historical full
    // cap). Invalid budgets fail closed, exactly like the reference.
    let entry_depth = match support::depth_seed_for_request(request) {
        Ok(seed) => seed as usize,
        Err(reason) => {
            result.failure = Some(ExecutionFailure {
                identity: Some(artifact.identity.clone()),
                reason,
            });
            return result;
        }
    };
    match execute_function_typed(
        module,
        &entry,
        &request.arguments,
        &param_tys,
        &result_tys,
        request.step_budget,
        entry_depth,
    ) {
        Ok(outcome) => {
            result.steps = outcome.steps;
            let returned = if let Some(contract) = value_contract {
                contract
                    .outputs
                    .iter()
                    .zip(outcome.returned)
                    .map(|(contract, value)| backend_output_value(contract, value))
                    .collect::<Result<Vec<_>, _>>()
            } else {
                Ok(outcome.returned)
            };
            match returned {
                Ok(returned) => {
                    result.status = ExecutionStatus::Returned;
                    result.returned = returned;
                }
                Err(reason) => {
                    result.failure = Some(ExecutionFailure {
                        identity: Some(artifact.identity.clone()),
                        reason,
                    });
                }
            }
        }
        Err(trap) => {
            result.status = trap.status;
            result.failure = Some(ExecutionFailure {
                identity: Some(artifact.identity.clone()),
                reason: trap.reason,
            });
        }
    }
    result
}

pub(crate) fn backend_output_value(
    contract: &BackendValueContract,
    value: ExecutionValue,
) -> Result<ExecutionValue, String> {
    match contract {
        BackendValueContract::Scalar { semantic_type } => {
            match (semantic_type.get(), value) {
                // Typed realizations return booleans directly.
                (BodyType::Bool, observed @ ExecutionValue::Boolean { .. }) => Ok(observed),
                (BodyType::Named(name), observed @ ExecutionValue::Boolean { .. })
                    if name == "bool" =>
                {
                    Ok(observed)
                }
                (BodyType::Bool, ExecutionValue::Integer { value, .. })
                    if value == 0 || value == 1 =>
                {
                    Ok(ExecutionValue::Boolean { value: value == 1 })
                }
                (BodyType::Named(name), ExecutionValue::Integer { value, .. })
                    if name == "bool" && (value == 0 || value == 1) =>
                {
                    Ok(ExecutionValue::Boolean { value: value == 1 })
                }
                (BodyType::Integer(expected), ExecutionValue::Integer { value, .. }) => {
                    let value = reinterpret_backend_value(value, *expected);
                    if !support::integer_fits(value, *expected) {
                        return Err(
                            "backend returned a scalar outside the language-owned integer type"
                                .to_owned(),
                        );
                    }
                    Ok(ExecutionValue::Integer {
                        value,
                        ty: *expected,
                    })
                }
                // Float results cross the native boundary as bit-carried
                // words (the driver prints the i64 cell holding the bits);
                // finiteness is rechecked because only finite values are
                // language-owned float results.
                (BodyType::Float(expected), ExecutionValue::Integer { value, .. })
                    if expected.is_supported() =>
                {
                    let bits = value as u64;
                    if !f64::from_bits(bits).is_finite() {
                        return Err("backend returned a non-finite float result".to_owned());
                    }
                    Ok(ExecutionValue::Float {
                        bits,
                        ty: *expected,
                    })
                }
                // Backends with native binary64 realizations (WASM MVP,
                // Cranelift) return the float value itself instead of a
                // bit-carried integer word; finiteness is rechecked at the
                // boundary either way.
                (BodyType::Float(expected), ExecutionValue::Float { bits, ty: observed })
                    if expected.is_supported() && observed.is_supported() =>
                {
                    if !f64::from_bits(bits).is_finite() {
                        return Err("backend returned a non-finite float result".to_owned());
                    }
                    Ok(ExecutionValue::Float {
                        bits,
                        ty: *expected,
                    })
                }
                // Byte results normalize through the unsigned byte domain.
                (BodyType::Byte, ExecutionValue::Integer { value, .. })
                | (BodyType::Byte, ExecutionValue::Byte { value }) => {
                    let normalized = value.rem_euclid(256);
                    if !(0..=255).contains(&normalized) {
                        return Err(
                            "backend returned a scalar outside the language-owned integer type"
                                .to_owned(),
                        );
                    }
                    Ok(ExecutionValue::Byte { value: normalized })
                }
                _ => Err(
                    "backend scalar result violates the language-owned value contract".to_owned(),
                ),
            }
        }
        BackendValueContract::Finite {
            type_identity,
            variants,
            ..
        } => {
            // Typed realizations return fully materialized finite values
            // carrying language-owned identities; legacy paths return an
            // integer discriminant.
            if let ExecutionValue::Finite {
                type_identity: actual,
                ..
            } = &value
            {
                if actual == type_identity {
                    return Ok(value);
                }
            }
            let ExecutionValue::Integer { value, .. } = value else {
                return Err(
                    "backend finite result was not represented by an integer discriminant"
                        .to_owned(),
                );
            };
            let discriminant = u32::try_from(value).map_err(|_| {
                "backend returned a negative or oversized finite discriminant".to_owned()
            })?;
            let variant_identity = variants
                .get(&discriminant)
                .cloned()
                .ok_or_else(|| "backend returned an invalid finite discriminant".to_owned())?;
            Ok(ExecutionValue::Finite {
                type_identity: type_identity.clone(),
                variant_identity,
                discriminant,
                payload: Vec::new().into(),
            })
        }
        BackendValueContract::Record {
            type_identity,
            name,
            ..
        } => match &value {
            ExecutionValue::Record {
                type_identity: actual,
                ..
            } if actual == type_identity => Ok(value),
            _ => Err(format!(
                "backend record result does not carry the declared record identity ({name})"
            )),
        },
        BackendValueContract::Sequence { length, .. } => match value {
            ExecutionValue::Sequence { ref values } if values.len() == *length as usize => {
                Ok(value)
            }
            _ => Err("backend sequence result does not match the declared length".to_owned()),
        },
        BackendValueContract::View { capacity, .. } => match value {
            ExecutionValue::Sequence { ref values } if values.len() <= *capacity as usize => {
                Ok(value)
            }
            _ => Err("backend view result exceeds the declared capacity".to_owned()),
        },
        BackendValueContract::Vector { lanes, .. } => match value {
            ExecutionValue::Vector { ref values } if values.len() == *lanes as usize => Ok(value),
            _ => Err("backend vector result does not match the declared lane count".to_owned()),
        },
        BackendValueContract::Mask { lanes, .. } => match value {
            ExecutionValue::Mask { lanes: ref bits } if bits.len() == *lanes as usize => Ok(value),
            _ => Err("backend mask result does not match the declared lane count".to_owned()),
        },
    }
}

/// Convert a logical contract into the WASM marshal descriptor tree.
fn marshal_ty(
    contract: &BackendValueContract,
    composites: &BTreeMap<String, BackendValueContract>,
) -> crate::wasm::MarshalTy {
    use crate::wasm::{BoxedFiniteTy, FiniteVariantTy, MarshalTy, RecordTy};
    match contract {
        BackendValueContract::Scalar { semantic_type } => {
            match semantic_type.get() {
                BodyType::Bool => MarshalTy::Bool,
                BodyType::Named(name) if name == "bool" => MarshalTy::Bool,
                BodyType::Integer(ty) => MarshalTy::Int(*ty),
                BodyType::Float(ty) if ty.is_supported() => MarshalTy::Float(*ty),
                // Bytes marshal as unsigned 8-bit scalar cells.
                BodyType::Byte => MarshalTy::Int(IntegerType {
                    bits: 8,
                    signed: false,
                }),
                // Defensive default (parity with the old spelling fallback):
                // contracts reaching marshal generation passed validation,
                // so an untyped `Named` here cannot denote a wider cell.
                _ => MarshalTy::Int(IntegerType {
                    bits: 64,
                    signed: true,
                }),
            }
        }
        BackendValueContract::Sequence {
            element, length, ..
        } => MarshalTy::Sequence {
            element: Box::new(named_marshal(element, composites)),
            length: *length,
        },
        BackendValueContract::View {
            element, capacity, ..
        } => MarshalTy::View {
            element: Box::new(named_marshal(element, composites)),
            capacity: *capacity,
        },
        BackendValueContract::Vector { element, lanes, .. } => {
            let BodyType::Integer(integer) = element.get() else {
                return MarshalTy::Int(IntegerType {
                    bits: 64,
                    signed: true,
                });
            };
            let integer = *integer;
            MarshalTy::Vector {
                element: integer,
                lanes: *lanes,
            }
        }
        BackendValueContract::Mask { lanes, .. } => MarshalTy::Mask { lanes: *lanes },
        BackendValueContract::Record {
            type_identity,
            name,
            fields,
        } => MarshalTy::Record(Box::new(RecordTy {
            type_identity: type_identity.clone(),
            name: name.clone(),
            fields: fields
                .iter()
                .map(|(field_name, field_type)| {
                    (field_name.clone(), named_marshal(field_type, composites))
                })
                .collect(),
        })),
        BackendValueContract::Finite {
            type_identity,
            variants,
            payloads,
            ..
        } => {
            if !payloads.values().any(|fields| !fields.is_empty()) {
                MarshalTy::BareFinite {
                    type_identity: type_identity.clone(),
                    variants: variants.clone(),
                }
            } else {
                let variant_layouts = payloads
                    .iter()
                    .map(|(discriminant, fields)| {
                        (
                            *discriminant,
                            FiniteVariantTy {
                                variant_identity: variants
                                    .get(discriminant)
                                    .cloned()
                                    .unwrap_or_else(|| SemanticId("unresolved".to_owned())),
                                fields: fields
                                    .iter()
                                    .map(|(field_name, field_type)| {
                                        (field_name.clone(), named_marshal(field_type, composites))
                                    })
                                    .collect(),
                            },
                        )
                    })
                    .collect();
                MarshalTy::BoxedFinite(Box::new(BoxedFiniteTy {
                    type_identity: type_identity.clone(),
                    variants: variant_layouts,
                }))
            }
        }
    }
}

/// Marshal one contract-carried element/field type. Nominal types resolve
/// through the artifact's composite map by identity (never by a bare
/// spelling); structural types map structurally. The input is the resolved
/// semantic type — no spelling is parsed here.
fn named_marshal(
    declared: &BodyType,
    composites: &BTreeMap<String, BackendValueContract>,
) -> crate::wasm::MarshalTy {
    match declared {
        BodyType::Finite { identity, .. } | BodyType::Record { identity, .. } => {
            if let Some(composite) =
                mncs_model::BackendValueContract::find_nominal_contract(composites, identity)
            {
                return marshal_ty(composite, composites);
            }
        }
        // Legacy spelling (only reachable from unnormalized pre-0.5
        // artifacts): the single resolution authority, so a shared short
        // name refuses instead of inheriting whichever entry won the slot.
        BodyType::Named(spelling) => {
            if let mncs_model::NominalResolution::Resolved(
                BodyType::Finite { identity, .. } | BodyType::Record { identity, .. },
            ) = mncs_model::BackendValueContract::resolve_nominal_spelling(spelling, composites)
            {
                if let Some(composite) =
                    mncs_model::BackendValueContract::find_nominal_contract(composites, &identity)
                {
                    return marshal_ty(composite, composites);
                }
            }
        }
        _ => {}
    }
    match declared {
        BodyType::Bool => crate::wasm::MarshalTy::Bool,
        BodyType::Named(name) if name == "bool" => crate::wasm::MarshalTy::Bool,
        BodyType::Integer(ty) => crate::wasm::MarshalTy::Int(*ty),
        // Binary64 fields marshal bit-carried through 8-byte slots; without
        // this arm they collapsed to Int(64) and every float-carrying
        // composite argument was rejected at the boundary
        // (ENG-PRESSURE-0002 WASM record-argument divergence).
        BodyType::Float(ty) if ty.is_supported() => crate::wasm::MarshalTy::Float(*ty),
        BodyType::Byte => crate::wasm::MarshalTy::Int(IntegerType {
            bits: 8,
            signed: false,
        }),
        BodyType::Sequence {
            element,
            bound: mncs_model::SequenceBound::Exact(length),
        } => crate::wasm::MarshalTy::Sequence {
            element: Box::new(named_marshal(element, composites)),
            length: *length,
        },
        BodyType::Sequence {
            element,
            bound: mncs_model::SequenceBound::UpTo(capacity),
        } => crate::wasm::MarshalTy::View {
            element: Box::new(named_marshal(element, composites)),
            capacity: *capacity,
        },
        // Defensive default (parity with the old spelling fallback); see
        // `marshal_ty`.
        _ => crate::wasm::MarshalTy::Int(IntegerType {
            bits: 64,
            signed: true,
        }),
    }
}

fn reinterpret_backend_value(value: i128, ty: IntegerType) -> i128 {
    if ty.signed {
        let modulus = 1_i128 << ty.bits;
        let sign = 1_i128 << (ty.bits - 1);
        if (sign..modulus).contains(&value) {
            value - modulus
        } else {
            value
        }
    } else if value < 0 && matches!(ty.bits, 32 | 64) {
        value + (1_i128 << ty.bits)
    } else {
        value
    }
}

fn execute_research_bytecode(
    artifact: &BackendArtifact,
    request: &ExecutionRequest,
) -> BackendExecutionResult {
    let mut result = BackendExecutionResult {
        schema_version: BACKEND_EXECUTION_RESULT_SCHEMA_VERSION.to_owned(),
        status: ExecutionStatus::InvalidRequest,
        target: request.target.clone(),
        backend: artifact.backend.clone(),
        artifact_identity: Some(artifact.identity.clone()),
        artifact_sha256: Some(artifact.bytes_sha256.clone()),
        returned: Vec::new(),
        steps: 0,
        effects: Vec::new(),
        failure: None,
    };
    if !artifact.identity_is_valid()
        || artifact.artifact_kind != RESEARCH_BYTECODE_ARTIFACT_KIND
        || artifact.backend != research_bytecode_backend()
    {
        result.failure = Some(ExecutionFailure {
            identity: Some(artifact.identity.clone()),
            reason: "artifact is not current research bytecode".to_owned(),
        });
        return result;
    }
    let payload = match decode_research_bytecode_payload(artifact) {
        Ok(payload) => payload,
        Err(reason) => {
            result.failure = Some(ExecutionFailure {
                identity: Some(artifact.identity.clone()),
                reason,
            });
            return result;
        }
    };
    execute_research_bytecode_payload(artifact, &payload, request, true, None)
}

fn execute_research_bytecode_payload(
    artifact: &BackendArtifact,
    payload: &ResearchBytecodePayload,
    request: &ExecutionRequest,
    validate_artifact: bool,
    session: Option<&SsaExecutionSession>,
) -> BackendExecutionResult {
    execute_research_bytecode_payload_with_provider(
        artifact,
        payload,
        request,
        validate_artifact,
        session,
        None,
    )
}

fn execute_research_bytecode_payload_with_provider(
    artifact: &BackendArtifact,
    payload: &ResearchBytecodePayload,
    request: &ExecutionRequest,
    validate_artifact: bool,
    session: Option<&SsaExecutionSession>,
    provider_runtime: Option<&dyn mncs_model::ProviderRuntime>,
) -> BackendExecutionResult {
    let mut result = BackendExecutionResult {
        schema_version: BACKEND_EXECUTION_RESULT_SCHEMA_VERSION.to_owned(),
        status: ExecutionStatus::InvalidRequest,
        target: request.target.clone(),
        backend: artifact.backend.clone(),
        artifact_identity: Some(artifact.identity.clone()),
        artifact_sha256: Some(artifact.bytes_sha256.clone()),
        returned: Vec::new(),
        steps: 0,
        effects: Vec::new(),
        failure: None,
    };
    let observation = if let Some(session) = session {
        provider_runtime.map_or_else(
            || session.execute(request),
            |provider_runtime| session.execute_with_provider(request, provider_runtime),
        )
    } else if validate_artifact {
        execute_ssa_module(&payload.program, &payload.ssa, request)
    } else {
        execute_ssa_module_prevalidated(&payload.program, &payload.ssa, request)
    };
    result.status = observation.status;
    result.returned = observation.returned;
    result.steps = observation.steps;
    result.effects = observation.effects;
    result.failure = observation.failure;
    result
}

pub fn execute_backend(
    artifact: &BackendArtifact,
    request: &ExecutionRequest,
) -> BackendExecutionResult {
    mncs_model::record_counter("new_execution");
    backend_adapter(&artifact.backend.name).map_or_else(
        || BackendExecutionResult {
            schema_version: BACKEND_EXECUTION_RESULT_SCHEMA_VERSION.to_owned(),
            status: ExecutionStatus::Unsupported,
            target: request.target.clone(),
            backend: artifact.backend.clone(),
            artifact_identity: Some(artifact.identity.clone()),
            artifact_sha256: Some(artifact.bytes_sha256.clone()),
            returned: Vec::new(),
            steps: 0,
            effects: Vec::new(),
            failure: Some(ExecutionFailure {
                identity: Some(artifact.identity.clone()),
                reason: "no registered adapter can execute this backend artifact".to_owned(),
            }),
        },
        |adapter| adapter.execute(artifact, request),
    )
}

enum PreparedStatefulBackend<'a> {
    Wasm(crate::wasm::WasmModule),
    Research {
        payload: Box<ResearchBytecodePayload>,
        session: Box<SsaExecutionSession>,
    },
    C11(c11::C11StatefulSession<'a>),
    Llvm(llvm::LlvmStatefulSession<'a>),
    Cranelift(Box<cranelift_backend::CraneliftStatefulSession>),
    OneShot,
}

/// Reusable backend preparation for a bounded stateful corpus. Immutable
/// artifact decoding, SSA validation, block indexes, and JIT setup happen at
/// most once per artifact/session. Every transition still passes through the
/// language-owned bounded runner and retains the exact artifact identity.
pub struct BackendStatefulSession<'a> {
    artifact: &'a BackendArtifact,
    /// Artifact identity is also the checkpoint scope. It includes the
    /// backend identity and artifact bytes, so logical values cannot move
    /// between different backend/session subjects.
    session_scope: SemanticId,
    prepared: PreparedStatefulBackend<'a>,
    prefix_cache: BTreeMap<SemanticId, StatefulExecutionCheckpoint>,
}

impl<'a> BackendStatefulSession<'a> {
    pub fn new(artifact: &'a BackendArtifact) -> Self {
        let identity_valid = artifact.identity_is_valid();
        let prepared = if identity_valid
            && artifact.backend == portable_wasm_backend()
            && artifact.artifact_kind == PORTABLE_WASM_ARTIFACT_KIND
        {
            artifact
                .bytes()
                .ok()
                .and_then(|bytes| {
                    (bytes.len() >= 8 && bytes[..4] == WASM_MAGIC && bytes[4..8] == WASM_VERSION)
                        .then(|| decode_module(&bytes).ok())
                        .flatten()
                })
                .map_or(PreparedStatefulBackend::OneShot, |module| {
                    mncs_model::record_counter("backend_session");
                    mncs_model::record_counter("reused_stage");
                    PreparedStatefulBackend::Wasm(module)
                })
        } else if identity_valid
            && artifact.backend == research_bytecode_backend()
            && artifact.artifact_kind == RESEARCH_BYTECODE_ARTIFACT_KIND
        {
            decode_research_bytecode_payload(&artifact)
                .ok()
                .filter(|payload| payload.schema_version == "0.1")
                .and_then(build_research_bytecode_session)
                .map_or(PreparedStatefulBackend::OneShot, |(payload, session)| {
                    mncs_model::record_counter("backend_session");
                    mncs_model::record_counter("reused_stage");
                    PreparedStatefulBackend::Research {
                        payload: Box::new(payload),
                        session: Box::new(session),
                    }
                })
        } else if identity_valid && artifact.backend.name == C11_BACKEND_NAME {
            c11::prepare_stateful_session(artifact).map_or(
                PreparedStatefulBackend::OneShot,
                |session| {
                    mncs_model::record_counter("backend_session");
                    mncs_model::record_counter("reused_stage");
                    PreparedStatefulBackend::C11(session)
                },
            )
        } else if identity_valid && artifact.backend.name == LLVM_BACKEND_NAME {
            llvm::prepare_stateful_session(artifact).map_or(
                PreparedStatefulBackend::OneShot,
                |session| {
                    mncs_model::record_counter("backend_session");
                    mncs_model::record_counter("reused_stage");
                    PreparedStatefulBackend::Llvm(session)
                },
            )
        } else if identity_valid && artifact.backend.name == CRANELIFT_BACKEND_NAME {
            cranelift_backend::prepare_stateful_session(Arc::new(artifact.clone())).map_or(
                PreparedStatefulBackend::OneShot,
                |session| {
                    mncs_model::record_counter("backend_session");
                    mncs_model::record_counter("reused_stage");
                    PreparedStatefulBackend::Cranelift(Box::new(session))
                },
            )
        } else {
            PreparedStatefulBackend::OneShot
        };
        Self {
            artifact,
            session_scope: artifact.identity.clone(),
            prepared,
            prefix_cache: BTreeMap::new(),
        }
    }

    pub fn execute_case(
        &mut self,
        corpus_name: &str,
        case: &StatefulExecutionCase,
    ) -> StatefulExecutionResult {
        self.execute_case_with_checkpoint(corpus_name, case, None, &[])
            .0
    }

    /// Execute all stateful cases in corpus order, reusing only maximal
    /// prefixes shared by at least two exact step sequences. The checkpoint
    /// key is scoped to this artifact-bound session; the model layer also
    /// validates retained references and the exact prefix identity.
    pub fn execute_cases(
        &mut self,
        corpus_name: &str,
        cases: &[StatefulExecutionCase],
    ) -> Vec<StatefulExecutionResult> {
        let mut prefix_uses = BTreeMap::<SemanticId, usize>::new();
        for case in cases {
            for next_step_index in 1..=case.steps.len() {
                let key = stateful_prefix_identity(corpus_name, case, next_step_index);
                *prefix_uses.entry(key).or_default() += 1;
            }
        }
        let mut results = Vec::with_capacity(cases.len());
        for case in cases {
            let checkpoint = (1..=case.steps.len()).rev().find_map(|next_step_index| {
                let key = stateful_prefix_identity(corpus_name, case, next_step_index);
                self.prefix_cache
                    .get(&key)
                    .filter(|checkpoint| {
                        prefix_uses.get(&key).copied().unwrap_or_default() > 1
                            && checkpoint.identity_is_valid_for_scope(
                                corpus_name,
                                case,
                                Some(&self.session_scope),
                            )
                    })
                    .cloned()
            });
            if checkpoint.is_some() {
                mncs_model::record_counter("prefix_reuse");
                mncs_model::record_counter("reused_stage");
            }
            let checkpoint_indices = (1..=case.steps.len())
                .filter(|next_step_index| {
                    let key = stateful_prefix_identity(corpus_name, case, *next_step_index);
                    let shared = prefix_uses.get(&key).copied().unwrap_or_default() > 1;
                    let next_shared = (*next_step_index < case.steps.len()).then(|| {
                        let next_key =
                            stateful_prefix_identity(corpus_name, case, *next_step_index + 1);
                        prefix_uses.get(&next_key).copied().unwrap_or_default() > 1
                    }) == Some(true);
                    shared && !next_shared
                })
                .collect::<Vec<_>>();
            let (result, captured) = self.execute_case_with_checkpoint(
                corpus_name,
                case,
                checkpoint.as_ref(),
                &checkpoint_indices,
            );
            for checkpoint in captured {
                if self.prefix_cache.len() >= MAX_STATEFUL_PREFIX_CHECKPOINTS {
                    break;
                }
                let key = stateful_prefix_identity(corpus_name, case, checkpoint.next_step_index());
                self.prefix_cache.entry(key).or_insert(checkpoint);
                mncs_model::record_counter("prefix_checkpoint");
            }
            results.push(result);
        }
        results
    }

    fn execute_case_with_checkpoint(
        &mut self,
        corpus_name: &str,
        case: &StatefulExecutionCase,
        checkpoint: Option<&StatefulExecutionCheckpoint>,
        checkpoint_indices: &[usize],
    ) -> (StatefulExecutionResult, Vec<StatefulExecutionCheckpoint>) {
        let artifact = self.artifact;
        let (mut result, checkpoints) = match &mut self.prepared {
            PreparedStatefulBackend::Wasm(module) => execute_stateful_case_with_checkpoint_scoped(
                Some(&self.session_scope),
                corpus_name,
                case,
                checkpoint,
                checkpoint_indices,
                |request| {
                    mncs_model::record_counter("reused_execution");
                    stateful_call_result(execute_portable_wasm_decoded(artifact, module, &request))
                },
            ),
            PreparedStatefulBackend::Research { payload, session } => {
                execute_stateful_case_with_checkpoint_scoped(
                    Some(&self.session_scope),
                    corpus_name,
                    case,
                    checkpoint,
                    checkpoint_indices,
                    |request| {
                        mncs_model::record_counter("reused_execution");
                        stateful_call_result(execute_research_bytecode_payload(
                            artifact,
                            payload,
                            &request,
                            false,
                            Some(session),
                        ))
                    },
                )
            }
            PreparedStatefulBackend::Cranelift(session) => {
                execute_stateful_case_with_checkpoint_scoped(
                    Some(&self.session_scope),
                    corpus_name,
                    case,
                    checkpoint,
                    checkpoint_indices,
                    |request| {
                        mncs_model::record_counter("reused_execution");
                        stateful_call_result(session.execute(&request))
                    },
                )
            }
            PreparedStatefulBackend::C11(session) => execute_stateful_case_with_checkpoint_scoped(
                Some(&self.session_scope),
                corpus_name,
                case,
                checkpoint,
                checkpoint_indices,
                |request| {
                    mncs_model::record_counter("reused_execution");
                    stateful_call_result(session.execute(&request))
                },
            ),
            PreparedStatefulBackend::Llvm(session) => execute_stateful_case_with_checkpoint_scoped(
                Some(&self.session_scope),
                corpus_name,
                case,
                checkpoint,
                checkpoint_indices,
                |request| {
                    mncs_model::record_counter("reused_execution");
                    stateful_call_result(session.execute(&request))
                },
            ),
            PreparedStatefulBackend::OneShot => execute_stateful_case_with_checkpoint_scoped(
                Some(&self.session_scope),
                corpus_name,
                case,
                checkpoint,
                checkpoint_indices,
                |request| stateful_call_result(execute_backend(artifact, &request)),
            ),
        };
        result.backend_identity = Some(artifact.backend.identity.clone());
        result.artifact_identity = Some(artifact.identity.clone());
        result.seal();
        (result, checkpoints)
    }
}

/// Reusable backend preparation for a bounded stateless corpus (issue #108).
/// Artifact decoding, JSON re-materialization, SSA validation, block indexes,
/// and WASM module decoding happen at most once per artifact/session.
/// Every case still executes through the same language-owned bounded runner
/// with request-specific checks on every call; only immutable artifact-level
/// preparation is reused. Results are observationally identical to calling
/// [`execute_backend`] once per case.
pub struct BackendExecutionSession<'a> {
    artifact: &'a BackendArtifact,
    prepared: PreparedStatelessBackend<'a>,
}

enum PreparedStatelessBackend<'a> {
    Wasm(crate::wasm::WasmModule),
    Research {
        payload: Box<ResearchBytecodePayload>,
        session: Box<SsaExecutionSession>,
    },
    /// Retained native provider sessions (C11/LLVM/Cranelift). The cell
    /// holds the executable/JIT cache each backend already manages for
    /// its own stateful path; `RefCell` is call-scoped interior
    /// mutability for single-threaded batch execution, not shared
    /// ownership — the sessions are `!Sync` by construction (JIT module
    /// handles) and never cross threads.
    C11(std::cell::RefCell<c11::C11StatefulSession<'a>>),
    Llvm(std::cell::RefCell<llvm::LlvmStatefulSession<'a>>),
    Cranelift(Box<std::cell::RefCell<cranelift_backend::CraneliftStatefulSession>>),
    OneShot,
}

impl<'a> BackendExecutionSession<'a> {
    pub fn new(artifact: &'a BackendArtifact) -> Self {
        let identity_valid = artifact.identity_is_valid();
        let prepared = if identity_valid
            && artifact.backend == portable_wasm_backend()
            && artifact.artifact_kind == PORTABLE_WASM_ARTIFACT_KIND
        {
            artifact
                .bytes()
                .ok()
                .and_then(|bytes| {
                    (bytes.len() >= 8 && bytes[..4] == WASM_MAGIC && bytes[4..8] == WASM_VERSION)
                        .then(|| decode_module(&bytes).ok())
                        .flatten()
                })
                .map_or(PreparedStatelessBackend::OneShot, |module| {
                    mncs_model::record_counter("backend_session");
                    mncs_model::record_counter("reused_stage");
                    PreparedStatelessBackend::Wasm(module)
                })
        } else if identity_valid
            && artifact.backend == research_bytecode_backend()
            && artifact.artifact_kind == RESEARCH_BYTECODE_ARTIFACT_KIND
        {
            decode_research_bytecode_payload(&artifact)
                .ok()
                .filter(|payload| payload.schema_version == "0.1")
                .and_then(build_research_bytecode_session)
                .map_or(PreparedStatelessBackend::OneShot, |(payload, session)| {
                    mncs_model::record_counter("backend_session");
                    mncs_model::record_counter("reused_stage");
                    PreparedStatelessBackend::Research {
                        payload: Box::new(payload),
                        session: Box::new(session),
                    }
                })
        } else if identity_valid && artifact.backend.name == C11_BACKEND_NAME {
            // Retained C11 provider session: one toolchain compile per
            // (entry, fuel seed), then reuse. Prepare failure (no
            // toolchain, identity drift) degrades to the explicit one-shot
            // path — never a silent refusal.
            c11::prepare_stateful_session(artifact).map_or(
                PreparedStatelessBackend::OneShot,
                |session| {
                    mncs_model::record_counter("backend_session");
                    mncs_model::record_counter("reused_stage");
                    PreparedStatelessBackend::C11(std::cell::RefCell::new(session))
                },
            )
        } else if identity_valid && artifact.backend.name == LLVM_BACKEND_NAME {
            llvm::prepare_stateful_session(artifact).map_or(
                PreparedStatelessBackend::OneShot,
                |session| {
                    mncs_model::record_counter("backend_session");
                    mncs_model::record_counter("reused_stage");
                    PreparedStatelessBackend::Llvm(std::cell::RefCell::new(session))
                },
            )
        } else if identity_valid && artifact.backend.name == CRANELIFT_BACKEND_NAME {
            // Retained Cranelift provider session: one JIT compile per
            // artifact, then millisecond calls. Where host policy denies
            // executable memory, preparation fails and each case falls
            // back to the one-shot path (which tries its own AOT route).
            cranelift_backend::prepare_stateful_session(Arc::new(artifact.clone())).map_or(
                PreparedStatelessBackend::OneShot,
                |session| {
                    mncs_model::record_counter("backend_session");
                    mncs_model::record_counter("reused_stage");
                    PreparedStatelessBackend::Cranelift(Box::new(std::cell::RefCell::new(session)))
                },
            )
        } else {
            PreparedStatelessBackend::OneShot
        };
        Self { artifact, prepared }
    }

    /// True when artifact-level preparation was reused (not per-case one-shot).
    pub fn reused(&self) -> bool {
        !matches!(self.prepared, PreparedStatelessBackend::OneShot)
    }

    pub fn execute(&self, request: &ExecutionRequest) -> BackendExecutionResult {
        match &self.prepared {
            PreparedStatelessBackend::Wasm(module) => {
                mncs_model::record_counter("reused_execution");
                execute_portable_wasm_decoded(self.artifact, module, request)
            }
            PreparedStatelessBackend::Research { payload, session } => {
                mncs_model::record_counter("reused_execution");
                execute_research_bytecode_payload(
                    self.artifact,
                    payload,
                    request,
                    false,
                    Some(session),
                )
            }
            PreparedStatelessBackend::C11(session) => {
                mncs_model::record_counter("reused_execution");
                session.borrow_mut().execute(request)
            }
            PreparedStatelessBackend::Llvm(session) => {
                mncs_model::record_counter("reused_execution");
                session.borrow_mut().execute(request)
            }
            PreparedStatelessBackend::Cranelift(session) => {
                mncs_model::record_counter("reused_execution");
                session.borrow_mut().execute(request)
            }
            PreparedStatelessBackend::OneShot => execute_backend(self.artifact, request),
        }
    }
}

/// Owned reusable execution session for one verified artifact (P-010
/// embedding nucleus). Unlike [`BackendExecutionSession`], this owns its
/// decoded material, so a host can retain it across calls without
/// borrowing the artifact: research-bytecode payloads reuse validation,
/// identity, and block indexes, and portable-WASM modules decode once.
/// Every call still runs the request-specific checks and reports the
/// exact artifact identity plus digest it executed — no recompilation,
/// no substitution, no silent fallback. Backends without a prepared path
/// execute one-shot per call, exactly like the borrowing session.
enum CraneliftWorkerCommand {
    Execute(ExecutionRequest, mpsc::SyncSender<BackendExecutionResult>),
    Shutdown,
}

/// Keep the non-`Send` Cranelift JIT on one dedicated worker thread while the
/// embedding session remains safe to retain in the provider registry. The
/// worker is a transport detail; it executes the same language-owned request
/// through the retained Cranelift backend and never changes semantic
/// authority or artifact identity.
struct CraneliftWorker {
    sender: mpsc::SyncSender<CraneliftWorkerCommand>,
    join: Mutex<Option<thread::JoinHandle<()>>>,
}

impl CraneliftWorker {
    fn new(artifact: Arc<BackendArtifact>) -> Result<Self, String> {
        let (sender, receiver) = mpsc::sync_channel(1);
        let (ready_sender, ready_receiver) = mpsc::sync_channel(1);
        let join = thread::Builder::new()
            .name("mncs-cranelift-session".to_owned())
            .spawn(move || {
                let mut session = match cranelift_backend::prepare_stateful_session(artifact) {
                    Ok(session) => session,
                    Err(error) => {
                        let _ = ready_sender.send(Err(error));
                        return;
                    }
                };
                let _ = ready_sender.send(Ok(()));
                while let Ok(command) = receiver.recv() {
                    match command {
                        CraneliftWorkerCommand::Execute(request, response) => {
                            let _ = response.send(session.execute(&request));
                        }
                        CraneliftWorkerCommand::Shutdown => break,
                    }
                }
            })
            .map_err(|error| format!("unable to start Cranelift session worker: {error}"))?;
        match ready_receiver.recv() {
            Ok(Ok(())) => Ok(Self {
                sender,
                join: Mutex::new(Some(join)),
            }),
            Ok(Err(reason)) => {
                let _ = join.join();
                Err(reason)
            }
            Err(error) => {
                let _ = join.join();
                Err(format!(
                    "Cranelift session worker did not initialize: {error}"
                ))
            }
        }
    }

    fn execute(&self, request: &ExecutionRequest) -> Option<BackendExecutionResult> {
        let (sender, receiver) = mpsc::sync_channel(1);
        self.sender
            .send(CraneliftWorkerCommand::Execute(request.clone(), sender))
            .ok()?;
        receiver.recv().ok()
    }
}

impl Drop for CraneliftWorker {
    fn drop(&mut self) {
        let _ = self.sender.send(CraneliftWorkerCommand::Shutdown);
        if let Some(join) = self.join.get_mut().ok().and_then(Option::take) {
            let _ = join.join();
        }
    }
}

pub struct OwnedExecutionSession {
    artifact: BackendArtifact,
    research: Option<(Box<ResearchBytecodePayload>, Box<SsaExecutionSession>)>,
    reference: std::sync::OnceLock<Result<ReferencePreparation, String>>,
    reference_evidence: std::sync::OnceLock<SemanticId>,
    wasm: Option<crate::wasm::WasmModule>,
    cranelift: Option<CraneliftWorker>,
}

struct ReferencePreparation {
    body: BodyExecutionSession<'static>,
    ssa: SsaExecutionSession,
    backend: SsaExecutionSession,
}

impl OwnedExecutionSession {
    /// Prepare `artifact` once. Fails when the artifact identity is
    /// invalid; decoding failures for a prepared backend degrade to
    /// explicit one-shot execution rather than refusing the artifact.
    pub fn new(artifact: BackendArtifact) -> Result<Self, String> {
        if !artifact.identity_is_valid() {
            return Err("backend artifact identity is invalid".to_owned());
        }
        Self::new_admitted(artifact)
    }

    /// Prepare an artifact whose identity has already been admitted by the
    /// language-owned embedding boundary. This keeps that boundary's exact
    /// validation while avoiding a second full bytes/content identity hash on
    /// every retained session open.
    pub fn new_admitted(artifact: BackendArtifact) -> Result<Self, String> {
        let research = if artifact.backend == research_bytecode_backend()
            && artifact.artifact_kind == RESEARCH_BYTECODE_ARTIFACT_KIND
        {
            decode_research_bytecode_payload(&artifact)
                .ok()
                .filter(|payload| payload.schema_version == "0.1")
                .and_then(build_research_bytecode_session)
                .map(|(payload, session)| {
                    mncs_model::record_counter("backend_session");
                    mncs_model::record_counter("reused_stage");
                    (Box::new(payload), Box::new(session))
                })
        } else {
            None
        };
        let wasm = if research.is_none()
            && artifact.backend == portable_wasm_backend()
            && artifact.artifact_kind == PORTABLE_WASM_ARTIFACT_KIND
        {
            artifact
                .bytes()
                .ok()
                .and_then(|bytes| {
                    (bytes.len() >= 8 && bytes[..4] == WASM_MAGIC && bytes[4..8] == WASM_VERSION)
                        .then(|| decode_module(&bytes).ok())
                        .flatten()
                })
                .inspect(|_| {
                    mncs_model::record_counter("backend_session");
                    mncs_model::record_counter("reused_stage");
                })
        } else {
            None
        };
        let cranelift = if research.is_none()
            && wasm.is_none()
            && artifact.backend.name == CRANELIFT_BACKEND_NAME
            && artifact.artifact_kind == CRANELIFT_ARTIFACT_KIND
        {
            match CraneliftWorker::new(Arc::new(artifact.clone())) {
                Ok(worker) => {
                    mncs_model::record_counter("backend_session");
                    mncs_model::record_counter("reused_stage");
                    Some(worker)
                }
                Err(reason) => {
                    if std::env::var_os("MNCS_RUNTIME_PROFILE").is_some() {
                        eprintln!(
                            "mncs-backend-profile backend=mncs-cranelift prepared=false reason={reason}"
                        );
                    }
                    None
                }
            }
        } else {
            None
        };
        Ok(Self {
            artifact,
            research,
            reference: std::sync::OnceLock::new(),
            reference_evidence: std::sync::OnceLock::new(),
            wasm,
            cranelift,
        })
    }

    /// True when artifact-level preparation was reused (not per-call one-shot).
    pub fn reused(&self) -> bool {
        self.research.is_some() || self.wasm.is_some() || self.cranelift.is_some()
    }

    pub fn artifact(&self) -> &BackendArtifact {
        &self.artifact
    }

    /// Bind the independently emitted compiler evidence before reusing the
    /// reference forms carried in a research payload. An internally coherent
    /// backend payload is insufficient: its semantic and SSA fingerprints must
    /// agree with the compiler's selected input and intermediate artifacts.
    pub fn bind_reference(
        &self,
        evidence: &mncs_model::CompilationEvidenceBundle,
    ) -> Result<(), String> {
        if !evidence.validate_integrity().is_empty() {
            return Err("reference compilation evidence is invalid".to_owned());
        }
        let Some((payload, _)) = self.research.as_ref() else {
            return Err("reference admission requires prepared research bytecode".to_owned());
        };
        let canonicalized = payload
            .program
            .canonicalize_for_hir()
            .map_err(|error| format!("reference semantic canonicalization failed: {error}"))?;
        let canonical = canonicalized.canonical_form();
        let semantic = CompilerArtifactRef::new(
            ArtifactRepresentation::Semantic,
            canonical.schema_version.clone(),
            canonical.fingerprint.clone(),
        );
        let selected = CompilerArtifactRef::new(
            ArtifactRepresentation::SelectedSsa,
            payload.ssa.schema_version.clone(),
            payload
                .ssa
                .fingerprint()
                .map_err(|error| error.to_string())?,
        );
        let backend = CompilerArtifactRef::new(
            ArtifactRepresentation::BackendArtifact,
            BACKEND_ARTIFACT_SCHEMA_VERSION,
            self.artifact.bytes_sha256.clone(),
        );
        if evidence.input != semantic
            || self.artifact.input != selected
            || !evidence.emitted_artifacts.contains(&selected)
            || !evidence.emitted_artifacts.contains(&backend)
            || evidence.backend.as_ref() != Some(&self.artifact.backend)
        {
            return Err("research payload does not match independently emitted semantic/SSA/backend evidence".to_owned());
        }
        if let Err(identity) = self.reference_evidence.set(evidence.identity.clone()) {
            if self.reference_evidence.get() != Some(&identity) {
                return Err(
                    "reference session is already bound to different compilation evidence"
                        .to_owned(),
                );
            }
        }
        Ok(())
    }

    /// Replay the ordinary body/SSA/backend comparison using the immutable
    /// program carried by a research artifact. No host effects are realized
    /// during comparison. This retains the reference oracle on new inputs
    /// without recompilation or repeated artifact decoding.
    pub fn compare_reference(
        &self,
        corpus: &ExecutionCorpus,
        host_grants: &[HostGrant],
    ) -> Result<LayeredExecutionComparison, String> {
        if self.reference_evidence.get().is_none() {
            return Err("reference compilation evidence has not been admitted".to_owned());
        }
        let Some((payload, _)) = self.research.as_ref() else {
            return Err(
                "reference comparison requires a prepared research-bytecode artifact".to_owned(),
            );
        };
        if !corpus.stateful_cases.is_empty() {
            return Err("reference comparison accepts stateless corpora only".to_owned());
        }
        let preparation = self
            .reference
            .get_or_init(|| {
                Ok(ReferencePreparation {
                    body: BodyExecutionSession::from_shared(Arc::clone(&payload.program)),
                    ssa: SsaExecutionSession::from_shared(
                        Arc::clone(&payload.program),
                        Arc::clone(&payload.ssa),
                    )?,
                    backend: SsaExecutionSession::from_shared(
                        Arc::clone(&payload.program),
                        Arc::clone(&payload.ssa),
                    )?,
                })
            })
            .as_ref()
            .map_err(Clone::clone)?;
        Ok(compare_with_prepared_backend(
            &payload.program,
            &payload.ssa,
            corpus,
            host_grants,
            Some(&preparation.body),
            Some(&preparation.ssa),
            // Keep independent runtime contexts for SSA comparison, backend
            // comparison, and real execution. Only immutable program/SSA
            // material is shared, as in the ordinary fresh-layer comparator.
            |request| {
                execute_research_bytecode_payload(
                    &self.artifact,
                    payload,
                    request,
                    false,
                    Some(&preparation.backend),
                )
            },
        ))
    }

    pub fn execute(&self, request: &ExecutionRequest) -> BackendExecutionResult {
        if let Some((payload, session)) = self.research.as_ref() {
            mncs_model::record_counter("reused_execution");
            return execute_research_bytecode_payload(
                &self.artifact,
                payload,
                request,
                false,
                Some(session),
            );
        }
        if let Some(module) = self.wasm.as_ref() {
            mncs_model::record_counter("reused_execution");
            return execute_portable_wasm_decoded(&self.artifact, module, request);
        }
        if let Some(session) = self.cranelift.as_ref() {
            mncs_model::record_counter("reused_execution");
            if let Some(result) = session.execute(request) {
                return result;
            }
            return execute_backend(&self.artifact, request);
        }
        execute_backend(&self.artifact, request)
    }

    /// Execute one research-bytecode application with a generic admitted
    /// provider runtime. Non-research backends retain their existing explicit
    /// unsupported behavior for host calls; the provider mechanism itself is
    /// not specialized to any family.
    pub fn execute_with_provider(
        &self,
        request: &ExecutionRequest,
        provider_runtime: &dyn mncs_model::ProviderRuntime,
    ) -> BackendExecutionResult {
        if let Some((payload, session)) = self.research.as_ref() {
            mncs_model::record_counter("reused_execution");
            return execute_research_bytecode_payload_with_provider(
                &self.artifact,
                payload,
                request,
                false,
                Some(session),
                Some(provider_runtime),
            );
        }
        self.execute(request)
    }
}

fn stateful_call_result(observation: BackendExecutionResult) -> StatefulCallResult {
    StatefulCallResult {
        status: observation.status,
        returned: observation.returned,
        steps: observation.steps,
        effects: observation.effects,
        failure: observation.failure,
        program_identity: None,
        program_fingerprint: None,
    }
}

/// Execute one bounded stateful trace through a freshly prepared backend
/// session. Callers with multiple traces should retain `BackendStatefulSession`
/// and call `execute_case` for each trace.
pub fn execute_backend_stateful(
    artifact: &BackendArtifact,
    corpus_name: &str,
    case: &StatefulExecutionCase,
) -> StatefulExecutionResult {
    let mut session = BackendStatefulSession::new(artifact);
    session.execute_case(corpus_name, case)
}

impl BackendAdapter for PortableWasmAdapter {
    fn capabilities(&self) -> BackendCapabilityManifest {
        portable_wasm_capabilities()
    }

    fn target(&self) -> TargetContractRef {
        portable_wasm_target()
    }

    fn configuration(&self) -> BackendConfiguration {
        portable_wasm_backend_configuration()
    }

    fn plan(&self, selected_ssa: CompilerArtifactRef) -> TargetLoweringPlan {
        portable_wasm_plan(selected_ssa)
    }

    fn lower(
        &self,
        program: &Program,
        ssa: &SsaModule,
        selected_ssa: CompilerArtifactRef,
        plan: &TargetLoweringPlan,
    ) -> BackendResult {
        lower_selected_ssa(program, ssa, selected_ssa, plan)
    }

    fn execute(
        &self,
        artifact: &BackendArtifact,
        request: &ExecutionRequest,
    ) -> BackendExecutionResult {
        execute_portable_wasm(artifact, request)
    }
}

impl BackendAdapter for ResearchBytecodeAdapter {
    fn capabilities(&self) -> BackendCapabilityManifest {
        research_bytecode_capabilities()
    }

    fn target(&self) -> TargetContractRef {
        research_bytecode_target()
    }

    fn configuration(&self) -> BackendConfiguration {
        research_bytecode_configuration()
    }

    fn plan(&self, selected_ssa: CompilerArtifactRef) -> TargetLoweringPlan {
        research_bytecode_plan(selected_ssa)
    }

    fn lower(
        &self,
        program: &Program,
        ssa: &SsaModule,
        selected_ssa: CompilerArtifactRef,
        plan: &TargetLoweringPlan,
    ) -> BackendResult {
        lower_research_bytecode(program, ssa, selected_ssa, plan)
    }

    fn execute(
        &self,
        artifact: &BackendArtifact,
        request: &ExecutionRequest,
    ) -> BackendExecutionResult {
        execute_research_bytecode(artifact, request)
    }
}

fn widen_to_type(value: i128, ty: IntegerType) -> i128 {
    let modulus = 1_i128 << ty.bits;
    let masked = value.rem_euclid(modulus);
    if ty.signed {
        let sign = 1_i128 << (ty.bits - 1);
        if masked >= sign {
            masked - modulus
        } else {
            masked
        }
    } else {
        masked
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayeredExecutionStatus {
    ConsistentOverCorpus,
    MismatchDetected,
    Unsupported,
    InvalidInput,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayeredExecutionMismatch {
    pub case_id: String,
    pub reason: String,
    pub body: ExecutionStatus,
    pub ssa: ExecutionStatus,
    pub backend: ExecutionStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayeredExecutionComparison {
    pub schema_version: String,
    pub interpretation: String,
    pub status: LayeredExecutionStatus,
    pub matching_cases: usize,
    pub mismatching_cases: usize,
    pub mismatches: Vec<LayeredExecutionMismatch>,
}

pub fn compare_body_ssa_and_backend(
    program: &Program,
    ssa: &SsaModule,
    artifact: &BackendArtifact,
    corpus: &ExecutionCorpus,
    host_grants: &[HostGrant],
) -> LayeredExecutionComparison {
    let backend_session = BackendExecutionSession::new(artifact);
    compare_with_prepared_backend(program, ssa, corpus, host_grants, None, None, |request| {
        backend_session.execute(request)
    })
}

fn compare_with_prepared_backend(
    program: &Program,
    ssa: &SsaModule,
    corpus: &ExecutionCorpus,
    host_grants: &[HostGrant],
    prepared_body: Option<&BodyExecutionSession<'_>>,
    prepared_ssa: Option<&SsaExecutionSession>,
    execute_backend: impl Fn(&ExecutionRequest) -> BackendExecutionResult,
) -> LayeredExecutionComparison {
    let started = Instant::now();
    let mut matching = 0usize;
    let mut mismatching = 0usize;
    let mut mismatches = Vec::new();
    let mut unsupported = false;
    let mut invalid = corpus.cases.is_empty();
    // Issue #108: immutable artifact-level preparation (payload decoding,
    // SSA validation, block indexes, WASM module decoding) is built once for
    // the corpus. Sessions that fail to prepare fall back to the per-case
    // one-shot path, so validation semantics never weaken.
    let ssa_fallback = if prepared_ssa.is_none() {
        SsaExecutionSession::new(program, ssa).ok()
    } else {
        None
    };
    let ssa_session = prepared_ssa.or(ssa_fallback.as_ref());
    // Issue #112: the body interpreter shares one validated program across
    // the corpus instead of re-validating and re-fingerprinting per
    // (nested) call. Request-specific checks still run every time.
    let body_fallback;
    let body_session = if let Some(session) = prepared_body {
        session
    } else {
        body_fallback = BodyExecutionSession::new(program);
        &body_fallback
    };
    for case_ in &corpus.cases {
        // Granted requests travel with validation authority, but validation
        // OBSERVES rather than realizes: mutating effects validate their
        // grants, record intents, and return would-be values without touching
        // the external world. Only the designated real execution phase
        // realizes, exactly once. Reads stay performed (replay is harmless).
        let request = case_.request.with_host_grants_observed(host_grants);
        let body = body_session.execute(&request);
        trace_timing("compare-body", started);
        let ssa_result = ssa_session.as_ref().map_or_else(
            || execute_ssa_module(program, ssa, &request),
            |session| {
                mncs_model::record_counter("reused_execution");
                session.execute(&request)
            },
        );
        trace_timing("compare-ssa", started);
        let backend = execute_backend(&request);
        trace_timing("compare-backend", started);
        unsupported |= matches!(body.status, ExecutionStatus::Unsupported)
            || matches!(ssa_result.status, ExecutionStatus::Unsupported)
            || matches!(backend.status, ExecutionStatus::Unsupported);
        invalid |= matches!(body.status, ExecutionStatus::InvalidRequest)
            || matches!(ssa_result.status, ExecutionStatus::InvalidRequest)
            || matches!(backend.status, ExecutionStatus::InvalidRequest);
        if observable_agree(&body, ssa_result.status, &ssa_result.returned, &backend)
            && effect_observations_agree(&body.effects, &ssa_result.effects, &backend.effects)
        {
            matching += 1;
        } else {
            mismatching += 1;
            if mismatches.is_empty() {
                mismatches.push(LayeredExecutionMismatch {
                    case_id: case_.id.clone(),
                    reason: "body, SSA, and backend observations diverge over this corpus case"
                        .to_owned(),
                    body: body.status,
                    ssa: ssa_result.status,
                    backend: backend.status,
                });
            }
        }
    }
    trace_timing("compare-total", started);
    let status = if invalid && matching == 0 {
        LayeredExecutionStatus::InvalidInput
    } else if mismatching > 0 {
        LayeredExecutionStatus::MismatchDetected
    } else if unsupported && matching == 0 {
        LayeredExecutionStatus::Unsupported
    } else {
        LayeredExecutionStatus::ConsistentOverCorpus
    };
    LayeredExecutionComparison {
        schema_version: LAYERED_EXECUTION_COMPARISON_SCHEMA_VERSION.to_owned(),
        interpretation: LAYERED_EXECUTION_COMPARISON_INTERPRETATION.to_owned(),
        status,
        matching_cases: matching,
        mismatching_cases: mismatching,
        mismatches,
    }
}

/// Whether the three layers observed the same effect sequence. Compared
/// by identity-bound triple (kind, target, capability) in execution
/// order: provenance and layer-local operation identities legitimately
/// differ (record-only intents carry no provenance), but the logical
/// effect — what was requested, of which resource, under whose authority,
/// in which order — must agree. Payload bytes are identified by the
/// realized phase's provenance, not by validation replay.
fn effect_observations_agree(
    body: &[mncs_model::ExecutionEffectEvent],
    ssa: &[mncs_model::ExecutionEffectEvent],
    backend: &[mncs_model::ExecutionEffectEvent],
) -> bool {
    fn signature(effect: &mncs_model::ExecutionEffectEvent) -> (&str, &str, &str) {
        (
            effect.kind.as_str(),
            effect.target.as_str(),
            effect.capability.as_str(),
        )
    }
    let body: Vec<(&str, &str, &str)> = body.iter().map(signature).collect();
    body == ssa.iter().map(signature).collect::<Vec<_>>()
        && body == backend.iter().map(signature).collect::<Vec<_>>()
}

fn observable_agree(
    body: &ExecutionResult,
    ssa_status: ExecutionStatus,
    ssa_returned: &[ExecutionValue],
    backend: &BackendExecutionResult,
) -> bool {
    if body.status != ssa_status || ssa_status != backend.status {
        return false;
    }
    match body.status {
        ExecutionStatus::Returned => {
            body.returned == ssa_returned && values_agree(ssa_returned, &backend.returned)
        }
        ExecutionStatus::RuntimeFailure | ExecutionStatus::BudgetExhausted => true,
        ExecutionStatus::Unsupported | ExecutionStatus::InvalidRequest => false,
    }
}

fn values_agree(left: &[ExecutionValue], right: &[ExecutionValue]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .all(|(left, right)| match (left, right) {
            (
                ExecutionValue::Integer {
                    value: left_value,
                    ty: left_ty,
                },
                ExecutionValue::Integer {
                    value: right_value,
                    ty: right_ty,
                },
            ) => {
                left_ty.bits == right_ty.bits
                    && *left_value == widen_to_type(*right_value, *left_ty)
            }
            (ExecutionValue::Boolean { value: left }, ExecutionValue::Boolean { value: right }) => {
                left == right
            }
            (
                ExecutionValue::Boolean { value },
                ExecutionValue::Integer {
                    value: int_value, ..
                },
            )
            | (
                ExecutionValue::Integer {
                    value: int_value, ..
                },
                ExecutionValue::Boolean { value },
            ) => *int_value == i128::from(*value),
            (
                ExecutionValue::Finite {
                    type_identity: left_type,
                    variant_identity: left_variant,
                    discriminant: left_discriminant,
                    payload: left_payload,
                },
                ExecutionValue::Finite {
                    type_identity: right_type,
                    variant_identity: right_variant,
                    discriminant: right_discriminant,
                    payload: right_payload,
                },
            ) => {
                left_type == right_type
                    && left_variant == right_variant
                    && left_discriminant == right_discriminant
                    && record_fields_agree(left_payload, right_payload)
            }
            (
                ExecutionValue::Record {
                    type_identity: left_type,
                    name: left_name,
                    fields: left_fields,
                },
                ExecutionValue::Record {
                    type_identity: right_type,
                    name: right_name,
                    fields: right_fields,
                },
            ) => {
                left_type == right_type
                    && left_name == right_name
                    && record_fields_agree(left_fields, right_fields)
            }
            // Bytes agree through their unsigned 8-bit domain.
            (ExecutionValue::Byte { value: left }, ExecutionValue::Byte { value: right }) => {
                left == right
            }
            // Binary64 values agree on exact bit patterns: bits (not
            // `f64`) are the serialized form, so bitwise equality is the
            // language-owned comparison. Boundary values are finite by
            // the float trap rule, so no NaN-bit ambiguity reaches here.
            (
                ExecutionValue::Float {
                    bits: left_bits,
                    ty: left_ty,
                },
                ExecutionValue::Float {
                    bits: right_bits,
                    ty: right_ty,
                },
            ) => left_ty.bits == right_ty.bits && left_bits == right_bits,
            // A byte returned from a scalar realization may surface as an
            // integer observation; agree through the byte domain when the
            // value fits.
            (
                ExecutionValue::Byte { value: left },
                ExecutionValue::Integer { value: right, .. },
            )
            | (
                ExecutionValue::Integer { value: right, .. },
                ExecutionValue::Byte { value: left },
            ) => (0..=255).contains(left) && (*left == widen_byte(*right)),
            // Sequences agree element-wise under the same observable rules.
            (
                ExecutionValue::Sequence { values: left },
                ExecutionValue::Sequence { values: right },
            ) => values_agree(left, right),
            (ExecutionValue::Vector { values: left }, ExecutionValue::Vector { values: right }) => {
                values_agree(left, right)
            }
            (ExecutionValue::Mask { lanes: left }, ExecutionValue::Mask { lanes: right }) => {
                left == right
            }
            _ => false,
        })
}

/// Normalize an observed integer into the unsigned 8-bit byte domain.
fn widen_byte(value: i128) -> i128 {
    value.rem_euclid(256)
}

/// Logical record agreement: fields are kept in canonical (sorted) name
/// order on both sides, so positional pairing is name pairing. Field values
/// agree recursively under the same observable rules.
fn record_fields_agree(
    left: &[(String, ExecutionValue)],
    right: &[(String, ExecutionValue)],
) -> bool {
    left.len() == right.len()
        && left.iter().zip(right).all(|(left, right)| {
            left.0 == right.0
                && values_agree(
                    std::slice::from_ref(&left.1),
                    std::slice::from_ref(&right.1),
                )
        })
}

fn failed(diagnostics: Vec<CompilerDiagnostic>) -> BackendResult {
    BackendResult {
        status: TransformationStatus::Fail,
        artifact: None,
        artifact_ref: None,
        evidence: None,
        diagnostics,
    }
}

pub fn selected_ssa_ref(ssa: &SsaModule) -> CompilerArtifactRef {
    CompilerArtifactRef::new(
        ArtifactRepresentation::SelectedSsa,
        SSA_SCHEMA_VERSION,
        ssa.fingerprint().expect("SSA is serializable"),
    )
}

pub fn plan_ref(plan: &TargetLoweringPlan) -> CompilerArtifactRef {
    let bytes = serde_json::to_vec(plan).expect("target lowering plan is serializable");
    CompilerArtifactRef::new(
        ArtifactRepresentation::TargetLoweringPlan,
        COMPILER_ARTIFACT_SCHEMA_VERSION,
        sha256_hex(&bytes),
    )
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        write!(&mut hex, "{byte:02x}").expect("writing to a String cannot fail");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;
    use mncs_model::{ExecutionCase, ExecutionPolicy, ExecutionTarget};

    fn program() -> Program {
        Program::from_json(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/executable/checked-add.mncs.json"
        )))
        .unwrap()
    }

    fn request(a: i128, b: i128) -> ExecutionRequest {
        ExecutionRequest {
            schema_version: mncs_model::EXECUTION_REQUEST_SCHEMA_VERSION.to_owned(),
            target: ExecutionTarget {
                module: "Examples.Executable".to_owned(),
                function: "checked_add".to_owned(),
            },
            type_arguments: Vec::new(),
            arguments: vec![
                ExecutionValue::Integer {
                    value: a,
                    ty: IntegerType {
                        bits: 32,
                        signed: true,
                    },
                },
                ExecutionValue::Integer {
                    value: b,
                    ty: IntegerType {
                        bits: 32,
                        signed: true,
                    },
                },
            ],
            step_budget: 64,
            policy: ExecutionPolicy::default(),
            host_grants: Vec::new(),
            call_depth_budget: None,
        }
    }

    #[test]
    fn retained_reference_comparison_matches_fresh_layers_on_new_requests() {
        let program = program();
        let compiler = mncs_compiler::ReferenceCompiler::default();
        let compilation_request = compiler
            .request_for_program_with_backend(
                &program,
                [
                    ArtifactRepresentation::Ssa,
                    ArtifactRepresentation::BackendArtifact,
                    ArtifactRepresentation::EvidenceBundle,
                ]
                .into_iter()
                .collect(),
                RESEARCH_BYTECODE_BACKEND_NAME,
            )
            .unwrap();
        let compilation = compiler.compile(compilation_request, &program);
        let ssa = compilation.emissions.ssa.unwrap();
        let artifact = compilation.emissions.backend.unwrap();
        let evidence = compilation.evidence.unwrap();
        let session = OwnedExecutionSession::new(artifact.clone()).unwrap();
        let empty: ExecutionCorpus = serde_json::from_value(serde_json::json!({
            "schema_version": "0.1", "name": "empty", "cases": []
        }))
        .unwrap();
        assert!(session.compare_reference(&empty, &[]).is_err());
        let mut stale = evidence.clone();
        stale.input.fingerprint.push('f');
        assert!(session.bind_reference(&stale).is_err());
        session.bind_reference(&evidence).unwrap();
        // Model a lowering defect that emits a self-consistent, validly
        // sealed payload for the wrong computation. Updating the emitted
        // backend reference keeps the compiler bundle structurally valid;
        // its independently selected semantic/SSA roots must still reject it.
        let mut drift = serde_json::to_value(&program).unwrap();
        drift["functions"][0]["body"]["blocks"][0]["operations"][0]["operands"] =
            serde_json::json!(["a", "a"]);
        let drift: Program = serde_json::from_value(drift).unwrap();
        let drift_ssa = drift.lower_to_ssa().unwrap();
        let drift_artifact = BackendArtifact::new_with_serialized_payload_and_compiler_metadata(
            artifact.backend.clone(),
            artifact.input.clone(),
            artifact.target.clone(),
            artifact.artifact_kind.clone(),
            artifact.format.clone(),
            &ResearchBytecodePayloadRef {
                schema_version: "0.1",
                program: &drift,
                ssa: &drift_ssa,
            },
            artifact.exports.clone(),
            artifact.assumptions.clone(),
            artifact.obligations_generated.clone(),
            artifact.proof_bindings.clone(),
            artifact.execution_applicability.clone(),
            artifact.evidence_dependencies.clone(),
            artifact.unsupported.clone(),
            artifact.status,
            mncs_model::BackendArtifactCompilerMetadata {
                function_value_contracts: artifact.function_value_contracts.clone(),
                callable_bindings: artifact.callable_bindings.clone(),
                composite_value_contracts: artifact.composite_value_contracts.clone(),
                interface_identity: artifact.interface_identity.clone(),
                generic_entrypoints: artifact.generic_entrypoints.clone(),
            },
        )
        .unwrap();
        let replacement = CompilerArtifactRef::new(
            ArtifactRepresentation::BackendArtifact,
            BACKEND_ARTIFACT_SCHEMA_VERSION,
            drift_artifact.bytes_sha256.clone(),
        );
        let mut drift_evidence = evidence.clone();
        for reference in &mut drift_evidence.emitted_artifacts {
            if reference.representation == ArtifactRepresentation::BackendArtifact {
                *reference = replacement.clone();
            }
        }
        for edge in &mut drift_evidence.transformation_edges {
            if edge.output.representation == ArtifactRepresentation::BackendArtifact {
                *edge = mncs_model::TransformationEdge::new(
                    edge.input.clone(),
                    replacement.clone(),
                    edge.pass.clone(),
                    edge.assumptions_consumed.clone(),
                    edge.obligations_generated.clone(),
                    edge.evidence.clone(),
                    edge.status,
                    edge.provenance.clone(),
                );
            }
        }
        drift_evidence.seal();
        assert!(drift_evidence.validate_integrity().is_empty());
        let drift_session = OwnedExecutionSession::new(drift_artifact).unwrap();
        assert!(drift_session.reused());
        assert!(drift_session
            .bind_reference(&drift_evidence)
            .unwrap_err()
            .contains("independently emitted"));
        let shared_body = BodyExecutionSession::from_shared(Arc::new(program.clone()));
        for mut request in [
            request(20, 22),
            request(i128::from(i32::MAX), 1),
            request(-3, 7),
        ] {
            for budget in [1, 32768] {
                request.step_budget = budget;
                assert_eq!(
                    shared_body.execute(&request),
                    BodyExecutionSession::new(&program).execute(&request)
                );
                let corpus = ExecutionCorpus {
                    schema_version: mncs_model::EXECUTION_CORPUS_SCHEMA_VERSION.to_owned(),
                    name: "new-reference-input".to_owned(),
                    properties: Vec::new(),
                    stateful_cases: Vec::new(),
                    cases: vec![ExecutionCase {
                        id: "case".to_owned(),
                        request: request.clone(),
                        expected: None,
                        expected_status: None,
                        maximum_steps: None,
                        expected_effects: Vec::new(),
                        prohibit_unexpected_effects: false,
                    }],
                };
                assert_eq!(
                    session.compare_reference(&corpus, &[]).unwrap(),
                    compare_body_ssa_and_backend(&program, &ssa, &artifact, &corpus, &[]),
                );
            }
        }
        assert_eq!(
            session.compare_reference(&empty, &[]).unwrap().status,
            LayeredExecutionStatus::InvalidInput
        );
        let selected = selected_ssa_ref(&ssa);
        let wasm = lower_selected_ssa(
            &program,
            &ssa,
            selected.clone(),
            &portable_wasm_plan(selected),
        )
        .artifact
        .unwrap();
        assert!(OwnedExecutionSession::new(wasm)
            .unwrap()
            .compare_reference(&empty, &[])
            .is_err());
    }

    #[test]
    fn production_only_test_case_lookup_skips_program_identity_rebuild() {
        let program = program();
        assert!(program.functions.iter().all(|function| !function.is_test));

        mncs_model::reset_cost_report();
        assert!(language_test_case_identities(&program).is_empty());
        assert_eq!(mncs_model::cost_report().canonical_hash_count, 0);
    }

    #[test]
    fn artifact_hex_reader_streams_json_bytes_and_rejects_malformed_hex() {
        let mut reader = ArtifactHexReader::new("7B2278223A226F6B227D");
        let mut decoded = Vec::new();
        std::io::Read::read_to_end(&mut reader, &mut decoded).unwrap();
        assert_eq!(decoded, br#"{"x":"ok"}"#);
        let value: serde_json::Value = serde_json::from_slice(&decoded).unwrap();
        assert_eq!(value["x"], "ok");

        for malformed in ["6", "6Z"] {
            let mut reader = ArtifactHexReader::new(malformed);
            assert!(std::io::Read::read_to_end(&mut reader, &mut Vec::new()).is_err());
        }
    }

    #[test]
    fn borrowed_research_bytecode_payload_preserves_owned_wire_encoding() {
        let program = program();
        let ssa = program.lower_to_ssa().unwrap();
        let owned = ResearchBytecodePayload {
            schema_version: "0.1".to_owned(),
            program: Arc::new(program.clone()),
            ssa: Arc::new(ssa.clone()),
        };
        let borrowed = ResearchBytecodePayloadRef {
            schema_version: "0.1",
            program: &program,
            ssa: &ssa,
        };

        let owned_bytes = serde_json::to_vec(&owned).unwrap();
        let borrowed_bytes = serde_json::to_vec(&borrowed).unwrap();
        assert_eq!(borrowed_bytes, owned_bytes);

        let decoded: ResearchBytecodePayload = serde_json::from_slice(&borrowed_bytes).unwrap();
        assert_eq!(decoded.program.as_ref(), &program);
        assert_eq!(decoded.ssa.as_ref(), &ssa);
    }

    #[test]
    fn checked_add_lowers_to_wasm_and_agrees_with_body_and_ssa() {
        let program = program();
        let ssa = program.lower_to_ssa().unwrap();
        let selected = selected_ssa_ref(&ssa);
        let plan = portable_wasm_plan(selected.clone());
        let result = lower_selected_ssa(&program, &ssa, selected, &plan);
        assert_eq!(result.status, TransformationStatus::Pass);
        let artifact = result.artifact.unwrap();
        assert!(artifact.bytes_hex.starts_with("0061736d01000000"));
        assert!(artifact.identity_is_valid());
        let executed = execute_backend(&artifact, &request(20, 22));
        assert_eq!(executed.status, ExecutionStatus::Returned);
        assert_eq!(
            executed.returned,
            vec![ExecutionValue::Integer {
                value: 42,
                ty: IntegerType {
                    bits: 32,
                    signed: true,
                },
            }]
        );
        let overflow = execute_backend(&artifact, &request(i128::from(i32::MAX), 1));
        assert_eq!(overflow.status, ExecutionStatus::RuntimeFailure);
        let corpus = ExecutionCorpus {
            schema_version: mncs_model::EXECUTION_CORPUS_SCHEMA_VERSION.to_owned(),
            name: "checked-add-backend".to_owned(),
            properties: Vec::new(),
            stateful_cases: Vec::new(),
            cases: vec![
                ExecutionCase {
                    id: "sum".to_owned(),
                    request: request(20, 22),
                    expected: None,
                    expected_status: None,
                    maximum_steps: None,
                    expected_effects: Vec::new(),
                    prohibit_unexpected_effects: false,
                },
                ExecutionCase {
                    id: "overflow".to_owned(),
                    request: request(i128::from(i32::MAX), 1),
                    expected: None,
                    expected_status: None,
                    maximum_steps: None,
                    expected_effects: Vec::new(),
                    prohibit_unexpected_effects: false,
                },
            ],
        };
        let comparison = compare_body_ssa_and_backend(&program, &ssa, &artifact, &corpus, &[]);
        assert_eq!(
            comparison.interpretation,
            LAYERED_EXECUTION_COMPARISON_INTERPRETATION
        );
        assert_eq!(
            comparison.status,
            LayeredExecutionStatus::ConsistentOverCorpus
        );
    }

    /// Issue #108: a corpus-reused session must observe exactly what per-case
    /// one-shot execution observes, on both executable backends. A tampered
    /// artifact must fail closed into the one-shot path, never into silent
    /// reuse of unvalidated material.
    #[test]
    fn execution_session_reuse_matches_one_shot_on_both_backends() {
        let program = program();
        let ssa = program.lower_to_ssa().unwrap();
        let selected = selected_ssa_ref(&ssa);
        for backend in [
            PORTABLE_WASM_MVP_BACKEND_NAME,
            RESEARCH_BYTECODE_BACKEND_NAME,
        ] {
            let plan = plan_for_backend(backend, selected.clone()).expect("backend plan");
            let artifact = lower_with_backend(backend, &program, &ssa, selected.clone(), &plan)
                .artifact
                .expect("backend artifact");
            let session = BackendExecutionSession::new(&artifact);
            assert!(
                session.reused(),
                "{backend}: session should reuse preparation"
            );
            for (a, b) in [(20, 22), (1, 2), (i128::from(i32::MAX), 1)] {
                let request = request(a, b);
                let expected = execute_backend(&artifact, &request);
                let observed = session.execute(&request);
                assert_eq!(observed.status, expected.status, "{backend} {a},{b}");
                assert_eq!(observed.returned, expected.returned, "{backend} {a},{b}");
                assert_eq!(observed.steps, expected.steps, "{backend} {a},{b}");
                assert_eq!(
                    observed.artifact_sha256, expected.artifact_sha256,
                    "{backend} {a},{b}"
                );
            }
            // Tamper: flip one byte of the artifact payload. Identity no
            // longer validates, so the session must decline reuse and the
            // one-shot path must fail closed rather than execute.
            let mut tampered = artifact.clone();
            let mut bytes = tampered.bytes().expect("artifact bytes");
            let mid = bytes.len() / 2;
            bytes[mid] ^= 0x01;
            tampered.bytes_hex = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
            let tampered_session = BackendExecutionSession::new(&tampered);
            assert!(
                !tampered_session.reused(),
                "{backend}: tampered artifact must not reuse preparation"
            );
            let tampered_result = tampered_session.execute(&request(1, 2));
            assert_eq!(
                tampered_result,
                execute_backend(&tampered, &request(1, 2)),
                "{backend}: fallback must equal one-shot"
            );
            assert_ne!(tampered_result.status, ExecutionStatus::Returned);
        }
    }

    /// Native provider amortization: a retained `BackendExecutionSession`
    /// must observe exactly what per-case one-shot execution observes on
    /// the C11, LLVM, and Cranelift backends — one JIT/toolchain
    /// preparation per artifact, then reuse across cases. Where the host
    /// cannot prepare (no toolchain, denied executable memory), the
    /// session must degrade to the one-shot path and still agree with it,
    /// never refuse or diverge. Tampered artifacts decline reuse exactly
    /// like the embedded backends above.
    #[test]
    fn native_execution_session_reuse_matches_one_shot() {
        let program = program();
        let ssa = program.lower_to_ssa().unwrap();
        let selected = selected_ssa_ref(&ssa);
        for backend in [C11_BACKEND_NAME, LLVM_BACKEND_NAME, CRANELIFT_BACKEND_NAME] {
            let plan = plan_for_backend(backend, selected.clone()).expect("backend plan");
            let artifact = lower_with_backend(backend, &program, &ssa, selected.clone(), &plan)
                .artifact
                .expect("backend artifact");
            let session = BackendExecutionSession::new(&artifact);
            if !session.reused() {
                // Host cannot prepare this provider (no toolchain or no
                // executable memory): the honest degradation is one-shot
                // per case, and it must still equal one-shot.
                let fallback = session.execute(&request(20, 22));
                assert_eq!(
                    fallback,
                    execute_backend(&artifact, &request(20, 22)),
                    "{backend}: unprepared fallback must equal one-shot"
                );
                continue;
            }
            for (a, b) in [(20, 22), (1, 2), (i128::from(i32::MAX), 1)] {
                let request = request(a, b);
                let expected = execute_backend(&artifact, &request);
                let observed = session.execute(&request);
                assert_eq!(observed.status, expected.status, "{backend} {a},{b}");
                assert_eq!(observed.returned, expected.returned, "{backend} {a},{b}");
                assert_eq!(
                    observed.artifact_sha256, expected.artifact_sha256,
                    "{backend} {a},{b}"
                );
            }
            let mut tampered = artifact.clone();
            let mut bytes = tampered.bytes().expect("artifact bytes");
            let mid = bytes.len() / 2;
            bytes[mid] ^= 0x01;
            tampered.bytes_hex = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
            let tampered_session = BackendExecutionSession::new(&tampered);
            assert!(
                !tampered_session.reused(),
                "{backend}: tampered artifact must not reuse preparation"
            );
            let tampered_result = tampered_session.execute(&request(1, 2));
            assert_eq!(
                tampered_result,
                execute_backend(&tampered, &request(1, 2)),
                "{backend}: fallback must equal one-shot"
            );
            assert_ne!(tampered_result.status, ExecutionStatus::Returned);
        }
    }

    /// Issue #112: a corpus-shared body session must observe exactly what
    /// per-call one-shot body execution observes, including across nested
    /// MNCS calls (which previously re-validated and re-fingerprinted the
    /// whole program per call). Step budgets stay per-call: exhaustion in
    /// the session must equal exhaustion one-shot.
    #[test]
    fn body_session_matches_one_shot_with_nested_calls() {
        let envelope = mncs_syntax::SourceEnvelope::inline(
            mncs_syntax::SourceArtifactKind::Program,
            "nested-session",
            "mncs 0.10;\nmodule test.nested;\nfn double(x: i64) -> (result: i64) { return x +% x; }\nfn quadruple(x: i64) -> (result: i64) { return double(x) +% double(x); }\n"
                .to_owned(),
        );
        let parsed = mncs_syntax::parse(&envelope);
        assert!(
            parsed.is_valid(),
            "fixture parses: {:?}",
            parsed.diagnostics
        );
        let program = mncs_compiler::elaborate_program(&parsed.ast.expect("fixture AST"))
            .expect("fixture elaborates");
        assert!(program.validate().valid, "fixture validates");
        let session = BodyExecutionSession::new(&program);
        let request = |budget| mncs_model::ExecutionRequest {
            schema_version: mncs_model::EXECUTION_REQUEST_SCHEMA_VERSION.to_owned(),
            target: mncs_model::ExecutionTarget {
                module: "test.nested".to_owned(),
                function: "quadruple".to_owned(),
            },
            type_arguments: Vec::new(),
            arguments: vec![mncs_model::ExecutionValue::Integer {
                value: 21,
                ty: mncs_model::IntegerType {
                    bits: 64,
                    signed: true,
                },
            }],
            step_budget: budget,
            policy: mncs_model::ExecutionPolicy::default(),
            host_grants: Vec::new(),
            call_depth_budget: None,
        };
        let generous = session.execute(&request(10_000));
        assert_eq!(generous.status, mncs_model::ExecutionStatus::Returned);
        assert_eq!(
            generous.returned,
            vec![mncs_model::ExecutionValue::Integer {
                value: 84,
                ty: mncs_model::IntegerType {
                    bits: 64,
                    signed: true,
                },
            }]
        );
        for budget in [1, 8, 64, 10_000] {
            let expected = mncs_model::execute_with_policy(&program, &request(budget));
            assert_eq!(
                session.execute(&request(budget)),
                expected,
                "session must equal one-shot at budget {budget}"
            );
        }
    }

    #[test]
    fn saturating_and_widening_arithmetic_agree_across_both_executable_backends() {
        let program = Program::from_json(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/executable/arithmetic-envelope.mncs.json"
        )))
        .expect("arithmetic envelope");
        assert!(program.validate().valid);
        let ssa = program.lower_to_ssa().expect("arithmetic SSA");
        let corpus: ExecutionCorpus = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/execution/arithmetic-envelope-corpus.json"
        )))
        .expect("arithmetic corpus");
        let selected = selected_ssa_ref(&ssa);
        for backend in [
            PORTABLE_WASM_MVP_BACKEND_NAME,
            RESEARCH_BYTECODE_BACKEND_NAME,
        ] {
            let plan = plan_for_backend(backend, selected.clone()).expect("backend plan");
            let artifact = lower_with_backend(backend, &program, &ssa, selected.clone(), &plan)
                .artifact
                .expect("arithmetic artifact");
            let comparison = compare_body_ssa_and_backend(&program, &ssa, &artifact, &corpus, &[]);
            assert_eq!(
                comparison.status,
                LayeredExecutionStatus::ConsistentOverCorpus,
                "{backend}: {comparison:#?}"
            );
            assert_eq!(comparison.matching_cases, 5);
            assert_eq!(comparison.mismatching_cases, 0);
        }
    }

    #[test]
    fn two_backend_adapters_share_selected_ssa_without_sharing_artifact_shape() {
        let program = program();
        let ssa = program.lower_to_ssa().unwrap();
        let selected = selected_ssa_ref(&ssa);
        let wasm = lower_with_backend(
            "portable-wasm",
            &program,
            &ssa,
            selected.clone(),
            &portable_wasm_plan(selected.clone()),
        )
        .artifact
        .unwrap();
        let bytecode = lower_with_backend(
            "research-bytecode",
            &program,
            &ssa,
            selected.clone(),
            &research_bytecode_plan(selected),
        )
        .artifact
        .unwrap();
        assert_eq!(wasm.input, bytecode.input);
        assert_ne!(wasm.backend, bytecode.backend);
        assert_eq!(wasm.artifact_kind, PORTABLE_WASM_ARTIFACT_KIND);
        assert_eq!(bytecode.artifact_kind, RESEARCH_BYTECODE_ARTIFACT_KIND);
        assert_ne!(wasm.identity, bytecode.identity);
        let wasm_result = execute_backend(&wasm, &request(20, 22));
        let bytecode_result = execute_backend(&bytecode, &request(20, 22));
        assert_eq!(wasm_result.status, ExecutionStatus::Returned);
        assert_eq!(wasm_result.returned, bytecode_result.returned);
    }

    #[test]
    fn backend_capabilities_are_identity_bound_and_non_wasm_shaped() {
        let wasm = portable_wasm_capabilities();
        let bytecode = research_bytecode_capabilities();
        assert!(wasm.identity_is_valid());
        assert!(bytecode.identity_is_valid());
        assert_ne!(wasm.backend, bytecode.backend);
        assert!(bytecode
            .artifact_kinds
            .contains(RESEARCH_BYTECODE_ARTIFACT_KIND));
        assert!(!bytecode
            .artifact_kinds
            .contains(PORTABLE_WASM_ARTIFACT_KIND));
        let matrix = backend_family_matrix();
        // Five in-tree realizations plus three external-LLVM target families.
        assert_eq!(matrix.backends.len(), 8);
        assert!(matrix
            .planned_unimplemented
            .iter()
            .any(|name| name.contains("spir-v")));
        assert!(backend_adapter("mncs-riscv32").is_some());
        assert!(backend_adapter("mncs-ebpf").is_some());
        assert!(backend_adapter("mncs-ptx64").is_some());
        for row in &matrix.backends {
            assert!(!row.artifact_kinds.is_empty());
            assert!(!row.required_target_facts.is_empty());
        }
    }

    fn lower_named(name: &str) -> mncs_model::BackendResult {
        let program = program();
        let ssa = program.lower_to_ssa().unwrap();
        let selected = selected_ssa_ref(&ssa);
        let plan = plan_for_backend(name, selected.clone()).unwrap();
        lower_with_backend(name, &program, &ssa, selected, &plan)
    }

    #[test]
    fn llvm_c11_and_cranelift_lower_checked_add() {
        for name in [LLVM_BACKEND_NAME, C11_BACKEND_NAME, CRANELIFT_BACKEND_NAME] {
            let result = lower_named(name);
            assert_eq!(result.status, TransformationStatus::Pass, "{name}");
            let artifact = result.artifact.unwrap();
            assert!(artifact.identity_is_valid());
            assert_ne!(artifact.artifact_kind, PORTABLE_WASM_ARTIFACT_KIND);
            let executed = execute_backend(&artifact, &request(20, 22));
            if executed.status == ExecutionStatus::Unsupported {
                let reason = executed
                    .failure
                    .as_ref()
                    .map(|failure| failure.reason.as_str())
                    .unwrap_or("");
                assert!(
                    reason.contains("unavailable toolchain")
                        || reason.contains("unsupported target")
                        || reason.contains("Cranelift"),
                    "{name}: {reason}"
                );
                continue;
            }
            assert_eq!(
                executed.status,
                ExecutionStatus::Returned,
                "{name}: {:?}",
                executed.failure
            );
            assert_eq!(
                executed.returned,
                vec![ExecutionValue::Integer {
                    value: 42,
                    ty: IntegerType {
                        bits: 32,
                        signed: true,
                    },
                }]
            );
            let overflow = execute_backend(&artifact, &request(i128::from(i32::MAX), 1));
            assert_eq!(overflow.status, ExecutionStatus::RuntimeFailure, "{name}");
        }
    }

    #[test]
    fn executable_lowering_rejects_generic_templates_at_the_backend_boundary() {
        let mut program = program();
        let ssa = program.lower_to_ssa().expect("baseline SSA");
        program.functions[0]
            .generic_params
            .push(mncs_model::GenericParam {
                name: "T".to_owned(),
                kind: mncs_model::GenericParamKind::Type,
            });
        let selected = selected_ssa_ref(&ssa);
        let plan = portable_wasm_plan(selected.clone());
        let result = lower_selected_ssa(&program, &ssa, selected, &plan);
        assert_eq!(result.status, TransformationStatus::Fail);
        assert!(result
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "CGN103"));
    }

    #[test]
    fn llvm_withholds_nsw_without_current_no_overflow_evidence() {
        let result = lower_named(LLVM_BACKEND_NAME);
        let artifact = result.artifact.unwrap();
        let ir = String::from_utf8(artifact.bytes().unwrap()).unwrap();
        assert!(ir.contains("llvm.sadd.with.overflow") || ir.contains("with.overflow"));
        assert!(artifact
            .assumptions
            .iter()
            .any(|assumption| assumption.contains("withheld")));
        assert!(!ir.contains(" add nsw i32"));
    }

    #[test]
    fn llvm_emits_nsw_only_with_a_recheckable_constant_range_certificate() {
        let program = Program::from_json(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/executable/verified-constant-add.mncs.json"
        )))
        .expect("constant program");
        assert!(program.validate().valid);
        let ssa = program.lower_to_ssa().expect("SSA");
        let selected = selected_ssa_ref(&ssa);
        let result = lower_with_backend(
            LLVM_BACKEND_NAME,
            &program,
            &ssa,
            selected.clone(),
            &plan_for_backend(LLVM_BACKEND_NAME, selected).unwrap(),
        );
        let artifact = result.artifact.expect("LLVM artifact");
        let ir = String::from_utf8(artifact.bytes().unwrap()).unwrap();
        assert!(ir.contains(" add nsw i32"), "{ir}");
        assert!(ir.contains(" add nuw i32"), "{ir}");
        let emitted = artifact
            .promise_decisions
            .iter()
            .find(|decision| decision.permitted)
            .expect("permitted promise decision");
        let certificate = emitted.certificate.as_ref().expect("certificate");
        assert!(certificate.identity_is_valid());
        let instruction = ssa.functions[0].blocks[0]
            .instructions
            .iter()
            .find(|instruction| {
                matches!(
                    instruction.kind,
                    mncs_model::SsaInstructionKind::Integer { .. }
                )
            })
            .expect("integer instruction");
        assert!(crate::promises::verify_constant_no_overflow_certificate(
            &ssa,
            instruction,
            certificate
        ));
        let mut stale = ssa.clone();
        stale.identity = SemanticId("mncs:stale:selected-ssa".to_owned());
        assert!(!crate::promises::verify_constant_no_overflow_certificate(
            &stale,
            instruction,
            certificate
        ));
        for promise in [
            mncs_model::BackendPromise::InBounds,
            mncs_model::BackendPromise::Alignment,
            mncs_model::BackendPromise::NonAliasing,
            mncs_model::BackendPromise::Relaxation,
        ] {
            assert!(artifact
                .promise_decisions
                .iter()
                .any(|decision| decision.promise == promise && !decision.permitted));
        }
        let mut tampered = artifact.clone();
        tampered.promise_decisions[0]
            .reason
            .push_str("; unauthorized mutation");
        assert!(!tampered.identity_is_valid());
    }

    #[test]
    fn artifact_and_backend_mismatch_is_not_returned() {
        let program = program();
        let ssa = program.lower_to_ssa().unwrap();
        let selected = selected_ssa_ref(&ssa);
        let mut artifact = lower_with_backend(
            LLVM_BACKEND_NAME,
            &program,
            &ssa,
            selected.clone(),
            &plan_for_backend(LLVM_BACKEND_NAME, selected).unwrap(),
        )
        .artifact
        .unwrap();
        artifact.backend = research_bytecode_backend();
        let executed = execute_backend(&artifact, &request(1, 1));
        assert_ne!(executed.status, ExecutionStatus::Returned);
        assert_eq!(executed.status, ExecutionStatus::InvalidRequest);
    }

    #[test]
    fn llvm_and_c11_reject_missing_target_facts() {
        let program = program();
        let ssa = program.lower_to_ssa().unwrap();
        let selected = selected_ssa_ref(&ssa);
        let plan = TargetLoweringPlan::with_unknown_facts(
            selected.clone(),
            TargetContractRef::new("mystery-target", BTreeMap::new(), Vec::new(), Vec::new()),
            None,
            vec!["data-layout evidence".to_owned()],
        );
        let llvm = crate::llvm::lower_llvm(&program, &ssa, selected.clone(), &plan);
        let c11 = crate::c11::lower_c11(&program, &ssa, selected, &plan);
        assert_eq!(llvm.status, TransformationStatus::Unknown);
        assert_eq!(c11.status, TransformationStatus::Unknown);
        assert!(llvm.artifact.is_none());
        assert!(c11.artifact.is_none());
    }

    #[test]
    fn unevidenced_target_does_not_emit_a_backend_artifact() {
        let program = program();
        let ssa = program.lower_to_ssa().unwrap();
        let selected = selected_ssa_ref(&ssa);
        let plan = TargetLoweringPlan::with_unknown_facts(
            selected.clone(),
            TargetContractRef::new("mystery-target", BTreeMap::new(), Vec::new(), Vec::new()),
            None,
            vec!["data-layout evidence".to_owned()],
        );
        let result = lower_selected_ssa(&program, &ssa, selected, &plan);
        assert_eq!(result.status, TransformationStatus::Unknown);
        assert!(result.artifact.is_none());
    }

    #[test]
    fn malformed_wasm_is_not_executed_as_success() {
        let program = program();
        let ssa = program.lower_to_ssa().unwrap();
        let selected = selected_ssa_ref(&ssa);
        let plan = portable_wasm_plan(selected.clone());
        let mut artifact = lower_selected_ssa(&program, &ssa, selected, &plan)
            .artifact
            .unwrap();
        "00".clone_into(&mut artifact.bytes_hex);
        let executed = execute_backend(&artifact, &request(1, 1));
        assert_ne!(executed.status, ExecutionStatus::Returned);
    }
}

#[cfg(test)]
mod record_tests {
    use super::*;
    use mncs_model::{ExecutionPolicy, ExecutionTarget};

    fn record_program() -> Program {
        Program::from_json(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/executable/record-values.mncs.json"
        )))
        .unwrap()
    }

    fn record_request(value: i128) -> ExecutionRequest {
        ExecutionRequest {
            schema_version: mncs_model::EXECUTION_REQUEST_SCHEMA_VERSION.to_owned(),
            target: ExecutionTarget {
                module: "examples.profile05_record_values".to_owned(),
                function: "main".to_owned(),
            },
            type_arguments: Vec::new(),
            arguments: vec![ExecutionValue::Integer {
                value,
                ty: IntegerType {
                    bits: 32,
                    signed: true,
                },
            }],
            step_budget: 256,
            policy: ExecutionPolicy::default(),
            host_grants: Vec::new(),
            call_depth_budget: None,
        }
    }

    #[test]
    fn record_values_forward_through_wasm_and_agree_with_reference_execution() {
        let program = record_program();
        let ssa = program.lower_to_ssa().unwrap();
        let selected = selected_ssa_ref(&ssa);
        let plan = portable_wasm_plan(selected.clone());
        let result = lower_selected_ssa(&program, &ssa, selected, &plan);
        assert_eq!(result.status, TransformationStatus::Pass, "{result:?}");
        let artifact = result.artifact.expect("wasm artifact");
        for value in [0_i128, -5] {
            let wasm = execute_backend(&artifact, &record_request(value));
            assert_eq!(wasm.status, ExecutionStatus::Returned);
            // The reference (language-owned) execution is the semantic oracle.
            let reference = mncs_model::execute(&program, &record_request(value));
            assert_eq!(reference.status, ExecutionStatus::Returned);
            assert_eq!(wasm.returned, reference.returned, "value {value} agrees");
        }
        let overflow = execute_backend(&artifact, &record_request(i128::from(i32::MAX)));
        assert_eq!(overflow.status, ExecutionStatus::RuntimeFailure);
    }
}
