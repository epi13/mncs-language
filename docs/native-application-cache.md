# Compiled native-application reuse

`mncs run-app` uses the generic `mncs.compiled-native-artifact-cache/1`
admission path. The cache stores a backend `EmbedArtifact` plus an inspectable
record under a content-addressed key. A hit still opens a fresh execution
session, so cache reuse never becomes a semantic authority or a session that
can leak grants between invocations.

The key binds:

- source content and canonical source locator;
- recursively hashed library contents;
- compiler identity, the embedded build receipt digest and compiler-inventory identity;
- language profile and backend identity;
- capability/grant identity; and
- optional exported-interface identity.

Changing any input selects a new slot. A missing slot is a normal miss; a
present corrupt, stale, or artifact-identity-mismatched slot fails closed.
`--no-cache` provides an explicit ephemeral path. Callers that launch
descriptors from temporary working directories can share a stable cache with
`--cache-dir PATH` or `MNCS_NATIVE_APPLICATION_CACHE_DIR=PATH`.

For repeated calls from a trusted checkout, pass `--workspace-cache ROOT`
to `mncs run-app`. Supply the checkout root even if the descriptor is
temporary. The compiler asks Git for the common directory and uses
`mncs-native-application-cache` there. Linked worktrees share a bounded
storage pool. The first 16 hexadecimal digits of the canonical executable
path’s SHA-256 select a toolchain namespace. Exports and checkouts without
writable shared storage use `ROOT/.mncs/cache/toolchains`. The compiler
only runs Git for this opt-in mode when ROOT has a Git marker.

`--no-cache` always disables caching. Otherwise `--cache-dir` takes priority,
followed by `MNCS_NATIVE_APPLICATION_CACHE_DIR`, then `--workspace-cache`.
With none selected, the descriptor-local default is unchanged.

Applications can request host effects only through explicit launcher grants.
`--grant-read capability=path` copies one file into the call as a bounded
snapshot and retains the existing 64-byte limit. For Profile 0.19, use
`--grant-read-page capability=path` with an explicit
`let page: [byte; up_to 4096] = host_read();` to read one file of at most
4096 bytes. The compiler emits `blob_read_page` for that type. Both body
and SSA execution refuse oversized grants. The launcher reads at most one
byte past the selected bound and rejects overflow without truncation.
An inferred read still selects the original 64-byte operation. Page grants
have distinct application cache identities.

`--grant-time capability`
authorizes `clock_read()` for that capability; the effect observes the host
wall clock in epoch milliseconds. Both grant forms are checked against the
descriptor's `required_capabilities`, passed to each fresh call, and included
in the admission key. Neither option grants general filesystem or clock
access.

`MNCS_NATIVE_CACHE_TRACE=1` reports hit/miss, key, artifact identity, and cache
root on stderr. RAVEL, Actions native applications, Debug native applications,
and the provider applications all use the same launcher and therefore the
same generic cache contract; they do not maintain repository-specific caches.

Storage is disposable and bounded automatically on publication. Each cache
root retains at most 2 GiB of unique payload data and records, 128 admission
entries, and 14 days of unused entries. Successful reads refresh recency.
The limits can be set with `MNCS_NATIVE_APPLICATION_CACHE_MAX_BYTES`,
`MNCS_NATIVE_APPLICATION_CACHE_MAX_ENTRIES`, and
`MNCS_NATIVE_APPLICATION_CACHE_MAX_AGE_SECONDS`; invalid settings use the
defaults. An artifact larger than the byte limit still executes and is not
retained. Limits count logical file bytes, so compressed filesystems may use
less physical space. Corrupt records, unrelated files, symlinks, and entries
containing additional local files are preserved rather than reclassified as
disposable data.

Consumers that isolate toolchains in sibling 16-digit hexadecimal namespace
directories can explicitly set `MNCS_NATIVE_APPLICATION_CACHE_STORAGE_ROOT`
to their common parent. These namespaces then share one byte/entry budget,
one process lock, and one payload pool. Only an immediate parent of the
selected namespace is accepted; this setting cannot widen cleanup to an
arbitrary ancestor. Test supplies this scope for its inferred cache, so more
worktrees or toolchain namespaces do not multiply the storage allowance.

Different admission keys that produce byte-for-byte identical complete
artifact envelopes share a payload through hard links where supported.
Every key and its admission checks remain distinct. The payload hash covers
the complete envelope, including contracts and metadata; matching embedded
bytecode alone never authorizes reuse. Filesystems without hard-link support
retain independent bounded copies.

