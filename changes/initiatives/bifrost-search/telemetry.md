# Captured histories and trace reads

[Initiative](design.md) · [Layout](storage.md) · [Ranking](engine.md#ranking) · [Exgentic](qualification.md#agent-telemetry)

## What gets faster

[Full engine schematic](architecture.svg)

Improve the cost of writing, storing and reading captured telemetry
independently of whether anyone runs a search. Existing UI, SDK and
verification callers should benefit from the first storage release.
These are design targets. No integrated speedup has been measured.

| Operation | Work the design removes | Work that remains |
|---|---|---|
| Append | No new history or indexing wait on the acknowledgment path. | Receive the full capture, append it to the WAL and commit its fence. |
| Publish a growing history | Share exact parts where beneficial. With postings enabled, analyze distinct eligible content once per analyzer. | Inspect incoming bytes, verify equality, encode envelopes, endpoints and new parts. Publication must keep up with ingestion. |
| Rewrite | Drop unreachable parts and rebuild sharing across surviving rows in the new region. | Respect file, tenant, policy and memory boundaries. Publish new references atomically. |
| Waterfall or model usage | Skip logical message decoding. Read typed IDs, times, dimensions and usage only. | Find eligible files, apply visibility and combine metadata across partitions. |
| One span | Avoid expanding sibling histories. Gather selected message and part pages together. | Reconstruct every original byte or typed value requested for that span. |
| Timeline or verification | Use exact trace keys and reuse decoded part pages within the request. | Return all required records. A full transcript still costs its full response bytes. |

For 100 calls that append one distinct message each, the inputs contain
5,050 occurrences. With prefix encoding and ideal region fit,
100 unique one-part messages require 100 prefix nodes and 100 call endpoints. The writer still receives
all 5,050 occurrences. Neither these counts nor the parsed repetition rate
predict compressed savings or lower latency.

Compare against ordinary Variant at equal durability, capture, resources
and load. Track distinct bytes encoded and analyzed, publication CPU and
throughput, settled bytes, range requests, bytes decompressed and p99 by
read type. Report improvements and regressions separately. The existing
[acceptance bounds](qualification.md#agent-telemetry) protect throughput
and retrieval tails. Passing those bounds alone cannot establish faster
writes or faster existing reads.

## Storage eligibility and tool histories

The [Variant sequence codec](../../completed/2026/bifrost-search-history.md)
works on declared arrays, including JSON arrays encoded as strings in
Variant. A custom workflow can bind `context.steps` as the key `steps`
in column `context` for storage alone. Its elements remain opaque to
search. The [table policy](interfaces.md#generic-table-policy) also lets a
source independently declare message semantics. No automatic detection.

| Captured value | Storage behavior | Search and retrieval |
|---|---|---|
| Ordered model inputs and outputs | Managed trace paths are eligible by default. Share repeated elements and parts within each path. | The message mapping below supplies fields, roles and positions. |
| Tool call, arguments or result repeated in later input | Retain each recorded ID, name, envelope, position and retry. Reuse exact compatible parts, including large results. | Restricted arguments and results keep their class even inside a user message. |
| One tool execution per span | Keep each row, including any standalone argument and result values. Never synthesize an array from the timeline. | Trace access orders the recorded spans. Individually mapped payloads retain their sensitive selection rules. |
| Gateway call | Share declared request arrays from the first storage release. | Existing authorized SQL reopens the captured call. No gateway message index or discovery source is implied. |

## Gateway request histories

The [gateway table owner](../../../crates/vala/bifrost-storage/src/tables/gateway/calls.rs)
declares these storage paths on `bifrost.gateway.calls.request_payload`
at creation. Use the captured operation, ingress dialect and actual
native array at the declared path. A provider chosen during fallback
cannot change the meaning of the recorded input.

| Captured request | Literal key path |
|---|---|
| [OpenAI Chat Completions and Anthropic Messages](../../../crates/wyrd/wyrd-testing/tests/gateway/native.rs#L675) | `["messages"]` |
| [Gemini and Vertex GenerateContent](../../../crates/wyrd/wyrd-testing/tests/gateway/native.rs#L677) | `["contents"]` |
| [OpenAI Responses](../../../crates/skald/skald-spec/src/wire/openai_responses.rs#L326) | `["input"]` when the stored value is an array of items |

For example, a second request may repeat a tool call and append its
result. [Invocation capture](../../../crates/wyrd/wyrd-server-gateway/src/invocation.rs#L1274)
selects the request under the admitted policy. [Redaction](../../../crates/wyrd/wyrd-server-gateway/src/capture.rs#L367)
replaces secrets and inline media before encoding the Variant. Only the
final Bifrost writer considers sharing. Keep elements restricted, including
nested tool data. Preserve IDs, order, redactions, object references and
all other fields. Reopen either row independently through existing SQL.
Forge rebuilds from surviving rows with the same rules.

Scalar prompts, missing payloads, unsupported shapes and continuation
IDs never supply history. Leave `response_payload` intact under ordinary
Variant encoding, including [stream event arrays](../../../crates/wyrd/wyrd-gateway/src/adapter/stream.rs#L194).
Both streaming and buffered calls can have eligible requests. Never
join events, fetch media or copy payloads into linked attempt spans.

Preserve [nonblocking capture](../../../architecture/wyrd-design.md#principal-model),
tenant and deployment scope, and [payload-read permission](../../../architecture/bifrost-design.md#public-surface)
even for predicates. Keep protected references within the same authorized
deployment scope. Metadata-only reads skip payload frames. Sharing changes
neither capture selection nor access. Provider-specific message search
requires its own explicit mapping and approval.

## A table describes the content

The [trace projection](../../../crates/vala/bifrost-storage/src/tables/traces/projection.rs)
already emits typed identifiers, links, model, operation, conversation,
usage and Variant attributes. Consume these same logical batches from OTLP
and server-described bulk input. Keep capture policy, redaction, projection
and acknowledgment unchanged. The trace owner supplies the following
bindings. Generic storage and Oracle receive field operations without
knowledge of attribute spellings.

| Logical selection | Captured source | Default |
|---|---|---|
| `input`, `output` | `gen_ai.input.messages`, `gen_ai.output.messages` | Share and index captured ordinary text. Search both. |
| `system_instructions` | `gen_ai.system_instructions` and system messages | Explicit selection, posting opt-in. |
| `tool_arguments` | `gen_ai.tool.call.arguments` and typed call arguments | Explicit selection, posting opt-in. |
| `tool_results` | `gen_ai.tool.call.result` and typed responses including replay in input | Explicit selection, posting opt-in. |
| `retrieved_documents` | `gen_ai.retrieval.documents` | Explicit selection, posting opt-in. |
| Trace, incoming target, conversation | Log and span owning binary ID, each link target, promoted conversation ID | Exact lookup, with independent membership. |
| Agent, model, operation, tool | Typed columns where present, otherwise authorized named attributes | Dictionary equality or exact scalar equality. |

A custom table can bind `events.context` at the literal object key
`turns` as `dialogue` with the same `messages_v1` grammar. It can separately
bind `summary` as text and `request_id` as an exact key. No trace columns
are required. Use row identity for hits. Qualify sensitive subfields by
binding, for example `dialogue.tool_results`. Reject ambiguous names.
A physically shared value never transfers authorization between fields.

## The supported shape

This grammar applies to message search. Storage-only arrays need no roles or parts.
Read a native Variant array of message objects or a valid UTF-8 JSON string
encoding that array. Resolve keys literally, including dots. Preserve each
message's optional string `role` and ordered `parts` array. Recognize
`type=text` with string `content`. Classify by the recorded source,
message role and explicit part type before generating occurrences.

- A `system` role routes ordinary text to instructions. A `tool` role or
  `tool_call_response` routes response text to tool results, including
  typed text children in a `response` array. A `tool_call` exposes only
  its `arguments` under tool arguments. Never let an outer message make
  these fields ordinary text. Keep each nested leaf separate and retain
  its inner path for exact replay. Use the recorded outer kind for
  filtering, so nested response text still has kind `tool_call_response`.
- In explicitly mapped sensitive values, accept plain captured strings,
  typed text parts and string leaves of structured arguments and results.
  For instruction and document objects read their text or content member.
  Preserve array order and traverse object members in recorded order.
  Parse strings representing structured arrays or objects before extraction.
  Skip reference targets, binary values, marked redactions and unknown
  typed parts. Never fetch referenced content or tokenize JSON syntax.
- Preserve absent or null roles. They cannot satisfy a supplied role.
  Resolve escaped JSON names before classification and duplicate checks.
  Keep unknown objects and extra keys as restricted residual evidence.
  A malformed array, invalid JSON envelope or duplicate recognized key
  in a message binding produces no inferred matches for that binding.
  A supported value that cannot be shared still participates through
  exact extraction.
- Every occurrence retains field, row, recorded role, part kind, zero-based
  message and part ordinals and any nested path. All terms, repetitions
  and gaps of a discovery match must occur in that one eligible text.
  Record the earliest nested occurrence on an otherwise equal tie.

One [message adapter](crates.md#cross-crate-contracts) feeds exact
evaluation, posting construction and winner replay. It can supply the
physical encoder with boundaries and opaque security classes. The encoder
never interprets message types. Without a trusted split the whole element
stays restricted.
Selecting an authorized sensitive field works even without postings.
Opting in requires a version-checked layout edit and affects future output.
It never broadens the default selection or grants access.

## Reversible local sharing

Scope physical references to one tenant, table, immutable output,
region, field and declared path. Close at the first file, row target or byte-grant boundary.
Never carry a reference across regions. Do not group by conversation or
guess the next message from parent spans.

1. Intern each supported part within its representation and security
   class. Compare full identities on hash hits. Native identity includes
   exact types, values, structure and resolved names, independent of local
   dictionary IDs and widths. Rebuild valid metadata on replay. Preserve
   JSON spelling, whitespace, escapes, separators, numbers and field order.
2. Intern elements by ordered part IDs and remaining envelope. Compare
   flat per-row references with prefix reuse under the [selection rule](../../completed/2026/bifrost-search-history.md#decisions-and-lasting-constraints).
   Keep ordinary encoding for insufficient savings. For prefixes, identify
   an edge by parent, element and the original gap before that element
   (empty for native arrays). Keep each distinct edge once. Rows retain
   terminals per binding, array boundaries and closing gaps plus unbound
   fields once per row. Restore the complete logical Variant. A terminal
   can have children. Retries add endpoints. Repeated messages at different
   depths remain distinct. Never retain another full copy of a shared value.
3. With message indexing enabled, intern searchable text independently
   by exact decoded UTF-8 bytes and analyzer across eligible bindings
   within one security class.
   Keep text dictionaries and postings separate across classes, even
   for identical bytes. Compare on collisions. Reference source slices
   for decoding. Persist byte length and the [Bifrost content digest](../../../architecture/bifrost-design.md#table-and-row-identity)
   (XXH3-128) once per distinct decoded text for routing the exact
   statistics exchange. Only byte comparison establishes equality.
   Two JSON spellings can share postings while retaining distinct
   physical parts. Separate each field's uses
   and sensitivity. Index once per distinct eligible text per analyzer
   within the region. Field statistics still require global authorization.
4. The search index owns occurrence mappings. Use direct row and ordinal
   references for flat or canonical values. For prefixes, number nodes
   by depth-first traversal. Emit endpoints at a node before
   its children. Store each node's half-open range of descendant endpoints,
   including its own. Link text to message uses, then to prefix nodes
   and their ranges. Intersect visible endpoints and field filters.
   Merge overlaps for membership only. Preserve provenance and repeated
   positions when choosing the best occurrence. Never copy every
   descendant span ID into each part's posting.
5. Use a fixed, pre-reserved allowance for each build. Charge dictionaries,
   stacks, edges, endpoints, reverse mappings, encoded pages and close
   scratch before allocation. If a row cannot fit alongside earlier rows,
   undo its tentative entries, close the region and retry it once in an
   empty region. There, admit bindings in declared order, preserving each
   non-fitting value canonically. If close fails admission, revert the
   uncommitted rows to canonical values.
   Rebind direct occurrences or decline affected postings before emission.
   An actual corrupt read or write error fails. Release all reservations.

In the prefix candidate for A, AB, ABC, ABD, BD and a second AB,
the A node has a B child with two endpoints of its own and two children C and D. A separate B descends
from the root. Searching B reaches five calls. The shared AB prefix does
not erase either retry. One text repeated in ten eligible spans gives ten
hits and one statistical document in that field. Three matching parts of
one span give one hit. All encodings must give the same results.

## Reconstruct only requested evidence

Keep typed dimensions and the nonhistory Variant projection independently
readable. Shred other paths with the ordinary Variant owner. Both native
and Arrow readers restore selected logical values before projection to
callers. Load flat row ranges or walk selected parent chains iteratively.
Collect unique element and part pages for the selected batch, coalesce
adjacent ranges, then replay each sequence in forward order.
Use independent Zstd payload frames targeting 64 KiB. Chunk large values,
isolate large tool results and keep restricted classes in separate frames.
Share physical parts only within the same security class. Exclude bound
history values from ordinary Variant shredding so it cannot duplicate them. No request per ancestor. A full timeline still pays for the
complete reconstructed response. Measure physical overfetch separately
from logical decodes.

| Consumer | Selection on one authorized cut |
|---|---|
| [Waterfall](../../../crates/wyrd/wyrd-server-analytics/src/observe/sql.rs) | Probe all target rows across hours. Compute whole-trace bounds before continuation. A highlight window cannot restrict membership. Page by start and span ID with one extra row. Read zero prompts. |
| [Span detail](../../../crates/wyrd/wyrd-server-analytics/src/observe/sql.rs#L1746) | A search hit supplies the trace ID, span ID and winning `wyrd_row_id` to the existing detail read. Recheck visibility and match all three. If that row is gone, report it unavailable. Never substitute a sibling capture. Reconstruct the original evidence. Preserve ordinary pair-only reads. |
| [Hosted verification](../../../crates/wyrd/wyrd-server-verification/src/hosted/traces.rs) | Only the target trace, start then span ID. Keep the 10,001st row overflow probe, existing missing and late behavior, deadline and terminal errors. |
| [SDK timeline](../../../crates/shared/wyrd-client/src/bifrost/facade.rs) | Find visible link rows targeting the requested ID, union their owning trace IDs with the target, then fetch every visible sibling in that set. Order by start, trace ID and span ID. Keep the first per trace/span pair. Never follow another hop. |

Probe all eligible files including late or overlapping partitions. Use
compatible indexes on committed hot objects and published files. Scan
uncovered ranges and live inputs exactly. Verify complete keys before using
a link. A hidden link cannot admit a sibling. Conversation equality spans
midnight independently of links. Never manufacture a missing ID. Aggregate
model usage at call granularity before joining to tool children using
recorded keys. One call with three tool spans contributes its tokens once.
Forge rebuilds from surviving rows, preserving original mappings and
dropping unreachable parts from replacement objects.
