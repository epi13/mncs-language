use mncs_compiler::ReferenceCompiler;
use mncs_model::{
    ExecutionPolicy, ExecutionRequest, ExecutionStatus, ExecutionTarget, ExecutionValue, HostGrant,
};
use mncs_syntax::{SourceArtifactKind, SourceEnvelope};

fn publication(profile: &str, authority: &str) -> mncs_compiler::SourceFrontEndResult {
    ReferenceCompiler::default().front_end(SourceEnvelope::inline(
        SourceArtifactKind::Program,
        "file-publication",
        format!(
            "mncs {profile};
module example.publication;
fn list() -> (result: u64)
    {authority}
{{
    let pages: [[byte; up_to 4096]; up_to 2] = [[123,34,115,99,104,101,109,97],[95,118,101,114,115,105,111,110,34,58,34,118,49,34,125]];
    return structured_publish([111,117,116], [118,49], pages, []);
}}"
        ),
    ))
}

#[test]
fn publication_requires_profile_and_declared_authority() {
    assert!(!publication(
        "0.18",
        "capability tree effect structured_write authorized_by tree"
    )
    .is_valid());
    assert!(!publication("0.19", "").is_valid());
    assert!(!publication(
        "0.19",
        "capability tree effect structured_read authorized_by tree"
    )
    .is_valid());
}

#[test]
fn publication_agrees_across_executors_and_requires_a_grant() {
    let front = publication(
        "0.19",
        "capability tree effect structured_write authorized_by tree",
    );
    assert!(front.is_valid(), "{:?}", front.diagnostics);
    let program = front.program.unwrap();
    let mut request = ExecutionRequest {
        schema_version: mncs_model::EXECUTION_REQUEST_SCHEMA_VERSION.to_owned(),
        target: ExecutionTarget {
            module: "example.publication".into(),
            function: "list".into(),
        },
        arguments: vec![],
        step_budget: 100,
        policy: ExecutionPolicy {
            effects: mncs_model::EffectExecutionPolicy::Realize,
        },
        host_grants: vec![],
        type_arguments: vec![],
        call_depth_budget: None,
    };
    let root = std::env::temp_dir().join(format!("mncs-publication-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    for granted in [false, true] {
        if granted {
            request.host_grants.push(HostGrant {
                capability: "tree".into(),
                locator: root.to_string_lossy().into_owned(),
                bytes: Vec::new(),
            });
        }
        let body = mncs_model::execute_with_policy(&program, &request);
        let file = root.join("out");
        if granted {
            assert_eq!(std::fs::read(&file).unwrap(), br#"{"schema_version":"v1"}"#);
            std::fs::remove_file(&file).unwrap();
        }
        let ssa = mncs_model::execute_ssa(&program, &request);
        assert_eq!(body.status, ssa.status);
        assert_eq!(body.returned, ssa.returned);
        if granted {
            assert_eq!(body.status, ExecutionStatus::Returned);
            assert_eq!(std::fs::read(&file).unwrap(), br#"{"schema_version":"v1"}"#);
            assert!(matches!(body.returned[0], ExecutionValue::Integer { value, .. } if value > 0));
        } else {
            assert_eq!(body.status, ExecutionStatus::InvalidRequest);
        }
    }
    std::fs::remove_dir_all(root).unwrap();
}
