use mncs_compiler::ReferenceCompiler;
use mncs_model::{
    ExecutionPolicy, ExecutionRequest, ExecutionStatus, ExecutionTarget, ExecutionValue, HostGrant,
};
use mncs_syntax::{SourceArtifactKind, SourceEnvelope};

fn digest(profile: &str, authority: &str, bound: usize) -> mncs_compiler::SourceFrontEndResult {
    ReferenceCompiler::default().front_end(SourceEnvelope::inline(
        SourceArtifactKind::Program,
        "paged-digest",
        format!(
            "mncs {profile};
module example.pages;
fn digest() -> (result: [byte; 32])
    {authority}
{{
    let pages: [[byte; up_to 1024]; up_to {bound}] = [[97],[],[98,99]];
    return sha256_pages(pages);
}}"
        ),
    ))
}

#[test]
fn digest_checks_profile_shape_and_authority() {
    let authority = "capability hash effect sha256_digest authorized_by hash";
    assert!(!digest("0.18", authority, 3).is_valid());
    assert!(!digest("0.19", "", 3).is_valid());
    assert!(!digest("0.19", authority, 1025).is_valid());
    let front = digest("0.19", authority, 3);
    assert!(front.is_valid(), "{:?}", front.diagnostics);
    let program = front.program.unwrap();
    let mut request = ExecutionRequest {
        schema_version: mncs_model::EXECUTION_REQUEST_SCHEMA_VERSION.into(),
        target: ExecutionTarget {
            module: "example.pages".into(),
            function: "digest".into(),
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
                capability: "hash".into(),
                locator: "crypto".into(),
                bytes: vec![],
            });
        }
        let body = mncs_model::execute_with_policy(&program, &request);
        let ssa = mncs_model::execute_ssa(&program, &request);
        assert_eq!(body.status, ssa.status);
        assert_eq!(body.returned, ssa.returned);
        if granted {
            assert_eq!(body.status, ExecutionStatus::Returned);
            let ExecutionValue::Sequence { values } = &body.returned[0] else {
                panic!("expected byte sequence")
            };
            let hex: String = values
                .iter()
                .map(|v| match v {
                    ExecutionValue::Byte { value } => format!("{value:02x}"),
                    _ => panic!("expected byte"),
                })
                .collect();
            assert_eq!(
                hex,
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
            );
        } else {
            assert_eq!(body.status, ExecutionStatus::InvalidRequest);
        }
    }
}
