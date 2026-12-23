# Shared preparation memory: FIND-8 research restart

Status: exploring. Research restarted at the maintainer's request on 2026-11-24.
Earlier recommendations in this document are withdrawn. No implementation
approach, changed budget, frame-size policy or Arrow change is approved here.

## Problem and desired outcome

A scientist logging a large table must not cause the client to prepare the
whole remaining input repeatedly before checking available delivery capacity.
Buffered rows, direct Arrow writes and experiment tables must reuse shared
preparation and canonical delivery. Throughput matters: preserve buffer sharing,
avoid unnecessary copies and repeated encoding, and keep expensive preparation
on the existing blocking facility.

The maintainer rejects a new allocation mechanism. Wyrd uses dynamic allocation.
The research question is what the current dynamic accounting actually covers,
which allocations the pinned implementation performs, and what FIND-8 proves.
The choice is not assumed to be wider headroom versus smaller frames.

## Constraints and non-goals

- Keep the existing shared byte-budget/guard owner and canonical Bifrost queue.
  No new allocator, ledger, pool, predictor framework or language-specific path.
- The previously agreed shared ExperimentRun ownership and deletion sweep stand.
- No change to Arrow, public configuration or accepted row sizes is proposed.
- No production edits, benchmarks, host-load experiments, commits or task-verdict
  changes are part of this research. Existing review evidence remains historical;
  its incorrect dependency claim is qualified below rather than silently edited.

## Evidence and rationale

Research source: Wyrd `deacb2e275734c5b021aaae96c6b419cde37f144`.
The reviewed candidate `67861a593` and current source both pin Arrow IPC 60 to
`bohmian-ai/arrow-rs` revision `cc90137cae3ce946a77eff045df4440a800e02ae`.
See Cargo.toml's patch section and Cargo.lock's arrow-ipc entry. The matching
local fork checkout is `/home/thorrester/Documents/GitHub/arrow-rs`.

### 1. Dynamic accounting and charging before growth are compatible

`architecture/bifrost-design.md:1394–1437` defines non-reserved ceilings and a
shared ledger: idle owners withhold no resident allocation and governed growth
is charged as it happens. That does not require allocating first and checking
later. The cooperative pool can refuse a requested growth before it happens.
A byte reservation is accounting permission; it is not a preallocated buffer.

`wyrd-queue/src/producer.rs:75–185,255–286` already implements this distinction:
`reserve`, `reserve_sealing` and `ClientByteGuard::fit` update counters. They do
not allocate the number of payload bytes being charged. The existing sealing
headroom is a policy restricting ordinary admission, not resident memory held
by an idle queue. No replacement mechanism is necessary to grow a charge.

The original universal wording, “charge before any memory is allocated,” is too
broad. For example, `Producer::enqueue_rows` calls RowPreflight::prepare before
admitting the resulting batch. Input adaptation already can allocate outside
queued ownership. The client budget is not an operating-system RSS guarantee.
That does not excuse uncharged output capacity retained by the queue.

### 2. The server quotation is not a universal dependency exemption

`architecture/bifrost-design.md:1306–1314` scopes the statement about not
predicting every dependency allocation to Oracle's distributed execution.
Lines 1423–1429 and 1475–1482 explicitly describe the server's baseline outside
the ledger and limits of cooperative accounting. The client has no equivalent
server-owned 1 GiB baseline to inherit.

The Scribe section, lines 881–885, separately requires checked ownership moves
and explicit accounting for temporary overlap. These are compatible with
dynamic growth; they contradict the claim that the server reserves nothing.

Actual Scribe `EncoderContexts::encode/restore` also illustrates the distinction:
transient encoding is performed, then retained encoder context is measured and
charged if it is kept; a busy ledger causes that optional cache to be discarded.
This does not authorize the client to disregard every allocation made by Arrow.
In particular, the concatenated batch is explicitly created by RecordQueue and
retained during encoding, regardless of which library performs the copy.

### 3. The quoted full-body copy and 4× estimate use the wrong Arrow behavior

The pinned fork's `arrow-ipc/src/writer.rs:910–995,2130–2147` routes StreamWriter
through `IpcDataGenerator::write_to_sink`. Its uncompressed record body is a
collection of buffer references, written to the destination without first
copying all column data into a contiguous body Vec. The queue already invokes
this StreamWriter in `sealed_sender.rs:194–208`.

