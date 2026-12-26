mod digest_grants;
mod issuance;
mod launcher;
mod workspace_cache;

use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::{self, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    process::{Command, ExitCode},
    time::Instant,
};

use mncs_codegen::{
    backend_adapter, backend_capabilities, backend_family_matrix, backend_names,
    compare_body_ssa_and_backend, emit_verified_native_ssa_c11, execute_backend,
    lower_selected_ssa, portable_wasm_plan, selected_ssa_ref, target_for_backend,
    target_is_portable_wasm, target_is_ptx64, BackendExecutionSession, BackendStatefulSession,
    NativeSsaScalarModule,
};
use mncs_compiler::{
    bundle::{collect_library_modules, StdlibBundle},
    declaration_inventory, declaration_inventory_from_ast, language_inventory, native_node_profile,
    reference_compiler_architecture, ModuleResolution, ModuleResolutionOutcome, ModuleResolver,
    ReferenceCompiler, SourceFrontEndResult,
};
use mncs_embed::{
    cache::{CompiledArtifactCache, CompiledArtifactCacheKey},
    process::{run_bounded, ProcessRequest, MAX_CAPTURE_BYTES, MAX_DEADLINE_MS},
    structured::StructuredDocument,
    AdmittedProvider, Artifact as EmbedArtifact, BatchCall as EmbedBatchCall,
    CallOptions as EmbedCallOptions, Grant as EmbedGrant, ProviderDescriptor, ProviderFacts,
    ProviderRegistry, Session as EmbedSession,
};
use mncs_model::{
    compare_body_and_ssa, compare_execution, execute_observed, execute_ssa, execute_with_policy,
    process::MAX_ENVIRONMENT_BYTES, ArtifactRepresentation, CandidateEvaluation, CausalSlice,
    ComparisonStatus, CompilationResult, CompilationStatus, CompilationStudyRequest,
    CompilationStudyResult, Confidence, DeterministicVerifier, DiagnosticCategory,
    DiagnosticObligation, EvidenceFreshness, EvidenceManifest, EvidenceState, ExecutionComparison,
    ExecutionCorpus, ExecutionObservationPolicy, ExecutionProperty, ExecutionRequest,
    ExecutionStatus, ExecutionValue, FunctionBody, HostExecutionValue, HostGrant,
    LanguageExperimentCaseObservation, LanguageExperimentComparison, LanguageExperimentDefinition,
    LanguageExperimentPropertyObservation, LanguageExperimentResult,
    LanguageExperimentStatefulCaseObservation, LoweringExecutionComparison,
    LoweringExecutionStatus, ObligationStatus, ObservationCapturePolicy, ObservedExecutionResult,
    Program, RealizationRequest, SemanticDiff, SemanticId, SsaModule, StatefulExecutionCase,
    StatefulExecutionResult, TargetContractRef, ValidatorRequirement,
    PROCESS_LAUNCH_VECTOR_CAPACITY,
};
use mncs_syntax::{
    analyze, SourceArtifactKind, SourceEnvelope, SourceMetrics, SourceOrigin, SourceOriginKind,
};
use mncs_translation_check::{
    generate, validate_backend_lowering, validate_branch_simplification, validate_checked_elision,
    validate_constant_folding, validate_unreachable_removal,
};
use serde::{Deserialize, Serialize};

const OBSERVED_EXECUTION_COMMAND_SCHEMA_VERSION: &str = "mncs.execution-observation-command/1";

/// Bounded summary emitted by `experiment execute --baseline` after executing a
/// frozen backend artifact against a recorded baseline experiment result.
const FROZEN_REPLICATION_SUMMARY_SCHEMA_VERSION: &str = "0.1";
const LANGUAGE_EXPERIMENT_INTERPRETATION: &str = mncs_model::LANGUAGE_EXPERIMENT_INTERPRETATION;

fn trace_timing(stage: &str, cumulative_started: &Instant, stage_started: &mut Instant) {
    let cumulative_elapsed = cumulative_started.elapsed();
    let exclusive_elapsed = stage_started.elapsed();
    mncs_model::record_stage(stage, cumulative_elapsed);
    mncs_model::record_exclusive_stage(stage, exclusive_elapsed);
    if env::var_os("MNCS_TIMINGS").is_some() {
        eprintln!(
            "mncs-timing stage={} cumulative_elapsed_ms={} exclusive_elapsed_ms={}",
            stage,
            cumulative_elapsed.as_millis(),
            exclusive_elapsed.as_millis(),
        );
    }
    *stage_started = Instant::now();
}

fn trace_application_timing(stage: &str, started: &Instant) {
    if env::var_os("MNCS_TIMINGS").is_some() {
        eprintln!(
            "mncs-timing stage={} elapsed_ms={}",
            stage,
            started.elapsed().as_millis(),
        );
    }
}

const CLI_WORKER_STACK_BYTES: usize = 8 * 1024 * 1024;

fn main() -> ExitCode {
    if env::args().nth(1).as_deref() == Some("--build-info") && env::args().nth(2).is_none() {
        println!(
            "{}",
            include_str!(concat!(
                env!("OUT_DIR"),
                "/mncs-language-build-receipt.json"
            ))
        );
        return ExitCode::SUCCESS;
    }
    std::thread::Builder::new()
        .name("mncs-cli".to_owned())
        .stack_size(CLI_WORKER_STACK_BYTES)
        .spawn(run_cli)
        .expect("unable to start bounded CLI worker")
        .join()
        .unwrap_or_else(|_| ExitCode::from(101))
}

fn run_cli() -> ExitCode {
    let mut args = env::args().skip(1);
    let Some(command) = args.next() else {
        print_usage();
        return ExitCode::from(2);
    };

    match command.as_str() {
        "validate" => {
            let Some(path) = args.next() else {
                eprintln!("error: validate requires a manifest path");
                print_usage();
                return ExitCode::from(2);
            };
            if args.next().is_some() {
                eprintln!("error: unexpected additional arguments");
                return ExitCode::from(2);
            }
            validate(&path)
        }
        "language-inventory" => language_inventory_command(args),
        "declaration-inventory" => declaration_inventory_command(args),
        "test-inventory" => test_inventory_command(args),
        "test" => test_command(args),
        "call" => call_command(args),
        "run-app" => run_app_command(args),
        "run-structured" => run_structured_command(args),
        "run-launcher" => launcher::run(env::args_os().skip(2)),
        "process" => process_command(args),
        "canonicalize" => one_manifest_command(args, canonicalize),
        "identity" => one_manifest_command(args, identity),
        "graph" => one_manifest_command(args, graph),
        "evidence-manifest" => one_manifest_command(args, evidence_manifest),
        "ir" => one_manifest_command(args, ir),
        "ssa" => one_manifest_command(args, ssa),
        "obligations" => one_manifest_command(args, obligations),
        "verify" => one_manifest_command(args, verify),
        "diagnose" => one_manifest_command(args, diagnose),
        "body" => one_manifest_command(args, body),
        "trace" => one_manifest_command(args, trace),
        "verifier-request" => one_manifest_command(args, verifier_request),
        "execute" => execution_command(args),
        "observe" => observation_command(args),
        "execute-ssa" => ssa_execution_command(args),
        "compare-execution" => execution_compare_command(args),
        "check-lowering-execution" => lowering_execution_command(args),
        "compile" => compile_command(args),
        "abi" => abi_command(args),
        "execute-backend" => backend_execution_command(args),
        "emit-native-ssa-c11" => native_ssa_c11_command(args),
        "check-backend-execution" => backend_compare_command(args),
        "conformance" => conformance_command(args),
        "validate-translation" => validate_translation_command(args),
        "compiler-architecture" => {
            if args.next().is_some() {
                eprintln!("error: compiler-architecture does not accept arguments");
                return ExitCode::from(2);
            }
            if print_json(&reference_compiler_architecture()) {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(2)
            }
        }
        "compiler-study" => compiler_study_command(args),
        "source-study" => source_study_command(args),
        "experiment" => experiment_command(args),
        "corpus" => corpus_command(args),
        "bundle" => bundle_command(args),
        "diff" => two_manifest_command(args, diff),
        "compare" => two_manifest_command(args, compare),
        "slice" => slice_command(args),
        "impact" => impact_command(args),
        "evaluate-candidate" => evaluate_candidate_command(args),
        "verify-result" => verify_result_command(args),
        "verify-issuance" => verify_issuance_command(args),
        "evidence-check" => two_path_command(args, evidence_check),
        "syntax-metrics" => {
            let paths: Vec<String> = args.collect();
            syntax_metrics(paths)
        }
        "syntax-tournament" => {
            let Some(path) = args.next() else {
                eprintln!("error: syntax-tournament requires a tournament manifest");
                print_usage();
                return ExitCode::from(2);
            };
            if args.next().is_some() {
                eprintln!("error: unexpected additional arguments");
                return ExitCode::from(2);
            }
            syntax_tournament(&path)
        }
        "--help" | "-h" | "help" => {
            print_usage();
            ExitCode::SUCCESS
        }
        "--version" | "-V" => {
            println!("mncs {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("error: unknown command {other:?}");
            print_usage();
            ExitCode::from(2)
        }
    }
}

fn validate(path: &str) -> ExitCode {
    let program = match load_program(path) {
        Ok(program) => program,
        Err(code) => return code,
    };

    let report = program.validate();
    if !print_json(&report) {
        return ExitCode::from(2);
    }

    if report.valid {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[derive(Debug, Serialize)]
struct TestInventoryCommandReport {
    schema_version: &'static str,
    valid: bool,
    source: String,
    inventory: Option<mncs_compiler::TestInventory>,
    diagnostics: Vec<mncs_syntax::SourceDiagnostic>,
}

#[derive(Debug, Serialize)]
struct ImpactCommandReport {
    #[serde(flatten)]
    impact: mncs_model::SemanticImpact,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_subject: Option<SourceSubjectProjection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_test_inventory: Option<SourceTestInventoryProjection>,
}

#[derive(Debug, Serialize)]
struct SourceSubjectProjection {
    source_artifact_identity: String,
    module: String,
    source_profile: String,
    subject_identity: String,
    subject_fingerprint: String,
}

#[derive(Debug, Serialize)]
struct SourceTestInventoryProjection {
    schema_version: &'static str,
    valid: bool,
    inventory: mncs_compiler::TestInventory,
}

#[derive(Debug, Serialize)]
struct DeclarationInventoryCommandReport {
    schema_version: &'static str,
    valid: bool,
    source: String,
    inventory: Option<mncs_compiler::DeclarationInventory>,
    diagnostics: Vec<mncs_syntax::SourceDiagnostic>,
}

/// Emit the compiler's generic language/toolchain facts.  The data comes
/// from the compiler and syntax registries; no source tree scan is involved.
fn language_inventory_command<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    if args.into_iter().next().is_some() {
        eprintln!("error: language-inventory does not accept arguments");
        return ExitCode::from(2);
    }
    if print_json(&language_inventory()) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    }
}

/// Emit a generic module declaration/callable inventory.  Test declarations
/// are represented as ordinary typed callables with an additional stable test
/// case identity; no provider dispatch policy is embedded here.
fn declaration_inventory_command<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    let Some(source_path) = args.next() else {
        eprintln!("error: declaration-inventory requires an MNCS source path");
        print_usage();
        return ExitCode::from(2);
    };
    let syntax_only = match args.next().as_deref() {
        None => false,
        Some("--syntax-only") => true,
        Some(_) => {
            eprintln!(
                "error: declaration-inventory accepts only --syntax-only after the source path"
            );
            return ExitCode::from(2);
        }
    };
    let source = match read_source(&source_path) {
        Ok(source) => source,
        Err(code) => return code,
    };
    let envelope =
        SourceEnvelope::inline(SourceArtifactKind::Program, "declaration-inventory", source);
    if syntax_only {
        let parsed = mncs_syntax::parse(&envelope);
        let valid = parsed.ast.is_some()
            && parsed
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.severity != mncs_syntax::DiagnosticSeverity::Error);
        let report = DeclarationInventoryCommandReport {
            schema_version: mncs_compiler::DECLARATION_INVENTORY_SCHEMA_VERSION,
            valid,
            source: source_path,
            inventory: parsed
                .ast
                .as_ref()
                .and_then(|ast| declaration_inventory_from_ast(&envelope, ast)),
            diagnostics: parsed.diagnostics,
        };
        if !print_json(&report) {
            return ExitCode::from(2);
        }
        return if valid {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    let resolver = FileModuleResolver::with_libraries(&source_path);
    let front_end = ReferenceCompiler::default().front_end_with_resolver(envelope, &resolver);
    let valid = front_end.is_valid();
    let report = DeclarationInventoryCommandReport {
        schema_version: mncs_compiler::DECLARATION_INVENTORY_SCHEMA_VERSION,
        valid,
        source: source_path,
        inventory: declaration_inventory(&front_end),
        diagnostics: front_end.diagnostics,
    };
    if !print_json(&report) {
        ExitCode::from(2)
    } else if valid {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Emit the compiler-owned structural inventory of first-class source tests.
/// The command deliberately exposes the front end's diagnostics alongside an
/// absent inventory, so a runner cannot silently treat an invalid source as a
/// project with zero tests.
fn test_inventory_command<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    let Some(source_path) = args.next() else {
        eprintln!("error: test-inventory requires an MNCS source path");
        print_usage();
        return ExitCode::from(2);
    };
    if args.next().is_some() {
        eprintln!("error: unexpected test-inventory arguments");
        return ExitCode::from(2);
    }
    let source = match read_source(&source_path) {
        Ok(source) => source,
        Err(code) => return code,
    };
    // The path is transport/provenance metadata in the command response.  It
    // must not become part of the semantic inventory identity: the same
    // repository-owned check has to remain reusable when its checkout moves
    // to another bounded worktree or CI directory.
    let envelope = SourceEnvelope::inline(SourceArtifactKind::Program, "test-inventory", source);
    let resolver = FileModuleResolver::with_libraries(&source_path);
    let front_end = ReferenceCompiler::default().front_end_with_resolver(envelope, &resolver);
    let valid = front_end.is_valid();
    let report = TestInventoryCommandReport {
        schema_version: mncs_compiler::TEST_INVENTORY_SCHEMA_VERSION,
        valid,
        source: source_path,
        inventory: front_end.test_inventory,
        diagnostics: front_end.diagnostics,
    };
    if !print_json(&report) {
        ExitCode::from(2)
    } else if valid {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Options for the compiler-owned native test entrypoint.
///
/// This command is intentionally part of the MNCS toolchain rather than a
/// second application runner.  The toolchain owns source loading, compiler
/// admission, and the platform-facing result projection; test meaning stays
/// in the imported `mncs.test.*` modules and is executed through one retained
/// `mncs-embed` session.  There is no subprocess fallback here.
#[derive(Debug, Default)]
struct NativeTestOptions {
    source_path: Option<String>,
    libraries: Vec<PathBuf>,
    filters: Vec<String>,
    test_identities: Vec<String>,
    verification_plan: Option<PathBuf>,
    step_budget: u64,
    format: String,
    result_path: Option<PathBuf>,
    check_result_path: Option<PathBuf>,
    artifacts_path: Option<PathBuf>,
    allow_unsupported: bool,
    elaboration_cache_dir: Option<PathBuf>,
    elaboration_cache_enabled: bool,
}

/// Generic typed MNCS application invocation.  The CLI owns only source
/// admission, artifact execution, and the external typed-JSON boundary; the
/// called module owns application semantics.
#[derive(Debug, Default)]
struct NativeCallOptions {
    source_path: Option<String>,
    libraries: Vec<PathBuf>,
    module: Option<String>,
    function: Option<String>,
    arguments: Option<String>,
    step_budget: u64,
    result_path: Option<PathBuf>,
    expected_interface_identity: Option<String>,
    /// Explicit process capability grants (`capability=executable`). The
    /// generic launcher carries authority; it does not infer it from source.
    process_grants: Vec<(String, String)>,
    /// Explicit structured-value digest capabilities. No payload is supplied
    /// because the typed operand is canonicalized by the runtime.
    structured_grants: Vec<String>,
    /// Explicit filesystem-root capabilities for the generic source-level
    /// fs_* effects. The called application chooses the operation; the
    /// launcher only transports the operator-granted root.
    fs_grants: Vec<(String, String)>,
    cache_dir: Option<PathBuf>,
    cache_enabled: bool,
}

fn call_command<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let mut options = NativeCallOptions {
        step_budget: 200_000,
        cache_enabled: true,
        ..NativeCallOptions::default()
    };
    let mut args = args.into_iter();
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--cache-dir" => match args.next() {
                Some(value) if !value.is_empty() => options.cache_dir = Some(PathBuf::from(value)),
                _ => return native_call_usage("--cache-dir requires a non-empty path"),
            },
            "--no-cache" => options.cache_enabled = false,
            "--source" => options.source_path = args.next(),
            "--library" => match args.next() {
                Some(value) if !value.is_empty() => options.libraries.push(PathBuf::from(value)),
                _ => return native_call_usage("--library requires a path"),
            },
            "--module" => options.module = args.next(),
            "--function" => options.function = args.next(),
            "--args" => match args.next() {
                Some(path) => match read_source(&path) {
                    Ok(value) => options.arguments = Some(value),
                    Err(code) => return code,
                },
                None => return native_call_usage("--args requires a JSON file"),
            },
            "--args-json" => options.arguments = args.next(),
            "--step-budget" => match args.next().and_then(|value| value.parse::<u64>().ok()) {
                Some(value) if value > 0 => options.step_budget = value,
                _ => return native_call_usage("--step-budget requires a positive integer"),
            },
            "--result" => options.result_path = args.next().map(PathBuf::from),
            "--interface-identity" => options.expected_interface_identity = args.next(),
            "--grant-process" => {
                let Some(grant) = args.next() else {
                    return native_call_usage("--grant-process requires capability=executable");
                };
                match grant.split_once('=') {
                    Some((capability, executable))
                        if !capability.is_empty() && !executable.is_empty() =>
                    {
                        options
                            .process_grants
                            .push((capability.to_owned(), executable.to_owned()));
                    }
                    _ => {
                        return native_call_usage("--grant-process requires capability=executable")
                    }
                }
            }
            "--grant-structured" => {
                let Some(capability) = args.next() else {
                    return native_call_usage("--grant-structured requires a capability");
                };
                if capability.is_empty() || capability.contains('=') {
                    return native_call_usage("--grant-structured requires a capability");
                }
                options.structured_grants.push(capability);
            }
            "--grant-fs" => {
                let Some(grant) = args.next() else {
                    return native_call_usage("--grant-fs requires capability=root-path");
                };
                match grant.split_once('=') {
                    Some((capability, path)) if !capability.is_empty() && !path.is_empty() => {
                        options
                            .fs_grants
                            .push((capability.to_owned(), path.to_owned()));
                    }
                    _ => return native_call_usage("--grant-fs requires capability=root-path"),
                }
            }
            value if value.starts_with('-') => {
                return native_call_usage(&format!("unknown option {value:?}"))
            }
            value => {
                if options.source_path.replace(value.to_owned()).is_some() {
                    return native_call_usage("source path was supplied more than once");
                }
            }
        }
    }
    let Some(source_path) = options.source_path.clone() else {
        return native_call_usage("a source path is required");
    };
    let Some(module) = options.module.clone() else {
        return native_call_usage("--module is required");
    };
    let Some(function) = options.function.clone() else {
        return native_call_usage("--function is required");
    };
    let Some(arguments) = options.arguments.clone() else {
        return native_call_usage("--args or --args-json is required");
    };
    run_native_call(&source_path, &module, &function, &arguments, &options)
}

const NATIVE_APPLICATION_DESCRIPTOR_SCHEMA_VERSION: &str = "mncs.native-application/1";
const APPLICATION_CONTEXT_MAX_ARGV: usize = PROCESS_LAUNCH_VECTOR_CAPACITY;
const APPLICATION_CONTEXT_MAX_ENVIRONMENT: usize = PROCESS_LAUNCH_VECTOR_CAPACITY;
const APPLICATION_CONTEXT_MAX_ENVIRONMENT_VALUE_BYTES: usize = 4096;
const APPLICATION_CONTEXT_MAX_ENVIRONMENT_BYTES: usize = MAX_ENVIRONMENT_BYTES;
const APPLICATION_CONTEXT_MAX_STDIN: usize = 1024;
const APPLICATION_CONTEXT_MAX_CWD: usize = 1024;
const APPLICATION_IDENTITY_HASH_STEP_BUDGET: u64 = 500_000;
const APPLICATION_IDENTITY_HASH_PROFILE: &str = "0.14";

fn validate_application_environment_limits(
    environment: &[(Vec<u8>, Vec<u8>)],
) -> Result<(), String> {
    if environment.len() > APPLICATION_CONTEXT_MAX_ENVIRONMENT {
        return Err(format!(
            "environment exceeds the {}-entry bound",
            APPLICATION_CONTEXT_MAX_ENVIRONMENT
        ));
    }
    let environment_bytes = environment
        .iter()
        .map(|(key, value)| key.len().saturating_add(value.len()))
        .fold(0usize, usize::saturating_add);
    if environment_bytes > APPLICATION_CONTEXT_MAX_ENVIRONMENT_BYTES {
        return Err("environment exceeds its 65536-byte aggregate bound".to_owned());
    }
    if environment.iter().any(|(key, value)| {
        key.is_empty()
            || key.len() > 64
            || value.len() > APPLICATION_CONTEXT_MAX_ENVIRONMENT_VALUE_BYTES
            || key.contains(&b'=')
    }) {
        return Err("environment entry exceeds its bounded key/value contract".to_owned());
    }
    Ok(())
}

/// Repository-owned declaration consumed by the one generic application
/// launcher.  It names an MNCS entrypoint and its dependency roots; it does
/// not encode application policy or add a Rust subcommand.
#[derive(Debug, Clone, Deserialize)]
struct NativeApplicationDescriptor {
    schema_version: String,
    application_identity: String,
    source: String,
    module: String,
    entry_function: String,
    profile: String,
    #[serde(default)]
    interface_identity: Option<String>,
    #[serde(default)]
    libraries: Vec<String>,
    /// Environment is opt-in and allow-listed.  A host process often has
    /// more variables than the bounded application record admits; silently
    /// truncating it would make the context unauthentic.
    #[serde(default)]
    environment_keys: Vec<String>,
    #[serde(default)]
    required_capabilities: Vec<String>,
}

#[derive(Debug, Default)]
struct NativeApplicationOptions {
    launcher: Option<launcher::Launcher>,
    descriptor_path: Option<PathBuf>,
    application_arguments: Vec<String>,
    libraries: Vec<PathBuf>,
    read_grants: Vec<(String, String)>,
    page_grants: Vec<(String, String)>,
    digest_grants: Vec<(String, String)>,
    time_grants: Vec<String>,
    process_grants: Vec<(String, String)>,
    structured_grants: Vec<String>,
    fs_grants: Vec<(String, String)>,
    provider_grants: Vec<(String, String)>,
    admitted_providers: Vec<PathBuf>,
    step_budget: u64,
    interface_identity: Option<String>,
    cache_dir: Option<PathBuf>,
    workspace_cache: Option<PathBuf>,
    cache_enabled: bool,
}

/// Executable data binds a structured-only application to positional paths.
/// No caller argument is reinterpreted as a compiler option or capability.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StructuredEntry {
    schema_version: String,
    descriptor: PathBuf,
    arguments: Vec<String>,
    structured_grants: Vec<String>,
    step_budget: u64,
    request_byte_limit: Option<u64>,
}

fn run_structured_command(args: impl IntoIterator<Item = String>) -> ExitCode {
    use std::io::Read;
    let mut args = args.into_iter();
    let Some(entry) = args.next() else {
        return native_application_usage("missing structured entry");
    };
    let mut bytes = Vec::new();
    if let Err(error) =
        fs::File::open(&entry).and_then(|file| file.take(65537).read_to_end(&mut bytes))
    {
        eprintln!("error: cannot read structured entry {entry:?}: {error}");
        return ExitCode::from(2);
    }
    let data = if bytes.starts_with(b"#!") {
        bytes.splitn(2, |c| *c == b'\n').nth(1).unwrap_or_default()
    } else {
        &bytes
    };
    let Ok(spec) = serde_json::from_slice::<StructuredEntry>(data) else {
        eprintln!("error: invalid structured entry {entry:?}");
        return ExitCode::from(2);
    };
    if bytes.len() > 65536
        || spec.schema_version != "mncs.structured-entry/1"
        || spec.descriptor.is_absolute()
        || spec.descriptor.as_os_str().is_empty()
        || spec.arguments.is_empty()
        || spec.arguments.len() > 256
        || spec.structured_grants.is_empty()
        || spec.step_budget == 0
    {
        eprintln!("error: unsupported structured entry {entry:?}");
        return ExitCode::from(2);
    }
    let paths: Vec<_> = args.collect();
    if paths.len() != spec.arguments.len() {
        eprintln!("usage: {entry} {}", spec.arguments.join(" "));
        return ExitCode::from(2);
    }
    let mut distinct = std::collections::BTreeSet::new();
    for path in &paths {
        let normalized = Path::new(path)
            .components()
            .filter(|part| *part != std::path::Component::CurDir)
            .collect::<Vec<_>>();
        if normalized.is_empty() || !distinct.insert(normalized) {
            eprintln!("error: artifact paths must be distinct");
            return ExitCode::from(2);
        }
        if path.is_empty() || path.contains("..") || Path::new(path).is_absolute() {
            eprintln!("error: artifact paths must be relative without '..': {path}");
            return ExitCode::from(2);
        }
        // Check every existing component before the application starts.
        // The runtime checks paths again when opening the artifacts.
        for component in Path::new(path)
            .ancestors()
            .filter(|p| !p.as_os_str().is_empty())
        {
            if fs::symlink_metadata(component).is_ok_and(|m| m.file_type().is_symlink()) {
                eprintln!("error: symbolic link in artifact path: {path}");
                return ExitCode::from(3);
            }
        }
    }
    if let Some(limit) = spec.request_byte_limit {
        if !fs::symlink_metadata(&paths[0]).is_ok_and(|file| file.is_file() && file.len() <= limit)
        {
            eprintln!("error: expected a regular request file within {limit} bytes");
            return ExitCode::from(3);
        }
    }
    let descriptor = Path::new(&entry)
        .parent()
        .unwrap_or(Path::new("."))
        .join(spec.descriptor);
    if !descriptor.is_file() {
        eprintln!("error: application descriptor is unavailable: {descriptor:?}");
        return ExitCode::from(3);
    }
    run_native_application(&NativeApplicationOptions {
        descriptor_path: Some(descriptor),
        application_arguments: paths,
        structured_grants: spec.structured_grants,
        step_budget: spec.step_budget,
        cache_enabled: true,
        ..NativeApplicationOptions::default()
    })
}

/// New canonical form: `mncs run-app DESCRIPTOR [launcher options] [-- app
/// argv...]`.  The old source/module/function spelling is intentionally kept
/// as a compatibility oracle so existing adapters do not silently change
/// behavior while repositories migrate to descriptors.
fn run_app_command<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let arguments = args.into_iter().collect::<Vec<_>>();
    let Some(first) = arguments.first() else {
        return native_application_usage("a descriptor path is required");
    };
    if first.ends_with(".mncs") {
        return call_command(arguments);
    }
    let mut options = NativeApplicationOptions {
        descriptor_path: Some(PathBuf::from(first)),
        step_budget: 200_000,
        cache_enabled: true,
        ..NativeApplicationOptions::default()
    };
    let mut index = 1;
    let mut pass_through = false;
    while index < arguments.len() {
        let argument = &arguments[index];
        if pass_through {
            options.application_arguments.push(argument.clone());
            index += 1;
            continue;
        }
        if argument == "--" {
            pass_through = true;
            index += 1;
            continue;
        }
        let next = |index: &mut usize, label: &str| -> Result<String, ExitCode> {
            *index += 1;
            arguments.get(*index).cloned().ok_or_else(|| {
                eprintln!("error: {label} requires a value");
                ExitCode::from(2)
            })
        };
        match argument.as_str() {
            "--workspace-cache" => match next(&mut index, "--workspace-cache") {
                Ok(value) if !value.is_empty() => {
                    options.workspace_cache = Some(PathBuf::from(value))
                }
                Ok(_) => {
                    return native_application_usage("--workspace-cache requires a checkout root")
                }
                Err(code) => return code,
            },
            "--cache-dir" => match next(&mut index, "--cache-dir") {
                Ok(value) if !value.is_empty() => options.cache_dir = Some(PathBuf::from(value)),
                Ok(_) => return native_application_usage("--cache-dir requires a non-empty path"),
                Err(code) => return code,
            },
            "--no-cache" => options.cache_enabled = false,
            "--library" => match next(&mut index, "--library") {
                Ok(value) if !value.is_empty() => options.libraries.push(PathBuf::from(value)),
                Ok(_) => return native_application_usage("--library requires a non-empty path"),
                Err(code) => return code,
            },
            "--grant-read" | "--grant-read-page" | "--grant-sha256" => {
                let value = match next(&mut index, argument) {
                    Ok(value) => value,
                    Err(code) => return code,
                };
                match value.split_once('=') {
                    Some((capability, path)) if !capability.is_empty() && !path.is_empty() => {
                        let grants = if argument == "--grant-sha256" {
                            &mut options.digest_grants
                        } else if argument == "--grant-read-page" {
                            &mut options.page_grants
                        } else {
                            &mut options.read_grants
                        };
                        grants.push((capability.to_owned(), path.to_owned()));
                    }
                    _ => return native_application_usage("read grant requires capability=path"),
                }
            }
            "--grant-time" => {
                let value = match next(&mut index, "--grant-time") {
                    Ok(value) => value,
                    Err(code) => return code,
                };
                if value.is_empty() || value.contains('=') {
                    return native_application_usage("--grant-time requires a capability");
                }
                options.time_grants.push(value);
            }
            "--grant-process" => {
                let value = match next(&mut index, "--grant-process") {
                    Ok(value) => value,
                    Err(code) => return code,
                };
                match value.split_once('=') {
                    Some((capability, executable))
                        if !capability.is_empty() && !executable.is_empty() =>
                    {
                        options
                            .process_grants
                            .push((capability.to_owned(), executable.to_owned()));
                    }
                    _ => {
                        return native_application_usage(
                            "--grant-process requires capability=executable",
                        )
                    }
                }
            }
            "--grant-structured" => {
                let value = match next(&mut index, "--grant-structured") {
                    Ok(value) => value,
                    Err(code) => return code,
                };
                if value.is_empty() || value.contains('=') {
                    return native_application_usage("--grant-structured requires a capability");
                }
                options.structured_grants.push(value);
            }
            "--grant-fs" => {
                let value = match next(&mut index, "--grant-fs") {
                    Ok(value) => value,
                    Err(code) => return code,
                };
                match value.split_once('=') {
                    Some((capability, path)) if !capability.is_empty() && !path.is_empty() => {
                        options
                            .fs_grants
                            .push((capability.to_owned(), path.to_owned()));
                    }
                    _ => {
                        return native_application_usage("--grant-fs requires capability=root-path")
                    }
                }
            }
            "--grant-provider" => {
                let value = match next(&mut index, "--grant-provider") {
                    Ok(value) => value,
                    Err(code) => return code,
                };
                match value.split_once('=') {
                    Some((capability, locator))
                        if !capability.is_empty() && !locator.is_empty() =>
                    {
                        options
                            .provider_grants
                            .push((capability.to_owned(), locator.to_owned()));
                    }
                    _ => {
                        return native_application_usage(
                            "--grant-provider requires capability=locator",
                        )
                    }
                }
            }
            "--admit-provider" => {
                let value = match next(&mut index, "--admit-provider") {
                    Ok(value) if !value.is_empty() => value,
                    Ok(_) => {
                        return native_application_usage(
                            "--admit-provider requires a descriptor path",
                        )
                    }
                    Err(code) => return code,
                };
                options.admitted_providers.push(PathBuf::from(value));
            }
            "--step-budget" => {
                let value = match next(&mut index, "--step-budget") {
                    Ok(value) => value,
                    Err(code) => return code,
                };
                match value.parse::<u64>() {
                    Ok(value) if value > 0 => options.step_budget = value,
                    _ => {
                        return native_application_usage(
                            "--step-budget requires a positive integer",
                        )
                    }
                }
            }
            "--interface-identity" => {
                options.interface_identity = match next(&mut index, "--interface-identity") {
                    Ok(value) if !value.is_empty() => Some(value),
                    Ok(_) => {
                        return native_application_usage("--interface-identity requires a value")
                    }
                    Err(code) => return code,
                };
            }
            value if value.starts_with('-') => {
                return native_application_usage(&format!(
                    "unknown launcher option {value:?}; pass application options after `--`"
                ));
            }
            value => options.application_arguments.push(value.to_owned()),
        }
        index += 1;
    }
    run_native_application(&options)
}

fn native_application_usage(message: &str) -> ExitCode {
    eprintln!("error: {message}");
    eprintln!(
        "usage: mncs run-app DESCRIPTOR [--cache-dir PATH|--workspace-cache ROOT|--no-cache] [--library ROOT ...] [--grant-read capability=path] [--grant-read-page capability=path] [--grant-sha256 capability=path|-] [--grant-time capability] [--admit-provider DESCRIPTOR --grant-provider capability=locator ...] [--grant-process capability=executable] [--grant-structured capability] [--grant-fs capability=root-path] [--step-budget N] [--interface-identity ID] [-- APP_ARG ...]"
    );
    ExitCode::from(2)
}

