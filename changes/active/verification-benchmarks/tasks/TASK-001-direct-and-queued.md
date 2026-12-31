---
id: TASK-001
kind: implementation
status: in_progress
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

## Execution record

**Outcome: `BLOCKED`.** Entries 1, 3 and 5 pass. Every measured path now
reconciles completely, queued cases included. Both queued cases are still
INVALID for one reason: the server cannot flush Scribe inside its 35 s
shutdown budget and exits 70 after the evidence is captured. Base
`f0c068ed8`; code under test ends at `032076dff`.

### Results on the current clock

Host: Apple M3 Pro, 11 CPU, 18 GiB, macOS 15.7.3. All runs use 30 s warmup and
three 30 s windows. "Capture" is drain, reconciliation and evidence capture
against the 150 s allowance. Counts include warmup.

| Case | Run, commit, build | Verdict | Matched / expected | Bytes read | Readback | Capture |
|---|---|---|---|---:|---:|---:|
| `direct-verify-assert-r3000` | A | VALID | 360,000 / 360,000 | 901,596,851 | 17.8 s | 28.3 s |
| `direct-verify-c64` | A | VALID | 33,926 / 33,926 | 173,141,634 | 4.2 s | 15.7 s |
| `direct-verify-assert-typescript-r3000` | A | VALID | 360,000 / 360,000 | 901,597,555 | 17.9 s | 29.9 s |
| `direct-verify-assert-python-r3000` | B | VALID | 360,000 / 360,000 | 901,596,019 | 20.2 s | 32.2 s |
| `queued-verify-assert-d64` | A | INVALID | 0 / 23,187 | 0 | not started | 157.1 s |
| `queued-verify-d64` | A | INVALID | 0 / 18,846 | 1,189,851 | 142.1 s, incomplete | 157.1 s |
| `queued-verify-assert-d64` | C, diagnostic | VALID (diagnostic) | 14,440 / 14,440 | 36,143,332 | 7.8 s | 23.9 s |
| `queued-verify-assert-d64` | D | INVALID, stop only | 23,735 / 23,735 | 59,415,678 | 10.7 s | 25.1 s |
| `queued-verify-d64` | D | INVALID, stop only | 18,331 / 18,331 | 93,547,340 | 18.5 s | 31.9 s |

- **A**: `20261231t031506315z`, `b80fcc44b`, `dist`:
  `mise run benchmark:l1:verification -- --cases direct-verify-assert-r3000,direct-verify-c64,direct-verify-assert-python-r3000,direct-verify-assert-typescript-r3000,queued-verify-assert-d64,queued-verify-d64`
- **B**: `20261231t044842192z`, `3a3e4497b`, non-LTO `release`:
  `mise run benchmark:l1:verification -- --cases direct-verify-assert-python-r3000 --release`
- **C**: `20261231t041336950z`, non-LTO `release`, dirty source, heap profiler
  attached: `--cases queued-verify-assert-d64 --profile heap --allow-dirty --release`.
  Diagnosis only; it is not acceptance evidence.
- **D**: `20261231t204200878z`, `032076dff`, non-LTO `release`:
  `mise run benchmark:l1:verification -- --cases queued-verify-assert-d64,queued-verify-d64 --release`

The maintainer authorized non-LTO `bench:build:release` binaries for macOS runs
in this task. `dist` stays the default, and `build.profile` in each record now
names the build measured. Do not compare B's latency with A's: the builds differ.
Commits after `b80fcc44b` change the build option, that label, the Python
driver and the Arrow fork pin. The pin changes only how a buffer hands over
its memory reservation, so A's and B's direct results were not rerun.

### By entry

1. **Pass.** The settlement journey `a_benchmark_credits_each_committed_win_once`
   passes on `032076dff` in `mise run test:bench:journeys`.
2. **Blocked at server stop.** The early readback check passes for both direct
   cases in A. In D both queued cases reconciled every identity, verdict and
   detail with nothing lost, and commit credits cover every completion.
   Assert completed 150.1/s with a median window submission-to-commit p99 of
   542 ms and queue wait p99 of 124 ms. Agent completed 119.7/s with 689 ms
   and 103 ms. Median outstanding depth was about 40 of the requested 64 for
   Assert and 45 for Agent, so actual depth is below the target. These
   numbers come from INVALID records and are not results.
3. **Pass.** No paced slot was missed. Goals per window:

   | SDK | Invocation to usable < 2 ms | Scheduled arrival to usable < 2 ms | Server HTTP < 500 µs |
   |---|---|---|---|
   | Rust | met, 0.640 ms median p99 | **missed**, 2.209–2.470 ms | met, about 0.257 ms |
   | Python | met, 0.304–0.400 ms | met, 0.712–0.752 ms | met, 0.108 ms median p99 |
   | TypeScript | met, 0.729–0.964 ms | met, 1.226–1.358 ms | met, 0.282–0.299 ms |

   The Rust miss is a valid measurement. The Rust driver's own start
   lateness p99 is 1.844–2.050 ms, which uses most of that goal.
4. **Blocked at server stop.** The direct canonical Agent case reconciled its
   full fanout for all 33,926 executions. Agent overhead p99 was
   308–340 ms, so that goal is missed. Volume is 264.9/s. In D the queued
   Agent case reconciled its full fanout for all 18,331 executions with no
   unreconciled ledger entry. Its record is INVALID for the stop alone.
