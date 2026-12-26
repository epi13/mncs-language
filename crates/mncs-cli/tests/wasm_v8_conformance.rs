//! External WebAssembly engine (Node.js V8) validation and execution test.
//!
//! Guards against self-consistent encoder/decoder defects (such as mis-encoded
//! WASM 1.0 binary opcodes or `i64.load`/`i64.store` emitted on `f64` slots)
//! that pass the internal untyped interpreter but fail real WebAssembly
//! engines. Verifies both structural validation (`new WebAssembly.Module`) and
//! exact computed results (`new WebAssembly.Instance`).

use std::fs;
use std::process::Command;

const CONFORMANCE_SOURCE: &str = r#"mncs 0.13;
module test.wasm.v8_conformance;

record Pair {
    a: f64,
    b: f64
}

record Mixed {
    flag: bool,
    idx: i64,
    val: f64,
    tag: u32
}

record Outer {
    inner: Pair,
    scale: f64
}

enum Sample { Level { gain: f64 }, Silent }

fn shr_i32_signed(x: i32, shift: u64) -> (result: i32) {
    return x >> shift;
}

fn neg_f64(x: f64) -> (result: f64) {
    return neg(x);
}

fn conv_i32_to_f64(x: i32) -> (result: f64) {
    return x as f64;
}

fn conv_u32_to_f64(x: u32) -> (result: f64) {
    return x as f64;
}

fn conv_i64_to_f64(x: i64) -> (result: f64) {
    return x as f64;
}

fn conv_u64_to_f64(x: u64) -> (result: f64) {
    return x as f64;
}

fn conv_f64_to_i32(x: f64) -> (result: i32) {
    return x as i32;
}

fn conv_f64_to_u32(x: f64) -> (result: u32) {
    return x as u32;
}

fn conv_f64_to_i64(x: f64) -> (result: i64) {
    return x as i64;
}

fn conv_f64_to_u64(x: f64) -> (result: u64) {
    return x as u64;
}

fn make_pair(a: f64, b: f64) -> (result: Pair) {
    return Pair { a: a, b: b };
}

fn sum_pair(a: f64, b: f64) -> (result: f64) {
    let p: Pair = make_pair(a, b);
    return p.a + p.b;
}

fn make_mixed(flag: bool, idx: i64, val: f64, tag: u32) -> (result: Mixed) {
    return Mixed { flag: flag, idx: idx, val: val, tag: tag };
}

fn project_mixed(flag: bool, idx: i64, val: f64, tag: u32) -> (result: f64) {
    let m: Mixed = make_mixed(flag, idx, val, tag);
    let base: f64 = (m.idx as f64) + m.val + (m.tag as f64);
    return match m.flag {
        true => base,
        false => neg(base),
    };
}

fn nested_scale(a: f64, b: f64, scale: f64) -> (result: f64) {
    let outer: Outer = Outer { inner: Pair { a: a, b: b }, scale: scale };
    return (outer.inner.a + outer.inner.b) * outer.scale;
}

fn sample_gain(active: bool, gain: f64) -> (result: f64) {
    let s: Sample = match active {
        true => Sample.Level { gain: gain },
        false => Sample.Silent,
    };
    return match s {
        Level { gain } => gain,
        Silent => 0.0,
    };
}
"#;

const NODE_HARNESS: &str = r#"
const fs = require("fs");
const bytes = fs.readFileSync(process.argv[1]);
const mod = new WebAssembly.Module(bytes);
const inst = new WebAssembly.Instance(mod, {});
const e = inst.exports;
const fn = (name) => {
  const key = "mncs_test_wasm_v8__conformance__" + name.replace(/_/g, "__");
  if (typeof e[key] !== "function") throw new Error("missing export: " + key);
  return e[key];
};
const assertEq = (label, got, exp) => {
  if (!Object.is(got, exp)) {
    throw new Error(`${label}: got ${got}, expected ${exp}`);
  }
};

// 1. Signed i32 right shift (0x75 i32.shr_s, NOT 0x78 i32.rotr).
assertEq("shr_i32_signed(-16, 2)", fn("shr_i32_signed")(-16, 2n), -4);
assertEq("shr_i32_signed(-1, 1)", fn("shr_i32_signed")(-1, 1n), -1);
assertEq("shr_i32_signed(32, 3)", fn("shr_i32_signed")(32, 3n), 4);

// 2. Exact f64 negation (0x9a f64.neg, NOT 0x8c f32.neg).
assertEq("neg_f64(3.5)", fn("neg_f64")(3.5), -3.5);
assertEq("neg_f64(-0.0)", fn("neg_f64")(-0.0), 0.0);
assertEq("neg_f64(+0.0)", fn("neg_f64")(0.0), -0.0);

// 3. Signed/unsigned integer -> f64 conversions (0xb7..0xba).
assertEq("conv_i32_to_f64(-42)", fn("conv_i32_to_f64")(-42), -42.0);
assertEq("conv_u32_to_f64(0xffffffff)", fn("conv_u32_to_f64")(0xffffffff | 0), 4294967295.0);
assertEq("conv_i64_to_f64(-9007199254740991)", fn("conv_i64_to_f64")(-9007199254740991n), -9007199254740991.0);
assertEq("conv_u64_to_f64(9007199254740991)", fn("conv_u64_to_f64")(9007199254740991n), 9007199254740991.0);

