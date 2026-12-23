# TASK-004-R3 closure review: table execution, casts and cancellation

## Subject and assignment

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping`.
- Prior candidate/base: `67861a593376a481ff10e64ac16a2ce9000ebdee`.
- Candidate: `9c2a71e48c69a2d10221e52e6ebbef097101e95d`.
- Reviewed `git diff 67861a593 9c2a71e48` for shared experiments, both changed
  native SDK calls and the changed publication journeys, with preceding R2
  source-backed context. HEAD remained at the candidate during this review.
- Authority: approved spec revision 11 REQ-006/009, original TASK-004, R2/R3
  task and evidence, prior R2 verdict and finding records, shared table design,
  dynamic-preparation supplement, root/Python/TS AGENTS, spec-driven workflow,
  maintainer/Rust guides and TESTING. CodeGraph preceded code lookup.
- Assigned scope: FIND-9, FIND-10, FIND-11, SDK wrapping, affected acceptance
  coverage and residual rules. The separate queue specialist owns FIND-8 and
  its candidate sizing/accounting/deletion boundary.

This is discovery and closure review, not independent validation of these
findings. Root coordinates execution and the fresh validator reconciles them.
No production source or task expectation was edited by this reviewer.

## Closure assessment

| Assigned obligation | Assessment |
|---|---|
| FIND-9, R3 item 2: shared table preparation uses blocking work | PASS for the originally traced table operation and both IPC consumers. See source trace below. Existing background producer scheduling is disclosed, not silently treated as fixed or promoted to a new task-wide scheduler requirement. |
| FIND-10, R3 item 3; REQ-006 supported explicit-schema conversion/refusal preservation | FAIL: the new scalar check fixes the recorded 1.5 scalar example, but supported List and Struct fractional leaves still truncate. The same new check also rejects the previously valid -0.0 to integer conversion. Retain FIND-TASK-004-10 as incomplete closure at the same shared cast owner. |
| FIND-11, R3 item 4; REQ-009 accepted-prefix cancellation fence | PASS: the existing Rust publication journey now drops a table-call future after its first acknowledged/reported batch, reads that prefix exactly once and asserts finished-end refusal plus Running status. Mutation evidence tests the actual Drop fence. |
| Native SDK boundaries and declaration compatibility | PASS by changed source: Python/TS move owned IPC Vec into the same shared operation; no foreign runtime object crosses its await, no second delivery loop or public parameter/declaration change is introduced. |
| Unchanged original TASK-004 closures | Carry prior source-backed closure evidence forward. This diff does not justify reopening downloads, readonly metric/parameter mappings, hardware, plot files, portable TableData or repeated-end semantics. |

## FIND-9 source trace and the reported background limitation

`experiments/mod.rs:1074–1099` moves the owned source iterator into
`tokio::task::spawn_blocking` for each pull. The IPC reader's per-batch decode
and `cast_batch` live inside that iterator; `stamped` is called in the same
blocking closure. A batch is pulled/prepared only after prior frame ACK/count
reporting has completed. The blocking task returns source ownership for the next
iteration; no new runtime or executor was added.

`sealed_sender.rs:144–169` dispatches the shared frame preparation, body measure
and encoding through the runtime's blocking pool. Transport acknowledgement and
incremental ExperimentRun reporting remain on the async operation. Python
`experiment.rs:1657` and TS native `experiments.rs:646–648` transfer their owned
Vecs directly. Initial IPC schema-reader setup remains synchronous; this is not
a demonstration of input-sized batch decode/cast on the async worker.

The implementor's background limitation is accurate: Producer's existing
`take/pump/drain` path calls `RecordQueue::place/seal`, and preparation there
still executes on its background async task. That execution shape predates R3;
the table-output operation uses the sender path instead. The previous validated
FIND-9 explicitly traced ExperimentRun and SealedBatchSender, and R3 item 2 asks
to trace Rust SDK and both IPC paths. `agent_docs/rust.md:156–157` prohibits
blocking an async request path without a strategy; it does not by itself require
replacing all existing producer-background scheduling in this correction.

The common pure preparation operation is shared even though its callers choose
different execution contexts. That is not evidence of duplicate preparation
logic. Retain the background limitation in the verdict; do not claim whole-queue
CPU isolation, measured throughput or a new SLA. There is insufficient basis to
retain another blocker solely from this pre-existing background path under the
bounded FIND-9 closure assignment.

## FIND-TASK-004-10 — incomplete conversion-preservation closure

**Classification:** INCORRECT for nested inputs; REGRESSION for valid signed zero.
These share the newly added `cast_column` owner and the same existing finding's
requirement to reject fractional truncation while retaining valid casts. They
are not a request for a new blanket lossless-cast guarantee.

**Authority:** REQ-006 preserves supported typed Arrow/dataframe values and
refuses incompatible schemas without silent alteration. R3 item 3 explicitly
requires preserving supported explicit-schema conversion/refusal semantics and
retaining legitimate conversions. List and Struct are supported types:
`wyrd-types/src/schema.rs:511–521` maps them recursively to the existing wire
forms. No unsupported Arrow-type scenario is used.

**Exact location:** `crates/shared/wyrd-client/src/experiments/table.rs:252–280`,
especially the outer-type predicates at 260–268 and `distinct` at 271–272.
Actual consumer: `log_table_ipc:959–963` maps each decoded batch through
`cast_batch`, which invokes this function once per top-level column.

### Nested fractional data still changes silently

Starting with `pa.table({'value': [[1.5]]})`, log under an explicit
`pa.list_(pa.int64())` schema. The baseline Python Arrow safe cast refuses it.
Expected Wyrd behavior is invalid input and no altered values published.
Candidate behavior is successful append of `[1]`, followed by finished Run.
The equivalent supported Struct input `{'value': [{'x': 1.5}]}` under
`struct<x: int64>` also lands `{'x': 1}` and finishes.

Source explains both results. `cast_column` sees top-level List or Struct, so
`source.is_floating()/Decimal` is false and the round-trip refusal is skipped.
The pinned fork (`cc90137cae3ce946a77eff045df4440a800e02ae`) recursively casts
List values through `arrow-cast/src/cast/list.rs:286–298`, and Struct children
through `arrow-cast/src/cast/mod.rs:2321–2390`; both invoke the ordinary child
cast kernel, which permits fractional-to-integer truncation. There is no later
value-preservation check in ExperimentRun or Bifrost to undo that conversion.

Root executed `/tmp/wyrd-r3-nested-cast-review.py`, authored by this reviewer,
against the public Python SDK and real WyrdTestServer. It first asserts both
baseline PyArrow casts refuse, then performs actual Run publication, Bifrost
readback and status inspection. Reported execution exited 0 with:

```text
BASELINE_PYARROW_REFUSED list …
BASELINE_PYARROW_REFUSED struct …
CANDIDATE_ROWS list [{'value': [1]}]
CANDIDATE_STATUS list finished
CANDIDATE_ROWS struct [{'value': {'x': 1}}]
CANDIDATE_STATUS struct finished
```

### A valid zero conversion is newly refused

Starting with `pa.table({'value': [-0.0]})`, log under int64 schema. The former
safe PyArrow cast accepts integer 0. The candidate refuses it as
`WYRD_EXPERIMENT_422_INVALID_INPUT`, saying an integer would truncate it.

`cast_column` casts to integer 0, casts back to positive float zero, then uses
Arrow's `distinct`. I independently checked the pinned fork's
`arrow-ord/src/cmp.rs:168–183`: this comparison uses floating totalOrder and
explicitly treats negative and positive zero as different. This check therefore
confuses a valid integer conversion with fractional truncation. It is a concrete
fix-induced regression, not an inference from missing test coverage.

Root executed `/tmp/wyrd-r3-signed-zero-cast-review.py`, authored here after the
validator's independent observation. The public SDK/server execution exited 0:

```text
BASELINE_PYARROW_ACCEPTED [{'value': 0}]
CANDIDATE_REFUSED WYRD_EXPERIMENT_422_INVALID_INPUT
column value holds a fractional value Int64 would truncate
```

Both scripts used the repository dependency lifecycle:

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python /tmp/wyrd-r3-nested-cast-review.py'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python /tmp/wyrd-r3-signed-zero-cast-review.py'
```

