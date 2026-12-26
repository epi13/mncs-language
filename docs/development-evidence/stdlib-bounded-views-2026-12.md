# Bounded view literals and generic subranges

The two gap fixtures preserve the observed failures on the original toolchain.
Both reproducers are in [mncs-stdlib at 093c32b](https://github.com/epi13/mncs-stdlib/tree/093c32bb2c234778ec947f186c616d236bda519e/pressures).
The candidate is the compiler change accompanying this report, tested on Linux
x86-64 with release binary SHA-256
`3a16b60dbe1b05e3a10ba3d44f4d906f10173a16b2016eaa3061c7c5b0c71cf2`.

## [STDLIB-P-005](../../examples/capability-gaps/stdlib-view-literal.json)

The original one-byte literal returned length 0 on Cranelift, C11, LLVM IR
and portable WASM. An explicit slice returned 1. Research bytecode returned
1 in both cases. The native emitters exposed a storage offset where a view
descriptor was expected. They now use the existing full-span view construction.
WASM packs the live length and preserves the byte cell stride. The public
descriptor format and exact sequence representation are unchanged.

## [STDLIB-P-006](../../examples/capability-gaps/stdlib-generic-range.json)

The 64-byte specialization in `generic-range.mncs` failed with MNE182 on
profile 0.13. The frontend had replaced the source Nat with the model maximum
before checking the traversal. Exact and bounded generic sources now propagate
their own Nat through a derived view. Concrete targets retain their checked
conversion path. The original reproducer validates. Tests inspect distinct
specializations at 5 and 64, reject an unrelated Nat, and check a profile 0.19
caller at 1024 and 1025 against a profile 0.13 definition.

## Reproduction and scope

Run these commands with the candidate CLI from the repository root.

```sh
src=examples/source/backend-conformance/bounded-views.mncs
corpus=examples/execution/backend-conformance/bounded-views.json
out=$(mktemp -d)
mncs conformance "$src" --cases 8 \
    --backends mncs-research-bytecode,mncs-portable-wasm-mvp,mncs-cranelift,mncs-c11,mncs-llvm-ir
for backend in mncs-research-bytecode mncs-portable-wasm-mvp mncs-cranelift mncs-c11 mncs-llvm-ir
do
    mncs experiment run "$src" --corpus "$corpus" --backend "$backend" --output-dir "$out/$backend"
done
```

The conformance report recorded 54 passes and no failures, unknowns or
unsupported cases. All five backends returned the expected values for both
original length cases and all five new corpus cases. These cover empty,
short, repeated, returned and sliced literals, nonzero offsets and empty
suffixes. Each experiment retained overall status `UNKNOWN`. The observed
returns establish bounded behavior only. Other targets and formal proof
remain unverified.
