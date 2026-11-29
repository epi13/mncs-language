//! Cranelift realization of selected SSA.
//!
//! The artifact is deterministic CLIF text. Embedded execution compiles
//! that CLIF with Cranelift for the host ISA. Host ISA is a target fact,
//! not the MNCS machine model.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::sync::Arc;

use mncs_model::{
    ArithmeticIntent, BackendCapabilityManifest, BackendConfiguration, BackendEvidence,
    BackendIdentity, BackendResult, CompilerArtifactRef, CompilerDiagnostic,
    CompilerDiagnosticKind, ExecutionRequest, ExecutionStatus, MODEL_MAX_CALL_DEPTH, Program,
    SSA_SCHEMA_VERSION, SemanticId, SsaModule, TargetContractRef, TargetLoweringPlan,
    TransformationStatus,
};
use serde::{Deserialize, Serialize};

use crate::native::{argv_from_request, host_triple};
use crate::scalar::{
    ScalarFunction, ScalarInst, ScalarModule, ScalarTerm, ScalarTy, lower_to_scalar,
};
use crate::support::{
    artifact_ref, empty_execution, execution_failure, function_names, function_value_contracts,
    unknown, validate_realizable_ssa, validate_selected_ssa,
};
use crate::{BackendAdapter, BackendExecutionResult};
use cranelift_codegen::ir::InstBuilder as _;

pub const CRANELIFT_BACKEND_NAME: &str = "mncs-cranelift";
pub const CRANELIFT_BACKEND_VERSION: &str = "0.1";
pub const CRANELIFT_TARGET: &str = "mncs:target:cranelift-0.1";
pub const CRANELIFT_FORMAT: &str = "application/vnd.mncs.cranelift-clif+json; version=0.1";
pub const CRANELIFT_ARTIFACT_KIND: &str = "cranelift_clif";
/// The Cranelift JIT retains canonical cells for the returned value and
/// reclaims eligible natural-loop temporaries at each backedge. The canonical
/// arena remains explicitly bounded for unsupported shapes and other retained
/// allocations.
const CRANELIFT_ARENA_BYTES: u64 = 1024 * 1024 * 1024;
/// Bound static call-result copying so one unusually large composite type
/// cannot explode the generated native code or its stack scratch frame. Calls
/// above this shape size keep the ordinary bump-only behavior.
const CALL_REGION_COPY_WORD_CAP: u32 = 8_192;

pub struct CraneliftAdapter;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CraneliftPayload {
    schema_version: String,
    clif: String,
    program: Program,
    ssa: SsaModule,
    exports: Vec<String>,
    arities: BTreeMap<String, usize>,
}

pub fn cranelift_backend() -> BackendIdentity {
    BackendIdentity::new(CRANELIFT_BACKEND_NAME, CRANELIFT_BACKEND_VERSION)
}