**Consequence:** a scientist can still receive a successful finished result with
altered nested measurements, while another valid input becomes unusable.
The scalar-only passing journey/unit assertions do not establish the full
existing preservation requirement.

**Smallest correction boundary:** finish refusal/valid-conversion handling in
the same shared Rust cast owner, including numeric leaves of already-supported
nested inputs and signed-zero equivalence for this integer-conversion decision.
Preserve legitimate conversions, nulls, field order and partial-call fencing.
Reuse existing cast test and Python publication journey; add the List/Struct
refusal and signed-zero success variants there. Do not restore Python casting,
create an SDK-local validator or broaden the requirement into arbitrary exact
round-trip equality. The implementer owns private Arrow-kernel choices.

## FIND-11 proof inspection

The new case at Rust `experiment_tracking.rs:4065–4110` extends the existing
publication journey rather than starting another suite. Its iterator yields one
batch, then signals on the second pull and waits in the blocking task. A
`tokio::select!` branch drops the in-flight log call at that point, after the
first frame's acknowledgement/report. Releasing the channel allows the detached
blocking pull to finish; it cannot publish further data. Readback asserts exactly
one accepted value, finished end is refused, and a server Run read remains
Running. `TableCall::Drop` at `experiments/mod.rs:1445–1456` retains failure when
accepted/sending state exists. The reported disabling-fence mutation fails at
`expect_err`, which tests this guard rather than unrelated cancellation.

