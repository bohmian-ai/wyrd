---
id: TASK-002
kind: implementation
status: review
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

## Execution record

Base `aa3a52366`. The maintainer limited macOS to implementation and
functional checks; official benchmarks run later on Linux. So no `dist`
build, Full-clock sweep or unpaced readback ran here. The runs below used
non-LTO `release` binaries, a dirty tree and `--pace`, and are functional
evidence only, never a performance result.

### Functional runs on macOS, Fast clock

| Case, pace | Verdict | Matched / expected, measured and warmup | Bytes read | Readback | Drain and capture |
|---|---|---|---:|---:|---:|
| `buffered-64kib-capture-metadata.c64`, 120/s | VALID (diagnostic) | 3,600 / 3,600 and 1,200 / 1,200 | 426,235 | 0.06 s | 13.4 s |
| `buffered-64kib-capture-payload.c64`, 120/s | VALID (diagnostic) | 3,600 / 3,600 and 1,200 / 1,200 | 632,376,253 | 0.45 s | 14.4 s |
| `streamed-1kib-capture-metadata.c1`, 120/s | INVALID: 27 arrivals never sent | 3,573 / 3,573 and 1,199 / 1,199 | 419,067 | 0.03 s | 12.8 s |
| `buffered-64kib-capture-payload.c64`, 120/s, `--profile` | INVALID: 7 arrivals never sent, lateness p99 7.2 ms | 3,592 / 3,592 and 968 / 968 | 600,753,401 | 6.19 s | 25.1 s |
| `buffered-64kib-capture-payload.c64`, 20/s | INVALID: 200 samples a window | 600 / 600 and 198 / 198 | 105,141,327 | 0.14 s | 12.9 s |
| `streamed-1kib-capture-metadata.c64`, 20/s | INVALID: 200 samples a window | 600 / 600 and 200 / 200 | 71,931 | 0.02 s | 11.6 s |

Sweeps `20270101t132126158z`, `20270101t132717536z` and `20270101t133111880z`,
run as `scripts/benchmarks/l1.sh gateway --release --allow-dirty --pace <rate>
--cases <ids>`. Every INVALID reason is a pacing or sample-floor rule doing its
job; no call, body or capture was wrong in any run.

### By entry

1. **Implemented; unpaced proof deferred to Linux.** Each call carries an
   8-digit marker in its request and its answer at unchanged sizes. After the
   last drain the driver reads `bifrost.gateway.calls` by request id in bounded
   slices and requires one record per answered call, with its own two bodies
   under payload capture and neither under metadata capture. The fixture
   control names the marked bodies, so older results are refused in
   comparisons. `payload_bodies_reconcile_by_request_id` fails on a removed
   body and on swapped requests or swapped responses alone. The unpaced Full
   check of the 150 s allowance has not run; nothing samples, lowers the load
   or extends the deadline, and a readback that runs out is INVALID.
2. **Pass.** Gateway runs Fast by default and Full with `--soak`, for the
   routine and explicit selections. `scripts/benchmarks/l1.sh` refuses a bad
   category, flag or selector, and `--soak` outside Gateway, before building.
   `category_listing_scripts_build_nothing` covers the refusals and that
   Gateway makes one build and no SDK build. Verification and both Bifrost
   categories keep their clocks.
3. **Pass.** The 500 µs target is gone. Each window needs 1,000 samples for
   each handoff, on c1 and c64 alike.
4. **Pass.** `capacity compare` reads L1 sweeps and case records, and refuses
   each incompatibility by name. Only a Full, clean, routine `dist` sweep with
   every case VALID enters history. Five cases with 60,000-sample histograms
   over five decades published under 1 MiB a file and rendered the same table
   from history. Real case files are 367 to 382 KB.
5. **Implemented; CPU profiles deferred to Linux.** The scheduler and its
   tests moved to `gateway/schedule.rs`, which L2 now uses. Exactly 5 ms p99
   lateness passes; more, or one missed or capped arrival, is INVALID. Pace
   alone is diagnostic in records and tables. Bare `--profile` captured server
   and driver heaps. `samply` is not installed here: both CPU captures left a
   note and changed no verdict. Symbolized CPU profiles remain unproven.
6. **Deferred to Linux.** The five-case Fast and Full sweeps have not run.

### Remaining on Linux

- `mise run benchmark:l1:gateway` and `mise run benchmark:l1:gateway -- --soak`
  on `dist`: five VALID cases and 15 windows on each clock.
- Entry 1's unpaced Full readback of `buffered-64kib-capture-payload.c64` and
  `buffered-1kib-capture-metadata.c64`, within 150 s.
- CPU profiles of the 64 KiB pair with `samply` installed.
