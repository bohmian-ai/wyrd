# TASK-004-R2 independent remediation validation

**Behavioral verdict: FIX_REQUIRED.** The original later-batch completion defect
is corrected. Four blockers remain in the newly required shared ingestion path:
delivery memory admission, CPU execution placement, existing explicit-schema
conversion refusals, and executable cancellation proof. **TDD: VIOLATED**, separately.

## Subject, authority and independent coverage

- Base: `fc92e09b240376abe909276141663b95d487f7b2`.
- Candidate: `67861a593376a481ff10e64ac16a2ce9000ebdee`; seven commits, 22 files.
- Cumulative context: original base `cebcf868973965e9d22880b7dfc973dd32711fcb`,
  original candidate `d951b2abe590bd1cb81a956d6ac4d2b21c669fe3`, original TASK-004,
  both prior full-task verdicts and their source-backed validated findings.
- Authority: approved working spec revision 11 REQ-006/009 and unchanged original
  TASK-004 assignments; finalized `design/log-table-remediation.md`; explicit
  maintainer reuse/deletion direction captured by TASK-004-R2; root and SDK AGENTS;
  spec-driven development, TESTING, Rust/maintainer guides; owning Experiment and
  Bifrost tracking/durability sections.
- Authority identities supplied and checked by the orchestrator: spec
  `c32116cb83a0008711dc545a780f0b9f182dbfdb`, design
  `0044eb6754a7dceb7b3f543c56bc28cde011154b`, R2 task with implementation evidence
  `ffdb6267fe8d59088c69b3f49faf0d61322dda15`. These working packet documents are
  authority/evidence inputs, not attributed to the committed production diff.

This fresh remediation validator independently traced the shared whole-call
state, actual journey assertions, changed cast kernel, canonical sender framing
and its installed Arrow dependency. CodeGraph preceded source inspection.
`task-review-owners.md` covers materially changed queue/Bifrost admission,
retry, scheduling and failure boundaries; `task-review-sdks.md` covers language
adaptation, dtype consumers, declarations and the mandatory stale-logic sweep.
Every retained specialist finding was independently checked against source and
authority. The cancellation evidence gap originated with this validator and
received the separate focused check recorded in the owner report. The lossy-cast
proposal received a separate real Python SDK/server/readback reproduction by the
SDK reviewer, alongside this validator's source check. Root orchestrates and
does not reviewer-validate its own findings.

Separate SQL/auth/server-recovery specialists are unnecessary: this diff adds no
durable schema, permission decision, tenant selector or server process topology.
The changed shared writer, language boundaries and dependency consumers have
explicit coverage. Unchanged findings are carried forward narrowly rather than
restarting the full review.

## Reconciled acceptance matrix

