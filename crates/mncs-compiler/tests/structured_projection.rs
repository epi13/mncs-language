use mncs_compiler::ReferenceCompiler;
use mncs_model::{
    ExecutionPolicy, ExecutionRequest, ExecutionStatus, ExecutionTarget, ExecutionValue, HostGrant,
};
use mncs_syntax::{SourceArtifactKind, SourceEnvelope};

fn project(width: usize) -> mncs_compiler::SourceFrontEndResult {
    let mut policy = br#"{"answer":42}"#.to_vec();
    policy.resize(width, b' ');
    ReferenceCompiler::default().front_end(SourceEnvelope::inline(
        SourceArtifactKind::Program,
        "projection-policy",
        format!(
            "mncs 0.19;
module example.projection;
record Input {{ answer: u64 }}
fn read() -> (result: u64)
    capability tree effect structured_read authorized_by tree
{{
    let input: Input = structured_project([105,110], [118,49], {policy:?});
    return input.answer;
}}"
        ),
    ))
}

#[test]
fn projection_policy_limit_agrees_across_executors() {
    let front = project(4096);
    assert!(front.is_valid(), "{:?}", front.diagnostics);
    let program = front.program.unwrap();
    assert!(!project(4097).is_valid());
    let root = std::env::temp_dir().join(format!("mncs-projection-limit-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("in"), br#"{"schema_version":"v1"}"#).unwrap();
    let request = ExecutionRequest {
        schema_version: mncs_model::EXECUTION_REQUEST_SCHEMA_VERSION.to_owned(),
        target: ExecutionTarget {
            module: "example.projection".into(),
            function: "read".into(),
        },
        arguments: vec![],
        step_budget: 100_000,
        policy: ExecutionPolicy {
            effects: mncs_model::EffectExecutionPolicy::Realize,
        },
        host_grants: vec![HostGrant {
            capability: "tree".into(),
            locator: root.to_string_lossy().into_owned(),
            bytes: vec![],
        }],
        type_arguments: vec![],
        call_depth_budget: None,
    };
    let body = mncs_model::execute_with_policy(&program, &request);
    let ssa = mncs_model::execute_ssa(&program, &request);
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(body.status, ExecutionStatus::Returned, "{body:?}");
    assert_eq!(body.status, ssa.status);
    assert_eq!(body.returned, ssa.returned);
    assert!(matches!(
        body.returned[0],
        ExecutionValue::Integer { value: 42, .. }
    ));
}

#[test]
fn toml_projection_agrees_across_executors() {
    let gap: mncs_model::CapabilityGap = serde_json::from_str(include_str!(
        "../../../examples/capability-gaps/structured-toml.json"
    ))
    .unwrap();
    gap.verify_identity().unwrap();
    let front = ReferenceCompiler::default().front_end(SourceEnvelope::inline(
        SourceArtifactKind::Program,
        "toml-projection",
        format!(
            "mncs 0.19;
module example.projection;
record Data {{ answer: u64 }}
record Input {{ document: Data }}
fn read() -> (result: u64)
    capability tree effect structured_read authorized_by tree
{{
    let input: Input = structured_project([105,110], {:?}, {:?});
    return input.document.answer;
}}",
            b"mncs.structured-toml/1", br#"{"document.answer":"count"}"#
        ),
    ));
    assert!(front.is_valid(), "{:?}", front.diagnostics);
    let program = front.program.unwrap();
    let root = std::env::temp_dir().join(format!("mncs-toml-projection-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("in"), b"count=42").unwrap();
    let request = ExecutionRequest {
        schema_version: mncs_model::EXECUTION_REQUEST_SCHEMA_VERSION.to_owned(),
        target: ExecutionTarget {
            module: "example.projection".into(),
            function: "read".into(),
        },
        arguments: vec![],
        step_budget: 100_000,
        policy: ExecutionPolicy {
            effects: mncs_model::EffectExecutionPolicy::Realize,
        },
        host_grants: vec![HostGrant {
            capability: "tree".into(),
            locator: root.to_string_lossy().into_owned(),
            bytes: vec![],
        }],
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
        ExecutionValue::Integer { value: 42, .. }
    ));

    std::fs::write(root.join("in"), b"count=1\ncount=2").unwrap();
    let bad = mncs_model::execute_with_policy(&program, &request);
    assert_eq!(bad.status, ExecutionStatus::InvalidRequest);
    assert_eq!(
        bad.status,
        mncs_model::execute_ssa(&program, &request).status
    );
    std::fs::remove_dir_all(root).unwrap();
}