The historical FIND-8 validation instead cited installed Arrow IPC 58.2.0.
That source cannot establish the allocation behavior of the pinned fork.
Consequently “a 500 MB table always creates a 500 MB body copy” and the proposed
universal 4× overlap bound are unsupported. Neither a 5× minimum client budget
nor quarter-sized frames follows from that evidence.

Streaming is not allocation-free. The fork prepares buffers before the capped
output sees the record body:

- `write_array_data` at 2427–2440 creates all-valid bitmaps when source arrays
  have no validity buffer; these scale with candidate row count.
- `reencode_offsets` at 2288–2304 creates offset buffers when a variable-width
  slice starts at a nonzero value offset. Boolean/validity slicing can also
  materialize adjusted bitmaps.
- Metadata and buffer descriptors are allocated before writing the body.
- Dictionary encoding still uses a body Vec at 1094 onward. However the shared
  registered-schema mapper does not expose Dictionary or View types as ordinary
  wire types (`wyrd-types/src/schema.rs::dtspec_from_arrow`). Do not cite their
  mere presence inside Arrow as a demonstrated public experiment-table defect.

Thus the oversized-candidate problem remains real for supported types, even
though the quoted universal body-copy explanation is wrong. A source-derived
example is a large supported numeric column without a null bitmap: Arrow
creates a bitmap for the full candidate before the output cap can refuse it.
A large nonzero-offset string slice can prepare its full offset vector.
These are source traces, not measured peak-allocation results.

### 4. The late-accounting defect survives the dependency correction

`SealedBatchSender::send` at 88–96 and `send_leading` at 115–125 call encode_ipc
before `seal` reserves the frame at 141. CappedBuffer can grow to the message
ceiling before the handle's byte budget is consulted. Parallel direct sends
can do this concurrently: DirectSendPermit tracks lifecycle, not memory bytes.

`frame_leading` at `queue.rs:709–723` tries the whole remaining input and then
halves on every error. Therefore oversized candidates can repeatedly incur
metadata/normalization work. The final output cap bounds the destination; it
does not itself bound all work performed before the first destination write.

An additional accounting detail relevant to the same owner: CappedBuffer grows
capacity geometrically, but seal charges frame.len(), not frame.capacity().
Those can differ. The accounting contract must distinguish retained allocation
capacity from used encoded bytes rather than claiming they are identical.

### 5. Buffered rows are not proven fully accounted for

`RecordQueue::seal` reserves one output ceiling before `build_frame`.
`build_frame` at 456–461 concatenates the selected rows and then encodes them.
The original admitted rows, concatenated copy and output can coexist. The
existing row charge and frame reservation do not explicitly charge that new
concatenated allocation. Calling it a dependency transient does not establish
coverage: the queue explicitly requests and holds that copy.

Chunks are selected by admitted row weights, not exact IPC size; framing and
metadata still require the capped writer and subdivision. A single row can
also be selected even when its own weight exceeds the chunk target.
The headroom test proves an output reservation remains possible at saturated
admission. It does not prove a complete process-memory peak or all temporary
allocations fit inside the ledger. Dynamic accounting alone does not prove
progress if a revised implementation adds simultaneously held charges.

### 6. The suggested retained_bytes precheck is insufficient as written

`bounded_arrow::retained_bytes` calls Array::to_data and
ArrayData::get_slice_memory_size. It shares data buffers rather than copying
their payload, but “does not allocate” is too strong: to_data/layout can create
small descriptor vectors. RecordBatch slicing also creates descriptors.

More importantly, retained memory and encoded message size are different.
The fork's `arrow-data/src/data.rs:587–656` recurses through full child_data.
For List slices, ArrayData::slice does not narrow that child array, whereas
`arrow-ipc/src/writer.rs::get_list_array_buffers` selects the actual child range
before encoding. A source-derived counterexample is a large List column whose
first row contains one element: the row can encode in a small frame while this
memory measure still counts the whole retained child array. List and Map are
supported by the shared schema mapper.

Using that measure as an unconditional “halve until below the wire ceiling;
otherwise refuse singleton” rule can therefore reject an encodable row.
Even for flat types it omits IPC schema/framing/padding and generated validity
material. It may inform a candidate heuristic, but it is not proof of IPC fit,
a complete temporary-memory bound or a safe new refusal contract.

