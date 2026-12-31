# MNCS language capability index

`language-capabilities.json` is the compact, revision-addressed language
knowledge projection. The source-profile registry, library modules, compiler
declarations, and tested examples provide its facts. The generator adds only
small curated topic and idiom guidance that points back to those facts.

Agents and tools should consume the index before scanning the repository:

- the capsule gives the current profile and common language shape;
- topic and symbol queries can select relevant modules, declarations, and examples;
- module facts include imports, exported declaration names, declared capabilities,
  and effect/authorization requirements;
- profile and identity deltas are served from the compact content-addressed
  `docs/language-capability-deltas.json` chain;
- provenance carries source paths and content identities for freshness checks.

The compiler exposes `mncs language-inventory` for language facts and
`mncs declaration-inventory <module> [--syntax-only]` for generic declaration
and callable facts. The generator is therefore a thin projection over those
compiler-owned records. The syntax-only mode is used for large standard
library modules when imported implementation closure is not needed; it still
comes from the MNCS parser and identity constructors, never host regexes.

The inventory deliberately publishes only compiler-registered public
intrinsics. Private implementation helper names such as `elaborate_program`
cannot appear in the index unless a compiler table deliberately exports them.

## Refresh canonical examples and generator provenance

From a clean, verified baseline, run both native renders before replacing
either file. The journal is bounded to its declared retention and receives
one transition only when the canonical content changes. The render commands
return compact JSON. Format the outputs to match the repository.

```bash
set -euo pipefail
mkdir -p target
bin/mncs-language capabilities render-deltas | jq -S . > target/deltas.json
bin/mncs-language capabilities render-index | jq -S . > target/index.json
mv target/deltas.json docs/language-capability-deltas.json
mv target/index.json docs/language-capabilities.json
bin/mncs-language capabilities check
bin/mncs-language test-capabilities
```

The renderer verifies the prior content and journal identities, every
adjacent link, the external compiler inventory and the pinned bundle. It
refreshes declaration identities and byte digests for the five examples
and the projection generator. It preserves the verified module, profile
and compiler catalogs. Use a full rebuild after changing the compiler, registry, guide, or bundle.

## Rebuild from source

Use a checkout of the Stdlib commit in the pin. Its source directory is
needed only for full regeneration. Set MNCS_STDLIB_ROOT to the checkout
root and MNCS_STDLIB_BUNDLE to its verified distribution bundle. The
compiler rebuilds the bundle from these sources and the tool rejects a
different identity, module count, module name, or profile. Curated topics
and example paths live in the capability guide.

```bash
set -euo pipefail
mkdir -p target
bin/mncs-language capabilities rebuild-deltas "$MNCS_STDLIB_ROOT/library" | jq -S . > target/deltas.json
bin/mncs-language capabilities rebuild-index "$MNCS_STDLIB_ROOT/library" | jq -S . > target/index.json
jq -es '.[0].deltas[-1].current_content_identity == .[1].content_identity' target/deltas.json target/index.json
mv target/deltas.json docs/language-capability-deltas.json
mv target/index.json docs/language-capabilities.json
bin/mncs-language capabilities check
```

The index command operates without either generated document. The delta
command verifies the previous journal and index before comparing them to
a full rebuild. Recover prior history from Git if it is missing. An
unchanged rebuild leaves history intact. CI compares both forms of
generation against the committed documents.

## Windows compiler inputs

Gen-10 provides managed child processes on Linux. On Windows, the CI
runner invokes the pinned compiler for bundle verification, bundle generation,
language inventory and every declaration inventory. It passes the resulting
JSON documents to the same MNCS tools with `--staged`. The generated
bundle must match the pin, and both the incremental and full renders must
match the committed files byte for byte.

Use the staging commands in the Language workflow from a clean workspace.
Keep the reports under the disposable target directory. A staged run depends
on the runner producing those inputs from the selected checkout. Without
the flag, the tools always launch the compiler themselves.
