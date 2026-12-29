---
id: SPEC-bifrost-search-history
revision: 2
status: approved
---

# Share repeated Variant sequences and reopen any row exactly

[Finalized design](design/notes.md) · [Table policy](../../initiatives/bifrost-search/interfaces.md#generic-table-policy) · [Release order](../../initiatives/bifrost-search/roadmap.md#earliest-benefit-for-agent-telemetry)

A gateway request can repeat a large tool result on every model call.
A workflow can repeat all preceding steps in each new row. Approve one
in-memory storage component that can share those values when doing so
saves space. The caller must still be able to reopen any complete row
without rebuilding its neighbors.

For example, let A be a tool call and B its result. The captured arrays
`[A]`, `[A,B]` and another `[A,B]` have five uses and three row endpoints.
The first row must never acquire B. Both later rows must keep it, even
when one is a retry. No conversation ID, inferred timeline or search
index is needed.

## Component contract

### REQ-001 — One storage owner and explicit eligibility

The Rust caller supplies final-order Variant rows, a fixed scope
(REQ-003), ordered bindings by field identity and literal object keys,
a byte allowance and cancellation. An empty path selects the root.
Only a declared native array or a declared Variant string encoding a
valid UTF-8 JSON array is eligible. Respect the representation selected
by the source. A plain UTF-8 column, typed List or sequence of separate
event rows is outside this contract.

Expose bounded build and selected replay through the
[`bifrost-storage` root](../../initiatives/bifrost-search/crates.md#cross-crate-contracts).
Keep frames and raw references private in `vortex/variant/history`.
Inspect those exports and dependencies. Reuse workspace Zstd and the
existing reservation. No new crate, fork change, catalog lookup, process
state, provider dispatch or dependency on search or execution.

Exercise the same operations on all of these supplied values. Use
repeated inputs that demonstrate actual reuse, so returning every
value unchanged through the ordinary path cannot pass.

| Source | Eligible value |
|---|---|
| [Gateway requests](../../initiatives/bifrost-search/telemetry.md#gateway-request-histories) | Native `request_payload` arrays at `["messages"]` for OpenAI Chat Completions and Anthropic Messages, `["contents"]` for Gemini and Vertex GenerateContent, and `["input"]` for OpenAI Responses items. Scalar input stays ordinary even when its text resembles JSON. |
| [OTel capture](../../../crates/wyrd/wyrd-testing/tests/bifrost/otlp/support.rs#L147) | Embedded JSON at the single literal key `["gen_ai.input.messages"]` in `attributes`. |
| Unrelated custom data | Native workflow steps at `["steps"]` and a root array at `[]`, without message roles or trace IDs. |

Leave an identical undeclared array untouched. The source owner decides
which paths qualify. No automatic path discovery or per-row opt-in.

### REQ-002 — Complete logical replay

After releasing the input and builder, the caller can reopen selected
rows from shared, ordinary or mixed regions. Preserve [Variant types,
values and nesting](../../../architecture/bifrost-design.md#storage-format-and-variant),
outer validity, order, unknown fields and unrelated attributes. Restore
valid metadata. Keep absent keys, explicit nulls, null columns and empty
arrays distinct. Preserve embedded JSON strings byte for byte, including
escapes, separators, whitespace, key order and number spelling.
Malformed JSON and unsupported shapes stay ordinary. Invalid Variant
storage fails the operation.

Compare whole rows against independently held originals, including two
bindings in one column and an unsupported value alongside a shared one.
Check native types directly and compare original string bytes. Verify
the [captured request](../../../crates/wyrd/wyrd-server-gateway/src/capture.rs#L367)
retains redactions and object references without fetching media or
recovering anything removed before capture.

### REQ-003 — Isolate physical sharing and preserve tool evidence

The caller fixes the [tenant](../../../architecture/wyrd-security-posture.md#tenant-and-data-isolation),
table, immutable output and source access boundary, including gateway
deployment scope. Close the region before a scope change. Within it,
isolate references by field, literal path, representation and security
class. Sharing grants no access.

The source may supply ordered part ranges and opaque security classes.
Without a trusted split, keep the whole element restricted. Keep
unclassified bytes restricted and separate classes in payload frames.
Whole elements and prefix edges may share only when their ordered part
boundaries and classes also agree. Identical bytes cannot override that
rule. The codec never infers permissions or class from a role or provider.
[Message extraction](../../initiatives/bifrost-search/telemetry.md#the-supported-shape),
search occurrences and reverse mappings belong to search.

Use identical bytes across each boundary and inspect references and
frame membership. Repeat one identical element with changed part
boundaries, changed classes and the restricted default. Check that no
incompatible envelope or prefix is reused. Exercise a tool loop with
parallel calls, a retry under a new ID, a changed envelope and a large
result repeated inside a user message. Check both supplied classes and
the restricted default. Retain names, IDs, argument and result values,
order and every use.
A restricted result must never enter an ordinary text frame.

### REQ-004 — Reuse exact content without merging rows

Within an admitted sharing scope, store equal elements and equal
supplied parts once. An unchanged part remains reusable when its
envelope changes. Verify full equality on hash hits. Equal native
parts share across dictionary ID and width changes. Different resolved
names or types stay distinct even under forced collisions. Preserve
different JSON spellings separately. Keep unbound fields once per row.
Never retain a second full shared value through residuals or input slices.

Flat references preserve each row's ordered range. The prefix candidate
shares only edges with equal parent, element and preceding JSON gap.
Keep a terminal per row and binding, including at internal nodes.
REQ-007 decides which representation to retain.

For `A, AB, ABC, ABD, BD, AB` with one part per letter, recover 13 uses
and five rows containing B from four parts and six row endpoints.
Compare the replayed arrays, including a repeated element within one row
and a changed separator as separate controls. Verify the separator
survives without duplicating equal payloads.

### REQ-005 — Selective reads perform only required decoding

Use independent Zstd frames targeting 64 KiB, chunk large values and
isolate large supplied tool-result parts. Walk references iteratively
so depth does not consume call stack. Replay in source order. Decode
only required frames, once each per selected batch. A required frame
can include neighboring bytes. Never assemble a sibling history.
Reject out-of-range references, invalid lengths, broken or cyclic parent
chains when present and frame decoding failures without partial results.
Verify correct references against the original rows. This component
accepts only its own opaque in-memory results. Integrity checks on
externally supplied bytes belong to the [persisted layout](../../initiatives/bifrost-search/storage.md#single-object-three-optional-layouts).

In the branching example isolate C as a tool result and give D ordinary
text larger than 64 KiB. On a fresh read of both AB rows compare actual
decoder calls to the independently expected frame set. Skip all frames
exclusive to C or D. Fresh reads of ABC and ABD must exercise the
respective skipped frames. Exercise both an invalid selected reference
and an undecodable selected frame.

### REQ-006 — Fixed capacity and deterministic fallback

Under the caller's [existing reservation](../../../architecture/bifrost-design.md#resource-and-failure-invariants),
protect canonical output first. Fix working and retained-output budgets
in bytes before building. Charge actual backing capacities before growth,
including temporary copies, parsing, compression, close and replay scratch.
Count caller-owned input once. Retained output stays charged until
released. A retry recovers only working space. Identical input, policy
and grant yield identical boundaries and fallback choices regardless of
unrelated process load.

If a row cannot fit beside prior rows, undo its tentative work, close
prior rows and retry the whole row once in an empty region. There, admit
each binding that fits in declaration order. Preserve each other binding
canonically and continue. Commit each row once. Optional close refusal
returns uncommitted rows canonically. Mandatory allocation failure,
corruption or cancellation aborts the operation. Release temporary charges
on every exit.

Honor the supplied `CancellationToken` and [interruption bounds](../../initiatives/bifrost-search/operations.md#one-authority-and-one-resource-owner).
Check at least every 64 KiB of variable-width work or 8,192 fixed-width
entries, whichever comes first, including within a single JSON string.
Check before returning. Verify exact fit, rollover, oversize, close
refusal and two bindings fitting individually but competing for space.
Reverse their order to prove priority. Cancel during parsing and replay.
Check row and element conservation on fallback, no partial success
on failure and no outstanding charges after the last owner releases them.

### REQ-007 — Prove a net saving and justify the shared representation

Use the [fixed growing input](design/notes.md#what-proves-the-optimization)
in a focused in-process check with real compression. Freeze 16 calls
independently of the codec. Each appends one distinct element with
one part of about 4 KiB of reproducible varied text. Keep preceding
elements and gaps byte-identical. Include unrelated attributes and
allow all rows to fit one region.

Verify exact replay for all four representations on the same rows.
Use Zstd level 3 throughout. Target 64 KiB uncompressed frames except
for the single whole-segment frame. Both ordinary controls use identical
canonical buffers in row order with validity, metadata offsets and
data, then value offsets and data. Pack logical spans consecutively
across rows and buffers without padding. These are comparison settings.

| Representation | Bytes to report |
|---|---|
| Ordinary Variant at equal read granularity | Sum compressed lengths with frames closed at 65,536 uncompressed bytes except the final remainder. Exclude unused capacity. |
| Whole-segment diagnostic | Compressed length of one frame covering the same canonical bytes. This exposes repetition already captured by ordinary compression. |
| Flat references | All retained storage for shared elements and parts, ordered per-row references, gaps and boundaries. |
| Prefixes | All retained storage for the same elements and parts with shared edges and row terminals replacing the flat reference sequences. |

For both shared candidates drop the inputs and builder. Count every
backing allocation once at full retained capacity, including frames,
headers, dictionaries, topology, residuals and exceptions. Reconcile
charges independently and report peak scratch separately. Require 136
uses, 16 distinct part payloads each entering shared compression once
and 16 endpoints. For prefixes verify 16 non-root nodes and at most
15 stored inter-element gaps for the 120 gap uses.

Compare replay work on the growing fixture in two modes. Read each
of the 16 rows separately, then all 16 together in one batch. Start
each batch with no decoded frames. Report total uncompressed bytes
decoded and references visited per mode for each candidate. A replay
win requires at least one lower count and no higher count across both
modes. This prevents selecting a favorable row or hiding extra decoding.

**The selected shared result must beat the equal-granularity control
in bytes.** Prefixes must first meet that condition. They must also
beat flat references on retained bytes or achieve the replay win above.
Otherwise use flat references if they meet the byte condition. If
neither qualifies, the component fails acceptance. Record the choice
before freezing the file layout. No dual production format or timing
test is required.

### REQ-008 — Decline sharing when the overhead outweighs reuse

For each eligible region with exact reuse and sufficient capacity,
select sharing when its full retained cost is strictly below the
ordinary compressed cost for the same rows at equal read granularity.
Use the byte accounting in REQ-007, including all shared overhead.
A saving of one byte qualifies. Ties, losses, no reuse or insufficient
capacity to establish benefit keep ordinary storage. Preserve REQ-002
on every fallback. The [bounded decision](design/notes.md#when-sharing-pays)
does not require producing all four comparison outputs per region.

Verify the growing case actually selects sharing. Require ordinary
storage for distinct high-entropy elements and for a weak repeat whose
overhead consumes the saving. Check the decision at equality and one
byte below. Reconcile costs independently of the encoder's decision
and repeat with the same grant to detect unstable selection.

## Acceptance and activation

Every merge preserves [existing Variant storage](../../../crates/vala/bifrost-storage/src/vortex/variant/mod.rs),
[nonblocking capture](../../../architecture/wyrd-design.md#principal-model),
append acknowledgment, authorization and current consumers. No persisted
layout, file I/O, production wiring, migration, table edit or public
surface changes here. Added HTTP requests, SQL or Bifrost statements and
external read waves are all zero. Reuse focused owner checks. No server
journey or benchmark is required for this component.

**Gateway request histories are required for the first production
storage release** alongside managed trace histories and custom opt-in.
That [integration milestone](../../initiatives/bifrost-search/roadmap.md#earliest-benefit-for-agent-telemetry)
owns managed declarations, reader and writer activation and the
[OLAP conditions](../../initiatives/bifrost-search/roadmap.md#functional-handoff--open).
Eligible paths apply to buffered and streaming requests alike. Response
payloads, including stream events, keep ordinary Variant storage. Payload
capture remains opt-in. Gateway full-text search is separate.

The [gateway acceptance checks](../../initiatives/bifrost-search/qualification.md#gateway-storage)
must independently demonstrate real capture through publication and
Forge, exact authorized replay, payload denial including predicates,
metadata reads that skip payload frames and net whole-object savings on
repeated requests before and after rewrite. Component success cannot
satisfy those checks or establish production storage or latency gains.
