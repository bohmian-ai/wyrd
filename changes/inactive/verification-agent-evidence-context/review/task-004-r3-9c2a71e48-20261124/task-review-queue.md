# R3 queue-boundary discovery review

## Subject and scope

- Base: `67861a593376a481ff10e64ac16a2ce9000ebdee`.
- Candidate: `9c2a71e48c69a2d10221e52e6ebbef097101e95d`.
- Scope: FIND-TASK-004-8, four preparation callers, dynamic budget/guards,
  selected-range sizing, source/frame ownership, failure restoration, retries
  and mandatory deletion sweep. This report does not decide the overall task
  verdict or independently validate its own proposals.
- Read root AGENTS, task-review instructions, original TASK-004, approved spec
  revision 11 REQ-006/009, prior R2 verdict/validation, R2/R3 tasks and shared
  preparation design. CodeGraph preceded current-source inspection.
- Compared the base-to-candidate queue diff and affected source callers. The
  pinned Arrow IPC dependency is the managed Arrow 60 fork at
  `cc90137cae3ce946a77eff045df4440a800e02ae`; its matching local checkout was
  inspected, not a registry Arrow 58 installation.

## Finding closure and implementation

**Technical FIND-8 closure: PASS against the proposed R3 boundary. No new
blocking implementation finding discovered in this assigned queue scope.**
Acceptance of that proposed boundary is an authority question for the primary
reviewer/validator: the task and design still explicitly say proposed and
pending maintainer agreement. This report does not convert the implementor's
interpretation of an implementation invocation into approval.

| Boundary | Inspected implementation and proof | Assessment |
|---|---|---|
| Common preparation | `queue.rs:725–749::prepare_frame` is reached by `RecordQueue::seal_batch`, `RecordQueue::seal`, and sender `prepare` used by both direct send methods. Representation-specific concatenation/slicing is supplied to the common owner. | PASS |
| Admission and capacity | `prepare_frame:733` acquires `reserve_sealing(limit)` before invoking either sizing closure or candidate construction/encoding. Success resizes the existing charge to `frame.capacity()` and attaches the batch permit. `ClientByteGuard::resize/Drop` shrink/release the same counter owner. No new allocator, ledger, pool or dependency appears. | PASS |
| Candidate bound | `bounded_arrow.rs:302–365` counts selected value/offset/bitmap material plus synthesized validity. List/Map children use the selected offset interval; Struct children use the selected range. Primitive widths and fixed-size binary use the selected length. Only allowed candidates reach encode_ipc. | PASS for supported registered schema types |
| Pinned writer correspondence | Fork `writer.rs::write_array_data` synthesizes validity and rebases variable-width offsets; its List/Map code slices child ranges. Numeric/string bodies use buffer references via the existing streaming writer. The checked body count omits metadata and padding, so capped IPC output remains the final authority. This is a logical-body bound, not a second serializer or a whole-process peak guarantee. | PASS |
| Subdivision and verbatim writes | Body/encoded size refusal bisects only before submission; only PayloadTooLarge subdivides. Schema errors propagate. Verbatim send and queued whole-batch sealing select no subdivision. The direct sender mints one identity after preparation and resends the same sealed allocation/identity. | PASS |
| Source ownership | Queued Arrow keeps its admitted source guard until preparation returns, then drops source and guard together. Buffered rows retain their shared record guard while any rows still reference it; frames retain only their output guard plus existing producer contexts. Borrowed direct input shares Arrow buffers without a payload copy. | PASS |
| Scratch lifetime | Owned concatenated candidates and writer normalization/metadata die within the encode call before prepare_frame returns. Buffered prefix material is local to synchronous sealing and ends before transport awaits. Sender's blocking preparation retains no such scratch into settlement. The explicitly proposed boundary excludes this bounded scratch from retained queue-byte accounting. | PASS under proposed accounting scope |
| Refusal and saturation | Buffered Backpressure restores the complete unsent chunk and suffix. Source assertions cover direct sender refusal before candidate construction, saturated-admission headroom progress, restoration and no sink writes. Existing outbox sending before/after seal lets already sealed frames release capacity. | PASS |
| Proof and deletion | Existing overlap test now checks flat validity, nonzero string offset, small selected List range over a large child allocation, Struct slices, direct headroom, no-room refusal and capacity lifetime. Existing split/retry/headroom cases are preserved. Old frame_leading/build_frame/fit/post-encode sender charge are absent. | PASS by assertions/source; execution delegated |

The implementation's unknown-type fallback is not evidence that all Arrow types
are supported. The registered-schema mapping in wyrd-types::dtspec_from_arrow
is the relevant supported set, including List, Map, Struct and Decimal128.
Dictionary/View implementation reachability alone does not establish a product
regression; no such unsupported-type finding is retained here.

## Disclosed queued-Arrow behavior

`RecordQueue::seal_batch:382–417` still settles an admitted owned Arrow batch as
lost if it cannot acquire a frame charge. This is not restored like staged JSON
rows. The base implementation likewise called `guard.fit(array_bytes + limit)`
and settled failure as loss. Both paths demand one additional message ceiling
while preserving the same source array charge. Therefore the disclosed behavior
is inherited, not a fix-induced loss regression established by this diff.

The R3 task's concrete restoration proof names unsent admitted rows and the
implementation supplies it for the staged-row owner. Do not expand this review
into a new queued-Arrow recovery contract solely because the sibling behavior
is visible. If the primary reviewer establishes stronger applicable authority,
that authority must be cited rather than inferring it from a generic “all four
write paths share preparation” statement.

## Scheduling scope

The shared pure preparation is synchronous. Sender preparation dispatches it on
the blocking pool. Background RecordQueue sealing still calls it synchronously
from its producer task. This report does not waive FIND-9 or decide whether its
approved scope includes those changed sibling callers; that placement belongs
to the primary lifecycle/scheduling review. Reusing a pure function does not
itself establish correct dispatch at every entry point.

## Checks and limits

No source or test edits, Cargo operations, builds, runtime tests or benchmarks
were executed by this reviewer, as requested to avoid concurrent build activity.
The R3 evidence records 65 queue tests and the exact four-test focused selector
passing at the candidate. Root should execute or bind credible execution proof
for that same selector; assertion inspection alone is not a fresh GREEN claim:

```sh
mise exec -- cargo nextest run --locked -p wyrd-queue --lib -E 'test(=queue::tests::oversize_split_preserves_rows) | test(=queue::tests::arrow_sealing_reserves_the_encoding_overlap_first) | test(=queue::tests::an_ambiguous_retry_resends_the_same_producer_contexts) | test(=producer::tests::admitted_rows_cannot_take_the_sealing_headroom)'
```

The candidate-sizing/order/restoration assertions were written after production
code according to the supplied evidence. Preserve TDD VIOLATED independently of
behavioral closure. This review makes no throughput, RSS-cap or platform-parity
measurement claim.