Readers and publishers coordinate with an operating-system file lock that
is released on process exit. A publication atomically exposes its record
and payload together. The next writer removes incomplete pending
publications after obtaining exclusive access. Eviction waits for readers
to finish loading and validating an artifact; loaded sessions retain their
own artifact data. Existing cache records remain readable and are subject
to the same retention limits on subsequent publication.

## Structured executable entries

`mncs run-structured ENTRY REQUEST RESULT` invokes a native application
with only the entry's listed structured capabilities. Each argument is an
artifact path relative to the caller's working directory. The descriptor
path is relative to the entry file. Options supplied after ENTRY cannot
add grants or change the budget. The CLI rejects duplicate paths, absolute
paths, names containing `..`, and an incorrect argument count.

An entry is JSON with an optional first interpreter line. For executable
files on systems with GNU env, set MNCS to the compiler executable.
The same file can be passed directly to `run-structured` on other systems.

```text
#!/usr/bin/env -S -- "${MNCS}" run-structured
{
  "schema_version": "mncs.structured-entry/1",
  "descriptor": "application.json",
  "arguments": ["REQUEST.json", "RESULT.json"],
  "structured_grants": ["artifact"],
  "step_budget": 1048576,
  "request_byte_limit": 1048576
}
```

The optional request limit further restricts the first input file.
The runtime still enforces structured artifact bounds and schema checks.
Grant only trusted entries and applications the ability to write outputs.
The embedded receipt binds source inputs, target, build profile and compiler
configuration. This separates debug and release artifacts in a shared cache.

## Typed process receipts

For a captured JSON document, profile 0.19 also provides
`structured_decode_project(pages, pointer, policy)`. It applies the same
typed projection policy as `structured_project` at the selected JSON pointer.
Use an empty pointer for the root. The policy is a byte view of at most
4096 bytes. This requires `structured_read` authority. A missing pointer,
invalid projection or trailing second document fails decoding. Split
line-delimited responses into individual documents before projection.

Profile 0.19 supports `structured_decode(pages, pointer)` for JSON in
memory. Declare the `structured_read` effect and its structured grant.
The decoder never resolves a file path. Check the process exit status,
timeout and truncation flags before interpreting either stream.

```mncs
// Read the unsigned value at /count from the complete stdout stream.
let count: u64 = structured_decode(capture.stdout, [47,99,111,117,110,116]);
```

The input admits up to 1024 pages of 4096 bytes each. The decoder parses
one complete document and applies structured depth, node, string and
collection limits before resolving a UTF-8 JSON Pointer of up to 1024
bytes. An empty pointer selects the root. The expected type controls
the projection. Declared fields are required and extra fields are ignored.
A missing pointer, malformed input or incompatible type fails the call.
Use identity-safe artifact ingress when canonical identity is required.

In profile 0.19, `record` can name a field in a receipt. A typed argument
can also determine a generic sequence capacity for a sibling sequence
literal. The compiler checks its length and element type against the
inferred signature. Literal-only calls still require explicit parameters
when no other argument establishes the capacity.

## Structured views and paged reports in profile 0.19

`structured_project(path, schema, policy)` requires structured read authority.
It checks the external schema before projecting into the expected type.
The policy is a JSON object of up to 4096 bytes. The path limit remains 1024 bytes. Dot-separated keys name
fields and `*` visits each array element. String rules rename a sibling,
rejecting conflicting names. Numbers, booleans and empty objects supply
missing or null fields. Parent defaults apply before child defaults.
For example, `{"scope.module_name":"module","rows.*.position":{},"rows.*.position.line":0}`
adapts a reserved name and optional locations. Generic envelopes and
top-level schema changes are refused. Identity-bearing reads continue to
use `structured_read_identity`. The recorded input digest covers the original bytes.

Two explicit rules handle optional heterogeneous data. `{"object":true}`
keeps an object or substitutes an empty object for any other input,
including a missing field. `{"scalar":true}` projects a scalar into a
record with string fields `kind` and `text`. The kinds are `missing`,
`null`, `boolean`, `number` and `string`. Missing and null have empty text.
Strings are decoded, booleans use lowercase JSON spelling, and numbers
use decimal notation without an exponent. Binary64 values with no
fraction are formatted as exact integers. Objects and arrays fail scalar
projection. These rules are opt-in and do not change ordinary typed reads.
For example, `{"rows.*.data":{"object":true},"rows.*.data.x":{"scalar":true}}`
lets the application distinguish a missing value from a supplied null or
numeric string. The same document and projected value limits apply.

