---
id: TASK-002
kind: implementation
status: complete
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
   and driver heaps, which nobody has inspected: `pprof` is not installed here
   (see [Round 1 repairs](#round-1-repairs)). Neither is `samply`: both CPU
   captures left a note and changed no verdict. Symbolized CPU and heap
   profiles remain unproven.
6. **Deferred to Linux.** The five-case Fast and Full sweeps have not run.

### Remaining on Linux

- `mise run benchmark:l1:gateway` and `mise run benchmark:l1:gateway -- --soak`
  on `dist`: five VALID cases and 15 windows on each clock.
- Entry 1's unpaced Full readback of `buffered-64kib-capture-payload.c64` and
  `buffered-1kib-capture-metadata.c64`, within 150 s.
- CPU profiles of the 64 KiB pair with `samply` installed.
- `pprof` inspection of the server and driver heaps of that run: live and
  cumulative bytes and objects, with symbols.

### Round 1 repairs

Every fix is in `wyrd-capacity`; no production crate changed. The functional
runs above predate these repairs and were not repeated: the repairs are proved
by focused tests only. A paced run may now report more lateness, because
lateness includes the time before the request starts.

| Finding | Repair | Regression test |
|---|---|---|
| 1. Lateness at the wake-up | `open_loop` measures from the scheduled instant to the instant each request starts. An arrival that starts no request is missed. | `a_request_delayed_after_an_on_time_wake_invalidates_the_case`: an on-time wake is VALID at 5 ms and INVALID at 6 ms. `an_arrival_that_starts_no_request_is_missed` |
| 2. Arrival evidence discarded | The record keeps `missed` and `capped` apart and each window's lateness histogram. `capacity report` renders all three from the file. | `a_late_or_unsent_arrival_invalidates_a_paced_case`, `the_lateness_distribution_survives_a_saved_case` |
| 3. Malformed answers accepted | Marked buffered content must match byte for byte. A stream needs exact chunk content, one `stop`, no later choice, then one usage event, then `[DONE]`. | `corrupted_answers_are_wrong_at_the_same_marker_length_and_count` |
| 4. Drain missed client work | The drain and its 60 s limit run from the admission stop. New criterion `drained-in-time` fails a longer drain even when its last read finds nothing left. | `a_drain_runs_from_the_admission_stop_and_expires_at_its_limit`: delayed calls, delayed outbox, and an empty read after expiry |
| 5. Late persistence ignored | Direct `report` and `compare` of a case file apply the status and reasons of its entry in the sweep record beside it. A case file moved away from its sweep has no such entry and keeps its own verdict. | `persistence_failures_invalidate_the_row`, extended to both readers |

Two further defects were found and fixed:

- L2 `capacity` markers held parentheses, which the fixture does not echo, so
  marker checking from Round 0 would have refused every buffered L2 answer.
  `contention_markers_come_back_in_every_answer` covers it against the real
  fixture.
- Two profiler tests failed intermittently. The stand-in profiler's shell could
  lose the interrupt (3 of 1,099 tries; 0 of 1,121 after the fix), and the test
  guessed its startup at 500 ms. It now waits for the stand-in to report ready.

**Heap inspection: not done.** `go`, `pprof` and `samply` are not on the path,
and `mise which` finds neither `pprof` nor `go`. The captures in
`target/benchmarks/l1/gateway/20270101t133111880z/` are the server's
(217,607 bytes) and the driver's (38,958 bytes). Their contents are unverified,
so this is deferred to Linux with the CPU profiles.

Checks:

| Command | Result |
|---|---|
| `cargo nextest run --locked -p wyrd-capacity -p wyrd-dev-fixtures -E 'not test(pg_)'` | 258 passed, 8 skipped |
| `cargo nextest run --locked -p wyrd-capacity -E 'test(profil)' --stress-count 15` | 15 of 15 iterations passed |
| `cargo clippy --locked -p wyrd-capacity -p wyrd-dev-fixtures --all-targets -- -D warnings` | clean |
| `cargo fmt --all --check`, `git diff --check` | clean |

### Round 2 repair

The stream check read each `data:` line as its own event, so a stream missing
the blank line between two events still passed. `EventReader::push` in
`gateway/workload.rs` now joins an event's data lines with newlines and
validates them as one payload. It also refuses any event line that is not data.

`a_stream_missing_an_event_separator_is_wrong` takes the fixture's own stream
and removes each of its five separators in turn, keeping every data line, the
marker and the order. Each is refused, as is a non-data line, and the unchanged
stream passes.

| Command | Result |
|---|---|
| `cargo nextest run --locked -p wyrd-capacity --bin capacity -E 'test(gateway::workload)'` | 7 passed |
| `cargo clippy --locked -p wyrd-capacity --all-targets -- -D warnings` | clean |
| `cargo fmt --all --check`, `git diff --check` | clean |