// 4. f64 -> signed/unsigned integer conversions (0xaa, 0xab, 0xb0, 0xb1).
assertEq("conv_f64_to_i32(-19.9)", fn("conv_f64_to_i32")(-19.9), -19);
assertEq("conv_f64_to_u32(3000000000.7)", fn("conv_f64_to_u32")(3000000000.7) >>> 0, 3000000000);
assertEq("conv_f64_to_i64(-123456789012.8)", fn("conv_f64_to_i64")(-123456789012.8), -123456789012n);
assertEq("conv_f64_to_u64(123456789012.8)", fn("conv_f64_to_u64")(123456789012.8), 123456789012n);

// 5. f64 record construction, projection, and canonical memory layout.
const pairPtr = fn("make_pair")(1.25, -4.5);
const dv = new DataView(e.memory.buffer);
assertEq("Pair.a", dv.getFloat64(pairPtr + 0, true), 1.25);
assertEq("Pair.b", dv.getFloat64(pairPtr + 8, true), -4.5);
assertEq("sum_pair", fn("sum_pair")(1.25, -4.5), -3.25);

// 6. Mixed bool/i64/u32/f64 record layout (name-sorted: flag, idx, tag, val).
const mixPtr = fn("make_mixed")(1, -7n, 2.5, 10);
const dv2 = new DataView(e.memory.buffer);
assertEq("Mixed.flag", dv2.getInt32(mixPtr + 0, true), 1);
assertEq("Mixed.idx", dv2.getBigInt64(mixPtr + 8, true), -7n);
assertEq("Mixed.tag", dv2.getUint32(mixPtr + 16, true), 10);
assertEq("Mixed.val", dv2.getFloat64(mixPtr + 24, true), 2.5);
assertEq("project_mixed(true)", fn("project_mixed")(1, -7n, 2.5, 10), 5.5);
assertEq("project_mixed(false)", fn("project_mixed")(0, -7n, 2.5, 10), -5.5);

// 7. Nested f64 aggregate record.
assertEq("nested_scale", fn("nested_scale")(1.5, 2.5, 3.0), 12.0);

// 8. f64 finite payload construction and projection.
assertEq("sample_gain(true)", fn("sample_gain")(1, 0.75), 0.75);
assertEq("sample_gain(false)", fn("sample_gain")(0, 0.75), 0.0);

console.log("v8_wasm_conformance: ALL 22 CHECKS PASSED");
"#;

#[test]
fn v8_validates_and_executes_f64_conversions_records_payloads_and_signed_shift() {
    let node_check = Command::new("node").arg("--version").output();
    if !matches!(node_check, Ok(ref out) if out.status.success()) {
        // Only skip when node is genuinely absent from the host environment.
        return;
    }

    let dir = std::env::temp_dir().join(format!("mncs-v8-conformance-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");

    let src_path = dir.join("conformance.mncs");
    let corpus_path = dir.join("corpus.json");
    let out_dir = dir.join("out");
    fs::write(&src_path, CONFORMANCE_SOURCE).expect("write source");
    fs::write(
        &corpus_path,
        r#"{
            "schema_version": "0.1",
            "name": "v8-build",
            "cases": [{
                "id": "build",
                "request": {
                    "schema_version": "0.1",
                    "step_budget": 1024,
                    "target": {"module": "test.wasm.v8_conformance", "function": "shr_i32_signed"},
                    "arguments": [
                        {"integer": {"value": -16, "type": {"bits": 32, "signed": true}}},
                        {"integer": {"value": 2, "type": {"bits": 64, "signed": false}}}
                    ]
                },
                "expected_status": "returned",
                "expected": [{"integer": {"value": -4, "type": {"bits": 32, "signed": true}}}]
            }]
        }"#,
    )
    .expect("write corpus");

    let cli = env!("CARGO_BIN_EXE_mncs");
    let compile = Command::new(cli)
        .args([
            "experiment",
            "run",
            src_path.to_str().unwrap(),
            "--backend",
            "portable-wasm",
            "--corpus",
            corpus_path.to_str().unwrap(),
            "--output-dir",
            out_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run mncs experiment");
    assert!(
        compile.status.success(),
        "mncs experiment run failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&compile.stdout),
        String::from_utf8_lossy(&compile.stderr),
    );

    let wasm_path = out_dir.join("artifact.wasm_module");
    assert!(wasm_path.exists(), "compiled WASM artifact missing");

    let node = Command::new("node")
        .args(["-e", NODE_HARNESS, wasm_path.to_str().unwrap()])
        .output()
        .expect("run node V8 harness");
    assert!(
        node.status.success(),
        "Node.js V8 WebAssembly validation/execution failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&node.stdout),
        String::from_utf8_lossy(&node.stderr),
    );

    let _ = fs::remove_dir_all(&dir);
}