5. **Pass.** `-r2000`, `-r3000` and `-r4000` per SDK are selection-tested
   through the schedule and saved record. Only 3,000/s was run.

### Blocker: Scribe does not flush within the shutdown budget

From the queued Agent case's server log in D:

| Time after `SIGTERM` | Event |
|---:|---|
| 0.0 s | Shutdown starts; 1.15 GB is in memtables, the outbox is empty |
| 10.7 s | `gateway.calls` publishes |
| 11.5 s | `traces.spans` publishes |
| 22.2 s | `verification.execution_history` publishes |
| 35.0 s | `Scribe shutdown did not flush every retained owner`; exit 70 |

- The server's default `shutdown.drain_ms` is 35 s and the harness allows 45 s
  for the exit. The Assert case exited 70 with 1.17 GB in memtables and near-equal
  teardown time. The same cause is inferred: the next case overwrote its log.
- Direct Assert cases hold about 1.08 GB and stop cleanly in 24–25 s of
  teardown, so bytes alone do not explain it. Run C stopped cleanly with
  0.73 GB, in 45.0 s of teardown.
- Reconciliation had already read every execution. Rows still in memtables
  stay in the WAL for recovery, so this is a stop failure and not proof of
  lost evidence. The log also shows three usage records refused by the closed
  outbox and deferred to durable pending custody.

No fix was attempted. Options:

1. **Recommended: publish Scribe before the stop.** `LocalServer::publish_scribe`
   already exists. Calling it after reconciliation spends the 150 s capture
   allowance, of which 118 s or more is unused, and changes no timed window,
   load or deadline. It must be recorded in the capture time.
2. **Speed up Scribe's shutdown flush.** `flush_all` flushes shards one after
   another. This also helps production restarts, but it is a Bifrost
   change outside this task.
3. **Raise the benchmark server's drain budget.** The configuration allows 60 s,
   but the harness's 45 s stop limit and the 60 s teardown allowance would
   have to grow with it. This extends a deadline and is not recommended.

### Resolved: `arrow-buffer` leaked a mutex per buffer conversion on macOS

- In A the server held 1.3 GB on its ledger while the allocator had committed
  18.5 GB of the 19.3 GB process ceiling. The pressure ratio passed 0.95 and
  the workload controller paused all work. It resumes at 0.90, which leaked
  memory never lets it reach. The outbox and readback queries then stalled.
- The heap profile in C shows 10.08 GB live. 7.24 GB is boxed pthread
  mutexes allocated under `TrackedReservation::take`.
- `MutableBuffer::into_buffer` and `MutableBuffer::from_bytes`
  (`arrow-buffer/src/buffer/mutable.rs`, fork revision `f45d930c5`) lock the
  source's reservation, then `mem::forget` the source. On macOS the first
  lock allocates the mutex, so each conversion leaks 64 bytes requested.
  Linux futex mutexes allocate nothing; no Linux run was made to confirm it.
- The code exists only under Arrow's `pool` feature. Wyrd needs that feature:
  `claim_batch_output_charge` in `bifrost-execution` uses it to charge query
  output to the memory budget. Removing it does not compile, so that attempt
  was reverted.
- A throwaway crate with a counting allocator measured 10,000 leaked
  allocations per 10,000 `into_buffer` calls and 20,000 per 10,000
  round trips, and 0 with the reservation moved by `mem::take`.
- The fork merged that fix as `36b5f638e`, and `032076dff` pins it. In D the
  committed memory ended at 5.8 GB for Assert and 7.6 GB for Agent, with a
  pressure ratio of 0.30 and 0.40 against the 0.95 pause threshold. It still
  grows about 1 GB per window.

### Python pacing correction

Python was INVALID in A with start-lateness p99 of 5.012–5.020 ms. A shorter
interpreter switch interval (`82d139937`) did not help: 9.384–9.507 ms in
`20261231t042912178z`. The cause is macOS timer slack, which wakes even one
idle thread up to 10 ms late on a 21 ms sleep. `3a3e4497b` replaces that change
with sleeps of two thirds of the remaining wait. Lateness p99 is now
0.502–0.504 ms. The limit is unchanged.

### Checks

| Command | Revision | Result |
|---|---|---|
| `cargo nextest run --locked -p wyrd-capacity -E 'not test(pg_)'` | content of `cc0311a7b` | 234 passed, 8 skipped |
| `cargo clippy --locked -p wyrd-capacity --all-targets -- -D warnings` | content of `cc0311a7b` | clean |
| `cargo fmt --all --check` | content of `cc0311a7b` | clean |
| `ruff check` and `ruff format --check` on the Python driver | `3a3e4497b` | clean |
| `wyrd-server-verification` telemetry tests with `bench` | `b80fcc44b` | 9 passed |
| Clippy on the server crates with `bench` | `59e5909ce` | clean |
| `mise run test:benchmark:l1` | `b80fcc44b` | 5 of 5 passed |
| `mise run test:postgres:contract` | `b80fcc44b` or earlier, scripts unchanged since | passed |
| `mise run test:bench:journeys` | `032076dff` | settlement, Scribe, Gateway and control journeys passed |
| `mise run lints:bifrost` | `032076dff` | clean |
| `mise run check:workspace-hack` | `032076dff` | clean |

No Rust source changed after `cc0311a7b`; `032076dff` changes the Arrow pin.
The first journey attempt stopped before any test because an older
Homebrew `pnpm` came first on `PATH`. The rerun put the pinned one first.
