use mncs_compiler::ReferenceCompiler;
use mncs_model::{
    ExecutionPolicy, ExecutionRequest, ExecutionStatus, ExecutionTarget, ExecutionValue,
};
use mncs_syntax::{SourceArtifactKind, SourceEnvelope};

fn comparison(profile: &str, ty: &str, op: &str) -> mncs_compiler::SourceFrontEndResult {
    ReferenceCompiler::default().front_end(SourceEnvelope::inline(
        SourceArtifactKind::Program,
        "byte-sequence-comparison",
        format!("mncs {profile};\nmodule example.views;\nfn compare(a: {ty}, b: {ty}) -> (result: bool) {{ return a {op} b; }}\n"),
    ))
}

fn bytes(data: &[u8]) -> ExecutionValue {
    ExecutionValue::Sequence {
        values: data
            .iter()
            .map(|v| ExecutionValue::Byte {
                value: i128::from(*v),
            })
            .collect::<Vec<_>>()
            .into(),
    }
}

#[test]
fn compare_views_by_unsigned_contents_and_logical_length() {
    let prefix = vec![255; 4095];
    let mut a = prefix.clone();
    a.push(128);
    let mut b = prefix.clone();
    b.push(129);
    for op in ["==", "!=", "<", ">", "<=", ">="] {
        let front = comparison("0.19", "[byte; up_to 4096]", op);
        assert!(front.is_valid(), "{:?}", front.diagnostics);
        let program = front.program.unwrap();
        for (left, right) in [
            (&[][..], &[][..]),
            (&[][..], &[0][..]),
            (&[128][..], &[127][..]),
            (&a[..], &b[..]),
            (&b[..], &a[..]),
            (&prefix[..], &a[..]),
            (&a[..], &a[..]),
        ] {
            let request = ExecutionRequest {
                schema_version: mncs_model::EXECUTION_REQUEST_SCHEMA_VERSION.to_owned(),
                target: ExecutionTarget {
                    module: "example.views".into(),
                    function: "compare".into(),
                },
                arguments: vec![bytes(left), bytes(right)],
                step_budget: 32,
                policy: ExecutionPolicy::default(),
                host_grants: vec![],
                type_arguments: vec![],
                call_depth_budget: None,
            };
            let expected = match op {
                "==" => left == right,
                "!=" => left != right,
                "<" => left < right,
                ">" => left > right,
                "<=" => left <= right,
                _ => left >= right,
            };
            let body = mncs_model::execute_with_policy(&program, &request);
            let ssa = mncs_model::execute_ssa(&program, &request);
            assert_eq!(body.status, ExecutionStatus::Returned);
            assert_eq!(ssa.status, ExecutionStatus::Returned);
            assert_eq!(
                body.returned[0],
                ExecutionValue::Boolean { value: expected }
            );
            assert_eq!(ssa.returned, body.returned);
        }
    }
}

#[test]
fn comparison_is_scoped_to_bytes_and_profile_019() {
    assert!(comparison("0.19", "[byte; 4]", "<").is_valid());
    assert!(!comparison("0.18", "[byte; up_to 4]", "==").is_valid());
    assert!(!comparison("0.19", "[u64; up_to 4]", "<").is_valid());
    assert!(!comparison("0.19", "[byte; up_to 4]", "+").is_valid());
}
