use mncs_compiler::ReferenceCompiler;
use mncs_model::{
    ExecutionPolicy, ExecutionRequest, ExecutionStatus, ExecutionTarget, ExecutionValue, HostGrant,
};
use mncs_syntax::{SourceArtifactKind, SourceEnvelope};

fn listing(profile: &str, authority: &str) -> mncs_compiler::SourceFrontEndResult {
    ReferenceCompiler::default().front_end(SourceEnvelope::inline(
        SourceArtifactKind::Program,
        "file-listing",
        format!(
            "mncs {profile};
module example.files;
fn list() -> (result: u64)
    {authority}
{{
    let suffix: [byte; up_to 64] = [46,114,115];
    let files: [[byte; up_to 4096]; up_to 4096] = fs_list_files(1, suffix);
    return files.len;
}}"
        ),
    ))
}

#[test]
fn listing_requires_profile_and_declared_authority() {
    assert!(!listing("0.18", "capability tree effect fs_list authorized_by tree").is_valid());
    assert!(!listing("0.19", "").is_valid());
    assert!(!listing("0.19", "capability tree effect fs_read authorized_by tree").is_valid());
}

#[test]
fn listing_agrees_across_executors_and_requires_a_grant() {
    let front = listing("0.19", "capability tree effect fs_list authorized_by tree");
    assert!(front.is_valid(), "{:?}", front.diagnostics);
    let program = front.program.unwrap();
    let mut request = ExecutionRequest {
        schema_version: mncs_model::EXECUTION_REQUEST_SCHEMA_VERSION.to_owned(),
        target: ExecutionTarget {
            module: "example.files".into(),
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
    for granted in [false, true] {
        if granted {
            request.host_grants.push(HostGrant {
                capability: "tree".into(),
                locator: concat!(env!("CARGO_MANIFEST_DIR"), "/tests").into(),
                bytes: Vec::new(),
            });
        }
        let body = mncs_model::execute_with_policy(&program, &request);
        let ssa = mncs_model::execute_ssa(&program, &request);
        assert_eq!(body.status, ssa.status);
        assert_eq!(body.returned, ssa.returned);
        if granted {
            assert_eq!(body.status, ExecutionStatus::Returned);
            assert!(matches!(body.returned[0], ExecutionValue::Integer { value, .. } if value > 0));
        } else {
            assert_eq!(body.status, ExecutionStatus::InvalidRequest);
        }
    }
}
