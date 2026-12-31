# Contributing

MNCS Language is currently a semantic-model research project. Contributions should make claims narrow enough to test and assumptions visible enough to challenge.

## Before opening a change

- Read `docs/vision.md`, `docs/non-goals.md`, and `spec/README.md`.
- Search existing RFCs for the concept.
- Separate semantic requirements from preferred syntax.
- Include a counterexample or rejected program when proposing a new rule.

## Change categories

### Documentation clarification

Small corrections and explanatory examples may be submitted directly.

### Semantic behavior

Changes to contracts, effects, capabilities, assumptions, evidence, failure semantics, identity, lowering, or trust boundaries require an RFC in `rfcs/`.

### Prototype implementation

Implementation changes must cite the specification or RFC rule they exercise. Tests should include both acceptance and rejection behavior where meaningful.

## Local checks

Run at the repository root. Put `mncs-gen10` on PATH. Set
`MNCS_STDLIB_BUNDLE` to the absolute path of `dist/stdlib-bundle.json` from
the [pinned commit](.mncs/stdlib-pin.json) of `mncs-stdlib` and
`MNCS_TEST_ROOT` to the checkout of `mncs-test` at
`6c13679604719bc8b52f3b169e2e4f18dcd2d2a4`. Neither checkout needs to be
a sibling. Clear unrelated import roots before running the checks.

```bash
unset MNCS_LIBRARY_PATH
export MNCS_BIN="$(command -v mncs-gen10)"
export MNCS_COMPILER_GRANT="compiler=$MNCS_BIN"
bin/mncs-language check
bin/mncs-language capabilities check
bin/mncs-language corpora
bin/mncs-language test-first-class
bin/mncs-language test-host-bindings
bin/mncs-language test-capabilities
bin/mncs-language test-conformance
```

On Linux, also run `bin/mncs-language test-process-lifecycle` with the
user process service available. This application grants only `/usr/bin/sleep`
and requires observation, cancellation and complete reaping. The ordinary
test runner cannot grant process effects.

The numeric recipes supply operands and target names. MNCS computes
results and traps for both stage corpora and all three pressure corpora.
The checked-in execution fixtures independently pin the exact reference
bytes, including signed zero, subnormals, nonfinite inputs and u64 limits.
Keep explicit effect and interoperability expectations in the other recipes.
For example, regenerate the full ABI corpus with
`bin/mncs-language corpora gen-abi-view-returns`. CI compares every generated
byte with its fixture, including trap, rejection and effect cases. The five
arithmetic control cases are maintained separately as independent vectors.

See [capability projections](docs/language-capabilities.md) for the order of
operations when refreshing examples and [host bindings](docs/HOST_BINDINGS.md)
for typed-call generation. Regenerate RFC conformance documentation with

```bash
bin/mncs-language rfc-docs > docs/rfc-conformance.md
```

Standard-library changes belong in [mncs-stdlib](https://github.com/epi13/mncs-stdlib),
not in a local `library/` tree. Exercise semantic changes with
[mncs-compiler](https://github.com/epi13/mncs-compiler) and record the external
compiler revision in all execution evidence.

## RFC naming

Use the next available four-digit number:

```text
rfcs/0004-short-descriptive-name.md
```

An RFC should contain:

- status;
- summary;
- motivation;
- terminology;
- proposed semantics;
- validation or verification obligations;
- trust and security consequences;
- alternatives;
- unresolved questions;
- compatibility and migration notes.

## Design review questions

Every substantial proposal should answer:

1. What new fact becomes expressible?
2. Can the fact be checked independently?
3. What assumptions remain outside the proof boundary?
4. What evidence is produced?
5. What changes invalidate that evidence?
6. Can a human understand the result without reconstructing compiler internals?
7. Does the proposal constrain ordinary programs unnecessarily?

## Pull requests

Keep pull requests centered on one semantic change or one implementation milestone. Explain what is normative, what is experimental, and what remains deliberately unresolved.