fn read_native_application_descriptor(
    path: &Path,
) -> Result<NativeApplicationDescriptor, ExitCode> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!("error: unable to read native application descriptor {path:?}: {error}");
            return Err(ExitCode::from(2));
        }
    };
    if bytes.len() > 64 * 1024 {
        eprintln!("error: native application descriptor exceeds the 65536-byte bound");
        return Err(ExitCode::from(2));
    }
    let descriptor: NativeApplicationDescriptor = match serde_json::from_slice(&bytes) {
        Ok(descriptor) => descriptor,
        Err(error) => {
            eprintln!("error: native application descriptor is invalid JSON: {error}");
            return Err(ExitCode::from(2));
        }
    };
    if descriptor.schema_version != NATIVE_APPLICATION_DESCRIPTOR_SCHEMA_VERSION {
        eprintln!(
            "error: unsupported native application descriptor schema {:?}",
            descriptor.schema_version
        );
        return Err(ExitCode::from(2));
    }
    if descriptor.application_identity.is_empty()
        || descriptor.application_identity.len() > 1024
        || descriptor.source.is_empty()
        || descriptor.module.is_empty()
        || descriptor.entry_function.is_empty()
        || descriptor.profile.is_empty()
    {
        eprintln!(
            "error: native application descriptor has an empty or oversized identity/entry field"
        );
        return Err(ExitCode::from(2));
    }
    let mut seen = BTreeSet::new();
    if descriptor
        .required_capabilities
        .iter()
        .any(|capability| capability.is_empty() || !seen.insert(capability))
    {
        eprintln!("error: native application descriptor has duplicate or empty capabilities");
        return Err(ExitCode::from(2));
    }
    let mut environment_keys = BTreeSet::new();
    if descriptor.environment_keys.iter().any(|key| {
        key.is_empty() || key.len() > 64 || key.contains('=') || !environment_keys.insert(key)
    }) {
        eprintln!("error: native application descriptor has invalid or duplicate environment keys");
        return Err(ExitCode::from(2));
    }
    Ok(descriptor)
}

fn descriptor_relative(base: &Path, path: &str) -> PathBuf {
    let path = PathBuf::from(path);
    if path.is_absolute() {
        path
    } else {
        base.join(path)
    }
}

fn read_provider_descriptor(path: &Path) -> Result<ProviderDescriptor, String> {
    let bytes = fs::read(path)
        .map_err(|error| format!("unable to read provider descriptor {path:?}: {error}"))?;
    if bytes.len() > 64 * 1024 {
        return Err("provider descriptor exceeds the 65536-byte bound".to_owned());
    }
    let descriptor: ProviderDescriptor = serde_json::from_slice(&bytes)
        .map_err(|error| format!("provider descriptor is invalid JSON: {error}"))?;
    descriptor.validate().map_err(|error| error.to_string())?;
    Ok(descriptor)
}

