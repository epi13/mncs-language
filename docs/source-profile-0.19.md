# Source Profile 0.19 — bounded sequence capacity 4096

Status: **implemented, experimental (current)**. Profile 0.19 is additive
over Profile 0.18. It raises the maximum exact sequence length and bounded
view capacity from 1024 to 4096 elements. All earlier profiles retain their
existing limits.

## Motivation

The typed process and application-entry contracts represent environment
values as bounded byte views. A real Forge invocation carried a 1,447-byte
`PATH`, while the process runtime already admitted up to 64 KiB of aggregate
environment data. Profile 0.18 could express only 1,024 bytes in one value,
so the typed boundary rejected this otherwise-valid request before starting
the child.

The 4096-byte per-value bound accommodates that measured request with a
finite, explicit limit. Process and application launchers continue to enforce
the 64 KiB aggregate environment limit and 256-entry count. Values are
preserved exactly; they are not truncated.

## Semantics

- `[E; N]` and `[E; up_to M]` admit `0 <= N, M <= 4096`.
- Sequence values remain immutable. Capacity and runtime length remain
  semantic facts, and all existing bounds, identity, indexing, conversion,
  and view rules are unchanged.
- The literal bounded-iteration ceiling remains 1024, with the existing
  nesting and static work-product limits. Traversal of a sequence remains
  bounded by its declared capacity and the caller's execution budget.
- The model's absolute sequence ceiling is 4096. This does not raise backend
  arenas, VM stacks, execution-step budgets, or process limits.
- A 4096-element `i64` axis represents at most 32 KiB of element data. A
  backend that cannot realize a particular valid shape must report that
  limitation under its existing capability contract; this profile does not
  claim universal backend execution.

## Evidence obligations

Implementations should include:

- a Profile 0.19 source case accepting a 4096-capacity type;
- a Profile 0.18 case rejecting a capacity above 1024;
- process-boundary coverage showing a 1,447-byte environment value arrives
  intact in the child;
- preservation of the 64 KiB aggregate process-environment limit;
- backend-specific tests for any target that claims execution of larger
  sequence values.

The profile itself does not establish Stage-1 compiler execution or universal
backend conformance.

## Byte sequence comparisons

Two operands of the same exact or bounded byte sequence type support
`==`, `!=`, `<`, `<=`, `>` and `>=`. Ordering is lexicographic over
unsigned bytes. A proper prefix sorts before its extension. Only logical
elements participate, with no text decoding, normalization or padding.
For example, `[0, 255]` precedes `[1]` when both have type `[byte; up_to 2]`.

The body and SSA interpreters implement each comparison as a single bounded
operation. Its physical cost scales with sequence length. This is ordinary
data comparison and has no constant-time guarantee. The scalar and WebAssembly
lowerers reject the operation until they can represent sequence comparison.
Earlier profiles retain their existing scalar comparison rules.

## Filtered filesystem listings

The reference and SSA executors implement `fs_list_files(depth, suffix)`
under one declared `fs_list` effect and an explicit filesystem root grant.
The depth is a u64 from 1 through 4096. Direct children are at depth 1.
The suffix is a byte view of at most 64 bytes without NUL or slash. An
empty suffix matches every regular file. The operation skips symlinks and
returns relative names in unsigned byte order, separated internally by
slashes. It preserves full names, including paths longer than the indexed
snapshot API's 64-byte limit.

The result has type `[[byte; up_to 4096]; up_to 4096]`. Traversal can
visit at most 1,048,576 entries, including unrelated files. The returned
names may occupy at most 1 MiB in total. Exceeding a bound or encountering
a traversal error rejects the request without returning a partial listing.
A listing confers no permission to read file contents. It records the
ordered names' digest and gives no atomicity guarantee for a changing tree.

## Captured external artifacts

`structured_publish(path, schema, pages, pointer) -> u64` selects an
existing external JSON object in captured byte pages. For example a tool
can pass the artifact inside a compiler reply to a second process without
reconstructing its implementation-specific fields. The selected object
must carry the requested string `schema_version`. The nominal envelope
`mncs.structured-artifact/1` requires a typed writer and is refused here.

The operation requires the declared `structured_write` effect and a
structured artifact grant. The relative path and UTF-8 JSON pointer each
accept up to 1024 bytes. The schema accepts up to 64 bytes. An empty
pointer selects the root. As with `structured_decode`, the input accepts
up to 1024 pages of 4096 bytes and the whole document must fit the
structured JSON limits. The selected object is reserialized as compact
JSON. The output byte count and digest refer to that serialization.
Consumers remain responsible for validating domain identities. Realized
writes replace the destination atomically after validation. Observation
alone leaves the destination untouched.

Profile 0.19 also accepts `module` as a field name in record declarations,
literals and projections so wire records can name a qualified target.

### Paged SHA-256

`sha256_pages(pages)` accepts up to 1024 ordered byte sequences of up to
4096 bytes each and returns the same 32 bytes as hashing their concatenation.
Empty pages contribute no bytes. The operation requires the existing
`sha256_digest` grant. Both execution engines stream the pages in order.

For structured input, see the JSON page rules in [native applications](native-application-cache.md).

## Bounded page folds

A functional update to an exact sequence of byte views accepts an element
with a smaller static view capacity. For example, a 1024-byte view fits a
4096-byte page slot and retains its live length. The outer sequence must
still have an exact bound. Element types must match.

The reference model and SSA execution accept an explicit step budget from
1 through 128,000,000. This separate runtime ceiling applies across source
profiles. It allows a single invocation to process a 64 KiB document with
private cursor and digest state. The caller's default budget, process
limits and VM limits are unchanged.
