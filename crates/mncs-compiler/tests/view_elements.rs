use mncs_compiler::ReferenceCompiler;
use mncs_model::{
    ExecutionPolicy, ExecutionRequest, ExecutionStatus, ExecutionTarget, ExecutionValue,
};
use mncs_syntax::{SourceArtifactKind, SourceEnvelope};

fn compile(source: &str) -> mncs_compiler::SourceFrontEndResult {
    ReferenceCompiler::default().front_end(SourceEnvelope::inline(
        SourceArtifactKind::Program,
        "view-elements",
        source.to_owned(),
    ))
}

#[test]
fn sequence_elements_widen_views_without_padding() {
    let gap: mncs_model::CapabilityGap = serde_json::from_str(include_str!(
        "../../../examples/capability-gaps/view-elements.json"
    ))
    .unwrap();
    gap.verify_identity().unwrap();
    let source = include_str!("../../../examples/view-elements.mncs");
    let front = compile(source);
    assert!(front.is_valid(), "{:?}", front.diagnostics);
    let program = front.program.unwrap();
    for other in ["[u64; up_to 8]", "[byte; 8]"] {
        assert!(
            !compile(&source.replace("[byte; up_to 8]", other)).is_valid(),
            "{other}"
        );
    }
    let request = ExecutionRequest {
        schema_version: mncs_model::EXECUTION_REQUEST_SCHEMA_VERSION.to_owned(),
        target: ExecutionTarget {
            module: "example.view_elements".into(),
            function: "run".into(),
        },
        arguments: vec![],
        step_budget: 100_000,
        policy: ExecutionPolicy {
            effects: mncs_model::EffectExecutionPolicy::Realize,
        },
        host_grants: vec![],
        type_arguments: vec![],
        call_depth_budget: None,
    };
    let body = mncs_model::execute_with_policy(&program, &request);
    let ssa = mncs_model::execute_ssa(&program, &request);
    assert_eq!(body.status, ExecutionStatus::Returned, "{body:?}");
    assert_eq!(body.status, ssa.status);
    assert_eq!(body.returned, ssa.returned);
    assert!(matches!(
        body.returned[0],
        ExecutionValue::Integer { value: 6, .. }
    ));
    // Profile 0.19 inserts a checked narrow. Three bytes cannot fit two.
    let narrow = compile(&source.replace("[byte; up_to 8]", "[byte; up_to 2]"));
    let program = narrow.program.unwrap();
    let body = mncs_model::execute_with_policy(&program, &request);
    let ssa = mncs_model::execute_ssa(&program, &request);
    assert_ne!(body.status, ExecutionStatus::Returned);
    assert_eq!(body.status, ssa.status);
}

#[test]
fn selection_widens_either_candidate_without_padding() {
    let gap: mncs_model::CapabilityGap = serde_json::from_str(include_str!(
        "../../../examples/capability-gaps/view-selection.json"
    ))
    .unwrap();
    gap.verify_identity().unwrap();
    let source = include_str!("../../../examples/view-selection.mncs");
    let front = compile(source);
    assert!(front.is_valid(), "{:?}", front.diagnostics);
    let program = front.program.unwrap();
    for other in ["[u64; up_to 8]", "[byte; 8]"] {
        assert!(
            !compile(&source.replace("let left: [byte; up_to 8]", &format!("let left: {other}")))
                .is_valid(),
            "{other}"
        );
    }
    let request = ExecutionRequest {
        schema_version: mncs_model::EXECUTION_REQUEST_SCHEMA_VERSION.to_owned(),
        target: ExecutionTarget {
            module: "example.view_selection".into(),
            function: "run".into(),
        },
        arguments: vec![],
        step_budget: 100_000,
        policy: ExecutionPolicy {
            effects: mncs_model::EffectExecutionPolicy::Realize,
        },
        host_grants: vec![],
        type_arguments: vec![],
        call_depth_budget: None,
    };
    let body = mncs_model::execute_with_policy(&program, &request);
    let ssa = mncs_model::execute_ssa(&program, &request);
    assert_eq!(body.status, ExecutionStatus::Returned, "{body:?}");
    assert_eq!(body.status, ssa.status);
    assert_eq!(body.returned, ssa.returned);
    assert!(matches!(
        body.returned[0],
        ExecutionValue::Integer { value: 3553, .. }
    ));
    // Profile 0.19 inserts a checked narrow. Three bytes cannot fit two.
    let narrow = compile(&source.replace("let left: [byte; up_to 8]", "let left: [byte; up_to 2]"));
    let program = narrow.program.unwrap();
    let body = mncs_model::execute_with_policy(&program, &request);
    let ssa = mncs_model::execute_ssa(&program, &request);
    assert_ne!(body.status, ExecutionStatus::Returned);
    assert_eq!(body.status, ssa.status);
}
