---
id: TASK-001
kind: implementation
status: proposed
spec: SPEC-verification-benchmarks
spec_revision: 2
requirements: [REQ-002, REQ-003, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009, REQ-010, REQ-011, REQ-012]
depends_on: []
---

# Measure queued completions and direct SDK latency

Add selectable hosted cases to the [existing Verification workload](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/verification/workload.rs)
on the current Verification clock. [Submission drops the ID](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/verification/run.rs#L1915)
and the inner server timer ends before encoding. Close both measurement
gaps using the same fixture and evidence checks. Keep the new cases
explicitly selectable and the existing default and Agent identities intact
until [003](TASK-003-seven-case-sweep.md). Follow the [shared checks](README.md#evidence-shared-by-the-tasks).

## Acceptance and execution record

1. **REQ-003, 007 · first local proof.** With a bench-enabled server and
   repository PostgreSQL, hold one queued Assert past window close. Observe
   HTTP 202, zero credit and one drain result. A committed win followed by
   lost reply and replay counts once in its original window. Check the
   [grouped and fallback paths](../design/notes.md#first-proof-and-invalidation)
   against committed state. Cover mixed wins and replays, rollback, stale
   claims and delayed publication. Unknown commit timing invalidates the
   measurement. Reuse the [settlement journeys](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/settlement.rs)
   for behavior. Observe actual benchmark credits separately. Verify the
   new check runs with the required features and setup. The current
   [bench journey lane](../../../../mise.toml#L951-L963) omits
   `server_verification`. If the check lives there, select it explicitly
   in that lane and confirm selection. Use the existing bench recorder
   with bounded labels. Keep execution IDs out of labels.
2. **REQ-002, 003, 005–008 · hosted controls.** Run the [single Assert](../design/notes.md#hosted-workload-and-pass-criteria)
   with alternating 2 KiB inputs. Verify one warm server and tenant per
   case, reused authenticated connections and one clock per elapsed interval.
   Refill depth 64 only on confirmed wins, including correctly failed
   verdicts. Check saved unique jobs/s, actual depth, driver headroom,
   queue wait and submission-to-commit p99. Keep extra depths selectable.
   No polling per job. For all paths reconcile every identity, verdict and
   reconstructed detail in bounded batches outside timed traffic. Loss
   beyond the old sample must invalidate the case.

   **Early readback check.** When authorized, check both the direct Rust
   Assert at 3,000/s and the unpaced Rust Agent `direct-verify-c64` on
   the current clock (30 s warmup and three 30 s windows). The fixed rate
   schedules 270,000 measured calls. Agent c64 can complete more calls
   with more detail per execution. Verify its full fanout in the same
   run. Reuse equivalent results across entries 2–4 and 003.

   For each case record expected and reconciled counts, bytes read and
   elapsed time for all drains, reconciliation and evidence capture
   combined against the [150 s per-case allowance](../../../../crates/wyrd/wyrd-capacity/src/experiment.rs#L258-L279).
   Include warmup work in reconciliation and keep it out of measured
   totals. The [sample of eight](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/verification/run.rs#L214-L218)
   cannot prove complete readback. If complete verification cannot fit,
   mark the case INVALID and return the observed constraint to design.
   Never sample, lower the load or extend the deadline. Preserve asynchronous
   staging, fencing and [read budgets](../../../initiatives/verification-engine/design.md#read-and-wait-budgets).
   For changed reads prove counts at 1 and 50 and seeded query plans.
3. **REQ-002, 007–009 · direct timing.** Drive Rust, [Python](../../../../sdks/wyrd-sdk-python/tests/benchmark_driver.py)
   and [TypeScript](../../../../sdks/wyrd-sdk-ts/wyrd/tests/profile/verification-driver.mjs)
   separately at 3,000/s total. Verify 64 async Rust callers, 64 Python
   threads or 64 Promise loops in one Node process, one outstanding call
   per caller. Check delayed starts, deferred materialization and
   [response encoding](../../../../crates/wyrd/wyrd-server-http/src/middleware/metrics.rs#L42).
   Preserve return time. Judge both usable-result p99s below 2 ms and
   outer server p99 below 500 µs per window. Check equality, uncertain
   precision and late responses retained for latency but excluded from
   window throughput. Update the [L1 target guidance](../../../../benchmarks/README.md#L155-L159)
   and [target tests](../../../../crates/wyrd/wyrd-capacity/src/experiment.rs#L7818-L7840)
   together. A measured Verification goal miss can be VALID. Incomplete
   evidence is INVALID. Keep retired targets inapplicable.
   Reuse pacing and language tests. Check conversions
   in each real runtime and retain client and binding phase evidence.
4. **REQ-003, 005, 007, 010, 011 · Agent coverage.** Preserve the direct
   Agent selectors and add a separately selectable queued canonical Agent
   case in L1. [Submit currently selects only Assert](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/verification/run.rs#L311-L317).
   Reuse submission and drain. Match the provider and code-call ledger to
   each committed execution and its retained result. Require one Assert,
   two Agents, four provider exchanges and two code calls. A missing turn
   or duplicate credit must fail. For direct Agent overhead exclude the
   union of tool and model intervals per request and show full elapsed
   time separately. Reuse entry 3's target checks with overlapping waits.
   An adjusted p99 at or above 500 µs misses the goal.
   The [model path journey](../../../../crates/wyrd/wyrd-testing/tests/gateway_bench/main.rs#L221)
   covers a single exchange. Prove the full fanout on the real direct
   and queued Agent paths and reuse that evidence in 003 where equivalent.
5. **REQ-002, 008, 012 · rate selection.** Verify explicit direct selections
   above and below 3,000/s for each SDK. Check the chosen rate reaches the
   schedule and saved record without changing routine coverage. Use the
   existing selection owner. 003 owns Full confirmation and record matching.
