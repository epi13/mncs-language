# MNCS Language

[Language specification](spec/README.md) · [Source profiles](spec/source-profile-registry.json) · [RFCs](rfcs/) · [Examples](examples/source/) · [Standard library](https://github.com/epi13/mncs-stdlib)

## Where to build and run MNCS

Use [mncs-compiler](https://github.com/epi13/mncs-compiler) for compiler
development, bootstrap and backend work. Follow its [current native build
guide](https://github.com/epi13/mncs-compiler/blob/main/docs/GENERATION-10.md)
and record the compiler revision with execution results.

This repository owns language semantics, profiles, conformance examples
and native tooling. [mncs-stdlib](https://github.com/epi13/mncs-stdlib)
owns the standard library. Use its verified bundle at the revision in
[`.mncs/stdlib-pin.json`](.mncs/stdlib-pin.json). The
[local setup and checks](CONTRIBUTING.md#local-checks) require Gen-10
and the native test assertions.

<!-- MNCS:generated:begin -->
## Project entry

MNCS Language investigates the opposite arrangement from conventional languages: contracts, effects, capabilities, assumptions, failure semantics, resource bounds, machine intent, and evidence are part of a program's meaning from the beginning -- machine-native without being machine-exclusive.

```bash
bin/mncs-language check
```

```bash
bin/mncs-language capabilities check
```

```bash
bin/mncs-language test-host-bindings
```

```bash
bin/mncs-language test-capabilities
```

```bash
bin/mncs-language test-conformance
```

```bash
bin/mncs-language test-first-class
```

Declared capabilities (declarations do not establish execution health):

- `capability-index/1` — generated-language-projection (experimental)
- `source-profile/0.19` — language-profile (experimental)

Semantic sources and ownership: `.mncs/projections.json`.
<!-- MNCS:generated:end -->

## Migrating from the Rust workspace

Cargo builds and the local runtime provider were retired here. For the VM
oracle, legacy CLI, inventory refresh and remaining compatibility gaps, see
[compiler compatibility](https://github.com/epi13/mncs-compiler/blob/main/docs/STAGE0-COMPATIBILITY.md).
The [complete Rust workspace](https://github.com/epi13/mncs-reference-studies/tree/main/experimental/stage0)
preserves the tests, providers and fixtures at
[f06513c](https://github.com/epi13/mncs-language/tree/f06513c35583ab74258b360ca4a903d9b487f14f).
Cargo commands and compiler paths in historical RFCs, roadmaps and research
notes refer to that earlier layout.

See [Contributing](CONTRIBUTING.md) for semantic changes and review criteria.