## Scope and throughput consequences

The affected owner is the client Bifrost ingestion path: buffered inserts,
owned queued batches, direct write_batch and ExperimentRun table delivery.
Rust, Python and TypeScript inherit shared fixes. This is not every
wyrd-client write: Card metadata, Run control requests and Artifact transfers
use other operations. Server resource accounting is separate.

Source inspection supports these costs, not a numeric throughput result:

- Whole-remainder attempts can repeat input-sized normalization and encoding
  setup before finding a frame; selecting an appropriate candidate earlier
  avoids that work without replacing the allocator.
- Descriptor walks and repeated bisection are work too. Repeatedly traversing
  all nested columns for sizing can negate savings; do not assume a precheck
  is free or add a duplicate dtype/IPC sizing engine.
- Frame shrinking increases request/ack overhead and can alter valid-row
  behavior. Blanket headroom growth reduces ordinary admission capacity under
  a fixed total budget. Neither trade-off is justified by the discarded 4×
  calculation.
- The fork already avoids the contiguous uncompressed body copy. That existing
  benefit cannot be reported as a new remediation throughput gain.

## Decisions, alternatives and standards conflicts

Maintainer constraints: dynamic allocation; no new allocation mechanism;
optimized shared preparation; no approved fix until research supports it.
The previous full-overlap prediction proposal and proposed Arrow extension are
withdrawn. No Arrow edit is currently justified. Do not select any of the
original menu options on the basis of the incorrect dependency analysis.

No new standards exception is approved. Treat Oracle's documented limits,
Scribe's ownership rules and the client's own budget scope separately. A claim
that all temporary material is charged, or that all dependencies are exempt,
requires evidence at that owner; neither follows from “dynamic allocation.”

## Concrete proposal for FIND-8

Status: proposed for maintainer agreement, not approved for implementation.
This replaces the earlier allocation-plan and Arrow-extension proposals.

### Memory contract

Keep QueueConfig, its 256 MiB default, 4 MiB frame ceiling, existing 2× minimum
and one-frame sealing headroom unchanged. Keep ClientByteBudget and
ClientByteGuard as the only queue accounting mechanism. No allocator, fixed
scratch pool, worst-case whole-call reservation or dependency change.

The ledger governs retained queued rows, owned queued Arrow batches, sealed
frame capacity, in-flight frames and retained retries. Caller-owned input and
language-bridge payloads retain their existing separate input-memory allowance.
Temporary preparation scratch is bounded by the selected candidate and schema,
but is not claimed to be individually charged by this ledger. That includes
concatenation and Arrow normalization/metadata that die before settlement.
This is an explicit proposed clarification of the client boundary, not an
inference that Oracle grants every client an exception. The budget is not RSS.

Frame accounting charges owned allocation capacity, not just encoded length.
Already admitted row/batch charges stay attached to their source ownership and
are never silently released while shared input is still held or charged twice.

### One preparation and delivery flow

1. Enter the existing queue owner with either admitted buffered rows, an owned
   queued batch, or a borrowed direct Arrow batch. Reuse source batches/slices
   where possible; concatenate only distinct buffered material that requires
   assembly. No whole-table coalescing, copied direct Arrow payload, new adapter
   hierarchy or experiment-side framing loop.
2. Acquire one existing max_message_bytes frame charge before concatenation or
   invoking Arrow's encoder. This is the existing sealing-headroom accounting
   operation, not a buffer allocation. It gates all concurrent preparation
   against the same handle budget. If it cannot fit, return existing pressure;
   restore admitted unsent rows and retain their charges. Never encode first.
   An owned batch must preserve its existing source charge while adding the
   frame charge; do not demand an extra second charge for its source arrays.
3. Choose a leading candidate with at most one message ceiling of logical body
   material before encoding. Reuse the bounded_arrow owner and installed Arrow
   accessors. Its candidate measure must select nested List/Map children by the
   selected offsets, recurse through selected Struct children, and include
   validity bytes the writer will synthesize. Count selected value/offset/bitmap
   material, not entire shared backing capacity. Do not introduce a second dtype
   mapping or implement an IPC serializer/sizing engine. Existing retained_bytes
   can supply safe conservative hints, but cannot determine singleton refusal
   where its retained-child measure differs from the selected body.
