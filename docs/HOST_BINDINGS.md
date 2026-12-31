# Generated typed host bindings

`mncs abi` is the language-owned callable metadata source. The native MNCS
generator (`bin/mncs-language host-bindings`, implemented in
`tools/language/host_bindings_core.mncs`) turns that metadata into
language-facing wrappers over the existing typed-call ABI:

```text
mncs abi <module.mncs> \
  → interface_identity + callable/composite metadata \
  → deterministic Python or Rust binding
```

The generated artifact records the host language, module identity, callable
interface identity, typed-call schema revision, generator version, and a
content identity over those inputs. Every call submits the expected interface
identity in-band. The runtime rejects a stale or legacy artifact before it
resolves arguments, so regeneration is required after a signature, record
field, enum variant, or return-type change.

The generator supports both one-record convenience calls and multi-argument
callables. Exact sequences and bounded views are represented by host
collections; byte sequences/views use `bytes` in Python and `Vec<u8>` in Rust,
while the runtime remains responsible for enforcing declared lengths and view
capacities. The binding therefore owns the transport spelling without
duplicating the language's semantic policy.

Python bindings invoke `mncs call`. Rust bindings use
`mncs-embed::Session` for typed calls. Records generate frozen Python dataclasses and Rust structs. Finite types
generate enums. Both targets support nominal values in collections and
normalize returned record field pairs for subsequent calls. Malformed
and duplicate field pairs are rejected.


## Generate from compiler metadata

```bash
mkdir -p target
"$MNCS_BIN" abi examples/source/abi-view-returns.mncs > target/views.json
bin/mncs-language host-bindings python target/views.json > target/views.py
bin/mncs-language host-bindings rust target/views.json > target/views.rs
```

The native reader accepts the compiler's schema 0.1 function map with
`mncs.typed-call/1` and up to 16 outputs per callable. A single result is returned directly.
Multiple results use typed tuples in declaration order. Both targets check
the response arity before decoding. Keep generated host
artifacts in a disposable output directory. They are interoperability
outputs and are never used to implement Language tooling.