fn provider_identity_from_output(
    session: &EmbedSession,
    descriptor: &ProviderDescriptor,
    function: &str,
    label: &str,
) -> Result<String, String> {
    let mut options = EmbedCallOptions::budgeted(16_384);
    options.expected_interface_identity = Some(descriptor.interface_identity.clone());
    let output = session.call(&descriptor.module, function, Vec::new(), &options);
    if output.status != "returned" {
        return Err(format!(
            "provider {label} identity entrypoint returned {}: {}",
            output.status,
            output
                .failure_reason
                .unwrap_or_else(|| "no failure detail".to_owned())
        ));
    }
    let Some(ExecutionValue::Sequence { values }) = output.returned.first() else {
        return Err(format!(
            "provider {label} identity entrypoint returned no byte view"
        ));
    };
    if values.len() != 32 {
        return Err(format!(
            "provider {label} identity entrypoint returned {} bytes, expected 32",
            values.len()
        ));
    }
    let bytes = values
        .iter()
        .map(|value| match value {
            ExecutionValue::Byte { value } => u8::try_from(*value)
                .map_err(|_| format!("provider {label} identity contains a non-byte")),
            _ => Err(format!("provider {label} identity contains a non-byte")),
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(mncs_embed::encode_identity(&bytes))
}

fn admit_provider_descriptors(
    options: &NativeApplicationOptions,
    cache: Option<&CompiledArtifactCache>,
    grant_identity: &str,
) -> Result<ProviderRegistry, String> {
    let mut registry = ProviderRegistry::new();
    for descriptor_path in &options.admitted_providers {
        let descriptor = read_provider_descriptor(descriptor_path)?;
        let descriptor_dir = descriptor_path.parent().unwrap_or_else(|| Path::new("."));
        let source_path = descriptor_relative(descriptor_dir, &descriptor.source);
        let source_bytes = fs::read(&source_path).map_err(|error| {
            format!("unable to read admitted provider source {source_path:?}: {error}")
        })?;
        let source = String::from_utf8(source_bytes.clone())
            .map_err(|_| format!("admitted provider source {source_path:?} is not UTF-8"))?;
        let declared_header = source.lines().find(|line| {
            let trimmed = line.trim_start();
            !trimmed.is_empty() && !trimmed.starts_with("//") && !trimmed.starts_with("/*")
        });
        if !declared_header.is_some_and(|line| {
            line.trim_start()
                .starts_with(&format!("mncs {}", descriptor.profile))
        }) {
            return Err(format!(
                "provider {} source profile does not match its descriptor",
                descriptor.provider_identity
            ));
        }
        let mut libraries = options.libraries.clone();
        libraries.extend(
            descriptor
                .libraries
                .iter()
                .map(|path| descriptor_relative(descriptor_dir, path)),
        );
        let source_path_text = source_path.to_string_lossy().into_owned();
        let session = open_native_session(
            &source_path_text,
            &libraries,
            &descriptor.profile,
            Some(&descriptor.interface_identity),
            cache,
            grant_identity,
        )?;
        let actual_interface = session
            .interface_identity()
            .ok_or_else(|| "admitted provider artifact has no interface identity".to_owned())?;
        if actual_interface != descriptor.interface_identity {
            return Err(format!(
                "provider interface identity mismatch: descriptor {}, artifact {}",
                descriptor.interface_identity, actual_interface
            ));
        }
        let actual_source = mncs_model::sha256_hex(&source_bytes);
        if actual_source != descriptor.source_identity {
            return Err(format!(
                "provider source identity mismatch: descriptor {}, admitted source {}",
                descriptor.source_identity, actual_source
            ));
        }
        for (key, label) in [
            ("provider", "provider"),
            ("interface", "interface"),
            ("revision", "revision"),
            ("inventory", "inventory"),
        ] {
            let function = descriptor
                .identity_entrypoints
                .get(key)
                .expect("descriptor validation checked identity entrypoint");
            let actual = provider_identity_from_output(&session, &descriptor, function, label)?;
            let expected = match key {
                "provider" => &descriptor.provider_identity,
                "interface" => &descriptor.interface_identity,
                "revision" => &descriptor.revision_identity,
                "inventory" => &descriptor.inventory_identity,
                _ => unreachable!(),
            };
            if &actual != expected {
                return Err(format!(
                    "provider {label} identity mismatch: descriptor {expected}, admitted {actual}"
                ));
            }
        }
        let grants = descriptor
            .required_capabilities
            .iter()
            .map(|capability| {
                let Some((_, locator)) = options
                    .provider_grants
                    .iter()
                    .find(|(candidate, _)| candidate == capability)
                else {
                    return Err(format!(
                        "provider {} requires explicit --grant-provider {}=...",
                        descriptor.provider_identity, capability
                    ));
                };
                Ok(EmbedGrant {
                    capability: capability.clone(),
                    locator: locator.clone(),
                    bytes: Vec::new(),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let facts = ProviderFacts {
            descriptor_identity: descriptor.descriptor_identity.clone(),
            provider_identity: descriptor.provider_identity.clone(),
            interface_identity: descriptor.interface_identity.clone(),
            source_identity: descriptor.source_identity.clone(),
            revision_identity: descriptor.revision_identity.clone(),
            inventory_identity: descriptor.inventory_identity.clone(),
            artifact_identity: session.artifact_identity().to_owned(),
            artifact_sha256: session.digest().to_owned(),
        };
        let admitted = AdmittedProvider::new(
            session,
            facts,
            descriptor.module,
            descriptor.entry_function,
            grants,
        )
        .map_err(|error| error.to_string())?;
        registry
            .admit(admitted)
            .map_err(|error| error.to_string())?;
    }
    Ok(registry)
}

fn resolve_application_identity_hash_library(
    libraries: &[PathBuf],
    build_time_library: &Path,
) -> io::Result<(PathBuf, PathBuf)> {
    for library in libraries
        .iter()
        .map(PathBuf::as_path)
        .chain(std::iter::once(build_time_library))
    {
        let source = library.join("std/sha256.mncs");
        if source.is_file() {
            return Ok((fs::canonicalize(library)?, fs::canonicalize(source)?));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "std/sha256.mncs was not found in selected runtime or build-time libraries",
    ))
}

fn run_native_application(options: &NativeApplicationOptions) -> ExitCode {
    let application_started = Instant::now();
    let descriptor_path = options
        .descriptor_path
        .as_deref()
        .expect("run-app always carries a descriptor path");
    let descriptor = match read_native_application_descriptor(descriptor_path) {
        Ok(descriptor) => descriptor,
        Err(code) => return code,
    };
    let granted_capabilities = options
        .read_grants
        .iter()
        .chain(&options.page_grants)
        .chain(&options.digest_grants)
        .map(|(capability, _)| capability.as_str())
        .chain(options.time_grants.iter().map(String::as_str))
        .chain(
            options
                .process_grants
                .iter()
                .map(|(capability, _)| capability.as_str()),
        )
        .chain(options.structured_grants.iter().map(String::as_str))
        .chain(
            options
                .fs_grants
                .iter()
                .map(|(capability, _)| capability.as_str()),
        )
        .collect::<BTreeSet<_>>();
    let missing_capabilities = descriptor
        .required_capabilities
        .iter()
        .filter(|capability| {
            !granted_capabilities.contains(capability.as_str())
                && !(capability.as_str() == "provider_admission"
                    && !options.admitted_providers.is_empty())
        })
        .cloned()
        .collect::<Vec<_>>();
    if !missing_capabilities.is_empty() {
        eprintln!(
            "error: native application is missing explicit grants for: {}",
            missing_capabilities.join(", ")
        );
        return ExitCode::from(2);
    }
    let mut host_read_grants = match load_host_grants(&options.read_grants) {
        Ok(grants) => grants,
        Err(code) => return code,
    };
    match load_bounded_grants(&options.page_grants, mncs_model::HOST_READ_PAGE_BYTES) {
        Ok(pages) => host_read_grants.extend(pages),
        Err(code) => return code,
    }
    if !options.digest_grants.is_empty() {
        match digest_grants::load(options, &mut io::stdin().lock()) {
            Ok(grants) => host_read_grants.extend(grants),
            Err(error) => {
                eprintln!("error: SHA-256 grant refused: {error}");
                return ExitCode::from(2);
            }
        }
    }
    let descriptor_dir = descriptor_path.parent().unwrap_or_else(|| Path::new("."));
    let source_path = descriptor_relative(descriptor_dir, &descriptor.source);
    let source_path_text = source_path.to_string_lossy().into_owned();
    let source = match read_source(&source_path_text) {
        Ok(source) => source,
        Err(code) => return code,
    };
    let declared_header = source.lines().find(|line| {
        let trimmed = line.trim_start();
        !trimmed.is_empty() && !trimmed.starts_with("//") && !trimmed.starts_with("/*")
    });
    if !declared_header.is_some_and(|line| {
        line.trim_start()
            .starts_with(&format!("mncs {}", descriptor.profile))
    }) {
        eprintln!("error: native application source profile does not match descriptor");
        return ExitCode::from(2);
    }
    let mut libraries = options.libraries.clone();
    libraries.extend(
        descriptor
            .libraries
            .iter()
            .map(|path| descriptor_relative(descriptor_dir, path)),
    );
    let cache = native_application_cache(options, descriptor_dir);
    let grant_identity = native_grant_identity(options);
    let expected_interface = options
        .interface_identity
        .clone()
        .or(descriptor.interface_identity.clone());
    let session = match open_native_session(
        &source_path_text,
        &libraries,
        &descriptor.profile,
        expected_interface.as_deref(),
        cache.as_ref(),
        &grant_identity,
    ) {
        Ok(session) => session,
        Err(error) => {
            eprintln!("error: native application could not be admitted: {error}");
            return ExitCode::from(4);
        }
    };
    let provider_registry =
        match admit_provider_descriptors(options, cache.as_ref(), &grant_identity) {
            Ok(registry) => registry,
            Err(error) => {
                eprintln!("error: provider admission failed: {error}");
                return ExitCode::from(4);
            }
        };
    let build_time_library = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../library");
    let (standard_library, identity_hash_source) = match resolve_application_identity_hash_library(
        &libraries,
        &build_time_library,
    ) {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("error: native SHA-256 standard library source is unavailable in the selected runtime or build-time libraries: {error}");
            return ExitCode::from(4);
        }
    };
    let identity_hash_source = identity_hash_source.to_string_lossy().into_owned();
    let identity_hash_session = match open_native_session(
        &identity_hash_source,
        &[standard_library],
        APPLICATION_IDENTITY_HASH_PROFILE,
        None,
        cache.as_ref(),
        "mncs-application-context-sha256-v1",
    ) {
        Ok(session) => session,
        Err(error) => {
            eprintln!("error: native application identity hasher could not be admitted: {error}");
            return ExitCode::from(4);
        }
    };
    let context = match application_context_host_value(
        &descriptor.application_identity,
        &options.application_arguments,
        &descriptor.environment_keys,
        options.launcher.is_none(),
        &identity_hash_session,
    ) {
        Ok(context) => context,
        Err(error) => {
            eprintln!("error: native application boundary rejected: {error}");
            return ExitCode::from(2);
        }
    };
    let args_json = match serde_json::to_string(&vec![context]) {
        Ok(json) => json,
        Err(error) => {
            eprintln!("error: native application context serialization failed: {error}");
            return ExitCode::from(3);
        }
    };
    let mut call_options = EmbedCallOptions::budgeted(options.step_budget);
    call_options.expected_interface_identity = expected_interface;
    call_options
        .grants
        .extend(host_read_grants.into_iter().map(|grant| EmbedGrant {
            capability: grant.capability,
            locator: grant.locator,
            bytes: grant.bytes,
        }));
    call_options
        .grants
        .extend(options.time_grants.iter().map(|capability| EmbedGrant {
            capability: capability.clone(),
            locator: "host-clock".to_owned(),
            bytes: Vec::new(),
        }));
    call_options.grants.extend(
        options
            .process_grants
            .iter()
            .map(|(capability, executable)| EmbedGrant {
                capability: capability.clone(),
                locator: executable.clone(),
                bytes: Vec::new(),
            }),
    );
    call_options.grants.extend(
        options
            .fs_grants
            .iter()
            .map(|(capability, path)| EmbedGrant::fs_root(capability, path)),
    );
    call_options.grants.extend(
        options
            .structured_grants
            .iter()
            .map(|capability| EmbedGrant {
                capability: capability.clone(),
                // The generic application launcher has the same explicit
                // structured-artifact authority as `mncs call`.  Keep a
                // non-empty provenance locator so structured_read/write can
                // establish the grant instead of rejecting the request.
                // `structured_read` and `structured_write` resolve the
                // application's relative artifact paths beneath the launch
                // working directory.  The launcher has no separate root
                // option, so use that explicit directory as the grant
                // locator instead of an empty or synthetic path.
                locator: ".".to_owned(),
                bytes: Vec::new(),
            }),
    );
    let typed_execution_started = Instant::now();
    let output = match if provider_registry.admitted_count() > 0 {
        session.call_typed_json_with_provider(
            &descriptor.module,
            &descriptor.entry_function,
            &args_json,
            &call_options,
            &provider_registry,
        )
    } else {
        session.call_typed_json(
            &descriptor.module,
            &descriptor.entry_function,
            &args_json,
            &call_options,
        )
    } {
        Ok(output) => output,
        Err(error) => {
            eprintln!("error: native application typed entry call failed: {error}");
            return ExitCode::from(3);
        }
    };
    trace_application_timing("native-app-typed-execution", &typed_execution_started);
    if output.status != "returned" {
        if let Some(reason) = output.failure_reason {
            eprintln!(
                "error: native application returned {}: {reason}",
                output.status
            );
        }
        return ExitCode::from(3);
    }
    let (stdout, stderr, exit_code) = match application_exit_from_output(&output.returned) {
        Ok(exit) => exit,
        Err(error) => {
            eprintln!("error: native application did not return ApplicationExit: {error}");
            return ExitCode::from(3);
        }
    };
    // Dispatch only an explicitly invoked launcher. A regular run-app
    // always publishes stdout as bytes, even if it names a route.
    if let Some(launcher) = &options.launcher {
        if exit_code == 0 {
            if !stderr.is_empty() {
                return native_application_usage("successful launcher returned diagnostics");
            }
            return launcher.dispatch(&stdout);
        }
    }
    let publication_started = Instant::now();
    let mut stdout_handle = io::stdout().lock();
    if let Err(error) = stdout_handle.write_all(&stdout) {
        eprintln!("error: native application stdout publication failed: {error}");
        return ExitCode::from(3);
    }
    let mut stderr_handle = io::stderr().lock();
    if let Err(error) = stderr_handle.write_all(&stderr) {
        eprintln!("error: native application stderr publication failed: {error}");
        return ExitCode::from(3);
    }
    trace_application_timing("native-app-output-publication", &publication_started);
    trace_application_timing("native-app-total", &application_started);
    if (0..=255).contains(&exit_code) {
        ExitCode::from(exit_code as u8)
    } else {
        ExitCode::from(1)
    }
}

fn application_context_host_value(
    application_identity: &str,
    application_arguments: &[String],
    environment_keys: &[String],
    consume_stdin: bool,
    identity_hash_session: &EmbedSession,
) -> Result<HostExecutionValue, String> {
    if application_arguments.len() > APPLICATION_CONTEXT_MAX_ARGV {
        return Err(format!(
            "argv exceeds the {}-argument bound",
            APPLICATION_CONTEXT_MAX_ARGV
        ));
    }
    let argv = application_arguments
        .iter()
        .map(|argument| {
            let bytes = argument.as_bytes();
            if bytes.len() > 1024 {
                Err("argv entry exceeds the 1024-byte bound".to_owned())
            } else {
                Ok(host_byte_view(bytes))
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    let allowlisted = environment_keys.iter().cloned().collect::<BTreeSet<_>>();
    let mut environment = env::vars_os()
        .map(|(key, value)| (os_string_bytes(&key), os_string_bytes(&value)))
        .filter(|(key, _)| {
            let key = String::from_utf8_lossy(key);
            allowlisted.contains(key.as_ref())
        })
        .collect::<Vec<_>>();
    environment.sort();
    validate_application_environment_limits(&environment)?;
    let environment = environment
        .into_iter()
        .map(|(key, value)| {
            let mut fields = BTreeMap::new();
            fields.insert("key".to_owned(), host_byte_view(&key));
            fields.insert("value".to_owned(), host_byte_view(&value));
            HostExecutionValue::Record {
                type_name: "EnvironmentEntry".to_owned(),
                fields,
            }
        })
        .collect::<Vec<_>>();
    let current_dir =
        env::current_dir().map_err(|error| format!("current directory unavailable: {error}"))?;
    let current_dir = os_string_bytes(current_dir.as_os_str());
    if current_dir.len() > APPLICATION_CONTEXT_MAX_CWD {
        return Err("current directory exceeds the 1024-byte bound".to_owned());
    }
    // An interactive terminal without piped/redirected input waits on manual
    // EOF rather than feeding request bytes; keep stdin empty instead of
    // hanging non-interactive `run-app` invocations from shells or agents.
    let mut stdin = Vec::new();
    if consume_stdin && !io::stdin().is_terminal() {
        io::stdin()
            .take((APPLICATION_CONTEXT_MAX_STDIN + 1) as u64)
            .read_to_end(&mut stdin)
            .map_err(|error| format!("stdin could not be read: {error}"))?;
        if stdin.len() > APPLICATION_CONTEXT_MAX_STDIN {
            return Err("stdin exceeds the 1024-byte bound".to_owned());
        }
    }
    let identity = native_application_identity_digest(identity_hash_session, application_identity)?;
    let mut fields = BTreeMap::new();
    fields.insert("application_identity".to_owned(), host_byte_view(&identity));
    fields.insert(
        "argv".to_owned(),
        HostExecutionValue::Sequence { values: argv },
    );
    fields.insert(
        "argv_count".to_owned(),
        HostExecutionValue::Integer {
            value: application_arguments.len() as i128,
        },
    );
    fields.insert(
        "environment".to_owned(),
        HostExecutionValue::Sequence {
            values: environment,
        },
    );
    fields.insert(
        "environment_count".to_owned(),
        HostExecutionValue::Integer {
            value: fields
                .get("environment")
                .and_then(|value| match value {
                    HostExecutionValue::Sequence { values } => Some(values.len() as i128),
                    _ => None,
                })
                .unwrap_or_default(),
        },
    );
    fields.insert("current_dir".to_owned(), host_byte_view(&current_dir));
    fields.insert("stdin".to_owned(), host_byte_view(&stdin));
    Ok(HostExecutionValue::Record {
        type_name: "ApplicationContext".to_owned(),
        fields,
    })
}

/// Compute the application identity through the verified MNCS SHA-256 module.
/// The host only transports the bounded UTF-8 bytes and converts the returned
/// digest into the application-context ABI shape.
fn native_application_identity_digest(
    session: &EmbedSession,
    application_identity: &str,
) -> Result<Vec<u8>, String> {
    let bytes = application_identity.as_bytes();
    if bytes.len() > 1024 {
        return Err("application identity exceeds the 1024-byte SHA-256 bound".to_owned());
    }
    let arguments = serde_json::to_string(&vec![host_byte_view(bytes)])
        .map_err(|error| format!("application identity arguments could not be encoded: {error}"))?;
    let output = session
        .call_typed_json(
            "mncs.std.sha256.v1",
            "digest_standard",
            &arguments,
            &EmbedCallOptions::budgeted(APPLICATION_IDENTITY_HASH_STEP_BUDGET),
        )
        .map_err(|error| format!("MNCS SHA-256 invocation failed: {error}"))?;
    if output.status != "returned" {
        return Err(format!(
            "MNCS SHA-256 returned {}: {}",
            output.status,
            output
                .failure_reason
                .as_deref()
                .unwrap_or("no failure detail")
        ));
    }
    let Some(ExecutionValue::Sequence { values }) = output.returned.first() else {
        return Err("MNCS SHA-256 returned no byte sequence".to_owned());
    };
    if values.len() != 32 {
        return Err(format!(
            "MNCS SHA-256 returned {} bytes instead of 32",
            values.len()
        ));
    }
    values
        .iter()
        .map(|value| match value {
            ExecutionValue::Byte { value } if (0..=255).contains(value) => Ok(*value as u8),
            _ => Err("MNCS SHA-256 returned a non-byte digest value".to_owned()),
        })
        .collect()
}

#[cfg(test)]
mod application_environment_tests {
    use super::validate_application_environment_limits;

    #[test]
    fn observed_host_path_value_fits_the_new_per_entry_bound() {
        let environment = vec![(b"PATH".to_vec(), vec![b'p'; 1447])];
        assert!(validate_application_environment_limits(&environment).is_ok());
    }

    #[test]
    fn application_environment_keeps_the_64_kib_aggregate_bound() {
        let at_limit = vec![(b"K".to_vec(), vec![b'v'; 4095]); 16];
        assert!(validate_application_environment_limits(&at_limit).is_ok());

        let over_limit = vec![(b"K".to_vec(), vec![b'v'; 4095]); 17];
        assert!(validate_application_environment_limits(&over_limit)
            .expect_err("aggregate values exceed 64 KiB")
            .contains("65536-byte"));
    }

    #[test]
    fn one_value_cannot_exceed_4096_bytes() {
        let environment = vec![(b"PATH".to_vec(), vec![b'p'; 4097])];
        assert!(validate_application_environment_limits(&environment)
            .expect_err("per-value bound remains finite")
            .contains("key/value contract"));
    }
}

#[cfg(test)]
mod application_identity_library_tests {
    use super::resolve_application_identity_hash_library;
    use std::time::{SystemTime, UNIX_EPOCH};
    use std::{fs, path::PathBuf};

    struct TemporaryDirectory(PathBuf);

    impl TemporaryDirectory {
        fn new() -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock after epoch")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "mncs-application-identity-library-{}-{nonce}",
                std::process::id()
            ));
            fs::create_dir(&path).expect("create isolated library fixture");
            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TemporaryDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn add_sha256_source(library: &std::path::Path) -> PathBuf {
        let source = library.join("std/sha256.mncs");
        fs::create_dir_all(source.parent().expect("SHA-256 source parent"))
            .expect("create standard library fixture");
        fs::write(&source, "fixture").expect("write SHA-256 source fixture");
        source
    }

    #[test]
    fn selected_runtime_library_takes_precedence_over_build_time_library() {
        let fixture = TemporaryDirectory::new();
        let runtime_library = fixture.path().join("runtime");
        let build_time_library = fixture.path().join("build-time");
        add_sha256_source(&runtime_library);
        add_sha256_source(&build_time_library);

        let (library, source) = resolve_application_identity_hash_library(
            std::slice::from_ref(&runtime_library),
            &build_time_library,
        )
        .expect("resolve selected runtime SHA-256 library");

        assert_eq!(library, fs::canonicalize(runtime_library).unwrap());
        assert_eq!(
            source,
            fs::canonicalize(fixture.path().join("runtime/std/sha256.mncs")).unwrap()
        );
    }

    #[test]
    fn build_time_library_remains_a_fallback_without_selected_sha256_source() {
        let fixture = TemporaryDirectory::new();
        let runtime_library = fixture.path().join("runtime");
        let build_time_library = fixture.path().join("build-time");
        fs::create_dir(&runtime_library).expect("create runtime library fixture");
        add_sha256_source(&build_time_library);

        let (library, source) = resolve_application_identity_hash_library(
            std::slice::from_ref(&runtime_library),
            &build_time_library,
        )
        .expect("resolve build-time SHA-256 fallback");

        assert_eq!(library, fs::canonicalize(build_time_library).unwrap());
        assert_eq!(
            source,
            fs::canonicalize(fixture.path().join("build-time/std/sha256.mncs")).unwrap()
        );
    }

    #[test]
    fn missing_sha256_source_reports_not_found() {
        let fixture = TemporaryDirectory::new();
        let runtime_library = fixture.path().join("runtime");
        let build_time_library = fixture.path().join("build-time");
        fs::create_dir_all(&runtime_library).expect("create runtime library fixture");
        fs::create_dir_all(&build_time_library).expect("create build-time library fixture");

        let error = resolve_application_identity_hash_library(
            std::slice::from_ref(&runtime_library),
            &build_time_library,
        )
        .expect_err("missing SHA-256 source is diagnosed");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert!(error.to_string().contains("selected runtime or build-time"));
    }
}

fn host_byte_view(bytes: &[u8]) -> HostExecutionValue {
    HostExecutionValue::Sequence {
        values: bytes
            .iter()
            .map(|byte| HostExecutionValue::Byte {
                value: i128::from(*byte),
            })
            .collect(),
    }
}

#[cfg(unix)]
fn os_string_bytes(value: &std::ffi::OsStr) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    value.as_bytes().to_vec()
}

#[cfg(not(unix))]
fn os_string_bytes(value: &std::ffi::OsStr) -> Vec<u8> {
    value.to_string_lossy().as_bytes().to_vec()
}

fn application_exit_from_output(
    returned: &[ExecutionValue],
) -> Result<(Vec<u8>, Vec<u8>, i128), String> {
    let Some(ExecutionValue::Record { fields, .. }) = returned.first() else {
        return Err("entrypoint returned no record".to_owned());
    };
    let find = |name: &str| {
        fields
            .iter()
            .find(|(field, _)| field == name)
            .map(|(_, value)| value)
            .ok_or_else(|| format!("ApplicationExit is missing {name}"))
    };
    let paged = matches!(returned.first(), Some(ExecutionValue::Record { name, .. }) if name == "PagedApplicationExit");
    let bytes = |name: &str| -> Result<Vec<u8>, String> {
        let ExecutionValue::Sequence { values } = find(name)? else {
            return Err(format!("ApplicationExit {name} is not a byte view"));
        };
        if values.len() > 1024 {
            return Err(format!(
                "ApplicationExit {name} exceeds the 1024-byte bound"
            ));
        }
        if paged && name == "stdout" {
            let mut output = Vec::new();
            for page in values.iter() {
                let ExecutionValue::Sequence { values } = page else {
                    return Err("expected a stdout byte page".into());
                };
                if values.len() > 4096 {
                    return Err("stdout page exceeds 4096 bytes".into());
                }
                for byte in values.iter() {
                    let ExecutionValue::Byte { value } = byte else {
                        return Err("invalid stdout page".into());
                    };
                    output.push(u8::try_from(*value).map_err(|_| "invalid stdout byte")?);
                }
            }
            return Ok(output);
        }
        values
            .iter()
            .map(|value| match value {
                ExecutionValue::Byte { value } => u8::try_from(*value)
                    .map_err(|_| format!("ApplicationExit {name} contains a non-byte")),
                _ => Err(format!("ApplicationExit {name} contains a non-byte")),
            })
            .collect()
    };
    let exit_code = match find("exit_code")? {
        ExecutionValue::Integer { value, .. } => *value,
        _ => return Err("ApplicationExit exit_code is not an integer".to_owned()),
    };
    Ok((bytes("stdout")?, bytes("stderr")?, exit_code))
}

fn open_native_session(
    source_path: &str,
    libraries: &[PathBuf],
    profile: &str,
    interface_identity: Option<&str>,
    cache: Option<&CompiledArtifactCache>,
    grant_identity: &str,
) -> Result<EmbedSession, String> {
    let admission_started = Instant::now();
    let source_bytes = fs::read(source_path)
        .map_err(|error| format!("unable to read {source_path:?}: {error}"))?;
    let source = String::from_utf8(source_bytes.clone())
        .map_err(|error| format!("native application source is not UTF-8: {error}"))?;
    let compiler = ReferenceCompiler::default();
    let inventory = language_inventory();
    let source_locator = fs::canonicalize(source_path)
        .unwrap_or_else(|_| PathBuf::from(source_path))
        .to_string_lossy()
        .into_owned();
    let library_identity = library_content_identity(libraries)?;
    let profile_identity = format!(
        "sha256:{}",
        mncs_model::sha256_hex(
            serde_json::to_vec(&(profile, mncs_compiler::REFERENCE_LANGUAGE_PROFILE))
                .map_err(|error| format!("profile identity serialization failed: {error}"))?
                .as_slice(),
        )
    );
    // Compiler semantic identity alone does not distinguish debug and
    // release producers. Bind the embedded source and build configuration
    // before cache lookup, including when callers share an explicit root.
    let build = include_bytes!(concat!(
        env!("OUT_DIR"),
        "/mncs-language-build-receipt.json"
    ));
    let compiler_identity = format!(
        "{}:{}",
        compiler.identity.identity.0,
        mncs_model::sha256_hex(build)
    );
    let backend_identity = format!(
        "{}:{}",
        mncs_codegen::RESEARCH_BYTECODE_BACKEND_NAME,
        mncs_codegen::RESEARCH_BYTECODE_BACKEND_VERSION
    );
    let key = CompiledArtifactCacheKey::new(
        format!("sha256:{}", mncs_model::sha256_hex(&source_bytes)),
        source_locator,
        library_identity,
        compiler_identity,
        inventory.inventory_identity,
        profile_identity,
        backend_identity,
        grant_identity,
        interface_identity.map(str::to_owned),
    );
    if let Some(cache) = cache {
        let cache_lookup_started = Instant::now();
        match cache.load(&key) {
            Ok(Some(artifact)) => {
                if env::var_os("MNCS_NATIVE_CACHE_TRACE").is_some() {
                    eprintln!(
                        "mncs-native-cache status=hit key={} artifact={} root={}",
                        key.identity().map_err(|error| error.to_string())?,
                        artifact.artifact_identity(),
                        cache.root().display(),
                    );
                }
                trace_application_timing("native-app-cache-hit-load", &cache_lookup_started);
                let session_started = Instant::now();
                let session = EmbedSession::open(artifact).map_err(|error| error.to_string());
                trace_application_timing("native-app-session-open", &session_started);
                trace_application_timing("native-app-admission-total", &admission_started);
                return session;
            }
            Ok(None) => {
                if env::var_os("MNCS_NATIVE_CACHE_TRACE").is_some() {
                    eprintln!(
                        "mncs-native-cache status=miss key={} root={}",
                        key.identity().map_err(|error| error.to_string())?,
                        cache.root().display(),
                    );
                }
                trace_application_timing("native-app-cache-miss-lookup", &cache_lookup_started);
            }
            Err(error) => {
                return Err(format!(
                    "native application cache admission failed closed: {error}"
                ));
            }
        }
    }
    let envelope =
        SourceEnvelope::inline(SourceArtifactKind::Program, "native-application", source);
    let resolver = FileModuleResolver::with_explicit_libraries(source_path, libraries);
    let front_end = compiler.front_end_with_resolver(envelope, &resolver);
    if !front_end.is_valid() {
        return Err(format!(
            "source front end is invalid: {:?}",
            front_end.diagnostics
        ));
    }
    let program = front_end
        .program
        .ok_or_else(|| "compiler admitted no executable program".to_owned())?;
    let emit = [
        ArtifactRepresentation::Semantic,
        ArtifactRepresentation::Hir,
        ArtifactRepresentation::Ssa,
        ArtifactRepresentation::TargetLoweringPlan,
        ArtifactRepresentation::BackendArtifact,
    ]
    .into_iter()
    .collect();
    let request = compiler
        .request_for_program_with_backend(
            &program,
            emit,
            mncs_codegen::RESEARCH_BYTECODE_BACKEND_NAME,
        )
        .map_err(|diagnostic| format!("compiler request rejected: {diagnostic:?}"))?;
    let compilation = compiler.compile(request, &program);
    let backend = compilation.emissions.backend.ok_or_else(|| {
        format!(
            "compilation emitted no backend: {:?}",
            compilation.diagnostics
        )
    })?;
    let bytes = serde_json::to_vec(&backend)
        .map_err(|error| format!("native application artifact serialization failed: {error}"))?;
    let artifact = EmbedArtifact::from_json(&bytes).map_err(|error| error.to_string())?;
    if let Some(cache) = cache {
        let publish_started = Instant::now();
        cache.store(&key, &artifact).map_err(|error| {
            format!("native application artifact cache publish failed: {error}")
        })?;
        trace_application_timing("native-app-cache-publish", &publish_started);
    }
    let session_started = Instant::now();
    let session = EmbedSession::open(artifact).map_err(|error| error.to_string());
    trace_application_timing("native-app-session-open", &session_started);
    trace_application_timing("native-app-admission-total", &admission_started);
    session
}

fn native_application_cache(
    options: &NativeApplicationOptions,
    descriptor_dir: &Path,
) -> Option<CompiledArtifactCache> {
    if !options.cache_enabled {
        return None;
    }
    if let Some(root) = options
        .cache_dir
        .clone()
        .or_else(|| env::var_os("MNCS_NATIVE_APPLICATION_CACHE_DIR").map(PathBuf::from))
    {
        return Some(CompiledArtifactCache::new(root));
    }
    if let Some(checkout) = &options.workspace_cache {
        let executable = env::current_exe().ok()?.canonicalize().ok()?;
        return Some(workspace_cache::select(checkout, &executable));
    }
    Some(CompiledArtifactCache::new(
        descriptor_dir.join(".mncs/cache/native-applications"),
    ))
}

fn native_call_cache(
    options: &NativeCallOptions,
    _source_path: &str,
) -> Option<CompiledArtifactCache> {
    if !options.cache_enabled {
        return None;
    }
    let root = options
        .cache_dir
        .clone()
        .or_else(|| env::var_os("MNCS_NATIVE_APPLICATION_CACHE_DIR").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(".mncs/cache/native-applications"));
    Some(CompiledArtifactCache::new(root))
}

fn source_profile(source: &str) -> Option<String> {
    source.lines().find_map(|line| {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("//")
            || trimmed.starts_with("/*")
            || trimmed.starts_with('*')
        {
            return None;
        }
        let remainder = trimmed.strip_prefix("mncs ")?;
        remainder
            .trim_end_matches(';')
            .split_whitespace()
            .next()
            .filter(|profile| !profile.is_empty())
            .map(str::to_owned)
    })
}

fn native_call_grant_identity(options: &NativeCallOptions) -> String {
    let mut process = options.process_grants.clone();
    process.sort();
    let mut structured = options.structured_grants.clone();
    structured.sort();
    let mut filesystem = options.fs_grants.clone();
    filesystem.sort();
    let material = (process, structured, filesystem);
    let bytes = serde_json::to_vec(&material).unwrap_or_default();
    format!("sha256:{}", mncs_model::sha256_hex(&bytes))
}

fn native_grant_identity(options: &NativeApplicationOptions) -> String {
    let mut reads = options.read_grants.clone();
    reads.sort();
    let mut pages = options.page_grants.clone();
    pages.sort();
    let mut time = options.time_grants.clone();
    time.sort();
    let mut process = options.process_grants.clone();
    process.sort();
    let mut structured = options.structured_grants.clone();
    structured.sort();
    let mut filesystem = options.fs_grants.clone();
    filesystem.sort();
    let mut providers = options.provider_grants.clone();
    providers.sort();
    let mut admitted = options
        .admitted_providers
        .iter()
        .map(|path| {
            let bytes = fs::read(path).unwrap_or_default();
            (
                path.to_string_lossy().into_owned(),
                format!("sha256:{}", mncs_model::sha256_hex(&bytes)),
            )
        })
        .collect::<Vec<_>>();
    admitted.sort();
    let material = (
        reads, time, process, structured, filesystem, providers, admitted,
    );
    let bytes = if !options.digest_grants.is_empty() {
        // Grant order determines the order of digest slots. Recompute their
        // bytes for every invocation, including a compiled-artifact cache hit.
        serde_json::to_vec(&(material, pages, &options.digest_grants))
    } else if pages.is_empty() {
        serde_json::to_vec(&material)
    } else {
        serde_json::to_vec(&(material, pages))
    }
    .unwrap_or_default();
    format!("sha256:{}", mncs_model::sha256_hex(&bytes))
}

fn library_content_identity(libraries: &[PathBuf]) -> Result<String, String> {
    let mut entries = Vec::new();
    for root in libraries {
        let root = fs::canonicalize(root)
            .map_err(|error| format!("library root {root:?} could not be resolved: {error}"))?;
        if root.is_dir() {
            collect_library_files(&root, &root, &mut entries)?;
        } else {
            let bytes = fs::read(&root)
                .map_err(|error| format!("library file {root:?} could not be read: {error}"))?;
            entries.push((
                root.to_string_lossy().into_owned(),
                format!("sha256:{}", mncs_model::sha256_hex(&bytes)),
            ));
        }
    }
    entries.sort();
    let bytes = serde_json::to_vec(&entries)
        .map_err(|error| format!("library identity serialization failed: {error}"))?;
    Ok(format!("sha256:{}", mncs_model::sha256_hex(&bytes)))
}

fn collect_library_files(
    root: &Path,
    current: &Path,
    entries: &mut Vec<(String, String)>,
) -> Result<(), String> {
    let mut children = fs::read_dir(current)
        .map_err(|error| format!("library directory {current:?} could not be read: {error}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("library directory entry could not be read: {error}"))?;
    children.sort_by_key(|entry| entry.file_name());
    for entry in children {
        let path = entry.path();
        if path.is_dir() {
            collect_library_files(root, &path, entries)?;
        } else if path.is_file() {
            let bytes = fs::read(&path)
                .map_err(|error| format!("library file {path:?} could not be read: {error}"))?;
            let relative = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            entries.push((
                format!("{}:{relative}", root.to_string_lossy()),
                format!("sha256:{}", mncs_model::sha256_hex(&bytes)),
            ));
        }
    }
    Ok(())
}

fn native_call_usage(message: &str) -> ExitCode {
    eprintln!("error: {message}");
    eprintln!(
        "usage: mncs call SOURCE --module MODULE --function FUNCTION --args FILE [--cache-dir PATH|--no-cache] [--library ROOT ...] [--step-budget N] [--result FILE] [--interface-identity ID] [--grant-process capability=executable] [--grant-structured capability] [--grant-fs capability=root-path]"
    );
    ExitCode::from(2)
}

fn run_native_call(
    source_path: &str,
    module: &str,
    function: &str,
    arguments: &str,
    options: &NativeCallOptions,
) -> ExitCode {
    let document = match StructuredDocument::from_bytes(arguments.as_bytes()) {
        Ok(document) => document,
        Err(error) => {
            eprintln!("error: typed argument document rejected: {error}");
            return ExitCode::from(2);
        }
    };
    if !document.value().is_array() {
        eprintln!("error: typed argument document must be a JSON array");
        return ExitCode::from(2);
    }
    let source = match read_source(source_path) {
        Ok(source) => source,
        Err(code) => return code,
    };
    let profile = source_profile(&source)
        .unwrap_or_else(|| mncs_compiler::REFERENCE_LANGUAGE_PROFILE.to_owned());
    let cache = native_call_cache(options, source_path);
    let grant_identity = native_call_grant_identity(options);
    let session = match open_native_session(
        source_path,
        &options.libraries,
        &profile,
        options.expected_interface_identity.as_deref(),
        cache.as_ref(),
        &grant_identity,
    ) {
        Ok(session) => session,
        Err(error) => {
            let report = serde_json::json!({
                "schema_version": "mncs.application-call/1",
                "status": "compile_failed",
                "module": module,
                "function": function,
                "diagnostics": error
            });
            return finish_native_call_output(&report, options, ExitCode::from(4));
        }
    };
    let mut call_options = EmbedCallOptions::budgeted(options.step_budget);
    call_options.expected_interface_identity = options.expected_interface_identity.clone();
    call_options.grants.extend(
        options
            .process_grants
            .iter()
            .map(|(capability, executable)| EmbedGrant {
                capability: capability.clone(),
                locator: executable.clone(),
                bytes: Vec::new(),
            }),
    );
    call_options.grants.extend(
        options
            .fs_grants
            .iter()
            .map(|(capability, path)| EmbedGrant::fs_root(capability, path)),
    );
    call_options.grants.extend(
        options
            .structured_grants
            .iter()
            .map(|capability| EmbedGrant {
                capability: capability.clone(),
                // `mncs call` accepts relative structured-artifact paths
                // under the caller's working directory.  Keep the grant
                // rooted there so Profile 0.18 applications can compose
                // typed artifacts through the same session boundary.
                locator: ".".to_owned(),
                bytes: Vec::new(),
            }),
    );
    let output = match session.call_typed_json(
        module,
        function,
        std::str::from_utf8(document.canonical_bytes()).unwrap_or(arguments),
        &call_options,
    ) {
        Ok(output) => output,
        Err(error) => {
            let report = serde_json::json!({
                "schema_version": "mncs.application-call/1",
                "status": "invalid_request",
                "module": module,
                "function": function,
                "error": error.to_string(),
                "artifact_identity": session.artifact_identity(),
                "artifact_sha256": session.digest(),
                "backend": session.backend_name()
            });
            return finish_native_call_output(&report, options, ExitCode::from(2));
        }
    };
    let report = serde_json::json!({
        "schema_version": "mncs.application-call/1",
        "status": output.status,
        "module": module,
        "function": function,
        "call": output,
        "canonical_arguments_sha256": mncs_model::sha256_hex(document.canonical_bytes())
    });
    let exit = match report["status"].as_str() {
        Some("returned") => ExitCode::SUCCESS,
        Some("runtime_failure") | Some("budget_exhausted") => ExitCode::FAILURE,
        _ => ExitCode::from(3),
    };
    finish_native_call_output(&report, options, exit)
}

fn finish_native_call_output(
    report: &serde_json::Value,
    options: &NativeCallOptions,
    exit: ExitCode,
) -> ExitCode {
    let bytes = serde_json::to_vec_pretty(report).unwrap_or_else(|_| b"{}".to_vec());
    if let Some(path) = &options.result_path {
        if let Err(error) = write_native_test_file(path, &bytes) {
            eprintln!("error: unable to write native application result {path:?}: {error}");
            return ExitCode::from(3);
        }
    }
    println!("{}", String::from_utf8_lossy(&bytes));
    exit
}

/// Generic bounded explicit-argv process capability.  This command exposes
/// the runtime effect to external adapters without adding application policy
/// to the compiler bootstrap.  It never evaluates a shell string.
fn process_command<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let mut program: Option<String> = None;
    let mut argv = Vec::new();
    let mut current_dir = None;
    let mut environment = BTreeMap::new();
    let mut stdin = Vec::new();
    let mut stdout_limit = MAX_CAPTURE_BYTES;
    let mut stderr_limit = MAX_CAPTURE_BYTES;
    let mut deadline_ms = 60_000u64;
    let mut result_path: Option<PathBuf> = None;
    let mut arguments = args.into_iter();
    while let Some(argument) = arguments.next() {
        let mut next_value = |label: &str| -> Result<String, ExitCode> {
            arguments.next().ok_or_else(|| {
                eprintln!("error: {label} requires a value");
                ExitCode::from(2)
            })
        };
        match argument.as_str() {
            "--program" => match next_value("--program") {
                Ok(value) => program = Some(value),
                Err(code) => return code,
            },
            "--arg" => match next_value("--arg") {
                Ok(value) => argv.push(value),
                Err(code) => return code,
            },
            "--cwd" => match next_value("--cwd") {
                Ok(value) => current_dir = Some(PathBuf::from(value)),
                Err(code) => return code,
            },
            "--env" => match next_value("--env") {
                Ok(value) => match value.split_once('=') {
                    Some((key, value)) if !key.is_empty() && !key.contains('=') => {
                        environment.insert(key.to_owned(), value.to_owned());
                    }
                    _ => {
                        eprintln!("error: --env requires KEY=VALUE");
                        return ExitCode::from(2);
                    }
                },
                Err(code) => return code,
            },
            "--stdin" => match next_value("--stdin") {
                Ok(path) => match fs::read(&path) {
                    Ok(bytes) => stdin = bytes,
                    Err(error) => {
                        eprintln!("error: unable to read stdin file {path:?}: {error}");
                        return ExitCode::from(2);
                    }
                },
                Err(code) => return code,
            },
            "--stdout-limit" => match next_value("--stdout-limit")
                .ok()
                .and_then(|value| value.parse::<usize>().ok())
            {
                Some(value) => stdout_limit = value,
                None => return process_usage("--stdout-limit requires an integer"),
            },
            "--stderr-limit" => match next_value("--stderr-limit")
                .ok()
                .and_then(|value| value.parse::<usize>().ok())
            {
                Some(value) => stderr_limit = value,
                None => return process_usage("--stderr-limit requires an integer"),
            },
            "--deadline-ms" => match next_value("--deadline-ms")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
            {
                Some(value) if value > 0 && value <= MAX_DEADLINE_MS => deadline_ms = value,
                _ => return process_usage("--deadline-ms exceeds the bounded process limit"),
            },
            "--result" => match next_value("--result") {
                Ok(value) => result_path = Some(PathBuf::from(value)),
                Err(code) => return code,
            },
            value if value.starts_with('-') => {
                return process_usage(&format!("unknown option {value:?}"))
            }
            value => {
                if program.replace(value.to_owned()).is_some() {
                    return process_usage("program was supplied more than once");
                }
            }
        }
    }
    let Some(program) = program else {
        return process_usage("a program is required");
    };
    let request = ProcessRequest {
        program,
        argv,
        current_dir,
        environment,
        stdin,
        stdout_limit,
        stderr_limit,
        deadline_ms,
    };
    let result = match run_bounded(&request) {
        Ok(result) => result,
        Err(error) => {
            eprintln!("error: bounded process request failed: {error}");
            return ExitCode::from(3);
        }
    };
    let timed_out = result.timed_out;
    let exit_code = result.status.code;
    let success = result.status.success;
    let stdout = result.stdout;
    let stderr = result.stderr;
    let report = serde_json::json!({
        "schema_version": "mncs.process-result/1",
        "status": if timed_out { "timed_out" } else { "completed" },
        "program": request.program,
        "argv": request.argv,
        "exit_code": exit_code,
        "success": success,
        "timed_out": timed_out,
        "stdout": String::from_utf8(stdout.clone()).ok(),
        "stderr": String::from_utf8(stderr.clone()).ok(),
        "stdout_bytes": stdout,
        "stderr_bytes": stderr,
        "stdout_truncated": result.stdout_truncated,
        "stderr_truncated": result.stderr_truncated,
        "duration_ms": result.duration_ms
    });
    let bytes = serde_json::to_vec_pretty(&report).unwrap_or_else(|_| b"{}".to_vec());
    if let Some(path) = result_path {
        if let Err(error) = write_native_test_file(&path, &bytes) {
            eprintln!("error: unable to write process result {path:?}: {error}");
            return ExitCode::from(3);
        }
    }
    println!("{}", String::from_utf8_lossy(&bytes));
    if timed_out {
        ExitCode::from(124)
    } else {
        exit_code
            .map(|code| code.clamp(0, 255) as u8)
            .map(ExitCode::from)
            .unwrap_or_else(|| ExitCode::from(1))
    }
}

fn process_usage(message: &str) -> ExitCode {
    eprintln!("error: {message}");
    eprintln!(
        "usage: mncs process PROGRAM [--arg ARG ...] [--cwd DIR] [--env KEY=VALUE ...] [--stdin FILE] [--stdout-limit N] [--stderr-limit N] [--deadline-ms N] [--result FILE]"
    );
    ExitCode::from(2)
}

fn test_command<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let mut options = NativeTestOptions {
        step_budget: 200_000,
        format: "json".to_owned(),
        elaboration_cache_enabled: true,
        ..NativeTestOptions::default()
    };
    let mut args = args.into_iter();
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--elaboration-cache-dir" => match args.next() {
                Some(value) if !value.is_empty() => {
                    options.elaboration_cache_dir = Some(PathBuf::from(value));
                }
                _ => return native_test_usage("--elaboration-cache-dir requires a non-empty path"),
            },
            "--no-elaboration-cache" => options.elaboration_cache_enabled = false,
            "--source" => match args.next() {
                Some(value) => options.source_path = Some(value),
                None => return native_test_usage("--source requires a path"),
            },
            "--library" => match args.next() {
                Some(value) if !value.is_empty() => options.libraries.push(PathBuf::from(value)),
                Some(_) => return native_test_usage("--library requires a non-empty path"),
                None => return native_test_usage("--library requires a path"),
            },
            "--filter" => match args.next() {
                Some(value) if !value.is_empty() => options.filters.push(value),
                Some(_) => return native_test_usage("--filter requires a non-empty selector"),
                None => return native_test_usage("--filter requires a selector"),
            },
            "--test-identity" => match args.next() {
                Some(value) if !value.is_empty() => options.test_identities.push(value),
                Some(_) => return native_test_usage("--test-identity requires a value"),
                None => return native_test_usage("--test-identity requires a value"),
            },
            "--verification-plan" => match args.next() {
                Some(value) => options.verification_plan = Some(PathBuf::from(value)),
                None => return native_test_usage("--verification-plan requires a JSON path"),
            },
            "--step-budget" => match args.next().and_then(|value| value.parse::<u64>().ok()) {
                Some(value) if value > 0 => options.step_budget = value,
                _ => return native_test_usage("--step-budget requires a positive integer"),
            },
            "--format" => match args.next().as_deref() {
                Some("json") => options.format = "json".to_owned(),
                Some("text") => options.format = "text".to_owned(),
                _ => return native_test_usage("--format must be json or text"),
            },
            "--result" => match args.next() {
                Some(value) => options.result_path = Some(PathBuf::from(value)),
                None => return native_test_usage("--result requires a path"),
            },
            "--check-result" => match args.next() {
                Some(value) => options.check_result_path = Some(PathBuf::from(value)),
                None => return native_test_usage("--check-result requires a path"),
            },
            "--artifacts" => match args.next() {
                Some(value) => options.artifacts_path = Some(PathBuf::from(value)),
                None => return native_test_usage("--artifacts requires a directory"),
            },
            "--allow-unsupported" => options.allow_unsupported = true,
            "--timeout-seconds" => {
                eprintln!(
                    "error: the native entrypoint has no wall-clock fallback; use --step-budget"
                );
                return ExitCode::from(2);
            }
            value if value == "--manifest" => {
                eprintln!(
                    "error: native `mncs test` consumes a source directly; TOML manifests belong to the compatibility adapter"
                );
                return ExitCode::from(2);
            }
            value if value.starts_with('-') => {
                return native_test_usage(&format!("unknown option {value:?}"))
            }
            value => {
                if options.source_path.replace(value.to_owned()).is_some() {
                    return native_test_usage("source path was supplied more than once");
                }
            }
        }
    }

    let Some(source_path) = options.source_path.clone() else {
        return native_test_usage("a source path is required");
    };
    run_native_tests(&source_path, &options)
}

fn native_test_usage(message: &str) -> ExitCode {
    eprintln!("error: {message}");
    eprintln!(
        "usage: mncs test SOURCE [--library ROOT ...] [--filter SELECTOR ...] [--test-identity ID ... | --verification-plan FILE] [--elaboration-cache-dir DIR | --no-elaboration-cache] [--step-budget N] [--result FILE] [--check-result FILE] [--artifacts DIR] [--format json|text]"
    );
    ExitCode::from(2)
}

fn native_test_elaboration_cache(
    options: &NativeTestOptions,
) -> Option<mncs_compiler::ModuleElaborationCache> {
    if !options.elaboration_cache_enabled {
        return None;
    }
    let root = options.elaboration_cache_dir.clone().or_else(|| {
        env::var_os("MNCS_MODULE_ELABORATION_CACHE_DIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    })?;
    let exe_scope = env::current_exe()
        .ok()
        .and_then(|path| fs::canonicalize(&path).ok().or(Some(path)))
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned());
    let scope_material = format!(
        "{exe_scope}:{}:{}",
        mncs_compiler::MODULE_ELABORATION_CACHE_SCHEMA_VERSION,
        mncs_compiler::MODULE_ELABORATION_POLICY_IDENTITY
    );
    let scope_hash = mncs_model::sha256_hex(scope_material.as_bytes());
    let max_bytes = env::var("MNCS_MODULE_ELABORATION_CACHE_MAX_BYTES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(512 * 1024 * 1024);
    Some(mncs_compiler::ModuleElaborationCache::open_dir(
        root.join(&scope_hash[..16]),
        max_bytes,
    ))
}

/// Validate the bounded external projection of a Commons-owned verification
/// plan.  Commons remains the semantic authority for plan construction; the
/// native runner only admits the exact identity list and joins it to its own
/// compiler inventory.  This keeps shell tools from projecting plan meaning.
fn load_verification_plan(
    options: &NativeTestOptions,
) -> Result<(Vec<String>, Option<serde_json::Value>), String> {
    if options.verification_plan.is_none() {
        return Ok((options.test_identities.clone(), None));
    }
    if !options.test_identities.is_empty() || !options.filters.is_empty() {
        return Err(
            "--verification-plan cannot be combined with --test-identity or --filter".to_owned(),
        );
    }
    let path = options.verification_plan.as_ref().expect("checked above");
    let bytes = fs::read(path).map_err(|error| format!("unable to read {path:?}: {error}"))?;
    let document = StructuredDocument::from_bytes(&bytes)
        .map_err(|error| format!("structured document rejected: {error}"))?;
    let object = document
        .value()
        .as_object()
        .ok_or_else(|| "verification plan must be a JSON object".to_owned())?;
    if object
        .get("schema_version")
        .and_then(serde_json::Value::as_str)
        != Some("mncs.verification-plan/1")
    {
        return Err("verification plan schema_version is not mncs.verification-plan/1".to_owned());
    }
    let selection = object
        .get("selection")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| "verification plan has no selection object".to_owned())?;
    let identities = selection
        .get("selected_test_identities")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "verification plan has no selected_test_identities array".to_owned())?;
    if identities.is_empty() {
        return Err("verification plan contains no exact selected test identities".to_owned());
    }
    let mut selected = Vec::with_capacity(identities.len());
    for identity in identities {
        let Some(identity) = identity.as_str().filter(|value| !value.is_empty()) else {
            return Err(
                "verification plan contains a non-string or empty test identity".to_owned(),
            );
        };
        if selected.iter().any(|known| known == identity) {
            return Err(format!(
                "verification plan repeats test identity {identity:?}"
            ));
        }
        selected.push(identity.to_owned());
    }
    selected.sort();
    Ok((
        selected,
        Some(serde_json::json!({
            "plan_id": object.get("plan_id").and_then(serde_json::Value::as_str),
            "sha256": mncs_model::sha256_hex(document.canonical_bytes()),
            "selected_test_count": identities.len()
        })),
    ))
}

fn run_native_tests(source_path: &str, options: &NativeTestOptions) -> ExitCode {
    let (requested_test_identities, verification_plan) = match load_verification_plan(options) {
        Ok(value) => value,
        Err(error) => {
            eprintln!("error: verification plan rejected: {error}");
            return ExitCode::from(2);
        }
    };
    let source = match read_source(source_path) {
        Ok(source) => source,
        Err(code) => return code,
    };
    let source_sha256 = mncs_model::sha256_hex(source.as_bytes());
    // The filesystem path is transport/provenance metadata.  Keep it out of
    // the semantic source envelope so inventory identity stays stable when a
    // repository moves between worktrees or CI directories.
    let envelope = SourceEnvelope::inline(SourceArtifactKind::Program, "native-test", source);
    let resolver = FileModuleResolver::with_explicit_libraries(source_path, &options.libraries);
    let compiler = ReferenceCompiler::default();
    let front_end = match native_test_elaboration_cache(options) {
        Some(mut cache) => {
            compiler.front_end_with_module_elaboration_cache(envelope, &resolver, &mut cache)
        }
        None => compiler.front_end_with_resolver(envelope, &resolver),
    };
    let module_elaboration_cache_observation = front_end.module_elaboration_cache_reuse.clone();
    if std::env::var_os("MNCS_TIMINGS").is_some() {
        if let Some(obs) = &module_elaboration_cache_observation {
            eprintln!(
                "mncs-timing stage=module-elaboration-cache reused={} linked={} invalidated={} published={} evicted={} rejected={}",
                obs.reused_module_subjects.len(),
                obs.linked_module_subjects.len(),
                obs.invalidated_module_subjects.len(),
                obs.published_entry_count,
                obs.evicted_entry_count,
                obs.rejected_entry_count,
            );
        }
    }
    if !front_end.is_valid() {
        let diagnostics = serde_json::to_value(&front_end.diagnostics).unwrap_or_else(|_| {
            serde_json::json!([{"code": "MNCS_NATIVE_FRONTEND", "message": "front end diagnostics could not be serialized"}])
        });
        let result = serde_json::json!({
            "schema_version": "mncs.test-result/1",
            "verdict": "UNKNOWN",
            "classification": "compile_failure",
            "failure_class": "compile",
            "failure": {"message": "native test source did not pass compiler admission", "diagnostics": diagnostics},
            "tests": [],
            "selection": {"level": "invalid_invocation", "selected_test_count": 0, "available_test_count": 0},
            "execution": {"mode": "native-toolchain-embed", "host_subprocesses": 0, "fallback": false}
        });
        return finish_native_test_output(&result, options, ExitCode::from(4));
    }
    let Some(program) = front_end.program.clone() else {
        eprintln!("error: compiler admitted no executable program");
        return ExitCode::from(4);
    };
    let Some(inventory) = front_end.test_inventory.clone() else {
        eprintln!("error: compiler emitted no test inventory for the source");
        return ExitCode::from(4);
    };

    let available_ids: BTreeSet<String> = inventory
        .tests
        .iter()
        .map(|test| test.test_case_identity.0.clone())
        .collect();
    if let Some(unknown) = requested_test_identities
        .iter()
        .find(|identity| !available_ids.contains(*identity))
    {
        let result = serde_json::json!({
            "schema_version": "mncs.test-result/1",
            "verdict": "UNKNOWN",
            "classification": "invalid_invocation",
            "failure_class": "selection",
            "failure": {"message": "requested test identity is absent from the compiler inventory", "test_identity": unknown},
            "tests": [],
            "selection": {"level": "invalid_invocation", "selected_test_count": 0, "available_test_count": inventory.tests.len()},
            "execution": {"mode": "native-toolchain-embed", "host_subprocesses": 0, "fallback": false}
        });
        return finish_native_test_output(&result, options, ExitCode::from(2));
    }

    let selected: Vec<&mncs_compiler::TestInventoryEntry> = inventory
        .tests
        .iter()
        .filter(|test| {
            let exact = requested_test_identities.is_empty()
                || requested_test_identities
                    .iter()
                    .any(|identity| identity == &test.test_case_identity.0);
            let fragments = options.filters.is_empty()
                || options.filters.iter().any(|filter| {
                    test.name.contains(filter)
                        || test.qualified_name.contains(filter)
                        || test.test_case_identity.0.contains(filter)
                });
            exact && fragments
        })
        .collect();

    if selected.is_empty() {
        let result = serde_json::json!({
            "schema_version": "mncs.test-result/1",
            "verdict": "UNKNOWN",
            "classification": "invalid_invocation",
            "failure_class": "selection",
            "failure": {"message": "selection matched no compiler-inventoried tests"},
            "tests": [],
            "selection": {
                "level": "invalid_invocation",
                "selected_test_count": 0,
                "available_test_count": inventory.tests.len(),
                "filters": options.filters,
                "exact": requested_test_identities
            },
            "execution": {"mode": "native-toolchain-embed", "host_subprocesses": 0, "fallback": false}
        });
        return finish_native_test_output(&result, options, ExitCode::from(2));
    }

    let closure_started = std::time::Instant::now();
    let original_function_count = program.functions.len();
    let (program, compiled_function_count) = match project_native_test_program(program, &selected) {
        Ok((projected, compiled_count)) => (projected, compiled_count),
        Err(error) => {
            let result = serde_json::json!({
                "schema_version": "mncs.test-result/1",
                "verdict": "UNKNOWN",
                "classification": "compile_failure",
                "failure_class": "compile",
                "failure": {"message": format!("native test reachable-closure projection failed: {error}")},
                "tests": [],
                "selection": {"level": "invalid_invocation", "selected_test_count": selected.len(), "available_test_count": inventory.tests.len()},
                "execution": {"mode": "native-toolchain-embed", "host_subprocesses": 0, "fallback": false}
            });
            return finish_native_test_output(&result, options, ExitCode::from(4));
        }
    };
    if std::env::var_os("MNCS_TIMINGS").is_some() {
        eprintln!(
            "mncs-timing stage=native-test-closure-project elapsed_ms={} original_functions={} compiled_functions={}",
            closure_started.elapsed().as_millis(),
            original_function_count,
            compiled_function_count,
        );
    }

    let emit = [ArtifactRepresentation::BackendArtifact]
        .into_iter()
        .collect();
    let request = match compiler.request_for_program_with_backend(
        &program,
        emit,
        mncs_codegen::RESEARCH_BYTECODE_BACKEND_NAME,
    ) {
        Ok(request) => request,
        Err(diagnostic) => {
            let result = serde_json::json!({
                "schema_version": "mncs.test-result/1",
                "verdict": "UNKNOWN",
                "classification": "compile_failure",
                "failure_class": "backend",
                "failure": {"message": format!("native test backend request was refused: {diagnostic:?}")},
                "tests": [],
                "selection": {"level": "invalid_invocation", "selected_test_count": 0, "available_test_count": inventory.tests.len()},
                "execution": {"mode": "native-toolchain-embed", "host_subprocesses": 0, "fallback": false}
            });
            return finish_native_test_output(&result, options, ExitCode::from(4));
        }
    };
    let compilation = compiler.compile(request, &program);
    if compilation.status == CompilationStatus::Failed {
        let result = serde_json::json!({
            "schema_version": "mncs.test-result/1",
            "verdict": "UNKNOWN",
            "classification": "compile_failure",
            "failure_class": "compile",
            "failure": {"message": "native test program failed compiler admission", "diagnostics": compilation.diagnostics},
            "tests": [],
            "selection": {"level": "invalid_invocation", "selected_test_count": 0, "available_test_count": inventory.tests.len()},
            "execution": {"mode": "native-toolchain-embed", "host_subprocesses": 0, "fallback": false}
        });
        return finish_native_test_output(&result, options, ExitCode::from(4));
    }
    let Some(backend) = compilation.emissions.backend else {
        eprintln!("error: native test compilation emitted no executable backend artifact");
        return ExitCode::from(4);
    };
    let admit_started = std::time::Instant::now();
    let backend_bytes = match serde_json::to_vec(&backend) {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!("error: native test backend serialization failed: {error}");
            return ExitCode::from(3);
        }
    };
    let artifact_bytes = backend_bytes.len();
    let artifact = match EmbedArtifact::from_json(&backend_bytes) {
        Ok(artifact) => artifact,
        Err(error) => {
            eprintln!("error: native test backend artifact failed identity admission: {error}");
            return ExitCode::from(3);
        }
    };
    let open_started = std::time::Instant::now();
    let session = match EmbedSession::open(artifact) {
        Ok(session) => session,
        Err(error) => {
            eprintln!("error: native test session refused the admitted artifact: {error}");
            return ExitCode::from(3);
        }
    };
    if std::env::var_os("MNCS_TIMINGS").is_some() {
        eprintln!(
            "mncs-timing stage=native-test-embed-admit-and-open elapsed_ms={} open_ms={} artifact_bytes={}",
            admit_started.elapsed().as_millis(),
            open_started.elapsed().as_millis(),
            artifact_bytes,
        );
    }
    let call_options = EmbedCallOptions::budgeted(options.step_budget);
    let selected_test_identities: Vec<String> = selected
        .iter()
        .map(|test| test.test_case_identity.0.clone())
        .collect();
    // Inventory identity is a compiler-owned semantic projection, not a
    // digest of transport metadata such as the source path or envelope
    // label.  Keep the projection identical to the compatibility adapter:
    // subject identity, subject fingerprint, and the ordered compiler test
    // case identities are sufficient to bind exact selection.
    let inventory_identity_material = (
        inventory.subject_identity.0.as_str(),
        inventory.subject_fingerprint.as_str(),
        inventory
            .tests
            .iter()
            .map(|test| test.test_case_identity.0.as_str())
            .collect::<Vec<_>>(),
    );
    let inventory_identity = mncs_model::sha256_hex(
        &serde_json::to_vec(&inventory_identity_material).unwrap_or_default(),
    );
    let run_identity = mncs_model::sha256_hex(
        &serde_json::to_vec(&(source_path, &inventory_identity, &selected_test_identities))
            .unwrap_or_default(),
    );
    let experiment_run_identity = format!("mncs:language:experiment-run:{run_identity}");
    let mut request_artifacts = Vec::new();
    let empty = session.call("mncs.test.suite", "empty", Vec::new(), &call_options);
    let mut suite_value = match returned_value(&empty) {
        Some(value) => value.clone(),
        None => {
            eprintln!("error: native suite initializer did not return SuiteSummary: {empty:?}");
            return ExitCode::from(3);
        }
    };
    let mut callable_references = Vec::with_capacity(selected.len());
    for test in &selected {
        let reference = match session.callable_reference(&test.test_case_identity) {
            Ok(reference) => reference,
            Err(error) => {
                eprintln!(
                    "error: compiler-inventoried test identity {} is absent from the loaded artifact: {}",
                    test.test_case_identity.0, error.message
                );
                return ExitCode::from(3);
            }
        };
        if reference.callable_identity != test.function_identity
            || reference.declaration_identity != test.declaration_identity
            || reference.test_case_identity.as_ref() != Some(&test.test_case_identity)
        {
            eprintln!(
                "error: loaded callable binding disagrees with compiler test inventory for {}",
                test.test_case_identity.0
            );
            return ExitCode::from(3);
        }
        callable_references.push(reference);
    }
    let batch_calls: Vec<EmbedBatchCall> = callable_references
        .iter()
        .map(|reference| {
            EmbedBatchCall::identity(reference.clone(), Vec::new(), call_options.clone())
        })
        .collect();
    let batch_started = std::time::Instant::now();
    let batch_outputs = session.call_batch(&batch_calls);
    if std::env::var_os("MNCS_TIMINGS").is_some() {
        eprintln!(
            "mncs-timing stage=native-test-batch-exec elapsed_ms={} batch_size={}",
            batch_started.elapsed().as_millis(),
            batch_calls.len(),
        );
    }
    let mut test_reports = Vec::with_capacity(selected.len());
    let mut transport_failure = None;
    for (index, ((test, callable_reference), output)) in selected
        .iter()
        .zip(callable_references.iter())
        .zip(batch_outputs)
        .enumerate()
    {
        let callable_invocation = output.invoked_callable.clone();
        if callable_invocation.as_ref() != Some(callable_reference) {
            transport_failure = Some(format!(
                "identity dispatcher omitted or changed the callable receipt for {}",
                test.test_case_identity.0
            ));
        }
        let request = serde_json::json!({
            "schema_version": "0.1",
            "callable_reference": callable_reference,
            "target": {"module": test.module, "function": test.name},
            "arguments": [],
            "step_budget": options.step_budget
        });
        let request_artifact = if let Some(directory) = &options.artifacts_path {
            let request_bytes = serde_json::to_vec_pretty(&request).unwrap_or_default();
            let request_sha256 = mncs_model::sha256_hex(&request_bytes);
            let relative = format!("requests/{index:03}-{}.json", &request_sha256[..16]);
            let path = directory.join(&relative);
            if let Err(error) = write_native_test_file(&path, &request_bytes) {
                eprintln!("error: unable to write native test request artifact {path:?}: {error}");
                return ExitCode::from(3);
            }
            let artifact = serde_json::json!({
                "path": relative,
                "kind": "execution-request",
                "sha256": request_sha256
            });
            request_artifacts.push(artifact.clone());
            Some(artifact)
        } else {
            None
        };
        let Some(native_value) = returned_value(&output) else {
            transport_failure = Some(format!(
                "native test {} did not return a TestResult (status {})",
                test.test_case_identity.0, output.status
            ));
            test_reports.push(serde_json::json!({
                "id": test.test_case_identity.0,
                "entry": test.name,
                "verdict": "UNKNOWN",
                "status": "infrastructure_failure",
                "execution": output
            }));
            continue;
        };
        let native_result = native_test_value(native_value);
        let projection_output = session.call(
            "mncs.test.assertions",
            "project_test",
            vec![native_value.clone()],
            &call_options,
        );
        let projection_value = returned_value(&projection_output).cloned();
        if projection_value.is_none() {
            transport_failure = Some(format!(
                "native test projection rejected {} (status {})",
                test.test_case_identity.0, projection_output.status
            ));
        }
        let projection = projection_value
            .as_ref()
            .map(native_test_projection)
            .unwrap_or(serde_json::Value::Null);
        let verdict = projection
            .get("verdict")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("UNKNOWN");
        let status = projection
            .get("status")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("infrastructure_failure");
        let execution_digest = mncs_model::sha256_hex(
            format!("{experiment_run_identity}:{}", test.test_case_identity.0).as_bytes(),
        );
        let execution_identity = format!("{experiment_run_identity}:execution:{execution_digest}");
        let observation_digest =
            mncs_model::sha256_hex(format!("{execution_identity}:{status}:{verdict}").as_bytes());
        let observation_identity =
            format!("{experiment_run_identity}:observation:{observation_digest}");
        let observed = session.call(
            "mncs.test.suite",
            "observe",
            vec![suite_value.clone(), native_value.clone()],
            &call_options,
        );
        if let Some(value) = returned_value(&observed) {
            suite_value = value.clone();
        } else {
            transport_failure = Some(format!(
                "native suite aggregation rejected {} (status {})",
                test.test_case_identity.0, observed.status
            ));
        }
        let mut test_report = serde_json::json!({
            "id": test.test_case_identity.0,
            "entry": test.name,
            "kind": "unit",
            "source": source_path,
            "verdict": verdict,
            "status": status,
            "request": request,
            "semantic": {
                "declaration_identity": test.declaration_identity,
                "test_case_identity": test.test_case_identity,
                "function_identity": test.function_identity,
                "module": test.module,
                "qualified_name": test.qualified_name,
                "profile": test.profile,
                "signature_identity": callable_reference.signature_identity,
                "semantic_fingerprint": test.semantic_fingerprint,
                "subject_identity": test.subject_identity,
                "subject_fingerprint": test.subject_fingerprint
            },
            "source_span": test.source_span,
            "execution_lineage": {
                "test_case_identity": test.test_case_identity,
                "declaration_identity": test.declaration_identity,
                "function_identity": test.function_identity,
                "module": test.module,
                "subject_identity": test.subject_identity,
                "execution_identity": execution_identity,
                "observation_identity": observation_identity,
                "source": {"path": source_path, "sha256": source_sha256, "span": test.source_span},
                "request": {"schema_version": "0.1", "sha256": request_artifact.as_ref().and_then(|artifact| artifact.get("sha256")), "artifact": request_artifact}
            },
            "callable_invocation": callable_invocation,
            "native_result": native_result,
            "projection": projection,
            "execution": output
        });
        if let Some(artifact) = request_artifact {
            test_report["request_artifact_ref"] = artifact;
        }
        test_reports.push(test_report);
    }
    let suite_summary = native_suite_value(&suite_value);
    let suite_projection_output = session.call(
        "mncs.test.suite",
        "project",
        vec![suite_value.clone()],
        &call_options,
    );
    let suite_projection_value = returned_value(&suite_projection_output).cloned();
    if suite_projection_value.is_none() {
        transport_failure = Some(format!(
            "native suite projection rejected (status {})",
            suite_projection_output.status
        ));
    }
    let suite_projection = suite_projection_value
        .as_ref()
        .map(native_suite_projection)
        .unwrap_or(serde_json::Value::Null);
    let suite_verdict = suite_projection
        .get("verdict")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("UNKNOWN");
    let verdict = if transport_failure.is_some() {
        "UNKNOWN"
    } else {
        suite_verdict
    };
    let classification = if transport_failure.is_some() {
        "infrastructure_failure"
    } else {
        suite_projection
            .get("classification")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unsupported")
    };
    let selection_level = if requested_test_identities.is_empty() && options.filters.is_empty() {
        "repository_canonical"
    } else {
        "changed_item"
    };
    let mut result = serde_json::json!({
        "schema_version": "mncs.test-result/1",
        "protocol_version": 1,
        "id": "mncs-test",
        "provider": "mncs-test",
        "verdict": verdict,
        "classification": classification,
        "failure_class": if transport_failure.is_some() { "infrastructure" } else { "none" },
        "exit_code": 0,
        "run_id": run_identity,
        "scope": {
            "source": source_path,
            "module": inventory.tests.first().map(|test| test.module.clone()),
            "discovery": "compiler-inventory"
        },
        "tests": test_reports,
        "summary": {
            "authority": "native_suite",
            "verdict": verdict,
            "total": suite_summary.get("total").cloned().unwrap_or(serde_json::Value::from(0)),
            "passed": suite_summary.get("passed").cloned().unwrap_or(serde_json::Value::from(0)),
            "failed": suite_summary.get("failed").cloned().unwrap_or(serde_json::Value::from(0)),
            "skipped": suite_summary.get("skipped").cloned().unwrap_or(serde_json::Value::from(0)),
            "unsupported": suite_summary.get("unsupported").cloned().unwrap_or(serde_json::Value::from(0))
        },
        "native_suite_summary": suite_summary,
        "selection": {
            "level": selection_level,
            "selected_test_count": selected.len(),
            "available_test_count": inventory.tests.len(),
            "selected_test_identities": selected_test_identities,
            "filters": options.filters,
            "exact": requested_test_identities
        },
        "execution": {
            "mode": "native-toolchain-embed",
            "canonical_path": true,
            "fallback": false,
            "host_subprocesses": 0,
            "batch_size": selected.len(),
            "native_batch_calls": 1,
            // empty + per-test semantic projection + per-test suite fold +
            // final suite projection; the batch execution is counted
            // separately as native_batch_calls.
            "native_session_calls": 2 + selected.len() * 3,
            "step_budget": options.step_budget,
            "runner_version": env!("CARGO_PKG_VERSION"),
            "run_identity": run_identity,
            "test_case_identities": selected_test_identities,
            "inventory_identity": inventory_identity,
            "artifact_identity": session.artifact_identity(),
            "artifact_sha256": session.digest(),
            "artifact_bytes": artifact_bytes,
            "original_function_count": original_function_count,
            "compiled_function_count": compiled_function_count,
            "backend": session.backend_name(),
            "reused_session": session.reused(),
            "compiler_owned_inventory": true
        },
        "provenance": {
            "runner": {"name": "mncs.test.runner", "language": "mncs", "host": "mncs-toolchain"},
            "source": {"path": source_path, "sha256": source_sha256},
            "inventory_identity": inventory_identity
        },
        "artifacts": request_artifacts,
        "reproduction": {
            "command": format!("mncs test {source_path}"),
            "run_id": run_identity,
            "step_budget": options.step_budget
        }
    });
    if options.artifacts_path.is_some() {
        // Use the admitted backend table, independently of the selected
        // invocation receipts. Omit ordinary helpers from the test contract.
        let bindings: Vec<_> = session
            .callable_bindings()
            .iter()
            .filter(|binding| binding.test_case_identity.is_some())
            .collect();
        result["execution"]["compiler_callable_bindings"] = serde_json::json!({
            "schema_version": "mncs.test-callable-bindings/1",
            "artifact_identity": session.artifact_identity(),
            "callable_bindings": bindings,
        });
    }
    if let Some(obs) = &module_elaboration_cache_observation {
        result["execution"]["module_elaboration_cache"] = serde_json::json!({
            "schema_version": obs.schema_version,
            "reused_module_subjects": obs.reused_module_subjects,
            "linked_module_subjects": obs.linked_module_subjects,
            "invalidated_module_subjects": obs.invalidated_module_subjects,
            "reused_count": obs.reused_module_subjects.len(),
            "linked_count": obs.linked_module_subjects.len(),
            "invalidated_count": obs.invalidated_module_subjects.len(),
            "published_entry_count": obs.published_entry_count,
            "evicted_entry_count": obs.evicted_entry_count,
            "rejected_entry_count": obs.rejected_entry_count
        });
    }
    if let Some(message) = transport_failure {
        result["failure"] =
            serde_json::json!({"class": "infrastructure_failure", "message": message});
    }
    if let Some(plan) = verification_plan {
        result["selection"]["verification_plan"] = plan;
    }
    let exit_code = match verdict {
        "PASS" => 0,
        "FAIL" => 1,
        "UNKNOWN" if options.allow_unsupported => 0,
        "UNKNOWN" => 6,
        _ => 3,
    };
    result["exit_code"] = serde_json::Value::from(exit_code);
    let exit = ExitCode::from(exit_code);
    finish_native_test_output(&result, options, exit)
}

fn project_native_test_program(
    program: Program,
    selected: &[&mncs_compiler::TestInventoryEntry],
) -> Result<(Program, usize), String> {
    use mncs_model::{function_id, BodyOperationKind};

    let program_module = program.module.clone();
    let fn_identity = |function: &mncs_model::Function| {
        function_id(function.identity_namespace(&program_module), &function.name)
    };
    let mut functions_by_identity: BTreeMap<SemanticId, &mncs_model::Function> = BTreeMap::new();
    for function in &program.functions {
        functions_by_identity.insert(fn_identity(function), function);
    }

    let mut pending: Vec<SemanticId> = Vec::with_capacity(selected.len() + 4);
    for test in selected {
        if !functions_by_identity.contains_key(&test.function_identity) {
            return Err(format!(
                "selected test function {} is absent from elaborated program",
                test.function_identity.0
            ));
        }
        pending.push(test.function_identity.clone());
    }
    for (module, name) in [
        ("mncs.test.suite", "empty"),
        ("mncs.test.suite", "observe"),
        ("mncs.test.suite", "project"),
        ("mncs.test.assertions", "project_test"),
    ] {
        let id = function_id(module, name);
        if functions_by_identity.contains_key(&id) {
            pending.push(id);
        }
    }

    let mut metadata_only: BTreeSet<SemanticId> = BTreeSet::new();
    let mut included: BTreeSet<SemanticId> = BTreeSet::new();
    let mut body_closure: BTreeSet<SemanticId> = BTreeSet::new();
    while let Some(identity) = pending.pop() {
        if !body_closure.insert(identity.clone()) {
            continue;
        }
        included.insert(identity.clone());
        metadata_only.remove(&identity);
        let function = functions_by_identity.get(&identity).ok_or_else(|| {
            format!(
                "native test call closure references missing function identity {}",
                identity.0
            )
        })?;
        for record in program
            .generic_specializations
            .iter()
            .filter(|record| record.specialization_function == identity)
        {
            if included.insert(record.generic_function.clone()) {
                metadata_only.insert(record.generic_function.clone());
            }
        }
        let Some(body) = &function.body else {
            continue;
        };
        for block in &body.blocks {
            for operation in &block.operations {
                if let BodyOperationKind::Call { function, .. } = &operation.kind {
                    pending.push(function.clone());
                }
            }
        }
        for iteration in &body.bounded_iterations {
            pending.extend(iteration.callees.iter().cloned());
        }
    }

    let mut projected = program;
    projected.functions.retain_mut(|function| {
        let identity = fn_identity(function);
        if !included.contains(&identity) {
            return false;
        }
        if metadata_only.contains(&identity) && !body_closure.contains(&identity) {
            function.body = None;
        }
        true
    });
    projected.generic_specializations.retain(|record| {
        included.contains(&record.generic_function)
            && included.contains(&record.specialization_function)
    });
    if let Some(table) = projected.binding_table.take() {
        let mut needed_bindings: BTreeSet<SemanticId> = BTreeSet::new();
        for function in &projected.functions {
            for evidence in function
                .evidence
                .iter()
                .filter(|ev| ev.property == mncs_model::STRUCTURAL_DECREASE_PROPERTY)
            {
                if let Some(Ok(claim)) = evidence
                    .artifact
                    .as_deref()
                    .map(mncs_model::parse_structural_decrease_claim)
                {
                    needed_bindings.insert(claim.param_binding);
                    needed_bindings.insert(claim.arg_binding);
                    for link in claim.links {
                        needed_bindings.insert(link.parent_binding);
                        needed_bindings.insert(link.child_binding);
                    }
                }
            }
        }
        if !needed_bindings.is_empty() {
            let retained_bindings: Vec<_> = table
                .bindings
                .into_iter()
                .filter(|binding| needed_bindings.contains(&binding.identity))
                .collect();
            let needed_scopes: BTreeSet<SemanticId> = retained_bindings
                .iter()
                .map(|binding| binding.scope.clone())
                .collect();
            let retained_scopes: Vec<_> = table
                .scopes
                .into_iter()
                .filter(|scope| needed_scopes.contains(&scope.identity))
                .collect();
            let needed_namespaces: BTreeSet<SemanticId> = retained_bindings
                .iter()
                .map(|binding| binding.namespace.clone())
                .chain(retained_scopes.iter().map(|scope| scope.namespace.clone()))
                .collect();
            let retained_namespaces: Vec<_> = table
                .namespaces
                .into_iter()
                .filter(|namespace| needed_namespaces.contains(&namespace.identity))
                .collect();
            projected.binding_table = Some(mncs_model::SemanticBindingTable::new(
                retained_namespaces,
                retained_scopes,
                retained_bindings,
                Vec::new(),
            ));
        }
    }
    let compiled_count = projected.functions.len();
    let validation = projected.validate();
    if !validation.valid {
        let details = validation
            .errors
            .iter()
            .take(5)
            .map(|err| format!("{}: {}", err.code, err.message))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(format!(
            "projected native test closure failed semantic validation: {details}"
        ));
    }
    Ok((projected, compiled_count))
}

fn returned_value(output: &mncs_embed::CallOutput) -> Option<&ExecutionValue> {
    if output.status == "returned" && output.returned.len() == 1 {
        output.returned.first()
    } else {
        None
    }
}

fn record_field<'a>(value: &'a ExecutionValue, name: &str) -> Option<&'a ExecutionValue> {
    match value {
        ExecutionValue::Record { fields, .. } => fields
            .iter()
            .find(|(field, _)| field == name)
            .map(|(_, value)| value),
        _ => None,
    }
}

fn execution_integer(value: &ExecutionValue) -> Option<i128> {
    match value {
        ExecutionValue::Integer { value, .. } => Some(*value),
        _ => None,
    }
}

/// Name-oriented projection for finite values at the external compatibility
/// boundary.  Application policy lives in the MNCS finite type; the host must
/// not decode its discriminant as a second semantic authority.
fn finite_variant_label(value: &ExecutionValue) -> Option<String> {
    match value {
        ExecutionValue::Finite {
            variant_identity, ..
        } => variant_identity
            .0
            .rsplit("::")
            .next()
            .map(ToOwned::to_owned),
        _ => None,
    }
}

fn finite_field_label(value: &ExecutionValue, name: &str) -> Option<String> {
    record_field(value, name).and_then(finite_variant_label)
}

/// Project native semantic decisions for the external compatibility document.
/// The decisions themselves come from mncs.test.assertions; this helper only
/// spells bounded finite values at the JSON boundary.
fn native_test_projection(value: &ExecutionValue) -> serde_json::Value {
    let lower = |name: &str, fallback: &str| {
        finite_field_label(value, name)
            .map(|label| label.to_ascii_lowercase())
            .unwrap_or_else(|| fallback.to_owned())
    };
    let verdict = finite_field_label(value, "verdict")
        .map(|label| label.to_ascii_uppercase())
        .unwrap_or_else(|| "UNKNOWN".to_owned());
    serde_json::json!({
        "status": lower("status", "infrastructure_failure"),
        "classification": lower("classification", "infrastructure_failure"),
        "verdict": verdict,
        "failure_kind": lower("failure_kind", "infrastructure_failure")
    })
}

/// Project the native suite decision without reconstructing its meaning from
/// counters in the host.  Counter values remain an external representation of
/// the SuiteSummary record; the verdict/classification are native projections.
fn native_suite_projection(value: &ExecutionValue) -> serde_json::Value {
    let lower = |name: &str, fallback: &str| {
        finite_field_label(value, name)
            .map(|label| label.to_ascii_lowercase())
            .unwrap_or_else(|| fallback.to_owned())
    };
    let verdict = finite_field_label(value, "verdict")
        .map(|label| label.to_ascii_uppercase())
        .unwrap_or_else(|| "UNKNOWN".to_owned());
    serde_json::json!({
        "status": lower("status", "unsupported"),
        "classification": lower("classification", "unsupported"),
        "verdict": verdict
    })
}

fn native_test_value(value: &ExecutionValue) -> serde_json::Value {
    let verdict_code = record_field(value, "verdict_code")
        .and_then(execution_integer)
        .unwrap_or_default();
    let failure_code = record_field(value, "failure_code")
        .and_then(execution_integer)
        .unwrap_or(0);
    let failure_kind_code = record_field(value, "failure_kind")
        .and_then(|value| match value {
            ExecutionValue::Finite { discriminant, .. } => Some(i128::from(*discriminant)),
            _ => None,
        })
        .unwrap_or_default();
    let verdict = finite_variant_label(record_field(value, "verdict").unwrap_or(value))
        .unwrap_or_else(|| "UNKNOWN".to_owned())
        .to_ascii_uppercase();
    let failure_kind = finite_variant_label(record_field(value, "failure_kind").unwrap_or(value))
        .unwrap_or_else(|| "unknown".to_owned())
        .to_ascii_lowercase();
    let integer = |name: &str| {
        record_field(value, name)
            .and_then(execution_integer)
            .map(|number| serde_json::Value::from(number as i64))
            .unwrap_or(serde_json::Value::Null)
    };
    serde_json::json!({
        "authority": "native_suite",
        "verdict": verdict,
        "verdict_code": verdict_code,
        "failure_kind": failure_kind,
        "failure_kind_code": failure_kind_code,
        "failure_code": failure_code,
        "assertions": integer("assertions"),
        "failures": integer("failures"),
        "expected": integer("expected"),
        "actual": integer("actual"),
        "assertion_code": integer("assertion_code")
    })
}

fn native_suite_value(value: &ExecutionValue) -> serde_json::Value {
    let verdict_code = record_field(value, "verdict_code")
        .and_then(execution_integer)
        .unwrap_or(3);
    let verdict = finite_variant_label(record_field(value, "verdict").unwrap_or(value))
        .unwrap_or_else(|| "UNKNOWN".to_owned())
        .to_ascii_uppercase();
    let integer = |name: &str| {
        record_field(value, name)
            .and_then(execution_integer)
            .map(|number| serde_json::Value::from(number as u64))
            .unwrap_or(serde_json::Value::from(0u64))
    };
    serde_json::json!({
        "verdict": verdict,
        "verdict_code": verdict_code,
        "total": integer("total"),
        "passed": integer("passed"),
        "failed": integer("failed"),
        "skipped": integer("skipped"),
        "unsupported": integer("unsupported"),
        "assertion_failures": integer("assertion_failures"),
        "setup_failures": integer("setup_failures"),
        "compile_failures": integer("compile_failures"),
        "runtime_failures": integer("runtime_failures"),
        "timeout_failures": integer("timeout_failures"),
        "infrastructure_failures": integer("infrastructure_failures"),
        "assertion_count": integer("assertion_count"),
        "failure_count": integer("failure_count")
    })
}

fn finish_native_test_output(
    result: &serde_json::Value,
    options: &NativeTestOptions,
    exit: ExitCode,
) -> ExitCode {
    let bytes = serde_json::to_vec_pretty(result).unwrap_or_else(|_| b"{}".to_vec());
    if let Some(path) = &options.result_path {
        if let Err(error) = write_native_test_file(path, &bytes) {
            eprintln!("error: unable to write native test result {path:?}: {error}");
            return ExitCode::from(3);
        }
    }
    let digest = mncs_model::sha256_hex(&bytes);
    let verdict = result
        .get("verdict")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("UNKNOWN");
    let check = serde_json::json!({
        "schema_version": "mncs.check-result/1",
        "id": "mncs-test",
        "provider": "mncs-test",
        "verdict": verdict,
        "scope": "mncs-test",
        "claim": "selected compiler-inventoried MNCS tests were executed through the native suite",
        "summary": format!("native mncs-test {verdict} for compiler-inventoried selection"),
        "contract_revision": "mncs.test-result/1",
        "producer_revision": "mncs-test-native-runner-v1",
        "digest": digest,
        "result_ref": {
            "schema_version": "mncs.test-result/1",
            "sha256": digest,
            "path": options.result_path.as_ref().map(|path| path.to_string_lossy().to_string())
        },
        "references": [{
            "kind": "mncs-test-result",
            "producer": "mncs-test",
            "contract_revision": "mncs.test-result/1",
            "authority": "mncs.test.suite",
            "authority_status": verdict,
            "digest": digest
        }],
        "selection": result.get("selection").cloned().unwrap_or(serde_json::Value::Null),
        "execution": result.get("execution").cloned().unwrap_or(serde_json::Value::Null)
    });
    if let Some(path) = &options.check_result_path {
        match serde_json::to_vec_pretty(&check) {
            Ok(bytes) => {
                if let Err(error) = write_native_test_file(path, &bytes) {
                    eprintln!("error: unable to write native test check result {path:?}: {error}");
                    return ExitCode::from(3);
                }
            }
            Err(error) => {
                eprintln!("error: unable to serialize native test check result: {error}");
                return ExitCode::from(3);
            }
        }
    }
    if let Some(directory) = &options.artifacts_path {
        if let Err(error) = fs::create_dir_all(directory)
            .and_then(|_| fs::write(directory.join("native-test-result.json"), &bytes))
        {
            eprintln!("error: unable to write native test artifact {directory:?}: {error}");
            return ExitCode::from(3);
        }
    }
    if options.format == "text" {
        println!("native mncs-test: {verdict}");
        if let Some(selection) = result.get("selection") {
            println!("selection: {selection}");
        }
    } else {
        println!("{}", String::from_utf8_lossy(&bytes));
    }
    exit
}

fn one_manifest_command<I>(args: I, command: fn(&str) -> ExitCode) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    let Some(path) = args.next() else {
        eprintln!("error: command requires a manifest path");
        print_usage();
        return ExitCode::from(2);
    };
    if args.next().is_some() {
        eprintln!("error: unexpected additional arguments");
        return ExitCode::from(2);
    }
    command(&path)
}

