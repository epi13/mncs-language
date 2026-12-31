# Standard-library bundle distribution (INGEST-P-008)

Filesystem roots (`MNCS_LIBRARY_PATH`) remain the development mechanism
for resolving `mncs.*` imports. The bundle is the distribution mechanism:
a content-addressed document that lets a downstream in-process consumer
resolve a pinned `mncs.std.*` identity without depending on the
`mncs-language` working-tree path and without copying the library into
its own repository.

## The pin

[The Language pin](../.mncs/stdlib-pin.json) selects a commit of
[mncs-stdlib](https://github.com/epi13/mncs-stdlib), the bundle identity,
module count and file digests. Standard-library source, distribution and
manifest generation live in that repository. Language consumes
`dist/stdlib-bundle.json` and has no local library tree.

The bundle identity covers the sorted module names and source digests.
The separate file digests also cover distribution metadata. CI checks both
files against the pin before invoking the compiler.

## Commands

- `mncs bundle generate --library DIR --output FILE [--commit HASH]`
  collects every `mncs.*` module under `DIR` (declared names and profiles
  come from the same inference the source envelope uses) and writes the
  sealed document.
- `mncs bundle verify FILE` re-verifies every content hash and the bundle
  identity, failing closed on any drift.

## Resolution

`MNCS_STDLIB_BUNDLE` names a bundle file for any resolving command
(`source-study`, `experiment`, `conformance`, ...). The bundle joins the
existing authority set under the existing rules
(HARNESS-PRESSURE-008):

- byte-identical content from the pin and a filesystem root collapses to
  one authority — re-pinning a tree you already resolve is silent;
- divergent content for one identity fails closed as `MNE234`, naming
  both locators including the `stdlib-bundle:{pin}:{module}` locator. The
  pin never silently shadows a working tree, and a working tree never
  silently shadows the pin. Divergence means "re-pin", and it says so.
- only exact versioned names match the bundle (`mncs.std.chunk.v1`);
  unversioned requests (`mncs.std.chunk`) keep flowing to the filesystem,
  which preserves the development workflow: the tree wins until the
  request names a pin.
- an unreadable or unverifiable bundle fails the invocation loudly; an
  unset variable selects filesystem resolution for general compiler use.
  Language checks require the pinned bundle.

Bundle envelopes carry a `Generated` origin naming pin and module, so the
P-007 import-failure chain identifies which pin served a failing module.

## In-process adoption

Load the selected distribution with the compiler’s bundle resolver. Do
not rely on the library embedded in an archived bootstrap compiler. Verify
the resolved module identities against the declared pin.