pub fn cranelift_configuration() -> BackendConfiguration {
    BackendConfiguration {
        backend: cranelift_backend(),
        options: BTreeMap::from([
            ("isa".to_owned(), host_triple().to_owned()),
            ("opt-level".to_owned(), "none".to_owned()),
            (
                "canonical-cell-arena-bytes".to_owned(),
                CRANELIFT_ARENA_BYTES.to_string(),
            ),
        ]),
        target_features: ["scalar-ssa", "host-isa-jit", "no-memory"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        linker_toolchain: None,
        assumptions: vec![
            "Cranelift CLIF/JIT is a realization, not MNCS semantics".to_owned(),
            "JIT uses the host ISA advertised as a target fact, not a language machine model"
                .to_owned(),
            "Cranelift JIT uses a bounded 1024 MiB canonical cell arena per request".to_owned(),
            "only the declared scalar selected-SSA envelope is lowered".to_owned(),
            "eligible internal calls and finite-shaped bounded natural loops rewind temporary cell allocations; unsupported loop and call-result shapes retain bump behavior".to_owned(),
        ],
    }
}

pub fn cranelift_capabilities() -> BackendCapabilityManifest {
    BackendCapabilityManifest::new(
        cranelift_backend(),
        "mncs:selected-ssa-to-cranelift:0.1",
        [CRANELIFT_TARGET.to_owned(), host_triple().to_owned()]
            .into_iter()
            .collect(),
        [SSA_SCHEMA_VERSION.to_owned()].into_iter().collect(),
        ["data-layout", "abi", "integer", "trap", "isa"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        [
            "checked_integer",
            "wrapping_integer",
            "saturating_integer",
            "trapping_integer",
            "explicit_failure",
            "semantic_bounded_iteration",
            "finite_values",
            "canonical_composite_cells",
            "byte_operations",
            "explicit_scalar_conversion",
            "integer_shifts",
            "bounded_sequences_internal",
            "bounded_views_internal",
            "sequence_or_view_boundary_crossing",
            "nested_composite_sequence_elements",
            "boolean_sequence_elements",
            "vector_or_mask_boundary_crossing",
            "semantic_branchless_select",
            "semantic_integer_vectors",
            "semantic_masks",
            "packed_mask_realization",
            "scalarized_vector_realization",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        [
            "memory",
            "effects",
            "unbounded_sequences",
            "widening_integer",
            "non_host_isa_jit",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        [CRANELIFT_ARTIFACT_KIND.to_owned()].into_iter().collect(),
        ["bounded_execution_agreement".to_owned()]
            .into_iter()
            .collect(),
        [
            "cranelift_host_jit".to_owned(),
            "language_stateful_trace_runner".to_owned(),
        ]
        .into_iter()
        .collect(),
        ["status_value_out_pointer_abi".to_owned()]
            .into_iter()
            .collect(),
        "checked/trapping overflow and declared failure set status=1",
        true,
    )
}

pub fn cranelift_target() -> TargetContractRef {
    TargetContractRef::new(
        CRANELIFT_TARGET,
        BTreeMap::from([
            (
                "data-layout".to_owned(),
                "Cranelift scalar integers; no language-owned aggregate layout".to_owned(),
            ),
            (
                "abi".to_owned(),
                "native Cranelift systemv; status/value out pointers".to_owned(),
            ),
            (
                "integer".to_owned(),
                "wrapping iadd/isub/imul; checked via i64 range tests; division guards zero divisor and signed MIN / -1 into the structured failure path; unsigned operands use udiv/urem".to_owned(),
            ),
            ("trap".to_owned(), "status=1".to_owned()),
            ("isa".to_owned(), host_triple().to_owned()),
        ]),
        vec![mncs_model::SemanticId(
            "mncs:target-evidence:cranelift-0.1:declared-research-contract".to_owned(),
        )],
        vec!["Cranelift host JIT is one realization of selected SSA".to_owned()],
    )
}

pub fn cranelift_plan(selected_ssa: CompilerArtifactRef) -> TargetLoweringPlan {
    TargetLoweringPlan::with_explicit_facts(
        selected_ssa,
        cranelift_target(),
        Some(cranelift_configuration()),
        vec!["Cranelift block parameters realize MNCS SSA block parameters".to_owned()],
        vec!["private status/value out-pointer ABI".to_owned()],
        BTreeMap::from([
            (
                "wrapping".to_owned(),
                "clif iadd/isub/imul/band/bor/bxor".to_owned(),
            ),
            (
                "checked".to_owned(),
                "i64 range test then status=1; division guards zero divisor and signed MIN / -1"
                    .to_owned(),
            ),
        ]),
        BTreeMap::from([
            ("overflow".to_owned(), "status=1".to_owned()),
            ("failure_terminator".to_owned(), "status=1".to_owned()),
        ]),
        Vec::new(),
        Vec::new(),
        TransformationStatus::Pass,
    )
}

pub fn target_is_cranelift(target: &TargetContractRef) -> bool {
    target.candidate == CRANELIFT_TARGET
        && ["data-layout", "abi", "integer", "trap", "isa"]
            .iter()
            .all(|fact| target.facts.contains_key(*fact))
        && !target.evidence.is_empty()
}

impl BackendAdapter for CraneliftAdapter {
    fn capabilities(&self) -> BackendCapabilityManifest {
        cranelift_capabilities()
    }
    fn target(&self) -> TargetContractRef {
        cranelift_target()
    }
    fn configuration(&self) -> BackendConfiguration {
        cranelift_configuration()
    }
    fn plan(&self, selected_ssa: CompilerArtifactRef) -> TargetLoweringPlan {
        cranelift_plan(selected_ssa)
    }
    fn lower(
        &self,
        program: &Program,
        ssa: &SsaModule,
        selected_ssa: CompilerArtifactRef,
        plan: &TargetLoweringPlan,
    ) -> BackendResult {
        lower_cranelift(program, ssa, selected_ssa, plan)
    }
    fn execute(
        &self,
        artifact: &mncs_model::BackendArtifact,
        request: &ExecutionRequest,
    ) -> BackendExecutionResult {
        execute_cranelift(artifact, request)
    }
}

pub fn lower_cranelift(
    program: &Program,
    ssa: &SsaModule,
    selected_ssa: CompilerArtifactRef,
    plan: &TargetLoweringPlan,
) -> BackendResult {
    mncs_model::record_counter("backend_lowering");
    if let Err(result) = validate_selected_ssa(ssa, &selected_ssa, "CGF101") {
        return *result;
    }
    if let Err(result) = validate_realizable_ssa(program, ssa, "CGF102") {
        return *result;
    }
    if !target_is_cranelift(&plan.target) {
        return unknown(vec![CompilerDiagnostic::new(
            "CGF201",
            CompilerDiagnosticKind::MissingTargetEvidence,
            "Cranelift lowering requires explicit data-layout, ABI, integer, trap, and isa facts",
        )]);
    }
    if plan.status != TransformationStatus::Pass {
        return unknown(vec![CompilerDiagnostic::new(
            "CGF202",
            CompilerDiagnosticKind::MissingTargetEvidence,
            "Cranelift will not realize a non-PASS target plan",
        )]);
    }
    let names = function_names(program, ssa);
    let scalar = lower_to_scalar(program, ssa, &names);
    // Per-entrypoint admission (P1-B02 partial realization): the artifact
    // realizes the admitted subset and records refusals in `unsupported`.
    // Whole-program refusal survives only when nothing is realizable.
    if scalar.functions.is_empty() {
        let mut diagnostics = vec![CompilerDiagnostic::new(
            "CGF301",
            CompilerDiagnosticKind::UnavailableBackendCapability,
            "selected SSA is outside the Cranelift scalar envelope",
        )];
        for reason in &scalar.unsupported {
            diagnostics.push(CompilerDiagnostic::new(
                "CGF302",
                CompilerDiagnosticKind::UnavailableBackendCapability,
                reason.clone(),
            ));
        }
        return unknown(diagnostics);
    }
    let payload = CraneliftPayload {
        schema_version: "0.1".to_owned(),
        clif: emit_clif(&scalar),
        program: program.clone(),
        ssa: ssa.clone(),
        exports: scalar
            .functions
            .iter()
            .map(|function| function.export_name.clone())
            .collect(),
        arities: scalar
            .functions
            .iter()
            .map(|function| (function.export_name.clone(), function.params.len()))
            .collect(),
    };
    let bytes = match serde_json::to_vec(&payload) {
        Ok(bytes) => bytes,
        Err(error) => {
            return crate::support::failed(vec![CompilerDiagnostic::new(
                "CGF301",
                CompilerDiagnosticKind::InternalCompilerDefect,
                format!("Cranelift payload serialization failed: {error}"),
            )]);
        }
    };
    let mut assumptions = plan.assumptions_introduced.clone();
    assumptions.extend(
        scalar
            .functions
            .iter()
            .flat_map(|function| function.promises.clone()),
    );
    let artifact = mncs_model::BackendArtifact::new_with_kind(
        cranelift_backend(),
        selected_ssa.clone(),
        plan.target.clone(),
        CRANELIFT_ARTIFACT_KIND,
        CRANELIFT_FORMAT,
        &bytes,
        payload.exports.clone(),
        assumptions.clone(),
        Vec::new(),
        ssa.proof_binding_refs(),
        vec![
            "cranelift host JIT".to_owned(),
            "inspectable CLIF text".to_owned(),
        ],
        plan.target.evidence.clone(),
        scalar.unsupported.clone(),
        TransformationStatus::Pass,
    )
    .with_function_value_contracts(function_value_contracts(program))
    .with_callable_bindings(crate::language_owned_callable_bindings(program))
    .with_composite_value_contracts(crate::support::composite_value_contracts(program))
    .with_interface_identity(crate::language_owned_interface_identity(program))
    .with_generic_entrypoints(crate::support::generic_entrypoint_records(program))
    .with_promise_decisions(scalar.promise_decisions.clone());
    let artifact_ref = artifact_ref(&artifact);
    let evidence = BackendEvidence::new(
        cranelift_backend(),
        selected_ssa,
        artifact_ref.clone(),
        assumptions,
        plan.target.evidence.clone(),
        TransformationStatus::Pass,
    );
    BackendResult {
        status: TransformationStatus::Pass,
        artifact: Some(artifact),
        artifact_ref: Some(artifact_ref),
        evidence: Some(evidence),
        diagnostics: Vec::new(),
    }
}

/// Reinterpret i64 bits as f64 through one explicit stack slot (Profile
/// 0.12). This Cranelift version exposes only the memory `bitcast`, so
/// value reinterpretation round-trips through a reserved 8-byte slot.
fn jit_bits_to_f64(
    builder: &mut cranelift_frontend::FunctionBuilder,
    slot: cranelift_codegen::ir::StackSlot,
    bits: cranelift_codegen::ir::Value,
) -> cranelift_codegen::ir::Value {
    builder
        .ins()
        .stack_store(cranelift_codegen::ir::types::I64, bits, slot, 0);
    builder.ins().stack_load(
        cranelift_codegen::ir::types::I64,
        cranelift_codegen::ir::types::F64,
        slot,
        0,
    )
}

/// Reinterpret an f64 value as i64 bits through the reserved slot.
fn jit_f64_to_bits(
    builder: &mut cranelift_frontend::FunctionBuilder,
    slot: cranelift_codegen::ir::StackSlot,
    value: cranelift_codegen::ir::Value,
) -> cranelift_codegen::ir::Value {
    builder
        .ins()
        .stack_store(cranelift_codegen::ir::types::I64, value, slot, 0);
    builder.ins().stack_load(
        cranelift_codegen::ir::types::I64,
        cranelift_codegen::ir::types::I64,
        slot,
        0,
    )
}

fn emit_clif(module: &ScalarModule) -> String {
    let mut out = String::from("; MNCS Cranelift CLIF 0.1. Not MNCS semantics.\n");
    for function in &module.functions {
        emit_clif_function(&mut out, function);
        out.push('\n');
    }
    out
}

fn emit_clif_function(out: &mut String, function: &ScalarFunction) {
    let names = ClifNames::new(function);
    let mut sig = function
        .params
        .iter()
        .map(|param| clif_ty(param.ty).to_owned())
        .collect::<Vec<_>>();
    sig.push("i64".to_owned());
    sig.push("i64".to_owned());
    // RFC 0047 §5: trailing call-depth fuel (machine ABI).
    sig.push("i64".to_owned());
    let _ = writeln!(
        out,
        "function %{}({}) {{",
        function.export_name,
        sig.join(", ")
    );
    for (index, block) in function.blocks.iter().enumerate() {
        let _ = index;
        let params = if index == 0 {
            let mut list = function
                .params
                .iter()
                .map(|param| format!("{}: {}", names.value(&param.id), clif_ty(param.ty)))
                .collect::<Vec<_>>();
            list.push("st: i64".to_owned());
            list.push("val: i64".to_owned());
            list.push("depth: i64".to_owned());
            list.join(", ")
        } else {
            block
                .params
                .iter()
                .map(|param| format!("{}: {}", names.value(&param.id), clif_ty(param.ty)))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let _ = writeln!(out, "    {}({params}):", names.block(&block.id));
        for inst in flatten_scalar(&block.insts) {
            emit_clif_inst(out, inst, &names);
        }
        match &block.term {
            ScalarTerm::Return { value } => {
                out.push_str("        v_ok = iconst.i32 0\n");
                let _ = writeln!(out, "        store.i32 v_ok, st");
                let _ = writeln!(out, "        v_ret = sextend.i64 {}", names.value(value));
                out.push_str("        store.i64 v_ret, val\n        return\n");
            }
            ScalarTerm::Jump { target, args } => {
                let list = args
                    .iter()
                    .map(|arg| names.value(arg).to_owned())
                    .collect::<Vec<_>>()
                    .join(", ");
                let _ = writeln!(out, "        jump {}({list})", names.block(target));
            }
            ScalarTerm::Branch {
                cond,
                then_target,
                then_args,
                else_target,
                else_args,
            } => {
                let then_list = then_args
                    .iter()
                    .map(|arg| names.value(arg).to_owned())
                    .collect::<Vec<_>>()
                    .join(", ");
                let else_list = else_args
                    .iter()
                    .map(|arg| names.value(arg).to_owned())
                    .collect::<Vec<_>>()
                    .join(", ");
                let _ = writeln!(
                    out,
                    "        brnz {}, {}({then_list}), {}({else_list})",
                    names.value(cond),
                    names.block(then_target),
                    names.block(else_target)
                );
            }
            ScalarTerm::Fail => {
                out.push_str("        v_bad = iconst.i32 1\n        v_z = iconst.i64 0\n");
                out.push_str(
                    "        store.i32 v_bad, st\n        store.i64 v_z, val\n        return\n",
                );
            }
        }
    }
    out.push_str("}\n");
}

fn emit_clif_inst(out: &mut String, inst: &ScalarInst, names: &ClifNames) {
    match inst {
        ScalarInst::Const { dest, value } => {
            let _ = writeln!(
                out,
                "        {} = iconst.{} {}",
                names.value(&dest.id),
                clif_ty(dest.ty),
                clif_constant(*value, dest.ty)
            );
        }
        ScalarInst::FloatConst { dest, bits } => {
            // Bit-carried in the uniform i64 cell; use sites bitcast.
            let _ = writeln!(
                out,
                "        {} = iconst.i64 {}",
                names.value(&dest.id),
                *bits as i64
            );
        }
        ScalarInst::Float {
            dest,
            operator,
            lhs,
            rhs,
        } => {
            let native = match operator.as_str() {
                "add" => "fadd",
                "sub" => "fsub",
                "mul" => "fmul",
                "div" => "fdiv",
                _ => "fadd",
            };
            let dest_n = names.value(&dest.id);
            let lhs_n = names.value(lhs);
            let rhs_n = names.value(rhs);
            // Uniform i64 cells bitcast at use; each operand and the
            // result carries a finiteness guard into the shared failure
            // shape, identical to the division guards.
            let _ = writeln!(out, "        {dest_n}_l = bitcast.f64 {lhs_n}");
            let _ = writeln!(out, "        {dest_n}_r = bitcast.f64 {rhs_n}");
            let _ = writeln!(out, "        {dest_n}_z = f64const 0x0000000000000000");
            for side in ["l", "r"] {
                let _ = writeln!(
                    out,
                    "        {dest_n}_d{side} = fsub {dest_n}_{side}, {dest_n}_{side}"
                );
                let _ = writeln!(
                    out,
                    "        {dest_n}_b{side} = fcmp une {dest_n}_d{side}, {dest_n}_z"
                );
                let _ = writeln!(out, "        brnz {dest_n}_b{side}, fail_fl_{dest_n}");
            }
            let _ = writeln!(out, "        {dest_n}_f = {native} {dest_n}_l, {dest_n}_r");
            let _ = writeln!(out, "        {dest_n}_dr = fsub {dest_n}_f, {dest_n}_f");
            let _ = writeln!(
                out,
                "        {dest_n}_br = fcmp une {dest_n}_dr, {dest_n}_z"
            );
            let _ = writeln!(out, "        brnz {dest_n}_br, fail_fl_{dest_n}");
            let _ = writeln!(out, "        {dest_n} = bitcast.i64 {dest_n}_f");
            let _ = writeln!(out, "        jump ok_fl_{dest_n}");
            let _ = writeln!(out, "    fail_fl_{dest_n}:");
            out.push_str("        v_bad = iconst.i32 1\n        v_z = iconst.i64 0\n");
            out.push_str(
                "        store.i32 v_bad, st\n        store.i64 v_z, val\n        return\n",
            );
            let _ = writeln!(out, "    ok_fl_{dest_n}:");
        }
        ScalarInst::FloatIntrinsic {
            dest,
            function,
            src,
        } => {
            // Text form only; the JIT/AOT builder lowers the same guard
            // and call shape through the declared `sin`/`cos` import
            // (`neg` is an inline `fneg`: no import, and no result
            // guard since negating a finite input is finite).
            let dest_n = names.value(&dest.id);
            let src_n = names.value(src);
            let call = match function.as_str() {
                "sin" => "call sin",
                "cos" => "call cos",
                "neg" => "fneg",
                _ => "call mncs_unknown_float_intrinsic",
            };
            let _ = writeln!(out, "        {dest_n}_l = bitcast.f64 {src_n}");
            let _ = writeln!(out, "        {dest_n}_z = f64const 0x0000000000000000");
            let _ = writeln!(out, "        {dest_n}_d = fsub {dest_n}_l, {dest_n}_l");
            let _ = writeln!(out, "        {dest_n}_b = fcmp une {dest_n}_d, {dest_n}_z");
            let _ = writeln!(out, "        brnz {dest_n}_b, fail_fl_{dest_n}");
            let _ = writeln!(out, "        {dest_n}_f = {call} {dest_n}_l");
            if function != "neg" {
                let _ = writeln!(out, "        {dest_n}_dr = fsub {dest_n}_f, {dest_n}_f");
                let _ = writeln!(
                    out,
                    "        {dest_n}_br = fcmp une {dest_n}_dr, {dest_n}_z"
                );
                let _ = writeln!(out, "        brnz {dest_n}_br, fail_fl_{dest_n}");
            }
            let _ = writeln!(out, "        {dest_n} = bitcast.i64 {dest_n}_f");
            let _ = writeln!(out, "        jump ok_fl_{dest_n}");
            let _ = writeln!(out, "    fail_fl_{dest_n}:");
            out.push_str("        v_bad = iconst.i32 1\n        v_z = iconst.i64 0\n");
            out.push_str(
                "        store.i32 v_bad, st\n        store.i64 v_z, val\n        return\n",
            );
            let _ = writeln!(out, "    ok_fl_{dest_n}:");
        }
        ScalarInst::FloatCompare {
            dest,
            predicate,
            lhs,
            rhs,
        } => {
            let cc = match predicate.as_str() {
                "eq" => "eq",
                "ne" => "ne",
                "lt" => "lt",
                "le" => "le",
                "gt" => "gt",
                _ => "ge",
            };
            let dest_n = names.value(&dest.id);
            let lhs_n = names.value(lhs);
            let rhs_n = names.value(rhs);
            let _ = writeln!(out, "        {dest_n}_l = bitcast.f64 {lhs_n}");
            let _ = writeln!(out, "        {dest_n}_r = bitcast.f64 {rhs_n}");
            let _ = writeln!(out, "        {dest_n}_z = f64const 0x0000000000000000");
            for side in ["l", "r"] {
                let _ = writeln!(
                    out,
                    "        {dest_n}_d{side} = fsub {dest_n}_{side}, {dest_n}_{side}"
                );
                let _ = writeln!(
                    out,
                    "        {dest_n}_b{side} = fcmp une {dest_n}_d{side}, {dest_n}_z"
                );
                let _ = writeln!(out, "        brnz {dest_n}_b{side}, fail_fc_{dest_n}");
            }
            let _ = writeln!(out, "        {dest_n} = fcmp {cc} {dest_n}_l, {dest_n}_r");
            let _ = writeln!(out, "        jump ok_fc_{dest_n}");
            let _ = writeln!(out, "    fail_fc_{dest_n}:");
            out.push_str("        v_bad = iconst.i32 1\n        v_z = iconst.i64 0\n");
            out.push_str(
                "        store.i32 v_bad, st\n        store.i64 v_z, val\n        return\n",
            );
            let _ = writeln!(out, "    ok_fc_{dest_n}:");
        }
        ScalarInst::Boolean {
            dest,
            operator,
            lhs,
            rhs,
        } => {
            let op = match operator.as_str() {
                "and" => "band",
                _ => "bor",
            };
            let _ = writeln!(
                out,
                "        {} = {} {}, {}",
                names.value(&dest.id),
                op,
                names.value(lhs),
                names.value(rhs)
            );
        }
        ScalarInst::BooleanCompare {
            dest,
            predicate,
            lhs,
            rhs,
        } => {
            // Normalized 0/1 i32 cells compare exactly with `icmp eq/ne`,
            // mirroring `Compare`.
            let cond = match predicate.as_str() {
                "eq" => "eq",
                "ne" => "ne",
                _ => "eq",
            };
            let _ = writeln!(
                out,
                "        {} = icmp {cond} {}, {}",
                names.value(&dest.id),
                names.value(lhs),
                names.value(rhs)
            );
        }
        ScalarInst::BooleanNot { dest, src } => {
            // Normalized 0/1 cell: logical not is equality-against-zero,
            // mirroring the proven `icmp_imm` selection-guard form.
            let _ = writeln!(
                out,
                "        {} = icmp_imm eq {}, 0",
                names.value(&dest.id),
                names.value(src)
            );
        }
        ScalarInst::Integer {
            dest,
            operator,
            intent,
            lhs,
            rhs,
            promise,
        } => {
            let dest_n = names.value(&dest.id);
            let lhs_n = names.value(lhs);
            let rhs_n = names.value(rhs);
            let ty = clif_ty(dest.ty);
            if matches!(operator.as_str(), "div" | "mod") {
                // Division never relies on native traps: a zero divisor and
                // (for signed division) MIN / -1 are guarded into the shared
                // structured-failure path, identical to the reference
                // executors and to the JIT/AOT builders. Unsigned operands
                // use the unsigned division forms.
                let signed = matches!(dest.ty, ScalarTy::Int(integer) if integer.signed);
                let bits = match dest.ty {
                    ScalarTy::Int(integer) => integer.bits,
                    ScalarTy::Cell | ScalarTy::View | ScalarTy::Mask(_) => 64,
                    _ => 32,
                };
                let (lhs_norm, rhs_norm) =
                    emit_width_normalize(out, lhs_n, rhs_n, bits, signed, dest_n);
                let _ = writeln!(out, "        {dest_n}_dz = icmp eq {rhs_norm}, 0");
                let _ = writeln!(out, "        brnz {dest_n}_dz, fail_div_{dest_n}");
                if operator == "div" && signed {
                    let min = -(1_i128 << (bits - 1));
                    let _ = writeln!(out, "        {dest_n}_m1 = icmp eq {rhs_norm}, -1");
                    let _ = writeln!(out, "        {dest_n}_mn = icmp eq {lhs_norm}, {min}");
                    let _ = writeln!(out, "        {dest_n}_ov = band {dest_n}_m1, {dest_n}_mn");
                    let _ = writeln!(out, "        brnz {dest_n}_ov, fail_div_{dest_n}");
                }
                let native = match (operator.as_str(), signed) {
                    ("div", false) => "udiv",
                    ("mod", false) => "urem",
                    ("mod", true) => "srem",
                    _ => "sdiv",
                };
                let _ = writeln!(out, "        {dest_n} = {native} {lhs_norm}, {rhs_norm}");
                let _ = writeln!(out, "        jump ok_div_{dest_n}");
                let _ = writeln!(out, "    fail_div_{dest_n}:");
                out.push_str("        v_bad = iconst.i32 1\n        v_z = iconst.i64 0\n");
                out.push_str(
                    "        store.i32 v_bad, st\n        store.i64 v_z, val\n        return\n",
                );
                let _ = writeln!(out, "    ok_div_{dest_n}:");
                return;
            }
            if matches!(operator.as_str(), "and" | "or" | "xor") {
                let op = match operator.as_str() {
                    "and" => "band",
                    "or" => "bor",
                    _ => "bxor",
                };
                let _ = writeln!(out, "        {dest_n} = {op} {lhs_n}, {rhs_n}");
                return;
            }
            if matches!(operator.as_str(), "shl" | "shr") {
                // Counts are modulo the declared width inside the uniform
                // i64 cell; normalize operands into the declared domain
                // first so the bit pattern matches the language semantics.
                let bits = match dest.ty {
                    ScalarTy::Int(integer) => integer.bits,
                    ScalarTy::Cell | ScalarTy::View | ScalarTy::Mask(_) => 64,
                    _ => 32,
                };
                let signed = matches!(dest.ty, ScalarTy::Int(integer) if integer.signed);
                let (lhs_v, rhs_v) = emit_width_normalize(out, lhs_n, rhs_n, bits, signed, dest_n);
                let _ = writeln!(out, "        {dest_n}_c = urem.i64 {rhs_v}, {bits}");
                if operator == "shl" {
                    let _ = writeln!(out, "        {dest_n} = ishl {lhs_v}, {dest_n}_c");
                    if bits < 64 {
                        if signed {
                            let shift = 64 - i64::from(bits);
                            let _ =
                                writeln!(out, "        {dest_n} = ishl_imm.i64 {dest_n}, {shift}");
                            let _ =
                                writeln!(out, "        {dest_n} = sshr_imm.i64 {dest_n}, {shift}");
                        } else {
                            let mask = ((1_i128 << bits) - 1) as i64;
                            let _ = writeln!(out, "        {dest_n} = band {dest_n}, {mask}");
                        }
                    }
                } else if signed {
                    let _ = writeln!(out, "        {dest_n} = sshr {lhs_v}, {dest_n}_c");
                } else {
                    let _ = writeln!(out, "        {dest_n} = ushr {lhs_v}, {dest_n}_c");
                }
                return;
            }
            let op = match operator.as_str() {
                "sub" => "isub",
                "mul" => "imul",
                _ => "iadd",
            };
            if matches!(
                intent,
                ArithmeticIntent::Checked | ArithmeticIntent::Trapping
            ) && !promise.decision.permitted
            {
                // Unsigned cells zero-extend (u64 MAX rides as `-1` bits);
                // signed cells sign-extend. Comparisons match the domain.
                let signed = matches!(dest.ty, ScalarTy::Int(integer) if integer.signed);
                let bits = match dest.ty {
                    ScalarTy::Int(integer) => integer.bits,
                    ScalarTy::Cell | ScalarTy::View | ScalarTy::Mask(_) => 64,
                    _ => 32,
                };
                let (min, max) = integer_bounds(bits, signed);
                let ext = if signed { "sextend" } else { "uextend" };
                let (hi_cc, lo_cc) = if signed {
                    ("sgt", "slt")
                } else {
                    ("ugt", "ult")
                };
                let _ = writeln!(out, "        {dest_n}_l = {ext}.i64 {lhs_n}");
                let _ = writeln!(out, "        {dest_n}_r = {ext}.i64 {rhs_n}");
                let _ = writeln!(out, "        {dest_n}_w = {op} {dest_n}_l, {dest_n}_r");
                let _ = writeln!(out, "        {dest_n}_max = iconst.i64 {max}");
                let _ = writeln!(out, "        {dest_n}_min = iconst.i64 {min}");
                let _ = writeln!(
                    out,
                    "        {dest_n}_hi = icmp {hi_cc} {dest_n}_w, {dest_n}_max"
                );
                let _ = writeln!(
                    out,
                    "        {dest_n}_lo = icmp {lo_cc} {dest_n}_w, {dest_n}_min"
                );
                let _ = writeln!(out, "        {dest_n}_ov = bor {dest_n}_hi, {dest_n}_lo");
                let _ = writeln!(out, "        brnz {dest_n}_ov, fail_{dest_n}");
                let _ = writeln!(out, "        {dest_n} = ireduce.{ty} {dest_n}_w");
                let _ = writeln!(out, "        jump ok_{dest_n}");
                let _ = writeln!(out, "    fail_{dest_n}:");
                out.push_str("        v_bad = iconst.i32 1\n        v_z = iconst.i64 0\n");
                out.push_str(
                    "        store.i32 v_bad, st\n        store.i64 v_z, val\n        return\n",
                );
                let _ = writeln!(out, "    ok_{dest_n}:");
            } else {
                let _ = writeln!(out, "        {dest_n} = {op} {lhs_n}, {rhs_n}");
            }
        }
        ScalarInst::Compare {
            dest,
            predicate,
            operand,
            lhs,
            rhs,
        } => {
            let cond = match (predicate.as_str(), operand.signed) {
                ("eq", _) => "eq",
                ("ne", _) => "ne",
                ("lt", true) => "slt",
                ("le", true) => "sle",
                ("gt", true) => "sgt",
                ("ge", true) => "sge",
                ("lt", false) => "ult",
                ("le", false) => "ule",
                ("gt", false) => "ugt",
                _ => "uge",
            };
            let _ = writeln!(
                out,
                "        {} = icmp {cond} {}, {}",
                names.value(&dest.id),
                names.value(lhs),
                names.value(rhs)
            );
        }
        ScalarInst::FiniteConstruct { dest, discriminant } => {
            let _ = writeln!(
                out,
                "        {} = iconst.i32 {discriminant}",
                names.value(&dest.id)
            );
        }
        ScalarInst::CellAlloc { dest, bytes } => {
            let _ = writeln!(
                out,
                "        {} = call %mncs_cell_alloc({bytes})",
                names.value(&dest.id)
            );
        }
        ScalarInst::CellStoreDiscriminant { cell, discriminant } => {
            let _ = writeln!(
                out,
                "        v_tmp = iconst.i32 {discriminant}\n        call %mncs_slot_store32({}, 0, v_tmp)",
                names.value(cell)
            );
        }
        ScalarInst::CellStore {
            cell,
            byte_offset,
            width,
            value,
        } => match width {
            crate::composite::SlotWidth::W32 => {
                let _ = writeln!(
                    out,
                    "        call %mncs_slot_store32({}, {byte_offset}, {})",
                    names.value(cell),
                    names.value(value)
                );
            }
            crate::composite::SlotWidth::W64 => {
                let _ = writeln!(
                    out,
                    "        call %mncs_slot_store64({}, {byte_offset}, {})",
                    names.value(cell),
                    names.value(value)
                );
            }
        },
        ScalarInst::CellLoad {
            dest,
            cell,
            byte_offset,
            width,
        } => match width {
            crate::composite::SlotWidth::W32 => {
                let _ = writeln!(
                    out,
                    "        {} = load.u32({}, {byte_offset})",
                    names.value(&dest.id),
                    names.value(cell)
                );
            }
            crate::composite::SlotWidth::W64 => {
                let _ = writeln!(
                    out,
                    "        {} = load.i64({}, {byte_offset})",
                    names.value(&dest.id),
                    names.value(cell)
                );
            }
        },
        ScalarInst::Sequence(insts) => {
            for nested in insts {
                emit_clif_inst(out, nested, names);
            }
        }
        ScalarInst::ByteBitwise {
            dest,
            operator,
            lhs,
            rhs,
        } => {
            // Bytes ride zero-extended in the uniform cell, so bitwise ops
            // on the cells are byte-exact.
            let op = match operator.as_str() {
                "and" => "band",
                "or" => "bor",
                _ => "bxor",
            };
            let _ = writeln!(
                out,
                "        {} = {op} {}, {}",
                names.value(&dest.id),
                names.value(lhs),
                names.value(rhs)
            );
        }
        ScalarInst::ByteShift {
            dest,
            operator,
            lhs,
            rhs,
        } => {
            // Total semantics: count modulo 8, logical shifts, result masked
            // back into the byte domain.
            let d = names.value(&dest.id);
            let _ = writeln!(out, "        {d}_c = urem.i64 {}, 8", names.value(rhs));
            if operator == "shl" {
                let _ = writeln!(out, "        {d}_s = ishl {}, {d}_c", names.value(lhs));
            } else {
                let _ = writeln!(out, "        {d}_s = ushr {}, {d}_c", names.value(lhs));
            }
            let _ = writeln!(out, "        {d} = band {d}_s, 255");
        }
        ScalarInst::Convert {
            dest,
            from,
            to,
            src,
            ..
        } => {
            // The source cell is normalized to its own width/signedness, so
            // conversion is renormalization into the target parameters:
            // truncation drops high bits; widening keeps the value exactly.
            // Float edges mirror the JIT builder: int sources convert
            // exactly rounded, float sources guard finite and range-guard
            // with sliver-safe bounds before converting.
            let d = names.value(&dest.id);
            if matches!(to, ScalarTy::Float) {
                let op = if signed_of(*from) {
                    "fcvt_from_sint.f64"
                } else {
                    "fcvt_from_uint.f64"
                };
                let _ = writeln!(out, "        {d} = {op} {}", names.value(src));
            } else {
                // Float sources convert through a guarded intermediate;
                // integer sources renormalize directly.
                let mut source = names.value(src).to_owned();
                if matches!(from, ScalarTy::Float) {
                    let (cc, lo, hi) = float_guard_bounds(*to);
                    let cc_text = match cc {
                        cranelift_codegen::ir::condcodes::FloatCC::LessThan => "flt",
                        _ => "fle",
                    };
                    let conv = if signed_of(*to) { "sint" } else { "uint" };
                    let _ = writeln!(out, "        {d}_v = bitcast.f64 {}", names.value(src));
                    let _ = writeln!(out, "        {d}_bad = {cc_text} {d}_v, {lo:?}");
                    let _ = writeln!(out, "        {d}_bad2 = fge {d}_v, {hi:?}");
                    let _ = writeln!(out, "        {d}_raw = fcvt_to_{conv}.i64 {d}_v");
                    let _ = writeln!(out, "        trapz {d}_bad ; trapz {d}_bad2");
                    source = format!("{d}_raw");
                }
                let bits = bits_of(*to);
                let signed = signed_of(*to);
                if bits >= 64 && !signed {
                    let _ = writeln!(out, "        {d} = {source}");
                } else if signed {
                    let shift = 64 - i64::from(bits);
                    let _ = writeln!(out, "        {d} = ishl_imm.i64 {source}, {shift}");
                    let _ = writeln!(out, "        {d} = sshr_imm.i64 {d}, {shift}");
                } else {
                    let mask = ((1_i128 << bits) - 1) as i64;
                    let _ = writeln!(out, "        {d} = band {source}, {mask}");
                }
            }
        }
        ScalarInst::Select {
            dest,
            condition,
            when_true,
            when_false,
        } => {
            let d = names.value(&dest.id);
            let _ = writeln!(
                out,
                "        {d}_b = icmp_imm ne {}, 0",
                names.value(condition)
            );
            let _ = writeln!(
                out,
                "        {d} = select {d}_b, {}, {}",
                names.value(when_true),
                names.value(when_false)
            );
        }
        ScalarInst::SequenceReplace {
            dest,
            source,
            index,
            element,
            evidence,
            length,
            element_width,
            ..
        } => {
            let d = names.value(&dest.id);
            let checked = matches!(evidence, mncs_model::BoundsEvidence::RuntimeChecked { .. });
            if checked {
                let _ = writeln!(out, "        {d}_lim = iconst.i64 {length}");
                let _ = writeln!(
                    out,
                    "        {d}_oob = icmp uge {}, {d}_lim",
                    names.value(index)
                );
                let _ = writeln!(out, "        brnz {d}_oob, fail_{d}");
            }
            let _ = writeln!(out, "        {d} = call %mncs_cell_alloc({})", length * 8);
            for lane in 0..*length {
                let offset = lane * 8;
                match element_width {
                    crate::composite::SlotWidth::W32 => {
                        let _ = writeln!(
                            out,
                            "        {d}_s{lane} = load.u32({}, {offset})",
                            names.value(source)
                        );
                        let _ = writeln!(
                            out,
                            "        call %mncs_slot_store32({d}, {offset}, {d}_s{lane})"
                        );
                    }
                    crate::composite::SlotWidth::W64 => {
                        let _ = writeln!(
                            out,
                            "        {d}_s{lane} = load.i64({}, {offset})",
                            names.value(source)
                        );
                        let _ = writeln!(
                            out,
                            "        call %mncs_slot_store64({d}, {offset}, {d}_s{lane})"
                        );
                    }
                }
            }
            let _ = writeln!(
                out,
                "        {d}_off = ishl_imm.i64 {}, 3",
                names.value(index)
            );
            let _ = writeln!(out, "        {d}_addr = iadd {d}, {d}_off");
            let store = match element_width {
                crate::composite::SlotWidth::W32 => "mncs_slot_store32",
                crate::composite::SlotWidth::W64 => "mncs_slot_store64",
            };
            let _ = writeln!(
                out,
                "        call %{store}({d}_addr, 0, {})",
                names.value(element)
            );
            if checked {
                let _ = writeln!(out, "        jump ok_{d}");
                let _ = writeln!(out, "    fail_{d}:");
                out.push_str("        v_bad = iconst.i32 1\n        v_z = iconst.i64 0\n");
                out.push_str(
                    "        store.i32 v_bad, st\n        store.i64 v_z, val\n        return\n",
                );
                let _ = writeln!(out, "    ok_{d}:");
            }
        }
        ScalarInst::SequenceCopy {
            dest,
            destination,
            dst_at,
            source,
            src_at,
            len,
            dst_bound: _,
            src_bound,
            evidence,
            dst_length,
            element_width,
            ..
        } => {
            let d = names.value(&dest.id);
            let dst_at_n = names.value(dst_at);
            let src_at_n = names.value(src_at);
            let len_n = names.value(len);
            let checked = matches!(evidence, mncs_model::BoundsEvidence::RuntimeChecked { .. });
            let (src_base, src_len) = match src_bound {
                mncs_model::SequenceBound::Exact(length) => {
                    let _ = writeln!(out, "        {d}_csrc_len = iconst.i64 {length}");
                    (names.value(source).to_owned(), format!("{d}_csrc_len"))
                }
                mncs_model::SequenceBound::UpTo(_) => {
                    let _ = writeln!(
                        out,
                        "        {d}_csrc_len = ushr_imm.i64 {}, 32",
                        names.value(source)
                    );
                    let _ = writeln!(
                        out,
                        "        {d}_csrc_base = band {}, 4294967295",
                        names.value(source)
                    );
                    (format!("{d}_csrc_base"), format!("{d}_csrc_len"))
                }
                mncs_model::SequenceBound::Param(_) | mncs_model::SequenceBound::UpToParam(_) => {
                    unreachable!(
                        "generic SequenceBound must be specialized before backend lowering"
                    )
                }
            };
            if checked {
                let _ = writeln!(out, "        {d}_cdend = iadd {dst_at_n}, {len_n}");
                let _ = writeln!(out, "        {d}_csend = iadd {src_at_n}, {len_n}");
                let _ = writeln!(out, "        {d}_cdwrap = icmp ult {d}_cdend, {dst_at_n}");
                let _ = writeln!(out, "        {d}_cdover = icmp ugt {d}_cdend, {dst_length}");
                let _ = writeln!(out, "        {d}_cswrap = icmp ult {d}_csend, {src_at_n}");
                let _ = writeln!(out, "        {d}_cssover = icmp ugt {d}_csend, {src_len}");
                let _ = writeln!(out, "        {d}_cdbad = bor {d}_cdwrap, {d}_cdover");
                let _ = writeln!(out, "        {d}_csbad = bor {d}_cswrap, {d}_cssover");
                let _ = writeln!(out, "        {d}_cbad = bor {d}_cdbad, {d}_csbad");
                let _ = writeln!(out, "        brnz {d}_cbad, fail_{d}");
            }
            let _ = writeln!(
                out,
                "        {d} = call %mncs_cell_alloc({})",
                dst_length * 8
            );
            // Branchless per-lane span select over the static destination
            // bound; the fallback use-address is the lane's own destination
            // slot, so every load stays in-bounds by construction. Lane
            // membership folds through `select` exactly like ScalarInst::
            // Select (icmp conditions, `icmp_imm ne` back to boolean).
            let _ = writeln!(out, "        {d}_cz = iconst.i64 0");
            let _ = writeln!(out, "        {d}_co = iconst.i64 1");
            for lane in 0..*dst_length {
                let offset = lane * 8;
                let _ = writeln!(out, "        {d}_cj{lane} = iconst.i64 {lane}");
                let _ = writeln!(out, "        {d}_ck{lane} = isub {d}_cj{lane}, {dst_at_n}");
                let _ = writeln!(
                    out,
                    "        {d}_cge{lane} = icmp uge {d}_cj{lane}, {dst_at_n}"
                );
                let _ = writeln!(
                    out,
                    "        {d}_clt{lane} = icmp ult {d}_ck{lane}, {len_n}"
                );
                let _ = writeln!(
                    out,
                    "        {d}_cin0{lane} = select {d}_clt{lane}, {d}_co, {d}_cz"
                );
                let _ = writeln!(
                    out,
                    "        {d}_cin1{lane} = select {d}_cge{lane}, {d}_cin0{lane}, {d}_cz"
                );
                let _ = writeln!(out, "        {d}_cin{lane} = icmp_imm ne {d}_cin1{lane}, 0");
                let _ = writeln!(out, "        {d}_csk{lane} = iadd {src_at_n}, {d}_ck{lane}");
                let _ = writeln!(
                    out,
                    "        {d}_csoff{lane} = ishl_imm.i64 {d}_csk{lane}, 3"
                );
                let _ = writeln!(
                    out,
                    "        {d}_csaddr{lane} = iadd {src_base}, {d}_csoff{lane}"
                );
                let _ = writeln!(
                    out,
                    "        {d}_cdaddr{lane} = iadd_imm.i64 {}, {offset}",
                    names.value(destination)
                );
                let _ = writeln!(
                    out,
                    "        {d}_cuse{lane} = select {d}_cin{lane}, {d}_csaddr{lane}, {d}_cdaddr{lane}"
                );
                match element_width {
                    crate::composite::SlotWidth::W32 => {
                        let _ = writeln!(
                            out,
                            "        {d}_cs{lane} = load.i32 {d}_cuse{lane}, {d}_cz"
                        );
                        let _ = writeln!(
                            out,
                            "        {d}_cd{lane} = load.i32 {d}_cdaddr{lane}, {d}_cz"
                        );
                        let _ = writeln!(
                            out,
                            "        {d}_cv{lane} = select {d}_cin{lane}, {d}_cs{lane}, {d}_cd{lane}"
                        );
                        let _ = writeln!(
                            out,
                            "        call %mncs_slot_store32({d}, {offset}, {d}_cv{lane})"
                        );
                    }
                    crate::composite::SlotWidth::W64 => {
                        let _ = writeln!(
                            out,
                            "        {d}_cs{lane} = load.i64 {d}_cuse{lane}, {d}_cz"
                        );
                        let _ = writeln!(
                            out,
                            "        {d}_cd{lane} = load.i64 {d}_cdaddr{lane}, {d}_cz"
                        );
                        let _ = writeln!(
                            out,
                            "        {d}_cv{lane} = select {d}_cin{lane}, {d}_cs{lane}, {d}_cd{lane}"
                        );
                        let _ = writeln!(
                            out,
                            "        call %mncs_slot_store64({d}, {offset}, {d}_cv{lane})"
                        );
                    }
                }
            }
            if checked {
                let _ = writeln!(out, "        jump ok_{d}");
                let _ = writeln!(out, "    fail_{d}:");
                out.push_str("        v_bad = iconst.i32 1\n        v_z = iconst.i64 0\n");
                out.push_str(
                    "        store.i32 v_bad, st\n        store.i64 v_z, val\n        return\n",
                );
                let _ = writeln!(out, "    ok_{d}:");
            }
        }
        ScalarInst::SequenceProject {
            dest,
            seq,
            index,
            bound,
            evidence,
            width,
        } => {
            emit_clif_sequence_project(
                out,
                dest,
                seq,
                index,
                bound.clone(),
                evidence,
                *width,
                names,
            );
        }
        ScalarInst::SequenceLength { dest, bound, seq } => match bound {
            mncs_model::SequenceBound::Exact(length) => {
                let _ = writeln!(
                    out,
                    "        {} = iconst.i64 {length}",
                    names.value(&dest.id)
                );
            }
            mncs_model::SequenceBound::UpTo(_) => {
                let _ = writeln!(
                    out,
                    "        {} = ushr_imm.i64 {}, 32",
                    names.value(&dest.id),
                    names.value(seq)
                );
            }
            mncs_model::SequenceBound::Param(_) | mncs_model::SequenceBound::UpToParam(_) => {
                unreachable!("generic SequenceBound must be specialized before backend lowering")
            }
        },
        ScalarInst::ViewConstruct {
            dest,
            source_bound,
            view_cap,
            source,
            start,
            end,
        } => {
            let d = names.value(&dest.id);
            let start_n = names.value(start);
            let end_n = names.value(end);
            let source_len = match source_bound {
                mncs_model::SequenceBound::Exact(length) => {
                    let _ = writeln!(out, "        {d}_sl = iconst.i64 {length}");
                    format!("{d}_sl")
                }
                mncs_model::SequenceBound::UpTo(_) => {
                    let _ = writeln!(
                        out,
                        "        {d}_sl = ushr_imm.i64 {}, 32",
                        names.value(source)
                    );
                    format!("{d}_sl")
                }
                mncs_model::SequenceBound::Param(_) | mncs_model::SequenceBound::UpToParam(_) => {
                    unreachable!(
                        "generic SequenceBound must be specialized before backend lowering"
                    )
                }
            };
            let base = match source_bound {
                mncs_model::SequenceBound::Exact(_) => names.value(source).to_owned(),
                mncs_model::SequenceBound::UpTo(_) => {
                    let _ = writeln!(
                        out,
                        "        {d}_b32 = band {}, 4294967295",
                        names.value(source)
                    );
                    format!("{d}_b32")
                }
                mncs_model::SequenceBound::Param(_) | mncs_model::SequenceBound::UpToParam(_) => {
                    unreachable!(
                        "generic SequenceBound must be specialized before backend lowering"
                    )
                }
            };
            let _ = writeln!(out, "        {d}_gt = icmp ug {start_n}, {end_n}");
            let _ = writeln!(out, "        {d}_over = icmp ugt {end_n}, {source_len}");
            let _ = writeln!(out, "        {d}_span = isub {end_n}, {start_n}");
            let _ = writeln!(out, "        {d}_cap = icmp ugt {d}_span, {view_cap}");
            let _ = writeln!(out, "        {d}_bad12 = bor {d}_gt, {d}_over");
            let _ = writeln!(out, "        {d}_bad = bor {d}_bad12, {d}_cap");
            let _ = writeln!(out, "        brnz {d}_bad, fail_{d}");
            let _ = writeln!(out, "        {d}_addr = iadd {base}, {start_n}");
            let _ = writeln!(out, "        {d}_lo = band {d}_addr, 4294967295");
            let _ = writeln!(out, "        {d}_hi = ishl_imm.i64 {d}_span, 32");
            let _ = writeln!(out, "        {d} = bor {d}_lo, {d}_hi");
            let _ = writeln!(out, "        jump ok_{d}");
            let _ = writeln!(out, "    fail_{d}:");
            out.push_str("        v_bad = iconst.i32 1\n        v_z = iconst.i64 0\n");
            out.push_str(
                "        store.i32 v_bad, st\n        store.i64 v_z, val\n        return\n",
            );
            let _ = writeln!(out, "    ok_{d}:");
        }
        ScalarInst::ViewNarrow {
            dest,
            source,
            new_cap,
        } => {
            let d = names.value(&dest.id);
            // The static capacity is the only thing that changes: trap
            // unless the runtime span fits, then alias the descriptor.
            let _ = writeln!(
                out,
                "        {d}_nspan = ushr_imm.i64 {}, 32",
                names.value(source)
            );
            let _ = writeln!(out, "        {d}_nbad = icmp ugt {d}_nspan, {new_cap}");
            let _ = writeln!(out, "        brnz {d}_nbad, fail_{d}");
            let _ = writeln!(out, "        {d} = {}", names.value(source));
            let _ = writeln!(out, "        jump ok_{d}");
            let _ = writeln!(out, "    fail_{d}:");
            out.push_str("        v_bad = iconst.i32 1\n        v_z = iconst.i64 0\n");
            out.push_str(
                "        store.i32 v_bad, st\n        store.i64 v_z, val\n        return\n",
            );
            let _ = writeln!(out, "    ok_{d}:");
        }
        ScalarInst::BoundCheck {
            dest,
            seq,
            index,
            bound,
        } => {
            let d = names.value(&dest.id);
            // The check is always retained: trap unless the candidate sits
            // below the runtime length, then carry it unchanged.
            let length = match bound {
                mncs_model::SequenceBound::Exact(length) => {
                    let _ = writeln!(out, "        {d}_len = iconst.i64 {length}");
                    format!("{d}_len")
                }
                mncs_model::SequenceBound::UpTo(_) => {
                    let _ = writeln!(
                        out,
                        "        {d}_len = ushr_imm.i64 {}, 32",
                        names.value(seq)
                    );
                    format!("{d}_len")
                }
                mncs_model::SequenceBound::Param(_) | mncs_model::SequenceBound::UpToParam(_) => {
                    unreachable!(
                        "generic SequenceBound must be specialized before backend lowering"
                    )
                }
            };
            let _ = writeln!(
                out,
                "        {d}_bad = icmp uge {}, {length}",
                names.value(index)
            );
            let _ = writeln!(out, "        brnz {d}_bad, fail_{d}");
            let _ = writeln!(out, "        {d} = {}", names.value(index));
            let _ = writeln!(out, "        jump ok_{d}");
            let _ = writeln!(out, "    fail_{d}:");
            out.push_str("        v_bad = iconst.i32 1\n        v_z = iconst.i64 0\n");
            out.push_str(
                "        store.i32 v_bad, st\n        store.i64 v_z, val\n        return\n",
            );
            let _ = writeln!(out, "    ok_{d}:");
        }
        ScalarInst::FiniteIsVariant {
            dest,
            src,
            discriminant,
        } => {
            let _ = writeln!(
                out,
                "        {} = icmp eq {}, {discriminant}",
                names.value(&dest.id),
                names.value(src)
            );
        }
        ScalarInst::Call { dest, callee, args } => {
            let list = args
                .iter()
                .map(|arg| names.value(arg).to_owned())
                .chain(["st".to_owned(), "val".to_owned(), "depth_next".to_owned()])
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(out, "        call %{callee}({list})");
            // The shared `val` cell is 64 bits; 64-bit results (including
            // bit-carried floats) must load the full word, not the low 32.
            let load = match clif_ty(dest.ty) {
                "i64" => "load.i64",
                _ => "load.i32",
            };
            let _ = writeln!(out, "        {} = {load} val", names.value(&dest.id));
        }
    }
}

/// Encode a validated logical constant into the signed textual representation
/// accepted by Cranelift while preserving the bit pattern of unsigned lanes.
/// The scalar realization keeps every value in an i64 cell, so an unsigned
/// i64 constant above `i64::MAX` must be written as its two's-complement i64
/// spelling rather than silently replaced by zero.
fn clif_constant(value: i128, ty: ScalarTy) -> i64 {
    match ty {
        ScalarTy::Int(integer) if !integer.signed => value as u64 as i64,
        _ => value as i64,
    }
}

fn clif_ty(ty: ScalarTy) -> &'static str {
    match ty {
        ScalarTy::Int(integer) if integer.bits == 64 => "i64",
        ScalarTy::Cell | ScalarTy::View | ScalarTy::Mask(_) => "i64",
        // Floats ride bit-carried in uniform i64 cells; use sites bitcast.
        ScalarTy::Float => "i64",
        _ => "i32",
    }
}

/// Bit width of a scalar realization kind for conversion decisions.
fn bits_of(ty: ScalarTy) -> u16 {
    match ty {
        ScalarTy::Bool | ScalarTy::Finite => 32,
        ScalarTy::Byte => 8,
        ScalarTy::Int(integer) => integer.bits,
        ScalarTy::Cell | ScalarTy::View | ScalarTy::Mask(_) => 64,
        ScalarTy::Float => 64,
    }
}

/// Signedness of a scalar realization kind for widening decisions.
fn signed_of(ty: ScalarTy) -> bool {
    matches!(ty, ScalarTy::Int(integer) if integer.signed)
}

/// Text-CLIF realization of a bounded-sequence projection. Exact sequences
/// are canonical cells; views are packed descriptors whose low half holds
/// the base offset and whose high half holds the runtime length.
#[allow(clippy::too_many_arguments)]
fn emit_clif_sequence_project(
    out: &mut String,
    dest: &crate::scalar::ScalarValue,
    seq: &mncs_model::SemanticId,
    index: &mncs_model::SemanticId,
    bound: mncs_model::SequenceBound,
    evidence: &mncs_model::BoundsEvidence,
    width: crate::composite::SlotWidth,
    names: &ClifNames,
) {
    let d = names.value(&dest.id);
    let seq_n = names.value(seq);
    let idx_n = names.value(index);
    let checked = matches!(evidence, mncs_model::BoundsEvidence::RuntimeChecked { .. });
    match bound {
        mncs_model::SequenceBound::Exact(length) => {
            if checked {
                let _ = writeln!(out, "        {d}_lim = iconst.i64 {length}");
                // Out-of-bounds is idx >= length; comparing against
                // length-1 keeps the unsigned comparison wrap-free at zero.
                if length == 0 {
                    let _ = writeln!(out, "        {d}_oob = iconst.i8 1");
                } else {
                    let _ = writeln!(out, "        {d}_lm1 = iconst.i64 {}", length - 1);
                    let _ = writeln!(out, "        {d}_oob = icmp ugt {idx_n}, {d}_lm1");
                }
                let _ = writeln!(out, "        brnz {d}_oob, fail_{d}");
            }
            let _ = writeln!(out, "        {d}_base = {}", seq_n);
            let _ = writeln!(out, "        {d}_off = ishl_imm.i64 {idx_n}, 3");
        }
        mncs_model::SequenceBound::UpTo(_) => {
            if checked {
                let _ = writeln!(out, "        {d}_len = ushr_imm.i64 {seq_n}, 32");
                // Views check against their runtime length; an empty view
                // fails every index.
                let _ = writeln!(out, "        {d}_oob = icmp uge {idx_n}, {d}_len");
                let _ = writeln!(out, "        brnz {d}_oob, fail_{d}");
            }
            let _ = writeln!(out, "        {d}_base = band {seq_n}, 4294967295");
            let _ = writeln!(out, "        {d}_off = ishl_imm.i64 {idx_n}, 3");
        }
        mncs_model::SequenceBound::Param(_) | mncs_model::SequenceBound::UpToParam(_) => {
            unreachable!("generic SequenceBound must be specialized before backend lowering")
        }
    }
    if checked {
        let _ = writeln!(out, "        jump ok_{d}");
        let _ = writeln!(out, "    fail_{d}:");
        out.push_str("        v_bad = iconst.i32 1\n        v_z = iconst.i64 0\n");
        out.push_str("        store.i32 v_bad, st\n        store.i64 v_z, val\n        return\n");
        let _ = writeln!(out, "    ok_{d}:");
    }
    match width {
        crate::composite::SlotWidth::W32 => {
            let _ = writeln!(out, "        {d} = load.u32 {d}_base, {d}_off");
        }
        crate::composite::SlotWidth::W64 => {
            let _ = writeln!(out, "        {d} = load.i64 {d}_base, {d}_off");
        }
    }
}

/// Emit width normalization for division operands in CLIF text: every value
/// slot is i64, so narrow operands are canonicalized to their declared width
/// (sign-extended for signed types, masked for unsigned) before the guards
/// and the native division. Returns the normalized operand names.
fn emit_width_normalize(
    out: &mut String,
    lhs_n: &str,
    rhs_n: &str,
    bits: u16,
    signed: bool,
    dest_n: &str,
) -> (String, String) {
    if bits >= 64 {
        return (lhs_n.to_owned(), rhs_n.to_owned());
    }
    let (lhs_v, rhs_v) = (format!("{dest_n}_ln"), format!("{dest_n}_rn"));
    if signed {
        let shift = 64 - i64::from(bits);
        let _ = writeln!(out, "        {lhs_v} = ishl_imm.i64 {lhs_n}, {shift}");
        let _ = writeln!(out, "        {lhs_v} = sshr_imm.i64 {lhs_v}, {shift}");
        let _ = writeln!(out, "        {rhs_v} = ishl_imm.i64 {rhs_n}, {shift}");
        let _ = writeln!(out, "        {rhs_v} = sshr_imm.i64 {rhs_v}, {shift}");
    } else {
        let mask = (1_i128 << bits) - 1;
        let _ = writeln!(out, "        {lhs_v} = band {lhs_n}, {mask}");
        let _ = writeln!(out, "        {rhs_v} = band {rhs_n}, {mask}");
    }
    (lhs_v, rhs_v)
}

/// Flatten sequence groups so naming and emission walk every concrete
/// instruction exactly once.
fn flatten_scalar(insts: &[ScalarInst]) -> Vec<&ScalarInst> {
    let mut flat = Vec::new();
    for inst in insts {
        match inst {
            ScalarInst::Sequence(nested) => flat.extend(flatten_scalar(nested)),
            other => flat.push(other),
        }
    }
    flat
}

fn scalar_dest(inst: &ScalarInst) -> Option<&crate::scalar::ScalarValue> {
    match inst {
        ScalarInst::Const { dest, .. }
        | ScalarInst::FloatConst { dest, .. }
        | ScalarInst::Float { dest, .. }
        | ScalarInst::FloatIntrinsic { dest, .. }
        | ScalarInst::FloatCompare { dest, .. }
        | ScalarInst::Integer { dest, .. }
        | ScalarInst::Boolean { dest, .. }
        | ScalarInst::BooleanCompare { dest, .. }
        | ScalarInst::BooleanNot { dest, .. }
        | ScalarInst::Compare { dest, .. }
        | ScalarInst::FiniteConstruct { dest, .. }
        | ScalarInst::CellAlloc { dest, .. }
        | ScalarInst::CellLoad { dest, .. }
        | ScalarInst::FiniteIsVariant { dest, .. }
        | ScalarInst::ByteBitwise { dest, .. }
        | ScalarInst::ByteShift { dest, .. }
        | ScalarInst::Convert { dest, .. }
        | ScalarInst::Select { dest, .. }
        | ScalarInst::SequenceReplace { dest, .. }
        | ScalarInst::SequenceCopy { dest, .. }
        | ScalarInst::ViewNarrow { dest, .. }
        | ScalarInst::BoundCheck { dest, .. }
        | ScalarInst::SequenceProject { dest, .. }
        | ScalarInst::SequenceLength { dest, .. }
        | ScalarInst::ViewConstruct { dest, .. }
        | ScalarInst::Call { dest, .. } => Some(dest),
        ScalarInst::CellStoreDiscriminant { .. } | ScalarInst::CellStore { .. } => None,
        ScalarInst::Sequence(_) => None,
    }
}

struct ClifNames {
    values: BTreeMap<mncs_model::SemanticId, String>,
    blocks: BTreeMap<mncs_model::SemanticId, String>,
}

impl ClifNames {
    fn new(function: &ScalarFunction) -> Self {
        let mut values = BTreeMap::new();
        let mut next = 0u32;
        let mut push = |id: &mncs_model::SemanticId| {
            values.entry(id.clone()).or_insert_with(|| {
                let name = format!("v{next}");
                next += 1;
                name
            });
        };
        for param in &function.params {
            push(&param.id);
        }
        for block in &function.blocks {
            for param in &block.params {
                push(&param.id);
            }
            for inst in flatten_scalar(&block.insts) {
                let Some(dest) = scalar_dest(inst) else {
                    continue;
                };
                push(&dest.id);
            }
        }
        let blocks = function
            .blocks
            .iter()
            .enumerate()
            .map(|(index, block)| (block.id.clone(), format!("block{index}")))
            .collect();
        Self { values, blocks }
    }

    fn value(&self, id: &mncs_model::SemanticId) -> &str {
        self.values.get(id).map_or("v_missing", String::as_str)
    }

    fn block(&self, id: &mncs_model::SemanticId) -> &str {
        self.blocks.get(id).map_or("block0", String::as_str)
    }
}

pub fn execute_cranelift(
    artifact: &mncs_model::BackendArtifact,
    request: &ExecutionRequest,
) -> BackendExecutionResult {
    let mut result = empty_execution(artifact, request);
    if let Err(reason) = crate::support::backend_matches_identity(
        artifact,
        &cranelift_backend(),
        CRANELIFT_ARTIFACT_KIND,
    ) {
        return execution_failure(result, ExecutionStatus::InvalidRequest, reason);
    }
    let bytes = match artifact.bytes() {
        Ok(bytes) => bytes,
        Err(reason) => return execution_failure(result, ExecutionStatus::InvalidRequest, reason),
    };
    let payload: CraneliftPayload = match serde_json::from_slice(&bytes) {
        Ok(payload) => payload,
        Err(error) => {
            return execution_failure(
                result,
                ExecutionStatus::InvalidRequest,
                format!("invalid Cranelift payload: {error}"),
            );
        }
    };
    // P1-013: resolve a host-requested generic instantiation to its
    // emitted specialization entry before contract/export lookup.
    let (entry_module, entry_function) = match crate::support::resolve_request_entry(
        artifact,
        &request.target.module,
        &request.target.function,
        &request.type_arguments,
    ) {
        Ok(entry) => entry,
        Err(reason) => return execution_failure(result, ExecutionStatus::InvalidRequest, reason),
    };
    let Some(contract) = crate::support::entry_value_contract(
        &artifact.function_value_contracts,
        &entry_module,
        &entry_function,
    ) else {
        return execution_failure(
            result,
            ExecutionStatus::InvalidRequest,
            "Cranelift execution requires a language-owned function value contract",
        );
    };
    // Canonical boundary values (scalar bits or cell roots) shared by the
    // JIT and AOT realizations so both behave identically.
    let (raw_args, arena_image) = match jit_boundary_arguments(
        &payload,
        &contract.inputs,
        contract.outputs.first(),
        &artifact.composite_value_contracts,
        request,
    ) {
        Ok(outcome) => outcome,
        Err(reason) => {
            return execution_failure(result, ExecutionStatus::InvalidRequest, reason);
        }
    };
    if let Some(image) = &arena_image {
        // Install the canonical argument arena before the call.
        with_jit_arena(|arena| {
            arena.clear();
            arena.extend_from_slice(image);
        });
    }
    clear_jit_failure_state();
    // RFC 0047 §5 uniform fuel: seed the entry depth from the request
    // budget so an explicit budget means the same fuel here as on the
    // reference interpreters (zero seed is the historical full cap).
    let entry_depth = match crate::support::depth_seed_for_request(request) {
        Ok(seed) => seed as i64,
        Err(reason) => {
            return execution_failure(result, ExecutionStatus::InvalidRequest, reason);
        }
    };
    // The JIT trampoline table is keyed by module-qualified native symbol
    // (ENG-PRESSURE-0017); resolve the entry the same way here. Refused
    // entrypoints (P1-B02 admission) fail closed as Unsupported.
    let Some(entry) =
        crate::support::resolve_entry_export(&payload.exports, &entry_module, &entry_function)
    else {
        return execution_failure(
            result,
            ExecutionStatus::Unsupported,
            crate::support::unrealized_entry_reason(&entry_module, &entry_function),
        );
    };
    match jit_execute_with_arguments(&payload, &entry, &raw_args, entry_depth) {
        Ok((status, value)) => {
            if JIT_OOB.load(std::sync::atomic::Ordering::Relaxed) {
                // A host slot access escaped the installed arena image.
                // Allocation-cap exhaustion is a bounded resource failure
                // with the attributed request/arena detail; anything else
                // (wild address) fails closed as a runtime failure instead
                // of decoding possibly-zeroed cells (WEB-P-012).
                let diagnosis = take_jit_diagnosis();
                if JIT_EXHAUSTED.load(std::sync::atomic::Ordering::Relaxed) {
                    return execution_failure(
                        result,
                        ExecutionStatus::BudgetExhausted,
                        diagnosis.unwrap_or_else(|| {
                            "MNCS_RSRC_EXHAUSTED cranelift JIT canonical arena exhausted".to_owned()
                        }),
                    );
                }
                return execution_failure(
                    result,
                    ExecutionStatus::RuntimeFailure,
                    diagnosis.unwrap_or_else(|| {
                        "cranelift JIT cell access exceeded the arena image; failing closed"
                            .to_owned()
                    }),
                );
            }
            // WEB-P-012: a non-returned JIT status carries an attributed
            // reason instead of a silent null.
            if status != ExecutionStatus::Returned {
                return execution_failure(
                    result,
                    status,
                    format!("cranelift JIT execution ended with status {status:?}"),
                );
            }
            result.status = status;
            result.steps = 1;
            match decode_jit_observation(
                contract.outputs.first(),
                status,
                value,
                arena_image.is_some(),
                &artifact.composite_value_contracts,
            ) {
                Ok(returned) => {
                    result.returned = returned;
                    result
                }
                Err(reason) => execution_failure(result, ExecutionStatus::InvalidRequest, reason),
            }
        }
        Err(reason) => {
            // Host JIT may be denied executable memory by policy. That is an
            // environment restriction, not a lowering or semantic failure;
            // fall back to the AOT object + external-link route when a
            // toolchain is present.
            if reason.contains("readable+executable") || reason.contains("executable memory") {
                match aot_fallback_execute(artifact, &payload, request, &raw_args, &arena_image) {
                    Ok(run) => {
                        // WEB-P-012: attribute non-returned observations;
                        // never a silent null reason.
                        if run.status != ExecutionStatus::Returned {
                            let reason = run.reason.unwrap_or_else(|| {
                                format!(
                                    "native execution ended with status {:?} and no attributed reason",
                                    run.status
                                )
                            });
                            return execution_failure(result, run.status, reason);
                        }
                        result.status = run.status;
                        result.steps = 1;
                        match crate::support::decode_native_observation(
                            contract.outputs.first(),
                            run.status,
                            run.value,
                            run.arena_hex.as_deref(),
                            &artifact.composite_value_contracts,
                        ) {
                            Ok(returned) => {
                                result.returned = returned;
                                result
                            }
                            Err(reason) => {
                                execution_failure(result, ExecutionStatus::InvalidRequest, reason)
                            }
                        }
                    }
                    Err(fallback_error) => execution_failure(
                        result,
                        ExecutionStatus::Unsupported,
                        format!("jit unavailable ({reason}); aot fallback: {fallback_error}"),
                    ),
                }
            } else {
                execution_failure(result, ExecutionStatus::Unsupported, reason)
            }
        }
    }
}

/// AOT fallback: emit a host-ISA ELF object from the same scalar lowering,
/// link it against the cell-runtime process driver, and observe it externally.
fn aot_fallback_execute(
    artifact: &mncs_model::BackendArtifact,
    payload: &CraneliftPayload,
    request: &ExecutionRequest,
    raw_args: &[i64],
    arena_image: &Option<Vec<u8>>,
) -> Result<crate::support::NativeRunView, String> {
    use crate::native::{compile_object_and_run_full, probe_clang, probe_gcc};
    // P1-013: resolve a host-requested generic instantiation to its
    // emitted specialization entry before contract/export lookup.
    let (entry_module, entry_function) = crate::support::resolve_request_entry(
        artifact,
        &request.target.module,
        &request.target.function,
        &request.type_arguments,
    )?;
    let Some(contract) = crate::support::entry_value_contract(
        &artifact.function_value_contracts,
        &entry_module,
        &entry_function,
    ) else {
        return Err(
            "Cranelift AOT execution requires a language-owned function value contract".to_owned(),
        );
    };
    // Arity gate (P-006), mirroring the JIT path and the LLVM gate: a
    // miscounted argv would otherwise reach the linked driver, whose
    // failure would be unattributed to the request.
    if contract.inputs.len() != request.arguments.len() {
        return Err(format!(
            "backend request violates the language-owned value contract: expected {} argument(s), received {}",
            contract.inputs.len(),
            request.arguments.len()
        ));
    }
    if arena_image.is_none() && contract.inputs.iter().any(crate::support::contract_is_cell) {
        return Err(
            "composite parameters require a canonical call file for this request".to_owned(),
        );
    }
    let names = function_names(&payload.program, &payload.ssa);
    let scalar = lower_to_scalar(&payload.program, &payload.ssa, &names);
    let copy_shapes = call_result_copy_shapes(&payload.program, &payload.ssa, &names);
    let loop_regions = cranelift_loop_region_plans(&payload.program, &payload.ssa, &names, &scalar);
    let object = aot_object_bytes_with_loop_regions(&scalar, &copy_shapes, &loop_regions, true)?;
    let linker = probe_clang()
        .or_else(probe_gcc)
        .ok_or_else(|| "neither clang nor gcc is present".to_owned())?;
    // The linked object contains the admitted module functions, so the
    // driver must define the cell runtime whenever any admitted function
    // manipulates cells. The entry symbol is module-qualified
    // (ENG-PRESSURE-0017). Refused entrypoints (P1-B02 admission) fail
    // closed instead of mislinking.
    let entry =
        crate::support::resolve_entry_export(&payload.exports, &entry_module, &entry_function)
            .ok_or_else(|| {
                crate::support::unrealized_entry_reason(&entry_module, &entry_function)
            })?;
    // RFC 0047 §5 uniform fuel (see `execute_cranelift`).
    let entry_depth = crate::support::depth_seed_for_request(request)?;
    let driver = if crate::support::scalar_module_needs_arena_symbols(&scalar) {
        crate::support::process_driver_cell_runtime(
            &entry,
            &contract.inputs,
            contract.outputs.first(),
            entry_depth,
            CRANELIFT_ARENA_BYTES,
        )
    } else {
        crate::support::process_driver(
            &entry,
            &contract.inputs,
            contract.outputs.first(),
            entry_depth,
        )
    };
    // The C driver parses scalar words itself (`strtod` for floats), so
    // argv carries the decimal request spellings, not the bit-carried
    // JIT words: re-stringified float bits would parse as huge decimals.
    let argv: Vec<String> = if arena_image.is_some() {
        Vec::new()
    } else {
        crate::native::argv_from_request(request)?
    };
    let call_path = arena_image.as_ref().map(|image| {
        let mut blob = Vec::new();
        blob.extend_from_slice(&0x4d4e435331_u64.to_le_bytes());
        blob.extend_from_slice(&(raw_args.len() as u64).to_le_bytes());
        for (index, argument) in raw_args.iter().enumerate() {
            let kind = if contract
                .inputs
                .get(index)
                .is_some_and(crate::support::contract_is_cell)
            {
                1u64
            } else {
                0u64
            };
            blob.extend_from_slice(&kind.to_le_bytes());
            blob.extend_from_slice(&(*argument as u64).to_le_bytes());
        }
        blob.extend_from_slice(&(image.len() as u64).to_le_bytes());
        blob.extend_from_slice(image);
        let digest = crate::support::sha256_hex(&blob);
        let path = std::env::temp_dir().join(format!("mncs-call-{digest}.bin"));
        let _ = std::fs::write(&path, &blob);
        path
    });
    compile_object_and_run_full(
        "mncs.o",
        &object,
        "driver.c",
        &driver,
        &linker,
        &argv,
        call_path.as_deref(),
    )
    .map_err(|error| format!("{:?}: {}", error.status(), error.reason()))
}

fn jit_execute_with_arguments(
    payload: &CraneliftPayload,
    function_name: &str,
    raw_args: &[i64],
    entry_depth: i64,
) -> Result<(ExecutionStatus, i128), String> {
    if payload.clif.trim().is_empty() {
        return Err("Cranelift artifact has empty CLIF".to_owned());
    }
    let names = function_names(&payload.program, &payload.ssa);
    let scalar = lower_to_scalar(&payload.program, &payload.ssa, &names);
    if emit_clif(&scalar) != payload.clif {
        return Err(
            "Cranelift CLIF identity does not match the selected SSA in the payload".to_owned(),
        );
    }
    let copy_shapes = call_result_copy_shapes(&payload.program, &payload.ssa, &names);
    let graph_shapes =
        call_result_graph_shapes(&payload.program, &payload.ssa, &names, &copy_shapes);
    let loop_regions = cranelift_loop_region_plans(&payload.program, &payload.ssa, &names, &scalar);
    let mut session = JitSession::new_with_loop_regions_and_graph_shapes(
        &scalar,
        &copy_shapes,
        &loop_regions,
        &graph_shapes,
    )?;
    session.call(function_name, raw_args, entry_depth)
}

fn integer_bounds(bits: u16, signed: bool) -> (i64, i64) {
    if bits == 0 {
        return (0, 0);
    }
    if !signed {
        // u64 values ride in signed i64 cells, so the upper bound is the
        // all-ones bit pattern (`-1` as i64, `2^64 - 1` unsigned). Callers
        // widen through `uextend`, which recovers the true magnitude.
        if bits >= 64 {
            (0, -1)
        } else if bits >= 63 {
            (0, i64::MAX)
        } else {
            (0, (1i64 << bits) - 1)
        }
    } else if bits >= 63 {
        (i64::MIN, i64::MAX)
    } else {
        let top = 1i64 << (bits - 1);
        (-top, top - 1)
    }
}

/// Sliver-safe `(bad-if predicate, lo, hi)` for a guarded float-to-integer
/// conversion (Profile 0.12), as host f64 values. The range check runs on
/// the untruncated value: the upper bound is exact as-is, while the lower
/// bound admits the fractional sliver `(lo - 1, lo)` whose truncation still
/// lands in domain. The i64 sliver is empty, so plain less-than is exact
/// there; narrower signed domains spell `lo - 1` exactly; unsigned uses
/// `v <= -1`, which also admits `-0.0` (truncates to zero, in domain).
fn float_guard_bounds(to: ScalarTy) -> (cranelift_codegen::ir::condcodes::FloatCC, f64, f64) {
    use cranelift_codegen::ir::condcodes::FloatCC;
    let bits = bits_of(to);
    let signed = signed_of(to);
    let hi = 2f64.powi(if signed {
        i32::from(bits) - 1
    } else {
        i32::from(bits)
    });
    if signed && bits == 64 {
        (FloatCC::LessThan, -2f64.powi(63), hi)
    } else if signed {
        (
            FloatCC::LessThanOrEqual,
            -2f64.powi(i32::from(bits) - 1) - 1.0,
            hi,
        )
    } else {
        (FloatCC::LessThanOrEqual, -1.0, hi)
    }
}

/// Host ISA for JIT and AOT realizations (same target facts).
fn host_isa() -> Result<std::sync::Arc<dyn cranelift_codegen::isa::TargetIsa>, String> {
    use cranelift_codegen::settings::{self, Configurable};
    let mut flag_builder = settings::builder();
    flag_builder
        .set("use_colocated_libcalls", "false")
        .map_err(|error| error.to_string())?;
    let is_pic = if cfg!(target_arch = "x86_64") {
        "true"
    } else {
        "false"
    };
    flag_builder
        .set("is_pic", is_pic)
        .map_err(|error| error.to_string())?;
    let _ = flag_builder.set("enable_verifier", "true");
    let isa_builder =
        cranelift_native::builder().map_err(|error| format!("unsupported target: {error}"))?;
    isa_builder
        .finish(settings::Flags::new(flag_builder))
        .map_err(|error| error.to_string())
}

/// Emit a native ELF object without result-shape metadata for call-region
/// copying. The runtime fallback uses the internal shape-aware variant; this
/// entry point remains available to the backend development surface.
#[allow(dead_code)]
pub fn aot_object_bytes(scalar: &ScalarModule) -> Result<Vec<u8>, String> {
    aot_object_bytes_with_call_regions(scalar, &BTreeMap::new(), false)
}

fn aot_object_bytes_with_call_regions(
    scalar: &ScalarModule,
    call_copy_shapes: &BTreeMap<String, crate::lower::CopyShape>,
    reclaim_call_regions: bool,
) -> Result<Vec<u8>, String> {
    aot_object_bytes_with_loop_regions(
        scalar,
        call_copy_shapes,
        &BTreeMap::new(),
        reclaim_call_regions,
    )
}

fn aot_object_bytes_with_loop_regions(
    scalar: &ScalarModule,
    call_copy_shapes: &BTreeMap<String, crate::lower::CopyShape>,
    loop_region_plans: &BTreeMap<String, CraneliftLoopRegionPlan>,
    reclaim_call_regions: bool,
) -> Result<Vec<u8>, String> {
    use cranelift_object::{ObjectBuilder, ObjectModule};
    let isa = host_isa()?;
    let builder = ObjectBuilder::new(
        isa,
        "mncs".to_string().into_bytes(),
        cranelift_module::default_libcall_names(),
    )
    .map_err(|error| error.to_string())?;
    let mut object_module = ObjectModule::new(builder);
    declare_and_build(
        &mut object_module,
        scalar,
        call_copy_shapes,
        loop_region_plans,
        reclaim_call_regions,
        true,
        false,
        &BTreeMap::new(),
    )?;
    let product = object_module.finish();
    let mut written = Vec::new();
    product
        .object
        .write_stream(&mut written)
        .map_err(|error| error.to_string())?;
    Ok(written)
}

/// Declare (once per function build) one of the canonical-cell runtime
/// entry points. All share the uniform i64 signature family:
///   mncs_cell_alloc(bytes) -> offset
///   mncs_slot_store32/64(at, value)
///   mncs_slot_load32/64(at) -> zero-extended value
/// Trigonometry shims (Profile 0.12): same-process libm, exactly like
/// the reference executor. Registered under the plain C library names so
/// AOT objects resolve them from libm at link time with no driver change.
extern "C" fn mncs_sin_shim(x: f64) -> f64 {
    x.sin()
}

/// Trigonometry shims (Profile 0.12): same-process libm, exactly like
/// the reference executor. Registered under the plain C library names so
/// AOT objects resolve them from libm at link time with no driver change.
extern "C" fn mncs_cos_shim(x: f64) -> f64 {
    x.cos()
}

fn module_uses_trig(module: &ScalarModule) -> bool {
    module.functions.iter().any(|function| {
        function.blocks.iter().any(|block| {
            block
                .insts
                .iter()
                .any(|inst| matches!(inst, ScalarInst::FloatIntrinsic { .. }))
        })
    })
}

/// Declare (once per function build) one of the trigonometry entry
/// points. Both share the uniform binary64 signature `sin/cos(f64)`.
fn trig_libcall<M: cranelift_module::Module>(
    module: &mut M,
    func: &mut cranelift_codegen::ir::Function,
    name: &str,
) -> cranelift_codegen::ir::FuncRef {
    use cranelift_codegen::ir::{AbiParam, Signature, types};
    use cranelift_module::Linkage;
    let mut sig = Signature::new(module.target_config().default_call_conv);
    sig.params.push(AbiParam::new(types::F64));
    sig.returns.push(AbiParam::new(types::F64));
    let id = module
        .declare_function(name, Linkage::Import, &sig)
        .expect("declare trig libcall");
    module.declare_func_in_func(id, func)
}

fn cell_libcall<M: cranelift_module::Module>(
    module: &mut M,
    func: &mut cranelift_codegen::ir::Function,
    name: &'static str,
) -> cranelift_codegen::ir::FuncRef {
    use cranelift_codegen::ir::{AbiParam, Signature, types};
    use cranelift_module::Linkage;
    let mut sig = Signature::new(module.target_config().default_call_conv);
    match name {
        "mncs_slot_store32" | "mncs_slot_store64" => {
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
        }
        "mncs_cell_reset" => {
            sig.params.push(AbiParam::new(types::I64));
        }
        "mncs_cell_rebase_graph" => {
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            sig.returns.push(AbiParam::new(types::I64));
        }
        "mncs_cell_cursor" => {
            sig.returns.push(AbiParam::new(types::I64));
        }
        "mncs_cell_alloc" | "mncs_slot_load32" | "mncs_slot_load64" => {
            sig.params.push(AbiParam::new(types::I64));
            sig.returns.push(AbiParam::new(types::I64));
        }
        "mncs_cell_alloc_profiled" => {
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            sig.returns.push(AbiParam::new(types::I64));
        }
        _ => unreachable!("unknown cell libcall {name}"),
    }
    let id = module
        .declare_function(name, Linkage::Import, &sig)
        .expect("declare cell libcall");
    module.declare_func_in_func(id, func)
}

/// Emit one canonical-cell allocation, optionally tagged with its source
/// instruction for the opt-in live-arena diagnostic.
fn clif_cell_alloc<M: cranelift_module::Module>(
    module: &mut M,
    builder: &mut cranelift_frontend::FunctionBuilder<'_>,
    bytes: u64,
    site: Option<u32>,
) -> cranelift_codegen::ir::Value {
    use cranelift_codegen::ir::{InstBuilder, types};
    let bytes = builder.ins().iconst(types::I64, bytes as i64);
    let call = if let Some(site) = site {
        let callee = cell_libcall(module, builder.func, "mncs_cell_alloc_profiled");
        let site = builder.ins().iconst(types::I64, i64::from(site));
        builder.ins().call(callee, &[bytes, site])
    } else {
        let callee = cell_libcall(module, builder.func, "mncs_cell_alloc");
        builder.ins().call(callee, &[bytes])
    };
    builder.inst_results(call)[0]
}

fn clif_slot_load<M: cranelift_module::Module>(
    module: &mut M,
    builder: &mut cranelift_frontend::FunctionBuilder<'_>,
    cell: cranelift_codegen::ir::Value,
    offset: u32,
    width: crate::composite::SlotWidth,
) -> cranelift_codegen::ir::Value {
    use cranelift_codegen::ir::{InstBuilder, types};
    let name = match width {
        crate::composite::SlotWidth::W32 => "mncs_slot_load32",
        crate::composite::SlotWidth::W64 => "mncs_slot_load64",
    };
    let load = cell_libcall(module, builder.func, name);
    let offset = builder.ins().iconst(types::I64, i64::from(offset));
    let address = builder.ins().iadd(cell, offset);
    let call = builder.ins().call(load, &[address]);
    builder.inst_results(call)[0]
}

fn clif_slot_store<M: cranelift_module::Module>(
    module: &mut M,
    builder: &mut cranelift_frontend::FunctionBuilder<'_>,
    cell: cranelift_codegen::ir::Value,
    offset: u32,
    width: crate::composite::SlotWidth,
    value: cranelift_codegen::ir::Value,
) {
    use cranelift_codegen::ir::{InstBuilder, types};
    let name = match width {
        crate::composite::SlotWidth::W32 => "mncs_slot_store32",
        crate::composite::SlotWidth::W64 => "mncs_slot_store64",
    };
    let store = cell_libcall(module, builder.func, name);
    let offset = builder.ins().iconst(types::I64, i64::from(offset));
    let address = builder.ins().iadd(cell, offset);
    builder.ins().call(store, &[address, value]);
}

fn clif_scratch_store(
    builder: &mut cranelift_frontend::FunctionBuilder<'_>,
    scratch: cranelift_codegen::ir::StackSlot,
    word: u32,
    value: cranelift_codegen::ir::Value,
) {
    use cranelift_codegen::ir::{InstBuilder, types};
    builder
        .ins()
        .stack_store(types::I64, value, scratch, (word * 8) as i32);
}

fn clif_scratch_load(
    builder: &mut cranelift_frontend::FunctionBuilder<'_>,
    scratch: cranelift_codegen::ir::StackSlot,
    word: u32,
) -> cranelift_codegen::ir::Value {
    use cranelift_codegen::ir::{InstBuilder, types};
    builder
        .ins()
        .stack_load(types::I64, types::I64, scratch, (word * 8) as i32)
}

/// Flatten a returned canonical cell graph into native stack scratch before
/// a call-frame cursor rewind. References are recorded alongside their
/// pointees so `flatten_words` remains a structural layout contract shared
/// with the existing WASM loop-region copier. Every word read by rebuilding
/// the matching shape is written on the active flatten path, so scratch does
/// not need a per-copy zero fill.
fn clif_flatten_cell<M: cranelift_module::Module>(
    module: &mut M,
    builder: &mut cranelift_frontend::FunctionBuilder<'_>,
    cell: cranelift_codegen::ir::Value,
    shape: &crate::lower::CopyShape,
    scratch: cranelift_codegen::ir::StackSlot,
    base: u32,
) -> Result<u32, String> {
    use crate::lower::CopyShape;
    use cranelift_codegen::ir::condcodes::IntCC;
    use cranelift_codegen::ir::{BlockArg, InstBuilder};
    match shape {
        CopyShape::Word(_) => {
            clif_scratch_store(builder, scratch, base, cell);
            Ok(1)
        }
        CopyShape::Record(fields) => {
            let mut used = 0;
            for (index, (width, nested)) in fields.iter().enumerate() {
                let loaded = clif_slot_load(module, builder, cell, index as u32 * 8, *width);
                match nested {
                    CopyShape::Word(_) => {
                        clif_scratch_store(builder, scratch, base + used, loaded);
                        used += 1;
                    }
                    nested => {
                        clif_scratch_store(builder, scratch, base + used, loaded);
                        used += 1;
                        used += clif_flatten_cell(
                            module,
                            builder,
                            loaded,
                            nested,
                            scratch,
                            base + used,
                        )?;
                    }
                }
            }
            Ok(used)
        }
        CopyShape::Finite(variants) => {
            let tag = clif_slot_load(module, builder, cell, 0, crate::composite::SlotWidth::W32);
            clif_scratch_store(builder, scratch, base, tag);
            let join = builder.create_block();
            let mut max_payload = 0;
            for (index, (discriminant, payload)) in variants.iter().enumerate() {
                let case = builder.create_block();
                let next = if index + 1 == variants.len() {
                    join
                } else {
                    builder.create_block()
                };
                let matches = builder
                    .ins()
                    .icmp_imm_s(IntCC::Equal, tag, i64::from(*discriminant));
                builder
                    .ins()
                    .brif(matches, case, &[] as &[BlockArg], next, &[] as &[BlockArg]);
                builder.switch_to_block(case);
                let mut used = 0;
                for (field_index, (width, nested)) in payload.iter().enumerate() {
                    let loaded =
                        clif_slot_load(module, builder, cell, (field_index as u32 + 1) * 8, *width);
                    match nested {
                        CopyShape::Word(_) => {
                            clif_scratch_store(builder, scratch, base + 1 + used, loaded);
                            used += 1;
                        }
                        nested => {
                            clif_scratch_store(builder, scratch, base + 1 + used, loaded);
                            used += 1;
                            used += clif_flatten_cell(
                                module,
                                builder,
                                loaded,
                                nested,
                                scratch,
                                base + 1 + used,
                            )?;
                        }
                    }
                }
                max_payload = max_payload.max(used);
                builder.ins().jump(join, &[] as &[BlockArg]);
                builder.switch_to_block(next);
            }
            builder.switch_to_block(join);
            Ok(1 + max_payload)
        }
        CopyShape::Lanes {
            count,
            stride_bytes,
            element,
        } => {
            let lane_width = match element.as_ref() {
                CopyShape::Word(width) => *width,
                _ => crate::composite::SlotWidth::W64,
            };
            let mut used = 0;
            for lane in 0..*count {
                let loaded = clif_slot_load(
                    module,
                    builder,
                    cell,
                    lane.saturating_mul(*stride_bytes),
                    lane_width,
                );
                match element.as_ref() {
                    CopyShape::Word(_) => {
                        clif_scratch_store(builder, scratch, base + used, loaded);
                        used += 1;
                    }
                    nested => {
                        clif_scratch_store(builder, scratch, base + used, loaded);
                        used += 1;
                        used += clif_flatten_cell(
                            module,
                            builder,
                            loaded,
                            nested,
                            scratch,
                            base + used,
                        )?;
                    }
                }
            }
            Ok(used)
        }
    }
}

/// Rebuild a preserved result graph in the caller's region after the callee
/// allocation cursor has been rewound. Nested cell references are recreated
/// recursively, so no returned pointer can still target the discarded frame.
fn clif_rebuild_cell<M: cranelift_module::Module>(
    module: &mut M,
    builder: &mut cranelift_frontend::FunctionBuilder<'_>,
    shape: &crate::lower::CopyShape,
    scratch: cranelift_codegen::ir::StackSlot,
    base: u32,
    allocation_site: Option<u32>,
) -> Result<cranelift_codegen::ir::Value, String> {
    use crate::lower::CopyShape;
    use cranelift_codegen::ir::condcodes::IntCC;
    use cranelift_codegen::ir::{BlockArg, InstBuilder};
    match shape {
        CopyShape::Word(_) => Ok(clif_scratch_load(builder, scratch, base)),
        CopyShape::Record(fields) => {
            let bytes = crate::lower::cell_bytes(shape);
            let cell = clif_cell_alloc(module, builder, u64::from(bytes), allocation_site);
            let mut used = 0;
            for (index, (width, nested)) in fields.iter().enumerate() {
                match nested {
                    CopyShape::Word(_) => {
                        let value = clif_scratch_load(builder, scratch, base + used);
                        clif_slot_store(module, builder, cell, index as u32 * 8, *width, value);
                        used += 1;
                    }
                    nested => {
                        // The first scratch word is the old reference. It is
                        // intentionally ignored; the rebuilt child is new.
                        used += 1;
                        let child = clif_rebuild_cell(
                            module,
                            builder,
                            nested,
                            scratch,
                            base + used,
                            allocation_site,
                        )?;
                        clif_slot_store(module, builder, cell, index as u32 * 8, *width, child);
                        used += crate::lower::flatten_words(nested);
                    }
                }
            }
            Ok(cell)
        }
        CopyShape::Finite(variants) => {
            let tag = clif_scratch_load(builder, scratch, base);
            let bytes = crate::lower::cell_bytes(shape);
            let cell = clif_cell_alloc(module, builder, u64::from(bytes), allocation_site);
            clif_slot_store(
                module,
                builder,
                cell,
                0,
                crate::composite::SlotWidth::W32,
                tag,
            );
            let join = builder.create_block();
            for (index, (discriminant, payload)) in variants.iter().enumerate() {
                let case = builder.create_block();
                let next = if index + 1 == variants.len() {
                    join
                } else {
                    builder.create_block()
                };
                let matches = builder
                    .ins()
                    .icmp_imm_s(IntCC::Equal, tag, i64::from(*discriminant));
                builder
                    .ins()
                    .brif(matches, case, &[] as &[BlockArg], next, &[] as &[BlockArg]);
                builder.switch_to_block(case);
                let mut used = 0;
                for (field_index, (width, nested)) in payload.iter().enumerate() {
                    let offset = (field_index as u32 + 1) * 8;
                    match nested {
                        CopyShape::Word(_) => {
                            let value = clif_scratch_load(builder, scratch, base + 1 + used);
                            clif_slot_store(module, builder, cell, offset, *width, value);
                            used += 1;
                        }
                        nested => {
                            used += 1;
                            let child = clif_rebuild_cell(
                                module,
                                builder,
                                nested,
                                scratch,
                                base + 1 + used,
                                allocation_site,
                            )?;
                            clif_slot_store(module, builder, cell, offset, *width, child);
                            used += crate::lower::flatten_words(nested);
                        }
                    }
                }
                builder.ins().jump(join, &[] as &[BlockArg]);
                builder.switch_to_block(next);
            }
            builder.switch_to_block(join);
            Ok(cell)
        }
        CopyShape::Lanes {
            count,
            stride_bytes,
            element,
        } => {
            let bytes = crate::lower::cell_bytes(shape);
            let cell = clif_cell_alloc(module, builder, u64::from(bytes), allocation_site);
            let lane_width = match element.as_ref() {
                CopyShape::Word(width) => *width,
                _ => crate::composite::SlotWidth::W64,
            };
            let mut used = 0;
            for lane in 0..*count {
                let offset = lane.saturating_mul(*stride_bytes);
                match element.as_ref() {
                    CopyShape::Word(_) => {
                        let value = clif_scratch_load(builder, scratch, base + used);
                        clif_slot_store(module, builder, cell, offset, lane_width, value);
                        used += 1;
                    }
                    nested => {
                        used += 1;
                        let child = clif_rebuild_cell(
                            module,
                            builder,
                            nested,
                            scratch,
                            base + used,
                            allocation_site,
                        )?;
                        clif_slot_store(module, builder, cell, offset, lane_width, child);
                        used += crate::lower::flatten_words(nested);
                    }
                }
            }
            Ok(cell)
        }
    }
}

/// A conservative Cranelift loop-region plan. One stack scratch area is
/// shared by every edge because only one edge runs at a time. Cells carried
/// by a loop header are flattened there, the canonical arena is rewound to
/// the activation mark, and the cells are rebuilt before entering the
/// header again.
#[derive(Debug, Clone, Default)]
struct CraneliftLoopRegionPlan {
    headers: BTreeMap<usize, CraneliftLoopHeaderPlan>,
    edges: BTreeMap<(usize, usize), CraneliftLoopEdgePlan>,
    scratch_words: u32,
}

#[derive(Debug, Clone, Default)]
struct CraneliftLoopHeaderPlan {
    /// Header parameter index and its finite canonical cell layout.
    copies: Vec<(usize, crate::lower::CopyShape)>,
}

#[derive(Debug, Clone, Default)]
struct CraneliftLoopEdgePlan {
    target: usize,
    backedge_header: Option<usize>,
    exited_headers: Vec<usize>,
}

// Loop rewriting duplicates flatten/rebuild operations into each backedge.
// Keep that generated code bounded alongside the existing caller-region
// copier, and spend a small aggregate budget per function so a source module
// with many loops cannot turn arena reclamation into a JIT code-size spike.
const CRANELIFT_LOOP_COPY_WORD_CAP: u32 = 8_192;
const CRANELIFT_LOOP_FUNCTION_COPY_WORD_CAP: u32 = 8_192;

/// Return the source values used by each block, including values forwarded
/// through live destination block parameters. A malformed CFG returns None
/// so callers can keep the existing conservative allocation behavior.
fn scalar_block_live_values(function: &ScalarFunction) -> Option<Vec<BTreeSet<SemanticId>>> {
    let block_count = function.blocks.len();
    let mut indices = BTreeMap::new();
    for (index, block) in function.blocks.iter().enumerate() {
        if indices.insert(block.id.clone(), index).is_some() {
            return None;
        }
    }

    let mut successors: Vec<Vec<(usize, Vec<SemanticId>)>> = vec![Vec::new(); block_count];
    for (index, block) in function.blocks.iter().enumerate() {
        let mut add_edge = |target: &SemanticId, arguments: &[SemanticId]| -> bool {
            let Some(target_index) = indices.get(target).copied() else {
                return false;
            };
            if arguments.len() != function.blocks[target_index].params.len() {
                return false;
            }
            successors[index].push((target_index, arguments.to_vec()));
            true
        };
        let valid = match &block.term {
            ScalarTerm::Return { .. } | ScalarTerm::Fail => true,
            ScalarTerm::Jump { target, args } => add_edge(target, args),
            ScalarTerm::Branch {
                then_target,
                then_args,
                else_target,
                else_args,
                ..
            } => add_edge(then_target, then_args) && add_edge(else_target, else_args),
        };
        if !valid {
            return None;
        }
    }

    let mut live_values: Vec<BTreeSet<SemanticId>> = function
        .blocks
        .iter()
        .map(|block| {
            let mut uses = BTreeSet::new();
            for inst in flatten_scalar(&block.insts) {
                scalar_inst_uses(inst, &mut uses);
            }
            match &block.term {
                ScalarTerm::Return { value } => {
                    uses.insert(value.clone());
                }
                ScalarTerm::Branch { cond, .. } => {
                    uses.insert(cond.clone());
                }
                ScalarTerm::Jump { .. } | ScalarTerm::Fail => {}
            }
            uses
        })
        .collect();
    loop {
        let mut changed = false;
        for (source, edges) in successors.iter().enumerate() {
            for (target, arguments) in edges {
                for (parameter, argument) in function.blocks[*target].params.iter().zip(arguments) {
                    if live_values[*target].contains(&parameter.id)
                        && live_values[source].insert(argument.clone())
                    {
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    Some(live_values)
}

/// Return values whose allocations or Cranelift definitions can reach a use
/// anywhere in the function. Unlike the per-block sets, this follows direct
/// dominating SSA values across blocks as well as live block parameters.
fn scalar_function_live_values(function: &ScalarFunction) -> Option<BTreeSet<SemanticId>> {
    let blocks_live = scalar_block_live_values(function)?;
    let indices: BTreeMap<SemanticId, usize> = function
        .blocks
        .iter()
        .enumerate()
        .map(|(index, block)| (block.id.clone(), index))
        .collect();
    let mut live: BTreeSet<SemanticId> = blocks_live.into_iter().flatten().collect();
    loop {
        let mut changed = false;
        for block in &function.blocks {
            let mut add_edge = |target: &SemanticId, arguments: &[SemanticId]| -> bool {
                let Some(target_index) = indices.get(target).copied() else {
                    return false;
                };
                let params = &function.blocks[target_index].params;
                if arguments.len() != params.len() {
                    return false;
                }
                for (parameter, argument) in params.iter().zip(arguments) {
                    if live.contains(&parameter.id) && live.insert(argument.clone()) {
                        changed = true;
                    }
                }
                true
            };
            let valid = match &block.term {
                ScalarTerm::Return { .. } | ScalarTerm::Fail => true,
                ScalarTerm::Jump { target, args } => add_edge(target, args),
                ScalarTerm::Branch {
                    then_target,
                    then_args,
                    else_target,
                    else_args,
                    ..
                } => add_edge(then_target, then_args) && add_edge(else_target, else_args),
            };
            drop(add_edge);
            if !valid {
                return None;
            }
        }
        if !changed {
            return Some(live);
        }
    }
}

/// Return a value forwarded to a block parameter. Dead parameters still exist
/// in Cranelift's current block signatures, so their unused edge arguments are
/// represented by a harmless zero when the source value itself was elided.
fn clif_edge_value(
    builder: &mut cranelift_frontend::FunctionBuilder<'_>,
    id: &SemanticId,
    live_values: Option<&BTreeSet<SemanticId>>,
    values: &BTreeMap<SemanticId, cranelift_codegen::ir::Value>,
) -> Result<cranelift_codegen::ir::Value, String> {
    if let Some(value) = values.get(id) {
        return Ok(*value);
    }
    if live_values.is_some_and(|live| !live.contains(id)) {
        return Ok(builder.ins().iconst(cranelift_codegen::ir::types::I64, 0));
    }
    Err(format!("Cranelift missing live block-edge value {id:?}"))
}

/// Find fixed-size sequence cells that are locally owned and consumed by one
/// `SequenceReplace`. Those updates may reuse the source cell because no
/// other instruction, terminator, or edge can observe the prior value.
fn scalar_sequence_replace_reuse_sources(function: &ScalarFunction) -> BTreeSet<SemanticId> {
    let block_indices: BTreeMap<SemanticId, usize> = function
        .blocks
        .iter()
        .enumerate()
        .map(|(index, block)| (block.id.clone(), index))
        .collect();
    if block_indices.len() != function.blocks.len() {
        return BTreeSet::new();
    }

    let mut incoming: BTreeMap<SemanticId, Vec<SemanticId>> = BTreeMap::new();
    let mut edge_uses = BTreeSet::new();
    for block in &function.blocks {
        let mut add_edge = |target: &SemanticId, arguments: &[SemanticId]| -> bool {
            let Some(target_index) = block_indices.get(target).copied() else {
                return false;
            };
            let parameters = &function.blocks[target_index].params;
            if parameters.len() != arguments.len() {
                return false;
            }
            for (parameter, argument) in parameters.iter().zip(arguments) {
                incoming
                    .entry(parameter.id.clone())
                    .or_default()
                    .push(argument.clone());
                edge_uses.insert(argument.clone());
            }
            true
        };
        let valid = match &block.term {
            ScalarTerm::Return { .. } | ScalarTerm::Fail => true,
            ScalarTerm::Jump { target, args } => add_edge(target, args),
            ScalarTerm::Branch {
                then_target,
                then_args,
                else_target,
                else_args,
                ..
            } => add_edge(then_target, then_args) && add_edge(else_target, else_args),
        };
        if !valid {
            return BTreeSet::new();
        }
    }

    // A candidate's dependencies are the source cell for SequenceReplace,
    // or all incoming values for a block parameter. CellAlloc is an owned
    // root. Requiring every path to remain inside this graph excludes
    // function inputs and call results, while the reachability check below
    // rejects closed cycles with no local allocation origin.
    let mut dependencies: BTreeMap<SemanticId, Vec<SemanticId>> = BTreeMap::new();
    let mut sizes: BTreeMap<SemanticId, Option<u64>> = BTreeMap::new();
    for (block_index, block) in function.blocks.iter().enumerate() {
        if block_index != 0 {
            for parameter in &block.params {
                if parameter.ty == ScalarTy::Cell {
                    dependencies.insert(
                        parameter.id.clone(),
                        incoming.get(&parameter.id).cloned().unwrap_or_default(),
                    );
                    sizes.insert(parameter.id.clone(), None);
                }
            }
        }
        for inst in flatten_scalar(&block.insts) {
            match inst {
                ScalarInst::CellAlloc { dest, bytes } if dest.ty == ScalarTy::Cell => {
                    dependencies.insert(dest.id.clone(), Vec::new());
                    sizes.insert(dest.id.clone(), Some(*bytes));
                }
                ScalarInst::SequenceReplace {
                    dest,
                    source,
                    length,
                    ..
                } if dest.ty == ScalarTy::Cell => {
                    dependencies.insert(dest.id.clone(), vec![source.clone()]);
                    sizes.insert(dest.id.clone(), Some(u64::from(*length) * 8));
                }
                _ => {}
            }
        }
    }

    let candidates: BTreeSet<SemanticId> = dependencies.keys().cloned().collect();
    let mut owned = candidates.clone();
    loop {
        let next: BTreeSet<SemanticId> = owned
            .iter()
            .filter(|id| {
                dependencies
                    .get(*id)
                    .is_some_and(|sources| sources.iter().all(|source| candidates.contains(source)))
            })
            .cloned()
            .collect();
        if next == owned {
            break;
        }
        owned = next;
    }

    let allocation_roots: BTreeSet<SemanticId> = function
        .blocks
        .iter()
        .flat_map(|block| flatten_scalar(&block.insts))
        .filter_map(|inst| match inst {
            ScalarInst::CellAlloc { dest, .. } if dest.ty == ScalarTy::Cell => {
                Some(dest.id.clone())
            }
            _ => None,
        })
        .collect();
    let mut reaches_allocation: BTreeSet<SemanticId> = owned
        .iter()
        .filter(|id| allocation_roots.contains(*id))
        .cloned()
        .collect();
    loop {
        let mut changed = false;
        for id in &owned {
            if !reaches_allocation.contains(id)
                && dependencies.get(id).is_some_and(|sources| {
                    sources
                        .iter()
                        .any(|source| reaches_allocation.contains(source))
                })
            {
                reaches_allocation.insert(id.clone());
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    owned.retain(|id| reaches_allocation.contains(id));

    loop {
        let mut changed = false;
        for id in &owned {
            if sizes.get(id).is_some_and(Option::is_some) {
                continue;
            }
            let Some(sources) = dependencies.get(id) else {
                continue;
            };
            let source_sizes: Option<Vec<u64>> = sources
                .iter()
                .map(|source| sizes.get(source).copied().flatten())
                .collect();
            if let Some(source_sizes) = source_sizes {
                if let Some(first) = source_sizes.first().copied() {
                    if source_sizes.iter().all(|size| *size == first) {
                        sizes.insert(id.clone(), Some(first));
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }

    let mut users: BTreeMap<SemanticId, Vec<(usize, usize)>> = BTreeMap::new();
    let mut replace_sources = BTreeMap::new();
    for (block_index, block) in function.blocks.iter().enumerate() {
        for (inst_index, inst) in flatten_scalar(&block.insts).into_iter().enumerate() {
            let mut uses = BTreeSet::new();
            scalar_inst_uses(inst, &mut uses);
            for id in uses {
                users.entry(id).or_default().push((block_index, inst_index));
            }
            if let ScalarInst::SequenceReplace {
                source,
                index,
                element,
                length,
                ..
            } = inst
            {
                replace_sources.insert(
                    (block_index, inst_index),
                    (
                        source.clone(),
                        index.clone(),
                        element.clone(),
                        u64::from(*length) * 8,
                    ),
                );
            }
        }
    }

    let mut terminator_uses = BTreeSet::new();
    for block in &function.blocks {
        match &block.term {
            ScalarTerm::Return { value } => {
                terminator_uses.insert(value.clone());
            }
            ScalarTerm::Branch { cond, .. } => {
                terminator_uses.insert(cond.clone());
            }
            ScalarTerm::Jump { .. } | ScalarTerm::Fail => {}
        }
    }

    replace_sources
        .into_iter()
        .filter_map(|(site, (source, index, element, required_bytes))| {
            let only_use = users
                .get(&source)
                .is_some_and(|sites| sites.as_slice() == [site]);
            let owned_and_sized = owned.contains(&source)
                && sizes.get(&source).copied().flatten() == Some(required_bytes);
            (only_use
                && owned_and_sized
                && source != index
                && source != element
                && !edge_uses.contains(&source)
                && !terminator_uses.contains(&source))
            .then_some(source)
        })
        .collect()
}

/// Build Cranelift loop plans from scalar CFG block identities and the
/// language-owned SSA parameter types. Unknown/recursive carried cell
/// layouts, malformed CFG edges, non-natural loops, and oversized copy
/// sets retain the historical bump-only behavior.
fn cranelift_loop_region_plans(
    program: &Program,
    ssa: &SsaModule,
    names: &[String],
    scalar: &ScalarModule,
) -> BTreeMap<String, CraneliftLoopRegionPlan> {
    let source_functions: BTreeMap<String, &mncs_model::SsaFunction> = ssa
        .functions
        .iter()
        .enumerate()
        .filter_map(|(index, function)| {
            let name = names.get(index)?;
            Some((crate::support::c_symbol(name), function))
        })
        .collect();
    let mut plans = BTreeMap::new();
    for function in &scalar.functions {
        let Some(source) = source_functions.get(&function.export_name) else {
            continue;
        };
        let cell_shapes: BTreeMap<SemanticId, crate::lower::CopyShape> = source
            .blocks
            .iter()
            .flat_map(|block| block.parameters.iter())
            .filter_map(|parameter| {
                crate::lower::cell_copy_shape_for_ty(program, &parameter.ty)
                    .map(|shape| (parameter.identity.clone(), shape))
            })
            .collect();
        let plan = plan_scalar_loop_regions(function, &cell_shapes);
        if !plan.headers.is_empty() {
            plans.insert(function.export_name.clone(), plan);
        }
    }
    plans
}

fn plan_scalar_loop_regions(
    function: &ScalarFunction,
    cell_shapes: &BTreeMap<SemanticId, crate::lower::CopyShape>,
) -> CraneliftLoopRegionPlan {
    let reusable_sequence_sources = scalar_sequence_replace_reuse_sources(function);
    plan_scalar_loop_regions_with_reuse(function, cell_shapes, &reusable_sequence_sources)
}

fn plan_scalar_loop_regions_with_reuse(
    function: &ScalarFunction,
    cell_shapes: &BTreeMap<SemanticId, crate::lower::CopyShape>,
    reusable_sequence_sources: &BTreeSet<SemanticId>,
) -> CraneliftLoopRegionPlan {
    let mut plan = CraneliftLoopRegionPlan::default();
    let block_count = function.blocks.len();
    // Block zero is also the machine entry block, which carries the native
    // function ABI parameters and the depth prologue. Leave any backedge to
    // it on the status-quo path instead of inserting a loop trampoline at
    // that ABI boundary.
    if block_count < 2 {
        return plan;
    }
    let mut indices = BTreeMap::new();
    for (index, block) in function.blocks.iter().enumerate() {
        if indices.insert(block.id.clone(), index).is_some() {
            return plan;
        }
    }

    let mut successors: Vec<Vec<(usize, Vec<SemanticId>)>> = vec![Vec::new(); block_count];
    for (index, block) in function.blocks.iter().enumerate() {
        let mut add_edge = |target: &SemanticId, arguments: &[SemanticId]| -> bool {
            let Some(target_index) = indices.get(target).copied() else {
                return false;
            };
            if arguments.len() != function.blocks[target_index].params.len() {
                return false;
            }
            successors[index].push((target_index, arguments.to_vec()));
            true
        };
        let valid = match &block.term {
            ScalarTerm::Return { .. } | ScalarTerm::Fail => true,
            ScalarTerm::Jump { target, args } => add_edge(target, args),
            ScalarTerm::Branch {
                then_target,
                then_args,
                else_target,
                else_args,
                ..
            } => add_edge(then_target, then_args) && add_edge(else_target, else_args),
        };
        if !valid {
            return CraneliftLoopRegionPlan::default();
        }
    }

    // Values may be used directly in a dominated block without being copied
    // through a block parameter. Keep those loop-carried cells across rewinds
    // while still dropping parameters unused by the function.
    let Some(function_live_values) = scalar_function_live_values(function) else {
        return CraneliftLoopRegionPlan::default();
    };

    let mut predecessors: Vec<Vec<usize>> = vec![Vec::new(); block_count];
    let mut latches: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (source, edges) in successors.iter().enumerate() {
        for (target, _) in edges {
            predecessors[*target].push(source);
            if *target <= source && *target != 0 {
                latches.entry(*target).or_default().push(source);
            }
        }
    }

    let mut dominators: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); block_count];
    dominators[0].insert(0);
    for dominator in dominators.iter_mut().skip(1) {
        *dominator = (0..block_count).collect();
    }
    loop {
        let snapshot = dominators.clone();
        let mut changed = false;
        for index in 1..block_count {
            let mut intersection: Option<BTreeSet<usize>> = None;
            for predecessor in &predecessors[index] {
                intersection = Some(match intersection {
                    None => snapshot[*predecessor].clone(),
                    Some(current) => current
                        .intersection(&snapshot[*predecessor])
                        .copied()
                        .collect(),
                });
            }
            let mut next = intersection.unwrap_or_default();
            next.insert(index);
            if next != dominators[index] {
                dominators[index] = next;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let mut bodies: BTreeMap<usize, Vec<bool>> = BTreeMap::new();
    let mut function_copy_words = 0u32;
    for (header, header_latches) in &latches {
        if header_latches
            .iter()
            .any(|latch| !dominators[*latch].contains(header))
        {
            continue;
        }
        let mut body = vec![false; block_count];
        body[*header] = true;
        let mut stack = header_latches.clone();
        while let Some(node) = stack.pop() {
            if body[node] {
                continue;
            }
            body[node] = true;
            stack.extend(predecessors[node].iter().copied());
        }
        let single_entry = body.iter().enumerate().all(|(node, inside)| {
            !*inside
                || node == *header
                || predecessors[node]
                    .iter()
                    .all(|predecessor| body[*predecessor])
        });
        if !single_entry {
            continue;
        }

        // Rewinding only matters when this loop can allocate a canonical
        // cell. Avoid emitting activation checks and edge trampolines for
        // scalar-only loops.
        let allocates_cells = body.iter().enumerate().any(|(index, inside)| {
            *inside
                && flatten_scalar(&function.blocks[index].insts)
                    .into_iter()
                    .any(|inst| scalar_inst_allocates_cell(inst, reusable_sequence_sources))
        });
        if !allocates_cells {
            continue;
        }

        // A cell-valued header parameter that is never read on any path
        // through the CFG does not need to survive a rewind. Copying it
        // would materialize an unreachable graph on every iteration.
        let mut copies = Vec::new();
        let mut invalid_shape = false;
        for (parameter_index, parameter) in function.blocks[*header].params.iter().enumerate() {
            if !parameter.ty.is_cell() || !function_live_values.contains(&parameter.id) {
                continue;
            }
            let Some(shape) = cell_shapes.get(&parameter.id) else {
                invalid_shape = true;
                break;
            };
            copies.push((parameter_index, shape.clone()));
        }
        if invalid_shape {
            continue;
        }
        let words = copies
            .iter()
            .map(|(_, shape)| crate::lower::flatten_words(shape))
            .fold(0u32, u32::saturating_add);
        if words > CRANELIFT_LOOP_COPY_WORD_CAP
            || function_copy_words.saturating_add(words) > CRANELIFT_LOOP_FUNCTION_COPY_WORD_CAP
        {
            continue;
        }
        function_copy_words = function_copy_words.saturating_add(words);
        plan.scratch_words = plan.scratch_words.max(words);
        plan.headers
            .insert(*header, CraneliftLoopHeaderPlan { copies });
        bodies.insert(*header, body);
    }

    for (source, edges) in successors.iter().enumerate() {
        for (edge_index, (target, _)) in edges.iter().enumerate() {
            let backedge_header =
                (*target <= source && plan.headers.contains_key(target)).then_some(*target);
            let mut exited_headers: Vec<usize> = bodies
                .iter()
                .filter_map(|(header, body)| (body[source] && !body[*target]).then_some(*header))
                .collect();
            exited_headers.sort_unstable_by(|left, right| right.cmp(left));
            if backedge_header.is_some() || !exited_headers.is_empty() {
                plan.edges.insert(
                    (source, edge_index),
                    CraneliftLoopEdgePlan {
                        target: *target,
                        backedge_header,
                        exited_headers,
                    },
                );
            }
        }
    }
    plan
}

fn scalar_inst_allocates_cell(
    inst: &ScalarInst,
    reusable_sequence_sources: &BTreeSet<SemanticId>,
) -> bool {
    match inst {
        ScalarInst::CellAlloc { .. } | ScalarInst::SequenceCopy { .. } => true,
        ScalarInst::SequenceReplace { source, .. } => !reusable_sequence_sources.contains(source),
        ScalarInst::Call { dest, .. } => dest.ty == ScalarTy::Cell,
        _ => false,
    }
}

fn scalar_inst_uses(inst: &ScalarInst, uses: &mut BTreeSet<SemanticId>) {
    let mut add = |value: &SemanticId| {
        uses.insert(value.clone());
    };
    match inst {
        ScalarInst::Const { .. }
        | ScalarInst::FloatConst { .. }
        | ScalarInst::FiniteConstruct { .. }
        | ScalarInst::CellAlloc { .. } => {}
        ScalarInst::Integer { lhs, rhs, .. }
        | ScalarInst::Compare { lhs, rhs, .. }
        | ScalarInst::Float { lhs, rhs, .. }
        | ScalarInst::FloatCompare { lhs, rhs, .. }
        | ScalarInst::Boolean { lhs, rhs, .. }
        | ScalarInst::BooleanCompare { lhs, rhs, .. }
        | ScalarInst::ByteBitwise { lhs, rhs, .. }
        | ScalarInst::ByteShift { lhs, rhs, .. } => {
            add(lhs);
            add(rhs);
        }
        ScalarInst::FloatIntrinsic { src, .. }
        | ScalarInst::BooleanNot { src, .. }
        | ScalarInst::Convert { src, .. }
        | ScalarInst::FiniteIsVariant { src, .. }
        | ScalarInst::CellLoad { cell: src, .. }
        | ScalarInst::ViewNarrow { source: src, .. }
        | ScalarInst::SequenceLength { seq: src, .. } => add(src),
        ScalarInst::CellStoreDiscriminant { cell, .. } => add(cell),
        ScalarInst::CellStore { cell, value, .. } => {
            add(cell);
            add(value);
        }
        ScalarInst::SequenceProject { seq, index, .. }
        | ScalarInst::BoundCheck { seq, index, .. } => {
            add(seq);
            add(index);
        }
        ScalarInst::ViewConstruct {
            source, start, end, ..
        } => {
            add(source);
            add(start);
            add(end);
        }
        ScalarInst::Select {
            condition,
            when_true,
            when_false,
            ..
        } => {
            add(condition);
            add(when_true);
            add(when_false);
        }
        ScalarInst::SequenceReplace {
            source,
            index,
            element,
            ..
        } => {
            add(source);
            add(index);
            add(element);
        }
        ScalarInst::SequenceCopy {
            destination,
            dst_at,
            source,
            src_at,
            len,
            ..
        } => {
            add(destination);
            add(dst_at);
            add(source);
            add(src_at);
            add(len);
        }
        ScalarInst::Sequence(nested) => {
            for inst in flatten_scalar(nested) {
                scalar_inst_uses(inst, uses);
            }
        }
        ScalarInst::Call { args, .. } => uses.extend(args.iter().cloned()),
    }
}

/// Build every scalar function into any Cranelift module realization.
fn declare_and_build<M>(
    module: &mut M,
    scalar: &ScalarModule,
    call_copy_shapes: &BTreeMap<String, crate::lower::CopyShape>,
    loop_region_plans: &BTreeMap<String, CraneliftLoopRegionPlan>,
    reclaim_call_regions: bool,
    reuse_owned_sequence_replacements: bool,
    profile_allocation_sites: bool,
    call_graph_shapes: &BTreeMap<String, u32>,
) -> Result<std::collections::BTreeMap<String, cranelift_module::FuncId>, String>
where
    M: cranelift_module::Module,
{
    use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
    use cranelift_codegen::ir::immediates::Ieee64;
    use cranelift_codegen::ir::{AbiParam, BlockArg, InstBuilder, MemFlagsData, Value, types};
    use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
    use cranelift_module::{FuncId, Linkage, Module};
    use mncs_model::SemanticId;
    use std::collections::BTreeMap;

    let use_regions = reclaim_call_regions && module_uses_cells(scalar);
    let allocation_telemetry = std::env::var_os("MNCS_CRANELIFT_ARENA_TELEMETRY").is_some();
    let mut allocation_profiles: Vec<(String, u64, u64, u64, u64, u64)> = Vec::new();
    let mut replace_sites = 0u64;
    let mut reusable_replace_sites = 0u64;
    let mut replace_bytes = 0u64;
    let mut reusable_replace_bytes = 0u64;
    let mut cell_alloc_sites = 0u64;
    let mut cell_alloc_bytes = 0u64;
    let mut sequence_copy_sites = 0u64;
    let mut sequence_copy_bytes = 0u64;
    let mut live_opaque_cell_calls = 0u64;
    let mut live_view_calls = 0u64;
    let mut planned_loop_headers = 0u64;
    let mut declared: BTreeMap<String, FuncId> = BTreeMap::new();
    for function in &scalar.functions {
        let mut sig = module.make_signature();
        for _ in 0..function.params.len() {
            sig.params.push(AbiParam::new(types::I64));
        }
        sig.params.push(AbiParam::new(types::I64));
        sig.params.push(AbiParam::new(types::I64));
        // RFC 0047 §5: trailing call-depth fuel actually consumed by the
        // machine prologue below.
        sig.params.push(AbiParam::new(types::I64));
        let id = module
            .declare_function(&function.export_name, Linkage::Export, &sig)
            .map_err(|error| error.to_string())?;
        declared.insert(function.export_name.clone(), id);
    }
    for function in &scalar.functions {
        let mut ctx = module.make_context();
        let mut fn_ctx = FunctionBuilderContext::new();
        ctx.func.signature.params.clear();
        for _ in 0..function.params.len() {
            ctx.func.signature.params.push(AbiParam::new(types::I64));
        }
        ctx.func.signature.params.push(AbiParam::new(types::I64));
        ctx.func.signature.params.push(AbiParam::new(types::I64));
        // RFC 0047 §5: trailing call-depth fuel; mirrors the declare pass.
        ctx.func.signature.params.push(AbiParam::new(types::I64));
        {
            let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fn_ctx);
            let trusted_flags = MemFlagsData::trusted();
            let loop_plan = if use_regions {
                loop_region_plans
                    .get(&function.export_name)
                    .cloned()
                    .unwrap_or_default()
            } else {
                CraneliftLoopRegionPlan::default()
            };
            let reusable_sequence_sources = if reuse_owned_sequence_replacements {
                scalar_sequence_replace_reuse_sources(function)
            } else {
                BTreeSet::new()
            };
            let function_live_values = scalar_function_live_values(function);
            let mut allocation_site_ids = BTreeMap::new();
            let mut loop_site_ids = BTreeMap::new();
            if profile_allocation_sites {
                for (block_index, block) in function.blocks.iter().enumerate() {
                    for (inst_index, inst) in flatten_scalar(&block.insts).into_iter().enumerate() {
                        let label = match inst {
                            ScalarInst::CellAlloc { .. } => Some("CellAlloc"),
                            ScalarInst::SequenceReplace { .. } => Some("SequenceReplace"),
                            ScalarInst::SequenceCopy { .. } => Some("SequenceCopy"),
                            ScalarInst::Call { dest, callee, .. }
                                if dest.ty == ScalarTy::Cell
                                    && function_live_values
                                        .as_ref()
                                        .is_none_or(|live| live.contains(&dest.id))
                                    && (call_copy_shapes.contains_key(callee)
                                        || call_graph_shapes.contains_key(callee)) =>
                            {
                                Some("call-result-copy")
                            }
                            _ => None,
                        };
                        if let Some(label) = label {
                            let site = register_jit_arena_site(format!(
                                "{} block#{block_index}({:?}) inst#{inst_index} {label}",
                                function.export_name, block.id
                            ));
                            allocation_site_ids.insert((block_index, inst_index), site);
                        }
                    }
                }
                for (header, plan) in &loop_plan.headers {
                    if !plan.copies.is_empty() {
                        let site = register_jit_arena_site(format!(
                            "{} loop-header#{header}({:?}) carried-cell-rebuild",
                            function.export_name, function.blocks[*header].id
                        ));
                        loop_site_ids.insert(*header, site);
                    }
                }
            }
            if allocation_telemetry {
                let mut function_replace_bytes = 0u64;
                let mut function_reusable_bytes = 0u64;
                let mut function_cell_alloc_bytes = 0u64;
                let mut function_opaque_cell_calls = 0u64;
                let mut function_live_view_calls = 0u64;
                for block in &function.blocks {
                    for inst in flatten_scalar(&block.insts) {
                        match inst {
                            ScalarInst::CellAlloc { bytes, .. } => {
                                cell_alloc_sites = cell_alloc_sites.saturating_add(1);
                                cell_alloc_bytes = cell_alloc_bytes.saturating_add(*bytes);
                                function_cell_alloc_bytes =
                                    function_cell_alloc_bytes.saturating_add(*bytes);
                            }
                            ScalarInst::SequenceReplace { source, length, .. } => {
                                let bytes = u64::from(*length) * 8;
                                replace_sites = replace_sites.saturating_add(1);
                                replace_bytes = replace_bytes.saturating_add(bytes);
                                function_replace_bytes =
                                    function_replace_bytes.saturating_add(bytes);
                                if reusable_sequence_sources.contains(source) {
                                    reusable_replace_sites =
                                        reusable_replace_sites.saturating_add(1);
                                    reusable_replace_bytes =
                                        reusable_replace_bytes.saturating_add(bytes);
                                    function_reusable_bytes =
                                        function_reusable_bytes.saturating_add(bytes);
                                }
                            }
                            ScalarInst::SequenceCopy { dst_length, .. } => {
                                let bytes = u64::from(*dst_length) * 8;
                                sequence_copy_sites = sequence_copy_sites.saturating_add(1);
                                sequence_copy_bytes = sequence_copy_bytes.saturating_add(bytes);
                            }
                            ScalarInst::Call { dest, callee, .. } => {
                                let live = function_live_values
                                    .as_ref()
                                    .map_or(true, |values| values.contains(&dest.id));
                                match dest.ty {
                                    ScalarTy::Cell
                                        if live
                                            && !call_copy_shapes.contains_key(callee)
                                            && !call_graph_shapes.contains_key(callee) =>
                                    {
                                        live_opaque_cell_calls =
                                            live_opaque_cell_calls.saturating_add(1);
                                        function_opaque_cell_calls =
                                            function_opaque_cell_calls.saturating_add(1);
                                    }
                                    ScalarTy::View if live => {
                                        live_view_calls = live_view_calls.saturating_add(1);
                                        function_live_view_calls =
                                            function_live_view_calls.saturating_add(1);
                                    }
                                    _ => {}
                                }
                            }
                            _ => {}
                        }
                    }
                }
                planned_loop_headers =
                    planned_loop_headers.saturating_add(loop_plan.headers.len() as u64);
                if function_replace_bytes > 0
                    || function_cell_alloc_bytes > 0
                    || function_opaque_cell_calls > 0
                    || function_live_view_calls > 0
                {
                    allocation_profiles.push((
                        function.export_name.clone(),
                        function_replace_bytes.saturating_sub(function_reusable_bytes),
                        function_reusable_bytes,
                        function_cell_alloc_bytes,
                        function_opaque_cell_calls,
                        function_live_view_calls,
                    ));
                }
            }
            let call_copy_words = if use_regions {
                let mut max_words: Option<u32> = None;
                for block in &function.blocks {
                    for inst in flatten_scalar(&block.insts) {
                        if let ScalarInst::Call { dest, callee, .. } = inst {
                            let result_live = function_live_values
                                .as_ref()
                                .map_or(true, |live| live.contains(&dest.id));
                            if dest.ty == ScalarTy::Cell && result_live {
                                if let Some(shape) = call_copy_shapes.get(callee) {
                                    let words = crate::lower::flatten_words(shape);
                                    max_words = Some(max_words.map_or(words, |max| max.max(words)));
                                }
                            }
                        }
                    }
                }
                max_words
            } else {
                None
            };
            let region_copy_words = call_copy_words
                .into_iter()
                .chain((loop_plan.scratch_words > 0).then_some(loop_plan.scratch_words))
                .max();
            let call_copy_scratch = region_copy_words.map(|words| {
                builder.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
                    cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
                    words.max(1).saturating_mul(8),
                    0,
                ))
            });
            let mut loop_slots = BTreeMap::new();
            for header in loop_plan.headers.keys() {
                let mark =
                    builder.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
                        cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
                        8,
                        0,
                    ));
                let active =
                    builder.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
                        cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
                        8,
                        0,
                    ));
                loop_slots.insert(*header, (mark, active));
            }
            let mut blocks = BTreeMap::new();
            let mut values: BTreeMap<SemanticId, Value> = BTreeMap::new();
            // Value types for boxed-variant decisions during building.
            let mut value_types: BTreeMap<SemanticId, crate::scalar::ScalarTy> = BTreeMap::new();
            {
                fn record_type(
                    value: &crate::scalar::ScalarValue,
                    map: &mut BTreeMap<SemanticId, crate::scalar::ScalarTy>,
                ) {
                    map.insert(value.id.clone(), value.ty);
                }
                for param in &function.params {
                    record_type(param, &mut value_types);
                }
                for block in &function.blocks {
                    for param in &block.params {
                        record_type(param, &mut value_types);
                    }
                    for inst in flatten_scalar(&block.insts) {
                        if let Some(dest) = scalar_dest(inst) {
                            record_type(dest, &mut value_types);
                        }
                    }
                }
            }
            let value_is_cell = |id: &SemanticId| {
                value_types
                    .get(id)
                    .copied()
                    .unwrap_or(crate::scalar::ScalarTy::Finite)
                    .is_cell()
            };
            for block in &function.blocks {
                blocks.insert(block.id.clone(), builder.create_block());
            }
            let fail = builder.create_block();
            // Reserved reinterpret slot for the float bit-carries.
            let f64slot =
                builder.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
                    cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
                    8,
                    0,
                ));
            let entry = *blocks
                .get(&function.blocks[0].id)
                .ok_or_else(|| "Cranelift function has no blocks".to_owned())?;
            builder.append_block_params_for_function_params(entry);
            builder.switch_to_block(entry);
            let fn_params = builder.block_params(entry).to_vec();
            for (index, param) in function.params.iter().enumerate() {
                values.insert(param.id.clone(), fn_params[index]);
            }
            let status_ptr = fn_params[function.params.len()];
            let value_ptr = fn_params[function.params.len() + 1];
            let depth = fn_params[function.params.len() + 2];
            // RFC 0047 §5: static call-depth fuel. The host trampoline seeds
            // depth 0 and every same-module call passes depth + 1, so
            // unbounded self-recursion fails closed instead of overflowing
            // the native stack. The check sits in the entry block ahead of
            // the body, so a depth over MODEL_MAX_CALL_DEPTH never executes
            // user code. Exhaustion reports the dedicated status code 3
            // (BudgetExhausted, matching the reference interpreters), never
            // the generic failure code 1: the dedicated `exhausted` block
            // keeps fuel accounting observably distinct from user failure.
            let depth_limit = builder
                .ins()
                .iconst(types::I64, MODEL_MAX_CALL_DEPTH as i64);
            let over_depth = builder
                .ins()
                .icmp(IntCC::UnsignedGreaterThan, depth, depth_limit);
            let depth_ok = builder.create_block();
            let exhausted = builder.create_block();
            builder.ins().brif(
                over_depth,
                exhausted,
                &[] as &[BlockArg],
                depth_ok,
                &[] as &[BlockArg],
            );
            builder.switch_to_block(depth_ok);
            builder.seal_block(depth_ok);
            builder.switch_to_block(exhausted);
            builder.seal_block(exhausted);
            let exhausted_status = builder.ins().iconst(types::I32, 3);
            let exhausted_value = builder.ins().iconst(types::I64, 0);
            builder
                .ins()
                .store(trusted_flags, exhausted_status, status_ptr, 0);
            builder
                .ins()
                .store(trusted_flags, exhausted_value, value_ptr, 0);
            builder.ins().return_(&[]);
            // The body loop below emits scalar block 0 into the current
            // block (the historical layout puts the prologue alone in the
            // entry block and the first body in `depth_ok`); restore that
            // position. `entry` itself is filled by the depth brif.
            builder.switch_to_block(depth_ok);
            for block in function.blocks.iter().skip(1) {
                let clif_block = blocks[&block.id];
                for param in &block.params {
                    let value = builder.append_block_param(clif_block, types::I64);
                    values.insert(param.id.clone(), value);
                }
            }
            let mut edge_blocks = BTreeMap::new();
            for (edge_key, edge_plan) in &loop_plan.edges {
                let edge_block = builder.create_block();
                for _ in &function.blocks[edge_plan.target].params {
                    builder.append_block_param(edge_block, types::I64);
                }
                edge_blocks.insert(*edge_key, edge_block);
            }
            let inactive = builder.ins().iconst(types::I64, 0);
            for (_, active) in loop_slots.values() {
                builder.ins().stack_store(types::I64, inactive, *active, 0);
            }
            for (block_index, block) in function.blocks.iter().enumerate() {
                let clif_block = blocks[&block.id];
                if block_index != 0 {
                    builder.switch_to_block(clif_block);
                }
                if let Some((mark_slot, active_slot)) = loop_slots.get(&block_index) {
                    let active = builder
                        .ins()
                        .stack_load(types::I64, types::I64, *active_slot, 0);
                    let is_active = builder.ins().icmp_imm_s(IntCC::NotEqual, active, 0);
                    let capture = builder.create_block();
                    let ready = builder.create_block();
                    builder.ins().brif(
                        is_active,
                        ready,
                        &[] as &[BlockArg],
                        capture,
                        &[] as &[BlockArg],
                    );
                    builder.switch_to_block(capture);
                    let cursor = cell_libcall(module, builder.func, "mncs_cell_cursor");
                    let mark_call = builder.ins().call(cursor, &[]);
                    let mark = builder.inst_results(mark_call)[0];
                    builder.ins().stack_store(types::I64, mark, *mark_slot, 0);
                    let active = builder.ins().iconst(types::I64, 1);
                    builder
                        .ins()
                        .stack_store(types::I64, active, *active_slot, 0);
                    builder.ins().jump(ready, &[]);
                    builder.switch_to_block(ready);
                    builder.seal_block(capture);
                    builder.seal_block(ready);
                }
                for (inst_index, inst) in flatten_scalar(&block.insts).into_iter().enumerate() {
                    let allocation_site =
                        allocation_site_ids.get(&(block_index, inst_index)).copied();
                    match inst {
                        ScalarInst::Const { dest, value } => {
                            let produced = builder
                                .ins()
                                .iconst(types::I64, clif_constant(*value, dest.ty));
                            values.insert(dest.id.clone(), produced);
                        }
                        ScalarInst::Boolean {
                            dest,
                            operator,
                            lhs,
                            rhs,
                        } => {
                            let left = values[lhs];
                            let right = values[rhs];
                            let produced = match operator.as_str() {
                                "and" => builder.ins().band(left, right),
                                _ => builder.ins().bor(left, right),
                            };
                            values.insert(dest.id.clone(), produced);
                        }
                        ScalarInst::BooleanCompare {
                            dest,
                            predicate,
                            lhs,
                            rhs,
                        } => {
                            // Normalized 0/1 I64 cells: `icmp` plus `uextend`
                            // exactly like `Compare`.
                            let cc = match predicate.as_str() {
                                "eq" => IntCC::Equal,
                                "ne" => IntCC::NotEqual,
                                _ => IntCC::Equal,
                            };
                            let flag = builder.ins().icmp(cc, values[lhs], values[rhs]);
                            let produced = builder.ins().uextend(types::I64, flag);
                            values.insert(dest.id.clone(), produced);
                        }
                        ScalarInst::BooleanNot { dest, src } => {
                            // Normalized 0/1 I64 cell: equality-against-zero
                            // via proven `icmp_imm_s`/`uextend` primitives.
                            let flag = builder.ins().icmp_imm_s(IntCC::Equal, values[src], 0);
                            let produced = builder.ins().uextend(types::I64, flag);
                            values.insert(dest.id.clone(), produced);
                        }
                        ScalarInst::FloatConst { dest, bits } => {
                            let produced = builder.ins().iconst(types::I64, *bits as i64);
                            values.insert(dest.id.clone(), produced);
                        }
                        ScalarInst::Float {
                            dest,
                            operator,
                            lhs,
                            rhs,
                        } => {
                            // Uniform i64 cells bitcast at use; operands and
                            // result guard finite into the shared `fail`
                            // block, like the division guards.
                            let left = jit_bits_to_f64(&mut builder, f64slot, values[lhs]);
                            let right = jit_bits_to_f64(&mut builder, f64slot, values[rhs]);
                            let zero = builder.ins().f64const(Ieee64::with_bits(0));
                            for value in [left, right] {
                                let diff = builder.ins().fsub(value, value);
                                let bad = builder.ins().fcmp(FloatCC::NotEqual, diff, zero);
                                let cont = builder.create_block();
                                builder.ins().brif(
                                    bad,
                                    fail,
                                    &[] as &[BlockArg],
                                    cont,
                                    &[] as &[BlockArg],
                                );
                                builder.switch_to_block(cont);
                                builder.seal_block(cont);
                            }
                            let computed = match operator.as_str() {
                                "add" => builder.ins().fadd(left, right),
                                "sub" => builder.ins().fsub(left, right),
                                "mul" => builder.ins().fmul(left, right),
                                "div" => builder.ins().fdiv(left, right),
                                // Unreachable: scalar lowering rejects
                                // unknown float operators first.
                                _ => builder.ins().fadd(left, right),
                            };
                            let diff = builder.ins().fsub(computed, computed);
                            let bad = builder.ins().fcmp(FloatCC::NotEqual, diff, zero);
                            let cont = builder.create_block();
                            builder.ins().brif(
                                bad,
                                fail,
                                &[] as &[BlockArg],
                                cont,
                                &[] as &[BlockArg],
                            );
                            builder.switch_to_block(cont);
                            builder.seal_block(cont);
                            let produced = jit_f64_to_bits(&mut builder, f64slot, computed);
                            values.insert(dest.id.clone(), produced);
                        }
                        ScalarInst::FloatIntrinsic {
                            dest,
                            function,
                            src,
                        } => {
                            // Uniform i64 cells bitcast at use; the operand
                            // and result guard finite into the shared `fail`
                            // block. The call reaches same-process libm
                            // through the declared import (JIT shims; AOT
                            // resolves `sin`/`cos` from libm at link time).
                            // `neg` is an inline `fneg`: no import, and no
                            // result guard since negating a finite input
                            // is finite.
                            if !matches!(function.as_str(), "sin" | "cos" | "neg") {
                                let always = builder.ins().iconst(types::I8, 1);
                                let dead = builder.create_block();
                                builder.ins().brif(
                                    always,
                                    fail,
                                    &[] as &[BlockArg],
                                    dead,
                                    &[] as &[BlockArg],
                                );
                                builder.switch_to_block(dead);
                                builder.seal_block(dead);
                            }
                            let input = jit_bits_to_f64(&mut builder, f64slot, values[src]);
                            let zero = builder.ins().f64const(Ieee64::with_bits(0));
                            let diff = builder.ins().fsub(input, input);
                            let bad = builder.ins().fcmp(FloatCC::NotEqual, diff, zero);
                            let cont = builder.create_block();
                            builder.ins().brif(
                                bad,
                                fail,
                                &[] as &[BlockArg],
                                cont,
                                &[] as &[BlockArg],
                            );
                            builder.switch_to_block(cont);
                            builder.seal_block(cont);
                            let computed = if function == "neg" {
                                builder.ins().fneg(input)
                            } else {
                                let callee = trig_libcall(module, builder.func, function.as_str());
                                let call = builder.ins().call(callee, &[input]);
                                builder.inst_results(call)[0]
                            };
                            // No result guard for `neg`: exact on finite
                            // inputs, and the input guard above already
                            // established finiteness.
                            if function != "neg" {
                                let diff = builder.ins().fsub(computed, computed);
                                let bad = builder.ins().fcmp(FloatCC::NotEqual, diff, zero);
                                let cont = builder.create_block();
                                builder.ins().brif(
                                    bad,
                                    fail,
                                    &[] as &[BlockArg],
                                    cont,
                                    &[] as &[BlockArg],
                                );
                                builder.switch_to_block(cont);
                                builder.seal_block(cont);
                            }
                            let produced = jit_f64_to_bits(&mut builder, f64slot, computed);
                            values.insert(dest.id.clone(), produced);
                        }
                        ScalarInst::FloatCompare {
                            dest,
                            predicate,
                            lhs,
                            rhs,
                        } => {
                            let left = jit_bits_to_f64(&mut builder, f64slot, values[lhs]);
                            let right = jit_bits_to_f64(&mut builder, f64slot, values[rhs]);
                            let zero = builder.ins().f64const(Ieee64::with_bits(0));
                            for value in [left, right] {
                                let diff = builder.ins().fsub(value, value);
                                let bad = builder.ins().fcmp(FloatCC::NotEqual, diff, zero);
                                let cont = builder.create_block();
                                builder.ins().brif(
                                    bad,
                                    fail,
                                    &[] as &[BlockArg],
                                    cont,
                                    &[] as &[BlockArg],
                                );
                                builder.switch_to_block(cont);
                                builder.seal_block(cont);
                            }
                            // Operands are guarded finite, so the ordered
                            // codes never observe NaN.
                            let cc = match predicate.as_str() {
                                "eq" => FloatCC::Equal,
                                "ne" => FloatCC::NotEqual,
                                "lt" => FloatCC::LessThan,
                                "le" => FloatCC::LessThanOrEqual,
                                "gt" => FloatCC::GreaterThan,
                                _ => FloatCC::GreaterThanOrEqual,
                            };
                            let flag = builder.ins().fcmp(cc, left, right);
                            let produced = builder.ins().uextend(types::I64, flag);
                            values.insert(dest.id.clone(), produced);
                        }
                        ScalarInst::Integer {
                            dest,
                            operator,
                            intent,
                            lhs,
                            rhs,
                            promise,
                        } => {
                            let left = values[lhs];
                            let right = values[rhs];
                            if matches!(operator.as_str(), "div" | "mod") {
                                // Division never relies on native traps. A
                                // zero divisor and, for signed division,
                                // MIN / -1 branch to the structured failure
                                // block; unsigned operands use the unsigned
                                // division forms after width normalization.
                                // This keeps JIT and AOT realizations
                                // semantically identical to the reference
                                // executors instead of killing the host
                                // process on a hardware trap.
                                let integer_ty = match dest.ty {
                                    ScalarTy::Int(integer) => integer,
                                    _ => mncs_model::IntegerType {
                                        bits: 32,
                                        signed: true,
                                    },
                                };
                                let (left_n, right_n) = normalize_width(
                                    &mut builder,
                                    left,
                                    right,
                                    integer_ty.bits,
                                    integer_ty.signed,
                                );
                                let zero = builder.ins().iconst(types::I64, 0);
                                let dz = builder.ins().icmp(IntCC::Equal, right_n, zero);
                                let cont = builder.create_block();
                                builder.ins().brif(
                                    dz,
                                    fail,
                                    &[] as &[BlockArg],
                                    cont,
                                    &[] as &[BlockArg],
                                );
                                builder.switch_to_block(cont);
                                builder.seal_block(cont);
                                if operator == "div" && integer_ty.signed {
                                    let minus_one = builder.ins().iconst(types::I64, -1);
                                    let min = if integer_ty.bits >= 64 {
                                        i64::MIN
                                    } else {
                                        -(1_i64 << (integer_ty.bits - 1))
                                    };
                                    let min = builder.ins().iconst(types::I64, min);
                                    let m1 = builder.ins().icmp(IntCC::Equal, right_n, minus_one);
                                    let mn = builder.ins().icmp(IntCC::Equal, left_n, min);
                                    let ov = builder.ins().band(m1, mn);
                                    let cont = builder.create_block();
                                    builder.ins().brif(
                                        ov,
                                        fail,
                                        &[] as &[BlockArg],
                                        cont,
                                        &[] as &[BlockArg],
                                    );
                                    builder.switch_to_block(cont);
                                    builder.seal_block(cont);
                                }
                                let produced = match (operator.as_str(), integer_ty.signed) {
                                    ("div", false) => builder.ins().udiv(left_n, right_n),
                                    ("mod", false) => builder.ins().urem(left_n, right_n),
                                    ("mod", true) => builder.ins().srem(left_n, right_n),
                                    _ => builder.ins().sdiv(left_n, right_n),
                                };
                                values.insert(dest.id.clone(), produced);
                                continue;
                            }
                            if matches!(operator.as_str(), "and" | "or" | "xor") {
                                let produced = match operator.as_str() {
                                    "and" => builder.ins().band(left, right),
                                    "or" => builder.ins().bor(left, right),
                                    _ => builder.ins().bxor(left, right),
                                };
                                values.insert(dest.id.clone(), produced);
                                continue;
                            }
                            if matches!(operator.as_str(), "shl" | "shr") {
                                // Total shifts in the uniform i64 cell:
                                // normalize into the declared domain, apply
                                // the modulo count, renormalize the result.
                                let bits = match dest.ty {
                                    ScalarTy::Int(integer) => integer.bits,
                                    ScalarTy::Cell | ScalarTy::View | ScalarTy::Mask(_) => 64,
                                    _ => 32,
                                };
                                let signed =
                                    matches!(dest.ty, ScalarTy::Int(integer) if integer.signed);
                                let left_n = normalize_one(&mut builder, left, bits, signed);
                                let width_bits = builder.ins().iconst(types::I64, i64::from(bits));
                                let count = builder.ins().urem(right, width_bits);
                                let mut produced = if operator == "shl" {
                                    builder.ins().ishl(left_n, count)
                                } else if signed {
                                    builder.ins().sshr(left_n, count)
                                } else {
                                    builder.ins().ushr(left_n, count)
                                };
                                if operator == "shl" && bits < 64 {
                                    produced = normalize_one(&mut builder, produced, bits, signed);
                                }
                                values.insert(dest.id.clone(), produced);
                                continue;
                            }
                            let bits = match dest.ty {
                                ScalarTy::Int(integer) => integer.bits,
                                _ => 32,
                            };
                            let signed =
                                matches!(dest.ty, ScalarTy::Int(integer) if integer.signed);
                            if matches!(intent, ArithmeticIntent::Saturating) {
                                // Saturating arithmetic is total by definition:
                                // widen to i128 so the wide result can never
                                // wrap, clamp into the declared range, then
                                // narrow back. This is exact at every width.
                                let wide_ty = types::I128;
                                let (min, max) = integer_bounds(bits, signed);
                                let left_wide = if signed {
                                    builder.ins().sextend(wide_ty, left)
                                } else {
                                    builder.ins().uextend(wide_ty, left)
                                };
                                let right_wide = if signed {
                                    builder.ins().sextend(wide_ty, right)
                                } else {
                                    builder.ins().uextend(wide_ty, right)
                                };
                                let produced_wide = match operator.as_str() {
                                    "sub" => builder.ins().isub(left_wide, right_wide),
                                    "mul" => builder.ins().imul(left_wide, right_wide),
                                    _ => builder.ins().iadd(left_wide, right_wide),
                                };
                                // Every declared range fits an i64 cell, so
                                // boundaries are built there and widened.
                                let max64 = builder.ins().iconst(types::I64, max);
                                let max_v = if signed {
                                    builder.ins().sextend(wide_ty, max64)
                                } else {
                                    builder.ins().uextend(wide_ty, max64)
                                };
                                let over = builder.ins().icmp(
                                    if signed {
                                        IntCC::SignedGreaterThan
                                    } else {
                                        IntCC::UnsignedGreaterThan
                                    },
                                    produced_wide,
                                    max_v,
                                );
                                let min64 = builder.ins().iconst(types::I64, min);
                                let min_v = if signed {
                                    builder.ins().sextend(wide_ty, min64)
                                } else {
                                    builder.ins().uextend(wide_ty, min64)
                                };
                                let under = builder.ins().icmp(
                                    if signed {
                                        IntCC::SignedLessThan
                                    } else {
                                        IntCC::UnsignedLessThan
                                    },
                                    produced_wide,
                                    min_v,
                                );
                                let clamped_high = builder.ins().select(over, max_v, produced_wide);
                                let clamped = builder.ins().select(under, min_v, clamped_high);
                                let narrowed = builder.ins().ireduce(types::I64, clamped);
                                values.insert(dest.id.clone(), narrowed);
                                continue;
                            }
                            let mut produced = match operator.as_str() {
                                "sub" => builder.ins().isub(left, right),
                                "mul" => builder.ins().imul(left, right),
                                _ => builder.ins().iadd(left, right),
                            };
                            let needs_overflow_guard = matches!(
                                intent,
                                ArithmeticIntent::Checked | ArithmeticIntent::Trapping
                            ) && !promise.decision.permitted;
                            if !needs_overflow_guard && bits < 64 {
                                // Narrow wrapping results are normalized back
                                // into their declared width inside the shared
                                // i64 cell so a wrapping edge value (for
                                // example `0 -% 1` in u16) remains
                                // representable instead of surfacing as an
                                // unrelated negative i64. The guard below must
                                // observe the raw value, so normalization is
                                // skipped when a guard will run.
                                if signed {
                                    let shift =
                                        builder.ins().iconst(types::I64, i64::from(64 - bits));
                                    let widened = builder.ins().ishl(produced, shift);
                                    produced = builder.ins().sshr(widened, shift)
                                } else {
                                    let mask = builder
                                        .ins()
                                        .iconst(types::I64, ((1i128 << bits) - 1) as i64);
                                    produced = builder.ins().band(produced, mask)
                                }
                            }
                            if needs_overflow_guard {
                                if bits >= 64 {
                                    // A wrapped i64 result can no longer be
                                    // distinguished from a legal one after
                                    // the fact; recompute in i128 where the
                                    // overflow is exactly detectable.
                                    let wide_ty = types::I128;
                                    let (min, max) = integer_bounds(bits, signed);
                                    let left_wide = if signed {
                                        builder.ins().sextend(wide_ty, left)
                                    } else {
                                        builder.ins().uextend(wide_ty, left)
                                    };
                                    let right_wide = if signed {
                                        builder.ins().sextend(wide_ty, right)
                                    } else {
                                        builder.ins().uextend(wide_ty, right)
                                    };
                                    let produced_wide = match operator.as_str() {
                                        "sub" => builder.ins().isub(left_wide, right_wide),
                                        "mul" => builder.ins().imul(left_wide, right_wide),
                                        _ => builder.ins().iadd(left_wide, right_wide),
                                    };
                                    let max64 = builder.ins().iconst(types::I64, max);
                                    let max_v = if signed {
                                        builder.ins().sextend(wide_ty, max64)
                                    } else {
                                        builder.ins().uextend(wide_ty, max64)
                                    };
                                    let min64 = builder.ins().iconst(types::I64, min);
                                    let min_v = if signed {
                                        builder.ins().sextend(wide_ty, min64)
                                    } else {
                                        builder.ins().uextend(wide_ty, min64)
                                    };
                                    let hi = builder.ins().icmp(
                                        if signed {
                                            IntCC::SignedGreaterThan
                                        } else {
                                            IntCC::UnsignedGreaterThan
                                        },
                                        produced_wide,
                                        max_v,
                                    );
                                    let lo = builder.ins().icmp(
                                        if signed {
                                            IntCC::SignedLessThan
                                        } else {
                                            IntCC::UnsignedLessThan
                                        },
                                        produced_wide,
                                        min_v,
                                    );
                                    let ov = builder.ins().bor(hi, lo);
                                    let cont = builder.create_block();
                                    builder.ins().brif(
                                        ov,
                                        fail,
                                        &[] as &[BlockArg],
                                        cont,
                                        &[] as &[BlockArg],
                                    );
                                    builder.switch_to_block(cont);
                                    builder.seal_block(cont);
                                } else {
                                    let (min, max) = integer_bounds(bits, signed);
                                    let max_v = builder.ins().iconst(types::I64, max);
                                    let min_v = builder.ins().iconst(types::I64, min);
                                    let hi = builder.ins().icmp(
                                        IntCC::SignedGreaterThan,
                                        produced,
                                        max_v,
                                    );
                                    let lo =
                                        builder.ins().icmp(IntCC::SignedLessThan, produced, min_v);
                                    let ov = builder.ins().bor(hi, lo);
                                    let cont = builder.create_block();
                                    builder.ins().brif(
                                        ov,
                                        fail,
                                        &[] as &[BlockArg],
                                        cont,
                                        &[] as &[BlockArg],
                                    );
                                    builder.switch_to_block(cont);
                                    builder.seal_block(cont);
                                }
                            }
                            values.insert(dest.id.clone(), produced);
                        }
                        ScalarInst::Compare {
                            dest,
                            predicate,
                            operand,
                            lhs,
                            rhs,
                        } => {
                            let cc = match (predicate.as_str(), operand.signed) {
                                ("eq", _) => IntCC::Equal,
                                ("ne", _) => IntCC::NotEqual,
                                ("lt", true) => IntCC::SignedLessThan,
                                ("le", true) => IntCC::SignedLessThanOrEqual,
                                ("gt", true) => IntCC::SignedGreaterThan,
                                ("ge", true) => IntCC::SignedGreaterThanOrEqual,
                                ("lt", false) => IntCC::UnsignedLessThan,
                                ("le", false) => IntCC::UnsignedLessThanOrEqual,
                                ("gt", false) => IntCC::UnsignedGreaterThan,
                                _ => IntCC::UnsignedGreaterThanOrEqual,
                            };
                            let flag = builder.ins().icmp(cc, values[lhs], values[rhs]);
                            let produced = builder.ins().uextend(types::I64, flag);
                            values.insert(dest.id.clone(), produced);
                        }
                        ScalarInst::FiniteConstruct { dest, discriminant } => {
                            let produced =
                                builder.ins().iconst(types::I64, i64::from(*discriminant));
                            values.insert(dest.id.clone(), produced);
                        }
                        ScalarInst::CellAlloc { dest, bytes } => {
                            let allocated = clif_cell_alloc(
                                module,
                                &mut builder,
                                u64::from(*bytes),
                                allocation_site,
                            );
                            values.insert(dest.id.clone(), allocated);
                        }
                        ScalarInst::CellStoreDiscriminant { cell, discriminant } => {
                            let callee = cell_libcall(module, builder.func, "mncs_slot_store32");
                            let zero = builder.ins().iconst(types::I64, 0);
                            let addr = builder.ins().iadd(values[cell], zero);
                            let disc = builder.ins().iconst(types::I64, i64::from(*discriminant));
                            let args = [addr, disc];
                            builder.ins().call(callee, &args);
                        }
                        ScalarInst::CellStore {
                            cell,
                            byte_offset,
                            width,
                            value,
                        } => {
                            let name = match width {
                                crate::composite::SlotWidth::W32 => "mncs_slot_store32",
                                crate::composite::SlotWidth::W64 => "mncs_slot_store64",
                            };
                            let callee = cell_libcall(module, builder.func, name);
                            let offset = builder.ins().iconst(types::I64, *byte_offset as i64);
                            let addr = builder.ins().iadd(values[cell], offset);
                            let args = [addr, values[value]];
                            builder.ins().call(callee, &args);
                        }
                        ScalarInst::CellLoad {
                            dest,
                            cell,
                            byte_offset,
                            width,
                        } => {
                            let name = match width {
                                crate::composite::SlotWidth::W32 => "mncs_slot_load32",
                                crate::composite::SlotWidth::W64 => "mncs_slot_load64",
                            };
                            let callee = cell_libcall(module, builder.func, name);
                            let offset = builder.ins().iconst(types::I64, *byte_offset as i64);
                            let addr = builder.ins().iadd(values[cell], offset);
                            let call = builder.ins().call(callee, &[addr]);
                            // Load libcalls return zero-extended i64 slot
                            // payloads. Restore the semantic lane width and
                            // signedness before later arithmetic/comparison.
                            let raw = builder.inst_results(call)[0];
                            let produced = normalize_one(
                                &mut builder,
                                raw,
                                bits_of(dest.ty),
                                signed_of(dest.ty),
                            );
                            values.insert(dest.id.clone(), produced);
                        }
                        ScalarInst::Sequence(_) => {
                            unreachable!("Sequence must be flattened before building")
                        }
                        ScalarInst::FiniteIsVariant {
                            dest,
                            src,
                            discriminant,
                        } if value_is_cell(src) => {
                            // Boxed finite: load the canonical tag word.
                            let callee = cell_libcall(module, builder.func, "mncs_slot_load32");
                            let zero = builder.ins().iconst(types::I64, 0);
                            let addr = builder.ins().iadd(values[src], zero);
                            let call = builder.ins().call(callee, &[addr]);
                            let tag = builder.inst_results(call)[0];
                            let disc = builder.ins().iconst(types::I64, i64::from(*discriminant));
                            let flag = builder.ins().icmp(IntCC::Equal, tag, disc);
                            let produced = builder.ins().uextend(types::I64, flag);
                            values.insert(dest.id.clone(), produced);
                        }
                        ScalarInst::FiniteIsVariant {
                            dest,
                            src,
                            discriminant,
                        } => {
                            let disc = builder.ins().iconst(types::I64, i64::from(*discriminant));
                            let flag = builder.ins().icmp(IntCC::Equal, values[src], disc);
                            let produced = builder.ins().uextend(types::I64, flag);
                            values.insert(dest.id.clone(), produced);
                        }
                        ScalarInst::ByteBitwise {
                            dest,
                            operator,
                            lhs,
                            rhs,
                        } => {
                            // Bytes ride zero-extended in the uniform i64
                            // cell, so bitwise ops are byte-exact.
                            let produced = match operator.as_str() {
                                "and" => builder.ins().band(values[lhs], values[rhs]),
                                "or" => builder.ins().bor(values[lhs], values[rhs]),
                                _ => builder.ins().bxor(values[lhs], values[rhs]),
                            };
                            values.insert(dest.id.clone(), produced);
                        }
                        ScalarInst::ByteShift {
                            dest,
                            operator,
                            lhs,
                            rhs,
                        } => {
                            // Total semantics: count modulo 8, logical
                            // shifts, result masked into the byte domain.
                            let eight = builder.ins().iconst(types::I64, 8);
                            let count = builder.ins().urem(values[rhs], eight);
                            let shifted = if operator == "shl" {
                                builder.ins().ishl(values[lhs], count)
                            } else {
                                builder.ins().ushr(values[lhs], count)
                            };
                            let mask = builder.ins().iconst(types::I64, 255);
                            let produced = builder.ins().band(shifted, mask);
                            values.insert(dest.id.clone(), produced);
                        }
                        ScalarInst::Convert {
                            dest,
                            from,
                            to,
                            src,
                            ..
                        } => {
                            let src_v = values[src];
                            // Float edges (Profile 0.12). Integer, byte, and
                            // boolean sources convert to binary64 exactly
                            // rounded; float sources guard finite, then
                            // range-guard with sliver-safe bounds (see the
                            // LLVM backend for the exactness argument), then
                            // convert. The shared renormalization below is
                            // the identity on guarded values.
                            let raw = if matches!(to, ScalarTy::Float) {
                                let converted = if signed_of(*from) {
                                    builder.ins().fcvt_from_sint(types::F64, src_v)
                                } else {
                                    builder.ins().fcvt_from_uint(types::F64, src_v)
                                };
                                jit_f64_to_bits(&mut builder, f64slot, converted)
                            } else if matches!(from, ScalarTy::Float) {
                                if !matches!(to, ScalarTy::Int(_) | ScalarTy::Byte) {
                                    // No float-to-bool cast exists in the
                                    // language: fail closed on a real edge
                                    // so both successors stay reachable.
                                    let always = builder.ins().iconst(types::I8, 1);
                                    let dead = builder.create_block();
                                    builder.ins().brif(
                                        always,
                                        fail,
                                        &[] as &[BlockArg],
                                        dead,
                                        &[] as &[BlockArg],
                                    );
                                    builder.switch_to_block(dead);
                                    builder.seal_block(dead);
                                }
                                let v = jit_bits_to_f64(&mut builder, f64slot, src_v);
                                let zero = builder.ins().f64const(Ieee64::with_bits(0));
                                let diff = builder.ins().fsub(v, v);
                                let bad = builder.ins().fcmp(FloatCC::NotEqual, diff, zero);
                                let cont = builder.create_block();
                                builder.ins().brif(
                                    bad,
                                    fail,
                                    &[] as &[BlockArg],
                                    cont,
                                    &[] as &[BlockArg],
                                );
                                builder.switch_to_block(cont);
                                builder.seal_block(cont);
                                let (lo_cc, lo_f, hi_f) = float_guard_bounds(*to);
                                let lo_c =
                                    builder.ins().f64const(Ieee64::with_bits(lo_f.to_bits()));
                                let hi_c =
                                    builder.ins().f64const(Ieee64::with_bits(hi_f.to_bits()));
                                let bad_lo = builder.ins().fcmp(lo_cc, v, lo_c);
                                let bad_hi =
                                    builder.ins().fcmp(FloatCC::GreaterThanOrEqual, v, hi_c);
                                let bad = builder.ins().bor(bad_lo, bad_hi);
                                let cont = builder.create_block();
                                builder.ins().brif(
                                    bad,
                                    fail,
                                    &[] as &[BlockArg],
                                    cont,
                                    &[] as &[BlockArg],
                                );
                                builder.switch_to_block(cont);
                                builder.seal_block(cont);
                                if signed_of(*to) {
                                    builder.ins().fcvt_to_sint(types::I64, v)
                                } else {
                                    builder.ins().fcvt_to_uint(types::I64, v)
                                }
                            } else {
                                src_v
                            };
                            // Renormalize the source cell into the target
                            // width/signedness: truncation drops high bits,
                            // widening keeps the value exactly.
                            let bits = bits_of(*to);
                            let signed = signed_of(*to);
                            let produced = if bits >= 64 && !signed {
                                raw
                            } else if signed {
                                let shift = builder.ins().iconst(types::I64, i64::from(64 - bits));
                                let widened = builder.ins().ishl(raw, shift);
                                builder.ins().sshr(widened, shift)
                            } else {
                                let mask = builder
                                    .ins()
                                    .iconst(types::I64, ((1i128 << bits) - 1) as i64);
                                builder.ins().band(raw, mask)
                            };
                            values.insert(dest.id.clone(), produced);
                        }
                        ScalarInst::Select {
                            dest,
                            condition,
                            when_true,
                            when_false,
                        } => {
                            let flag =
                                builder
                                    .ins()
                                    .icmp_imm_s(IntCC::NotEqual, values[condition], 0);
                            let produced =
                                builder
                                    .ins()
                                    .select(flag, values[when_true], values[when_false]);
                            values.insert(dest.id.clone(), produced);
                        }
                        ScalarInst::SequenceReplace {
                            dest,
                            source,
                            index,
                            element,
                            evidence,
                            length,
                            element_width,
                            ..
                        } => {
                            let idx = values[index];
                            if matches!(evidence, mncs_model::BoundsEvidence::RuntimeChecked { .. })
                            {
                                let limit = builder.ins().iconst(types::I64, i64::from(*length));
                                let oob = builder.ins().icmp(
                                    IntCC::UnsignedGreaterThanOrEqual,
                                    idx,
                                    limit,
                                );
                                let cont = builder.create_block();
                                builder.ins().brif(
                                    oob,
                                    fail,
                                    &[] as &[BlockArg],
                                    cont,
                                    &[] as &[BlockArg],
                                );
                                builder.switch_to_block(cont);
                                builder.seal_block(cont);
                            }
                            let (load_name, store_name) = match element_width {
                                crate::composite::SlotWidth::W32 => {
                                    ("mncs_slot_load32", "mncs_slot_store32")
                                }
                                crate::composite::SlotWidth::W64 => {
                                    ("mncs_slot_load64", "mncs_slot_store64")
                                }
                            };
                            let store = cell_libcall(module, builder.func, store_name);
                            let allocated = if reusable_sequence_sources.contains(source) {
                                values[source]
                            } else {
                                let allocated = clif_cell_alloc(
                                    module,
                                    &mut builder,
                                    u64::from(*length) * 8,
                                    allocation_site,
                                );
                                let load = cell_libcall(module, builder.func, load_name);
                                for lane in 0..*length {
                                    let offset =
                                        builder.ins().iconst(types::I64, i64::from(lane) * 8);
                                    let source_addr = builder.ins().iadd(values[source], offset);
                                    let loaded = builder.ins().call(load, &[source_addr]);
                                    let lane_value = builder.inst_results(loaded)[0];
                                    let dest_addr = builder.ins().iadd(allocated, offset);
                                    builder.ins().call(store, &[dest_addr, lane_value]);
                                }
                                allocated
                            };
                            let scaled = builder.ins().ishl_imm_s(idx, 3);
                            let dest_addr = builder.ins().iadd(allocated, scaled);
                            builder.ins().call(store, &[dest_addr, values[element]]);
                            values.insert(dest.id.clone(), allocated);
                        }
                        ScalarInst::SequenceCopy {
                            dest,
                            destination,
                            dst_at,
                            source,
                            src_at,
                            len,
                            dst_bound: _,
                            src_bound,
                            evidence,
                            dst_length,
                            element_width,
                            ..
                        } => {
                            let dst_at_v = values[dst_at];
                            let src_at_v = values[src_at];
                            let len_v = values[len];
                            let dst_base_v = values[destination];
                            let src_v = values[source];
                            let (src_base_v, src_len_v) = match src_bound {
                                mncs_model::SequenceBound::Exact(length) => {
                                    (src_v, builder.ins().iconst(types::I64, i64::from(*length)))
                                }
                                mncs_model::SequenceBound::UpTo(_) => {
                                    let base32 = builder.ins().ireduce(types::I32, src_v);
                                    let base = builder.ins().uextend(types::I64, base32);
                                    let shifted = builder.ins().ushr_imm_u(src_v, 32);
                                    // `ushr_imm` keeps the operand width;
                                    // the high half already holds the
                                    // runtime length.
                                    (base, shifted)
                                }
                                mncs_model::SequenceBound::Param(_)
                                | mncs_model::SequenceBound::UpToParam(_) => {
                                    unreachable!(
                                        "generic SequenceBound must be specialized before backend lowering"
                                    )
                                }
                            };
                            if matches!(evidence, mncs_model::BoundsEvidence::RuntimeChecked { .. })
                            {
                                let dst_end = builder.ins().iadd(dst_at_v, len_v);
                                let src_end = builder.ins().iadd(src_at_v, len_v);
                                let dst_wrap =
                                    builder
                                        .ins()
                                        .icmp(IntCC::UnsignedLessThan, dst_end, dst_at_v);
                                let dst_limit =
                                    builder.ins().iconst(types::I64, i64::from(*dst_length));
                                let dst_over = builder.ins().icmp(
                                    IntCC::UnsignedGreaterThan,
                                    dst_end,
                                    dst_limit,
                                );
                                let src_wrap =
                                    builder
                                        .ins()
                                        .icmp(IntCC::UnsignedLessThan, src_end, src_at_v);
                                let src_over = builder.ins().icmp(
                                    IntCC::UnsignedGreaterThan,
                                    src_end,
                                    src_len_v,
                                );
                                let dst_bad = builder.ins().bor(dst_wrap, dst_over);
                                let src_bad = builder.ins().bor(src_wrap, src_over);
                                let bad = builder.ins().bor(dst_bad, src_bad);
                                let cont = builder.create_block();
                                builder.ins().brif(
                                    bad,
                                    fail,
                                    &[] as &[BlockArg],
                                    cont,
                                    &[] as &[BlockArg],
                                );
                                builder.switch_to_block(cont);
                                builder.seal_block(cont);
                            }
                            let allocated = clif_cell_alloc(
                                module,
                                &mut builder,
                                u64::from(*dst_length) * 8,
                                allocation_site,
                            );
                            let (load_name, store_name) = match element_width {
                                crate::composite::SlotWidth::W32 => {
                                    ("mncs_slot_load32", "mncs_slot_store32")
                                }
                                crate::composite::SlotWidth::W64 => {
                                    ("mncs_slot_load64", "mncs_slot_store64")
                                }
                            };
                            let load = cell_libcall(module, builder.func, load_name);
                            let store = cell_libcall(module, builder.func, store_name);
                            let zero = builder.ins().iconst(types::I64, 0);
                            let one = builder.ins().iconst(types::I64, 1);
                            // Branchless per-lane span select over the static
                            // destination bound; the fallback use-address is
                            // the lane's own destination slot, so every
                            // guarded load is in-bounds by construction.
                            for lane in 0..*dst_length {
                                let lane_v = builder.ins().iconst(types::I64, i64::from(lane));
                                let lane_off =
                                    builder.ins().iconst(types::I64, i64::from(lane) * 8);
                                let k = builder.ins().isub(lane_v, dst_at_v);
                                let ge = builder.ins().icmp(
                                    IntCC::UnsignedGreaterThanOrEqual,
                                    lane_v,
                                    dst_at_v,
                                );
                                let lt = builder.ins().icmp(IntCC::UnsignedLessThan, k, len_v);
                                let in0 = builder.ins().select(lt, one, zero);
                                let in1 = builder.ins().select(ge, in0, zero);
                                let in_flag = builder.ins().icmp_imm_s(IntCC::NotEqual, in1, 0);
                                let sk = builder.ins().iadd(src_at_v, k);
                                let soff = builder.ins().ishl_imm_s(sk, 3);
                                let saddr = builder.ins().iadd(src_base_v, soff);
                                let daddr = builder.ins().iadd(dst_base_v, lane_off);
                                let use_addr = builder.ins().select(in_flag, saddr, daddr);
                                let loaded_s = builder.ins().call(load, &[use_addr]);
                                let lane_s = builder.inst_results(loaded_s)[0];
                                let loaded_d = builder.ins().call(load, &[daddr]);
                                let lane_d = builder.inst_results(loaded_d)[0];
                                let picked = builder.ins().select(in_flag, lane_s, lane_d);
                                let out_addr = builder.ins().iadd(allocated, lane_off);
                                builder.ins().call(store, &[out_addr, picked]);
                            }
                            values.insert(dest.id.clone(), allocated);
                        }
                        ScalarInst::SequenceProject {
                            dest,
                            seq,
                            index,
                            bound,
                            evidence,
                            width,
                        } => {
                            let seq_v = values[seq];
                            let idx_v = values[index];
                            let checked = matches!(
                                evidence,
                                mncs_model::BoundsEvidence::RuntimeChecked { .. }
                            );
                            let (base, offset) = match bound {
                                mncs_model::SequenceBound::Exact(length) => {
                                    if checked {
                                        let limit =
                                            builder.ins().iconst(types::I64, i64::from(*length));
                                        let oob = builder.ins().icmp(
                                            IntCC::UnsignedGreaterThanOrEqual,
                                            idx_v,
                                            limit,
                                        );
                                        let cont = builder.create_block();
                                        builder.ins().brif(
                                            oob,
                                            fail,
                                            &[] as &[BlockArg],
                                            cont,
                                            &[] as &[BlockArg],
                                        );
                                        builder.switch_to_block(cont);
                                        builder.seal_block(cont);
                                    }
                                    (seq_v, builder.ins().ishl_imm_s(idx_v, 3))
                                }
                                mncs_model::SequenceBound::UpTo(_) => {
                                    if checked {
                                        let len = builder.ins().ushr_imm_u(seq_v, 32);
                                        let oob = builder.ins().icmp(
                                            IntCC::UnsignedGreaterThanOrEqual,
                                            idx_v,
                                            len,
                                        );
                                        let cont = builder.create_block();
                                        builder.ins().brif(
                                            oob,
                                            fail,
                                            &[] as &[BlockArg],
                                            cont,
                                            &[] as &[BlockArg],
                                        );
                                        builder.switch_to_block(cont);
                                        builder.seal_block(cont);
                                    }
                                    let mask = builder.ins().iconst(types::I64, 4_294_967_295);
                                    (
                                        builder.ins().band(seq_v, mask),
                                        builder.ins().ishl_imm_s(idx_v, 3),
                                    )
                                }
                                mncs_model::SequenceBound::Param(_)
                                | mncs_model::SequenceBound::UpToParam(_) => unreachable!(
                                    "generic SequenceBound must be specialized before backend lowering"
                                ),
                            };
                            let addr = builder.ins().iadd(base, offset);
                            // Slot access goes through the shared libcalls:
                            // addresses are canonical arena offsets, never
                            // host pointers.
                            let name = match width {
                                crate::composite::SlotWidth::W32 => "mncs_slot_load32",
                                crate::composite::SlotWidth::W64 => "mncs_slot_load64",
                            };
                            let callee = cell_libcall(module, builder.func, name);
                            let call = builder.ins().call(callee, &[addr]);
                            values.insert(dest.id.clone(), builder.inst_results(call)[0]);
                        }
                        ScalarInst::SequenceLength { dest, bound, seq } => {
                            let produced = match bound {
                                mncs_model::SequenceBound::Exact(length) => {
                                    builder.ins().iconst(types::I64, i64::from(*length))
                                }
                                mncs_model::SequenceBound::UpTo(_) => {
                                    builder.ins().ushr_imm_u(values[seq], 32)
                                }
                                mncs_model::SequenceBound::Param(_)
                                | mncs_model::SequenceBound::UpToParam(_) => unreachable!(
                                    "generic SequenceBound must be specialized before backend lowering"
                                ),
                            };
                            values.insert(dest.id.clone(), produced);
                        }
                        ScalarInst::ViewConstruct {
                            dest,
                            source_bound,
                            view_cap,
                            source,
                            start,
                            end,
                        } => {
                            let start_v = values[start];
                            let end_v = values[end];
                            let source_len = match source_bound {
                                mncs_model::SequenceBound::Exact(length) => {
                                    builder.ins().iconst(types::I64, i64::from(*length))
                                }
                                mncs_model::SequenceBound::UpTo(_) => {
                                    builder.ins().ushr_imm_u(values[source], 32)
                                }
                                mncs_model::SequenceBound::Param(_)
                                | mncs_model::SequenceBound::UpToParam(_) => unreachable!(
                                    "generic SequenceBound must be specialized before backend lowering"
                                ),
                            };
                            let span = builder.ins().isub(end_v, start_v);
                            let gt = builder
                                .ins()
                                .icmp(IntCC::UnsignedGreaterThan, start_v, end_v);
                            let over =
                                builder
                                    .ins()
                                    .icmp(IntCC::UnsignedGreaterThan, end_v, source_len);
                            let cap = builder.ins().iconst(types::I64, i64::from(*view_cap));
                            let beyond = builder.ins().icmp(IntCC::UnsignedGreaterThan, span, cap);
                            let bad12 = builder.ins().bor(gt, over);
                            let bad = builder.ins().bor(bad12, beyond);
                            let cont = builder.create_block();
                            builder.ins().brif(
                                bad,
                                fail,
                                &[] as &[BlockArg],
                                cont,
                                &[] as &[BlockArg],
                            );
                            builder.switch_to_block(cont);
                            builder.seal_block(cont);
                            let base = match source_bound {
                                mncs_model::SequenceBound::Exact(_) => values[source],
                                mncs_model::SequenceBound::UpTo(_) => {
                                    let mask = builder.ins().iconst(types::I64, 4_294_967_295);
                                    builder.ins().band(values[source], mask)
                                }
                                mncs_model::SequenceBound::Param(_)
                                | mncs_model::SequenceBound::UpToParam(_) => unreachable!(
                                    "generic SequenceBound must be specialized before backend lowering"
                                ),
                            };
                            let scaled = builder.ins().ishl_imm_s(start_v, 3);
                            let addr = builder.ins().iadd(base, scaled);
                            let lo = builder.ins().band_imm_u(addr, 4_294_967_295);
                            let hi = builder.ins().ishl_imm_s(span, 32);
                            let packed = builder.ins().bor(lo, hi);
                            values.insert(dest.id.clone(), packed);
                        }
                        ScalarInst::ViewNarrow {
                            dest,
                            source,
                            new_cap,
                        } => {
                            let src_v = values[source];
                            let span = builder.ins().ushr_imm_u(src_v, 32);
                            let cap = builder.ins().iconst(types::I64, i64::from(*new_cap));
                            let bad = builder.ins().icmp(IntCC::UnsignedGreaterThan, span, cap);
                            let cont = builder.create_block();
                            builder.ins().brif(
                                bad,
                                fail,
                                &[] as &[BlockArg],
                                cont,
                                &[] as &[BlockArg],
                            );
                            builder.switch_to_block(cont);
                            builder.seal_block(cont);
                            values.insert(dest.id.clone(), src_v);
                        }
                        ScalarInst::BoundCheck {
                            dest,
                            seq,
                            index,
                            bound,
                        } => {
                            let seq_v = values[seq];
                            let idx_v = values[index];
                            // The check is always retained: trap unless the
                            // candidate sits below the runtime length, then
                            // carry it unchanged.
                            let length = match bound {
                                mncs_model::SequenceBound::Exact(length) => {
                                    builder.ins().iconst(types::I64, i64::from(*length))
                                }
                                mncs_model::SequenceBound::UpTo(_) => {
                                    builder.ins().ushr_imm_u(seq_v, 32)
                                }
                                mncs_model::SequenceBound::Param(_)
                                | mncs_model::SequenceBound::UpToParam(_) => {
                                    unreachable!(
                                        "generic SequenceBound must be specialized before backend lowering"
                                    )
                                }
                            };
                            let bad = builder.ins().icmp(
                                IntCC::UnsignedGreaterThanOrEqual,
                                idx_v,
                                length,
                            );
                            let cont = builder.create_block();
                            builder.ins().brif(
                                bad,
                                fail,
                                &[] as &[BlockArg],
                                cont,
                                &[] as &[BlockArg],
                            );
                            builder.switch_to_block(cont);
                            builder.seal_block(cont);
                            values.insert(dest.id.clone(), idx_v);
                        }
                        ScalarInst::Call { dest, callee, args } => {
                            let callee_id = declared[callee];
                            let callee_ref = module.declare_func_in_func(callee_id, builder.func);
                            let result_live = function_live_values
                                .as_ref()
                                .map_or(true, |live| live.contains(&dest.id));
                            let result_shape = if dest.ty == ScalarTy::Cell && result_live {
                                call_copy_shapes.get(callee)
                            } else {
                                None
                            };
                            let result_graph_shape = if dest.ty == ScalarTy::Cell && result_live {
                                call_graph_shapes.get(callee).copied()
                            } else {
                                None
                            };
                            // A dead result needs no rebasing, even when its
                            // recursive or packed shape cannot be copied. Live
                            // cell results still require a complete finite
                            // copy shape; live views keep their backing arena.
                            let can_reclaim_call = match dest.ty {
                                // A live opaque cell may still be borrowed
                                // from before this call's cursor. Capture a
                                // mark so the caller can reclaim the callee
                                // frame when that runtime alias case occurs.
                                ScalarTy::Cell => true,
                                ScalarTy::View => !result_live,
                                _ => true,
                            };
                            let region_mark = if use_regions && can_reclaim_call {
                                let cursor = cell_libcall(module, builder.func, "mncs_cell_cursor");
                                let call = builder.ins().call(cursor, &[]);
                                Some(builder.inst_results(call)[0])
                            } else {
                                None
                            };
                            let mut call_args: Vec<Value> = Vec::with_capacity(args.len() + 3);
                            for arg in args {
                                let Some(value) = values.get(arg).copied() else {
                                    let marked_live = function_live_values
                                        .as_ref()
                                        .is_some_and(|live| live.contains(arg));
                                    return Err(format!(
                                        "Cranelift missing call argument {arg:?} in {} block {:?} (liveness marked it {marked_live})",
                                        function.export_name, block.id
                                    ));
                                };
                                call_args.push(value);
                            }
                            call_args.push(status_ptr);
                            call_args.push(value_ptr);
                            // RFC 0047 §5: thread depth + 1 into the callee;
                            // the callee prologue enforces the ceiling.
                            let depth_next = builder.ins().iadd_imm_s(depth, 1);
                            call_args.push(depth_next);
                            builder.ins().call(callee_ref, &call_args);
                            let status =
                                builder.ins().load(types::I32, trusted_flags, status_ptr, 0);
                            let failed = builder.ins().icmp_imm_s(IntCC::NotEqual, status, 0);
                            let cont = builder.create_block();
                            // A failed callee already stored its own status
                            // (1 for failure, 3 for fuel exhaustion) and a
                            // zero value through the shared out-pointers, so
                            // propagate with a bare return: branching to the
                            // shared `fail` block would overwrite an
                            // exhaustion 3 with a generic failure 1.
                            let propagate = builder.create_block();
                            builder.ins().brif(
                                failed,
                                propagate,
                                &[] as &[BlockArg],
                                cont,
                                &[] as &[BlockArg],
                            );
                            builder.switch_to_block(propagate);
                            if let Some(mark) = region_mark {
                                let reset = cell_libcall(module, builder.func, "mncs_cell_reset");
                                builder.ins().call(reset, &[mark]);
                            }
                            builder.seal_block(propagate);
                            builder.ins().return_(&[]);
                            builder.switch_to_block(cont);
                            builder.seal_block(cont);
                            if !result_live {
                                if let Some(mark) = region_mark {
                                    let reset =
                                        cell_libcall(module, builder.func, "mncs_cell_reset");
                                    builder.ins().call(reset, &[mark]);
                                }
                                continue;
                            }
                            let loaded =
                                builder.ins().load(types::I64, trusted_flags, value_ptr, 0);
                            match (region_mark, result_shape) {
                                (Some(mark), Some(shape)) => {
                                    let need_copy = builder.ins().icmp(
                                        IntCC::UnsignedGreaterThanOrEqual,
                                        loaded,
                                        mark,
                                    );
                                    let copy_block = builder.create_block();
                                    let keep_block = builder.create_block();
                                    let merge_block = builder.create_block();
                                    builder.append_block_param(merge_block, types::I64);
                                    builder.ins().brif(
                                        need_copy,
                                        copy_block,
                                        &[] as &[BlockArg],
                                        keep_block,
                                        &[] as &[BlockArg],
                                    );
                                    builder.switch_to_block(keep_block);
                                    let reset =
                                        cell_libcall(module, builder.func, "mncs_cell_reset");
                                    builder.ins().call(reset, &[mark]);
                                    builder.ins().jump(merge_block, &[BlockArg::Value(loaded)]);
                                    builder.switch_to_block(copy_block);
                                    let scratch = call_copy_scratch.ok_or_else(|| {
                                        "cell call-result copy has no bounded scratch slot"
                                            .to_owned()
                                    })?;
                                    let words = crate::lower::flatten_words(shape);
                                    let flattened = clif_flatten_cell(
                                        module,
                                        &mut builder,
                                        loaded,
                                        shape,
                                        scratch,
                                        0,
                                    )?;
                                    if flattened != words {
                                        return Err(format!(
                                            "cell copy shape scratch mismatch: flattened {flattened} word(s), expected {words}"
                                        ));
                                    }
                                    let reset =
                                        cell_libcall(module, builder.func, "mncs_cell_reset");
                                    builder.ins().call(reset, &[mark]);
                                    let copied = clif_rebuild_cell(
                                        module,
                                        &mut builder,
                                        shape,
                                        scratch,
                                        0,
                                        allocation_site,
                                    )?;
                                    builder.ins().jump(merge_block, &[BlockArg::Value(copied)]);
                                    builder.switch_to_block(merge_block);
                                    builder.seal_block(copy_block);
                                    builder.seal_block(keep_block);
                                    builder.seal_block(merge_block);
                                    let rebased = builder.block_params(merge_block)[0];
                                    values.insert(dest.id.clone(), rebased);
                                }
                                (Some(mark), None)
                                    if result_live
                                        && dest.ty == ScalarTy::Cell
                                        && result_graph_shape.is_some() =>
                                {
                                    let rebase = cell_libcall(
                                        module,
                                        builder.func,
                                        "mncs_cell_rebase_graph",
                                    );
                                    let shape_id = builder.ins().iconst(
                                        types::I64,
                                        i64::from(result_graph_shape.expect("guarded shape id")),
                                    );
                                    let site_id = builder.ins().iconst(
                                        types::I64,
                                        i64::from(allocation_site.unwrap_or(0)),
                                    );
                                    let call = builder
                                        .ins()
                                        .call(rebase, &[loaded, mark, shape_id, site_id]);
                                    values.insert(dest.id.clone(), builder.inst_results(call)[0]);
                                }
                                (Some(mark), None) if result_live && dest.ty == ScalarTy::Cell => {
                                    let borrowed =
                                        builder.ins().icmp(IntCC::UnsignedLessThan, loaded, mark);
                                    let reset_block = builder.create_block();
                                    let keep_block = builder.create_block();
                                    let merge_block = builder.create_block();
                                    builder.append_block_param(merge_block, types::I64);
                                    builder.ins().brif(
                                        borrowed,
                                        reset_block,
                                        &[] as &[BlockArg],
                                        keep_block,
                                        &[] as &[BlockArg],
                                    );
                                    builder.switch_to_block(reset_block);
                                    let reset =
                                        cell_libcall(module, builder.func, "mncs_cell_reset");
                                    builder.ins().call(reset, &[mark]);
                                    builder.ins().jump(merge_block, &[BlockArg::Value(loaded)]);
                                    builder.switch_to_block(keep_block);
                                    builder.ins().jump(merge_block, &[BlockArg::Value(loaded)]);
                                    builder.switch_to_block(merge_block);
                                    builder.seal_block(reset_block);
                                    builder.seal_block(keep_block);
                                    builder.seal_block(merge_block);
                                    values.insert(
                                        dest.id.clone(),
                                        builder.block_params(merge_block)[0],
                                    );
                                }
                                (Some(mark), None) => {
                                    let reset =
                                        cell_libcall(module, builder.func, "mncs_cell_reset");
                                    builder.ins().call(reset, &[mark]);
                                    values.insert(dest.id.clone(), loaded);
                                }
                                (None, _) => {
                                    values.insert(dest.id.clone(), loaded);
                                }
                            }
                        }
                    }
                }
                match &block.term {
                    ScalarTerm::Return { value } => {
                        let zero = builder.ins().iconst(types::I32, 0);
                        builder.ins().store(trusted_flags, zero, status_ptr, 0);
                        builder
                            .ins()
                            .store(trusted_flags, values[value], value_ptr, 0);
                        builder.ins().return_(&[]);
                    }
                    ScalarTerm::Jump { target, args } => {
                        let dest = edge_blocks
                            .get(&(block_index, 0))
                            .copied()
                            .unwrap_or(blocks[target]);
                        let source_live = function_live_values.as_ref();
                        let mut arg_values = Vec::with_capacity(args.len());
                        for arg in args {
                            arg_values.push(BlockArg::Value(clif_edge_value(
                                &mut builder,
                                arg,
                                source_live,
                                &values,
                            )?));
                        }
                        builder.ins().jump(dest, &arg_values);
                    }
                    ScalarTerm::Branch {
                        cond,
                        then_target,
                        then_args,
                        else_target,
                        else_args,
                    } => {
                        let cond_v = values[cond];
                        let nz = builder.ins().icmp_imm_s(IntCC::NotEqual, cond_v, 0);
                        let then_dest = edge_blocks
                            .get(&(block_index, 0))
                            .copied()
                            .unwrap_or(blocks[then_target]);
                        let else_dest = edge_blocks
                            .get(&(block_index, 1))
                            .copied()
                            .unwrap_or(blocks[else_target]);
                        let source_live = function_live_values.as_ref();
                        let mut then_values = Vec::with_capacity(then_args.len());
                        for arg in then_args {
                            then_values.push(BlockArg::Value(clif_edge_value(
                                &mut builder,
                                arg,
                                source_live,
                                &values,
                            )?));
                        }
                        let mut else_values = Vec::with_capacity(else_args.len());
                        for arg in else_args {
                            else_values.push(BlockArg::Value(clif_edge_value(
                                &mut builder,
                                arg,
                                source_live,
                                &values,
                            )?));
                        }
                        builder
                            .ins()
                            .brif(nz, then_dest, &then_values, else_dest, &else_values);
                    }
                    ScalarTerm::Fail => {
                        builder.ins().jump(fail, &[]);
                    }
                }
            }
            for ((source, edge_index), edge_plan) in &loop_plan.edges {
                let edge_block = edge_blocks[&(*source, *edge_index)];
                builder.switch_to_block(edge_block);
                let mut forwarded = builder.block_params(edge_block).to_vec();
                if let Some(header) = edge_plan.backedge_header {
                    let header_plan = &loop_plan.headers[&header];
                    let total_words = header_plan
                        .copies
                        .iter()
                        .map(|(_, shape)| crate::lower::flatten_words(shape))
                        .fold(0u32, u32::saturating_add);
                    if total_words > 0 {
                        let scratch = call_copy_scratch.ok_or_else(|| {
                            "Cranelift loop-region copy has no bounded scratch slot".to_owned()
                        })?;
                        let mut base = 0;
                        for (parameter_index, shape) in &header_plan.copies {
                            let flattened = clif_flatten_cell(
                                module,
                                &mut builder,
                                forwarded[*parameter_index],
                                shape,
                                scratch,
                                base,
                            )?;
                            let expected = crate::lower::flatten_words(shape);
                            if flattened != expected {
                                return Err(format!(
                                    "loop carried-cell scratch mismatch: flattened {flattened} word(s), expected {expected}"
                                ));
                            }
                            base = base.saturating_add(expected);
                        }
                    }
                    let (mark_slot, _) = loop_slots.get(&header).ok_or_else(|| {
                        "Cranelift loop-region backedge has no activation mark".to_owned()
                    })?;
                    let mark = builder
                        .ins()
                        .stack_load(types::I64, types::I64, *mark_slot, 0);
                    let reset = cell_libcall(module, builder.func, "mncs_cell_reset");
                    builder.ins().call(reset, &[mark]);
                    if total_words > 0 {
                        let scratch = call_copy_scratch.expect("scratch checked above");
                        let mut base = 0;
                        for (parameter_index, shape) in &header_plan.copies {
                            forwarded[*parameter_index] = clif_rebuild_cell(
                                module,
                                &mut builder,
                                shape,
                                scratch,
                                base,
                                loop_site_ids.get(&header).copied(),
                            )?;
                            base = base.saturating_add(crate::lower::flatten_words(shape));
                        }
                    }
                }
                for header in &edge_plan.exited_headers {
                    let (_, active_slot) = loop_slots.get(header).ok_or_else(|| {
                        "Cranelift loop-region exit has no activation flag".to_owned()
                    })?;
                    let inactive = builder.ins().iconst(types::I64, 0);
                    builder
                        .ins()
                        .stack_store(types::I64, inactive, *active_slot, 0);
                }
                let destination = blocks[&function.blocks[edge_plan.target].id];
                let arguments: Vec<BlockArg> = forwarded.into_iter().map(BlockArg::Value).collect();
                builder.ins().jump(destination, &arguments);
            }
            builder.switch_to_block(fail);
            let one = builder.ins().iconst(types::I32, 1);
            let zero = builder.ins().iconst(types::I64, 0);
            builder.ins().store(trusted_flags, one, status_ptr, 0);
            builder.ins().store(trusted_flags, zero, value_ptr, 0);
            builder.ins().return_(&[]);
            builder.seal_all_blocks();
            builder.finalize(module.target_config());
        }
        let id = declared[&function.export_name];
        module
            .define_function(id, &mut ctx)
            .map_err(|error| error.to_string())?;
        module.clear_context(&mut ctx);
    }
    if allocation_telemetry {
        let largest = |field: usize| {
            let mut rows = allocation_profiles.clone();
            let value = |row: &(String, u64, u64, u64, u64, u64)| match field {
                1 => row.1,
                3 => row.3,
                4 => row.4,
                _ => 0,
            };
            rows.sort_by(|left, right| value(right).cmp(&value(left)));
            rows.into_iter()
                .filter(|row| value(row) > 0)
                .take(8)
                .map(|row| format!("{}:{}", row.0, value(&row)))
                .collect::<Vec<_>>()
                .join(",")
        };
        eprintln!(
            "MNCS_CRANELIFT_MATERIALIZATION_PROFILE sequence_replace_sites={replace_sites} reusable_sequence_replace_sites={reusable_replace_sites} sequence_replace_bytes_per_pass={replace_bytes} reusable_sequence_replace_bytes_per_pass={reusable_replace_bytes} cell_alloc_sites={cell_alloc_sites} cell_alloc_bytes_per_pass={cell_alloc_bytes} sequence_copy_sites={sequence_copy_sites} sequence_copy_bytes_per_pass={sequence_copy_bytes} live_opaque_cell_calls={live_opaque_cell_calls} live_view_calls={live_view_calls} planned_loop_headers={planned_loop_headers} largest_unreused_sequence_functions=[{}] largest_cell_alloc_functions=[{}] largest_opaque_call_functions=[{}]",
            largest(1),
            largest(3),
            largest(4),
        );
    }
    Ok(declared)
}

/// Canonicalize i64 value slots to their declared integer width before
/// division: signed narrow types are sign-extended from their low bits,
/// unsigned narrow types are masked, and 64-bit values pass through. This
/// mirrors the reference executors' typed-slot behavior.
fn normalize_width(
    builder: &mut cranelift_frontend::FunctionBuilder<'_>,
    left: cranelift_codegen::ir::Value,
    right: cranelift_codegen::ir::Value,
    bits: u16,
    signed: bool,
) -> (cranelift_codegen::ir::Value, cranelift_codegen::ir::Value) {
    let left_n = normalize_one(builder, left, bits, signed);
    let right_n = normalize_one(builder, right, bits, signed);
    (left_n, right_n)
}

fn normalize_one(
    builder: &mut cranelift_frontend::FunctionBuilder<'_>,
    value: cranelift_codegen::ir::Value,
    bits: u16,
    signed: bool,
) -> cranelift_codegen::ir::Value {
    use cranelift_codegen::ir::InstBuilder;
    use cranelift_codegen::ir::types;
    if bits >= 64 {
        return value;
    }
    if signed {
        let shift = 64 - i64::from(bits);
        let widened = builder.ins().ishl_imm_s(value, shift);
        builder.ins().sshr_imm_s(widened, shift)
    } else {
        let mask = builder.ins().iconst(types::I64, (1_i64 << bits) - 1);
        builder.ins().band(value, mask)
    }
}

/// Process-global canonical arena backing the JIT cell libcalls. The image
/// is installed before each call and read back afterwards, mirroring the
/// call-file protocol used by the AOT and C realizations.
static JIT_ARENA: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());

fn with_jit_arena<T>(operation: impl FnOnce(&mut Vec<u8>) -> T) -> T {
    let mut arena = JIT_ARENA.lock().expect("JIT arena mutex");
    operation(&mut arena)
}

/// Set by any JIT host slot access outside the installed arena image.
/// Loads/stores beyond the image cannot trap through the `u64` host-call
/// boundary, so without this flag an exhausted arena would silently compute
/// with dropped writes and zero reads instead of failing closed. The
/// execute path checks the flag after every JIT call and reports
/// `RuntimeFailure` while it is set; it is cleared on each arena install.
static JIT_OOB: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Set by `host_cell_alloc` when the request does not fit the canonical
/// arena cap, distinguishing bounded exhaustion (BudgetExhausted with the
/// attributed request/arena detail) from wild accesses. Cleared on each
/// arena install alongside [`JIT_OOB`].
static JIT_EXHAUSTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Logical arena counters used by the bounded-loop regression and optional
/// per-call diagnostics. They are updated only in tests or when the
/// telemetry environment flag is enabled.
static JIT_ARENA_PEAK_BYTES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static JIT_ARENA_ALLOCATED_BYTES: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static JIT_ARENA_RESET_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static JIT_ARENA_RECLAIMED_BYTES: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static JIT_ARENA_TELEMETRY_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static JIT_ARENA_SITE_PROFILE_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static JIT_ARENA_NEXT_SITE_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
static JIT_ARENA_SITE_LABELS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::BTreeMap<u32, String>>,
> = std::sync::OnceLock::new();
#[derive(Clone, Copy)]
struct JitArenaAllocationSpan {
    start: usize,
    end: usize,
    site: u32,
}
static JIT_ARENA_SITE_SPANS: std::sync::Mutex<Vec<JitArenaAllocationSpan>> =
    std::sync::Mutex::new(Vec::new());
static JIT_ARENA_NEXT_GRAPH_SHAPE_ID: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(1);
static JIT_ARENA_GRAPH_SHAPES: std::sync::OnceLock<
    std::sync::Mutex<BTreeMap<u32, std::sync::Arc<crate::lower::CellGraphShape>>>,
> = std::sync::OnceLock::new();
#[cfg(test)]
static JIT_CELL_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn register_jit_arena_site(label: String) -> u32 {
    let site = JIT_ARENA_NEXT_SITE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let labels = JIT_ARENA_SITE_LABELS.get_or_init(|| std::sync::Mutex::new(BTreeMap::new()));
    if let Ok(mut labels) = labels.lock() {
        labels.insert(site, label);
    }
    site
}

fn register_jit_arena_graph_shape(shape: crate::lower::CellGraphShape) -> u32 {
    let id = JIT_ARENA_NEXT_GRAPH_SHAPE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let shapes = JIT_ARENA_GRAPH_SHAPES.get_or_init(|| std::sync::Mutex::new(BTreeMap::new()));
    if let Ok(mut shapes) = shapes.lock() {
        shapes.insert(id, std::sync::Arc::new(shape));
    }
    id
}

fn record_jit_arena_site_allocation(start: usize, end: usize, site: u32) {
    if !JIT_ARENA_SITE_PROFILE_ENABLED.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    if let Ok(mut spans) = JIT_ARENA_SITE_SPANS.lock() {
        if let Some(last) = spans.last_mut() {
            if last.site == site && last.end == start {
                last.end = end;
                return;
            }
        }
        spans.push(JitArenaAllocationSpan { start, end, site });
    }
}

fn reset_jit_arena_site_profile(mark: usize) {
    if let Ok(mut spans) = JIT_ARENA_SITE_SPANS.lock() {
        while let Some(last) = spans.last_mut() {
            if last.end <= mark {
                break;
            }
            if last.start >= mark {
                spans.pop();
            } else {
                last.end = mark;
                break;
            }
        }
    }
}

fn jit_arena_site_profile_report() -> String {
    let mut live: std::collections::BTreeMap<u32, u64> = BTreeMap::new();
    if let Ok(spans) = JIT_ARENA_SITE_SPANS.lock() {
        for span in spans.iter() {
            *live.entry(span.site).or_default() += (span.end - span.start) as u64;
        }
    }
    let labels = JIT_ARENA_SITE_LABELS
        .get_or_init(|| std::sync::Mutex::new(BTreeMap::new()))
        .lock()
        .ok();
    let mut entries: Vec<_> = live.into_iter().collect();
    entries.sort_unstable_by_key(|(_, bytes)| std::cmp::Reverse(*bytes));
    let top = entries
        .into_iter()
        .take(24)
        .map(|(site, bytes)| {
            let label = labels
                .as_ref()
                .and_then(|labels| labels.get(&site))
                .map(String::as_str)
                .unwrap_or("unattributed");
            format!("{site}:{bytes}:{label}")
        })
        .collect::<Vec<_>>()
        .join(" | ");
    format!("live_site_bytes={top}")
}

/// Attributed failure detail recorded by the JIT host calls (WEB-P-012):
/// the failed request size and arena state, so exhaustion reports bytes
/// instead of internals. Cleared on each arena install; drained once per
/// failed call by the execute path.
static JIT_DIAG: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn record_jit_diagnosis(message: String) {
    if let Ok(mut slot) = JIT_DIAG.lock() {
        *slot = Some(message);
    }
}

fn take_jit_diagnosis() -> Option<String> {
    JIT_DIAG.lock().ok().and_then(|mut slot| slot.take())
}

fn clear_jit_failure_state() {
    JIT_OOB.store(false, std::sync::atomic::Ordering::Relaxed);
    JIT_EXHAUSTED.store(false, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut slot) = JIT_DIAG.lock() {
        *slot = None;
    }
}

fn host_cell_alloc_for_site(bytes: u64, site: u32) -> u64 {
    let allocated = with_jit_arena(|arena| {
        let base = (arena.len() as u64 + 7) & !7u64;
        let Some(end) = base.checked_add(bytes) else {
            JIT_EXHAUSTED.store(true, std::sync::atomic::Ordering::Relaxed);
            record_jit_diagnosis(format!(
                "MNCS_RSRC_EXHAUSTED cranelift JIT canonical arena exhausted: requested {bytes} byte(s), {} of {} byte(s) used; ineligible loops and unsupported call-result shapes may retain bump-only allocations",
                arena.len(),
                CRANELIFT_ARENA_BYTES
            ));
            return u64::MAX;
        };
        if end > CRANELIFT_ARENA_BYTES {
            JIT_EXHAUSTED.store(true, std::sync::atomic::Ordering::Relaxed);
            record_jit_diagnosis(format!(
                "MNCS_RSRC_EXHAUSTED cranelift JIT canonical arena exhausted: requested {bytes} byte(s), {} of {} byte(s) used; ineligible loops and unsupported call-result shapes may retain bump-only allocations",
                arena.len(),
                CRANELIFT_ARENA_BYTES
            ));
            return u64::MAX;
        }
        arena.resize(end as usize, 0);
        if cfg!(test) || JIT_ARENA_TELEMETRY_ENABLED.load(std::sync::atomic::Ordering::Relaxed) {
            JIT_ARENA_ALLOCATED_BYTES.fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
            JIT_ARENA_PEAK_BYTES.fetch_max(end as usize, std::sync::atomic::Ordering::Relaxed);
        }
        base
    });
    if allocated != u64::MAX {
        let start = allocated as usize;
        record_jit_arena_site_allocation(start, start.saturating_add(bytes as usize), site);
    }
    allocated
}

extern "C" fn host_cell_alloc(bytes: u64) -> u64 {
    host_cell_alloc_for_site(bytes, 0)
}

extern "C" fn host_cell_alloc_profiled(bytes: u64, site: u64) -> u64 {
    host_cell_alloc_for_site(bytes, u32::try_from(site).unwrap_or(0))
}

const CALL_REGION_GRAPH_COPY_CAP_BYTES: usize = 64 * 1024 * 1024;
const CALL_REGION_GRAPH_COPY_CAP_NODES: usize = 262_144;
const CALL_REGION_GRAPH_COPY_CAP_EDGES: usize = CALL_REGION_GRAPH_COPY_CAP_NODES * 4;

struct JitGraphCellSnapshot {
    source_offset: usize,
    shape_node: usize,
    bytes: std::ops::Range<usize>,
}

fn cell_graph_node_bytes(node: &crate::lower::CellGraphNode) -> Option<usize> {
    match node {
        crate::lower::CellGraphNode::Pending => None,
        crate::lower::CellGraphNode::Word => None,
        crate::lower::CellGraphNode::Record { bytes, .. }
        | crate::lower::CellGraphNode::Finite { bytes, .. } => usize::try_from(*bytes).ok(),
        crate::lower::CellGraphNode::Lanes {
            count,
            stride_bytes,
            ..
        } => usize::try_from(count.checked_mul(*stride_bytes)?).ok(),
    }
}

fn cell_graph_read_slot(
    image: &[u8],
    offset: usize,
    width: crate::composite::SlotWidth,
) -> Option<u64> {
    match width {
        crate::composite::SlotWidth::W32 => {
            let end = offset.checked_add(4)?;
            Some(u32::from_le_bytes(image.get(offset..end)?.try_into().ok()?) as u64)
        }
        crate::composite::SlotWidth::W64 => {
            let end = offset.checked_add(8)?;
            Some(u64::from_le_bytes(image.get(offset..end)?.try_into().ok()?))
        }
    }
}

fn cell_graph_write_slot(
    image: &mut [u8],
    offset: usize,
    width: crate::composite::SlotWidth,
    value: u64,
) -> Option<()> {
    match width {
        crate::composite::SlotWidth::W32 => {
            let end = offset.checked_add(4)?;
            image
                .get_mut(offset..end)?
                .copy_from_slice(&(value as u32).to_le_bytes());
        }
        crate::composite::SlotWidth::W64 => {
            let end = offset.checked_add(8)?;
            image
                .get_mut(offset..end)?
                .copy_from_slice(&value.to_le_bytes());
        }
    }
    Some(())
}

fn cell_graph_for_each_child_ref(
    shape: &crate::lower::CellGraphShape,
    shape_node: usize,
    bytes: &[u8],
    mut visit: impl FnMut(usize, crate::composite::SlotWidth, usize, u64) -> Option<()>,
) -> Option<()> {
    let node = shape.nodes.get(shape_node)?;
    match node {
        crate::lower::CellGraphNode::Pending | crate::lower::CellGraphNode::Word => return None,
        crate::lower::CellGraphNode::Record { refs, .. } => {
            for &(offset, width, child) in refs {
                let child_offset = cell_graph_read_slot(bytes, offset as usize, width)?;
                visit(offset as usize, width, child, child_offset)?;
            }
        }
        crate::lower::CellGraphNode::Finite { variants, .. } => {
            let tag = cell_graph_read_slot(bytes, 0, crate::composite::SlotWidth::W32)? as u32;
            let refs = variants
                .iter()
                .find(|(discriminant, _)| *discriminant == tag)
                .map(|(_, refs)| refs)?;
            for &(offset, width, child) in refs {
                let child_offset = cell_graph_read_slot(bytes, offset as usize, width)?;
                visit(offset as usize, width, child, child_offset)?;
            }
        }
        crate::lower::CellGraphNode::Lanes {
            count,
            stride_bytes,
            element,
        } => {
            if matches!(
                shape.nodes.get(*element)?,
                crate::lower::CellGraphNode::Word
            ) {
                return Some(());
            } else {
                if usize::try_from(*count).ok()? > CALL_REGION_GRAPH_COPY_CAP_NODES {
                    return None;
                }
                for lane in 0..*count {
                    let offset = lane.saturating_mul(*stride_bytes) as usize;
                    let width = crate::composite::SlotWidth::W64;
                    let child_offset = cell_graph_read_slot(bytes, offset, width)?;
                    visit(offset, width, *element, child_offset)?;
                }
            }
        }
    }
    Some(())
}

/// Clone only cells in the callee's post-mark graph that are reachable from
/// its result, then discard the rest of the call region. Caller-owned tails
/// stay shared, which makes recursive list results bounded by their actual
/// newly-created nodes instead of every temporary in the activation.
extern "C" fn host_cell_rebase_graph(root: u64, mark: u64, shape_id: u64, site: u64) -> u64 {
    let Some(shape_id) = u32::try_from(shape_id).ok() else {
        return root;
    };
    let shapes = JIT_ARENA_GRAPH_SHAPES.get_or_init(|| std::sync::Mutex::new(BTreeMap::new()));
    let Some(shape) = shapes
        .lock()
        .ok()
        .and_then(|shapes| shapes.get(&shape_id).cloned())
    else {
        return root;
    };
    let (Some(root), Some(mark), Ok(site)) = (
        usize::try_from(root).ok(),
        usize::try_from(mark).ok(),
        u32::try_from(site),
    ) else {
        return root as u64;
    };
    if root < mark {
        host_cell_reset(mark as u64);
        return root as u64;
    }

    let result = with_jit_arena(|arena| -> Option<(u64, usize, Vec<(usize, usize)>)> {
        let old_len = arena.len();
        if mark > old_len {
            return None;
        }
        let mut snapshots = Vec::<JitGraphCellSnapshot>::new();
        let mut snapshot_storage = Vec::<u8>::new();
        let mut edges = Vec::<(usize, usize, crate::composite::SlotWidth, usize, usize)>::new();
        let mut visited = std::collections::HashSet::<(usize, usize)>::new();
        let mut pending = vec![(root, shape.root)];
        let mut snapshot_bytes = 0usize;
        while let Some((source_offset, shape_node)) = pending.pop() {
            if source_offset < mark {
                continue;
            }
            let key = (source_offset, shape_node);
            if visited.contains(&key) {
                continue;
            }
            if snapshots.len() >= CALL_REGION_GRAPH_COPY_CAP_NODES {
                return None;
            }
            let node = shape.nodes.get(shape_node)?;
            let bytes_len = cell_graph_node_bytes(node)?;
            let end = source_offset.checked_add(bytes_len)?;
            snapshots.try_reserve(1).ok()?;
            let bytes_start = snapshot_storage.len();
            snapshot_storage.try_reserve(bytes_len).ok()?;
            snapshot_storage.extend_from_slice(arena.get(source_offset..end)?);
            let bytes_range = bytes_start..snapshot_storage.len();
            let bytes = snapshot_storage.get(bytes_range.clone())?;
            snapshot_bytes = snapshot_bytes.checked_add(bytes_len)?;
            if snapshot_bytes > CALL_REGION_GRAPH_COPY_CAP_BYTES {
                return None;
            }
            let snapshot_index = snapshots.len();
            visited.try_reserve(1).ok()?;
            visited.insert(key);
            cell_graph_for_each_child_ref(
                &shape,
                shape_node,
                bytes,
                |offset, width, child, child_offset| {
                    let child_offset = usize::try_from(child_offset).ok()?;
                    if child_offset >= mark {
                        if child_offset >= old_len {
                            return None;
                        }
                        if edges.len() >= CALL_REGION_GRAPH_COPY_CAP_EDGES {
                            return None;
                        }
                        edges.try_reserve(1).ok()?;
                        pending.try_reserve(1).ok()?;
                        pending.push((child_offset, child));
                        edges.push((snapshot_index, offset, width, child, child_offset));
                    }
                    Some(())
                },
            )?;
            snapshots.push(JitGraphCellSnapshot {
                source_offset,
                shape_node,
                bytes: bytes_range,
            });
        }
        if snapshots.is_empty() {
            return None;
        }

        let mut final_cursor = mark;
        let mut destinations = std::collections::HashMap::<(usize, usize), usize>::new();
        destinations.try_reserve(snapshots.len()).ok()?;
        let mut placements = Vec::new();
        placements.try_reserve(snapshots.len()).ok()?;
        let mut spans = Vec::new();
        spans.try_reserve(snapshots.len()).ok()?;
        for snapshot in &snapshots {
            let start = final_cursor.checked_add(7)? & !7;
            if snapshot.bytes.start > snapshot.bytes.end
                || snapshot.bytes.end > snapshot_storage.len()
            {
                return None;
            }
            let bytes_len = snapshot.bytes.end.checked_sub(snapshot.bytes.start)?;
            let end = start.checked_add(bytes_len)?;
            if end > CRANELIFT_ARENA_BYTES as usize {
                return None;
            }
            destinations.insert((snapshot.source_offset, snapshot.shape_node), start);
            placements.push((start, end));
            final_cursor = end;
        }

        // Complete all pointer rebasing before changing the arena. If a graph
        // descriptor or offset is malformed, the caller safely retains the
        // original region instead of observing a partially truncated arena.
        for (snapshot_index, offset, width, child_shape, child_offset) in edges {
            if child_offset < mark {
                continue;
            }
            let child_destination = *destinations.get(&(child_offset, child_shape))?;
            let snapshot = snapshots.get(snapshot_index)?;
            cell_graph_write_slot(
                snapshot_storage.get_mut(snapshot.bytes.clone())?,
                offset,
                width,
                child_destination as u64,
            )?;
        }
        let new_root = *destinations.get(&(root, shape.root))? as u64;
        if final_cursor > CRANELIFT_ARENA_BYTES as usize {
            return None;
        }
        // Reserve any alignment slop before truncation so the mutation below
        // cannot fail while extending the Vec.
        arena
            .try_reserve(final_cursor.saturating_sub(arena.len()))
            .ok()?;

        arena.truncate(mark);
        for (snapshot, (start, end)) in snapshots.iter().zip(placements) {
            arena.resize(start, 0);
            arena.extend_from_slice(&snapshot_storage[snapshot.bytes.clone()]);
            spans.push((start, end));
        }
        let reclaimed = old_len.saturating_sub(mark);
        if cfg!(test) || JIT_ARENA_TELEMETRY_ENABLED.load(std::sync::atomic::Ordering::Relaxed) {
            JIT_ARENA_RESET_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            JIT_ARENA_RECLAIMED_BYTES
                .fetch_add(reclaimed as u64, std::sync::atomic::Ordering::Relaxed);
            JIT_ARENA_ALLOCATED_BYTES
                .fetch_add(snapshot_bytes as u64, std::sync::atomic::Ordering::Relaxed);
            JIT_ARENA_PEAK_BYTES.fetch_max(final_cursor, std::sync::atomic::Ordering::Relaxed);
        }
        Some((new_root, reclaimed, spans))
    });

    let Some((new_root, _, spans)) = result else {
        return root as u64;
    };
    reset_jit_arena_site_profile(mark);
    for (start, end) in spans {
        record_jit_arena_site_allocation(start, end, site);
    }
    new_root
}

fn slot_range(arena_len: usize, at: u64, width: usize) -> Option<std::ops::Range<usize>> {
    // Wraparound-safe bounds check: `at + width` overflows for sentinel
    // addresses (notably the u64::MAX allocation-failure sentinel), which
    // previously bypassed the guard and aborted the backend instead of
    // taking the deliberate out-of-bounds path.
    let at = usize::try_from(at).ok()?;
    let end = at.checked_add(width)?;
    if end <= arena_len {
        Some(at..end)
    } else {
        None
    }
}

/// Flag a wild slot access with its offset/width/image detail. A preceding
/// allocation-cap exhaustion keeps its better diagnosis: the first
/// attributed cause wins.
fn flag_slot_oob(arena_len: usize, at: u64, width: usize) {
    JIT_OOB.store(true, std::sync::atomic::Ordering::Relaxed);
    if !JIT_EXHAUSTED.load(std::sync::atomic::Ordering::Relaxed) {
        record_jit_diagnosis(format!(
            "cranelift JIT cell access outside the canonical arena: {width}-byte access at offset {at}, image length {arena_len} byte(s)"
        ));
    }
}

extern "C" fn host_cell_cursor() -> u64 {
    with_jit_arena(|arena| arena.len() as u64)
}

/// Rewind only to a cursor captured by the current call frame. Generated
/// code preserves any cell-valued result that escapes the frame before this
/// callback runs; caller-owned cells always precede the mark.
extern "C" fn host_cell_reset(mark: u64) {
    let mark = usize::try_from(mark).ok();
    let reset = with_jit_arena(|arena| match mark {
        Some(mark) if mark <= arena.len() => {
            if cfg!(test) || JIT_ARENA_TELEMETRY_ENABLED.load(std::sync::atomic::Ordering::Relaxed)
            {
                let reclaimed = arena.len() - mark;
                JIT_ARENA_RESET_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                JIT_ARENA_RECLAIMED_BYTES
                    .fetch_add(reclaimed as u64, std::sync::atomic::Ordering::Relaxed);
            }
            arena.truncate(mark);
            true
        }
        _ => {
            flag_slot_oob(arena.len(), mark.unwrap_or(usize::MAX) as u64, 0);
            false
        }
    });
    if reset && JIT_ARENA_SITE_PROFILE_ENABLED.load(std::sync::atomic::Ordering::Relaxed) {
        reset_jit_arena_site_profile(mark.expect("valid reset mark"));
    }
}

extern "C" fn host_slot_store32(at: u64, value: u64) {
    with_jit_arena(|arena| {
        if let Some(range) = slot_range(arena.len(), at, 4) {
            arena[range].copy_from_slice(&(value as u32).to_le_bytes());
        } else {
            flag_slot_oob(arena.len(), at, 4);
        }
    });
}

extern "C" fn host_slot_store64(at: u64, value: u64) {
    with_jit_arena(|arena| {
        if let Some(range) = slot_range(arena.len(), at, 8) {
            arena[range].copy_from_slice(&value.to_le_bytes());
        } else {
            flag_slot_oob(arena.len(), at, 8);
        }
    });
}

extern "C" fn host_slot_load32(at: u64) -> u64 {
    with_jit_arena(|arena| {
        if let Some(range) = slot_range(arena.len(), at, 4) {
            u32::from_le_bytes(arena[range].try_into().unwrap()) as u64
        } else {
            flag_slot_oob(arena.len(), at, 4);
            0
        }
    })
}

extern "C" fn host_slot_load64(at: u64) -> u64 {
    with_jit_arena(|arena| {
        if let Some(range) = slot_range(arena.len(), at, 8) {
            u64::from_le_bytes(arena[range].try_into().unwrap())
        } else {
            flag_slot_oob(arena.len(), at, 8);
            0
        }
    })
}

/// Whether the scalar module manipulates canonical cells.
fn module_uses_cells(module: &ScalarModule) -> bool {
    crate::support::scalar_module_uses_cells(module)
}

/// Marshal one request into JIT-callable 64-bit arguments plus the canonical
/// arena image that must be installed before the call.
fn jit_boundary_arguments(
    payload: &CraneliftPayload,
    input_contracts: &[mncs_model::BackendValueContract],
    output_contract: Option<&mncs_model::BackendValueContract>,
    composite_contracts: &std::collections::BTreeMap<String, mncs_model::BackendValueContract>,
    request: &ExecutionRequest,
) -> Result<(Vec<i64>, Option<Vec<u8>>), String> {
    let names = function_names(&payload.program, &payload.ssa);
    let lowered = lower_to_scalar(&payload.program, &payload.ssa, &names);
    let uses_cells = crate::support::scalar_module_uses_cells(&lowered);
    jit_boundary_arguments_for_request(
        uses_cells,
        input_contracts,
        output_contract,
        composite_contracts,
        request,
    )
}

fn jit_boundary_arguments_for_request(
    uses_cells: bool,
    input_contracts: &[mncs_model::BackendValueContract],
    output_contract: Option<&mncs_model::BackendValueContract>,
    composite_contracts: &std::collections::BTreeMap<String, mncs_model::BackendValueContract>,
    request: &ExecutionRequest,
) -> Result<(Vec<i64>, Option<Vec<u8>>), String> {
    // Arity gate (P-006): a request whose argument count disagrees with
    // the entrypoint value contract must fail closed here, before any
    // raw trampoline dispatch. Without this check the scalar path calls
    // the compiled N-argument function through a wrong-arity pointer
    // type, which kills the compiler process (SIGSEGV) instead of
    // refusing. Same message as the C11/LLVM gates.
    if request.arguments.len() != input_contracts.len() {
        return Err(format!(
            "backend request violates the language-owned value contract: expected {} argument(s), received {}",
            input_contracts.len(),
            request.arguments.len()
        ));
    }
    let needs_call_file = uses_cells
        || request
            .arguments
            .iter()
            .any(crate::support::value_uses_call_file)
        || input_contracts
            .iter()
            .any(crate::support::contract_uses_call_file)
        || output_contract.is_some_and(crate::support::contract_uses_call_file);
    if !needs_call_file {
        // Historical scalar protocol: decimal argv strings. Words carry
        // the full u64 range (`18446744073709551615` for u64::MAX), which
        // does not parse as i64, so round-trip through i128 and keep the
        // low 64 bits (bit-exact for every value the ABI can carry,
        // including negative words for signed arguments). Float words
        // parse as binary64 and cross bit-carried, exactly like every
        // other float cell in the JIT.
        let raw_args = argv_from_request(request)?
            .iter()
            .enumerate()
            .map(|(index, arg)| {
                if input_contracts
                    .get(index)
                    .is_some_and(crate::support::contract_is_float)
                {
                    arg.parse::<f64>()
                        .map(|value| value.to_bits() as i64)
                        .map_err(|error| error.to_string())
                } else {
                    arg.parse::<i128>()
                        .map(|value| value as i64)
                        .map_err(|error| error.to_string())
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        return Ok((raw_args, None));
    }
    // Same entry validation as the call-file path (WEB-P-011): recursive
    // name-based resolution with expected-vs-received detail.
    for (index, value) in request.arguments.iter().enumerate() {
        if let Some(contract) = input_contracts.get(index) {
            crate::support::check_contract_value(
                contract,
                value,
                composite_contracts,
                &format!("argument {index}"),
            )?;
        }
    }
    let mut writer = crate::composite::ArenaWriter::new(composite_contracts.clone());
    let mut raw_args = Vec::new();
    for (index, value) in request.arguments.iter().enumerate() {
        match writer.encode_argument_with_contract(value, input_contracts.get(index))? {
            crate::composite::BoundaryValue::Bits(bits) => raw_args.push(bits as i64),
            crate::composite::BoundaryValue::Cell(root) => raw_args.push(root as i64),
        }
    }
    Ok((raw_args, Some(writer.into_image())))
}

/// Decode the returned value while borrowing the in-process arena.
fn decode_jit_observation(
    output_contract: Option<&mncs_model::BackendValueContract>,
    status: ExecutionStatus,
    value: i128,
    installed: bool,
    composite_contracts: &BTreeMap<String, mncs_model::BackendValueContract>,
) -> Result<Vec<mncs_model::ExecutionValue>, String> {
    if !installed {
        return crate::support::decode_native_observation_bytes(
            output_contract,
            status,
            value,
            None,
            composite_contracts,
        );
    }
    with_jit_arena(|arena| {
        crate::support::decode_native_observation_bytes(
            output_contract,
            status,
            value,
            (!arena.is_empty()).then_some(arena.as_slice()),
            composite_contracts,
        )
    })
}

#[cfg(test)]
fn jit_scalar(
    scalar: &ScalarModule,
    function_name: &str,
    raw_args: &[i64],
    entry_depth: i64,
) -> Result<(ExecutionStatus, i128), String> {
    let mut session = JitSession::new(scalar, &BTreeMap::new())?;
    session.call(function_name, raw_args, entry_depth)
}

fn call_result_copy_shapes(
    program: &Program,
    ssa: &SsaModule,
    names: &[String],
) -> BTreeMap<String, crate::lower::CopyShape> {
    ssa.functions
        .iter()
        .enumerate()
        .filter_map(|(index, function)| {
            let output = function.outputs.first()?;
            let name = names.get(index)?;
            let shape = crate::lower::cell_copy_shape_for_ty(program, &output.ty)?;
            (crate::lower::flatten_words(&shape) <= CALL_REGION_COPY_WORD_CAP)
                .then(|| (crate::support::c_symbol(name), shape))
        })
        .collect()
}

fn call_result_graph_shapes(
    program: &Program,
    ssa: &SsaModule,
    names: &[String],
    copy_shapes: &BTreeMap<String, crate::lower::CopyShape>,
) -> BTreeMap<String, u32> {
    ssa.functions
        .iter()
        .enumerate()
        .filter_map(|(index, function)| {
            let output = function.outputs.first()?;
            let name = names.get(index)?;
            let symbol = crate::support::c_symbol(name);
            if copy_shapes.contains_key(&symbol) {
                return None;
            }
            let shape = crate::lower::cell_graph_shape_for_ty(program, &output.ty)?;
            Some((symbol, register_jit_arena_graph_shape(shape)))
        })
        .collect()
}

struct JitSession {
    module: cranelift_jit::JITModule,
    declared: BTreeMap<String, cranelift_module::FuncId>,
    host_trampolines: BTreeMap<String, cranelift_module::FuncId>,
}

impl JitSession {
    #[cfg(test)]
    fn new(
        scalar: &ScalarModule,
        call_copy_shapes: &BTreeMap<String, crate::lower::CopyShape>,
    ) -> Result<Self, String> {
        Self::new_with_loop_regions(scalar, call_copy_shapes, &BTreeMap::new())
    }

    #[cfg(test)]
    fn new_with_loop_regions(
        scalar: &ScalarModule,
        call_copy_shapes: &BTreeMap<String, crate::lower::CopyShape>,
        loop_region_plans: &BTreeMap<String, CraneliftLoopRegionPlan>,
    ) -> Result<Self, String> {
        Self::new_with_loop_regions_and_sequence_reuse(
            scalar,
            call_copy_shapes,
            loop_region_plans,
            true,
        )
    }

    fn new_with_loop_regions_and_graph_shapes(
        scalar: &ScalarModule,
        call_copy_shapes: &BTreeMap<String, crate::lower::CopyShape>,
        loop_region_plans: &BTreeMap<String, CraneliftLoopRegionPlan>,
        call_graph_shapes: &BTreeMap<String, u32>,
    ) -> Result<Self, String> {
        Self::new_with_loop_regions_and_sequence_reuse_and_graph_shapes(
            scalar,
            call_copy_shapes,
            loop_region_plans,
            true,
            call_graph_shapes,
        )
    }

    #[cfg(test)]
    fn new_with_loop_regions_and_sequence_reuse(
        scalar: &ScalarModule,
        call_copy_shapes: &BTreeMap<String, crate::lower::CopyShape>,
        loop_region_plans: &BTreeMap<String, CraneliftLoopRegionPlan>,
        reuse_owned_sequence_replacements: bool,
    ) -> Result<Self, String> {
        Self::new_with_loop_regions_and_sequence_reuse_and_graph_shapes(
            scalar,
            call_copy_shapes,
            loop_region_plans,
            reuse_owned_sequence_replacements,
            &BTreeMap::new(),
        )
    }

    fn new_with_loop_regions_and_sequence_reuse_and_graph_shapes(
        scalar: &ScalarModule,
        call_copy_shapes: &BTreeMap<String, crate::lower::CopyShape>,
        loop_region_plans: &BTreeMap<String, CraneliftLoopRegionPlan>,
        reuse_owned_sequence_replacements: bool,
        call_graph_shapes: &BTreeMap<String, u32>,
    ) -> Result<Self, String> {
        use cranelift_jit::{JITBuilder, JITModule};

        let isa = host_isa()?;
        let mut jit_builder = JITBuilder::with_isa(isa, cranelift_module::default_libcall_names());
        if module_uses_trig(scalar) {
            jit_builder.symbol("sin", mncs_sin_shim as *const u8);
            jit_builder.symbol("cos", mncs_cos_shim as *const u8);
        }
        if module_uses_cells(scalar) {
            jit_builder.symbol("mncs_cell_alloc", host_cell_alloc as *const u8);
            jit_builder.symbol(
                "mncs_cell_alloc_profiled",
                host_cell_alloc_profiled as *const u8,
            );
            jit_builder.symbol("mncs_cell_cursor", host_cell_cursor as *const u8);
            jit_builder.symbol("mncs_cell_reset", host_cell_reset as *const u8);
            jit_builder.symbol(
                "mncs_cell_rebase_graph",
                host_cell_rebase_graph as *const u8,
            );
            jit_builder.symbol("mncs_slot_store32", host_slot_store32 as *const u8);
            jit_builder.symbol("mncs_slot_store64", host_slot_store64 as *const u8);
            jit_builder.symbol("mncs_slot_load32", host_slot_load32 as *const u8);
            jit_builder.symbol("mncs_slot_load64", host_slot_load64 as *const u8);
        }
        let mut module = JITModule::new(jit_builder);
        let declared = declare_and_build(
            &mut module,
            scalar,
            call_copy_shapes,
            loop_region_plans,
            true,
            reuse_owned_sequence_replacements,
            std::env::var_os("MNCS_CRANELIFT_ARENA_SITE_PROFILE").is_some(),
            call_graph_shapes,
        )?;
        let host_trampolines = declare_host_trampolines(&mut module, scalar, &declared)?;
        module
            .finalize_definitions()
            .map_err(|error| error.to_string())?;
        Ok(Self {
            module,
            declared,
            host_trampolines,
        })
    }

    /// Call one finalized export. `entry_depth` seeds RFC 0047 call-depth
    /// fuel: zero for the full model cap, or `MAX - budget` when the
    /// execution request carries an explicit budget (see
    /// `support::depth_seed_for_request`), so budgeted fuel matches the
    /// reference interpreters activation-for-activation.
    fn call(
        &mut self,
        function_name: &str,
        raw_args: &[i64],
        entry_depth: i64,
    ) -> Result<(ExecutionStatus, i128), String> {
        let arena_telemetry = std::env::var_os("MNCS_CRANELIFT_ARENA_TELEMETRY").is_some();
        let arena_site_profile = std::env::var_os("MNCS_CRANELIFT_ARENA_SITE_PROFILE").is_some();
        if arena_telemetry {
            JIT_ARENA_PEAK_BYTES.store(0, std::sync::atomic::Ordering::Relaxed);
            JIT_ARENA_ALLOCATED_BYTES.store(0, std::sync::atomic::Ordering::Relaxed);
            JIT_ARENA_RESET_COUNT.store(0, std::sync::atomic::Ordering::Relaxed);
            JIT_ARENA_RECLAIMED_BYTES.store(0, std::sync::atomic::Ordering::Relaxed);
            JIT_ARENA_TELEMETRY_ENABLED.store(true, std::sync::atomic::Ordering::Relaxed);
            with_jit_arena(|arena| {
                JIT_ARENA_PEAK_BYTES.fetch_max(arena.len(), std::sync::atomic::Ordering::Relaxed);
            });
        }
        if arena_site_profile {
            if let Ok(mut spans) = JIT_ARENA_SITE_SPANS.lock() {
                spans.clear();
            }
            JIT_ARENA_SITE_PROFILE_ENABLED.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        // Module symbols follow the native-symbol rule (`fn main` is
        // defined as `mncs_main`); the request carries the MNCS name.
        let symbol = crate::support::c_symbol(function_name);
        let func_id = self
            .declared
            .get(&symbol)
            .copied()
            .ok_or_else(|| "requested Cranelift export is missing".to_owned())?;
        let ptr = self.module.get_finalized_function(func_id);
        let mut status: i32 = 2;
        let mut value: i64 = 0;
        unsafe {
            match raw_args.len() {
                // RFC 0047 §5: every direct host entry seeds call-depth fuel
                // via the trailing hidden parameter; the callee prologue
                // enforces MODEL_MAX_CALL_DEPTH from there.
                0 => {
                    let f: extern "C" fn(*mut i32, *mut i64, i64) = std::mem::transmute(ptr);
                    f(&mut status, &mut value, entry_depth);
                }
                1 => {
                    let f: extern "C" fn(i64, *mut i32, *mut i64, i64) = std::mem::transmute(ptr);
                    f(raw_args[0], &mut status, &mut value, entry_depth);
                }
                2 => {
                    let f: extern "C" fn(i64, i64, *mut i32, *mut i64, i64) =
                        std::mem::transmute(ptr);
                    f(
                        raw_args[0],
                        raw_args[1],
                        &mut status,
                        &mut value,
                        entry_depth,
                    );
                }
                3 => {
                    let f: extern "C" fn(i64, i64, i64, *mut i32, *mut i64, i64) =
                        std::mem::transmute(ptr);
                    f(
                        raw_args[0],
                        raw_args[1],
                        raw_args[2],
                        &mut status,
                        &mut value,
                        entry_depth,
                    );
                }
                4 => {
                    let f: extern "C" fn(i64, i64, i64, i64, *mut i32, *mut i64, i64) =
                        std::mem::transmute(ptr);
                    f(
                        raw_args[0],
                        raw_args[1],
                        raw_args[2],
                        raw_args[3],
                        &mut status,
                        &mut value,
                        entry_depth,
                    );
                }
                5 => {
                    let f: extern "C" fn(i64, i64, i64, i64, i64, *mut i32, *mut i64, i64) =
                        std::mem::transmute(ptr);
                    f(
                        raw_args[0],
                        raw_args[1],
                        raw_args[2],
                        raw_args[3],
                        raw_args[4],
                        &mut status,
                        &mut value,
                        entry_depth,
                    );
                }
                6 => {
                    let f: extern "C" fn(i64, i64, i64, i64, i64, i64, *mut i32, *mut i64, i64) =
                        std::mem::transmute(ptr);
                    f(
                        raw_args[0],
                        raw_args[1],
                        raw_args[2],
                        raw_args[3],
                        raw_args[4],
                        raw_args[5],
                        &mut status,
                        &mut value,
                        entry_depth,
                    );
                }
                _ => {
                    let trampoline_id =
                        self.host_trampolines.get(&symbol).copied().ok_or_else(|| {
                            "requested Cranelift host trampoline is missing".to_owned()
                        })?;
                    let trampoline = self.module.get_finalized_function(trampoline_id);
                    // The generated wrapper loads the complete argument vector from
                    // caller-owned memory and then invokes the original typed scalar
                    // export. This keeps the host ABI bounded to three pointer-sized
                    // values without imposing an accidental six-argument language limit.
                    // The seed rides a fourth word so wide exports honor the same
                    // request budget as direct calls.
                    let f: extern "C" fn(*const i64, *mut i32, *mut i64, i64) =
                        std::mem::transmute(trampoline);
                    f(raw_args.as_ptr(), &mut status, &mut value, entry_depth);
                }
            }
        }
        if arena_telemetry {
            let final_bytes = with_jit_arena(|arena| arena.len());
            let peak_bytes = JIT_ARENA_PEAK_BYTES.load(std::sync::atomic::Ordering::Relaxed);
            let allocated_bytes =
                JIT_ARENA_ALLOCATED_BYTES.load(std::sync::atomic::Ordering::Relaxed);
            let reclaimed_bytes =
                JIT_ARENA_RECLAIMED_BYTES.load(std::sync::atomic::Ordering::Relaxed);
            let resets = JIT_ARENA_RESET_COUNT.load(std::sync::atomic::Ordering::Relaxed);
            JIT_ARENA_TELEMETRY_ENABLED.store(false, std::sync::atomic::Ordering::Relaxed);
            eprintln!(
                "MNCS_CRANELIFT_ARENA_TELEMETRY export={symbol} peak_live_bytes={peak_bytes} allocated_bytes={allocated_bytes} reclaimed_bytes={reclaimed_bytes} resets={resets} final_bytes={final_bytes} arena_cap_bytes={CRANELIFT_ARENA_BYTES}"
            );
        }
        if arena_site_profile {
            JIT_ARENA_SITE_PROFILE_ENABLED.store(false, std::sync::atomic::Ordering::Relaxed);
            eprintln!(
                "MNCS_CRANELIFT_ARENA_SITE_PROFILE export={symbol} {}",
                jit_arena_site_profile_report()
            );
        }
        // Native status protocol: 0 is returned, 3 is call-depth fuel
        // exhaustion (RFC 0047 §5, matching the reference interpreters'
        // BudgetExhausted), and 1 (plus the 2 initializer, which the callee
        // always overwrites) is generic runtime failure. Exhaustion must
        // never collapse into RuntimeFailure: the codes are observably
        // distinct by backend agreement tests.
        match status {
            0 => Ok((ExecutionStatus::Returned, i128::from(value))),
            3 => Ok((ExecutionStatus::BudgetExhausted, 0)),
            _ => Ok((ExecutionStatus::RuntimeFailure, 0)),
        }
    }
}

/// Generate a host-call wrapper for every scalar export. The wrapper is a
/// backend-private ABI adapter: it receives one pointer to a contiguous array
/// of 64-bit argument cells plus the status/value out pointers, loads exactly
/// the number of cells required by the selected export, and calls the normal
/// scalar function. Language-level arity therefore remains independent from
/// the number of Rust function-pointer arguments we can spell in this source.
fn declare_host_trampolines<M>(
    module: &mut M,
    scalar: &ScalarModule,
    declared: &BTreeMap<String, cranelift_module::FuncId>,
) -> Result<BTreeMap<String, cranelift_module::FuncId>, String>
where
    M: cranelift_module::Module,
{
    use cranelift_codegen::ir::{AbiParam, InstBuilder, MemFlagsData, types};
    use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
    use cranelift_module::{Linkage, Module};

    let mut trampolines = BTreeMap::new();
    for (index, function) in scalar.functions.iter().enumerate() {
        let name = format!("__mncs_host_trampoline_{index}");
        let mut signature = module.make_signature();
        signature.params.push(AbiParam::new(types::I64)); // argument buffer
        signature.params.push(AbiParam::new(types::I64)); // status out pointer
        signature.params.push(AbiParam::new(types::I64)); // value out pointer
        signature.params.push(AbiParam::new(types::I64)); // entry depth seed
        let id = module
            .declare_function(&name, Linkage::Local, &signature)
            .map_err(|error| error.to_string())?;
        trampolines.insert(function.export_name.clone(), id);

        let mut context = module.make_context();
        context.func.signature.params.clear();
        context
            .func
            .signature
            .params
            .extend(signature.params.clone());
        let target =
            module.declare_func_in_func(declared[&function.export_name], &mut context.func);
        let mut function_context = FunctionBuilderContext::new();
        {
            let mut builder = FunctionBuilder::new(&mut context.func, &mut function_context);
            let trusted_flags = MemFlagsData::trusted();
            let entry = builder.create_block();
            builder.append_block_params_for_function_params(entry);
            builder.switch_to_block(entry);
            let parameters = builder.block_params(entry).to_vec();
            let argument_buffer = parameters[0];
            let status_ptr = parameters[1];
            let value_ptr = parameters[2];
            let entry_seed = parameters[3];
            let mut arguments = Vec::with_capacity(function.params.len() + 2);
            for argument_index in 0..function.params.len() {
                arguments.push(builder.ins().load(
                    types::I64,
                    trusted_flags,
                    argument_buffer,
                    (argument_index * std::mem::size_of::<i64>()) as i32,
                ));
            }
            arguments.push(status_ptr);
            arguments.push(value_ptr);
            // RFC 0047 §5: host entry seeds call-depth fuel from the
            // request budget (via the fourth trampoline word); every
            // same-module call adds one from there.
            arguments.push(entry_seed);
            builder.ins().call(target, &arguments);
            builder.ins().return_(&[]);
            builder.seal_all_blocks();
            builder.finalize(module.target_config());
        }
        module
            .define_function(id, &mut context)
            .map_err(|error| error.to_string())?;
        module.clear_context(&mut context);
    }
    Ok(trampolines)
}

/// A stateful trace session keeps the validated Cranelift payload and its
/// finalized host module alive across transitions. The logical state still
/// belongs to the language-owned stateful runner; this object only amortizes
/// backend setup and preserves the physical artifact boundary.
pub struct CraneliftStatefulSession {
    artifact: Arc<mncs_model::BackendArtifact>,
    scalar: ScalarModule,
    jit: JitSession,
}

pub fn prepare_stateful_session(
    artifact: Arc<mncs_model::BackendArtifact>,
) -> Result<CraneliftStatefulSession, String> {
    crate::support::backend_matches_identity(
        artifact.as_ref(),
        &cranelift_backend(),
        CRANELIFT_ARTIFACT_KIND,
    )
    .map_err(|reason| reason.to_owned())?;
    let bytes = artifact.bytes().map_err(|reason| reason.to_owned())?;
    mncs_model::record_counter("artifact_decode");
    let payload: CraneliftPayload = serde_json::from_slice(&bytes)
        .map_err(|error| format!("invalid Cranelift payload: {error}"))?;
    let names = function_names(&payload.program, &payload.ssa);
    let scalar = lower_to_scalar(&payload.program, &payload.ssa, &names);
    if !scalar.unsupported.is_empty() {
        return Err(format!(
            "Cranelift payload lowers to unsupported scalar operations: {}",
            scalar.unsupported.join("; ")
        ));
    }
    if scalar.functions.is_empty() {
        return Err("Cranelift payload lowers to an empty scalar module".to_owned());
    }
    if emit_clif(&scalar) != payload.clif {
        return Err(
            "Cranelift CLIF identity does not match the selected SSA in the payload".to_owned(),
        );
    }
    let copy_shapes = call_result_copy_shapes(&payload.program, &payload.ssa, &names);
    let graph_shapes =
        call_result_graph_shapes(&payload.program, &payload.ssa, &names, &copy_shapes);
    let loop_regions = cranelift_loop_region_plans(&payload.program, &payload.ssa, &names, &scalar);
    let jit = JitSession::new_with_loop_regions_and_graph_shapes(
        &scalar,
        &copy_shapes,
        &loop_regions,
        &graph_shapes,
    )?;
    Ok(CraneliftStatefulSession {
        artifact,
        scalar,
        jit,
    })
}

impl CraneliftStatefulSession {
    pub fn execute(&mut self, request: &ExecutionRequest) -> BackendExecutionResult {
        let mut result = empty_execution(self.artifact.as_ref(), request);
        // P1-013: a request naming a compiled generic instantiation
        // resolves to the emitted specialization entry; requests without
        // type arguments pass through untouched.
        let (entry_module, entry_function) = match crate::support::resolve_request_entry(
            self.artifact.as_ref(),
            &request.target.module,
            &request.target.function,
            &request.type_arguments,
        ) {
            Ok(entry) => entry,
            Err(reason) => {
                return execution_failure(result, ExecutionStatus::InvalidRequest, reason);
            }
        };
        let Some(contract) = crate::support::entry_value_contract(
            &self.artifact.function_value_contracts,
            &entry_module,
            &entry_function,
        ) else {
            return execution_failure(
                result,
                ExecutionStatus::InvalidRequest,
                "Cranelift execution requires a language-owned function value contract",
            );
        };
        let (raw_args, arena_image) = match jit_boundary_arguments_for_request(
            crate::support::scalar_module_uses_cells(&self.scalar),
            &contract.inputs,
            contract.outputs.first(),
            &self.artifact.composite_value_contracts,
            request,
        ) {
            Ok(outcome) => outcome,
            Err(reason) => {
                return execution_failure(result, ExecutionStatus::InvalidRequest, reason);
            }
        };
        if let Some(image) = &arena_image {
            with_jit_arena(|arena| {
                arena.clear();
                arena.extend_from_slice(image);
            });
        }
        // RFC 0047 §5 uniform fuel (see `execute_cranelift`): the retained
        // module is fuel-agnostic, so each call seeds its own entry depth.
        let entry_depth = match crate::support::depth_seed_for_request(request) {
            Ok(seed) => seed as i64,
            Err(reason) => {
                return execution_failure(result, ExecutionStatus::InvalidRequest, reason);
            }
        };
        clear_jit_failure_state();
        // Trampolines are keyed by module-qualified native symbol
        // (ENG-PRESSURE-0017). Refused entrypoints (P1-B02 admission) fail
        // closed as Unsupported.
        let Some(entry) = crate::support::resolve_entry_export(
            &self.artifact.exports,
            &entry_module,
            &entry_function,
        ) else {
            return execution_failure(
                result,
                ExecutionStatus::Unsupported,
                crate::support::unrealized_entry_reason(&entry_module, &entry_function),
            );
        };
        match self.jit.call(&entry, &raw_args, entry_depth) {
            Ok((status, value)) => {
                // Same attribution as the one-shot path (WEB-P-012):
                // exhaustion reports bytes with BudgetExhausted, wild
                // accesses fail closed, and no observation goes unattributed.
                if JIT_OOB.load(std::sync::atomic::Ordering::Relaxed) {
                    let diagnosis = take_jit_diagnosis();
                    if JIT_EXHAUSTED.load(std::sync::atomic::Ordering::Relaxed) {
                        return execution_failure(
                            result,
                            ExecutionStatus::BudgetExhausted,
                            diagnosis.unwrap_or_else(|| {
                                "MNCS_RSRC_EXHAUSTED cranelift JIT canonical arena exhausted"
                                    .to_owned()
                            }),
                        );
                    }
                    return execution_failure(
                        result,
                        ExecutionStatus::RuntimeFailure,
                        diagnosis.unwrap_or_else(|| {
                            "cranelift JIT cell access exceeded the arena image; failing closed"
                                .to_owned()
                        }),
                    );
                }
                if status != ExecutionStatus::Returned {
                    return execution_failure(
                        result,
                        status,
                        format!("cranelift JIT execution ended with status {status:?}"),
                    );
                }
                result.status = status;
                result.steps = 1;
                match decode_jit_observation(
                    contract.outputs.first(),
                    status,
                    value,
                    arena_image.is_some(),
                    &self.artifact.composite_value_contracts,
                ) {
                    Ok(returned) => {
                        result.returned = returned;
                        result
                    }
                    Err(reason) => {
                        execution_failure(result, ExecutionStatus::InvalidRequest, reason)
                    }
                }
            }
            Err(reason) => execution_failure(result, ExecutionStatus::Unsupported, reason),
        }
    }
}

#[cfg(test)]
mod arena_configuration_tests {
    use super::cranelift_configuration;

    #[test]
    fn jit_arena_capacity_is_bounded_and_advertised() {
        let configuration = cranelift_configuration();
        assert_eq!(
            configuration
                .options
                .get("canonical-cell-arena-bytes")
                .map(String::as_str),
            Some("1073741824")
        );
        assert!(
            configuration
                .assumptions
                .iter()
                .any(|assumption| assumption.contains("bounded 1024 MiB canonical cell arena"))
        );
        assert!(configuration.assumptions.iter().any(|assumption| {
            assumption.contains(
                "eligible internal calls and finite-shaped bounded natural loops rewind temporary cell allocations"
            )
        }));
    }
}

#[cfg(test)]
mod slot_range_tests {
    use super::slot_range;

    #[test]
    fn sentinel_and_wrapping_addresses_never_validate() {
        // The u64::MAX allocation-failure sentinel previously wrapped
        // `at + width` past the bounds check and aborted the backend.
        assert_eq!(slot_range(4_194_224, u64::MAX, 8), None);
        assert_eq!(slot_range(4_194_224, u64::MAX, 4), None);
        // Wrapping near-max address: old code computed end 0 and passed.
        assert_eq!(slot_range(4_194_224, u64::MAX - 7, 8), None);
        // Ordinary out-of-bounds stays out-of-bounds.
        assert_eq!(slot_range(100, 93, 8), None);
        assert_eq!(slot_range(100, 97, 4), None);
    }

    #[test]
    fn in_bounds_ranges_validate_exactly() {
        assert_eq!(slot_range(100, 92, 8), Some(92..100));
        assert_eq!(slot_range(100, 0, 4), Some(0..4));
        assert_eq!(slot_range(0, 0, 4), None);
    }
}

#[cfg(test)]
mod guarded_division_tests {
    use super::*;

    fn div_program() -> Program {
        Program::from_json(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/executable/checked-div.mncs.json"
        )))
        .unwrap()
    }

    /// Where host policy allows JIT executable memory (as on the Linux and
    /// Windows CI hosts), checked division must classify zero divisor and
    /// MIN / -1 as structured runtime failures inside this process instead
    /// of raising SIGFPE against the compiler. Hosts whose policy denies
    /// executable memory skip honestly; their AOT realization is covered by
    /// the backend-family integration tests.
    #[test]
    fn jit_guarded_division_never_traps_the_host_process() {
        let program = div_program();
        let ssa = program.lower_to_ssa().unwrap();
        let names = vec!["checked_div".to_owned(), "checked_mod".to_owned()];
        let scalar = lower_to_scalar(&program, &ssa, &names);
        assert!(scalar.unsupported.is_empty(), "{:?}", scalar.unsupported);
        let cases = [
            ("checked_div", vec![84_i128, 4], true, 21),
            ("checked_div", vec![-84, 4], true, -21),
            ("checked_div", vec![5, 0], false, 0),
            ("checked_div", vec![i64::MIN as i128, -1], false, 0),
            ("checked_mod", vec![10, 3], true, 1),
            ("checked_mod", vec![7, 0], false, 0),
        ];
        for (function, arguments, returns, expected) in cases {
            let raw_args: Vec<i64> = arguments.iter().map(|value| *value as i64).collect();
            let outcome = jit_scalar(&scalar, function, &raw_args, 0);
            match outcome {
                Err(reason)
                    if reason.contains("readable+executable")
                        || reason.contains("executable memory") =>
                {
                    // JIT denied by host policy; AOT conformance covers it.
                }
                Err(reason) => panic!("unexpected JIT failure: {reason}"),
                Ok((status, value)) => {
                    if returns {
                        assert_eq!(status, ExecutionStatus::Returned);
                        assert_eq!(value, expected);
                    } else {
                        assert_eq!(status, ExecutionStatus::RuntimeFailure);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod call_region_tests {
    use super::*;
    use crate::composite::SlotWidth;
    use crate::lower::CopyShape;
    use crate::scalar::{ScalarBlock, ScalarValue};
    use mncs_model::{IntegerType, SemanticId};

    fn id(text: &str) -> SemanticId {
        SemanticId(text.to_owned())
    }

    fn value(name: &str, ty: ScalarTy) -> ScalarValue {
        ScalarValue { id: id(name), ty }
    }

    fn function(
        name: &str,
        params: Vec<ScalarValue>,
        result: ScalarValue,
        insts: Vec<ScalarInst>,
    ) -> ScalarFunction {
        ScalarFunction {
            export_name: name.to_owned(),
            params,
            result: result.clone(),
            blocks: vec![ScalarBlock {
                id: id(&format!("{name}.entry")),
                params: Vec::new(),
                insts,
                term: ScalarTerm::Return { value: result.id },
            }],
            promises: Vec::new(),
            promise_decisions: Vec::new(),
        }
    }

    #[test]
    fn jit_call_regions_reclaim_temporaries_and_rebase_nested_results() {
        let _guard = JIT_CELL_TEST_LOCK.lock().expect("JIT test lock");
        let integer = ScalarTy::Int(IntegerType {
            bits: 64,
            signed: false,
        });

        let make_child = value("make.child", ScalarTy::Cell);
        let make_root = value("make.root", ScalarTy::Cell);
        let forty_two = value("make.forty_two", integer);
        let make = function(
            "mncs_make",
            Vec::new(),
            make_root.clone(),
            vec![
                ScalarInst::Const {
                    dest: forty_two.clone(),
                    value: 42,
                },
                ScalarInst::CellAlloc {
                    dest: make_child.clone(),
                    bytes: 8,
                },
                ScalarInst::CellStore {
                    cell: make_child.id.clone(),
                    byte_offset: 0,
                    width: SlotWidth::W64,
                    value: forty_two.id.clone(),
                },
                ScalarInst::CellAlloc {
                    dest: make_root.clone(),
                    bytes: 8,
                },
                ScalarInst::CellStore {
                    cell: make_root.id.clone(),
                    byte_offset: 0,
                    width: SlotWidth::W64,
                    value: make_child.id.clone(),
                },
            ],
        );

        let identity_arg = value("identity.arg", ScalarTy::Cell);
        let identity = function(
            "mncs_identity",
            vec![identity_arg.clone()],
            identity_arg.clone(),
            Vec::new(),
        );

        let ephemeral_cell = value("ephemeral.cell", ScalarTy::Cell);
        let ephemeral_value = value("ephemeral.value", integer);
        let ephemeral = function(
            "mncs_ephemeral",
            Vec::new(),
            ephemeral_value.clone(),
            vec![
                ScalarInst::CellAlloc {
                    dest: ephemeral_cell,
                    bytes: 64,
                },
                ScalarInst::Const {
                    dest: ephemeral_value.clone(),
                    value: 9,
                },
            ],
        );

        let root = value("main.root", ScalarTy::Cell);
        let aliased_root = value("main.aliased_root", ScalarTy::Cell);
        let child = value("main.child", ScalarTy::Cell);
        let answer = value("main.answer", integer);
        let ignored = value("main.ignored", integer);
        let main = function(
            "mncs_main",
            Vec::new(),
            answer.clone(),
            vec![
                ScalarInst::Call {
                    dest: root.clone(),
                    callee: "mncs_make".to_owned(),
                    args: Vec::new(),
                },
                ScalarInst::Call {
                    dest: aliased_root.clone(),
                    callee: "mncs_identity".to_owned(),
                    args: vec![root.id.clone()],
                },
                ScalarInst::CellLoad {
                    dest: child.clone(),
                    cell: aliased_root.id.clone(),
                    byte_offset: 0,
                    width: SlotWidth::W64,
                },
                ScalarInst::CellLoad {
                    dest: answer.clone(),
                    cell: child.id.clone(),
                    byte_offset: 0,
                    width: SlotWidth::W64,
                },
                ScalarInst::Call {
                    dest: ignored,
                    callee: "mncs_ephemeral".to_owned(),
                    args: Vec::new(),
                },
            ],
        );

        let scalar = ScalarModule {
            functions: vec![make, identity, ephemeral, main],
            unsupported: Vec::new(),
            features: Vec::new(),
            promise_decisions: Vec::new(),
        };
        let nested_shape = CopyShape::Record(vec![(
            SlotWidth::W64,
            CopyShape::Record(vec![(SlotWidth::W64, CopyShape::Word(SlotWidth::W64))]),
        )]);
        let copy_shapes = BTreeMap::from([
            ("mncs_make".to_owned(), nested_shape.clone()),
            ("mncs_identity".to_owned(), nested_shape),
        ]);

        with_jit_arena(|arena| arena.clear());
        clear_jit_failure_state();
        let mut session = JitSession::new(&scalar, &copy_shapes).expect("build JIT");
        let (status, returned) = session
            .call("mncs_main", &[], 0)
            .expect("call generated entry");
        assert_eq!(status, ExecutionStatus::Returned);
        assert_eq!(returned, 42);
        assert_eq!(with_jit_arena(|arena| arena.len()), 16);
        assert!(!JIT_OOB.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!JIT_EXHAUSTED.load(std::sync::atomic::Ordering::Relaxed));

        if let Some(linker) = crate::native::probe_clang().or_else(crate::native::probe_gcc) {
            let object = aot_object_bytes_with_call_regions(&scalar, &copy_shapes, true)
                .expect("emit AOT object with call regions");
            let driver =
                crate::support::process_driver_cell_runtime("mncs_main", &[], None, 0, 4_096);
            let run = crate::native::compile_object_and_run_full(
                "mncs.o",
                &object,
                "driver.c",
                &driver,
                &linker,
                &[],
                None,
            )
            .expect("run AOT call-region canary");
            assert_eq!(run.status, ExecutionStatus::Returned);
            assert_eq!(run.value, 42);
        }
    }

    #[test]
    fn jit_call_regions_preserve_cell_results_passed_to_later_calls() {
        let _guard = JIT_CELL_TEST_LOCK.lock().expect("JIT test lock");
        let integer = ScalarTy::Int(IntegerType {
            bits: 64,
            signed: false,
        });
        let stored = value("call_chain.stored", integer);
        let child_result = value("call_chain.child_result", ScalarTy::Cell);
        let child = function(
            "mncs_call_chain_child",
            Vec::new(),
            child_result.clone(),
            vec![
                ScalarInst::Const {
                    dest: stored.clone(),
                    value: 42,
                },
                ScalarInst::CellAlloc {
                    dest: child_result.clone(),
                    bytes: 8,
                },
                ScalarInst::CellStore {
                    cell: child_result.id.clone(),
                    byte_offset: 0,
                    width: SlotWidth::W64,
                    value: stored.id.clone(),
                },
            ],
        );
        let read_arg = value("call_chain.read_arg", ScalarTy::Cell);
        let read_result = value("call_chain.read_result", integer);
        let read = function(
            "mncs_call_chain_read",
            vec![read_arg.clone()],
            read_result.clone(),
            vec![ScalarInst::CellLoad {
                dest: read_result.clone(),
                cell: read_arg.id,
                byte_offset: 0,
                width: SlotWidth::W64,
            }],
        );
        let live_result = value("call_chain.live_result", ScalarTy::Cell);
        let answer = value("call_chain.answer", integer);
        let caller = ScalarFunction {
            export_name: "mncs_call_chain_caller".to_owned(),
            params: Vec::new(),
            result: answer.clone(),
            blocks: vec![
                ScalarBlock {
                    id: id("call_chain.entry"),
                    params: Vec::new(),
                    insts: vec![ScalarInst::Call {
                        dest: live_result.clone(),
                        callee: "mncs_call_chain_child".to_owned(),
                        args: Vec::new(),
                    }],
                    term: ScalarTerm::Jump {
                        target: id("call_chain.read"),
                        args: Vec::new(),
                    },
                },
                ScalarBlock {
                    id: id("call_chain.read"),
                    params: Vec::new(),
                    insts: vec![ScalarInst::Call {
                        dest: answer.clone(),
                        callee: "mncs_call_chain_read".to_owned(),
                        args: vec![live_result.id],
                    }],
                    term: ScalarTerm::Return {
                        value: answer.id.clone(),
                    },
                },
            ],
            promises: Vec::new(),
            promise_decisions: Vec::new(),
        };
        let scalar = ScalarModule {
            functions: vec![child, read, caller],
            unsupported: Vec::new(),
            features: Vec::new(),
            promise_decisions: Vec::new(),
        };

        with_jit_arena(|arena| arena.clear());
        clear_jit_failure_state();
        let mut session = JitSession::new(&scalar, &BTreeMap::new()).expect("build JIT");
        let (status, returned) = session
            .call("mncs_call_chain_caller", &[], 0)
            .expect("call generated entry");
        assert_eq!(status, ExecutionStatus::Returned);
        assert_eq!(returned, 42);
        assert_eq!(with_jit_arena(|arena| arena.len()), 8);
        assert!(!JIT_OOB.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!JIT_EXHAUSTED.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn jit_call_regions_reclaim_dead_unsupported_cell_results() {
        let _guard = JIT_CELL_TEST_LOCK.lock().expect("JIT test lock");
        let integer = ScalarTy::Int(IntegerType {
            bits: 64,
            signed: false,
        });
        let child_result = value("opaque.child.result", ScalarTy::Cell);
        let child = function(
            "mncs_opaque_child",
            Vec::new(),
            child_result.clone(),
            vec![ScalarInst::CellAlloc {
                dest: child_result,
                bytes: 64,
            }],
        );
        let dead_result = value("discard.dead_result", ScalarTy::Cell);
        let unused_parameter = value("discard.unused_parameter", ScalarTy::Cell);
        let answer = value("discard.answer", integer);
        let caller = ScalarFunction {
            export_name: "mncs_discard_opaque_result".to_owned(),
            params: Vec::new(),
            result: answer.clone(),
            blocks: vec![
                ScalarBlock {
                    id: id("discard.entry"),
                    params: Vec::new(),
                    insts: vec![ScalarInst::Call {
                        dest: dead_result.clone(),
                        callee: "mncs_opaque_child".to_owned(),
                        args: Vec::new(),
                    }],
                    term: ScalarTerm::Jump {
                        target: id("discard.finish"),
                        args: vec![dead_result.id],
                    },
                },
                ScalarBlock {
                    id: id("discard.finish"),
                    params: vec![unused_parameter],
                    insts: vec![ScalarInst::Const {
                        dest: answer.clone(),
                        value: 7,
                    }],
                    term: ScalarTerm::Return {
                        value: answer.id.clone(),
                    },
                },
            ],
            promises: Vec::new(),
            promise_decisions: Vec::new(),
        };
        let scalar = ScalarModule {
            functions: vec![child, caller],
            unsupported: Vec::new(),
            features: Vec::new(),
            promise_decisions: Vec::new(),
        };

        JIT_ARENA_PEAK_BYTES.store(0, std::sync::atomic::Ordering::Relaxed);
        JIT_ARENA_ALLOCATED_BYTES.store(0, std::sync::atomic::Ordering::Relaxed);
        JIT_ARENA_RESET_COUNT.store(0, std::sync::atomic::Ordering::Relaxed);
        JIT_ARENA_RECLAIMED_BYTES.store(0, std::sync::atomic::Ordering::Relaxed);
        clear_jit_failure_state();
        with_jit_arena(|arena| arena.clear());

        let mut session = JitSession::new(&scalar, &BTreeMap::new()).expect("build JIT");
        let (status, returned) = session
            .call("mncs_discard_opaque_result", &[], 0)
            .expect("call generated entry");
        assert_eq!(status, ExecutionStatus::Returned);
        assert_eq!(returned, 7);
        assert_eq!(with_jit_arena(|arena| arena.len()), 0);
        assert_eq!(
            JIT_ARENA_ALLOCATED_BYTES.load(std::sync::atomic::Ordering::Relaxed),
            64
        );
        assert_eq!(
            JIT_ARENA_RECLAIMED_BYTES.load(std::sync::atomic::Ordering::Relaxed),
            64
        );
        assert_eq!(
            JIT_ARENA_RESET_COUNT.load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }

    #[test]
    fn jit_call_regions_preserve_live_unsupported_cell_results() {
        let _guard = JIT_CELL_TEST_LOCK.lock().expect("JIT test lock");
        let integer = ScalarTy::Int(IntegerType {
            bits: 64,
            signed: false,
        });
        let stored = value("opaque.stored", integer);
        let child_result = value("opaque.child.result", ScalarTy::Cell);
        let child = function(
            "mncs_opaque_child_live",
            Vec::new(),
            child_result.clone(),
            vec![
                ScalarInst::Const {
                    dest: stored.clone(),
                    value: 42,
                },
                ScalarInst::CellAlloc {
                    dest: child_result.clone(),
                    bytes: 8,
                },
                ScalarInst::CellStore {
                    cell: child_result.id.clone(),
                    byte_offset: 0,
                    width: SlotWidth::W64,
                    value: stored.id.clone(),
                },
            ],
        );
        let live_result = value("preserve.live_result", ScalarTy::Cell);
        let answer = value("preserve.answer", integer);
        let caller = function(
            "mncs_preserve_opaque_result",
            Vec::new(),
            answer.clone(),
            vec![
                ScalarInst::Call {
                    dest: live_result.clone(),
                    callee: "mncs_opaque_child_live".to_owned(),
                    args: Vec::new(),
                },
                ScalarInst::CellLoad {
                    dest: answer.clone(),
                    cell: live_result.id,
                    byte_offset: 0,
                    width: SlotWidth::W64,
                },
            ],
        );
        let scalar = ScalarModule {
            functions: vec![child, caller],
            unsupported: Vec::new(),
            features: Vec::new(),
            promise_decisions: Vec::new(),
        };

        with_jit_arena(|arena| arena.clear());
        clear_jit_failure_state();
        let mut session = JitSession::new(&scalar, &BTreeMap::new()).expect("build JIT");
        let (status, returned) = session
            .call("mncs_preserve_opaque_result", &[], 0)
            .expect("call generated entry");
        assert_eq!(status, ExecutionStatus::Returned);
        assert_eq!(returned, 42);
        assert_eq!(with_jit_arena(|arena| arena.len()), 8);
        assert!(!JIT_OOB.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!JIT_EXHAUSTED.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn jit_call_regions_reclaim_opaque_results_borrowed_from_the_caller() {
        let _guard = JIT_CELL_TEST_LOCK.lock().expect("JIT test lock");
        let integer = ScalarTy::Int(IntegerType {
            bits: 64,
            signed: false,
        });
        let input = value("borrow.input", ScalarTy::Cell);
        let temporary = value("borrow.temporary", ScalarTy::Cell);
        let child = function(
            "mncs_opaque_alias_child",
            vec![input.clone()],
            input.clone(),
            vec![ScalarInst::CellAlloc {
                dest: temporary,
                bytes: 64,
            }],
        );
        let root = value("borrow.root", ScalarTy::Cell);
        let aliased = value("borrow.aliased", ScalarTy::Cell);
        let forty_two = value("borrow.forty_two", integer);
        let answer = value("borrow.answer", integer);
        let caller = function(
            "mncs_opaque_alias_caller",
            Vec::new(),
            answer.clone(),
            vec![
                ScalarInst::Const {
                    dest: forty_two.clone(),
                    value: 42,
                },
                ScalarInst::CellAlloc {
                    dest: root.clone(),
                    bytes: 8,
                },
                ScalarInst::CellStore {
                    cell: root.id.clone(),
                    byte_offset: 0,
                    width: SlotWidth::W64,
                    value: forty_two.id.clone(),
                },
                ScalarInst::Call {
                    dest: aliased.clone(),
                    callee: "mncs_opaque_alias_child".to_owned(),
                    args: vec![root.id.clone()],
                },
                ScalarInst::CellLoad {
                    dest: answer.clone(),
                    cell: aliased.id,
                    byte_offset: 0,
                    width: SlotWidth::W64,
                },
            ],
        );
        let scalar = ScalarModule {
            functions: vec![child, caller],
            unsupported: Vec::new(),
            features: Vec::new(),
            promise_decisions: Vec::new(),
        };

        JIT_ARENA_PEAK_BYTES.store(0, std::sync::atomic::Ordering::Relaxed);
        JIT_ARENA_ALLOCATED_BYTES.store(0, std::sync::atomic::Ordering::Relaxed);
        JIT_ARENA_RESET_COUNT.store(0, std::sync::atomic::Ordering::Relaxed);
        JIT_ARENA_RECLAIMED_BYTES.store(0, std::sync::atomic::Ordering::Relaxed);
        clear_jit_failure_state();
        with_jit_arena(|arena| arena.clear());
        let mut session = JitSession::new(&scalar, &BTreeMap::new()).expect("build JIT");
        let (status, returned) = session
            .call("mncs_opaque_alias_caller", &[], 0)
            .expect("call generated entry");
        assert_eq!(status, ExecutionStatus::Returned);
        assert_eq!(returned, 42);
        assert_eq!(with_jit_arena(|arena| arena.len()), 8);
        assert_eq!(
            JIT_ARENA_ALLOCATED_BYTES.load(std::sync::atomic::Ordering::Relaxed),
            72
        );
        assert_eq!(
            JIT_ARENA_RECLAIMED_BYTES.load(std::sync::atomic::Ordering::Relaxed),
            64
        );
        assert_eq!(
            JIT_ARENA_RESET_COUNT.load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        assert!(!JIT_OOB.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!JIT_EXHAUSTED.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn recursive_call_region_clone_reclaims_unreachable_cells_and_shares_caller_tail() {
        let _guard = JIT_CELL_TEST_LOCK.lock().expect("JIT test lock");
        JIT_ARENA_ALLOCATED_BYTES.store(0, std::sync::atomic::Ordering::Relaxed);
        JIT_ARENA_RESET_COUNT.store(0, std::sync::atomic::Ordering::Relaxed);
        JIT_ARENA_RECLAIMED_BYTES.store(0, std::sync::atomic::Ordering::Relaxed);
        JIT_ARENA_SITE_PROFILE_ENABLED.store(false, std::sync::atomic::Ordering::Relaxed);
        clear_jit_failure_state();

        let shape = crate::lower::CellGraphShape {
            nodes: vec![
                crate::lower::CellGraphNode::Record {
                    bytes: 16,
                    refs: vec![(0, SlotWidth::W64, 1), (8, SlotWidth::W64, 1)],
                },
                crate::lower::CellGraphNode::Record {
                    bytes: 16,
                    refs: vec![(8, SlotWidth::W64, 1)],
                },
            ],
            root: 0,
        };
        let shape_id = register_jit_arena_graph_shape(shape);
        with_jit_arena(|arena| {
            arena.clear();
            arena.resize(64, 0);
            arena[0..8].copy_from_slice(&123u64.to_le_bytes());
            arena[8..16].copy_from_slice(&0u64.to_le_bytes());
            arena[16..24].copy_from_slice(&456u64.to_le_bytes());
            arena[24..32].copy_from_slice(&0u64.to_le_bytes());
            arena[32..40].copy_from_slice(&999u64.to_le_bytes());
            arena[40..48].copy_from_slice(&0u64.to_le_bytes());
            arena[48..56].copy_from_slice(&16u64.to_le_bytes());
            arena[56..64].copy_from_slice(&777u64.to_le_bytes());
        });

        let root = host_cell_rebase_graph(40, 16, u64::from(shape_id), 0);

        assert_eq!(root, 16);
        assert_eq!(with_jit_arena(|arena| arena.len()), 48);
        assert_eq!(host_slot_load64(0), 123);
        assert_eq!(host_slot_load64(16), 0);
        assert_eq!(host_slot_load64(24), 32);
        assert_eq!(host_slot_load64(32), 456);
        assert_eq!(host_slot_load64(40), 0);
        assert_eq!(
            JIT_ARENA_ALLOCATED_BYTES.load(std::sync::atomic::Ordering::Relaxed),
            32
        );
        assert_eq!(
            JIT_ARENA_RECLAIMED_BYTES.load(std::sync::atomic::Ordering::Relaxed),
            48
        );
        assert_eq!(
            JIT_ARENA_RESET_COUNT.load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }

    #[test]
    fn recursive_call_region_clone_preserves_finite_and_lane_graphs() {
        let _guard = JIT_CELL_TEST_LOCK.lock().expect("JIT test lock");
        JIT_ARENA_SITE_PROFILE_ENABLED.store(false, std::sync::atomic::Ordering::Relaxed);
        clear_jit_failure_state();

        let shape = crate::lower::CellGraphShape {
            nodes: vec![
                crate::lower::CellGraphNode::Record {
                    bytes: 24,
                    refs: vec![
                        (0, SlotWidth::W64, 1),
                        (8, SlotWidth::W64, 2),
                        (16, SlotWidth::W64, 3),
                    ],
                },
                crate::lower::CellGraphNode::Finite {
                    bytes: 24,
                    variants: vec![
                        (0, vec![]),
                        (1, vec![(8, SlotWidth::W64, 4), (16, SlotWidth::W64, 1)]),
                    ],
                },
                crate::lower::CellGraphNode::Lanes {
                    count: 4,
                    stride_bytes: 1,
                    element: 5,
                },
                crate::lower::CellGraphNode::Record {
                    bytes: 8,
                    refs: vec![(0, SlotWidth::W64, 6)],
                },
                crate::lower::CellGraphNode::Record {
                    bytes: 16,
                    refs: vec![],
                },
                crate::lower::CellGraphNode::Word,
                crate::lower::CellGraphNode::Lanes {
                    count: 2,
                    stride_bytes: 8,
                    element: 7,
                },
                crate::lower::CellGraphNode::Record {
                    bytes: 8,
                    refs: vec![],
                },
            ],
            root: 0,
        };
        let shape_id = register_jit_arena_graph_shape(shape);
        with_jit_arena(|arena| {
            arena.clear();
            arena.resize(176, 0);
            arena[8..16].copy_from_slice(&777u64.to_le_bytes());
            arena[16..32].copy_from_slice(&[0xAA; 16]);
            arena[32..40].copy_from_slice(&56u64.to_le_bytes());
            arena[40..48].copy_from_slice(&96u64.to_le_bytes());
            arena[48..56].copy_from_slice(&104u64.to_le_bytes());
            arena[56..60].copy_from_slice(&1u32.to_le_bytes());
            arena[64..72].copy_from_slice(&80u64.to_le_bytes());
            arena[72..80].copy_from_slice(&8u64.to_le_bytes());
            arena[80..88].copy_from_slice(&111u64.to_le_bytes());
            arena[88..96].copy_from_slice(&333u64.to_le_bytes());
            arena[96..100].copy_from_slice(&[1, 0, 1, 1]);
            arena[104..112].copy_from_slice(&112u64.to_le_bytes());
            arena[112..120].copy_from_slice(&128u64.to_le_bytes());
            arena[120..128].copy_from_slice(&144u64.to_le_bytes());
            arena[128..136].copy_from_slice(&42u64.to_le_bytes());
            arena[144..152].copy_from_slice(&84u64.to_le_bytes());
            arena[152..176].copy_from_slice(&[0xBB; 24]);
        });

        let root = host_cell_rebase_graph(32, 16, u64::from(shape_id), 0) as usize;

        assert_eq!(root, 16);
        assert!(with_jit_arena(|arena| arena.len()) < 176);
        let (finite, visited, state) = with_jit_arena(|arena| {
            (
                cell_graph_read_slot(arena, root, SlotWidth::W64).unwrap() as usize,
                cell_graph_read_slot(arena, root + 8, SlotWidth::W64).unwrap() as usize,
                cell_graph_read_slot(arena, root + 16, SlotWidth::W64).unwrap() as usize,
            )
        });
        assert_eq!(
            with_jit_arena(|arena| cell_graph_read_slot(arena, finite, SlotWidth::W32).unwrap()),
            1
        );
        let parsed = with_jit_arena(|arena| {
            cell_graph_read_slot(arena, finite + 8, SlotWidth::W64).unwrap() as usize
        });
        let shared_tail = with_jit_arena(|arena| {
            cell_graph_read_slot(arena, finite + 16, SlotWidth::W64).unwrap() as usize
        });
        assert_ne!(finite, 56);
        assert_ne!(parsed, 80);
        assert_eq!(shared_tail, 8);
        assert_eq!(host_slot_load64(parsed as u64), 111);
        let observed_visited = with_jit_arena(|arena| {
            [
                arena[visited],
                arena[visited + 1],
                arena[visited + 2],
                arena[visited + 3],
            ]
        });
        assert_eq!(observed_visited, [1, 0, 1, 1]);
        assert_eq!(host_slot_load64(shared_tail as u64), 777);

        let sequence = with_jit_arena(|arena| {
            cell_graph_read_slot(arena, state, SlotWidth::W64).unwrap() as usize
        });
        let first = with_jit_arena(|arena| {
            cell_graph_read_slot(arena, sequence, SlotWidth::W64).unwrap() as usize
        });
        let second = with_jit_arena(|arena| {
            cell_graph_read_slot(arena, sequence + 8, SlotWidth::W64).unwrap() as usize
        });
        assert_ne!(sequence, 112);
        assert_ne!(first, 128);
        assert_ne!(second, 144);
        assert_eq!(host_slot_load64(first as u64), 42);
        assert_eq!(host_slot_load64(second as u64), 84);
        assert!(!JIT_OOB.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!JIT_EXHAUSTED.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn jit_recursive_call_copy_resolves_colliding_nominal_names_by_identity() {
        let _guard = JIT_CELL_TEST_LOCK.lock().expect("JIT test lock");
        let target_identity = id("test.Node");
        let program = mncs_model::Program {
            schema_version: mncs_model::SUPPORTED_SCHEMA_VERSION.to_owned(),
            module: "test".to_owned(),
            dependencies: Vec::new(),
            finite_types: Vec::new(),
            record_types: vec![
                mncs_model::RecordType {
                    identity: id("other.Node"),
                    name: "Node".to_owned(),
                    fields: vec![mncs_model::RecordField {
                        name: "value".to_owned(),
                        field_type: "u64".to_owned(),
                    }],
                },
                mncs_model::RecordType {
                    identity: target_identity.clone(),
                    name: "Node".to_owned(),
                    fields: vec![mncs_model::RecordField {
                        name: "next".to_owned(),
                        field_type: target_identity.0.clone(),
                    }],
                },
            ],
            assumptions: Vec::new(),
            binding_table: None,
            functions: Vec::new(),
            generic_specializations: Vec::new(),
        };
        let shape = crate::lower::cell_graph_shape_for_ty(
            &program,
            &mncs_model::BodyType::Record {
                identity: target_identity,
                name: "Node".to_owned(),
            },
        )
        .expect("identity-resolved recursive result shape");
        assert_eq!(shape.nodes.len(), 1);
        let shape_id = register_jit_arena_graph_shape(shape);

        let zero = value(
            "graph.make.zero",
            ScalarTy::Int(IntegerType {
                bits: 32,
                signed: false,
            }),
        );
        let child_cell = value("graph.make.child", ScalarTy::Cell);
        let root_cell = value("graph.make.root", ScalarTy::Cell);
        let make = function(
            "mncs_graph_make",
            Vec::new(),
            root_cell.clone(),
            vec![
                ScalarInst::Const {
                    dest: zero.clone(),
                    value: 0,
                },
                ScalarInst::CellAlloc {
                    dest: child_cell.clone(),
                    bytes: 8,
                },
                ScalarInst::CellStore {
                    cell: child_cell.id.clone(),
                    byte_offset: 0,
                    width: SlotWidth::W32,
                    value: zero.id,
                },
                ScalarInst::CellAlloc {
                    dest: root_cell.clone(),
                    bytes: 8,
                },
                ScalarInst::CellStore {
                    cell: root_cell.id.clone(),
                    byte_offset: 0,
                    width: SlotWidth::W32,
                    value: child_cell.id,
                },
            ],
        );

        let read_arg = value("graph.read.arg", ScalarTy::Cell);
        let read_result = value("graph.read.result", ScalarTy::Cell);
        let read = function(
            "mncs_graph_read",
            vec![read_arg.clone()],
            read_result.clone(),
            vec![ScalarInst::CellLoad {
                dest: read_result,
                cell: read_arg.id,
                byte_offset: 0,
                width: SlotWidth::W32,
            }],
        );

        let main_root = value("graph.main.root", ScalarTy::Cell);
        let main_result = value("graph.main.result", ScalarTy::Cell);
        let main = function(
            "mncs_graph_main",
            Vec::new(),
            main_result.clone(),
            vec![
                ScalarInst::Call {
                    dest: main_root.clone(),
                    callee: "mncs_graph_make".to_owned(),
                    args: Vec::new(),
                },
                ScalarInst::Call {
                    dest: main_result,
                    callee: "mncs_graph_read".to_owned(),
                    args: vec![main_root.id],
                },
            ],
        );
        let scalar = ScalarModule {
            functions: vec![make, read, main],
            unsupported: Vec::new(),
            features: Vec::new(),
            promise_decisions: Vec::new(),
        };
        let graph_shapes = BTreeMap::from([
            ("mncs_graph_make".to_owned(), shape_id),
            ("mncs_graph_read".to_owned(), shape_id),
        ]);

        with_jit_arena(|arena| {
            arena.clear();
            arena.resize(8, 0);
        });
        clear_jit_failure_state();
        let mut session = JitSession::new_with_loop_regions_and_graph_shapes(
            &scalar,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &graph_shapes,
        )
        .expect("build graph-copy JIT");
        let (status, returned) = session
            .call("mncs_graph_main", &[], 0)
            .expect("run recursive graph-copy JIT");

        assert_eq!(status, ExecutionStatus::Returned);
        assert_eq!(returned, 16);
        assert_eq!(with_jit_arena(|arena| arena.len()), 24);
        assert_eq!(host_slot_load32(16), 0);
        assert!(!JIT_OOB.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!JIT_EXHAUSTED.load(std::sync::atomic::Ordering::Relaxed));
    }
}

#[cfg(test)]
mod loop_region_tests {
    use super::*;
    use crate::composite::SlotWidth;
    use crate::lower::CopyShape;
    use crate::promises::LoweringPromise;
    use crate::scalar::{ScalarBlock, ScalarValue};
    use mncs_model::{
        ArithmeticIntent, BackendPromise, BackendPromiseDecision, IntegerType, SemanticId,
    };

    fn id(text: &str) -> SemanticId {
        SemanticId(text.to_owned())
    }

    fn value(name: &str, ty: ScalarTy) -> ScalarValue {
        ScalarValue { id: id(name), ty }
    }

    fn wrapping_promise(subject: &SemanticId) -> Box<LoweringPromise> {
        Box::new(LoweringPromise {
            decision: BackendPromiseDecision::evaluate(
                BackendPromise::WrappingArithmetic,
                subject,
                &[],
            ),
            attribute: None,
        })
    }

    fn loop_module() -> (ScalarModule, BTreeMap<SemanticId, CopyShape>) {
        let u64_ty = ScalarTy::Int(IntegerType {
            bits: 64,
            signed: false,
        });
        let zero = value("entry.zero", u64_ty);
        let one = value("entry.one", u64_ty);
        let bound = value("entry.bound", u64_ty);
        let seed = value("entry.seed", ScalarTy::Cell);
        let header_index = value("header.index", u64_ty);
        let header_carry = value("header.carry", ScalarTy::Cell);
        let header_dead = value("header.dead", ScalarTy::Cell);
        let header_bound = value("header.bound", u64_ty);
        let condition = value("header.condition", ScalarTy::Bool);
        let body_index = value("body.index", u64_ty);
        let next_index = value("body.next_index", u64_ty);
        let next_carry = value("body.next_carry", ScalarTy::Cell);
        let loaded_carry = value("body.loaded_carry", u64_ty);
        let done_index = value("done.index", u64_ty);
        let subject = id("body.increment");
        let function = ScalarFunction {
            export_name: "mncs_loop_arena_regression".to_owned(),
            params: Vec::new(),
            result: done_index.clone(),
            blocks: vec![
                ScalarBlock {
                    id: id("entry"),
                    params: Vec::new(),
                    insts: vec![
                        ScalarInst::Const {
                            dest: zero.clone(),
                            value: 0,
                        },
                        ScalarInst::Const {
                            dest: one.clone(),
                            value: 1,
                        },
                        ScalarInst::Const {
                            dest: bound.clone(),
                            value: 1_024,
                        },
                        ScalarInst::CellAlloc {
                            dest: seed.clone(),
                            bytes: 8 * 1_024,
                        },
                    ],
                    term: ScalarTerm::Jump {
                        target: id("header"),
                        args: vec![
                            zero.id.clone(),
                            seed.id.clone(),
                            seed.id.clone(),
                            bound.id.clone(),
                        ],
                    },
                },
                ScalarBlock {
                    id: id("header"),
                    params: vec![
                        header_index.clone(),
                        header_carry.clone(),
                        header_dead.clone(),
                        header_bound.clone(),
                    ],
                    insts: vec![ScalarInst::Compare {
                        dest: condition.clone(),
                        predicate: "lt".to_owned(),
                        operand: IntegerType {
                            bits: 64,
                            signed: false,
                        },
                        lhs: header_index.id.clone(),
                        rhs: header_bound.id.clone(),
                    }],
                    term: ScalarTerm::Branch {
                        cond: condition.id.clone(),
                        then_target: id("body"),
                        then_args: vec![header_index.id.clone()],
                        else_target: id("done"),
                        else_args: vec![header_index.id.clone()],
                    },
                },
                ScalarBlock {
                    id: id("body"),
                    params: vec![body_index.clone()],
                    insts: vec![
                        ScalarInst::Integer {
                            dest: next_index.clone(),
                            operator: "add".to_owned(),
                            intent: ArithmeticIntent::Wrapping,
                            lhs: body_index.id.clone(),
                            rhs: one.id.clone(),
                            promise: wrapping_promise(&subject),
                        },
                        ScalarInst::CellLoad {
                            dest: loaded_carry.clone(),
                            cell: header_carry.id.clone(),
                            byte_offset: 0,
                            width: SlotWidth::W64,
                        },
                        ScalarInst::CellAlloc {
                            dest: next_carry.clone(),
                            bytes: 8 * 1_024,
                        },
                        ScalarInst::CellStore {
                            cell: next_carry.id.clone(),
                            byte_offset: 0,
                            width: SlotWidth::W64,
                            value: loaded_carry.id.clone(),
                        },
                    ],
                    term: ScalarTerm::Jump {
                        target: id("header"),
                        args: vec![
                            next_index.id.clone(),
                            next_carry.id.clone(),
                            header_dead.id.clone(),
                            header_bound.id.clone(),
                        ],
                    },
                },
                ScalarBlock {
                    id: id("done"),
                    params: vec![done_index.clone()],
                    insts: Vec::new(),
                    term: ScalarTerm::Return {
                        value: done_index.id.clone(),
                    },
                },
            ],
            promises: Vec::new(),
            promise_decisions: Vec::new(),
        };
        let shape = CopyShape::Lanes {
            count: 1_024,
            stride_bytes: 8,
            element: Box::new(CopyShape::Word(SlotWidth::W64)),
        };
        let module = ScalarModule {
            functions: vec![function],
            unsupported: Vec::new(),
            features: vec!["canonical_composite_cells".to_owned()],
            promise_decisions: Vec::new(),
        };
        (
            module,
            BTreeMap::from([(header_carry.id, shape.clone()), (header_dead.id, shape)]),
        )
    }

    fn sequence_replace_loop_module() -> ScalarModule {
        let u64_ty = ScalarTy::Int(IntegerType {
            bits: 64,
            signed: false,
        });
        let zero = value("replace.entry.zero", u64_ty);
        let one = value("replace.entry.one", u64_ty);
        let bound = value("replace.entry.bound", u64_ty);
        let slot = value("replace.entry.slot", u64_ty);
        let replacement = value("replace.entry.replacement", u64_ty);
        let seed = value("replace.entry.seed", ScalarTy::Cell);
        let header_index = value("replace.header.index", u64_ty);
        let header_carry = value("replace.header.carry", ScalarTy::Cell);
        let header_condition = value("replace.header.condition", ScalarTy::Bool);
        let body_index = value("replace.body.index", u64_ty);
        let next_index = value("replace.body.next_index", u64_ty);
        let next_carry = value("replace.body.next_carry", ScalarTy::Cell);
        let loaded = value("replace.body.loaded", u64_ty);
        let finished = value("replace.body.finished", ScalarTy::Bool);
        let answer = value("replace.done.answer", u64_ty);
        let subject = id("replace.body.increment");
        let function = ScalarFunction {
            export_name: "mncs_sequence_replace_reuse_regression".to_owned(),
            params: Vec::new(),
            result: answer.clone(),
            blocks: vec![
                ScalarBlock {
                    id: id("replace.entry"),
                    params: Vec::new(),
                    insts: vec![
                        ScalarInst::Const {
                            dest: zero.clone(),
                            value: 0,
                        },
                        ScalarInst::Const {
                            dest: one.clone(),
                            value: 1,
                        },
                        ScalarInst::Const {
                            dest: bound.clone(),
                            value: 1_024,
                        },
                        ScalarInst::Const {
                            dest: slot.clone(),
                            value: 0,
                        },
                        ScalarInst::Const {
                            dest: replacement.clone(),
                            value: 7,
                        },
                        ScalarInst::CellAlloc {
                            dest: seed.clone(),
                            bytes: 32 * 8,
                        },
                    ],
                    term: ScalarTerm::Jump {
                        target: id("replace.header"),
                        args: vec![zero.id.clone(), seed.id.clone()],
                    },
                },
                ScalarBlock {
                    id: id("replace.header"),
                    params: vec![header_index.clone(), header_carry.clone()],
                    insts: vec![ScalarInst::Compare {
                        dest: header_condition.clone(),
                        predicate: "lt".to_owned(),
                        operand: IntegerType {
                            bits: 64,
                            signed: false,
                        },
                        lhs: header_index.id.clone(),
                        rhs: bound.id.clone(),
                    }],
                    term: ScalarTerm::Branch {
                        cond: header_condition.id.clone(),
                        then_target: id("replace.body"),
                        then_args: vec![header_index.id.clone()],
                        else_target: id("replace.done"),
                        else_args: vec![zero.id.clone()],
                    },
                },
                ScalarBlock {
                    id: id("replace.body"),
                    params: vec![body_index.clone()],
                    insts: vec![
                        ScalarInst::SequenceReplace {
                            dest: next_carry.clone(),
                            source: header_carry.id.clone(),
                            index: slot.id.clone(),
                            element: replacement.id.clone(),
                            bound: mncs_model::SequenceBound::Exact(32),
                            evidence: mncs_model::BoundsEvidence::StaticExact,
                            length: 32,
                            element_width: SlotWidth::W64,
                        },
                        ScalarInst::Integer {
                            dest: next_index.clone(),
                            operator: "add".to_owned(),
                            intent: ArithmeticIntent::Wrapping,
                            lhs: body_index.id.clone(),
                            rhs: one.id.clone(),
                            promise: wrapping_promise(&subject),
                        },
                        ScalarInst::Compare {
                            dest: finished.clone(),
                            predicate: "eq".to_owned(),
                            operand: IntegerType {
                                bits: 64,
                                signed: false,
                            },
                            lhs: next_index.id.clone(),
                            rhs: bound.id.clone(),
                        },
                        ScalarInst::CellLoad {
                            dest: loaded.clone(),
                            cell: next_carry.id.clone(),
                            byte_offset: 0,
                            width: SlotWidth::W64,
                        },
                    ],
                    term: ScalarTerm::Branch {
                        cond: finished.id.clone(),
                        then_target: id("replace.done"),
                        then_args: vec![loaded.id.clone()],
                        else_target: id("replace.header"),
                        else_args: vec![next_index.id.clone(), next_carry.id.clone()],
                    },
                },
                ScalarBlock {
                    id: id("replace.done"),
                    params: vec![answer.clone()],
                    insts: Vec::new(),
                    term: ScalarTerm::Return {
                        value: answer.id.clone(),
                    },
                },
            ],
            promises: Vec::new(),
            promise_decisions: Vec::new(),
        };
        ScalarModule {
            functions: vec![function],
            unsupported: Vec::new(),
            features: vec!["canonical_composite_cells".to_owned()],
            promise_decisions: Vec::new(),
        }
    }

    fn reset_arena_metrics() {
        JIT_ARENA_PEAK_BYTES.store(0, std::sync::atomic::Ordering::Relaxed);
        JIT_ARENA_ALLOCATED_BYTES.store(0, std::sync::atomic::Ordering::Relaxed);
        JIT_ARENA_RESET_COUNT.store(0, std::sync::atomic::Ordering::Relaxed);
        JIT_ARENA_RECLAIMED_BYTES.store(0, std::sync::atomic::Ordering::Relaxed);
        clear_jit_failure_state();
        with_jit_arena(|arena| arena.clear());
    }

    #[test]
    fn jit_bounded_loop_reclaims_carried_cells_and_preserves_result() {
        let _guard = JIT_CELL_TEST_LOCK.lock().expect("JIT test lock");
        let (scalar, shapes) = loop_module();
        let function = &scalar.functions[0];
        let plan = plan_scalar_loop_regions(function, &shapes);
        assert!(plan.headers.contains_key(&1));
        assert!(plan.edges.contains_key(&(2, 0)));
        assert_eq!(plan.scratch_words, 1_024);
        assert_eq!(plan.headers[&1].copies.len(), 1);
        assert_eq!(plan.headers[&1].copies[0].0, 1);

        reset_arena_metrics();
        let loop_plans = BTreeMap::from([(function.export_name.clone(), plan)]);
        let mut session = JitSession::new_with_loop_regions(&scalar, &BTreeMap::new(), &loop_plans)
            .expect("build JIT with bounded-loop reclamation");
        let (status, returned) = session
            .call("mncs_loop_arena_regression", &[], 0)
            .expect("execute bounded-loop regression");
        assert_eq!(status, ExecutionStatus::Returned);
        assert_eq!(returned, 1_024);
        assert!(!JIT_OOB.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!JIT_EXHAUSTED.load(std::sync::atomic::Ordering::Relaxed));

        let peak = JIT_ARENA_PEAK_BYTES.load(std::sync::atomic::Ordering::Relaxed);
        let allocated = JIT_ARENA_ALLOCATED_BYTES.load(std::sync::atomic::Ordering::Relaxed);
        let resets = JIT_ARENA_RESET_COUNT.load(std::sync::atomic::Ordering::Relaxed);
        let reclaimed = JIT_ARENA_RECLAIMED_BYTES.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(resets, 1_024);
        assert!(peak <= 24 * 1_024, "peak arena usage was {peak} bytes");
        assert!(allocated >= 16 * 1024 * 1024, "allocated {allocated} bytes");
        assert!(
            reclaimed >= 16 * 1024 * 1024 - 8 * 1_024,
            "reclaimed {reclaimed} bytes"
        );
        assert_eq!(with_jit_arena(|arena| arena.len()), 16 * 1_024);
        eprintln!(
            "loop arena telemetry: peak_bytes={peak} allocated_bytes={allocated} reclaimed_bytes={reclaimed} resets={resets}"
        );
    }

    #[test]
    fn jit_reuses_unique_sequence_replace_cells_inside_bounded_loops() {
        let _guard = JIT_CELL_TEST_LOCK.lock().expect("JIT test lock");
        let scalar = sequence_replace_loop_module();
        let function = &scalar.functions[0];
        let reusable = scalar_sequence_replace_reuse_sources(function);
        assert!(reusable.contains(&id("replace.header.carry")));
        let optimized_plan = plan_scalar_loop_regions(function, &BTreeMap::new());
        assert!(optimized_plan.headers.is_empty());
        let optimized_plans = BTreeMap::from([(function.export_name.clone(), optimized_plan)]);

        reset_arena_metrics();
        let baseline_started = std::time::Instant::now();
        let mut baseline = JitSession::new_with_loop_regions_and_sequence_reuse(
            &scalar,
            &BTreeMap::new(),
            &BTreeMap::new(),
            false,
        )
        .expect("build copy-per-update baseline");
        let (baseline_status, baseline_value) = baseline
            .call("mncs_sequence_replace_reuse_regression", &[], 0)
            .expect("execute copy-per-update baseline");
        let baseline_elapsed = baseline_started.elapsed();
        let baseline_peak = JIT_ARENA_PEAK_BYTES.load(std::sync::atomic::Ordering::Relaxed);
        let baseline_allocated =
            JIT_ARENA_ALLOCATED_BYTES.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(baseline_status, ExecutionStatus::Returned);
        assert_eq!(baseline_value, 7);

        drop(baseline);
        reset_arena_metrics();
        let optimized_started = std::time::Instant::now();
        let mut optimized = JitSession::new_with_loop_regions_and_sequence_reuse(
            &scalar,
            &BTreeMap::new(),
            &optimized_plans,
            true,
        )
        .expect("build owned-cell reuse path");
        let (optimized_status, optimized_value) = optimized
            .call("mncs_sequence_replace_reuse_regression", &[], 0)
            .expect("execute owned-cell reuse path");
        let optimized_elapsed = optimized_started.elapsed();
        let optimized_peak = JIT_ARENA_PEAK_BYTES.load(std::sync::atomic::Ordering::Relaxed);
        let optimized_allocated =
            JIT_ARENA_ALLOCATED_BYTES.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(optimized_status, ExecutionStatus::Returned);
        assert_eq!(optimized_value, baseline_value);
        assert_eq!(optimized_allocated, 32 * 8);
        assert_eq!(optimized_peak, 32 * 8);
        assert!(baseline_peak > optimized_peak);
        assert!(baseline_allocated > optimized_allocated);
        eprintln!(
            "sequence replace arena telemetry: before_peak_bytes={baseline_peak} before_allocated_bytes={baseline_allocated} before_elapsed_ms={} after_peak_bytes={optimized_peak} after_allocated_bytes={optimized_allocated} after_elapsed_ms={}",
            baseline_elapsed.as_millis(),
            optimized_elapsed.as_millis()
        );
    }
}