fn two_manifest_command<I>(args: I, command: fn(&str, &str) -> ExitCode) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    let (Some(before), Some(after)) = (args.next(), args.next()) else {
        eprintln!("error: command requires before and after manifest paths");
        print_usage();
        return ExitCode::from(2);
    };
    if args.next().is_some() {
        eprintln!("error: unexpected additional arguments");
        return ExitCode::from(2);
    }
    command(&before, &after)
}

fn two_path_command<I>(args: I, command: fn(&str, &str) -> ExitCode) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    two_manifest_command(args, command)
}

fn read_valid_program(path: &str) -> Result<Program, ExitCode> {
    let program = load_program(path)?;
    let report = program.validate();
    if !report.valid {
        if !print_json(&report) {
            return Err(ExitCode::from(2));
        }
        return Err(ExitCode::FAILURE);
    }
    Ok(program)
}

fn canonicalize(path: &str) -> ExitCode {
    let program = match read_valid_program(path) {
        Ok(program) => program,
        Err(code) => return code,
    };
    match program.canonical_form() {
        Ok(form) if print_json(&form) => ExitCode::SUCCESS,
        Ok(_) | Err(_) => {
            eprintln!("error: unable to create canonical representation");
            ExitCode::from(2)
        }
    }
}

fn identity(path: &str) -> ExitCode {
    let program = match read_valid_program(path) {
        Ok(program) => program,
        Err(code) => return code,
    };
    if print_json(&program.semantic_identities()) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    }
}

fn graph(path: &str) -> ExitCode {
    let program = match read_valid_program(path) {
        Ok(program) => program,
        Err(code) => return code,
    };
    match program.semantic_graph() {
        Ok(graph) if print_json(&graph) => ExitCode::SUCCESS,
        Ok(_) | Err(_) => {
            eprintln!("error: unable to construct semantic graph");
            ExitCode::from(2)
        }
    }
}

fn evidence_manifest(path: &str) -> ExitCode {
    let program = match read_valid_program(path) {
        Ok(program) => program,
        Err(code) => return code,
    };
    match program.evidence_manifest() {
        Ok(manifest) if print_json(&manifest) => ExitCode::SUCCESS,
        Ok(_) | Err(_) => {
            eprintln!("error: unable to construct evidence manifest");
            ExitCode::from(2)
        }
    }
}

fn ir(path: &str) -> ExitCode {
    let program = match read_valid_program(path) {
        Ok(program) => program,
        Err(code) => return code,
    };
    match program.lower_to_ir() {
        Ok(ir) if print_json(&ir) => ExitCode::SUCCESS,
        Ok(_) | Err(_) => {
            eprintln!("error: unable to lower manifest to high-level IR");
            ExitCode::from(2)
        }
    }
}

fn ssa(path: &str) -> ExitCode {
    let program = match read_valid_program(path) {
        Ok(program) => program,
        Err(code) => return code,
    };
    match program.lower_to_ssa() {
        Ok(ssa) if print_json(&ssa) => ExitCode::SUCCESS,
        Ok(_) | Err(_) => {
            eprintln!("error: unable to lower manifest to validated SSA");
            ExitCode::FAILURE
        }
    }
}

fn obligations(path: &str) -> ExitCode {
    let program = match read_valid_program(path) {
        Ok(program) => program,
        Err(code) => return code,
    };
    if print_json(&program.generate_obligations()) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    }
}

fn verify(path: &str) -> ExitCode {
    let program = match read_valid_program(path) {
        Ok(program) => program,
        Err(code) => return code,
    };
    let results = program.verify_obligations(&DeterministicVerifier::default());
    let failed = results
        .iter()
        .any(|result| result.status == ObligationStatus::Fail);
    let unresolved = results
        .iter()
        .any(|result| result.status == ObligationStatus::Unknown);
    if !print_json(&results) {
        ExitCode::from(2)
    } else if failed || unresolved {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

#[derive(Debug, Serialize)]
struct BodyReport {
    schema_version: String,
    functions: Vec<BodyFunctionReport>,
}

#[derive(Debug, Serialize)]
struct BodyFunctionReport {
    name: String,
    identity: SemanticId,
    fingerprint: String,
    cfg: mncs_model::Cfg,
    body: FunctionBody,
}

#[derive(Debug, Serialize)]
struct SourceStudyCommandReport {
    #[serde(flatten)]
    study: CompilationStudyResult,
    module_resolutions: Vec<ModuleResolution>,
    binding_table: Option<mncs_model::SemanticBindingTable>,
    name_resolutions: mncs_compiler::NameResolutionIndex,
}

fn body(path: &str) -> ExitCode {
    let program = match read_valid_program(path) {
        Ok(program) => program,
        Err(code) => return code,
    };
    let mut functions = Vec::new();
    for function in &program.functions {
        if let Some(body) = &function.body {
            let namespace = function.identity_namespace(&program.module);
            functions.push(BodyFunctionReport {
                name: function.name.clone(),
                identity: body.identity(namespace, &function.name),
                fingerprint: body.fingerprint().expect("canonical body"),
                cfg: mncs_model::Cfg::from_body(body, body.identity(namespace, &function.name)),
                body: body.clone(),
            });
        }
    }
    if print_json(&BodyReport {
        schema_version: "0.2".to_owned(),
        functions,
    }) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    }
}

fn trace(path: &str) -> ExitCode {
    let program = match read_valid_program(path) {
        Ok(program) => program,
        Err(code) => return code,
    };
    match program.lower_to_ir() {
        Ok(ir) if print_json(&ir.trace) => ExitCode::SUCCESS,
        Ok(_) | Err(_) => {
            eprintln!("error: unable to lower manifest for trace emission");
            ExitCode::from(2)
        }
    }
}

fn verifier_request(path: &str) -> ExitCode {
    let program = match read_valid_program(path) {
        Ok(program) => program,
        Err(code) => return code,
    };
    if print_json(&program.verifier_requests()) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    }
}

fn execution_command<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    let (Some(program_path), Some(request_path)) = (args.next(), args.next()) else {
        eprintln!("error: execute requires a program and execution request path");
        print_usage();
        return ExitCode::from(2);
    };
    if args.next().is_some() {
        eprintln!("error: unexpected additional arguments");
        return ExitCode::from(2);
    }
    let request_input = match read_source(&request_path) {
        Ok(input) => input,
        Err(code) => return code,
    };
    let (request, typed_arguments, expected_interface_identity) =
        match decode_execution_request(&request_input) {
            Ok(request) => request,
            Err(error) => {
                eprintln!("error: invalid execution request: {error}");
                return ExitCode::from(2);
            }
        };
    // P1-013: a request naming a generic instantiation seeds its
    // compilation, so direct `execute` invokes generics with no corpus.
    let program =
        match read_program_for_execution_with_seeds(&program_path, &request_seeds(&request)) {
            Ok(program) => program,
            Err(code) => return code,
        };
    if let Err(error) =
        verify_expected_interface_identity(&program, expected_interface_identity.as_deref())
    {
        eprintln!("error: typed execution request rejected: {error}");
        return ExitCode::from(2);
    }
    let request = match resolve_typed_request(&program, request, &typed_arguments) {
        Ok(request) => request,
        Err(error) => {
            eprintln!("error: typed execution request rejected: {error}");
            return ExitCode::from(2);
        }
    };
    let result = execute_with_policy(&program, &request);
    let status = result.status;
    if !print_json(&result) {
        ExitCode::from(2)
    } else {
        execution_status_code(status)
    }
}

#[derive(Debug, Serialize)]
struct ObservationCommandReport {
    schema_version: String,
    execution: mncs_model::ExecutionResult,
    observation: mncs_model::ExecutionObservationStream,
    #[serde(skip_serializing_if = "Option::is_none")]
    validation: Option<mncs_model::ValidationReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_map: Option<mncs_compiler::ExecutionSourceMap>,
}

struct ExecutionProgramBundle {
    program: Program,
    validation: mncs_model::ValidationReport,
    source_map: Option<mncs_compiler::ExecutionSourceMap>,
}

fn observation_command<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    let (Some(program_path), Some(request_path)) = (args.next(), args.next()) else {
        eprintln!("error: observe requires a program and execution request path");
        print_usage();
        return ExitCode::from(2);
    };
    let mut capture = ObservationCapturePolicy::FailureOnly;
    let mut max_events = 256_usize;
    let mut max_values = 128_usize;
    let mut max_value_bytes = 4096_usize;
    let mut include_frames = true;
    let mut include_effects = true;
    let mut selected_operations = BTreeSet::new();
    while let Some(option) = args.next() {
        match option.as_str() {
            "--capture" => {
                let Some(value) = args.next() else {
                    eprintln!("error: --capture requires none, failure-only, selected, bounded, or diagnostic");
                    return ExitCode::from(2);
                };
                capture = match value.as_str() {
                    "none" => ObservationCapturePolicy::None,
                    "failure-only" => ObservationCapturePolicy::FailureOnly,
                    "selected" => ObservationCapturePolicy::Selected,
                    "bounded" => ObservationCapturePolicy::Bounded,
                    "diagnostic" => ObservationCapturePolicy::Diagnostic,
                    other => {
                        eprintln!("error: unsupported observation capture policy {other:?}");
                        return ExitCode::from(2);
                    }
                };
            }
            "--max-events" => {
                let Some(value) = args.next() else {
                    eprintln!("error: --max-events requires a non-negative integer");
                    return ExitCode::from(2);
                };
                max_events = match value.parse() {
                    Ok(value) => value,
                    Err(_) => {
                        eprintln!("error: invalid --max-events value {value:?}");
                        return ExitCode::from(2);
                    }
                };
            }
            "--max-values" => {
                let Some(value) = args.next() else {
                    eprintln!("error: --max-values requires a non-negative integer");
                    return ExitCode::from(2);
                };
                max_values = match value.parse() {
                    Ok(value) => value,
                    Err(_) => {
                        eprintln!("error: invalid --max-values value {value:?}");
                        return ExitCode::from(2);
                    }
                };
            }
            "--max-value-bytes" => {
                let Some(value) = args.next() else {
                    eprintln!("error: --max-value-bytes requires a non-negative integer");
                    return ExitCode::from(2);
                };
                max_value_bytes = match value.parse() {
                    Ok(value) => value,
                    Err(_) => {
                        eprintln!("error: invalid --max-value-bytes value {value:?}");
                        return ExitCode::from(2);
                    }
                };
            }
            "--no-frames" => include_frames = false,
            "--no-effects" => include_effects = false,
            "--operation" => {
                let Some(value) = args.next() else {
                    eprintln!("error: --operation requires a semantic operation identity");
                    return ExitCode::from(2);
                };
                selected_operations.insert(SemanticId(value));
            }
            other => {
                eprintln!("error: unknown observe option {other:?}");
                return ExitCode::from(2);
            }
        }
    }
    let request: ExecutionRequest = match read_json(&request_path) {
        Ok(request) => request,
        Err(code) => return code,
    };
    let bundle = match read_execution_program_bundle(&program_path, &request_seeds(&request)) {
        Ok(bundle) => bundle,
        Err(code) => return code,
    };
    let policy = ExecutionObservationPolicy {
        schema_version: mncs_model::EXECUTION_OBSERVATION_POLICY_SCHEMA_VERSION.to_owned(),
        capture,
        max_events,
        max_values,
        max_value_bytes,
        include_frames,
        include_effects,
        selected_operations,
    };
    let observed: ObservedExecutionResult = execute_observed(&bundle.program, &request, &policy);
    let status = observed.execution.status;
    if !print_json(&ObservationCommandReport {
        schema_version: OBSERVED_EXECUTION_COMMAND_SCHEMA_VERSION.to_owned(),
        execution: observed.execution,
        observation: observed.observation,
        validation: Some(bundle.validation),
        source_map: bundle.source_map,
    }) {
        ExitCode::from(2)
    } else {
        execution_status_code(status)
    }
}

