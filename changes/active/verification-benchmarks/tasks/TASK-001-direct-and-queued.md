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

**Outcome: `BLOCKED`.** Entries 1, 3 and 5 pass and the direct Agent part of
entry 4 passes. No queued case has a VALID standard run on macOS. The
cause is a memory leak in the pinned `arrow-rs` fork, outside this
repository. Base `f0c068ed8`; code under test ends at `3a3e4497b`.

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

- **A**: `20261231t031506315z`, `b80fcc44b`, `dist`:
  `mise run benchmark:l1:verification -- --cases direct-verify-assert-r3000,direct-verify-c64,direct-verify-assert-python-r3000,direct-verify-assert-typescript-r3000,queued-verify-assert-d64,queued-verify-d64`
- **B**: `20261231t044842192z`, `3a3e4497b`, non-LTO `release`:
  `mise run benchmark:l1:verification -- --cases direct-verify-assert-python-r3000 --release`
- **C**: `20261231t041336950z`, non-LTO `release`, dirty source, heap profiler
  attached: `--cases queued-verify-assert-d64 --profile heap --allow-dirty --release`.
  Diagnosis only; it is not acceptance evidence.

The maintainer authorized non-LTO `bench:build:release` binaries for macOS runs
in this task. `dist` stays the default, and `build.profile` in each record now
names the build measured. Do not compare B's latency with A's: the builds differ.
Commits after `b80fcc44b` change only the build option, that label and the
Python driver, so A's Rust and TypeScript results stand.

### By entry

1. **Pass.** The settlement journey `a_benchmark_credits_each_committed_win_once`
   passed on `199c64307` in `mise run test:bench:journeys`.
2. **Blocked.** The early readback check passes for both direct cases in A.
   Both queued cases fail as above. In A the server exited 70 at stop.
   The Assert case had 3,413 commit credits for 3,477 completions in window 3.
   Median outstanding depth was about 40 of the requested 64 for Assert and
   45 for Agent, so the actual depth is below the target as well.
3. **Pass.** No paced slot was missed. Goals per window:

   | SDK | Invocation to usable < 2 ms | Scheduled arrival to usable < 2 ms | Server HTTP < 500 µs |
   |---|---|---|---|
   | Rust | met, 0.640 ms median p99 | **missed**, 2.209–2.470 ms | met, about 0.257 ms |
   | Python | met, 0.304–0.400 ms | met, 0.712–0.752 ms | met, 0.108 ms median p99 |
   | TypeScript | met, 0.729–0.964 ms | met, 1.226–1.358 ms | met, 0.282–0.299 ms |

   The Rust miss is a valid measurement. The Rust driver's own start
   lateness p99 is 1.844–2.050 ms, which uses most of that goal.
4. **Partly blocked.** The direct canonical Agent case reconciled its full
   fanout for all 33,926 executions. Agent overhead p99 was 308–340 ms, so
   that goal is missed. Volume is 264.9/s. The queued Agent case is
   selectable, but its full fanout is unproven because its readback never
   completed.
5. **Pass.** `-r2000`, `-r3000` and `-r4000` per SDK are selection-tested
   through the schedule and saved record. Only 3,000/s was run.

### Blocker: `arrow-buffer` leaks a mutex per buffer conversion on macOS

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
  round trips. With the patch below both are 0, a claimed reservation still
  follows its buffer, and the fork's 396 `arrow-buffer` library tests pass.

```diff
-    pub(crate) fn from_bytes(bytes: Bytes) -> Result<Self, Bytes> {
+    pub(crate) fn from_bytes(mut bytes: Bytes) -> Result<Self, Bytes> {
...
-        let reservation = bytes.reservation.take();
+        let reservation = mem::take(&mut bytes.reservation);
...
-    pub(super) fn into_buffer(self) -> Buffer {
-        let bytes = unsafe { Bytes::new(self.data, self.len, Deallocation::Standard(self.layout)) };
+    pub(super) fn into_buffer(mut self) -> Buffer {
+        let mut bytes = unsafe { Bytes::new(self.data, self.len, Deallocation::Standard(self.layout)) };
         #[cfg(feature = "pool")]
-        bytes.reservation.replace(self.reservation.take());
+        {
+            bytes.reservation = mem::take(&mut self.reservation);
+        }
```

`TrackedReservation::replace` is then unused and should be deleted.

**To unblock:** land the patch in the fork, move the revision in the root
`Cargo.toml` and regenerate `workspace-hack`, then run both queued cases on the
standard clock. That the patch alone clears the stall is inferred from the
profile, not yet measured. The other 2.8 GB is per-batch memtable metadata that
the ledger does not count.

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

No Rust source changed after `cc0311a7b`.