| Existing requirement/scenario | Implementation, actual assertions and evidence | Result |
|---|---|---|
| FIND-TASK-004-3; REQ-006/009; R2 item 1 | `ExperimentRun::log_table_batches` owns the complete iterator and `TableCall` retains accepted/potentially accepted state across frames and source batches. Each acknowledgement is reported before the next send. Rust/Python/TS publication journeys assert across-batch and within-batch later 413, exact accepted prefix, refused finished end and durable running status; first refusal accepts no rows and permits subsequent recording/end. Fresh exact journeys pass in all three SDKs. | PASS: original defect closed |
| R2 item 2; shared owner and supported input equivalence | Single-batch Rust delegates into the sequence operation; native TS/Python delegate one IPC stream to shared incremental decoding. Whole/chunked/empty-boundary inputs reuse one output with exact terminal totals; Python also drives pandas/polars. Existing portable/empty/all-null/layout/protected-column assertions remain. Fresh two focused journeys per SDK pass. Explicit-schema conversion nevertheless silently changes a supported fractional value (finding 10). | FAIL at explicit-schema preservation; other inspected paths PASS |
| R2 item 3; dtype owner and unchanged consumers | Pure mappings and their tests move into existing wyrd-types; interfaces import the shared implementation. Fresh exact moved dtype selector passes 7 tests. Recorded interfaces/DataCard regression lanes pass; no client/queue interfaces or PyO3 edge is introduced. | PASS for extraction and inspected dependency direction |
| R2 item 3; canonical delivery, budget, retry and scheduling | New Bifrost/WriterPool leading-write entry reaches existing sender/settlement; old write_batch remains verbatim. Queue framing policy is shared, acknowledgement identity/bytes remain stable on retry, singleton refusal and final budget release are asserted. Fresh three exact queue selectors and exact direct-write shutdown test pass. However allocation precedes admission and CPU preparation stays on async polls (findings 8/9). | FAIL |
| R2 item 4; mandatory stale-logic sweep | TS collected decoder/outer append loop, Python local framework dispatch/cast/coalescing and experiment 2 MiB subdivision policy are removed. Pure dtype implementation has one owner; shared TableData semantics remain authoritative. SDK specialist repeats caller/declaration/diff sweep. The retained defects concern incomplete canonical preparation, not undisclosed copies of the deleted language loops. | PASS for required deletion/ownership sweep |
| R2 required implementation §3; design flow 6; REQ-009 truncated completion | `TableCall::Drop` fences an abandoned future after work may be durable. Every new failure journey instead awaits an error returned through `stop`; task explicitly records cancellation as source-only. Separate owner check confirms no equivalent in-flight table cancellation assertion. | FAIL: EVIDENCE_GAP, finding 11 |
| Prior findings 1, 2, 4, 5, 7 and unaffected original requirements | Download/materialization, read-only Mapping handling, plot-file validation, hardware limitation recording and repeated end owners are unchanged except unrelated neighboring table code. Their earlier validated caller/assertion evidence remains applicable; changed publication journeys continue exercising plot/native output behavior. | PASS, remain closed |
| Prior finding 6; portable TableData | Existing shared validation/inference remains; all three exact portable journeys pass. The separate explicit-schema regression is caused by the new typed-IPC cast, not grounds to relabel the closed portable-input finding. | PASS, remains closed |

## Retained findings

### FIND-TASK-004-8 — VIOLATION — bounded delivery allocates before byte admission

**Validation: CONFIRMED** (OWNER-1).

**Authority:** R2 §4 requires canonical byte admission and retained-material
accounting; finalized design's boundary mechanics require applicable checked
Arrow/material reservations. Its permission for an input-sized source/IPC payload
does not waive bounded delivery preparation.

**Location:** `crates/shared/wyrd-queue/src/sealed_sender.rs:121–125,134–147,194–208`;
`queue.rs:709–719`. `send_leading` invokes `frame_leading` and IPC encoding before
`seal` first reserves the finished frame at line 141. The existing row path
instead reserves encoding overlap before encoding (`queue.rs:609–637`).

**Trigger and actual behavior:** a supported large Arrow batch contains many
individually admissible rows and must be split. The new path first encodes the
entire remaining batch, then successively halved candidates, even when the shared
budget has no room. Installed Arrow IPC 58.2.0 `StreamWriter::write` first creates
encoded data (`writer.rs:1437–1460`); `record_batch_to_bytes` builds a complete
`arrow_data` body before calling the capped destination (`:520–562`). Capping the
final Vec therefore does not bound that intermediate allocation. This additional
delivery material is neither pre-admitted nor accounted for while allocated.

**Expected/consequence:** the canonical bounded path must admit its live encoding
overlap before allocating it. Otherwise a large valid table or concurrent sends
can consume material above the configured ceiling before backpressure/refusal.
This is a source-established mandatory boundary violation; no OOM claim or new
performance benchmark is needed.

