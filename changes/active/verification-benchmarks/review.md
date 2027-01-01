# Verification and Gateway benchmark review

## Revision 2 · TASK-001–005 readiness

**REVISE_TASKS** on the reviewed revision. The independent re-review
closed both earlier blockers and found one readback gap across 001 and 002.
The plan now addresses that finding. The revised tasks have not received
a new readiness verdict.

Reviewed the working tree at `4910dfd32b721c8f778b7ffc9c72d7b1bbe3d654`,
including the untracked [approved specification](spec.md), design and
[plan](tasks/README.md) before the readback edits. The caller verified the SHA-256 of the
checksum listing for `spec.md design/*.md tasks/*.md` before and after
review as `9dbdc66dae9304e3fe23f1bdd45c06b97d2171d211d45a00dbe69c8f0037ddc4`.

### Readback finding · REQ-007 and REQ-014

**Addressed in the plan.** The
[150 s per-case allowance](../../../crates/wyrd/wyrd-capacity/src/experiment.rs#L258-L279)
covers all drains, reconciliation and capture. The older baseline illustrates
the scale. It supplies no readback timing and establishes no failure.

- [001, entry 2](tasks/TASK-001-direct-and-queued.md#acceptance-and-execution-record)
  now checks both the 3,000/s direct Assert and unpaced Rust Agent c64
  early. The [earlier run](../../inactive/bifrost-write-throughput-and-retention/design/l1-baseline-74034459d.md#L10-L11)
  recorded 744,196 samples there versus 270,000 at the fixed rate.
- [002, entries 1 and 6](tasks/TASK-002-gateway-l1.md#acceptance-and-execution-record)
  require early unpaced Full checks of 64 KiB payload c64 and 1 KiB
  metadata c64, recording counts, bytes and elapsed time per case.
  The [older Gateway samples](../../inactive/bifrost-write-throughput-and-retention/design/l1-baseline-74034459d.md#L36-L39)
  imply about 98 GiB of request and response content for the payload case
  and 5.9 million identities for the small metadata case, before warmup.
  Both tasks preserve the load, deadline and complete coverage. If the
  work cannot fit, the case is invalid and the constraint returns to design.
- **Make a swap observable.** The driver [reuses one request body](../../../crates/wyrd/wyrd-capacity/src/bin/capacity/gateway/run.rs#L842-L860)
  with [fixed answers](../../../crates/wyrd/wyrd-capacity/src/bin/capacity/gateway/run.rs#L952-L963).
  Comparing identical bytes can miss a swap even when keyed by request ID.
  Task 002 now requires distinguishable content at the agreed sizes and
  separate failures for swapped requests and swapped responses.

### Prior findings

- **[004](tasks/TASK-004-retire-l2.md) closed.** The focused model and UI
  selectors exercise populated Gateway waits and real seeded query answers.
- **[005](tasks/TASK-005-gateway-leaderboard.md) closed in the plan.**
  Peak sampled stack PSS, shared-mapping validation and incomplete coverage
  handling match the [benchmark exception](../../../AGENTS.md#L77-L84).
  Real collection remains unverified until the Linux pilot.
- Full Agent fanout, interim clocks, history file sizes, independent engine
  proof and production builds are covered. Coordinate scheduler reuse
  between 002 and 005 without adding a dependency.

The reviewer inspected the packet and relevant source, tests and runner
definitions. No builds, tests, benchmarks or external product checks ran.

## TASK-001 · Direct and queued

**PASS** on `f0c068ed8..37a24bc55` (`vb/task-001`, Round 2 repair review; code
under test `a80af678d`). Reviewed read-only by Astra 6.3 medium
(`wyrd-task-review`) under the maintainer's explicit exception that macOS is
used for implementation and functional verification while official benchmark
sweeps run later on Linux.

All seven Round 1 blocking findings (`f0c068ed8..3f8d98915`) are closed with no
new blocking defects:
1. **Closed (REQ-003, REQ-007):** Grouped settlement winners share one recorder
   lock and timestamp; `settlement.rs` verifies grouped Postgres transactions,
   window attribution, and delayed publication.
2. **Closed (REQ-003):** Admission and completion use one server monotonic clock;
   cumulative held time includes unfinished executions at snapshot boundaries;
   missing admission timing invalidates measurement.
3. **Closed (REQ-007, REQ-011):** Reconciliation checks exact Verifier/subject
   UIDs, requirement IDs/counts, `check.kind`, verdicts, inputs, and canonical
   tool calls; unfinished `running` versions are reread without earning credit.
4. **Closed (REQ-003, REQ-007):** Queued p99 criteria enforce the 1,000-sample
   window floor; warmup propagates invalid observations, refusals, wrong
   verdicts, lost writes, and ledger discrepancies; setup drains before warmup;
   drain scrape failures propagate.
5. **Closed (REQ-008, REQ-012):** `Sweep::historical()` rejects non-`dist` and
   missing build profiles.
6. **Closed (REQ-007):** All benchmark admission bookkeeping, allocations,
   settlement hooks, telemetry, and metrics routes are strictly gated behind
   `#[cfg(feature = "bench")]`.
7. **Closed (REQ-002, REQ-007, REQ-012):** Post-reconciliation publication and
   queued canonical fanout are verified functionally (`direct-verify-assert-r3000`
   VALID 360k/360k in 45.0 s; `queued-verify-assert-d64` 22,770/22,770 in 83.1 s
   and `queued-verify-d64` 17,959/17,959 in 84.6 s with zero reconciliation
   errors, INVALID solely on macOS host CPU >10%); Rust, Python, and TypeScript
   rate-selection tests cover `-r2000`/`-r3000`/`-r4000` through schedule and
   saved record.

Advisory notes preserved for Linux baseline work: official Linux runs remain
outstanding; actual held queue depth stayed below 64 and throughput declined
across windows.

## TASK-002 · Gateway L1 (Round 2)

**FIX_REQUIRED** on `aa3a52366..bd02f91aa4a75b29dbae34c007c355dacba1ab7b`
(`vb/task-002`). Reviewed read-only by Astra 6.3 medium (`wyrd-task-review`).
Findings 1, 2, 4, 5, and the Entry 5 heap-inspection exception are closed;
one defect remains:

- **REQ-014 (Finding 3 remaining):** `gateway/workload.rs:655-726` splits SSE
  events at blank lines but interprets each `data:` line within an event as an
  independent JSON frame, so a missing event separator (`\n\ndata: ` → `\ndata: `)
  still passes as `Outcome::Answered`. Validate each complete SSE event as a
  single payload and add a real-fixture negative test for a missing separator.
