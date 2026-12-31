# MNCS agent execution contract (language repository)

Any capable agent entering this repository works under this contract. It is
the language-side mirror of the ecosystem contract bound in
mncs-actions (`AGENTS.md` there, enforced by its `test_agent_contract.py`):
MNCS first, pressure routed upstream, evidence honest.

## 1. MNCS-language is the implementation default

At agent entry, obtain bounded family context when Language Service is
available, then query the current capability index and Commons pressure view
before repository-wide search. The packet is a projection; this repository
remains the authority for language semantics and capability content.

New implementation code is written in MNCS source (`.mncs`) wherever
technically possible: `tools/` for native repository tooling, `examples/` for
probes and conformance programs, `tests/` for first-class test suites. Do not
escape to a host language (Python or Rust included) merely because MNCS lacks a
capability; that lack is a language-pressure event (section 3). The canonical
standard library lives exclusively in `mncs-stdlib` and is resolved via the
pinned `MNCS_STDLIB_BUNDLE` (`.mncs/stdlib-pin.json`); never reintroduce a local
`library/` tree. Compiler, runtime, bootstrap and compatibility work belongs in
`mncs-compiler`. Keep this repository free of a local compiler workspace.

## 2. Prefer canonical mncs-stdlib over repository-local substitutes

Before adding a helper, check `mncs-stdlib` (`bin/mncs-stdlib manifest` and
`mncs-stdlib/library/README.md`). If the primitive belongs in the standard
library, add it in `mncs-stdlib` with backend and conformance coverage rather
than duplicating it at a call site. Coherent, reusable, machine-native
abstractions only; do not inflate stdlib with one-off conveniences.

## 3. Missing capability becomes a capability-gap artifact, never a workaround

When understood MNCS semantics fall outside the active profile, a backend
cannot realize valid semantics, or a required library/runtime operation is
absent, record the limitation as a content-addressed capability-gap artifact
(`spec/capability-gap-0.1.schema.json`,
`docs/capability-gap-artifacts.md`) instead of prose or a silent host-side
shim. Classify the obstruction honestly (parser, typing, semantic
validation, lowering, runtime, backend, library, verification) and route the
repair to the owning layer. Fix upstream, re-run the owning layer's suite,
then return to the original task and prove the new capability through
actual use.

## 4. Compiler evidence

Route compiler and backend changes to mncs-compiler. Distinguish emission,
emulation, local execution and remote execution in all evidence.

## 5. Respect source-profile scoping

`spec/` profiles define what MNCS means at each stage. Do not smuggle
semantics past the active profile, and do not harden an experiment into the
profile without going through the profile's own evolution path.

## 6. Validate like the ecosystem watches

Run the checks in CONTRIBUTING.md. Record the external compiler revision
for execution evidence. Structural checks cannot establish runtime behavior.
