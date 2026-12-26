use mncs_compiler::ReferenceCompiler;
use mncs_model::{
    ExecutionPolicy, ExecutionRequest, ExecutionStatus, ExecutionTarget, ExecutionValue,
};
use mncs_syntax::{SourceArtifactKind, SourceEnvelope};

fn comparison(profile: &str, ty: &str, op: &str) -> mncs_compiler::SourceFrontEndResult {
    comparison_with_bounds(profile, ty, ty, op)
}

fn comparison_with_bounds(
    profile: &str,
    ty: &str,
    rhs: &str,
    op: &str,
) -> mncs_compiler::SourceFrontEndResult {
    ReferenceCompiler::default().front_end(SourceEnvelope::inline(
        SourceArtifactKind::Program,
        "byte-sequence-comparison",
        format!("mncs {profile};\nmodule example.views;\nfn compare(a: {ty}, b: {rhs}) -> (result: bool) {{ return a {op} b; }}\n"),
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
        for bound in ["[byte; up_to 4096]", "[byte; up_to 4095]"] {
            let front = comparison_with_bounds("0.19", "[byte; up_to 4096]", bound, op);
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
                if right.len() == 4096 && bound == "[byte; up_to 4095]" {
                    continue;
                }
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
}

#[test]
fn comparison_is_scoped_to_bytes_and_profile_019() {
    assert!(comparison("0.19", "[byte; 4]", "<").is_valid());
    assert!(!comparison("0.18", "[byte; up_to 4]", "==").is_valid());
    assert!(!comparison("0.19", "[u64; up_to 4]", "<").is_valid());
    assert!(!comparison("0.19", "[byte; up_to 4]", "+").is_valid());
}

#[test]
fn projected_and_updated_sequences_borrow_without_changing_live_length() {
    for expression in [
        "names[0]",
        "names[0][0..2]",
        "fixed[0]",
        "replace(original, 1, 66)",
    ] {
        let source = format!(
            "mncs 0.19;
             module example.views;
             record Holder {{ bytes: [byte; up_to 4096] }}
             fn check(value: [byte; up_to 4096]) -> (result: bool) {{
                 let expected: [byte; up_to 4096] = [65,66];
                 return value == expected;
             }}
             fn probe() -> (result: bool) {{
                 let name: [byte; up_to 1024] = [65,66];
                 let names: [[byte; up_to 1024]; up_to 16] = [name];
                 let fixed: [[byte; 2]; 1] = [[65,66]];
                 let original: [byte; 2] = [65,10];
                 let holder: Holder = Holder {{ bytes: {expression} }};
                 return check({expression}) && check(holder.bytes);
             }}"
        );
        let front = ReferenceCompiler::default().front_end(SourceEnvelope::inline(
            SourceArtifactKind::Program,
            "sequence-view-use",
            source.clone(),
        ));
        assert!(front.is_valid(), "{expression}: {:?}", front.diagnostics);
        let program = front.program.unwrap();
        let request = ExecutionRequest {
            schema_version: mncs_model::EXECUTION_REQUEST_SCHEMA_VERSION.to_owned(),
            target: ExecutionTarget {
                module: "example.views".into(),
                function: "probe".into(),
            },
            arguments: vec![],
            step_budget: 128,
            policy: ExecutionPolicy::default(),
            host_grants: vec![],
            type_arguments: vec![],
            call_depth_budget: None,
        };
        let body = mncs_model::execute_with_policy(&program, &request);
        let ssa = mncs_model::execute_ssa(&program, &request);
        assert_eq!(body.status, ExecutionStatus::Returned);
        assert_eq!(ssa.status, ExecutionStatus::Returned);
        assert_eq!(body.returned[0], ExecutionValue::Boolean { value: true });
        assert_eq!(ssa.returned, body.returned);
        let invalid = source
            .replace("value: [byte; up_to 4096]", "value: [u64; up_to 4096]")
            .replace("value == expected", "value.len == 2");
        assert!(!ReferenceCompiler::default()
            .front_end(SourceEnvelope::inline(
                SourceArtifactKind::Program,
                "mismatched-element",
                invalid,
            ))
            .is_valid());
    }
}

#[test]
fn replace_checks_the_original_bound_before_borrowing() {
    let gap: mncs_model::CapabilityGap = serde_json::from_str(include_str!(
        "../../../examples/capability-gaps/sequence-replace-view.json"
    ))
    .unwrap();
    gap.verify_identity().unwrap();
    for (capacity, index) in [(1, 0), (8, 2)] {
        let front = ReferenceCompiler::default().front_end(SourceEnvelope::inline(
            SourceArtifactKind::Program,
            "invalid-replace-view",
            format!(
                "mncs 0.19;
                module example.invalid;
                record Holder {{ bytes: [byte; up_to {capacity}] }}
                fn probe() -> (result: Holder) {{
                    let original: [byte; 2] = [65,66];
                    return Holder {{ bytes: replace(original, {index}, 42) }};
                }}"
            ),
        ));
        assert!(!front.is_valid());
    }
}
