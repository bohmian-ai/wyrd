---
id: TASK-004-R3
kind: remediation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 11
requirements: [REQ-006, REQ-009]
depends_on: [TASK-004-R2]
parent_task: TASK-004
remediates: [FIND-TASK-004-8, FIND-TASK-004-9, FIND-TASK-004-10, FIND-TASK-004-11]
---

# Complete shared table preparation without losing values or bypassing admission

A scientist must be able to log a large, explicitly typed table without silent
value changes or retained delivery frames outside the canonical byte budget. Shared
preparation must leave async workers available, and interruption must not allow
a partially accepted call to finish successfully.

The shared operation and canonical owner structure introduced by R2 remain the
implementation. Correct these boundaries in those owners; do not restore SDK
batch loops, Python casting, an experiment frame splitter or duplicate adapters.

Buffered rows and caller-built Arrow batches must converge on one canonical
preparation implementation in wyrd-queue. They may adapt their different input
representations separately, but must share frame admission before preparation,
bounded candidate selection, retained-capacity accounting, encoding, subdivision
policy and sealing. Use the existing dynamic byte-budget owner; do not add an
allocation mechanism or predict/reserve a whole-call temporary-memory peak.
Reusing only the final sender or a splitting helper is insufficient. Preserve
the buffered-row path's existing protection while correcting direct Arrow;
do not keep two implementations of the same preparation rules.

## Subject and authority

- Original task: [TASK-004](../../tasks/TASK-004-experiment-recording-sdks.md).
- Reviewed remediation: [TASK-004-R2](../task-004-r1-fc92e09b2-20261124/TASK-004-R2-preserve-partial-table-failure.md).
- Baseline: `fc92e09b240376abe909276141663b95d487f7b2`.
- Reviewed candidate: `67861a593376a481ff10e64ac16a2ce9000ebdee`.
- Approved spec revision 11 REQ-006/009 and the previously agreed
  [shared table design](../../design/log-table-remediation.md), particularly
  bounded delivery, blocking preparation and interruption. Applicable AGENTS,
  Bifrost ownership and testing rules remain in force.
- Validated finding details and evidence: [findings-validation.md](findings-validation.md).
  The original FIND-TASK-004-3 partial-failure defect is closed. These findings
  concern incomplete R2 constraints, a cast regression and missing proof; they
  do not reopen the six other closed findings or add product behavior.
- Maintainer clarification after this review: both buffered-row and direct-Arrow
  preparation must reuse the same canonical implementation where their
  responsibilities overlap. This is explicit correction scope, not another
  independently discovered finding.

## FIND-8 design correction — proposed

