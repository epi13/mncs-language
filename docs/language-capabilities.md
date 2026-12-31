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
and compiler catalogs. A new compiler inventory, registry or bundle requires
a separate full inventory refresh. The incremental renderer refuses those
changes. Never update the recorded identities by hand.
