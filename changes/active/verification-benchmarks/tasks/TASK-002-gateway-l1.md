---
id: TASK-002
kind: implementation
status: proposed
spec: SPEC-verification-benchmarks
spec_revision: 2
requirements: [REQ-005, REQ-006, REQ-007, REQ-008, REQ-009, REQ-010, REQ-011, REQ-012, REQ-013, REQ-014]
depends_on: []
---

# Make Gateway L1 fast and verify what each request records

Use the [five existing Gateway cases](../design/gateway.md#gateway-l1) as
the first consumer of the shared L1 clocks and comparison reader. The
[driver](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/gateway/run.rs#L655)
already measures requests and capture counts. Totals can hide a missing
body. Keep Verification's existing default until 003. Deletion belongs to
004 and comparison with competitors to 005. Follow the [shared checks](README.md#evidence-shared-by-the-tasks).

## Acceptance and execution record

1. **REQ-006, 007, 013, 014 · first local proof.** Select the two buffered 64 KiB
   c64 cases at the same `--pace`. Reconcile each authenticated request,
   answer, timing and staged capture through drain. Verify metadata alone
   versus both bodies, bytes, CPU, RSS, throughput, backlog and drain.

   The [driver reuses one body](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/gateway/run.rs#L842-L858)
   and [buffered validation checks length](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/gateway/workload.rs#L471-L485).
   Make both request and response content distinguish each real call at
   unchanged sizes. Use the same workload for both capture policies,
   paced and unpaced, on both clocks. Keep changed fixtures distinct from
   older results in comparisons.

   The [bench capture journey](../../../../crates/wyrd/wyrd-testing/tests/gateway_bench/main.rs#L59)
   covers metadata. After drain use bounded, authorized batch reads
   outside timed traffic. Match both stored bodies by request ID to the
   expected exchange and verify their absence under metadata capture.
   Exercise the driver's verdict with correct client answers. Removing a
   body, swapping just the requests or swapping just the responses between
   two IDs must each fail, even when lengths and counts still match.

   **Early readback check.** When authorized, check unpaced Full
   `buffered-64kib-capture-payload.c64` for byte volume and
   `buffered-1kib-capture-metadata.c64` for identity volume. For each
   record expected and reconciled counts, bytes read and elapsed time
   for all drains, reconciliation and capture combined against the
   [150 s per-case allowance](../../../../crates/wyrd/wyrd-capacity/src/experiment.rs#L258-L279).
   Reconcile warmup separately from measured work. If complete verification
   cannot fit, mark the case INVALID and return the observed constraint
   to design. Never sample, lower the load or extend the deadline.
   Use the Full sweep in entry 6 for this check when available. A paced
   diagnostic cannot establish unpaced feasibility.
2. **REQ-005, 006, 010, 013 · selection and build.** Extend the
   [registry tests](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/cases.rs#L452-L704)
   and [launcher](../../../../scripts/benchmarks/l1.sh). Match build-free
   listing, early rejection, explicit order and actual launch for routine,
   soak and targeted selections. Run the same five by default and with
   `--soak`. Keep the other three c1 variants explicit, including with
   Full. Check 10 s + 3 × 10 s versus 30 s + 3 × 30 s, unchanged deadlines,
   resources and fixtures, one optimized build and no SDK builds. Isolate
   mutable state under the [shared rule](../design/notes.md#reduce-cycle-time-without-changing-the-workload).
   Until 003, keep Verification on its original 30 s warmup and three
   30 s windows for defaults and explicit cases, including any landed
   001 selections. Reject Verification `--soak` before building.
3. **REQ-007, 013, 014 · validity.** Extend [overhead and phase checks](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/gateway/run.rs#L1191-L1439).
   Verify c1 and c64 buffered 1 KiB, the 32-event stream and both large
   cases against an immediate upstream. Check per-call union of waits,
   stream head and final handoff, first client event, client elapsed and
   phase populations. A shortfall at either handoff or c1 must invalidate
   its own window at 999 samples even if the other passes at 1,000.
   No Gateway latency target applies. Reject malformed streams, shed or
   lost captures, missing timings, unaccounted arrivals and drain expiry.
4. **REQ-007, 008, 010, 012 · shared decisions.** Reuse [lifecycle and
   history tests](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/sweep.rs#L1575-L2148)
   and [validity controls](../../../../crates/wyrd/wyrd-capacity/src/experiment.rs#L5070-L5190).
   Check warmup, late and drain accounting, failure with confirmed cleanup,
   and NOT RUN after interruption or uncertain cleanup. Regenerate summary
   and case evidence from versioned records alone. With unequal populations
   and durations verify pooled histograms and ratios of sums. Compare
   unrounded matched records, overlapping ranges and uncertain bounds.
   Reject every [incompatibility](../spec.md#req-008--make-results-reproducible-and-comparable),
   including opposite clocks. Admit only complete clean single-commit VALID
   Gateway Full sweeps without diagnostic flags or explicit selections.
   No queue or Linux restriction applies. Preserve both Bifrost categories'
   current eligibility and pre-cutover Verification behavior.
   Check that representative Full sweep and case files with the new
   histograms fit the [1 MiB per-file limit](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/sweep.rs#L326-L353)
   and still render from history. Reuse the existing oversize refusal.
5. **REQ-009, 010, 014 · pacing and profiles.** Preserve the [scheduler
   used by L1](../design/gateway.md#preserve-l1-diagnostics-before-removing-l2)
   and its late-wake, cancellation and unsent tests under the surviving
   owner before deletion. Check one rate across cases and client caps.
   On otherwise valid paced input, sent lateness p99 of exactly 5 ms
   passes. Above 5 ms or a single missed or capped slot must invalidate
   the window and case. Inspect the verdict alongside the counters. Mark pace
   alone diagnostic in records and tables. Reuse the large pair for
   paced profiling. Exercise [collector selection and failure](../design/notes.md#diagnostics-for-verification-and-gateway)
   with the [existing profiler](../../../../crates/wyrd/wyrd-capacity/src/profile.rs).
   Verify off, CPU, heap, both, bare flag and missing collector, including
   subsets and both clocks. Inspect real symbolized server and driver CPU,
   live and cumulative heap bytes and objects, scope, RSS and post-drain
   memory by owner. Separate incomplete profiles from workload validity.
6. **REQ-006–009, 011, 013, 014 · macOS.** Run
   `mise run benchmark:l1:gateway` and
   `mise run benchmark:l1:gateway -- --soak`. Require five VALID cases
   and 15 measured windows on each clock. Verify sample counts, phase and
   wall time through cleanup, peak backlog, settled evidence and regenerated
   reports. Reuse entry 1's evidence where equivalent. A focused selection
   alone cannot establish five-case sweep coverage. Exercise targeted
   selection and preserve these results for 003 and 004.