fn read_execution_program_bundle(
    path: &str,
    seeds: &[mncs_model::HostGenericSeedRequest],
) -> Result<ExecutionProgramBundle, ExitCode> {
    if Path::new(path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("mncs"))
    {
        let source = read_source(path)?;
        let envelope = SourceEnvelope::new(
            SourceArtifactKind::Program,
            path.to_owned(),
            SourceOrigin {
                kind: SourceOriginKind::Path,
                locator: Some(path.to_owned()),
            },
            source,
        );
        let resolver = FileModuleResolver::with_libraries(path);
        let front_end = ReferenceCompiler::default()
            .front_end_with_resolver_and_seeds(envelope, &resolver, seeds);
        let diagnostics = front_end.diagnostics.clone();
        let valid = front_end.is_valid();
        let source_map = front_end.execution_source_map.clone();
        let validation =
            front_end
                .validation
                .clone()
                .unwrap_or_else(|| mncs_model::ValidationReport {
                    valid: false,
                    errors: Vec::new(),
                    warnings: Vec::new(),
                    summary: mncs_model::ValidationSummary {
                        modules: 0,
                        functions: 0,
                        contracts: 0,
                        effects: 0,
                        evidence_claims: 0,
                        assumptions: 0,
                    },
                });
        let program = front_end.program;
        match program.filter(|_| valid) {
            Some(program) => Ok(ExecutionProgramBundle {
                program,
                validation,
                source_map,
            }),
            None => {
                let _ = print_json(&diagnostics);
                Err(ExitCode::from(2))
            }
        }
    } else {
        let program = read_program_for_execution_with_seeds(path, seeds)?;
        let validation = program.validate();
        Ok(ExecutionProgramBundle {
            program,
            validation,
            source_map: None,
        })
    }
}

fn execution_compare_command<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    let (Some(baseline_path), Some(candidate_path), Some(corpus_path)) =
        (args.next(), args.next(), args.next())
    else {
        eprintln!("error: compare-execution requires baseline, candidate, and corpus paths");
        print_usage();
        return ExitCode::from(2);
    };
    if args.next().is_some() {
        eprintln!("error: unexpected additional arguments");
        return ExitCode::from(2);
    }
    let corpus_input = match read_source(&corpus_path) {
        Ok(input) => input,
        Err(code) => return code,
    };
    let corpus: ExecutionCorpus = match serde_json::from_str(&corpus_input) {
        Ok(corpus) => corpus,
        Err(error) => {
            eprintln!("error: invalid execution corpus: {error}");
            return ExitCode::from(2);
        }
    };
    // P1-013: both sides compile with the corpus-named instantiations so
    // generic entrypoints compare instead of failing closed.
    let seeds = mncs_model::host_seed_requests(&corpus);
    let baseline = match read_program_for_execution_with_seeds(&baseline_path, &seeds) {
        Ok(program) => program,
        Err(code) => return code,
    };
    let candidate = match read_program_for_execution_with_seeds(&candidate_path, &seeds) {
        Ok(program) => program,
        Err(code) => return code,
    };
    let report: ExecutionComparison = compare_execution(&baseline, &candidate, &corpus);
    let status = report.status;
    if !print_json(&report) {
        ExitCode::from(2)
    } else {
        match status {
            ComparisonStatus::EquivalentOverCorpus => ExitCode::SUCCESS,
            ComparisonStatus::MismatchDetected => ExitCode::FAILURE,
            ComparisonStatus::InvalidInput => ExitCode::from(2),
        }
    }
}

fn ssa_execution_command<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    let (Some(program_path), Some(request_path)) = (args.next(), args.next()) else {
        eprintln!("error: execute-ssa requires a program and execution request path");
        print_usage();
        return ExitCode::from(2);
    };
    if args.next().is_some() {
        eprintln!("error: unexpected additional arguments");
        return ExitCode::from(2);
    }
    let request_input = match read_source(&request_path) {
        Ok(input) => input,
        Err(code) => return code,
    };
    let (request, typed_arguments, expected_interface_identity) =
        match decode_execution_request(&request_input) {
            Ok(request) => request,
            Err(error) => {
                eprintln!("error: invalid execution request: {error}");
                return ExitCode::from(2);
            }
        };
    // P1-013: like `execute` above, a generic SSA target seeds its
    // own compilation from the request.
    let program =
        match read_program_for_execution_with_seeds(&program_path, &request_seeds(&request)) {
            Ok(program) => program,
            Err(code) => return code,
        };
    if let Err(error) =
        verify_expected_interface_identity(&program, expected_interface_identity.as_deref())
    {
        eprintln!("error: typed execution request rejected: {error}");
        return ExitCode::from(2);
    }
    let request = match resolve_typed_request(&program, request, &typed_arguments) {
        Ok(request) => request,
        Err(error) => {
            eprintln!("error: typed execution request rejected: {error}");
            return ExitCode::from(2);
        }
    };
    let result = execute_ssa(&program, &request);
    let status = result.status;
    if !print_json(&result) {
        ExitCode::from(2)
    } else {
        execution_status_code(status)
    }
}

fn lowering_execution_command<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    let (Some(program_path), Some(corpus_path)) = (args.next(), args.next()) else {
        eprintln!("error: check-lowering-execution requires a program and corpus path");
        print_usage();
        return ExitCode::from(2);
    };
    if args.next().is_some() {
        eprintln!("error: unexpected additional arguments");
        return ExitCode::from(2);
    }
    let corpus_input = match read_source(&corpus_path) {
        Ok(input) => input,
        Err(code) => return code,
    };
    let corpus: ExecutionCorpus = match serde_json::from_str(&corpus_input) {
        Ok(corpus) => corpus,
        Err(error) => {
            eprintln!("error: invalid execution corpus: {error}");
            return ExitCode::from(2);
        }
    };
    // P1-013: the program compiles with the corpus-named instantiations
    // so body and SSA agree on generic entrypoints instead of refusing.
    let seeds = mncs_model::host_seed_requests(&corpus);
    let program = match read_program_for_execution_with_seeds(&program_path, &seeds) {
        Ok(program) => program,
        Err(code) => return code,
    };
    let report: LoweringExecutionComparison = compare_body_and_ssa(&program, &corpus);
    let status = report.status;
    if !print_json(&report) {
        ExitCode::from(2)
    } else {
        match status {
            LoweringExecutionStatus::ConsistentOverCorpus => ExitCode::SUCCESS,
            LoweringExecutionStatus::MismatchDetected | LoweringExecutionStatus::Unsupported => {
                ExitCode::FAILURE
            }
            LoweringExecutionStatus::InvalidInput => ExitCode::from(2),
        }
    }
}

#[derive(Debug)]
struct CompileOptions {
    program_path: String,
    emit: BTreeSet<ArtifactRepresentation>,
    /// Production compilation excludes first-class test declarations unless
    /// the caller opts into a test artifact explicitly.
    include_tests: bool,
    output_dir: Option<PathBuf>,
    /// Suppress the large JSON result on stdout after a completed compilation.
    /// For unresolved results, suppression requires also omitting result.json.
    /// Failed results always remain machine-readable.
    quiet: bool,
    /// Omit the duplicate result.json when a caller only consumes emitted
    /// artifacts such as backend.json.
    omit_result: bool,
    target: Option<TargetContractRef>,
    kernel_entries: Vec<String>,
    proof_artifacts: Vec<String>,
    proof_operation: Option<String>,
    /// Optional execution corpus whose generic-instantiation requests
    /// seed the compilation (P1-013/P2-003), so frozen artifacts emitted
    /// here serve the same generic entrypoints `experiment run` serves.
    corpus: Option<PathBuf>,
}

fn valid_kernel_entry(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-')
}

fn compile_command<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let options = match parse_compile_options(args) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("error: {message}");
            print_usage();
            return ExitCode::from(2);
        }
    };
    // P1-013: an optional corpus seeds the compilation with its
    // generic-instantiation requests, so the emitted (possibly frozen)
    // artifact serves the same entrypoints `experiment run` serves.
    // Seed-free compiles load exactly as before.
    let seeds = match &options.corpus {
        None => Vec::new(),
        Some(corpus_path) => {
            let corpus = match read_json::<ExecutionCorpus>(corpus_path.to_string_lossy().as_ref())
            {
                Ok(corpus) => corpus,
                Err(code) => return code,
            };
            mncs_model::host_seed_requests(&corpus)
        }
    };
    let program = match load_program_with_seeds(&options.program_path, &seeds) {
        Ok(program) => program,
        Err(code) => return code,
    };
    let program = if options.include_tests {
        program
    } else {
        program.without_tests()
    };
    let compiler = ReferenceCompiler::default();
    // Explicit kernel entries are recorded on the backend configuration
    // before the request identity is computed, so CMP002 sees consistent
    // contents. `--entry` was already validated against the PTX64 target.
    let request = if options.kernel_entries.is_empty() {
        compiler.request_for_program(&program, options.emit, options.target)
    } else {
        compiler.request_for_program_with_entry(
            &program,
            options.emit,
            options.target,
            &options.kernel_entries,
        )
    };
    // Proof ingestion (RFC 0007 tranche 0.2): host reads artifact files
    // (transport only); semantic admission executes inside
    // compile_with_proofs. Any refusal fails the compilation loudly.
    let result = if options.proof_artifacts.is_empty() {
        compiler.compile(request, &program)
    } else {
        let mut inputs = Vec::with_capacity(options.proof_artifacts.len());
        for path in &options.proof_artifacts {
            match std::fs::read_to_string(path) {
                Ok(artifact_json) => inputs.push(mncs_compiler::CompilerProofInput {
                    artifact_json,
                    operation: options.proof_operation.clone(),
                }),
                Err(error) => {
                    eprintln!("error: unable to read proof artifact {path:?}: {error}");
                    return ExitCode::from(2);
                }
            }
        }
        let library_roots = mncs_compiler::admission_library_roots(&[]);
        compiler.compile_with_proofs(request, &program, &inputs, &library_roots)
    };
    if let Some(output_dir) = &options.output_dir {
        if let Err(error) = write_compilation_outputs(output_dir, &result, options.omit_result) {
            eprintln!(
                "error: unable to write compiler artifacts to {:?}: {error}",
                output_dir
            );
            return ExitCode::from(2);
        }
    }
    let status = result.status;
    if options.quiet
        && (status == CompilationStatus::Completed
            || (options.omit_result
                && status == CompilationStatus::CompletedWithUnresolvedObligations))
    {
        return ExitCode::SUCCESS;
    }
    if !print_json(&result) {
        ExitCode::from(2)
    } else if status == CompilationStatus::Failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

#[derive(Debug, Serialize)]
struct LanguageOwnedAbi {
    schema_version: String,
    host_abi_version: String,
    typed_call_schema_version: String,
    interface_identity: String,
    source_artifact_identity: String,
    module: String,
    semantic_fingerprint: Option<String>,
    functions: BTreeMap<String, mncs_codegen::LanguageOwnedFunctionAbi>,
    composites: BTreeMap<String, mncs_model::BackendValueContract>,
}

fn abi_command<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    let Some(source_path) = args.next() else {
        eprintln!("error: abi requires an MNCS source or semantic program path");
        print_usage();
        return ExitCode::from(2);
    };
    if args.next().is_some() {
        eprintln!("error: unexpected abi arguments");
        return ExitCode::from(2);
    }
    let source = match read_source(&source_path) {
        Ok(source) => source,
        Err(code) => return code,
    };
    let envelope = SourceEnvelope::new(
        SourceArtifactKind::Program,
        source_path.clone(),
        SourceOrigin {
            kind: SourceOriginKind::Path,
            locator: Some(source_path.clone()),
        },
        source,
    );
    let compiler = ReferenceCompiler::default();
    let program = if Path::new(&source_path)
        .extension()
        .is_some_and(|extension| extension == "json")
    {
        match Program::from_json(&envelope.text) {
            Ok(program) => program,
            Err(error) => {
                eprintln!("error: invalid canonical semantic JSON ABI source: {error}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        let resolver = FileModuleResolver::with_libraries(&source_path);
        let front_end = compiler.front_end_with_resolver(envelope.clone(), &resolver);
        let Some(program) = front_end.program.clone().filter(|_| front_end.is_valid()) else {
            let _ = print_json(&front_end);
            return ExitCode::FAILURE;
        };
        program
    };
    let report = program.validate();
    if !report.valid {
        let _ = print_json(&report);
        return ExitCode::FAILURE;
    }
    let (functions, composites) = mncs_codegen::language_owned_abi_contracts(&program);
    let host_abi_version = mncs_codegen::HOST_ABI_VERSION.to_owned();
    let typed_call_schema_version = mncs_codegen::TYPED_CALL_SCHEMA_VERSION.to_owned();
    let interface_identity = mncs_codegen::language_owned_interface_identity(&program);
    let abi = LanguageOwnedAbi {
        schema_version: "0.1".to_owned(),
        host_abi_version,
        typed_call_schema_version,
        interface_identity,
        source_artifact_identity: envelope.identity,
        module: program.module.clone(),
        semantic_fingerprint: program.content_fingerprint().ok(),
        functions,
        composites,
    };
    if print_json(&abi) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    }
}

fn compiler_study_command<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    let Some(program_path) = args.next() else {
        eprintln!("error: compiler-study requires a semantic program path");
        print_usage();
        return ExitCode::from(2);
    };
    let mut node_identity = "local-node".to_owned();
    let mut target_name = None;
    let mut family_reference = false;
    while let Some(option) = args.next() {
        match option.as_str() {
            "--node-id" => {
                let Some(value) = args.next() else {
                    eprintln!("error: --node-id requires a value");
                    return ExitCode::from(2);
                };
                node_identity = value;
            }
            "--target" => {
                let Some(value) = args.next() else {
                    eprintln!("error: --target requires a target-contract candidate");
                    return ExitCode::from(2);
                };
                target_name = Some(value);
            }
            "--family-reference" => family_reference = true,
            other => {
                eprintln!("error: unknown compiler-study option {other:?}");
                return ExitCode::from(2);
            }
        }
    }
    let program = match read_program_unvalidated(&program_path) {
        Ok(program) => program,
        Err(code) => return code,
    };
    let compiler = ReferenceCompiler::default();
    let target = target_name.map(unevidenced_target);
    let mut emit = [
        ArtifactRepresentation::Semantic,
        ArtifactRepresentation::Hir,
        ArtifactRepresentation::Ssa,
        ArtifactRepresentation::EvidenceBundle,
    ]
    .into_iter()
    .collect::<BTreeSet<_>>();
    if target.is_some() {
        emit.insert(ArtifactRepresentation::TargetLoweringPlan);
    }
    if target.as_ref().is_some_and(target_has_backend_adapter) {
        emit.insert(ArtifactRepresentation::BackendArtifact);
    }
    let request = compiler.request_for_program(&program, emit, target);
    let study =
        CompilationStudyRequest::new(native_node_profile(node_identity), request, Vec::new());
    let result = compiler.run_study(study, &program);
    let failed = result.diagnostics.iter().any(|diagnostic| {
        diagnostic.kind == mncs_model::CompilerDiagnosticKind::SemanticInvalidity
    });
    let printed = if family_reference {
        print_json(&result.family_reference())
    } else {
        print_json(&result)
    };
    if !printed {
        ExitCode::from(2)
    } else if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn source_study_command<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    let Some(source_path) = args.next() else {
        eprintln!("error: source-study requires an MNCS source path");
        return ExitCode::from(2);
    };
    let mut node_identity = "local-source-node".to_owned();
    while let Some(option) = args.next() {
        match option.as_str() {
            "--node-id" => {
                let Some(value) = args.next() else {
                    eprintln!("error: --node-id requires a value");
                    return ExitCode::from(2);
                };
                node_identity = value;
            }
            other => {
                eprintln!("error: unknown source-study option {other:?}");
                return ExitCode::from(2);
            }
        }
    }
    let source = match read_source(&source_path) {
        Ok(source) => source,
        Err(code) => return code,
    };
    let envelope = SourceEnvelope::new(
        SourceArtifactKind::Program,
        source_path.clone(),
        SourceOrigin {
            kind: SourceOriginKind::Path,
            locator: Some(source_path.clone()),
        },
        source,
    );
    let resolver = FileModuleResolver::with_libraries(source_path.as_str());
    let output = ReferenceCompiler::default().run_source_study_with_resolver(
        envelope,
        native_node_profile(node_identity.as_str()),
        &resolver,
    );
    let front_end = output.front_end;
    match output.study {
        Some(study) => {
            if print_json(&SourceStudyCommandReport {
                study,
                module_resolutions: front_end.module_resolutions,
                binding_table: front_end.binding_table,
                name_resolutions: front_end.name_resolutions,
            }) {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(2)
            }
        }
        None => {
            if print_json(&front_end) {
                ExitCode::FAILURE
            } else {
                ExitCode::from(2)
            }
        }
    }
}

#[derive(Debug)]
struct ExperimentOptions {
    source_path: String,
    backend: String,
    corpus_path: String,
    output_dir: Option<PathBuf>,
    node_identity: String,
    validation_profile: Option<String>,
    /// Explicit host-read grants (`capability=path`), each realized as a
    /// bounded copy for the named capability. Empty by default: no ambient
    /// filesystem access exists without a grant.
    grants: Vec<(String, String)>,
    /// Explicit wall-clock grants (`capability`), one per capability
    /// allowed to observe the host clock via `clock_read()`. No file
    /// backs them: the grant names the authority, and the executor
    /// observes epoch milliseconds from its own clock. Empty by default.
    time_grants: Vec<String>,
    /// Explicit verify-only crypto grants (`capability`), one per
    /// capability allowed to run `sha256_digest()`/`ed25519_verify()`.
    /// No file backs them and no secrets cross: the grant names the
    /// authority, and realization is a pure function of the operand
    /// views through audited primitives. Empty by default.
    crypto_grants: Vec<String>,
    /// Explicit storage-append grants (`capability=path`), one per
    /// capability allowed to append bounded byte views via
    /// `host_write()`. The path is created when absent and only
    /// appended to, never read back or truncated. Empty by default: no
    /// ambient filesystem access exists without a grant.
    write_grants: Vec<(String, String)>,
    /// Explicit filesystem-root grants (`capability=root-path`), one per
    /// capability allowed to enumerate and chunk-read the granted tree
    /// via the `fs_*` intrinsics. The root is canonicalized at
    /// realization; traversal outside it is impossible by construction.
    /// Empty by default: no ambient filesystem access exists.
    fs_grants: Vec<(String, String)>,
}

/// A `--grant-time` capability as a byte-less host grant. Time has no
/// file to copy; the grant carries the operator's explicit authorization
/// for the named capability, matched exactly like read grants at
/// realization. Wall-clock trust stays at the host boundary.
fn time_host_grant(capability: &str) -> HostGrant {
    HostGrant {
        capability: capability.to_owned(),
        locator: "host-clock".to_owned(),
        bytes: Vec::new(),
    }
}

/// A `--grant-crypto` capability as a byte-less host grant. Crypto
/// verification takes no secrets: the grant names the authority, and
/// the operands carry only public data (views, keys, signatures).
fn crypto_host_grant(capability: &str) -> HostGrant {
    HostGrant {
        capability: capability.to_owned(),
        locator: "crypto-verify".to_owned(),
        bytes: Vec::new(),
    }
}

/// A `--grant-write` capability as a path-bound host grant. The locator is
/// the append destination; no bytes travel in (the operand carries the
/// data). The path is created when absent and only appended to.
fn write_host_grant(capability: &str, path: &str) -> HostGrant {
    HostGrant {
        capability: capability.to_owned(),
        locator: path.to_owned(),
        bytes: Vec::new(),
    }
}

/// A `--grant-fs` capability as a root-bound host grant. The locator is
/// the granted root; no bytes travel in (content is observed through
/// bounded calls). Canonicalization and containment happen at
/// realization, never at parse: a bogus root fails the call closed,
/// never the whole invocation.
fn fs_host_grant(capability: &str, path: &str) -> HostGrant {
    HostGrant {
        capability: capability.to_owned(),
        locator: path.to_owned(),
        bytes: Vec::new(),
    }
}

/// Fold byte-less time/crypto authority and path-bound write authority
/// into loaded read grants. All four are explicit operator authority
/// traveling together into layered validation and case execution.
fn extend_with_named_grants(
    host_grants: &mut Vec<HostGrant>,
    time_grants: &[String],
    crypto_grants: &[String],
    write_grants: &[(String, String)],
    fs_grants: &[(String, String)],
) {
    host_grants.extend(
        time_grants
            .iter()
            .map(|capability| time_host_grant(capability)),
    );
    host_grants.extend(
        crypto_grants
            .iter()
            .map(|capability| crypto_host_grant(capability)),
    );
    host_grants.extend(
        write_grants
            .iter()
            .map(|(capability, path)| write_host_grant(capability, path)),
    );
    host_grants.extend(
        fs_grants
            .iter()
            .map(|(capability, path)| fs_host_grant(capability, path)),
    );
}

/// Load `--grant-read` files into bounded host grants. Missing files,
/// unreadable files, and payloads beyond the 64-byte executor bound are
/// hard errors: a grant that cannot be stated exactly is refused, never
/// truncated or skipped.
fn load_host_grants(grants: &[(String, String)]) -> Result<Vec<HostGrant>, ExitCode> {
    load_bounded_grants(grants, mncs_model::HOST_GRANT_MAX_BYTES)
}

fn load_bounded_grants(
    grants: &[(String, String)],
    limit: usize,
) -> Result<Vec<HostGrant>, ExitCode> {
    use std::io::Read;
    let mut loaded = Vec::new();
    for (capability, path) in grants {
        let bytes = match fs::File::open(path).and_then(|file| {
            let mut bytes = Vec::new();
            file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
            Ok(bytes)
        }) {
            Ok(bytes) => bytes,
            Err(error) => {
                eprintln!("error: unable to read grant file {path:?} for capability {capability:?}: {error}");
                return Err(ExitCode::from(2));
            }
        };
        if bytes.len() > limit {
            eprintln!(
                "error: grant file {path:?} for capability {capability:?} is beyond the {limit}-byte bound; refusing"
            );
            return Err(ExitCode::from(2));
        }
        loaded.push(HostGrant {
            capability: capability.clone(),
            locator: path.clone(),
            bytes,
        });
    }
    Ok(loaded)
}

/// Attach loaded grants to one case request and switch its effect policy
/// to Realize. Requests without grants are untouched.
fn request_with_grants(request: &ExecutionRequest, grants: &[HostGrant]) -> ExecutionRequest {
    request.with_host_grants(grants)
}

struct PreparedExperiment {
    program: Program,
    source_artifact_identity: String,
    source_profile: String,
    corpus: ExecutionCorpus,
    definition: Option<LanguageExperimentDefinition>,
    front_end: Option<SourceFrontEndResult>,
    validation_profile: Option<String>,
}

/// Toolchain-owned corpus tooling (P-003): `mncs corpus lint` validates an
/// execution corpus against a source/artifact ABI before expensive
/// execution, reusing the same canonical type/identity logic as execution.
fn corpus_command<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    let Some(action) = args.next() else {
        eprintln!("error: corpus requires lint");
        return ExitCode::from(2);
    };
    match action.as_str() {
        "lint" => {
            let (Some(program_path), Some(corpus_path)) = (args.next(), args.next()) else {
                eprintln!("error: corpus lint requires a program and corpus path");
                print_usage();
                return ExitCode::from(2);
            };
            if args.next().is_some() {
                eprintln!("error: unexpected additional arguments");
                return ExitCode::from(2);
            }
            let corpus = match read_json::<ExecutionCorpus>(&corpus_path) {
                Ok(corpus) => corpus,
                Err(code) => return code,
            };
            // P1-013: lint resolves entries exactly like execution, so the
            // program lints with the corpus-named instantiations compiled
            // in; an unseedable instantiation reports here, not later.
            let seeds = mncs_model::host_seed_requests(&corpus);
            let program = match read_program_for_execution_with_seeds(&program_path, &seeds) {
                Ok(program) => program,
                Err(code) => return code,
            };
            let report = mncs_model::lint_corpus(&program, &corpus);
            let failed = report.error_count > 0;
            if !print_json(&report) {
                ExitCode::from(2)
            } else if failed {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        _ => {
            eprintln!("error: unknown corpus action {action:?}; expected lint");
            ExitCode::from(2)
        }
    }
}

/// Toolchain-owned stdlib-bundle commands (INGEST-P-008): `mncs bundle
/// generate` pins a library tree into a content-addressed bundle document;
/// `mncs bundle verify` re-verifies every content hash and the bundle
/// identity, failing closed on any drift.
fn bundle_command<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    let Some(action) = args.next() else {
        eprintln!("error: bundle requires generate or verify");
        return ExitCode::from(2);
    };
    match action.as_str() {
        "generate" => {
            let mut library: Option<String> = None;
            let mut output: Option<String> = None;
            let mut commit: Option<String> = None;
            let mut rest = args.peekable();
            while let Some(flag) = rest.next() {
                match flag.as_str() {
                    "--library" => {
                        library = rest.next();
                    }
                    "--output" => {
                        output = rest.next();
                    }
                    "--commit" => {
                        commit = rest.next();
                    }
                    unexpected => {
                        eprintln!("error: unexpected bundle generate argument {unexpected:?}");
                        return ExitCode::from(2);
                    }
                }
            }
            let (Some(library), Some(output)) = (library, output) else {
                eprintln!(
                    "error: bundle generate requires --library DIR --output FILE [--commit HASH]"
                );
                return ExitCode::from(2);
            };
            let modules = match collect_library_modules(std::path::Path::new(&library)) {
                Ok(modules) => modules,
                Err(error) => {
                    eprintln!("error: cannot collect library modules: {error}");
                    return ExitCode::from(2);
                }
            };
            if modules.is_empty() {
                eprintln!("error: no distributable modules under {library:?}");
                return ExitCode::from(2);
            }
            let bundle = match StdlibBundle::assemble(
                "mncs bundle generate",
                commit.unwrap_or_else(|| "unrecorded".to_owned()),
                modules,
            ) {
                Ok(bundle) => bundle,
                Err(error) => {
                    eprintln!("error: cannot assemble bundle: {error}");
                    return ExitCode::from(2);
                }
            };
            let document = match bundle.to_json_pretty() {
                Ok(document) => document,
                Err(error) => {
                    eprintln!("error: cannot serialize bundle: {error}");
                    return ExitCode::from(2);
                }
            };
            if let Err(error) = fs::write(&output, format!("{document}\n")) {
                eprintln!("error: unable to write {output:?}: {error}");
                return ExitCode::from(2);
            }
            eprintln!(
                "bundled {} modules as {}",
                bundle.len(),
                bundle.bundle_identity()
            );
            ExitCode::SUCCESS
        }
        "verify" => {
            let Some(path) = args.next() else {
                eprintln!("error: bundle verify requires a bundle path");
                return ExitCode::from(2);
            };
            if args.next().is_some() {
                eprintln!("error: unexpected additional arguments");
                return ExitCode::from(2);
            }
            let text = match read_source(&path) {
                Ok(text) => text,
                Err(code) => return code,
            };
            match StdlibBundle::from_json(&text) {
                Ok(bundle) => {
                    eprintln!(
                        "verified {} modules as {}",
                        bundle.len(),
                        bundle.bundle_identity()
                    );
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("error: bundle {path:?} failed verification: {error}");
                    ExitCode::from(2)
                }
            }
        }
        _ => {
            eprintln!("error: unknown bundle action {action:?}; expected generate or verify");
            ExitCode::from(2)
        }
    }
}