`structured_encode(value)` uses structured write authority and returns typed
JSON with a final newline in up to 1024 pages of 4096 bytes. It writes no file.
An entry may return a record named `PagedApplicationExit` with this page
sequence as stdout, i64 exit_code and up to 1024 bytes of stderr. The CLI
concatenates pages in order. Flat ApplicationExit limits remain unchanged.

### JSON page projections

For identity projections, `{"object_pages":{"omit":["id"],"omit_prefixes":["_"]}}`
requires an object and emits compact JSON pages without its immediate
`id` member or immediate keys beginning with `_`. Nested keys remain intact.
Specify either or both lists. Each item must be a nonempty string.

For ASCII wire formats, `{"ascii_json_pages":true}` escapes DEL and higher
scalars as lowercase UTF-16 escapes, including surrogate pairs. The escaped
result is limited to 4 MiB. `{"nullable_ascii_json_pages":true}` maps a
missing field to the pages for null. Number formatting follows json_pages.

In Profile 0.19 a field policy of `{"json_pages":true}` emits compact JSON
with sorted object keys and UTF-8 strings into up to 1024 pages of at most
4096 bytes each. Pages end on character boundaries. Concatenate them without
separators to recover the JSON encoding. An explicit null emits `null`.
Missing fields fail unless the field uses `{"nullable_json_pages":true}`,
which encodes a missing field as `null`, or `{"optional_json_pages":true}`,
which returns zero pages only for a missing field. Every present value
produces at least one page, including explicit null and empty collections.
The structured document limits still apply. Use `sha256_pages` to digest the resulting byte stream.

Use `{"text_pages":true}` for the decoded UTF-8 bytes of a required string.
The projection emits no JSON quotes or escapes. It consumes the longest
whole-character prefix that fits in each 4096-byte page, so identical
strings have identical boundaries. An empty string produces zero pages.
Missing and non-string values fail. For example, the rule
`{"rows.*.text":{"text_pages":true}}` projects the text field of each row.
The same page and structured document limits apply.

Use `{"json_document":true}` to decode a required string containing one JSON
value before projecting its descendants. The input string and decoded tree
must each fit the structured limits. The outer schema remains authoritative.
An empty array rule `[]` supplies an empty collection for absent or null
fields and preserves a supplied collection.

Use `{"if_missing":0}` to supply a default only when a key is absent.
An explicit null reaches the next rule or the typed decoder unchanged.
Allowed defaults are numbers, booleans, empty arrays and empty objects.
A bare default continues to replace both missing and null values.

Use `{"object_items":true}` to keep only object rows of an array in
source order before applying descendant rules. An absent field becomes
an empty array. Any present non-array value, including null, fails.
The original document must still meet the structured input limits.

Use `{"object_view":true}` to distinguish absent or non-object values from
empty and populated objects. The result has `present`, `nonempty`, and
`value` fields. Only objects are present. The value is the original object
or an empty object, so subsequent projections can supply field defaults
without changing the presence flags.

Use `{"text_prefix":512}` to retain the longest complete UTF-8 prefix
within a byte limit from 1 through 4096. The field must be a string.
A leading scalar wider than the limit yields an empty string. Use this
only when the consumer explicitly accepts a truncated value.

Use `{"text_chunks":1024}` to include UTF-8 byte counts with each chunk.
The width must be an integer from 4 through 4096. For example, projecting
`"é"` produces `{"chunks":[{"bytes":"é","length":2}],"byte_length":2}`.
Chunks end on scalar boundaries. Empty strings yield an empty collection
and a byte count of zero. The 1024-page limit still applies.

Captured JSON for `structured_decode`, `structured_decode_project` and
`structured_publish` can contain
up to 131,072 values across the entire document, including unselected
subtrees. Each projection rule checks its intermediate result against the
capture limit, even when a later rule would shrink the result. This accommodates compiler responses with embedded VM artifacts.
Typed file reads and `structured_encode` retain the 32,768-value limit.
Both paths retain the 4 MiB, depth 64, 8192-item collection and 1 MiB
string limits. A published document can exceed the typed file read limit.

### Digest-only inputs

