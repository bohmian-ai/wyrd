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

## TASK-002 · Gateway L1 (Round 1)

**FIX_REQUIRED** on `aa3a52366..6194d3346cfbcd6326e15b946e5d95056168ce60`
(`vb/task-002`). Reviewed read-only by Astra 6.3 medium (`wyrd-task-review`)
under the maintainer's explicit macOS implementation-only exception.

Open blocking findings returned to the writer:
1. **REQ-007, REQ-014 (Entries 3, 5):** Paced start lateness is recorded before
   spawning the request task instead of at the actual request-start boundary.
2. **REQ-007, REQ-008, REQ-014 (Entries 4, 5):** `Samples::arrivals` merges
   missed and capped counts and drops the sent-arrival lateness distribution.
3. **REQ-013, REQ-014 (Entries 1, 3):** Buffered and streaming validators can
   accept corrupted content or out-of-order stream frames when marker, length,
   and frame counts still match.
4. **REQ-007, REQ-013, REQ-014 (Entries 1, 3, 4):** Gateway drain timer starts
   after in-flight requests finish (excluding client drain time from the 60 s
   limit), and a zero-outstanding scrape arriving after expiry passes.
5. **REQ-007, REQ-008 (Entry 4):** A case invalidated during persistence stays
   VALID in its standalone case JSON and remains accepted by direct
   `capacity compare`.
6. **Evidence gap (Entry 5):** Readable live and cumulative allocation bytes and
   objects for server and driver heap captures in `20270101t133111880z` were not
   inspected via `pprof` / `go tool pprof`.