Use [the concrete dynamic-preparation proposal](../../design/shared-preparation-memory.md#concrete-proposal-for-find-8).
The maintainer requested a decision-complete revision; this accounting-boundary
clarification remains proposed pending agreement. Do not implement this proposed
boundary as though it were already approved.

The reviewed candidate already uses the pinned Arrow 60 fork's streaming writer.
The historical Arrow 58 full-body-copy explanation and universal 4× estimate
are not valid evidence. The surviving defect is encoding before frame admission
and preparing whole-remainder candidates. This revision replaces the earlier
blanket temporary-peak precharge instruction; it does not create a new allocator.

Keep the existing budget, one-frame sealing headroom, minimum validation and
frame ceiling. Charge retained rows/batches and frame allocation capacity through
existing guards. Temporary concatenation/normalization/metadata is explicitly
bounded preparation scratch outside that retained ledger; it must die before
transport settlement. Neither dependency scratch nor input memory is an RSS
promise. Update the owning budget documentation to describe this scope honestly.
No Arrow change, pool, ledger, 4× reservation or reduced maximum row is required.

## Required corrections at existing owners

| Finding | Diagnosed gap and smallest correction boundary |
|---|---|
| FIND-TASK-004-8 | Extend the existing wyrd-queue preparation owner for buffered rows, owned queued batches, direct leading writes and verbatim send. Acquire the existing one-frame charge before concatenation/encoding; refuse pressure without preparing a payload, and restore admitted rows on refusal. Select a bounded logical-body candidate before encoding, including generated validity and selected nested child ranges; retained backing capacity is not IPC size and cannot alone refuse a singleton. Reuse bounded_arrow ownership and Arrow accessors without a duplicate dtype/IPC engine. Stream through the pinned fork and existing capped writer; split unsent candidates only on size refusal and never split verbatim write_batch. Reconcile the frame guard to retained output capacity, transfer it through existing settlement, preserve source charges, and release once on every exit. Scratch is bounded by candidate/schema and released before ACK/retry waits, rather than predicted/precharged as a 4× whole preparation peak. Keep current configuration, frame/row contracts and canonical retry identity. Delete superseded preparation implementations. |
| FIND-TASK-004-9 | Shared IPC decoding/casting, stamping and frame encoding execute synchronously while polling the async operation. Dispatch expensive Rust-owned preparation through existing runtime blocking-work support at its owner. Preserve bounded admission, sequential acknowledgement/reporting, cancellation fencing and one shared operation. No new runtime, executor framework, transport or language-specific preparation semantics. |
| FIND-TASK-004-10 | Shared `table::cast_batch` silently converts explicit-schema input such as `1.5` to integer `1`; Python previously rejected it. Preserve the existing supported explicit-schema conversion/refusal semantics in the shared Rust owner, using installed Arrow operations and existing type rules. In particular, reject fractional-to-integer truncation with the existing experiment invalid-input error. Retain legitimate conversions and field/null/order behavior. Do not solve this with Python-only validation or assume changing Arrow's `safe` flag alone prevents this truncation. |
| FIND-TASK-004-11 | Cancellation fencing is covered only by reading `TableCall::Drop`. Supply executable proof by extending the existing Rust publication journey to drop an in-flight table call after rows have been accepted or while acceptance/reporting is pending. Assert accepted rows remain exactly once and normal finished completion is refused. This is an evidence gap: production changes are needed only if the assertion reveals a defect. No new foreign-runtime cancellation API is requested. |

## Observable closure and existing proof owners

Reuse existing test cases and fixtures. Do not add parallel files, fault-hook
frameworks, scanners, benchmarks or broad journey suites.

1. **Dynamic preparation is bounded and retains one shared owner** —
   FIND-TASK-004-8, approved R2 section 4 and the proposed clarification above.
   Extend the existing queue overlap/admission, saturation and oversize cases.
   Cover buffered rows, queued Arrow, direct leading writes and verbatim send.
   With no room for a frame charge, refuse before concatenation/encoding and
   restore unsent admitted rows. With ordinary admission saturated but sealing
   headroom free, drain successfully. For large supported flat/nested inputs,
   prove candidates are bounded before encoding, including synthesized validity
   and nonzero offsets. A small nested row backed by a large retained child must
   still fit; do not turn retained_bytes into an unconditional wire-size test.
   Prove output capacity stays charged, source charges are neither lost nor
   duplicated, scratch ends before settlement, and all exits release ownership.
   Preserve row order, singleton refusal, verbatim no-subdivision and stable retry
   assertions. Trace actual fork allocations and common-owner callers in source;
   final zero-byte counters alone do not prove the candidate/scratch bounds.

   **Evidence — PASS (behavior); TDD VIOLATED for the candidate-bound sub-cases.**
   Implementation proceeded on the maintainer's `/wyrd-implement` invocation of the
   proposed boundary above. Commit `0f14c570c`. Common owner:
   `wyrd-queue/src/queue.rs::prepare_frame`. It takes `reserve_sealing(limit)` first,
   selects a leading candidate by `bounded_arrow::body_bytes` before building it,
   encodes through the existing capped `encode_ipc`, and resizes the charge to
   `frame.capacity()` and calls `attach_batch`. It returns `OwnedIpcBytes`. Callers:
   `RecordQueue::seal` (buffered rows, subdivides), `RecordQueue::seal_batch`
   (queued Arrow, whole), and `SealedBatchSender::prepare` for `send` (whole) and
   `send_leading` (subdivides). Only `PayloadTooLarge` subdivides.
   Deleted: `frame_leading`, `RecordQueue::build_frame` (now `concat`, which only
   builds a candidate), `ClientByteGuard::fit`, and the sender's post-encode
   `reserve_sealed`. Budget scope is documented on `ClientByteBudget`
   (`producer.rs`). Scratch lifetime: candidate batches and Arrow writer state
   are locals of `prepare_frame` and drop before it returns, so before any
   sink/ACK/retry wait. Fork allocations bounded by the candidate:
   `arrow-ipc/src/writer.rs` `write_array_data` synthesized validity (2427–2440)
   and `reencode_offsets` (2288–2304) run on the selected slice only.
   - RED (before production code): the direct-write headroom case in
     `arrow_sealing_reserves_the_encoding_overlap_first` panicked at
     `queue.rs:951` with "a verbatim write seals from the headroom: Backpressure".
   - Assertions in `arrow_sealing_reserves_the_encoding_overlap_first`:
     - with admission saturated and headroom free, `send` and `send_leading`
       seal;
     - with no frame room, both are refused with `Backpressure` even for an
       input that could never fit;
     - verbatim `send` of an oversized batch returns `PayloadTooLarge`
       (never split);
     - the body measure counts synthesized validity on a flat column, only the
       selected values of a nonzero-offset string slice, the selected list
       child range (a 1-element row whose retained child is over 800 KB measures
       18 bytes), and struct child slices;
     - `send_leading` of that small nested row under a 4096-byte ceiling seals
       one row;
     - `prepare_frame` with no charge builds no candidate, every built candidate
       fits by body, the frame charge sits between its length and the ceiling
       with one live batch, and drop releases bytes and batch to 0;
     - the existing queued-Arrow near, short and oversized cases still hold.
   - `oversize_split_preserves_rows`: a saturated budget refuses `seal()` with
     `Backpressure`, restores all 4 rows, and sends nothing. The existing order,
     singleton-loss and leading-slice assertions are retained.
   - `an_ambiguous_retry_resends_the_same_producer_contexts`: retry keeps one
     identity and one frame.
   - `admitted_rows_cannot_take_the_sealing_headroom`: saturated buffered rows
     still drain.
   - TDD: the body-measure, `prepare_frame`-order and row-restore assertions were
     written after the production code. This is a recorded process violation.
   - Limit: an owned queued Arrow batch refused its frame charge is still
     settled as lost, as before, not restored.
2. **Preparation uses the existing blocking facility** — FIND-TASK-004-9,
   approved R2 section 4. Trace Rust SDK and both IPC paths through shared
   preparation and queue encoding. Source inspection establishes dispatch and
   ownership; reuse existing functional and applicable scheduling assertions
   to verify errors, counts, cancellation and retry behavior remain intact.
   No throughput claim or benchmark is required.

   **Evidence — PASS (source inspection plus functional journeys); TDD
   NOT_APPLICABLE (structural).** Commits `0f14c570c` and `9c2a71e48`.
   - `ExperimentRun::log_table_batches` (`experiments/mod.rs`, the loop at
     about line 1074) pulls each batch and stamps it inside
     `tokio::task::spawn_blocking`, moving the source iterator in and out.
   - `log_table_ipc` now owns its stream (`Vec<u8>`), so IPC decode and cast run
     there. The Python and TS bindings hand over their owned buffer without a
     copy.
   - Frame measure and encode: `SealedBatchSender::prepare` runs `prepare_frame`
     in `spawn_blocking`.
   - A panic is resumed. A cancelled join returns an error through
     `TableCall::stop`.
   - If the caller drops while preparation runs, the blocking task's
     frame/charge drop with its unread result.
   - Acknowledgement and reporting stay sequential on the async task. There is
     one shared operation.
   - Functional proof: the journeys and the writer selector under Execution.
   - Limit: buffered-row and queued-Arrow sealing inside the producer
     background task (`producer.rs` `pump`/`drain` calling `RecordQueue::seal`)
     is still synchronous on that task. The table operation does not use it.
3. **Explicit schemas retain existing conversion refusals** — FIND-TASK-004-10,
   REQ-006 and supported-input preservation. Extend the existing publication
   journey with a fractional value under an integer schema and a successful
   exact conversion. The lossy call must return invalid input without writing
   altered values; the valid call must read back unchanged. Exercise the
   shared cast owner and Python's changed public path. Reuse corresponding
   shipped-surface scenarios where they accept explicit schema input; do not
   invent a TS schema option. Preserve partial-failure fencing if a later
   conversion fails after an accepted prefix.

   **Evidence — PASS; TDD PASS.** Commit `deacb2e27`.
   - `table::cast_column` refuses float/decimal→integer casts whose round trip
     differs.
   - Unit selector:
     `mise exec -- cargo nextest run --locked -p wyrd-client --features internal --lib -E 'test(=experiments::table::tests::a_cast_refuses_fractional_truncation)'`.
     It was RED before the fix and is GREEN after.
   - The Python publication journey adds the "cast" and "cast-partial" runs:
     - `1.5` is refused as INVALID;
     - `[2.0, None]` reads back as int64;
     - an accepted prefix then a lossy value is refused, `end` is refused, and
       the Run stays running.
   - TS has no explicit-schema option, so no TS case was invented.
4. **Dropping a partial call cannot finish it** — FIND-TASK-004-11, REQ-009
   and approved R2 section 3. Extend the existing Rust publication journey as
   described above using existing controllable input/fixtures. This shared
   future-drop proof does not require three duplicate cancellation tests.
   Keep the current cross-batch, within-batch and recoverable-first-refusal
   assertions on all three SDKs.

   **Evidence — PASS; no production change needed.** Commit `9c2a71e48`.
   - `a_trial_publishes_outputs_and_links_cards` (Rust journey) has a new
     "Dropping a call…" case:
     - a `from_fn` source yields one batch, then signals and blocks on its
       second pull;
     - `tokio::select!` drops the in-flight call;
     - readback is `["accepted"]` exactly once;
     - `end(Finished)` fails with `WYRD_SPEC_500_INTERNAL`;
     - status stays `Running`.
   - Assertion strength: a temporary mutation disabling `TableCall::drop`'s
     fence failed it at `expect_err`. The file was restored afterwards.
   - The existing cross-batch, within-batch and first-refusal cases are kept on
     all three SDKs.

Run the exact existing queue selector:

```sh
mise exec -- cargo nextest run --locked -p wyrd-queue --lib -E 'test(=queue::tests::oversize_split_preserves_rows) | test(=queue::tests::arrow_sealing_reserves_the_encoding_overlap_first) | test(=queue::tests::an_ambiguous_retry_resends_the_same_producer_contexts) | test(=producer::tests::admitted_rows_cannot_take_the_sealing_headroom)'
```

Run the exact existing writer completion check:

```sh
mise exec -- cargo nextest run --locked -p wyrd-client --features internal --lib -E 'test(=bifrost::handle::tests::shutdown_waits_for_admitted_direct_write)'
```

**Execution at `9c2a71e48` (Linux x86_64):**
- Queue selector, 4 tests: 4/4 passed, nextest
  `e44d29b2-9bec-44f8-ac76-a1b772d35b3a`. Full `wyrd-queue --lib`: 65/65 passed.
- Writer selector: 1/1 passed, nextest `b6674653-5689-495c-91ac-7224e960589d`.
- Rust journeys (R2 command): 2/2 passed, nextest `0d6ca0ac-7527-4f17-b4ff-c3e3274bf35b`.
- Python journeys (after `mise run py:setup`): 2 passed in 14.01s.
- TS journeys (after `mise run ts:build` and `ts:build:testing`): 2 passed,
  8 skipped.
- `wyrd-client` `experiments::` unit tests: 22/22 passed.
- `mise run fmt`, `lints`, `check:deps`, `ts:napi:check` (no drift), `py:lints`
  and `git diff --check deacb2e27~1 HEAD` all pass.

**Stale-logic sweep:**
- `prepare_frame` is the one preparation owner for rows, queued Arrow,
  `send_leading` and `send`.
- `frame_leading`, `build_frame`, `fit` and the post-encode sender reservation
  are gone.
- `reserve_sealed` remains only for manually built test batches.
- `PreparedRows::to_ipc` (uncapped) has test-only callers.
- One shared table operation and one `cast_batch` owner remain. The SDK
  wrappers stay thin.

Use the three exact publication/portable journey commands already recorded in
R2, with the existing native build/setup tasks for changed bindings. Run
Cargo-backed operations sequentially. Run affected format/lint/type checks and
dependency checks; regenerate declarations only if their owning inputs change.
Record exact commands and results under these scenarios, with actual candidate
identities. Extend existing shared cast tests where available; name their real
selector in the evidence rather than inventing a new test suite.

Repeat R2's mandatory semantic stale-logic sweep over the final cumulative diff
and callers. Confirm the corrections retain one shared table operation, one
dtype implementation, canonical admission/settlement and thin SDK wrappers.
Trace both buffered-row and direct-Arrow preparation callers, including the
verbatim writer. Record the common preparation owner and remove superseded
admission/candidate/encoding/sealing implementations and dead helpers. Renaming or moving
duplicates, or sharing only a leaf encoder/sender, does not satisfy closure.

## Limits and handoff

No new schema/storage contract, SDK cancellation API, whole-call atomicity or
replay, framework, dependency family, crate or transport. The approved dtype
extraction and its disclosed transitive Arrow dependency are not reopened here.
Historical TDD violations remain recorded; exercise new behavioral corrections
test-first without manufacturing historical RED.

Return source identities, focused execution evidence and the repeated deletion
sweep for maintainer-initiated review. This task does not authorize a commit,
merge, push or deployment.
