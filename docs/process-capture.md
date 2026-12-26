# Paged process results

A caller with the existing process_run effect may request the nominal
`mncs.std.process.v1.ProcessCapture` result. It has the nine ProcessResult
fields. Each output stream uses `[[byte; up_to 4096]; up_to 1024]`. Concatenate
pages in order, preserving every byte including NUL and non-UTF-8 values.
Empty output has no pages. Both streams are independently limited by the
request and the runtime maximum of 4 MiB each. A truncation flag denotes
lost bytes at capture. Callers must still check timeout, status and success
before accepting a result.

The existing ProcessResult and lifecycle observations retain their
1024-byte views and window truncation flags. Both interpreters share the
result decoder. Grants, deadlines and containment checks are unchanged.
The new record requires the matching Stdlib. The executable contract is
in the Stdlib process-capture example. It checks a full page, a binary
tail and a clipped stream. The Test consumer exercises a multi-page JSON
report with both Process and Application records in scope.