fn experiment_command<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    let Some(action) = args.next() else {
        eprintln!("error: experiment requires plan, run, execute, inspect, compare, refine, rust-control, or matrix (execute accepts --baseline/--output-dir for frozen replication)");
        return ExitCode::from(2);
    };
    match action.as_str() {
        "plan" | "run" => {
            let options = match parse_experiment_options(args) {
                Ok(options) => options,
                Err(error) => {
                    eprintln!("error: {error}");
                    return ExitCode::from(2);
                }
            };
            if action == "run" {
                mncs_model::reset_cost_report();
            }
            let prepared = match prepare_experiment(&options, action == "plan") {
                Ok(prepared) => prepared,
                Err(code) => return code,
            };
            if action == "plan" {
                if let Some(output_dir) = &options.output_dir {
                    let definition = prepared.definition.as_ref().expect("plan definition");
                    if let Err(error) = fs::create_dir_all(output_dir).and_then(|_| {
                        write_pretty_json(output_dir.join("definition.json"), definition)
                    }) {
                        eprintln!("error: unable to write experiment plan: {error}");
                        return ExitCode::from(2);
                    }
                }
                return if print_json(prepared.definition.as_ref().expect("plan definition")) {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(2)
                };
            }
            run_experiment(options, prepared)
        }
        "execute" => {
            let (Some(artifact_path), Some(corpus_path)) = (args.next(), args.next()) else {
                eprintln!("error: experiment execute requires an artifact and corpus path");
                return ExitCode::from(2);
            };
            let mut baseline_path: Option<String> = None;
            let mut output_dir: Option<PathBuf> = None;
            let mut grants: Vec<(String, String)> = Vec::new();
            let mut time_grants: Vec<String> = Vec::new();
            let mut crypto_grants: Vec<String> = Vec::new();
            let mut write_grants: Vec<(String, String)> = Vec::new();
            let mut fs_grants: Vec<(String, String)> = Vec::new();
            let mut parse_error = false;
            while let Some(option) = args.next() {
                let mut take_value = |what: &str| -> Option<String> {
                    match args.next() {
                        Some(value) => Some(value),
                        None => {
                            eprintln!("error: {what} requires a value");
                            parse_error = true;
                            None
                        }
                    }
                };
                match option.as_str() {
                    "--baseline" => baseline_path = take_value("--baseline"),
                    "--output-dir" => output_dir = take_value("--output-dir").map(PathBuf::from),
                    "--grant-read" => {
                        if let Some(grant) = take_value("--grant-read") {
                            match grant.split_once('=') {
                                Some((capability, path))
                                    if !capability.is_empty() && !path.is_empty() =>
                                {
                                    grants.push((capability.to_owned(), path.to_owned()))
                                }
                                _ => {
                                    eprintln!(
                                        "error: --grant-read requires capability=path, got {grant:?}"
                                    );
                                    parse_error = true;
                                }
                            }
                        }
                    }
                    "--grant-time" => {
                        if let Some(capability) = take_value("--grant-time") {
                            if capability.is_empty() || capability.contains('=') {
                                eprintln!(
                                    "error: --grant-time requires a capability, got {capability:?}"
                                );
                                parse_error = true;
                            } else {
                                time_grants.push(capability);
                            }
                        }
                    }
                    "--grant-crypto" => {
                        if let Some(capability) = take_value("--grant-crypto") {
                            if capability.is_empty() || capability.contains('=') {
                                eprintln!(
                                    "error: --grant-crypto requires a capability, got {capability:?}"
                                );
                                parse_error = true;
                            } else {
                                crypto_grants.push(capability);
                            }
                        }
                    }
                    "--grant-write" => {
                        if let Some(grant) = take_value("--grant-write") {
                            match grant.split_once('=') {
                                Some((capability, path))
                                    if !capability.is_empty() && !path.is_empty() =>
                                {
                                    write_grants.push((capability.to_owned(), path.to_owned()))
                                }
                                _ => {
                                    eprintln!(
                                        "error: --grant-write requires capability=path, got {grant:?}"
                                    );
                                    parse_error = true;
                                }
                            }
                        }
                    }
                    "--grant-fs" => {
                        if let Some(grant) = take_value("--grant-fs") {
                            match grant.split_once('=') {
                                Some((capability, path))
                                    if !capability.is_empty() && !path.is_empty() =>
                                {
                                    fs_grants.push((capability.to_owned(), path.to_owned()))
                                }
                                _ => {
                                    eprintln!(
                                        "error: --grant-fs requires capability=root-path, got {grant:?}"
                                    );
                                    parse_error = true;
                                }
                            }
                        }
                    }
                    other => {
                        eprintln!("error: unknown experiment execute option {other:?}");
                        parse_error = true;
                    }
                }
            }
            if parse_error {
                return ExitCode::from(2);
            }
            if baseline_path.is_some() && output_dir.is_none() {
                eprintln!("error: experiment execute --baseline requires --output-dir");
                return ExitCode::from(2);
            }
            if output_dir.is_some() && baseline_path.is_none() {
                eprintln!("error: experiment execute --output-dir requires --baseline");
                return ExitCode::from(2);
            }
            let artifact = match read_json::<mncs_model::BackendArtifact>(&artifact_path) {
                Ok(artifact) => artifact,
                Err(code) => return code,
            };
            let corpus = match read_json::<ExecutionCorpus>(&corpus_path) {
                Ok(corpus) => corpus,
                Err(code) => return code,
            };
            // Issue #108: decode and validate the artifact once for the corpus.
            let mut host_grants = match load_host_grants(&grants) {
                Ok(grants) => grants,
                Err(code) => return code,
            };
            extend_with_named_grants(
                &mut host_grants,
                &time_grants,
                &crypto_grants,
                &write_grants,
                &fs_grants,
            );
            let backend_session = BackendExecutionSession::new(&artifact);
            let observations = corpus
                .cases
                .iter()
                .map(|case_| {
                    let request = request_with_grants(&case_.request, &host_grants);
                    let observation = backend_session.execute(&request);
                    experiment_case_observation(case_, observation)
                })
                .collect::<Vec<_>>();
            let mut stateful_session = BackendStatefulSession::new(&artifact);
            let stateful_executions =
                stateful_session.execute_cases(&corpus.name, &corpus.stateful_cases);
            let stateful_observations = corpus
                .stateful_cases
                .iter()
                .zip(stateful_executions)
                .map(|(case_, execution)| stateful_case_observation(case_, execution))
                .collect::<Vec<_>>();
            if baseline_path.is_some() && output_dir.is_none() {
                eprintln!("error: experiment execute --baseline requires --output-dir");
                return ExitCode::from(2);
            }
            if let (Some(baseline_file), Some(dir)) = (baseline_path, output_dir) {
                return execute_frozen_replication(
                    &artifact,
                    &corpus,
                    observations,
                    stateful_observations,
                    &baseline_file,
                    &dir,
                );
            }
            let invalid = observations.iter().any(|observation| {
                matches!(
                    observation.status,
                    ExecutionStatus::InvalidRequest | ExecutionStatus::Unsupported
                ) || observation.expectation_met == Some(false)
                    || observation.status_met == Some(false)
                    || observation.step_bound_met == Some(false)
                    || observation.effects_met == Some(false)
            }) || stateful_observations.iter().any(|observation| {
                matches!(
                    observation.execution.status,
                    ExecutionStatus::InvalidRequest | ExecutionStatus::Unsupported
                ) || observation.final_expectation_met == Some(false)
                    || observation.final_status_met == Some(false)
                    || !observation.step_expectations_met
                    || !observation.call_bound_met
                    || observation.step_bound_met == Some(false)
            });
            let output = if stateful_observations.is_empty() {
                serde_json::json!(observations)
            } else {
                serde_json::json!({
                    "cases": observations,
                    "stateful_cases": stateful_observations,
                })
            };
            if !print_json(&output) {
                ExitCode::from(2)
            } else if invalid {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        "inspect" => {
            let Some(path) = args.next() else {
                eprintln!("error: experiment inspect requires a result path");
                return ExitCode::from(2);
            };
            if args.next().is_some() {
                eprintln!("error: unexpected experiment inspect arguments");
                return ExitCode::from(2);
            }
            let result = match read_json::<LanguageExperimentResult>(&path) {
                Ok(result) => result,
                Err(code) => return code,
            };
            let report = ExperimentInspection::from(&result);
            if print_json(&report) && report.identity_valid {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        "matrix" => {
            if args.next().is_some() {
                eprintln!("error: experiment matrix does not accept arguments");
                return ExitCode::from(2);
            }
            if print_json(&backend_family_matrix()) {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(2)
            }
        }
        "compare" => {
            let (Some(left_path), Some(right_path)) = (args.next(), args.next()) else {
                eprintln!("error: experiment compare requires two result paths");
                return ExitCode::from(2);
            };
            if args.next().is_some() {
                eprintln!("error: unexpected experiment compare arguments");
                return ExitCode::from(2);
            }
            let left = match read_json::<LanguageExperimentResult>(&left_path) {
                Ok(result) => result,
                Err(code) => return code,
            };
            let right = match read_json::<LanguageExperimentResult>(&right_path) {
                Ok(result) => result,
                Err(code) => return code,
            };
            let comparison = LanguageExperimentComparison::compare(&left, &right);
            if print_json(&comparison) {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(2)
            }
        }
        "refine" => {
            let Some(baseline_path) = args.next() else {
                eprintln!("error: experiment refine requires a baseline and at least one candidate result");
                return ExitCode::from(2);
            };
            let mut candidate_paths = Vec::new();
            let mut budget = 4_u32;
            while let Some(argument) = args.next() {
                if argument == "--budget" {
                    let Some(value) = args.next() else {
                        eprintln!("error: --budget requires an integer");
                        return ExitCode::from(2);
                    };
                    budget = match value.parse() {
                        Ok(value) => value,
                        Err(_) => {
                            eprintln!("error: --budget requires an integer");
                            return ExitCode::from(2);
                        }
                    };
                } else {
                    candidate_paths.push(argument);
                }
            }
            if candidate_paths.is_empty() {
                eprintln!("error: experiment refine requires at least one candidate result");
                return ExitCode::from(2);
            }
            let baseline = match read_json::<LanguageExperimentResult>(&baseline_path) {
                Ok(result) => result,
                Err(code) => return code,
            };
            let mut candidates = Vec::new();
            for path in candidate_paths {
                match read_json::<LanguageExperimentResult>(&path) {
                    Ok(result) => candidates.push(result),
                    Err(code) => return code,
                }
            }
            let cycle =
                match mncs_model::BoundedRefinementCycle::compare(&baseline, &candidates, budget) {
                    Ok(cycle) => cycle,
                    Err(error) => {
                        eprintln!("error: bounded refinement refused: {error}");
                        return ExitCode::FAILURE;
                    }
                };
            if print_json(&cycle) && cycle.identity_is_valid() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        "rust-control" => {
            let (Some(result_path), Some(control_path)) = (args.next(), args.next()) else {
                eprintln!(
                    "error: experiment rust-control requires a result and Rust control source"
                );
                return ExitCode::from(2);
            };
            if args.next().is_some() {
                eprintln!("error: unexpected experiment rust-control arguments");
                return ExitCode::from(2);
            }
            rust_control_comparison(&result_path, &control_path)
        }
        other => {
            eprintln!("error: unknown experiment action {other:?}");
            ExitCode::from(2)
        }
    }
}

fn parse_experiment_options<I>(args: I) -> Result<ExperimentOptions, String>
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    let source_path = args
        .next()
        .ok_or_else(|| "experiment plan/run requires an MNCS source path".to_owned())?;
    let mut backend = None;
    let mut corpus_path = None;
    let mut output_dir = None;
    let mut node_identity = "local-experiment-node".to_owned();
    let mut validation_profile = None;
    let mut grants = Vec::new();
    let mut time_grants = Vec::new();
    let mut crypto_grants = Vec::new();
    let mut write_grants = Vec::new();
    let mut fs_grants = Vec::new();
    while let Some(option) = args.next() {
        match option.as_str() {
            "--backend" => {
                backend = Some(
                    args.next()
                        .ok_or_else(|| "--backend requires an adapter name".to_owned())?,
                );
            }
            "--corpus" => {
                corpus_path = Some(
                    args.next()
                        .ok_or_else(|| "--corpus requires a JSON path".to_owned())?,
                );
            }
            "--output-dir" => {
                output_dir = Some(PathBuf::from(
                    args.next()
                        .ok_or_else(|| "--output-dir requires a path".to_owned())?,
                ));
            }
            "--node-id" => {
                node_identity = args
                    .next()
                    .ok_or_else(|| "--node-id requires a value".to_owned())?;
            }
            "--validation-profile" => {
                let profile = args
                    .next()
                    .ok_or_else(|| "--validation-profile requires a value".to_owned())?;
                if profile != "artifact-build" {
                    return Err(format!("unknown validation profile {profile:?}"));
                }
                validation_profile = Some(profile);
            }
            "--grant-read" => {
                let grant = args
                    .next()
                    .ok_or_else(|| "--grant-read requires capability=path".to_owned())?;
                let (capability, path) = grant.split_once('=').ok_or_else(|| {
                    format!("--grant-read requires capability=path, got {grant:?}")
                })?;
                if capability.is_empty() || path.is_empty() {
                    return Err(format!(
                        "--grant-read requires capability=path, got {grant:?}"
                    ));
                }
                grants.push((capability.to_owned(), path.to_owned()));
            }
            "--grant-time" => {
                let capability = args
                    .next()
                    .ok_or_else(|| "--grant-time requires a capability".to_owned())?;
                if capability.is_empty() || capability.contains('=') {
                    return Err(format!(
                        "--grant-time requires a capability, got {capability:?}"
                    ));
                }
                time_grants.push(capability);
            }
            "--grant-crypto" => {
                let capability = args
                    .next()
                    .ok_or_else(|| "--grant-crypto requires a capability".to_owned())?;
                if capability.is_empty() || capability.contains('=') {
                    return Err(format!(
                        "--grant-crypto requires a capability, got {capability:?}"
                    ));
                }
                crypto_grants.push(capability);
            }
            "--grant-write" => {
                let grant = args
                    .next()
                    .ok_or_else(|| "--grant-write requires capability=path".to_owned())?;
                let (capability, path) = grant.split_once('=').ok_or_else(|| {
                    format!("--grant-write requires capability=path, got {grant:?}")
                })?;
                if capability.is_empty() || path.is_empty() {
                    return Err(format!(
                        "--grant-write requires capability=path, got {grant:?}"
                    ));
                }
                write_grants.push((capability.to_owned(), path.to_owned()));
            }
            "--grant-fs" => {
                let grant = args
                    .next()
                    .ok_or_else(|| "--grant-fs requires capability=root-path".to_owned())?;
                let (capability, path) = grant.split_once('=').ok_or_else(|| {
                    format!("--grant-fs requires capability=root-path, got {grant:?}")
                })?;
                if capability.is_empty() || path.is_empty() {
                    return Err(format!(
                        "--grant-fs requires capability=root-path, got {grant:?}"
                    ));
                }
                fs_grants.push((capability.to_owned(), path.to_owned()));
            }
            other => return Err(format!("unknown experiment option {other:?}")),
        }
    }
    let backend = backend.ok_or_else(|| {
        format!(
            "--backend is required; available adapters: {}",
            backend_names().join(", ")
        )
    })?;
    if backend_adapter(&backend).is_none() {
        return Err(format!(
            "unknown backend {backend:?}; available adapters: {}",
            backend_names().join(", ")
        ));
    }
    Ok(ExperimentOptions {
        source_path,
        backend,
        corpus_path: corpus_path.ok_or_else(|| "--corpus is required".to_owned())?,
        output_dir,
        node_identity,
        validation_profile,
        grants,
        time_grants,
        crypto_grants,
        write_grants,
        fs_grants,
    })
}

#[derive(Debug, Deserialize)]
struct RustControlOutput {
    status: String,
    value: Option<i128>,
}

#[derive(Debug, Serialize)]
struct RustControlCaseComparison {
    case_id: String,
    backend_status: ExecutionStatus,
    backend_returned: Vec<ExecutionValue>,
    control_status: String,
    control_value: Option<i128>,
    agrees: bool,
}

#[derive(Debug, Serialize)]
struct RustControlComparison {
    schema_version: String,
    identity: SemanticId,
    experiment_result: SemanticId,
    backend_artifact: SemanticId,
    control_source_identity: String,
    rustc_version: String,
    cases: Vec<RustControlCaseComparison>,
    bounded_agreement: bool,
    interpretation: String,
}

fn rust_control_comparison(result_path: &str, control_path: &str) -> ExitCode {
    let result = match read_json::<LanguageExperimentResult>(result_path) {
        Ok(result) if result.identity_is_valid() => result,
        Ok(_) => {
            eprintln!("error: experiment result identity is invalid or stale");
            return ExitCode::FAILURE;
        }
        Err(code) => return code,
    };
    let control_source = match read_source(control_path) {
        Ok(source) => source,
        Err(code) => return code,
    };
    let control_envelope = SourceEnvelope::new(
        SourceArtifactKind::Program,
        control_path.to_owned(),
        SourceOrigin {
            kind: SourceOriginKind::Path,
            locator: Some(control_path.to_owned()),
        },
        control_source,
    );
    let rustc_version = match Command::new("rustc").arg("--version").output() {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        }
        Ok(output) => {
            eprintln!(
                "error: rustc --version failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            return ExitCode::FAILURE;
        }
        Err(error) => {
            eprintln!("error: rustc is unavailable for the control comparison: {error}");
            return ExitCode::FAILURE;
        }
    };
    let binary_path = env::temp_dir().join(format!("mncs-rust-control-{}", std::process::id()));
    let compiled = Command::new("rustc")
        .args([control_path, "-O", "-o"])
        .arg(&binary_path)
        .output();
    let compiled = match compiled {
        Ok(output) if output.status.success() => output,
        Ok(output) => {
            eprintln!(
                "error: Rust control compilation failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            return ExitCode::FAILURE;
        }
        Err(error) => {
            eprintln!("error: unable to execute rustc: {error}");
            return ExitCode::FAILURE;
        }
    };
    let _ = compiled;
    let mut cases = Vec::new();
    for corpus_case in &result.definition.corpus.cases {
        let Some(backend_case) = result
            .cases
            .iter()
            .find(|case_| case_.case_id == corpus_case.id)
        else {
            let _ = fs::remove_file(&binary_path);
            eprintln!("error: result omitted corpus case {:?}", corpus_case.id);
            return ExitCode::FAILURE;
        };
        let mut command = Command::new(&binary_path);
        command.arg(&corpus_case.request.target.function);
        for argument in &corpus_case.request.arguments {
            let ExecutionValue::Integer { value, .. } = argument else {
                let _ = fs::remove_file(&binary_path);
                eprintln!("error: Rust control pilot supports integer arguments only");
                return ExitCode::FAILURE;
            };
            command.arg(value.to_string());
        }
        let output = match command.output() {
            Ok(output) if output.status.success() => output,
            Ok(output) => {
                let _ = fs::remove_file(&binary_path);
                eprintln!(
                    "error: Rust control failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                return ExitCode::FAILURE;
            }
            Err(error) => {
                let _ = fs::remove_file(&binary_path);
                eprintln!("error: unable to execute Rust control: {error}");
                return ExitCode::FAILURE;
            }
        };
        let control: RustControlOutput = match serde_json::from_slice(&output.stdout) {
            Ok(control) => control,
            Err(error) => {
                let _ = fs::remove_file(&binary_path);
                eprintln!("error: Rust control emitted invalid JSON: {error}");
                return ExitCode::FAILURE;
            }
        };
        let backend_value = match backend_case.returned.as_slice() {
            [ExecutionValue::Integer { value, .. }] => Some(*value),
            _ => None,
        };
        let expected_control_status = match backend_case.status {
            ExecutionStatus::Returned => "returned",
            ExecutionStatus::RuntimeFailure => "runtime_failure",
            ExecutionStatus::Unsupported => "unsupported",
            ExecutionStatus::BudgetExhausted => "budget_exhausted",
            ExecutionStatus::InvalidRequest => "invalid_request",
        };
        let agrees = control.status == expected_control_status && control.value == backend_value;
        cases.push(RustControlCaseComparison {
            case_id: corpus_case.id.clone(),
            backend_status: backend_case.status,
            backend_returned: backend_case.returned.clone(),
            control_status: control.status,
            control_value: control.value,
            agrees,
        });
    }
    let _ = fs::remove_file(&binary_path);
    let bounded_agreement = cases.iter().all(|case_| case_.agrees);
    let identity_material = serde_json::to_string(&(
        &result.identity,
        &result.artifact.identity,
        &control_envelope.identity,
        &rustc_version,
        &cases,
    ))
    .expect("Rust control comparison is serializable");
    let identity = SourceEnvelope::new(
        SourceArtifactKind::VerificationSystem,
        "rust-control-comparison",
        SourceOrigin {
            kind: SourceOriginKind::Generated,
            locator: None,
        },
        identity_material,
    )
    .identity;
    let report = RustControlComparison {
        schema_version: "0.1".to_owned(),
        identity: SemanticId(identity),
        experiment_result: result.identity,
        backend_artifact: result.artifact.identity,
        control_source_identity: control_envelope.identity,
        rustc_version,
        cases,
        bounded_agreement,
        interpretation: "finite generated-backend/Rust-control agreement is bounded empirical evidence, not proof or universal equivalence".to_owned(),
    };
    if !print_json(&report) {
        ExitCode::from(2)
    } else if bounded_agreement {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Compile host-requested generic instantiations into a semantic-JSON
/// program (P1-013/P2-003). Semantic JSON carries no import closure, so
/// every module is judged under the envelope profile (conservative:
/// a JSON admitted under a wider profile than its envelope claims fails
/// closed rather than smuggling an over-ceiling instantiation), and
/// pre-existing specializations keep their admissions — only newly
/// seeded instantiations face the sweep. Seed-free programs pass through
/// untouched.
fn specialize_json_program_with_seeds(
    program: Program,
    seeds: &[mncs_model::HostGenericSeedRequest],
    language_version: &str,
    source_text: &str,
) -> Result<Program, ExitCode> {
    if seeds.is_empty() {
        return Ok(program);
    }
    let ceiling = mncs_syntax::max_sequence_bound_for(language_version).unwrap_or(0);
    let ceilings = BTreeMap::from([(program.module.clone(), ceiling)]);
    let prior = program
        .generic_specializations
        .iter()
        .map(|record| record.specialization_function.clone())
        .collect::<BTreeSet<_>>();
    let span = mncs_syntax::SourceSpan::at(source_text, 0, 0);
    match mncs_compiler::specialize_program_with_host_seeds(
        &program,
        seeds,
        &ceilings,
        ceiling,
        span,
        Some(&prior),
    ) {
        Ok(specialized) => Ok(specialized),
        Err(diagnostics) => {
            let _ = print_json(&diagnostics);
            Err(ExitCode::FAILURE)
        }
    }
}

fn prepare_experiment(
    options: &ExperimentOptions,
    include_definition: bool,
) -> Result<PreparedExperiment, ExitCode> {
    let source = read_source(&options.source_path)?;
    let envelope = SourceEnvelope::new(
        SourceArtifactKind::Program,
        options.source_path.clone(),
        SourceOrigin {
            kind: SourceOriginKind::Path,
            locator: Some(options.source_path.clone()),
        },
        source,
    );
    let compiler = ReferenceCompiler::default();
    let semantic_json_source = Path::new(&options.source_path)
        .extension()
        .is_some_and(|extension| extension == "json");
    // P1-013: the corpus is read before elaboration so requests naming a
    // generic instantiation seed its compilation. Seed collection is pure
    // JSON shaping (no program needed); malformed type-argument shapes
    // already fail here at corpus-read time.
    let corpus = read_json::<ExecutionCorpus>(&options.corpus_path)?;
    let seeds = mncs_model::host_seed_requests(&corpus);
    let (program, front_end) = if semantic_json_source {
        let program = Program::from_json(&envelope.text).map_err(|error| {
            eprintln!("error: invalid canonical semantic JSON experiment source: {error}");
            ExitCode::FAILURE
        })?;
        let program = specialize_json_program_with_seeds(
            program,
            &seeds,
            &envelope.language_version,
            &envelope.text,
        )?;
        let report = program.validate();
        if !report.valid {
            let _ = print_json(&report);
            return Err(ExitCode::FAILURE);
        }
        (program, None)
    } else {
        let resolver = FileModuleResolver::with_libraries(&options.source_path);
        let front_end =
            compiler.front_end_with_resolver_and_seeds(envelope.clone(), &resolver, &seeds);
        let Some(program) = front_end.program.clone().filter(|_| front_end.is_valid()) else {
            let _ = print_json(&front_end);
            return Err(ExitCode::FAILURE);
        };
        (program, Some(front_end))
    };
    let source_artifact_identity = envelope.identity;
    let source_profile = envelope.language_version;
    let definition = if include_definition {
        Some(build_experiment_definition(
            &options.backend,
            &options.source_path,
            source_artifact_identity.clone(),
            source_profile.clone(),
            compiler.identity.identity.clone(),
            corpus.clone(),
            &program.lower_to_ssa().map_err(|error| {
                eprintln!("error: unable to produce selected SSA for experiment: {error}");
                ExitCode::FAILURE
            })?,
        )?)
    } else {
        None
    };
    Ok(PreparedExperiment {
        program,
        source_artifact_identity,
        source_profile,
        corpus,
        definition,
        front_end,
        validation_profile: options.validation_profile.clone(),
    })
}

fn build_experiment_definition(
    backend_name: &str,
    source_path: &str,
    source_artifact_identity: String,
    source_profile: String,
    compiler_identity: SemanticId,
    corpus: ExecutionCorpus,
    ssa: &SsaModule,
) -> Result<LanguageExperimentDefinition, ExitCode> {
    let selected = selected_ssa_ref(ssa);
    let adapter = backend_adapter(backend_name).expect("validated by option parser");
    let capabilities = adapter.capabilities();
    let realization = RealizationRequest::new(
        selected,
        adapter.target(),
        [capabilities.backend.clone()].into_iter().collect(),
        ["checked_integer", "explicit_failure"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        capabilities.artifact_kinds.clone(),
        ["bounded_execution_agreement".to_owned()]
            .into_iter()
            .collect(),
        "fail_closed_no_backend_fallback",
    );
    Ok(LanguageExperimentDefinition::new(
        Path::new(source_path)
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or("mncs-experiment"),
        source_artifact_identity,
        source_profile,
        compiler_identity,
        BTreeMap::from([("backend".to_owned(), capabilities.backend.name.clone())]),
        realization,
        corpus,
        vec![ValidatorRequirement {
            relation: "bounded_observational_agreement".to_owned(),
            validator_profile: "backend-lowering-bounded-agreement:0.1".to_owned(),
            required: true,
            allow_unknown: false,
        }],
        vec![
            "compiler_study".to_owned(),
            "realization_plan".to_owned(),
            "backend_artifact".to_owned(),
            "translation_validation".to_owned(),
            "case_observations".to_owned(),
            "stateful_case_observations".to_owned(),
        ],
        vec![
            "source_to_ssa_identity_chain_is_exact".to_owned(),
            "FAIL_dominates_UNKNOWN_dominates_PASS".to_owned(),
        ],
        "bounded_public_behavior_agreement",
        None,
        Vec::new(),
    ))
}

fn run_experiment(options: ExperimentOptions, prepared: PreparedExperiment) -> ExitCode {
    let started = Instant::now();
    let mut stage_started = started;
    let compiler = ReferenceCompiler::default();
    let emit = [
        ArtifactRepresentation::Semantic,
        ArtifactRepresentation::Hir,
        ArtifactRepresentation::Ssa,
        ArtifactRepresentation::TargetLoweringPlan,
        ArtifactRepresentation::BackendArtifact,
        ArtifactRepresentation::EvidenceBundle,
    ]
    .into_iter()
    .collect();
    let request = match compiler.request_for_program_with_backend(
        &prepared.program,
        emit,
        &options.backend,
    ) {
        Ok(request) => request,
        Err(diagnostic) => {
            let _ = print_json(&diagnostic);
            return ExitCode::FAILURE;
        }
    };
    let compilation = compiler.compile(request.clone(), &prepared.program);
    if compilation.status == CompilationStatus::Failed {
        let _ = print_json(&compilation);
        return ExitCode::FAILURE;
    }
    trace_timing("cli-compile", &started, &mut stage_started);
    let study_request = CompilationStudyRequest::new(
        native_node_profile(options.node_identity),
        request,
        Vec::new(),
    );
    let (Some(ssa), Some(plan), Some(artifact)) = (
        compilation.emissions.ssa.as_ref(),
        compilation.emissions.target_lowering_plan.clone(),
        compilation.emissions.backend.clone(),
    ) else {
        let _ = print_json(&compilation);
        return ExitCode::FAILURE;
    };
    let definition = match build_experiment_definition(
        &options.backend,
        &options.source_path,
        prepared.source_artifact_identity.clone(),
        prepared.source_profile.clone(),
        compiler.identity.identity.clone(),
        prepared.corpus.clone(),
        ssa,
    ) {
        Ok(definition) => definition,
        Err(code) => return code,
    };
    trace_timing("cli-definition", &started, &mut stage_started);
    let study = prepared
        .front_end
        .as_ref()
        .map(|front_end| {
            compiler.with_front_end_observations(
                compiler.study_from_compilation(study_request.clone(), &compilation),
                front_end,
            )
        })
        .unwrap_or_else(|| compiler.study_from_compilation(study_request, &compilation));
    // Issue #108: decode and validate the artifact once for the corpus.
    // Grants load before translation validation so the layered
    // body/SSA/backend comparison replays the same explicit host
    // authority the experiment cases execute under. Wall-clock grants
    // join read grants here: both are explicit operator authority, and
    // both travel into validation and execution together.
    let mut host_grants = match load_host_grants(&options.grants) {
        Ok(grants) => grants,
        Err(code) => return code,
    };
    extend_with_named_grants(
        &mut host_grants,
        &options.time_grants,
        &options.crypto_grants,
        &options.write_grants,
        &options.fs_grants,
    );
    let validation = prepared.validation_profile.is_none().then(|| {
        validate_backend_lowering(
            &prepared.program,
            ssa,
            &artifact,
            &definition.corpus,
            &host_grants,
        )
    });
    trace_timing("cli-translation-validation", &started, &mut stage_started);
    let backend_session = BackendExecutionSession::new(&artifact);
    let cases = prepared
        .corpus
        .cases
        .iter()
        .map(|case_| {
            let request = request_with_grants(&case_.request, &host_grants);
            let observation = backend_session.execute(&request);
            experiment_case_observation(case_, observation)
        })
        .collect();
    trace_timing("cli-case-observations", &started, &mut stage_started);
    let mut stateful_session = BackendStatefulSession::new(&artifact);
    let stateful_executions =
        stateful_session.execute_cases(&prepared.corpus.name, &prepared.corpus.stateful_cases);
    let stateful_cases = prepared
        .corpus
        .stateful_cases
        .iter()
        .zip(stateful_executions)
        .map(|(case_, execution)| stateful_case_observation(case_, execution))
        .collect::<Vec<_>>();
    trace_timing(
        "cli-stateful-case-observations",
        &started,
        &mut stage_started,
    );
    let mut unresolved = Vec::new();
    if prepared.validation_profile.as_deref() == Some("artifact-build") {
        unresolved.push(
            "layered body/SSA/backend validation is deferred to the differential corpus job"
                .to_owned(),
        );
    }
    if compilation.status == CompilationStatus::CompletedWithUnresolvedObligations {
        let exact_cost_only = study.unresolved_obligations.iter().all(|identity| {
            ssa.obligations.iter().any(|obligation| {
                obligation.identity == *identity
                    && obligation.method == "no-exact-body-cost-evidence"
            })
        });
        if !exact_cost_only {
            unresolved.push("compilation retained required unresolved obligations".to_owned());
        }
    }
    let capabilities = backend_capabilities(&options.backend).expect("validated backend");
    let properties = evaluate_execution_properties(&artifact, &definition.corpus);
    trace_timing("cli-properties", &started, &mut stage_started);
    let result = LanguageExperimentResult::new(
        definition,
        study,
        capabilities,
        plan,
        artifact,
        validation.into_iter().collect(),
        cases,
        stateful_cases,
        properties,
        unresolved,
    );
    if let Some(output_dir) = &options.output_dir {
        if let Err(error) = write_experiment_outputs(output_dir, &result) {
            eprintln!("error: unable to write experiment outputs: {error}");
            return ExitCode::from(2);
        }
    }
    let status = result.status;
    if !print_json(&result) {
        ExitCode::from(2)
    } else if status == mncs_model::LanguageExperimentStatus::Fail {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// Execute an already-frozen backend artifact as a replication of a recorded
/// baseline experiment result.  The frozen realization is never recompiled and
/// every identity mismatch fails closed.
fn execute_frozen_replication(
    artifact: &mncs_model::BackendArtifact,
    corpus: &ExecutionCorpus,
    case_observations: Vec<LanguageExperimentCaseObservation>,
    stateful_observations: Vec<LanguageExperimentStatefulCaseObservation>,
    baseline_path: &str,
    output_dir: &Path,
) -> ExitCode {
    let baseline = match read_json::<LanguageExperimentResult>(baseline_path) {
        Ok(baseline) => baseline,
        Err(code) => return code,
    };
    if !baseline.identity_is_valid() {
        eprintln!("error: baseline experiment result identity is invalid; refusing to replicate");
        return ExitCode::from(2);
    }
    if *corpus != baseline.definition.corpus {
        eprintln!(
            "error: corpus does not match the frozen experiment definition corpus; \
             refusing to replicate with substituted inputs"
        );
        return ExitCode::from(2);
    }
    if *artifact != baseline.artifact {
        eprintln!(
            "error: backend artifact does not match the frozen realization recorded by \
             the baseline result; refusing to substitute another artifact"
        );
        return ExitCode::from(2);
    }
    let properties = evaluate_execution_properties(artifact, &baseline.definition.corpus);
    let replicated = LanguageExperimentResult::new(
        baseline.definition.clone(),
        baseline.compiler_study.clone(),
        baseline.backend_capabilities.clone(),
        baseline.realization_plan.clone(),
        artifact.clone(),
        baseline.translation_validations.clone(),
        case_observations,
        stateful_observations,
        properties,
        baseline.unresolved_reasons.clone(),
    );
    if !replicated.identity_is_valid() {
        eprintln!("error: replicated experiment result identity is invalid");
        return ExitCode::from(2);
    }
    if let Err(error) = fs::create_dir_all(output_dir) {
        eprintln!("error: unable to create replication output directory: {error}");
        return ExitCode::from(2);
    }
    if let Err(error) = write_pretty_json(output_dir.join("replicated-result.json"), &replicated) {
        eprintln!("error: unable to write replicated result: {error}");
        return ExitCode::from(2);
    }
    if let Err(error) = write_pretty_json(
        output_dir.join("replicated-family-reference.json"),
        &replicated.family_reference(),
    ) {
        eprintln!("error: unable to write replicated family reference: {error}");
        return ExitCode::from(2);
    }
    let cases_matching_baseline = baseline
        .cases
        .iter()
        .filter(|baseline_case| replicated.cases.iter().any(|case_| case_ == *baseline_case))
        .count();
    let properties_matching_baseline = baseline
        .properties
        .iter()
        .filter(|baseline_property| {
            replicated
                .properties
                .iter()
                .any(|property| property == *baseline_property)
        })
        .count();
    let bounded_behavior_agrees = cases_matching_baseline == baseline.cases.len()
        && properties_matching_baseline == baseline.properties.len()
        && replicated.cases.len() == baseline.cases.len()
        && replicated.properties.len() == baseline.properties.len();
    let stateful_cases_matching_baseline = baseline
        .stateful_cases
        .iter()
        .filter(|baseline_case| {
            replicated
                .stateful_cases
                .iter()
                .any(|case_| case_ == *baseline_case)
        })
        .count();
    let stateful_behavior_agrees = stateful_cases_matching_baseline
        == baseline.stateful_cases.len()
        && replicated.stateful_cases.len() == baseline.stateful_cases.len();
    let earliest_case_divergence = replicated
        .cases
        .iter()
        .zip(baseline.cases.iter())
        .find(|(observed, expected)| observed != expected)
        .map(|(observed, _)| observed.case_id.clone());
    let bounded_behavior_agrees = bounded_behavior_agrees && stateful_behavior_agrees;
    let summary = FrozenReplicationSummary {
        schema_version: FROZEN_REPLICATION_SUMMARY_SCHEMA_VERSION.to_owned(),
        baseline_result_identity: baseline.identity.clone(),
        replicated_result_identity: replicated.identity.clone(),
        definition_identity: replicated.definition_identity.clone(),
        backend_identity: replicated.backend.clone(),
        backend_artifact_identity: replicated.artifact.identity.clone(),
        identity_valid: true,
        status: replicated.status,
        case_count: replicated.cases.len(),
        property_count: replicated.properties.len(),
        stateful_case_count: replicated.stateful_cases.len(),
        cases_matching_baseline,
        properties_matching_baseline,
        stateful_cases_matching_baseline,
        bounded_behavior_agrees,
        earliest_case_divergence,
        comparison: LanguageExperimentComparison::compare(&baseline, &replicated),
        interpretation: LANGUAGE_EXPERIMENT_INTERPRETATION.to_owned(),
    };
    let printed = print_json(&summary);
    if !printed {
        ExitCode::from(2)
    } else if !bounded_behavior_agrees
        || replicated.status == mncs_model::LanguageExperimentStatus::Fail
    {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct FrozenReplicationSummary {
    schema_version: String,
    baseline_result_identity: SemanticId,
    replicated_result_identity: SemanticId,
    definition_identity: SemanticId,
    backend_identity: mncs_model::BackendIdentity,
    backend_artifact_identity: SemanticId,
    identity_valid: bool,
    status: mncs_model::LanguageExperimentStatus,
    case_count: usize,
    property_count: usize,
    stateful_case_count: usize,
    cases_matching_baseline: usize,
    properties_matching_baseline: usize,
    stateful_cases_matching_baseline: usize,
    bounded_behavior_agrees: bool,
    earliest_case_divergence: Option<String>,
    comparison: LanguageExperimentComparison,
    interpretation: String,
}

/// Caller-judged execution contract (P-013): a missing `expected` field and
/// an explicitly empty `expected: []` both mean the caller judges the
/// returned values itself. The empty list is never a matchable expectation:
/// every MNCS function returns exactly one value, so `[]` can never equal a
/// real `returned` vector. Judging it as a mismatch would fail corpora that
/// declare no oracle.
fn caller_judged(expected: &Option<Vec<mncs_model::ExecutionValue>>) -> bool {
    expected.as_ref().is_none_or(Vec::is_empty)
}

fn experiment_case_observation(
    case_: &mncs_model::ExecutionCase,
    observation: mncs_codegen::BackendExecutionResult,
) -> LanguageExperimentCaseObservation {
    let expectation_met = if caller_judged(&case_.expected) {
        None
    } else {
        case_
            .expected
            .as_ref()
            .map(|expected| expected == &observation.returned)
    };
    let status_met = case_
        .expected_status
        .map(|expected| expected == observation.status);
    let step_bound_met = case_
        .maximum_steps
        .map(|maximum| observation.steps <= maximum);
    let expected_effects = case_
        .expected_effects
        .iter()
        .map(|effect| {
            (
                effect.kind.clone(),
                effect.target.clone(),
                effect.capability.clone(),
            )
        })
        .collect::<BTreeSet<_>>();
    let actual_effects = observation
        .effects
        .iter()
        .map(|effect| {
            (
                effect.kind.clone(),
                effect.target.clone(),
                effect.capability.clone(),
            )
        })
        .collect::<BTreeSet<_>>();
    let effects_met = if case_.expected_effects.is_empty() && !case_.prohibit_unexpected_effects {
        None
    } else if case_.prohibit_unexpected_effects {
        Some(actual_effects == expected_effects)
    } else {
        Some(expected_effects.is_subset(&actual_effects))
    };
    LanguageExperimentCaseObservation {
        case_id: case_.id.clone(),
        status: observation.status,
        returned: observation.returned,
        expected: case_.expected.clone(),
        expectation_met,
        expected_status: case_.expected_status,
        status_met,
        steps: observation.steps,
        maximum_steps: case_.maximum_steps,
        step_bound_met,
        effects: observation.effects,
        expected_effects: case_.expected_effects.clone(),
        effects_met,
        failure_reason: observation.failure.map(|failure| failure.reason),
    }
}

fn stateful_case_observation(
    case_: &StatefulExecutionCase,
    execution: StatefulExecutionResult,
) -> LanguageExperimentStatefulCaseObservation {
    let final_expectation_met = if caller_judged(&case_.expected_final) {
        None
    } else {
        case_
            .expected_final
            .as_ref()
            .map(|expected| expected == &execution.returned)
    };
    let final_status_met = case_
        .expected_final_status
        .map(|expected| expected == execution.status);
    let step_expectations_met = case_.steps.len() == execution.observations.len()
        && case_
            .steps
            .iter()
            .zip(&execution.observations)
            .all(|(step, observation)| {
                step.expected_status
                    .map(|expected| expected == observation.status)
                    .unwrap_or(true)
                    && (caller_judged(&step.expected)
                        || step
                            .expected
                            .as_ref()
                            .map(|expected| observation.returned.as_ref() == Some(expected))
                            .unwrap_or(true))
            });
    let call_bound_met = execution.calls <= case_.maximum_calls;
    let step_bound_met = case_
        .maximum_total_steps
        .map(|maximum| execution.steps <= maximum);
    LanguageExperimentStatefulCaseObservation {
        case_id: case_.id.clone(),
        execution,
        expected_final: case_.expected_final.clone(),
        final_expectation_met,
        expected_final_status: case_.expected_final_status,
        final_status_met,
        step_expectations_met,
        maximum_calls: case_.maximum_calls,
        call_bound_met,
        maximum_total_steps: case_.maximum_total_steps,
        step_bound_met,
    }
}

fn evaluate_execution_properties(
    artifact: &mncs_model::BackendArtifact,
    corpus: &ExecutionCorpus,
) -> Vec<LanguageExperimentPropertyObservation> {
    let Some(template) = corpus.cases.first().map(|case_| case_.request.clone()) else {
        return Vec::new();
    };
    corpus
        .properties
        .iter()
        .map(|property| evaluate_execution_property(artifact, &template, property))
        .collect()
}

fn evaluate_execution_property(
    artifact: &mncs_model::BackendArtifact,
    template: &ExecutionRequest,
    property: &ExecutionProperty,
) -> LanguageExperimentPropertyObservation {
    let run = |arguments: Vec<ExecutionValue>| -> Result<Vec<ExecutionValue>, String> {
        let mut request = template.clone();
        request.arguments = arguments;
        let result = execute_backend(artifact, &request);
        if result.status == ExecutionStatus::Returned {
            Ok(result.returned)
        } else {
            Err(result
                .failure
                .map(|failure| failure.reason)
                .unwrap_or_else(|| format!("execution ended with {:?}", result.status)))
        }
    };
    let binary =
        |left: &ExecutionValue, right: &ExecutionValue| -> Result<ExecutionValue, String> {
            let returned = run(vec![left.clone(), right.clone()])?;
            if returned.len() == 1 {
                Ok(returned[0].clone())
            } else {
                Err("property target must return exactly one value".to_owned())
            }
        };
    let mut counterexample = None;
    let mut failure_reason = None;
    let mut check = |condition: bool, values: Vec<ExecutionValue>, reason: &str| {
        if !condition && counterexample.is_none() {
            counterexample = Some(values);
            failure_reason = Some(reason.to_owned());
        }
    };
    match property.law.as_str() {
        "commutative" => {
            for left in &property.values {
                for right in &property.values {
                    match (binary(left, right), binary(right, left)) {
                        (Ok(forward), Ok(reverse)) => check(
                            forward == reverse,
                            vec![left.clone(), right.clone()],
                            "f(a,b) != f(b,a)",
                        ),
                        (Err(reason), _) | (_, Err(reason)) => {
                            check(false, vec![left.clone(), right.clone()], &reason)
                        }
                    }
                }
            }
        }
        "associative" => {
            for left in &property.values {
                for middle in &property.values {
                    for right in &property.values {
                        let outcome = binary(left, middle)
                            .and_then(|first| binary(&first, right))
                            .and_then(|lhs| {
                                binary(middle, right)
                                    .and_then(|second| binary(left, &second))
                                    .map(|rhs| (lhs, rhs))
                            });
                        match outcome {
                            Ok((lhs, rhs)) => check(
                                lhs == rhs,
                                vec![left.clone(), middle.clone(), right.clone()],
                                "f(f(a,b),c) != f(a,f(b,c))",
                            ),
                            Err(reason) => check(
                                false,
                                vec![left.clone(), middle.clone(), right.clone()],
                                &reason,
                            ),
                        }
                    }
                }
            }
        }
        "idempotent" => {
            for value in &property.values {
                match binary(value, value) {
                    Ok(returned) => check(returned == *value, vec![value.clone()], "f(a,a) != a"),
                    Err(reason) => check(false, vec![value.clone()], &reason),
                }
            }
        }
        "neutral" | "absorbing" | "preserved" => {
            let Some(distinguished) = property.distinguished.as_ref() else {
                check(false, Vec::new(), "this law requires a distinguished value");
                return LanguageExperimentPropertyObservation {
                    property_id: property.id.clone(),
                    law: property.law.clone(),
                    passed: false,
                    counterexample,
                    failure_reason,
                };
            };
            for value in &property.values {
                if property.exclusions.contains(value) {
                    continue;
                }
                let expected = if property.law == "neutral" {
                    value
                } else {
                    distinguished
                };
                match (binary(distinguished, value), binary(value, distinguished)) {
                    (Ok(left), Ok(right)) => check(
                        left == *expected && right == *expected,
                        vec![value.clone()],
                        "distinguished-value law failed on the left or right",
                    ),
                    (Err(reason), _) | (_, Err(reason)) => {
                        check(false, vec![value.clone()], &reason)
                    }
                }
            }
        }
        _ => check(false, Vec::new(), "unknown bounded execution property law"),
    }
    LanguageExperimentPropertyObservation {
        property_id: property.id.clone(),
        law: property.law.clone(),
        passed: counterexample.is_none(),
        counterexample,
        failure_reason,
    }
}

fn write_experiment_outputs(
    output_dir: &Path,
    result: &LanguageExperimentResult,
) -> Result<(), std::io::Error> {
    fs::create_dir_all(output_dir)?;
    write_pretty_json(output_dir.join("definition.json"), &result.definition)?;
    write_pretty_json(
        output_dir.join("compiler-study.json"),
        &result.compiler_study,
    )?;
    write_pretty_json(
        output_dir.join("realization-plan.json"),
        &result.realization_plan,
    )?;
    write_pretty_json(output_dir.join("backend-artifact.json"), &result.artifact)?;
    write_pretty_json(
        output_dir.join("family-reference.json"),
        &result.family_reference(),
    )?;
    write_pretty_json(output_dir.join("result.json"), result)?;
    write_pretty_json(
        output_dir.join("cost-report.json"),
        &mncs_model::cost_report(),
    )?;
    let bytes = result.artifact.bytes().map_err(std::io::Error::other)?;
    fs::write(
        output_dir.join(format!("artifact.{}", result.artifact.artifact_kind)),
        bytes,
    )
}

#[derive(Debug, Serialize)]
struct ExperimentInspection {
    identity: SemanticId,
    identity_valid: bool,
    definition_identity: SemanticId,
    source_artifact_identity: String,
    semantic_fingerprint: Option<String>,
    hir_fingerprint: Option<String>,
    ssa_fingerprint: Option<String>,
    realization_request_identity: SemanticId,
    realization_plan_identity: SemanticId,
    backend_identity: SemanticId,
    backend_artifact_identity: SemanticId,
    backend_artifact_kind: String,
    status: mncs_model::LanguageExperimentStatus,
    case_count: usize,
    property_count: usize,
    validation_judgements: Vec<mncs_model::TranslationJudgement>,
    interpretation: String,
}

impl From<&LanguageExperimentResult> for ExperimentInspection {
    fn from(result: &LanguageExperimentResult) -> Self {
        Self {
            identity: result.identity.clone(),
            identity_valid: result.identity_is_valid(),
            definition_identity: result.definition_identity.clone(),
            source_artifact_identity: result.definition.source_artifact_identity.clone(),
            semantic_fingerprint: result.compiler_study.semantic_fingerprint.clone(),
            hir_fingerprint: result.compiler_study.hir_fingerprint.clone(),
            ssa_fingerprint: result.compiler_study.ssa_fingerprint.clone(),
            realization_request_identity: result.definition.realization.identity.clone(),
            realization_plan_identity: result.realization_plan.identity.clone(),
            backend_identity: result.backend.identity.clone(),
            backend_artifact_identity: result.artifact.identity.clone(),
            backend_artifact_kind: result.artifact.artifact_kind.clone(),
            status: result.status,
            case_count: result.cases.len(),
            property_count: result.properties.len(),
            validation_judgements: result
                .translation_validations
                .iter()
                .map(|validation| validation.judgement)
                .collect(),
            interpretation: result.interpretation.clone(),
        }
    }
}

fn parse_compile_options<I>(args: I) -> Result<CompileOptions, String>
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    let program_path = args
        .next()
        .ok_or_else(|| "compile requires a semantic program path".to_owned())?;
    let mut emit = [
        ArtifactRepresentation::Semantic,
        ArtifactRepresentation::Hir,
        ArtifactRepresentation::Ssa,
        ArtifactRepresentation::EvidenceBundle,
    ]
    .into_iter()
    .collect::<BTreeSet<_>>();
    let mut include_tests = false;
    let mut test_selection_seen = false;
    let mut output_dir = None;
    let mut quiet = false;
    let mut omit_result = false;
    let mut target = None;
    let mut kernel_entries = Vec::new();
    let mut proof_artifacts = Vec::new();
    let mut proof_operation = None;
    let mut corpus = None;
    while let Some(option) = args.next() {
        match option.as_str() {
            "--include-tests" => {
                if test_selection_seen && !include_tests {
                    return Err("--include-tests conflicts with --exclude-tests".to_owned());
                }
                include_tests = true;
                test_selection_seen = true;
            }
            "--exclude-tests" => {
                if test_selection_seen && include_tests {
                    return Err("--exclude-tests conflicts with --include-tests".to_owned());
                }
                include_tests = false;
                test_selection_seen = true;
            }
            "--emit" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--emit requires a comma-separated value".to_owned())?;
                emit = parse_emit(&value)?;
            }
            "--output-dir" => {
                output_dir = Some(PathBuf::from(
                    args.next()
                        .ok_or_else(|| "--output-dir requires a path".to_owned())?,
                ));
            }
            "--quiet" => quiet = true,
            "--omit-result" => omit_result = true,
            "--target" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--target requires a target-contract candidate".to_owned())?;
                target = Some(unevidenced_target(value));
            }
            "--entry" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--entry requires an export name".to_owned())?;
                if !valid_kernel_entry(&value) {
                    return Err(format!(
                        "--entry name is not a valid export name: {value:?}"
                    ));
                }
                if !kernel_entries.contains(&value) {
                    kernel_entries.push(value);
                }
            }
            "--proof" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--proof requires a proof artifact path".to_owned())?;
                if !proof_artifacts.contains(&value) {
                    proof_artifacts.push(value);
                }
            }
            "--proof-operation" => {
                let value = args.next().ok_or_else(|| {
                    "--proof-operation requires an SSA operation identity".to_owned()
                })?;
                if value.is_empty() || value.len() > 512 {
                    return Err("--proof-operation identity is empty or too long".to_owned());
                }
                proof_operation = Some(value);
            }
            "--corpus" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--corpus requires an execution corpus path".to_owned())?;
                if value.is_empty() {
                    return Err("--corpus path is empty".to_owned());
                }
                corpus = Some(PathBuf::from(value));
            }
            other => return Err(format!("unknown compile option {other:?}")),
        }
    }
    if emit.contains(&ArtifactRepresentation::TargetLoweringPlan) && target.is_none() {
        return Err("target-plan emission requires --target".to_owned());
    }
    if emit.contains(&ArtifactRepresentation::BackendArtifact) && target.is_none() {
        return Err("backend emission requires --target".to_owned());
    }
    if !kernel_entries.is_empty() {
        // Kernel entries select launchable PTX kernels; they are meaningless
        // for any other target and are rejected rather than ignored.
        if !target.as_ref().is_some_and(target_is_ptx64) {
            return Err("--entry requires --target mncs-ptx64".to_owned());
        }
    }
    if target.as_ref().is_some_and(target_is_portable_wasm) {
        emit.insert(ArtifactRepresentation::TargetLoweringPlan);
        emit.insert(ArtifactRepresentation::BackendArtifact);
    }
    if proof_operation.is_some() && proof_artifacts.is_empty() {
        return Err("--proof-operation requires at least one --proof artifact".to_owned());
    }
    if quiet && output_dir.is_none() {
        return Err("--quiet requires --output-dir".to_owned());
    }
    if omit_result && output_dir.is_none() {
        return Err("--omit-result requires --output-dir".to_owned());
    }
    Ok(CompileOptions {
        program_path,
        emit,
        include_tests,
        output_dir,
        quiet,
        omit_result,
        target,
        kernel_entries,
        proof_artifacts,
        proof_operation,
        corpus,
    })
}

fn parse_emit(value: &str) -> Result<BTreeSet<ArtifactRepresentation>, String> {
    let mut emit = BTreeSet::new();
    for name in value.split(',') {
        let representation = match name.trim() {
            "semantic" => ArtifactRepresentation::Semantic,
            "hir" => ArtifactRepresentation::Hir,
            "ssa" => ArtifactRepresentation::Ssa,
            "evidence" => ArtifactRepresentation::EvidenceBundle,
            "target-plan" => ArtifactRepresentation::TargetLoweringPlan,
            "backend" => ArtifactRepresentation::BackendArtifact,
            "" => return Err("--emit contains an empty representation".to_owned()),
            other => return Err(format!("unsupported emitted representation {other:?}")),
        };
        emit.insert(representation);
    }
    if emit.is_empty() {
        return Err("--emit must request at least one representation".to_owned());
    }
    Ok(emit)
}

fn unevidenced_target(candidate: impl Into<String>) -> TargetContractRef {
    let candidate = candidate.into();
    for backend_name in backend_names() {
        if candidate == backend_name
            || (backend_name == mncs_model::PORTABLE_WASM_MVP_BACKEND_NAME
                && candidate == "portable-wasm")
            || (backend_name == mncs_codegen::RESEARCH_BYTECODE_BACKEND_NAME
                && candidate == "research-bytecode")
        {
            if let Some(target) = target_for_backend(backend_name) {
                return target;
            }
        }
    }
    TargetContractRef::new(
        candidate,
        BTreeMap::new(),
        Vec::new(),
        vec!["target name is a candidate identifier, not target evidence".to_owned()],
    )
}

fn target_has_backend_adapter(target: &TargetContractRef) -> bool {
    backend_names()
        .into_iter()
        .filter_map(target_for_backend)
        .any(|known| known == *target)
}

/// Load a semantic program from either canonical manifest JSON or, when the
/// path ends in `.mncs`, directly from MNCS source text via the reference
/// front end.
fn load_program(path: &str) -> Result<Program, ExitCode> {
    load_program_with_seeds(path, &[])
}

/// Elaboration bridge shared by every manifest-consuming command
/// (P1-013/P2-003): host-requested generic instantiations compile in
/// from `seeds`, whether the program arrives as source or as semantic
/// JSON. Seed-free loads behave exactly as before.
fn load_program_with_seeds(
    path: &str,
    seeds: &[mncs_model::HostGenericSeedRequest],
) -> Result<Program, ExitCode> {
    if Path::new(path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("mncs"))
    {
        let source = read_source(path)?;
        let envelope = mncs_syntax::SourceEnvelope::inline(
            mncs_syntax::SourceArtifactKind::Program,
            path,
            source,
        );
        let resolver = FileModuleResolver::with_libraries(path);
        let front_end = ReferenceCompiler::default()
            .front_end_with_resolver_and_seeds(envelope, &resolver, seeds);
        let diagnostics = front_end.diagnostics.clone();
        let valid = front_end.is_valid();
        let program = front_end.program;
        match program.filter(|_| valid) {
            Some(program) => return Ok(program),
            None => {
                let _ = print_json(&diagnostics);
                return Err(ExitCode::from(2));
            }
        }
    }
    let input = read_source(path)?;
    let program = Program::from_json(&input).map_err(|error| {
        eprintln!("error: invalid semantic manifest: {error}");
        ExitCode::from(2)
    })?;
    let envelope = SourceEnvelope::new(
        SourceArtifactKind::Program,
        path.to_owned(),
        SourceOrigin {
            kind: SourceOriginKind::Path,
            locator: Some(path.to_owned()),
        },
        input.clone(),
    );
    specialize_json_program_with_seeds(program, seeds, &envelope.language_version, &input)
}

fn read_program_unvalidated(path: &str) -> Result<Program, ExitCode> {
    load_program(path)
}

fn write_compilation_outputs(
    output_dir: &Path,
    result: &CompilationResult,
    omit_result: bool,
) -> Result<(), std::io::Error> {
    fs::create_dir_all(output_dir)?;
    if !omit_result {
        write_pretty_json(output_dir.join("result.json"), result)?;
    }
    if let Some(semantic) = &result.emissions.semantic {
        write_pretty_json(output_dir.join("semantic.json"), semantic)?;
    }
    if let Some(hir) = &result.emissions.hir {
        write_pretty_json(output_dir.join("hir.json"), hir)?;
    }
    if let Some(ssa) = &result.emissions.ssa {
        write_pretty_json(output_dir.join("ssa.json"), ssa)?;
    }
    if let Some(plan) = &result.emissions.target_lowering_plan {
        write_pretty_json(output_dir.join("target-plan.json"), plan)?;
    }
    if let Some(backend) = &result.emissions.backend {
        write_pretty_json(output_dir.join("backend.json"), backend)?;
    }
    if let Some(evidence) = &result.evidence {
        write_pretty_json(output_dir.join("evidence.json"), evidence)?;
    }
    Ok(())
}

fn native_ssa_c11_command<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    let Some(path) = args.next() else {
        eprintln!("error: emit-native-ssa-c11 requires a normalized native SSA artifact");
        return ExitCode::from(2);
    };
    if args.next().is_some() {
        eprintln!("error: unexpected additional arguments");
        return ExitCode::from(2);
    }
    let native = match read_json::<NativeSsaScalarModule>(&path) {
        Ok(native) => native,
        Err(code) => return code,
    };
    match emit_verified_native_ssa_c11(&native) {
        Ok(source) => {
            print!("{source}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: native SSA C11 lowering refused: {error}");
            ExitCode::FAILURE
        }
    }
}

fn backend_execution_command<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    let Some(program_path) = args.next() else {
        eprintln!("error: execute-backend requires a program and execution request");
        return ExitCode::from(2);
    };
    let Some(request_path) = args.next() else {
        eprintln!("error: execute-backend requires an execution request");
        return ExitCode::from(2);
    };
    if args.next().is_some() {
        eprintln!("error: unexpected additional arguments");
        return ExitCode::from(2);
    }
    let program = match read_program_unvalidated(&program_path) {
        Ok(program) => program,
        Err(code) => return code,
    };
    let request_input = match read_source(&request_path) {
        Ok(input) => input,
        Err(code) => return code,
    };
    let (request, typed_arguments, expected_interface_identity) =
        match decode_execution_request(&request_input) {
            Ok(request) => request,
            Err(error) => {
                eprintln!("error: invalid execution request: {error}");
                return ExitCode::from(2);
            }
        };
    let request = match resolve_typed_request(&program, request, &typed_arguments) {
        Ok(request) => request,
        Err(error) => {
            eprintln!("error: typed execution request rejected: {error}");
            return ExitCode::from(2);
        }
    };
    if let Err(error) =
        verify_expected_interface_identity(&program, expected_interface_identity.as_deref())
    {
        eprintln!("error: typed execution request rejected: {error}");
        return ExitCode::from(2);
    }
    let ssa = match program.lower_to_ssa() {
        Ok(ssa) => ssa,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::from(2);
        }
    };
    let selected = selected_ssa_ref(&ssa);
    let lowered = lower_selected_ssa(
        &program,
        &ssa,
        selected.clone(),
        &portable_wasm_plan(selected),
    );
    let Some(artifact) = lowered.artifact else {
        eprintln!("error: portable backend lowering did not produce an artifact");
        let _ = print_json(&lowered);
        return ExitCode::FAILURE;
    };
    let result = execute_backend(&artifact, &request);
    let status = result.status;
    if !print_json(&result) {
        ExitCode::from(2)
    } else {
        execution_status_code(status)
    }
}

fn backend_compare_command<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    let Some(program_path) = args.next() else {
        eprintln!("error: check-backend-execution requires a program and corpus");
        return ExitCode::from(2);
    };
    let Some(corpus_path) = args.next() else {
        eprintln!("error: check-backend-execution requires a corpus");
        return ExitCode::from(2);
    };
    let program = match read_program_unvalidated(&program_path) {
        Ok(program) => program,
        Err(code) => return code,
    };
    let corpus = match read_json::<ExecutionCorpus>(&corpus_path) {
        Ok(corpus) => corpus,
        Err(code) => return code,
    };
    let ssa = match program.lower_to_ssa() {
        Ok(ssa) => ssa,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::from(2);
        }
    };
    let selected = selected_ssa_ref(&ssa);
    let lowered = lower_selected_ssa(
        &program,
        &ssa,
        selected.clone(),
        &portable_wasm_plan(selected),
    );
    let Some(artifact) = lowered.artifact else {
        eprintln!("error: portable backend lowering did not produce an artifact");
        return ExitCode::FAILURE;
    };
    let comparison = compare_body_ssa_and_backend(&program, &ssa, &artifact, &corpus, &[]);
    let ok = comparison.status == mncs_codegen::LayeredExecutionStatus::ConsistentOverCorpus;
    if !print_json(&comparison) {
        ExitCode::from(2)
    } else if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Contract-derived conformance: discover executable contract clauses,
/// generate deterministic cases, execute on the reference executor and each
/// requested backend, and emit an `mncs.conformance-report/1` evidence
/// document. Exit status is SUCCESS only when no case failed; UNKNOWN and
/// UNSUPPORTED outcomes are reported honestly in the document, never as
/// failures and never as passes.
fn conformance_command<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    let Some(program_path) = args.next() else {
        eprintln!("error: conformance requires a program path");
        print_usage();
        return ExitCode::from(2);
    };
    let mut options = mncs_conformance::ConformanceOptions {
        backends: vec![
            "mncs-portable-wasm-mvp".to_owned(),
            "mncs-research-bytecode".to_owned(),
        ],
        ..Default::default()
    };
    let mut output_path: Option<PathBuf> = None;
    let mut corpus_path: Option<PathBuf> = None;
    let mut attach_path: Option<PathBuf> = None;
    let mut rest = args.peekable();
    while let Some(flag) = rest.next() {
        let value =
            |name: &str, rest: &mut dyn Iterator<Item = String>| -> Result<String, ExitCode> {
                rest.next().ok_or_else(|| {
                    eprintln!("error: conformance {name} requires a value");
                    ExitCode::from(2)
                })
            };
        match flag.as_str() {
            "--seed" => {
                let text = match value("--seed", &mut rest) {
                    Ok(text) => text,
                    Err(code) => return code,
                };
                match text.parse::<u64>() {
                    Ok(seed) => options.seed = seed,
                    Err(_) => {
                        eprintln!("error: conformance --seed requires a u64");
                        return ExitCode::from(2);
                    }
                }
            }
            "--cases" => {
                let text = match value("--cases", &mut rest) {
                    Ok(text) => text,
                    Err(code) => return code,
                };
                match text.parse::<usize>() {
                    Ok(count) if count > 0 && count <= 512 => {
                        options.cases_per_predicate = count;
                    }
                    _ => {
                        eprintln!("error: conformance --cases requires 1..=512");
                        return ExitCode::from(2);
                    }
                }
            }
            "--backends" => {
                let text = match value("--backends", &mut rest) {
                    Ok(text) => text,
                    Err(code) => return code,
                };
                options.backends = text
                    .split(',')
                    .map(str::trim)
                    .filter(|entry| !entry.is_empty())
                    .map(ToOwned::to_owned)
                    .collect();
                if options.backends.is_empty() {
                    eprintln!("error: conformance --backends requires at least one backend");
                    return ExitCode::from(2);
                }
            }
            "--step-budget" => {
                let text = match value("--step-budget", &mut rest) {
                    Ok(text) => text,
                    Err(code) => return code,
                };
                match text.parse::<u64>() {
                    Ok(budget) if budget > 0 => options.step_budget = budget,
                    _ => {
                        eprintln!("error: conformance --step-budget requires a positive u64");
                        return ExitCode::from(2);
                    }
                }
            }
            "--predicate" => {
                let text = match value("--predicate", &mut rest) {
                    Ok(text) => text,
                    Err(code) => return code,
                };
                if text.trim().is_empty() {
                    eprintln!("error: conformance --predicate requires a name");
                    return ExitCode::from(2);
                }
                options.only_predicates.push(text);
            }
            "--output" => {
                let text = match value("--output", &mut rest) {
                    Ok(text) => text,
                    Err(code) => return code,
                };
                output_path = Some(PathBuf::from(text));
            }
            "--emit-corpus" => {
                let text = match value("--emit-corpus", &mut rest) {
                    Ok(text) => text,
                    Err(code) => return code,
                };
                corpus_path = Some(PathBuf::from(text));
            }
            "--attach-evidence" => {
                let text = match value("--attach-evidence", &mut rest) {
                    Ok(text) => text,
                    Err(code) => return code,
                };
                attach_path = Some(PathBuf::from(text));
            }
            other => {
                eprintln!("error: unknown conformance option {other:?}");
                return ExitCode::from(2);
            }
        }
    }
    let program = match read_program_for_execution(&program_path) {
        Ok(program) => program,
        Err(code) => return code,
    };
    let validation = program.validate();
    if !validation.valid {
        let _ = print_json(&validation);
        return ExitCode::FAILURE;
    }
    let report = mncs_conformance::run_conformance(&program, &options);
    if let Some(path) = attach_path {
        let mut evidenced = program.clone();
        let attached = mncs_conformance::attach_evidence(&mut evidenced, &report);
        if let Err(error) = write_pretty_json(path.clone(), &evidenced) {
            eprintln!("error: unable to write evidenced program: {error}");
            return ExitCode::from(2);
        }
        eprintln!(
            "attached {attached} conformance evidence claims to {}",
            path.display()
        );
    }
    if let Some(path) = corpus_path {
        let corpus = report.to_corpus(&program);
        if let Err(error) = write_pretty_json(path, &corpus) {
            eprintln!("error: unable to write conformance corpus: {error}");
            return ExitCode::from(2);
        }
    }
    if let Some(path) = output_path {
        if let Err(error) = write_pretty_json(path, &report) {
            eprintln!("error: unable to write conformance report: {error}");
            return ExitCode::from(2);
        }
    }
    if !print_json(&report) {
        return ExitCode::from(2);
    }
    if report.failed() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn validate_translation_command<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    let Some(kind) = args.next() else {
        eprintln!("error: validate-translation requires a transformation kind");
        return ExitCode::from(2);
    };
    let Some(program_path) = args.next() else {
        eprintln!("error: validate-translation requires a program");
        return ExitCode::from(2);
    };
    let corpus_path = args.next();
    let program = match read_program_unvalidated(&program_path) {
        Ok(program) => program,
        Err(code) => return code,
    };
    let before = match program.lower_to_ssa() {
        Ok(ssa) => ssa,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::from(2);
        }
    };
    let result = match kind.as_str() {
        "constant-folding" => {
            validate_constant_folding(&before, &generate::fold_constants(&before))
        }
        "unreachable-removal" => {
            validate_unreachable_removal(&before, &generate::remove_unreachable(&before))
        }
        "branch-simplification" => {
            validate_branch_simplification(&before, &generate::simplify_constant_branches(&before))
        }
        "checked-elision" => {
            let Some(corpus_path) = corpus_path else {
                eprintln!("error: checked-elision requires a corpus");
                return ExitCode::from(2);
            };
            let corpus = match read_json::<ExecutionCorpus>(&corpus_path) {
                Ok(corpus) => corpus,
                Err(code) => return code,
            };
            validate_checked_elision(
                &program,
                &before,
                &generate::rewrite_checked_to_wrapping(&before),
                &corpus,
            )
        }
        "backend-lowering" => {
            let Some(corpus_path) = corpus_path else {
                eprintln!("error: backend-lowering requires a corpus");
                return ExitCode::from(2);
            };
            let corpus = match read_json::<ExecutionCorpus>(&corpus_path) {
                Ok(corpus) => corpus,
                Err(code) => return code,
            };
            let selected = selected_ssa_ref(&before);
            let artifact = match lower_selected_ssa(
                &program,
                &before,
                selected.clone(),
                &portable_wasm_plan(selected),
            )
            .artifact
            {
                Some(artifact) => artifact,
                None => {
                    eprintln!("error: portable backend lowering did not produce an artifact");
                    return ExitCode::FAILURE;
                }
            };
            validate_backend_lowering(&program, &before, &artifact, &corpus, &[])
        }
        other => {
            eprintln!("error: unknown translation kind {other:?}");
            return ExitCode::from(2);
        }
    };
    let judgement = result.judgement;
    if !print_json(&result) {
        ExitCode::from(2)
    } else if judgement == mncs_model::TranslationJudgement::Fail {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &str) -> Result<T, ExitCode> {
    let input = read_source(path)?;
    serde_json::from_str(&input).map_err(|error| {
        eprintln!("error: {error}");
        ExitCode::from(2)
    })
}

/// Decode the execution wire document while keeping the typed host request
/// separate from the canonical `ExecutionRequest`.  The latter remains the
/// executor's stable internal form; the former is resolved by the
/// language-owned value contracts immediately before execution.
fn decode_execution_request(
    input: &str,
) -> Result<(ExecutionRequest, Vec<HostExecutionValue>, Option<String>), String> {
    let mut document: serde_json::Value = serde_json::from_str(input)
        .map_err(|error| format!("execution request JSON rejected: {error}"))?;
    let object = document
        .as_object_mut()
        .ok_or_else(|| "execution request must be a JSON object".to_owned())?;
    let typed_arguments = object
        .remove("typed_arguments")
        .map(|value| {
            serde_json::from_value::<Vec<HostExecutionValue>>(value)
                .map_err(|error| format!("typed_arguments rejected: {error}"))
        })
        .transpose()?
        .unwrap_or_default();
    let expected_interface_identity = object
        .remove("expected_interface_identity")
        .map(|value| {
            value
                .as_str()
                .filter(|identity| !identity.trim().is_empty())
                .map(str::to_owned)
                .ok_or_else(|| "expected_interface_identity must be a non-empty string".to_owned())
        })
        .transpose()?;
    if !typed_arguments.is_empty()
        && object
            .get("arguments")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|arguments| !arguments.is_empty())
    {
        return Err("arguments and typed_arguments are mutually exclusive".to_owned());
    }
    if !object.contains_key("arguments") {
        object.insert("arguments".to_owned(), serde_json::Value::Array(Vec::new()));
    }
    let request = serde_json::from_value::<ExecutionRequest>(document)
        .map_err(|error| format!("execution request rejected: {error}"))?;
    Ok((request, typed_arguments, expected_interface_identity))
}

