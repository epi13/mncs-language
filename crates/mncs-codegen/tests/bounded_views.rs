//! STDLIB-P-005 and P-006. Exercise actual backend values, not just emission.
use mncs_codegen::{execute_backend, lower_with_backend, plan_for_backend, selected_ssa_ref};
use mncs_model::{ExecutionCorpus, ExecutionStatus};
use mncs_syntax::{SourceArtifactKind, SourceEnvelope};

#[test]
fn literal_and_specialized_views_preserve_length_and_elements() {
    let envelope = SourceEnvelope::inline(
        SourceArtifactKind::Program,
        "bounded-views",
        include_str!("../../../examples/source/backend-conformance/bounded-views.mncs").to_owned(),
    );
    let parsed = mncs_syntax::parse(&envelope);
    let program = mncs_compiler::elaborate_program(&parsed.ast.unwrap()).unwrap();
    let ssa = program.lower_to_ssa().unwrap();
    let corpus: ExecutionCorpus = serde_json::from_str(include_str!(
        "../../../examples/execution/backend-conformance/bounded-views.json"
    ))
    .unwrap();
    assert_eq!(corpus.cases.len(), 5);
    let selected = selected_ssa_ref(&ssa);
    for backend in [
        "mncs-research-bytecode",
        "mncs-portable-wasm-mvp",
        "mncs-cranelift",
        "mncs-c11",
        "mncs-llvm-ir",
    ] {
        let plan = plan_for_backend(backend, selected.clone()).unwrap();
        let result = lower_with_backend(backend, &program, &ssa, selected.clone(), &plan);
        let artifact = result
            .artifact
            .unwrap_or_else(|| panic!("{backend}: {:?}", result.diagnostics));
        for case in &corpus.cases {
            let run = execute_backend(&artifact, &case.request);
            // Match the native suite on hosts without a compiler or JIT target.
            if run.status == ExecutionStatus::Unsupported
                && matches!(backend, "mncs-c11" | "mncs-llvm-ir" | "mncs-cranelift")
                && run.failure.as_ref().is_some_and(|f| {
                    f.reason.contains("unavailable toolchain")
                        || f.reason.contains("unsupported target")
                })
            {
                eprintln!("{backend} unavailable on this host: {:?}", run.failure);
                break;
            }
            assert_eq!(
                run.status,
                ExecutionStatus::Returned,
                "{backend} {}: {:?}",
                case.id,
                run.failure
            );
            assert_eq!(
                &run.returned,
                case.expected.as_ref().unwrap(),
                "{backend} {}",
                case.id
            );
        }
    }
}