**Smallest correction:** use the existing queue/sender preparation and applicable
checked Arrow/material helpers to choose bounded unsent candidates and reserve
live overlap before encoding, transferring/shrinking the reservation into the
sealed frame. Keep large-table splitting, singleton refusal, order and identical
sealed retries. Extend the existing encoding-overlap test to cover this sender
under insufficient/occupied budget; final budget-zero assertions alone do not
prove admission order. No SDK/experiment splitter or new budget owner.

### FIND-TASK-004-9 — VIOLATION — expensive table preparation runs on async workers

**Validation: CONFIRMED** (OWNER-2).

**Authority:** finalized design boundary mechanics and R2 §4 explicitly require
existing runtime blocking-work support for expensive normalization/encoding;
`agent_docs/rust.md` forbids blocking async request paths without an explicit
strategy.

**Location:** `wyrd-client/src/experiments/mod.rs:946–961,1067–1083,1211–1238`;
`wyrd-queue/src/sealed_sender.rs:121–125`.

**Trigger and actual behavior:** logging a supported large dataframe/Arrow batch,
particularly with an explicit schema cast, advances the synchronous IPC reader
and cast iterator inside the async table loop, allocates managed columns, then
performs repeated candidate encodings inline before the sink await. No existing
blocking facility executes that preparation. Native runtime bridges execute the
shared future; they do not move its synchronous CPU work off its Tokio poll.

**Expected/consequence:** the explicitly agreed Rust-owned preparation boundary
must use existing blocking-work facilities so input-sized conversion/encoding
does not monopolize an async worker. This finding enforces that settled
implementation constraint, not a new timing SLA or benchmark.

**Smallest correction:** dispatch expensive Rust-owned preparation at its existing
owner through the current runtime's blocking support, preserving bounded memory,
incremental acknowledgements and cancellation fencing. Keep foreign objects at
their language boundary. Source review can establish the required execution path;
reuse existing functional/scheduling assertions where applicable. No new runtime,
lane framework or language-specific orchestration.

### FIND-TASK-004-10 — REGRESSION — an explicit schema silently truncates values

**Validation: CONFIRMED** (separate SDK reproduction and validator source trace).

**Authority:** REQ-006 preserves supported typed values/nulls and refuses
incompatible schemas without silent alteration; R2 §§2–3 moves schema decisions
into Rust while preserving supported behavior.

**Location:** `crates/shared/wyrd-client/src/experiments/table.rs:218–237`, invoked
by `log_table_ipc` at `experiments/mod.rs:957–961`.

**Trigger/expected:** a Python scientist logs `pa.table({'value': [1.5]})` with
explicit schema `pa.schema([('value', pa.int64())])`. The previous Python
`Table.cast(schema)` rejects fractional truncation; moving that work to Rust
must retain refusal rather than publish a different observation.

**Actual/evidence:** the SDK reviewer's actual candidate Python SDK → server →
Bifrost readback returned `{'value': 1}` and the Run ended finished. The same
source table's previous `cast(schema)` raises ArrowInvalid. Shared `cast_batch`
calls arrow-rs `cast_with_options` with `safe: false`; arrow-rs 58.2.0 documents
that flag as error versus null on cast failure, not PyArrow's losslessness
guarantee. Its numeric path uses `NumCast`, which accepts this fractional
conversion. Merely toggling `safe` does not establish the required preservation.

**Consequence/correction:** a successful recorded result silently contains a
different measurement. Preserve the existing supported explicit-schema
conversion/refusal semantics at the shared Rust owner, specifically refusing
fractional-to-integer truncation, while retaining valid casts and shared error
projection. This is not a new blanket cast guarantee. Extend the existing publication journey with the
fractional explicit-schema refusal and no altered rows; do not restore Python
casting or invent a per-language implementation.

### FIND-TASK-004-11 — EVIDENCE_GAP — cancellation fence has no executable proof

**Validation: CONFIRMED** by the separate focused check in the owner report.

