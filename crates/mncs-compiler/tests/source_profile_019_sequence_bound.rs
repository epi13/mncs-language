use mncs_compiler::ReferenceCompiler;
use mncs_syntax::{SourceArtifactKind, SourceEnvelope};

fn front_end(profile: &str, capacity: u32) -> mncs_compiler::SourceFrontEndResult {
    let source = format!(
        "mncs {profile};\nmodule example.sequence_bound;\n\
         fn capacity(value: [byte; up_to {capacity}]) -> (result: u64) {{ return value.len; }}\n"
    );
    ReferenceCompiler::default().front_end(SourceEnvelope::inline(
        SourceArtifactKind::Program,
        "profile-019-sequence-bound",
        source,
    ))
}

#[test]
fn profile_019_admits_4096_and_profile_018_keeps_its_1024_limit() {
    let admitted = front_end("0.19", 4096);
    assert!(
        admitted.is_valid(),
        "Profile 0.19 accepts a 4096-capacity byte view: {:#?}",
        admitted.diagnostics
    );

    let rejected = front_end("0.18", 1025);
    assert!(
        !rejected.is_valid(),
        "Profile 0.18 preserves its 1024-capacity limit"
    );
    assert!(
        rejected
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "MNE105"),
        "the old profile rejects the unsupported bound: {:#?}",
        rejected.diagnostics
    );
}

#[test]
fn generic_call_uses_typed_sibling_to_check_sequence_literals() {
    for (arguments, admitted) in [
        ("xs, [1, 2]", true),
        ("[1, 2], xs", true),
        ("xs, [1; 4]", true),
        ("xs, [1; 5]", false),
        ("xs, [256]", false),
        ("[1], [2]", false),
    ] {
        let source = format!(
            "mncs 0.19;\nmodule example.infer;\n\
             fn pair<N: Nat>(a: [byte; up_to N], b: [byte; up_to N]) -> (r: bool) {{ return a.len == b.len; }}\n\
             fn check(xs: [byte; up_to 4]) -> (r: bool) {{ return pair({arguments}); }}\n"
        );
        let result = ReferenceCompiler::default().front_end(SourceEnvelope::inline(
            SourceArtifactKind::Program,
            "inferred-view",
            source,
        ));
        assert_eq!(
            result.is_valid(),
            admitted,
            "{arguments}: {:?}",
            result.diagnostics
        );
    }
}

#[test]
fn functional_update_accepts_only_compatible_byte_views() {
    for (element, capacity, admitted) in [
        ("byte", 1024, true),
        ("byte", 2048, true),
        ("bool", 1024, false),
    ] {
        let source = format!(
            "mncs 0.19;
             module example.pages;
             fn store(chunk: [{element}; up_to {capacity}]) -> (result: [[byte; up_to 2048]; 2]) {{
                 let empty: [byte; up_to 2048] = [];
                 let pages: [[byte; up_to 2048]; 2] = [empty; 2];
                 return replace(pages, 0, chunk);
             }}"
        );
        let result = ReferenceCompiler::default().front_end(SourceEnvelope::inline(
            SourceArtifactKind::Program,
            "page-update",
            source,
        ));
        assert_eq!(
            result.is_valid(),
            admitted,
            "{capacity}: {:?}",
            result.diagnostics
        );
    }
}