fn verify_expected_interface_identity(
    program: &Program,
    expected: Option<&str>,
) -> Result<(), String> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let actual = mncs_codegen::language_owned_interface_identity(program);
    if expected != actual {
        return Err(format!(
            "interface_identity_mismatch: expected {expected}, loaded {actual}; regenerate the host binding"
        ));
    }
    Ok(())
}

fn resolve_typed_request(
    program: &Program,
    mut request: ExecutionRequest,
    typed_arguments: &[HostExecutionValue],
) -> Result<ExecutionRequest, String> {
    if typed_arguments.is_empty() {
        return Ok(request);
    }
    request.arguments = mncs_codegen::resolve_typed_arguments_for_program(
        program,
        &request.target.module,
        &request.target.function,
        typed_arguments,
    )?;
    Ok(request)
}

fn write_pretty_json(path: PathBuf, value: &impl Serialize) -> Result<(), std::io::Error> {
    let bytes = serde_json::to_vec_pretty(value).map_err(std::io::Error::other)?;
    fs::write(path, bytes)
}

fn read_program_for_execution(path: &str) -> Result<Program, ExitCode> {
    read_program_for_execution_with_seeds(path, &[])
}

/// Execution-path program loading (P1-013/P2-003): the program compiles
/// with the given host-requested generic instantiations so requests
/// naming them resolve. Seed-free loads behave exactly as before.
fn read_program_for_execution_with_seeds(
    path: &str,
    seeds: &[mncs_model::HostGenericSeedRequest],
) -> Result<Program, ExitCode> {
    // Source programs take the same elaboration bridge as every other
    // manifest-consuming command.
    if Path::new(path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("mncs"))
    {
        return load_program_with_seeds(path, seeds);
    }
    let input = read_source(path)?;
    let program = Program::from_json(&input).map_err(|error| {
        eprintln!("error: {error}");
        ExitCode::from(2)
    })?;
    let envelope = SourceEnvelope::new(
        SourceArtifactKind::Program,
        path.to_owned(),
        SourceOrigin {
            kind: SourceOriginKind::Path,
            locator: Some(path.to_owned()),
        },
        input.clone(),
    );
    specialize_json_program_with_seeds(program, seeds, &envelope.language_version, &input)
}

/// Seeds named by one execution request: empty for concrete targets, one
/// deduplicated seed for a generic target.
fn request_seeds(request: &ExecutionRequest) -> Vec<mncs_model::HostGenericSeedRequest> {
    if request.type_arguments.is_empty() {
        Vec::new()
    } else {
        vec![mncs_model::HostGenericSeedRequest::from_request(
            &request.target.module,
            &request.target.function,
            &request.type_arguments,
        )]
    }
}

fn execution_status_code(status: ExecutionStatus) -> ExitCode {
    match status {
        ExecutionStatus::Returned => ExitCode::SUCCESS,
        ExecutionStatus::InvalidRequest => ExitCode::from(2),
        ExecutionStatus::RuntimeFailure
        | ExecutionStatus::Unsupported
        | ExecutionStatus::BudgetExhausted => ExitCode::FAILURE,
    }
}

