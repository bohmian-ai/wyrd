# R2 canonical writer and failure ownership review

Subject: `fc92e09b240376abe909276141663b95d487f7b2` →
`67861a593376a481ff10e64ac16a2ce9000ebdee`. HEAD matched the candidate during
inspection. Read-only production review; this report is the only file written.

## Boundary and authority

Assigned boundary: shared ExperimentRun failure/cancellation fencing and canonical
Bifrost/WriterPool/SealedBatchSender/RecordQueue delivery, including memory,
subdivision, acknowledgement accounting and retry identity. The approved revision
11 REQ-006/009, finalized `design/log-table-remediation.md`, R2 sections 3–4 and
acceptance items 1–3 govern this review. Read root AGENTS, agent_docs Rust and
maintainer guides, testing references and the public/native-output sections of
architecture/bifrost-design.md. No nested AGENTS applies in these shared crates.

Inspected the actual diff, changed methods and unchanged dependencies, using
CodeGraph before source tracing. This is not a review of unrelated recording,
DataCard or language API behavior. No benchmark or new fixture was introduced.

## Coverage and positive evidence

- The experiment-local 2 MiB policy and 413 retry/subdivision loop are removed.
  ExperimentRun now owns the whole batch sequence; Bifrost → WriterPool →
  SealedBatchSender owns delivery. Queue `frame_leading` is shared with buffered
  rows. No second sink or transport retry implementation was found.
- `write_batch` still sends the single caller batch verbatim and awaits the same
  settlement. Its SealedBatch construction was extracted without changing that
  behavior. The new bounded entry point is separate.
- Each bounded send seals only an unsent leading slice. `settle` borrows that
  same SealedBatch throughout retry: batch id, table version and frame bytes do
  not change. Acknowledgements are reported before the next slice is sent.
- `TableCall` retains acceptance across every source batch and frame. Explicit
  later errors fence the Run; a definitive first refusal clears `sending` and
  preserves recording. A failed report leaves the Run failed. `Drop` runs before
  the surrounding output/sending guards are released, so the source appears to
  fence a cancelled in-flight call conservatively. This last behavior is not
  established by executable evidence; see the independent check below.
- Queue tests now assert leading-slice row order, singleton refusal, zero final
  byte ownership and stable identity on ambiguity. The parent orchestrator ran
  the exact three queue selectors successfully (nextest run `6bea6d72`) and all
  three focused SDK publication/portable journeys successfully. Those runtime
  results corroborate partial-413 behavior; they do not establish the missing
  preallocation or CPU scheduling properties below.

## Proposed blocker OWNER-1 — delivery allocation precedes byte admission

Classification: VIOLATION. R2 section 4 explicitly requires canonical byte
admission and retained-material accounting. The agreed design lines 138–142
requires inspection/reuse of existing material accounting where applicable;
its input-memory exception does not waive bounded delivery work. QueueConfig
also defines the handle-wide ceiling for client-owned in-flight/retained bytes.

Location: `wyrd-queue/src/sealed_sender.rs:121–125,134–147,194–208`;
`wyrd-queue/src/queue.rs:709–719`. The first byte reservation is
`reserve_sealed(frame.len())`, after `frame_leading` and every attempted encoding
have completed. There is no reservation for encoding overlap and no material
preflight before the initial whole remaining batch is encoded.

Concrete trigger: a scientist passes a large Arrow batch containing individually
small valid rows, so the supported bounded writer must divide it. Even if the
shared budget is already occupied, send_leading first serializes the entire
remaining batch and repeatedly serializes halved candidates before it can return
backpressure. The capped final writer is not a bound on Arrow's preparation:
the installed Arrow IPC 58.2.0 `StreamWriter::write` (`writer.rs:1437–1460`) calls
`IpcDataGenerator::encode` before `write_message`; `record_batch_to_bytes`
(`writer.rs:520–562`) builds a complete `arrow_data: Vec<u8>` for the input.
Thus, an input larger than a frame can allocate an input-sized encoding body
before CappedBuffer rejects the frame. That material can exceed the delivery
budget; it is distinct from the expressly allowed retained source/IPC input.