**Authority:** R2 §3 and finalized design flow 6 explicitly require cancellation
not erase potentially accepted writes; REQ-009 forbids failed/truncated successful
completion. AGENTS/TESTING and the review skill require executable proof of
runtime behavior at the appropriate dependency boundary.

**Location:** new `TableCall::Drop`, `experiments/mod.rs:1405–1414`; R2 acceptance
item 1's explicit source-only limitation; current publication journeys' 413 loops.

**Starting state/trigger:** a table call has an accepted prefix or potentially
accepted in-flight frame/report, then its future is dropped rather than returning
an ordinary error. Expected: accepted rows survive exactly once and normal
finished end is refused. The source guard appears to implement this, but no
assertion exercises it. All new table failures await a returned 413 and use
`stop`; existing Python/TS body cancellation and Rust Run-drop/resume cases do
not cancel an in-flight table call. Passing those tests cannot prove Drop.

**Smallest closure:** extend an existing Rust publication journey to cancel/drop
the table-call future at the relevant accepted/in-flight boundary, read the
accepted prefix and assert refused end/running status. Reuse existing fixtures
and setup; no new production hook or language cancellation surface is required.
Require production changes only if the test exposes a defect. One shared Rust
future-drop proof suffices unless a distinct language lifetime claim is made.

## Rejected proposal and preserved limits

The deps.sh exact foundation allowlist addition is not retained as a blocker.
The maintainer explicitly approved extracting into existing wyrd-types and the
interfaces → types edge while preserving unrelated interface consumers. Existing
Skald → interfaces therefore makes types/Arrow reachable as a consequence of
that approved direction. Updating the exact permitted owner reflects that
authorized edge; no independent forbidden server/Vala/PyO3 dependency was
demonstrated. Do not manufacture an unapproved crate or unrelated migration from
a generic Arrow-in-Skald concern. The additional dependency cone remains a
disclosed tradeoff, not a newly inferred product or architecture prohibition.

The cancellation item is a proof gap, not a finding that the guard is wrong.
The dtype extraction and deletion sweep pass; their human-directed scope is not
relabelled as a discovered defect. No finding quota, optional refactor or new
benchmark requirement was applied.

## Executed evidence and process history

The orchestrator freshly ran the task's exact two focused SDK journeys per
language: Rust 2/2 (nextest `f1088da9`), Python 2 passed, TypeScript 2 passed.
It also ran the exact three queue selectors (3/3, `6bea6d72`), exact direct-write
shutdown test (1/1, `81ffee1f`), moved dtype selector (7/7, `72527deb`) and diff
whitespace check. These corroborate actual assertions rather than only names.
Python/TS used existing installed native artifacts, not a review rebuild; their
candidate-bound implementation evidence and inspected new behavior remain
available, with that provenance limit explicit. The SDK reviewer additionally
ran the concrete schema-loss reproduction. The implementation task records
full client 312 tests, queue 65, interfaces 19, DataCard 36 and affected gates;
review did not rerun those broad aggregates. Source remained at the candidate.

Only Linux x86_64 execution is established. No cancellation runtime test,
non-Linux run, allocation measurement or benchmark was performed. Existing
source-sized IPC representation is allowed and is not falsely called zero-copy.

TDD remains **VIOLATED** for dtype fixes and frame_leading/send_leading code
written before assertions, plus preserved earlier history. TS supplies a genuine
baseline behavioral RED for later-batch successful end. Rust lacked the baseline
multi-batch entry and Python baseline coalescing exercised a previously fixed
case; neither is claimed as a behavioral RED. Source refactoring alone needs no
manufactured RED. These process facts do not replace the behavioral verdict.

The original FIND-TASK-004-3 is now closed; all six other prior closures remain.
This round's remaining scope is newly changed shared preparation and its proof,
including one fix-induced supported-use regression. It is not a request to
restart the SDK implementation or expand product semantics. One cohesive R3
correction can address findings 8–11 at existing owners.