#[derive(Debug, Serialize)]
struct DiagnosticReport {
    obligations: Vec<DiagnosticObligation>,
    causal_slices: Vec<CausalSlice>,
}

fn diagnose(path: &str) -> ExitCode {
    let input = match read_source(path) {
        Ok(input) => input,
        Err(code) => return code,
    };
    let program = match Program::from_json(&input) {
        Ok(program) => program,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::from(2);
        }
    };
    let generated = program.generate_obligations();
    let graph = program.semantic_graph().ok();
    let mut diagnostics = Vec::new();
    let mut slices = Vec::new();
    for obligation in generated.obligations {
        if obligation.status == ObligationStatus::Pass {
            continue;
        }
        let mut diagnostic = DiagnosticObligation::new(
            SemanticId(format!("mncs:0.2:diagnostic:{}", obligation.identity.0)),
            obligation.subject.clone(),
            if obligation.method == "language-effect-closure" {
                DiagnosticCategory::Authority
            } else {
                DiagnosticCategory::Verification
            },
        );
        diagnostic.obligation = Some(obligation.identity.clone());
        diagnostic.evidence_state = match obligation.freshness {
            EvidenceFreshness::Stale => EvidenceState::Stale,
            EvidenceFreshness::Current | EvidenceFreshness::Unknown => EvidenceState::Unknown,
        };
        diagnostic.assumptions = obligation.assumptions;
        diagnostic.dependencies = obligation.dependencies;
        diagnostic.severity = if obligation.status == ObligationStatus::Fail {
            3
        } else {
            2
        };
        diagnostic.confidence = if obligation.status == ObligationStatus::Fail {
            Confidence::High
        } else {
            Confidence::Medium
        };
        diagnostic.fallback = obligation.fallback;
        diagnostic.message = format!(
            "{} obligation is {:?}",
            obligation.method, obligation.status
        );
        if let Some(graph) = &graph {
            slices.push(graph.causal_slice(&obligation.subject));
        } else {
            let mut nodes = vec![obligation.subject.clone()];
            nodes.extend(diagnostic.dependencies.iter().cloned());
            nodes.sort();
            nodes.dedup();
            slices.push(CausalSlice {
                schema_version: "0.2".to_owned(),
                root: obligation.subject,
                nodes,
                edges: Vec::new(),
                complete: false,
                limitations: vec![
                    "semantic graph unavailable because the program is invalid".to_owned(),
                    "slice contains dependency identities only".to_owned(),
                ],
            });
        }
        diagnostics.push(diagnostic);
    }
    let failed = !diagnostics.is_empty();
    if !print_json(&DiagnosticReport {
        obligations: diagnostics,
        causal_slices: slices,
    }) {
        ExitCode::from(2)
    } else if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

#[derive(Debug, Serialize)]
struct DiffReport {
    semantic: SemanticDiff,
    invalidation: mncs_model::InvalidationReport,
}

fn slice_command(mut args: impl Iterator<Item = String>) -> ExitCode {
    let Some(path) = args.next() else {
        eprintln!("error: slice requires a manifest path and semantic identity");
        return ExitCode::from(2);
    };
    let Some(identity) = args.next() else {
        eprintln!("error: slice requires a manifest path and semantic identity");
        return ExitCode::from(2);
    };
    if args.next().is_some() {
        eprintln!("error: unexpected additional arguments");
        return ExitCode::from(2);
    }
    let program = match read_valid_program(&path) {
        Ok(program) => program,
        Err(code) => return code,
    };
    let graph = match program.semantic_graph() {
        Ok(graph) => graph,
        Err(error) => {
            eprintln!("error: unable to construct graph: {error}");
            return ExitCode::from(2);
        }
    };
    if print_json(&graph.causal_slice(&SemanticId(identity))) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    }
}

fn impact_command(mut args: impl Iterator<Item = String>) -> ExitCode {
    let Some(path) = args.next() else {
        eprintln!("error: impact requires a manifest path and at least one --root identity");
        return ExitCode::from(2);
    };
    let mut roots = Vec::new();
    let mut max_depth = 4usize;
    let mut max_nodes = 256usize;
    let mut include_test_inventory = false;
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--include-test-inventory" => include_test_inventory = true,
            "--root" => {
                let Some(identity) = args.next() else {
                    eprintln!("error: impact --root requires an identity");
                    return ExitCode::from(2);
                };
                if identity.is_empty() {
                    eprintln!("error: impact --root identity cannot be empty");
                    return ExitCode::from(2);
                }
                roots.push(SemanticId(identity));
            }
            "--max-depth" => {
                let Some(value) = args.next() else {
                    eprintln!("error: impact --max-depth requires an integer");
                    return ExitCode::from(2);
                };
                max_depth = match value.parse() {
                    Ok(value) if value > 0 => value,
                    _ => {
                        eprintln!("error: impact --max-depth must be positive");
                        return ExitCode::from(2);
                    }
                };
            }
            "--max-nodes" => {
                let Some(value) = args.next() else {
                    eprintln!("error: impact --max-nodes requires an integer");
                    return ExitCode::from(2);
                };
                max_nodes = match value.parse() {
                    Ok(value) if value > 0 => value,
                    _ => {
                        eprintln!("error: impact --max-nodes must be positive");
                        return ExitCode::from(2);
                    }
                };
            }
            _ => {
                eprintln!("error: unexpected impact argument {argument:?}");
                return ExitCode::from(2);
            }
        }
    }
    if roots.is_empty() {
        eprintln!("error: impact requires at least one --root identity");
        return ExitCode::from(2);
    }
    let (program, source_subject, source_test_inventory) = if Path::new(&path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("mncs"))
    {
        let source = match read_source(&path) {
            Ok(source) => source,
            Err(code) => return code,
        };
        let envelope = SourceEnvelope::inline(SourceArtifactKind::Program, &path, source);
        let resolver = FileModuleResolver::with_libraries(&path);
        let front_end = ReferenceCompiler::default().front_end_with_resolver(envelope, &resolver);
        if !front_end.is_valid() {
            let _ = print_json(&front_end.diagnostics);
            return ExitCode::FAILURE;
        }
        let source_subject =
            front_end
                .test_inventory
                .as_ref()
                .map(|inventory| SourceSubjectProjection {
                    source_artifact_identity: inventory.source_artifact_identity.clone(),
                    module: inventory.module.clone(),
                    source_profile: inventory.source_profile.clone(),
                    subject_identity: inventory.subject_identity.to_string(),
                    subject_fingerprint: inventory.subject_fingerprint.clone(),
                });
        let Some(program) = front_end.program else {
            eprintln!("error: valid source front end did not produce a semantic program");
            return ExitCode::from(2);
        };
        let inventory = if include_test_inventory {
            match front_end.test_inventory {
                Some(inventory) => Some(SourceTestInventoryProjection {
                    schema_version: mncs_compiler::TEST_INVENTORY_SCHEMA_VERSION,
                    valid: true,
                    inventory,
                }),
                None => {
                    eprintln!("error: valid source front end did not produce its test inventory");
                    return ExitCode::from(2);
                }
            }
        } else {
            None
        };
        (program, source_subject, inventory)
    } else {
        (
            match read_valid_program(&path) {
                Ok(program) => program,
                Err(code) => return code,
            },
            None,
            None,
        )
    };
    let graph = match program.semantic_graph() {
        Ok(graph) => graph,
        Err(error) => {
            eprintln!("error: unable to construct graph: {error}");
            return ExitCode::from(2);
        }
    };
    let report = ImpactCommandReport {
        impact: graph.impact_neighborhood(&roots, max_depth, max_nodes),
        source_subject,
        source_test_inventory,
    };
    if print_json(&report) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    }
}

#[derive(Debug, Serialize)]
struct CandidateEvaluationReport {
    candidate: mncs_model::CandidateState,
    evaluation: CandidateEvaluation,
    protected_properties: mncs_model::ProtectedPropertyEvaluation,
}

fn evaluate_candidate_command(mut args: impl Iterator<Item = String>) -> ExitCode {
    let Some(baseline_path) = args.next() else {
        eprintln!("error: evaluate-candidate requires a baseline and proposal");
        return ExitCode::from(2);
    };
    let Some(proposal_path) = args.next() else {
        eprintln!("error: evaluate-candidate requires a baseline and proposal");
        return ExitCode::from(2);
    };
    if args.next().is_some() {
        eprintln!("error: unexpected additional arguments");
        return ExitCode::from(2);
    }
    let baseline = match read_valid_program(&baseline_path) {
        Ok(program) => program,
        Err(code) => return code,
    };
    let proposal_input = match read_source(&proposal_path) {
        Ok(input) => input,
        Err(code) => return code,
    };
    let proposal: mncs_model::RepairProposal = match serde_json::from_str(&proposal_input) {
        Ok(proposal) => proposal,
        Err(error) => {
            eprintln!("error: invalid repair proposal: {error}");
            return ExitCode::from(2);
        }
    };
    let candidate = match proposal.apply_isolated(&baseline) {
        Ok(candidate) => candidate,
        Err(error) => {
            eprintln!("error: candidate evaluation rejected: {error}");
            return ExitCode::FAILURE;
        }
    };
    let evaluation = candidate.evaluate(&DeterministicVerifier::default());
    let protected = candidate.evaluate_protected_properties(&proposal.protected_properties);
    let success = evaluation
        .verifier_results
        .iter()
        .all(|result| result.status == ObligationStatus::Pass)
        && protected
            .results
            .iter()
            .all(|result| result.status == mncs_model::ProtectedPropertyStatus::Preserved);
    if !print_json(&CandidateEvaluationReport {
        candidate,
        evaluation,
        protected_properties: protected,
    }) {
        ExitCode::from(2)
    } else if success {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn verify_issuance_command(mut args: impl Iterator<Item = String>) -> ExitCode {
    let Some(envelope_path) = args.next() else {
        eprintln!("error: verify-issuance requires envelope and trust-roots paths");
        return ExitCode::from(2);
    };
    let Some(trust_path) = args.next() else {
        eprintln!("error: verify-issuance requires envelope and trust-roots paths");
        return ExitCode::from(2);
    };
    if args.next().is_some() {
        eprintln!("error: unexpected additional arguments");
        return ExitCode::from(2);
    }
    let envelope_input = match read_source(&envelope_path) {
        Ok(input) => input,
        Err(code) => return code,
    };
    let trust_input = match read_source(&trust_path) {
        Ok(input) => input,
        Err(code) => return code,
    };
    let envelope: serde_json::Value = match serde_json::from_str(&envelope_input) {
        Ok(envelope) => envelope,
        Err(error) => {
            eprintln!("error: invalid issuance envelope: {error}");
            return ExitCode::from(2);
        }
    };
    let trust_raw: BTreeMap<String, String> = match serde_json::from_str(&trust_input) {
        Ok(roots) => roots,
        Err(error) => {
            eprintln!("error: invalid trust roots: {error}");
            return ExitCode::from(2);
        }
    };
    let mut trusted: BTreeMap<String, [u8; 32]> = BTreeMap::new();
    for (key_id, public_hex) in trust_raw {
        match issuance::pubkey_from_hex(&public_hex) {
            Ok(key) => {
                trusted.insert(key_id, key);
            }
            Err(error) => {
                eprintln!("error: invalid trust root: {error}");
                return ExitCode::from(2);
            }
        }
    }
    match issuance::verify_envelope_issuance(&envelope, &trusted) {
        Ok(key_id) => {
            println!("{{\"key_id\": \"{key_id}\"}}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: issuance rejected: {error}");
            ExitCode::FAILURE
        }
    }
}

fn verify_result_command(mut args: impl Iterator<Item = String>) -> ExitCode {
    let Some(manifest_path) = args.next() else {
        eprintln!("error: verify-result requires manifest, request, and result paths");
        return ExitCode::from(2);
    };
    let Some(request_path) = args.next() else {
        eprintln!("error: verify-result requires manifest, request, and result paths");
        return ExitCode::from(2);
    };
    let Some(result_path) = args.next() else {
        eprintln!("error: verify-result requires manifest, request, and result paths");
        return ExitCode::from(2);
    };
    if args.next().is_some() {
        eprintln!("error: unexpected additional arguments");
        return ExitCode::from(2);
    }
    let program = match read_valid_program(&manifest_path) {
        Ok(program) => program,
        Err(code) => return code,
    };
    let request_input = match read_source(&request_path) {
        Ok(input) => input,
        Err(code) => return code,
    };
    let result_input = match read_source(&result_path) {
        Ok(input) => input,
        Err(code) => return code,
    };
    let request: mncs_model::VerifierRequest = match serde_json::from_str(&request_input) {
        Ok(request) => request,
        Err(error) => {
            eprintln!("error: invalid verifier request: {error}");
            return ExitCode::from(2);
        }
    };
    let result = match mncs_model::VerifierResult::import_json(
        &result_input,
        &request,
        &program.semantic_identities(),
    ) {
        Ok(result) => result,
        Err(error) => {
            eprintln!("error: verifier result rejected: {error}");
            return ExitCode::FAILURE;
        }
    };
    let success =
        result.status == ObligationStatus::Pass && result.freshness == EvidenceFreshness::Current;
    if !print_json(&result) {
        ExitCode::from(2)
    } else if success {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn diff(before_path: &str, after_path: &str) -> ExitCode {
    let before = match read_valid_program(before_path) {
        Ok(program) => program,
        Err(code) => return code,
    };
    let after = match read_valid_program(after_path) {
        Ok(program) => program,
        Err(code) => return code,
    };
    let semantic = before.semantic_diff(&after);
    let invalidation = match before.invalidation_from(&after) {
        Ok(report) => report,
        Err(_) => {
            eprintln!("error: unable to compute invalidation report");
            return ExitCode::from(2);
        }
    };
    if print_json(&DiffReport {
        semantic,
        invalidation,
    }) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    }
}

fn compare(before_path: &str, after_path: &str) -> ExitCode {
    let before = match read_valid_program(before_path) {
        Ok(program) => program,
        Err(code) => return code,
    };
    let after = match read_valid_program(after_path) {
        Ok(program) => program,
        Err(code) => return code,
    };
    match before.semantic_delta(&after) {
        Ok(delta) if print_json(&delta) => ExitCode::SUCCESS,
        Ok(_) | Err(_) => {
            eprintln!("error: unable to compute semantic delta");
            ExitCode::from(2)
        }
    }
}

fn evidence_check(manifest_path: &str, program_path: &str) -> ExitCode {
    let manifest_input = match read_source(manifest_path) {
        Ok(input) => input,
        Err(code) => return code,
    };
    let manifest: EvidenceManifest = match serde_json::from_str(&manifest_input) {
        Ok(manifest) => manifest,
        Err(error) => {
            eprintln!("error: unable to parse evidence manifest: {error}");
            return ExitCode::from(2);
        }
    };
    let program = match read_valid_program(program_path) {
        Ok(program) => program,
        Err(code) => return code,
    };
    match manifest.assess_against(&program) {
        Ok(report) if print_json(&report) => ExitCode::SUCCESS,
        Ok(_) | Err(_) => {
            eprintln!("error: unable to assess evidence freshness");
            ExitCode::from(2)
        }
    }
}

#[derive(Debug, Serialize)]
struct SourceReport {
    path: String,
    metrics: SourceMetrics,
}

fn syntax_metrics(paths: Vec<String>) -> ExitCode {
    if paths.is_empty() {
        eprintln!("error: syntax-metrics requires at least one source path");
        print_usage();
        return ExitCode::from(2);
    }

    let mut reports = Vec::with_capacity(paths.len());
    for path in paths {
        let input = match read_source(&path) {
            Ok(input) => input,
            Err(code) => return code,
        };
        reports.push(SourceReport {
            path,
            metrics: analyze(&input),
        });
    }

    if print_json(&reports) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    }
}

#[derive(Debug, Deserialize)]
struct TournamentManifest {
    name: String,
    semantic_claims: Vec<String>,
    candidates: Vec<TournamentCandidate>,
}

#[derive(Debug, Deserialize)]
struct TournamentCandidate {
    name: String,
    role: String,
    path: String,
}

#[derive(Debug, Serialize)]
struct TournamentReport {
    name: String,
    claim_count: usize,
    candidates: Vec<CandidateReport>,
}

#[derive(Debug, Serialize)]
struct CandidateReport {
    name: String,
    role: String,
    path: String,
    lexical_units_per_claim_milli: usize,
    non_whitespace_characters_per_claim_milli: usize,
    metrics: SourceMetrics,
}

fn syntax_tournament(path: &str) -> ExitCode {
    let input = match read_source(path) {
        Ok(input) => input,
        Err(code) => return code,
    };

    let manifest: TournamentManifest = match serde_json::from_str(&input) {
        Ok(manifest) => manifest,
        Err(error) => {
            eprintln!("error: unable to parse tournament manifest {path:?}: {error}");
            return ExitCode::from(2);
        }
    };

    if manifest.semantic_claims.is_empty() {
        eprintln!("error: tournament must declare at least one semantic claim");
        return ExitCode::from(2);
    }
    if manifest.candidates.is_empty() {
        eprintln!("error: tournament must declare at least one candidate");
        return ExitCode::from(2);
    }

    let base = Path::new(path).parent().unwrap_or_else(|| Path::new("."));
    let claim_count = manifest.semantic_claims.len();
    let mut candidates = Vec::with_capacity(manifest.candidates.len());

    for candidate in manifest.candidates {
        let resolved_path = base.join(&candidate.path);
        let display_path = resolved_path.to_string_lossy().into_owned();
        let input = match read_source(&display_path) {
            Ok(input) => input,
            Err(code) => return code,
        };
        let metrics = analyze(&input);

        candidates.push(CandidateReport {
            name: candidate.name,
            role: candidate.role,
            path: candidate.path,
            lexical_units_per_claim_milli: per_claim_milli(metrics.lexical_units, claim_count),
            non_whitespace_characters_per_claim_milli: per_claim_milli(
                metrics.non_whitespace_characters,
                claim_count,
            ),
            metrics,
        });
    }

    let report = TournamentReport {
        name: manifest.name,
        claim_count,
        candidates,
    };

    if print_json(&report) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    }
}

fn per_claim_milli(value: usize, claim_count: usize) -> usize {
    value.saturating_mul(1000) / claim_count
}

/// Resolves imported module names against the directory of the root source
/// file using the dotted-path convention: `use a.b;` loads `<root>/a/b.mncs`.
/// Additional standard-library roots come from `MNCS_LIBRARY_PATH`
/// (`:`-separated directories searched after the source-local roots), so
/// external consumers can bind to `mncs.core.*` without vendoring the library
/// tree. The name identifies the candidate only; compatibility is established
/// by elaborating the resolved module.
struct FileModuleResolver {
    root: PathBuf,
    libraries: Vec<PathBuf>,
    bundle: Option<StdlibBundle>,
}

/// A pinned standard-library bundle from `MNCS_STDLIB_BUNDLE` (INGEST-P-008):
/// when set, the named bundle contributes its pinned modules as one more
/// resolution authority. Unset or empty means pure filesystem resolution;
/// an unreadable or unverifiable bundle fails the whole invocation closed
/// and loud — silently ignoring a requested pin would be a resolution lie.
fn bundle_from_env() -> Option<StdlibBundle> {
    let path = std::env::var("MNCS_STDLIB_BUNDLE").ok()?;
    if path.trim().is_empty() {
        return None;
    }
    let text = fs::read_to_string(&path).unwrap_or_else(|error| {
        eprintln!("error: unable to read MNCS_STDLIB_BUNDLE {path:?}: {error}");
        std::process::exit(2);
    });
    match StdlibBundle::from_json(&text) {
        Ok(bundle) => Some(bundle),
        Err(error) => {
            eprintln!("error: MNCS_STDLIB_BUNDLE {path:?} is unusable: {error}");
            std::process::exit(2);
        }
    }
}

impl FileModuleResolver {
    fn for_source(source_path: &str) -> Self {
        let mut root = PathBuf::from(source_path);
        root.pop();
        Self {
            root,
            libraries: Vec::new(),
            bundle: None,
        }
    }

    /// Source-local resolution plus every configured standard-library root
    /// plus the pinned bundle when `MNCS_STDLIB_BUNDLE` names one.
    fn with_libraries(source_path: &str) -> Self {
        let mut resolver = Self::for_source(source_path);
        resolver.libraries = library_roots();
        resolver.bundle = bundle_from_env();
        resolver
    }

    /// Source-local resolution plus explicitly supplied library roots.  The
    /// native test entrypoint uses this form so its dependency surface is
    /// visible in the invocation rather than hidden in a process environment.
    fn with_explicit_libraries(source_path: &str, libraries: &[PathBuf]) -> Self {
        let mut resolver = Self::for_source(source_path);
        resolver.libraries = if libraries.is_empty() {
            library_roots()
        } else {
            libraries.to_vec()
        };
        resolver.bundle = bundle_from_env();
        resolver
    }
}

/// Directories that may satisfy `use` targets beyond the importing file's own
/// directory tree. Deterministic order; missing entries are skipped so a stale
/// path degrades into an honest resolution miss instead of an error.
fn library_roots() -> Vec<PathBuf> {
    std::env::var("MNCS_LIBRARY_PATH")
        .unwrap_or_default()
        .split(':')
        .filter(|entry| !entry.is_empty())
        .map(PathBuf::from)
        .collect()
}

impl FileModuleResolver {
    /// Candidate paths for one module name under one root directory:
    /// the full dotted path, then a sibling named after the final segment.
    fn candidates(root: &std::path::Path, module: &str) -> Vec<PathBuf> {
        let dotted = module.replace('.', "/");
        let tail = module.rsplit('.').next().unwrap_or(module);
        let mut paths = vec![root.join(format!("{dotted}.mncs"))];
        let version_tailed = Self::split_version_tail(module);
        if let Some((head, _)) = version_tailed {
            paths.push(root.join(format!("{}.mncs", head.replace('.', "/"))));
        }
        if let Some(rest) = module.strip_prefix("mncs.") {
            paths.push(root.join(format!("{}.mncs", rest.replace('.', "/"))));
            if let Some((head, _)) = version_tailed {
                if let Some(stripped) = head.strip_prefix("mncs.") {
                    paths.push(root.join(format!("{}.mncs", stripped.replace('.', "/"))));
                }
            }
        }
        paths.push(root.join(format!("{tail}.mncs")));
        paths
    }

    fn split_version_tail(module: &str) -> Option<(&str, &str)> {
        let (head, last) = module.rsplit_once('.')?;
        let digits = last.strip_prefix('v')?;
        if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        if head.is_empty() || head.contains("..") {
            return None;
        }
        Some((head, last))
    }
}

impl ModuleResolver for FileModuleResolver {
    fn resolve(&self, module: &str) -> Option<SourceEnvelope> {
        match self.resolve_detailed(module) {
            ModuleResolutionOutcome::Resolved(envelope) => Some(*envelope),
            ModuleResolutionOutcome::NotFound | ModuleResolutionOutcome::Conflict(_) => None,
        }
    }

    fn resolve_detailed(&self, module: &str) -> ModuleResolutionOutcome {
        if module.is_empty()
            || !module
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '_')
            || module.starts_with('.')
            || module.ends_with('.')
            || module.contains("..")
        {
            return ModuleResolutionOutcome::NotFound;
        }
        // Deterministic layout search: the importing file's directory first,
        // then its parent (so files grouped in a subdirectory can import a
        // sibling tree rooted one level up), then each configured
        // standard-library root in order.
        let mut roots = vec![self.root.clone()];
        if let Some(parent) = self.root.parent() {
            roots.push(parent.to_path_buf());
        }
        roots.extend(self.libraries.iter().cloned());
        // Collect every compatible candidate instead of first-match-wins:
        // duplicate module identities fail closed (HARNESS-PRESSURE-008)
        // rather than silently shadowing one authority with another.
        // Candidates with byte-identical content (one file reachable through
        // several roots or spellings) are one authority, not a conflict.
        let mut authorities: Vec<(String, String)> = Vec::new();
        for root in roots {
            for path in Self::candidates(&root, module) {
                if let Ok(source) = fs::read_to_string(&path) {
                    let Some(declared) = mncs_syntax::declared_module_name(&source) else {
                        continue;
                    };
                    if !mncs_syntax::module_names_compatible(module, &declared) {
                        continue;
                    }
                    let locator = path.to_string_lossy().to_string();
                    if authorities.iter().any(|(known_locator, known_source)| {
                        known_locator == &locator || known_source == &source
                    }) {
                        continue;
                    }
                    authorities.push((locator, source));
                }
            }
        }
        // Pinned-bundle authority (INGEST-P-008): when `MNCS_STDLIB_BUNDLE`
        // names a bundle, its pinned modules join the same authority set
        // under the same rules — byte-identical content collapses to one
        // authority, divergent content for one identity fails closed as a
        // conflict naming both locators. The pin never silently shadows a
        // working tree, and a working tree never silently shadows the pin.
        if let Some(bundle) = &self.bundle {
            if let Some(envelope) = bundle.resolver().resolve(module) {
                let locator = envelope
                    .origin
                    .locator
                    .clone()
                    .unwrap_or_else(|| "stdlib-bundle".to_owned());
                let source = envelope.text.clone();
                if !authorities.iter().any(|(known_locator, known_source)| {
                    known_locator == &locator || known_source == &source
                }) {
                    authorities.push((locator, source));
                }
            }
        }
        match authorities.len() {
            0 => ModuleResolutionOutcome::NotFound,
            1 => {
                let (locator, source) = authorities.pop().expect("one authority");
                ModuleResolutionOutcome::Resolved(Box::new(SourceEnvelope::new(
                    SourceArtifactKind::Program,
                    locator.clone(),
                    SourceOrigin {
                        kind: SourceOriginKind::Path,
                        locator: Some(locator),
                    },
                    source,
                )))
            }
            _ => {
                let mut locators: Vec<String> = authorities
                    .into_iter()
                    .map(|(locator, _)| locator)
                    .collect();
                locators.sort();
                ModuleResolutionOutcome::Conflict(locators)
            }
        }
    }
}

fn read_source(path: &str) -> Result<String, ExitCode> {
    fs::read_to_string(path).map_err(|error| {
        eprintln!("error: unable to read {path:?}: {error}");
        ExitCode::from(2)
    })
}

fn write_native_test_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, bytes)
}

fn print_json<T: Serialize>(value: &T) -> bool {
    match serde_json::to_string_pretty(value) {
        Ok(json) => {
            println!("{json}");
            true
        }
        Err(error) => {
            eprintln!("error: unable to serialize report: {error}");
            false
        }
    }
}

fn print_usage() {
    eprintln!("MNCS language research tools");
    eprintln!();
    eprintln!("Usage:");
    eprintln!("  mncs validate <manifest.json>");
    eprintln!("  mncs language-inventory");
    eprintln!("  mncs declaration-inventory <program.mncs> [--syntax-only]");
    eprintln!("  mncs test-inventory <program.mncs>");
    eprintln!("  mncs impact <program.mncs> --include-test-inventory --root <semantic-id>");
    eprintln!("  mncs test <program.mncs> [--library ROOT ...] [--filter SELECTOR ...] [--test-identity ID ... | --verification-plan FILE] [--step-budget N] [--result FILE] [--check-result FILE] [--artifacts DIR] [--format json|text]");
    eprintln!("  mncs call <program.mncs> --module MODULE --function FUNCTION --args FILE [--library ROOT ...] [--step-budget N] [--result FILE] [--grant-process capability=executable] [--grant-structured capability] [--grant-fs capability=root-path]");
    eprintln!("  mncs run-structured ENTRY ARTIFACT ...");
    eprintln!("  mncs run-launcher TRUSTED-EXECUTABLE [ARG ...]");
    eprintln!("  mncs run-app DESCRIPTOR [--library ROOT ...] [--grant-read capability=path] [--grant-time capability] [--grant-process capability=executable] [--grant-structured capability] [--grant-fs capability=root-path] [--step-budget N] [-- APP_ARG ...]");
    eprintln!("  mncs run-app <program.mncs> --module MODULE --function FUNCTION --args FILE  (compatibility route)");
    eprintln!("  mncs process PROGRAM [--arg ARG ...] [--cwd DIR] [--env KEY=VALUE ...] [--stdin FILE] [--stdout-limit N] [--stderr-limit N] [--deadline-ms N] [--result FILE]");
    eprintln!("  mncs canonicalize <manifest.json>");
    eprintln!("  mncs identity <manifest.json>");
    eprintln!("  mncs graph <manifest.json>");
    eprintln!("  mncs evidence-manifest <manifest.json>");
    eprintln!("  mncs ir <manifest.json>");
    eprintln!("  mncs ssa <manifest.json>");
    eprintln!("  mncs obligations <manifest.json>");
    eprintln!("  mncs verify <manifest.json>");
    eprintln!("  mncs diagnose <manifest.json>");
    eprintln!("  mncs body <manifest.json>");
    eprintln!("  mncs trace <manifest.json>");
    eprintln!("  mncs verifier-request <manifest.json>");
    eprintln!("  mncs execute <program.json> <execution-request.json>");
    eprintln!("  mncs observe <program.mncs|program.json> <execution-request.json> [--capture none|failure-only|selected|bounded|diagnostic] [--max-events N] [--max-values N] [--max-value-bytes N] [--operation ID]");
    eprintln!("  mncs execute-ssa <program.json> <execution-request.json>");
    eprintln!("  mncs compare-execution <baseline.json> <candidate.json> <corpus.json>");
    eprintln!("  mncs check-lowering-execution <program.json> <corpus.json>");
    eprintln!("  mncs compile <program.json|program.mncs> [--include-tests|--exclude-tests] [--emit semantic,hir,ssa,evidence,target-plan,backend] [--output-dir DIR] [--target TARGET] [--quiet] [--omit-result]");
    eprintln!("  mncs compile <program> --proof <artifact.json> [--proof-operation OP]  (RFC 0007 tranche-0.2 proof ingestion)");
    eprintln!("  mncs abi <program.mncs|program.json>");
    eprintln!("  mncs execute-backend <program.json> <execution-request.json>");
    eprintln!("  mncs emit-native-ssa-c11 <normalized-native-ssa.json>");
    eprintln!("  mncs check-backend-execution <program.json> <corpus.json>");
    eprintln!("  mncs conformance <program.mncs|program.json> [--seed N] [--cases N] [--backends a,b,c] [--step-budget N] [--predicate NAME] [--output FILE] [--emit-corpus FILE] [--attach-evidence PROGRAM.json]");
    eprintln!("  mncs validate-translation <kind> <program.json> [corpus.json]");
    eprintln!("  mncs compiler-architecture");
    eprintln!("  mncs compiler-study <program.json> [--node-id NODE] [--target TARGET] [--family-reference]");
    eprintln!("  mncs source-study <program.mncs> [--node-id NODE]");
    eprintln!("  mncs experiment plan <program.mncs> --backend BACKEND --corpus CORPUS [--output-dir DIR]");
    eprintln!("  mncs experiment run <program.mncs> --backend BACKEND --corpus CORPUS [--output-dir DIR] [--node-id NODE]");
    eprintln!("  mncs experiment execute <backend-artifact.json> <corpus.json> [--baseline RESULT.json --output-dir DIR]");
    eprintln!("  mncs experiment inspect <result.json>");
    eprintln!("  mncs experiment compare <left-result.json> <right-result.json>");
    eprintln!(
        "  mncs experiment refine <baseline-result.json> <candidate-result.json>... [--budget N]"
    );
    eprintln!("  mncs experiment rust-control <result.json> <equivalent-control.rs>");
    eprintln!("  mncs experiment matrix");
    eprintln!("  mncs corpus lint <program.mncs|program.json> <corpus.json>");
    eprintln!("  mncs bundle generate --library DIR --output FILE [--commit HASH]");
    eprintln!("  mncs bundle verify <bundle.json>");
    eprintln!("  mncs diff <before.json> <after.json>");
    eprintln!("  mncs compare <before.json> <after.json>");
    eprintln!("  mncs slice <manifest.json> <semantic-identity>");
    eprintln!("  mncs impact <manifest.json> --root <semantic-identity> [--root <identity> ...] [--max-depth N] [--max-nodes N]");
    eprintln!("  mncs evaluate-candidate <baseline.json> <proposal.json>");
    eprintln!("  mncs verify-result <manifest.json> <request.json> <result.json>");
    eprintln!("  mncs verify-issuance <envelope.json> <trust-roots.json>");
    eprintln!("  mncs evidence-check <evidence.json> <current.json>");
    eprintln!("  mncs syntax-metrics <source> [source ...]");
    eprintln!("  mncs syntax-tournament <tournament.json>");
}

#[cfg(test)]
mod application_output_tests {
    use super::{application_exit_from_output, ExecutionValue, SemanticId};
    use mncs_model::IntegerType;

    fn sequence(items: Vec<ExecutionValue>) -> ExecutionValue {
        ExecutionValue::Sequence {
            values: items.into(),
        }
    }

    #[test]
    fn paged_stdout_preserves_order_and_flat_exit_bounds() {
        let bytes = |n| sequence(vec![ExecutionValue::Byte { value: 65 }; n]);
        let read = |name: &str, stdout: ExecutionValue| {
            application_exit_from_output(&[ExecutionValue::Record {
                type_identity: SemanticId("fixture".into()),
                name: name.into(),
                fields: vec![
                    (
                        "exit_code".into(),
                        ExecutionValue::Integer {
                            value: 0,
                            ty: IntegerType {
                                bits: 64,
                                signed: true,
                            },
                        },
                    ),
                    ("stdout".into(), stdout),
                    ("stderr".into(), bytes(0)),
                ]
                .into(),
            }])
        };
        let pages = sequence(vec![
            bytes(4096),
            sequence(vec![ExecutionValue::Byte { value: 66 }]),
        ]);
        let (out, _, _) = read("PagedApplicationExit", pages).unwrap();
        assert_eq!(out.len(), 4097);
        assert_eq!(out[4096], 66);
        assert!(read("ApplicationExit", bytes(1025)).is_err());
        assert!(read("PagedApplicationExit", sequence(vec![bytes(4097)])).is_err());
        assert!(read("PagedApplicationExit", sequence(vec![bytes(0); 1025])).is_err());
        assert!(read("PagedApplicationExit", bytes(1)).is_err());
    }
}