4. Fit the leading range by checked size/bisection before calling the encoder;
   no trial encoding of the whole remainder. Use a monotone logical-body bound
   for the actual supported schema types. The logical bound omits IPC padding
   and metadata, so the existing capped streaming writer remains authoritative
   for final frame fit. Subdivide unsent candidates on PayloadTooLarge only;
   propagate schema, pressure and other errors without treating them as size.
   A singleton whose required uncompressed body already exceeds the ceiling is
   oversized without invoking expensive encoding. A fitting-body singleton is
   encoded once so the real capped frame decides the remaining overhead.
5. Encode through the pinned fork's existing StreamWriter and capped output.
   Preserve the single-batch stream format and existing frame ceiling. The
   candidate bounds concatenation and normalization work before it starts;
   schema metadata is additionally proportional to the supplied schema, not
   claimed to fit a universal 4× formula. Scratch dies before the prepared frame
   enters transport. Retain the existing blocking-work requirement from FIND-9.
6. Reconcile the frame guard to the actual retained Vec capacity, attach the
   existing batch identity, and use canonical settlement/retry. Do not trim by
   copying merely to charge frame.len(). All callers use this implementation.
   Verbatim send/write_batch uses the same checks and encoder but never splits:
   oversize is the existing 413. Buffered and leading writes may subdivide only
   before submission. Once submitted, bytes and identity remain stable.
7. After ACK, preserve existing incremental ExperimentRun reporting and partial
   failure/cancellation fencing. Temporary scratch must not survive into an ACK
   wait or retry owner. Drop/error/cancellation releases the frame guard once.

### Why saturation still progresses

Ordinary admission still leaves one frame ceiling. One sealer takes that
existing charge, prepares a bounded candidate, and sends it. Scratch does not
request a second simultaneous ledger grant, so the proposed accounting cannot
create the described stall solely because rows filled ordinary admission.
If frames already hold that capacity, existing settlement releases it; do not
hold the producer's own preparation scratch while waiting for more budget.
This is the existing output-headroom model applied consistently to every path,
with bounded preparation and honest retained-capacity accounting.

### Costs and limits

There is no new whole-table allocation or changed maximum frame/row contract.
Candidate selection adds schema/range inspection but removes whole-remainder
trial encoding and its repeated normalization. Reuse the candidate facts within
one preparation attempt instead of scanning all source values repeatedly.
Data buffers remain shared for direct Arrow; normal frame encoding still copies
into the existing transport frame. Buffered concatenation remains where needed.

Transient scratch is real extra memory outside the retained-byte ledger. Its
aggregate is constrained by the frame charges admitted concurrently and the
per-candidate logical-body bound; schema metadata remains schema-dependent.
This proposal does not promise total process memory <= client_byte_limit_bytes,
zero-copy transport, or a numeric throughput improvement. A client process does
not acquire the server's 1 GiB baseline. Those limits must appear in code/API
budget documentation rather than be hidden behind “all memory is charged.”

### Observable closure using existing tests

Extend the existing overlap/saturation, oversize and retry cases, not a new
suite. They must demonstrate refusal before encoding when no frame charge fits;
saturated buffered admission can still drain; large flat and nested inputs are
bounded before encoding; a small nested row backed by a large child allocation
is not falsely refused; generated validity and nonzero offsets are included;
frame capacity remains charged through retry; and all exits release ownership.
Retain existing singleton, order, verbatim-no-split and SDK publication checks.
Source review must trace the common preparation owner and delete superseded
paths. Static evidence must identify scratch lifetime and candidate bounds; do
not substitute final zero-byte counters for those properties. No new benchmark
is prescribed; numerical throughput remains unmeasured.

## Decisions and handoff

The proposal is decision-complete for FIND-8: unchanged config and Arrow;
existing dynamic accounting; retained-capacity charges; bounded transient
scratch; one preparation owner. Private method names and signatures remain
implementation choices. No material choice between 4× headroom and smaller
frames is delegated to the implementor.

The proposed clarification supersedes R3's blanket requirement to predict and
precharge every dependency/temporary allocation. The task remains proposed
until the maintainer agrees this boundary. Historical review evidence is not
rewritten; its wrong Arrow-58 explanation is qualified by this research.
No production source, Arrow fork, config or test was changed or executed.