Repeat `--grant-sha256 name=path` to supply the raw 32-byte SHA-256 of
each regular file. Use `name=-` once for binary stdin, which is consumed
before the application context is built. The application declares
`effect host_read authorized_by name` and reads a byte page with
`let hashes: [byte; up_to 4096] = host_read();`. Each capability receives
the concatenated digests in argument order, including repeated paths.
No file contents are included in the grant. Use separate names for
other grant kinds. A call accepts up to 128 inputs of at most 1 GiB each.
Missing files and overflow fail before execution. The launcher streams
each input again on every invocation, including cache hits.

### TOML input

For a TOML file use `structured_project` with the explicit transport label
`mncs.structured-toml/1`. The read uses the same relative path, structured
grant, size limits and original-byte provenance as a JSON projection.
File extensions have no effect. Ordinary JSON and identity reads keep their
existing contracts.

The projection starts with `document`, the decoded TOML table, and `pages`,
the same table encoded as compact JSON before projection. The latter is
a sequence of up to 1,024 UTF-8 pages of up to 4,096 bytes each. The owner
checks its own schema inside `document`. For example, the projection
`{"document.answer":"count"}` exposes `count = 42` as `document.answer`.
The original `count` key remains in the pages. Consumers can omit pages
from their input record when they only need typed fields.

Dates, times and non-finite floats are refused because converting them
to JSON would change their type or value. Syntax errors identify a byte
offset without including the input line. The TOML reader does not infer
or resolve paths found in the document.

### Inspecting heterogeneous configuration fields

A structured projection can preserve the type of a field even when its
value is unsuitable for ordinary typed decoding. The rule `{"inspect":"value"}`
returns `kind`, `text`, `blank` and `integer`. The possible kinds are
`missing`, `null`, `boolean`, `integer`, `unsigned` (above signed 64-bit range),
`float`, `string`, `array` and `object`. By default only strings supply text and a
Unicode whitespace test. Only signed 64-bit integers supply the numeric
field. Other fields have empty, false or zero defaults. Check the kind
before consuming them.

Add `"scalar_text":true` to a value or values rule to include the JSON
spelling of booleans and numbers in `text`. The original kind and integer
fields are unchanged. The text byte limit also applies to rendered scalars.
Null, missing, array and object values still have empty text.

The rules `{"inspect":"values"}` and `{"inspect":"rows"}` return the field
kind and an `items` array. Non-arrays have no items. Values inspect each
element individually. Rows retain one entry per original element with
`is_object`, the original `keys`, and the original object in `value`.
Non-object rows carry empty keys and an empty object. For example,
`{"rows":{"inspect":"rows"},"rows.items.*.value.id":{"inspect":"value"}}`
distinguishes a malformed row from an object missing its ID. Existing
projection and artifact bounds apply after each rule.

Both array modes return the original element `count`. With
`{"inspect":"values","limit":4096}`, an oversized array retains its count
and returns zero items. Compare the count to the limit before using items.
This permits reporting a field error without admitting a partial array.

Use `{"inspect":"values","limit":64,"text_limit":1024}` to observe up to
64 elements with a 1,024-byte UTF-8 bound per string. With `text_limit`,
each observation has an `overflow` flag. Oversized strings keep their kind
and return empty text with the flag set. A consumer must check the flag
before using the text. This also works for a single `value`. Without
`text_limit` the original inspection shape is unchanged.

## Executable launchers

Only invoke `mncs run-launcher FILE [ARG ...]` on trusted executable files.
A launcher has the authority of the invoking user and can replace the
current process on Unix. Ordinary native application results never dispatch
a launcher. The executable starts with a shebang ending in ` run-launcher`,
followed by a JSON object within a combined 64 KiB limit.

```json
{
  "schema_version": "mncs.launcher/1",
  "descriptor": "../native-applications/selector.json",
  "step_budget": 2000000,
  "inspect_arguments": 1,
  "routes": {
    "suite": {"program": "@self", "prefix": ["test"], "skip": 0}
  }
}
```

The selector receives up to the first 256 arguments as requested, with
invalid UTF-8 replaced for inspection. Success selects one of up to 64
routes by exact stdout bytes. A failed selector or unknown route stops
dispatch. The route can skip inspected arguments and prefix literals or
paths. Remaining arguments retain their original OS representation and
stdin passes through. A default_argument applies only to an empty tail.

A nonempty program_env override takes priority over program. Use `@self`
for this compiler, a name for PATH lookup, or a path resolved relative to
the executable launcher. Path objects use relative, optional root_env and
suffix, or an override_env for the entire path. default_paths fills unset
or empty variables. prepend_paths adds existing directories ahead of
inherited search paths. Treat the environment and executable search path
as trusted inputs.