This closes the accepted-prefix future-drop gap. It does not claim a new
Python/Node cancellation API or whole-call atomicity. Those were excluded.

## Verification, authorization and process limits

Root independently reran at the candidate:

- Queue four-test selector PASS (`825031ab-6f54-447c-80c7-3dfa6f4c69ae`).
- Writer plus scalar-cast selectors PASS, 2 tests
  (`49ee9080-d25a-45eb-b57f-c537abc5e6b5`).
- Rust publication/portable journeys PASS, 2 tests
  (`fa933e43-a529-4c27-abfe-333ccebfa984`).
- Python publication/portable journeys PASS, 2 tests in 15.31s.
- Both focused public cast reproductions above establish remaining FIND-10.

The implementor recorded additional full queue/unit, SDK build, lint, declaration
and dependency checks in R3. Root owns the final remaining SDK check results.
This reviewer did not run concurrent tests/builds. No benchmark, peak-memory
experiment or non-Linux execution was performed.

The task/design still label the retained-ledger versus transient-scratch boundary
proposed, while the implementor reports a later `/wyrd-implement` instruction as
agreement. This reviewer does not fabricate that missing conversation or promote
code into approval. Root must distinguish any documentary/authorization
reconciliation from code defects; it does not affect the concrete FIND-10
counterexamples. Task's stale status is not independently classified as another
production defect here.

TDD remains VIOLATED for the disclosed FIND-8 subcases written after production.
The scalar cast RED/GREEN and the cancellation mutation are credible for their
recorded scope; neither establishes nested cast correctness. No historical RED
or production churn is demanded to repair the process history.

Overall assigned-scope recommendation: FIND-9 and FIND-11 close; retain
FIND-TASK-004-10 for the shared cast correction, subject to independent validator
reconciliation. FIND-8 verdict belongs to the separately assigned specialist.