Consequence: the new bounded path does not actually admit its delivery material
before allocation, and memory pressure can be amplified before refusal. The
recorded test `arrow_sealing_reserves_the_encoding_overlap_first` only exercises
RecordQueue's existing OwnedBatch path (`queue.rs:852–925`), which reserves before
encoding. The new send_leading tests only inspect budget after settlement.

Smallest correction: put pre-encoding material admission and bounded candidate
selection in the existing canonical sender/queue preparation owner, using the
existing budget and applicable checked Arrow material helpers. Reserve the live
overlap before constructing it and transfer/shrink the guard into the sealed
frame. Do not solve this by rejecting the entire large table or by introducing
an experiment/SDK splitter. Extend the existing overlap test to cover the new
bounded sender under an occupied/insufficient budget and an oversized aggregate;
preserve singleton refusal, input order and unchanged sealed retry identity.

## Proposed blocker OWNER-2 — expensive preparation still runs on async polls

Classification: VIOLATION. Finalized design lines 151–153 and R2 section 4
lines 143–145 explicitly require existing runtime blocking-work support for
expensive normalization/encoding. agent_docs/rust.md Async likewise prohibits
blocking async request paths without an explicit strategy.

Location: `wyrd-client/src/experiments/mod.rs:946–961,1067–1083,1211–1238` and
`wyrd-queue/src/sealed_sender.rs:121–125`. StreamReader batch decoding/casting
occurs when the synchronous iterator advances inside log_table_batches. Managed
column construction and the repeated full-candidate encodings then run inline
before the sink await. None of these paths dispatches work to an existing
blocking facility. The Python runtime bridge and N-API async bridge do not
offload this CPU preparation; they execute the shared future.

Concrete trigger: the same supported large dataframe/Arrow table, or an explicit
schema requiring column casting. CPU and allocation work scales with input and
is performed while a Tokio worker polls the table operation, including repeated
encodings for a large source batch. On a constrained runtime it prevents other
SDK tasks from progressing during that preparation. This is an explicit
implementation constraint, not a demand for a new benchmark or latency promise.

Smallest correction: retain one shared operation and move expensive Rust-owned
preparation into the existing runtime's blocking-work support at the owning
boundary. Keep framework objects outside that future and preserve the admission,
acknowledgement and cancellation guards when preparation is dispatched. Verify
the actual call path uses the facility; reuse existing functional assertions and
the applicable existing scheduling test where it can express this property.
No new runtime, lane framework or language-specific implementation is justified.

## Independent focused check of cancellation evidence proposal

The parent requested a separate check of an EVIDENCE_GAP discovered by another
reviewer. Result: CONFIRMED as an evidence gap, not an implementation defect.

R2 section 3 requires cancellation cannot erase a potentially accepted write;
design flow 6 and observable proof 2 explicitly include interruption. REQ-009
requires truthful completion and forbids failed/truncated success. The new
TableCall::Drop (`experiments/mod.rs:1405–1414`) is the only fence when the future
is dropped rather than returning through `stop`.

All new table-failure journeys await a returned 413 and exercise `stop`, not
`Drop`. The Rust interrupted/resume journey drops a Run only after its publication
await completed. Python KeyboardInterrupt and TS AbortController journeys cancel
the enclosing block without any in-flight table append. No TableCall drop test
or equivalent mid-call cancellation proof exists in the inspected shared/SDK
tests; the task explicitly records source-only coverage.

Smallest closure: extend the existing Rust publication journey to drop/cancel a
table-call future after a prefix is accepted or while delivery/report settlement
is pending, then read the accepted prefix exactly once and assert that normal
finished end is refused and the Run remains running. This exercises the shared
Rust drop invariant without inventing a Python or Node cancellation surface.
No production change is required unless that assertion exposes a defect.

## Verification limits

This reviewer ran no Cargo commands, avoiding contention with orchestrated
verification. Source inspection established the structural findings and the
focused missing-proof check. No runtime cancellation or allocation measurement
was performed. Behavioral results above are the fresh runs communicated by the
orchestrator; historical TDD violations remain separate from this acceptance
assessment. Proposed blockers need the fresh validator's independent check.
