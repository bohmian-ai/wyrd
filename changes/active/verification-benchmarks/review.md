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

## TASK-002 · Gateway L1

**PASS** on `aa3a52366..327985ea285f00ae0e9e412210419c0e80456af5` (`vb/task-002`,
Round 3 repair review). Reviewed read-only by Astra 6.3 medium
(`wyrd-task-review`) under the maintainer's explicit exception that macOS is
used for implementation and functional verification while official benchmark
sweeps, `samply`, and `pprof` inspection run later on Linux.

All five Round 1 blocking findings (`aa3a52366..6194d3346`) and the Round 2
SSE-framing defect (`bd02f91aa`) are closed with zero production server changes:
1. **Closed (REQ-007, REQ-014):** Paced start lateness measures from scheduled
   arrival to actual request start; unstarted arrivals count as missed; 5 ms
   passes and 6 ms invalidates.
2. **Closed (REQ-007, REQ-008, REQ-014):** Separate `missed` and `capped` counts
   and each window's lateness histogram survive serialization and `capacity report`.
3. **Closed (REQ-013, REQ-014):** Buffered content matches byte-for-byte, stream
   events validate as single SSE payloads (rejecting missing separators and
   garbage lines), and chunks/stop/usage/`[DONE]` enforce strict ordering.
4. **Closed (REQ-007, REQ-013, REQ-014):** Gateway drain timer and 60 s limit
   anchor to admission stop (`drained-in-time`), failing on delayed client
   completion, delayed settlement, or post-expiry scrapes.
5. **Closed (REQ-007, REQ-008):** Direct `capacity report` and `capacity compare`
   on individual case files apply the adjacent sweep's final persistence
   disposition.
6. **Closed under maintainer exception (Entry 5):** Both heap `.pb.gz` captures
   exist and pass gzip integrity checks; `pprof` semantic inspection, `samply`
   CPU profiling, five-case `dist` Fast/Full sweeps, and unpaced Full readback
   remain deferred to Linux.

## TASK-003 · Seven-case Verification sweep (Round 1)

**FIX_REQUIRED** on `1de47a4fe..66867b167` (`vb/task-003`). Reviewed read-only
by Astra 6.3 medium (`wyrd-task-review`) under the maintainer's explicit macOS
implementation-only exception.

Open blocking findings returned to the writer:
1. **REQ-001, 006–008 (Entry 1):** Engine c64 tasks establish individual
   deadlines without yielding on empty execution, letting tasks execute past
   the window and misaligning throughput, scaling, and CPU accounting.
2. **REQ-004, 007 (Entries 2, 5):** Mixed queued arrivals treat misses as a
   performance goal instead of INVALID, omit the 5 ms queued start-lateness
   validity check, record lateness before task spawn, and permit post-window
   dispatch.
3. **REQ-004, 007, 008 (Entries 2, 5):** Mixed backlog qualification accepts
   sustained positive growth up to 1%, closing outstanding counts include
   drain-only admissions, and summary queued throughput uses controller
   duration instead of matching summed snapshot duration.
4. **REQ-006, 009 (Entries 4, 7):** `--profile` is omitted from forwarded
   case-to-plan arguments (disabling engine heap and SDK runtime profiling),
   and `profile.rs` marks engine-only captures incomplete for lacking a server
   PID.
5. **REQ-004, 008, 012 (Entries 3, 5):** `sweep.rs::historical()` accepts an
   incomplete Mixed reference without verifying host/workload/clock/source/rate/
   confirmation provenance, and reads `benchmarks/verification-host` from the
   working tree (allowing an untracked file on a "clean" tree).
6. **REQ-002, 008, 012 (Entry 6):** Shared-rate reporting attributes an
   arrival-only miss (driver delay) to the SDK and ignores driver saturation
   occurring at the same rate as another SDK's failure.
7. **AGENTS.md Rustdoc:** `vala-verify-bench/src/window.rs` documents task
   panics as returned errors while calling `JoinSet::join_all` (which panics),
   and `verification/run.rs:2992-3007` lacks `# Errors` documentation.

### TASK-003 Round 2 — `FIX_REQUIRED` (`1de47a4fe..41aea8374`, repair `66867b167..41aea8374`)

- **Reviewer:** Codex Astra 6.3 medium (`$wyrd-task-review`, read-only)
- **Verdict:** `FIX_REQUIRED` — Closed 4 of 7 Round 1 findings (#1, #4, #6, #7); 3 remaining blocking findings (zero production server edits; Linux deferral for live sweeps honored):
  1. **R2-1 (REQ-004, REQ-007):** Direct dispatch in `verification/run.rs:2357-2365` lacks the post-sleep deadline check against `stop`, letting expired direct slots dispatch during drain; `as_micros()` at `run.rs:2997-3001,3482-3483` truncates sub-microsecond excess lateness above 5 ms.
  2. **R2-2 (REQ-004):** The 0.2% resolution-tolerance branch (`verification/mod.rs:108-113`, `run.rs:3034-3046`) turns inconclusive zero-crossing positive growth into a pass (`Reading::exact(0.0)`), violating REQ-004 without an approved equivalence margin.
  3. **R2-3 (REQ-004, REQ-008, REQ-012):** `sweep.rs:367-392,436-439` skips Mixed reference validation when the saved case record omits the `MIXED` step instead of binding qualification to the expected sweep case.

### TASK-003 Round 3 — `PASS` (`1de47a4fe..37627e2e8`, repair `dc4fd3ea7..37627e2e8`)

- **Reviewer:** Codex Astra 6.3 medium (`$wyrd-task-review`, read-only)
- **Verdict:** `PASS` — All 3 Round 2 findings (R2-1, R2-2, R2-3) and all 7 original findings closed; zero production server crate changes; 283 focused tests + Clippy + fmt + `git diff --check` clean; Linux deferral for optimized builds, live sweeps, and profiler captures honored under maintainer exception.

### TASK-004 Round 1 — `PASS` (`7e4f7ef77..f94ae8123`)

- **Reviewer:** Codex Astra 6.3 medium (`$wyrd-task-review`, read-only)
- **Verdict:** `PASS` — Zero blocking findings. Live L2 tasks, CLI dispatch, workloads, client queue, competing query, calibration, and stale references removed with no executable L2 path remaining; historical L1/L2 readers, comparison, and history eligibility preserved; pre- and post-removal debug smokes verified both surviving consumer paths (`direct-verify-model-c1` Gateway wait metrics and `ui-sql/memtable-ui-c1` real Gateway seeding + query validation); zero production server crate changes; 261 focused tests + Clippy + fmt + `deps.sh` + `check:workspace-hack` clean; Linux deferral for optimized `dist` builds and live sweeps honored.

### TASK-005 Round 1 — `FIX_REQUIRED` (`9947d11e8..06e86a0aa`)

- **Reviewer:** Codex Astra 6.3 medium (`$wyrd-task-review`, read-only)
- **Verdict:** `FIX_REQUIRED` — Clean macOS `--smoke`, 3 disclosed stack/product decisions (Kong 3.17, Wyrd nginx proxy, native Wyrd + containerized competitors), synthetic PSS collector, and zero production server edits accepted; 8 confirmed blocking findings:
  1. **CI governance gate (`AGENTS.md`, `agent_docs/rust.md`):** Editing `wyrd-capacity/src/bin/capacity/main.rs` fails required `mise run lint:workspace:governance` (missing complexity lints on modified binary root).
  2. **REQ-015 (Entry 1):** Streaming validation in `leaderboard/client.rs` parses `data:` lines independently without enforcing blank-line SSE event framing, allowing malformed SSE and premature first-content timestamps.
  3. **REQ-015, 016 (Entries 2–3):** 60 s persistence deadline starts after client drain instead of scheduled admission stop, and full per-mode reconciliation happens only after both modes instead of before starting streaming (and Wyrd Scribe drain is not independently established per mode).
  4. **REQ-018 (Entry 3):** `pilot.rs` skips `ran.faults()` when `overloaded()` fires (masking same-path parity/log failures as `Retry`) and treats generic 500s as capacity exhaustion.
  5. **REQ-018 (Entry 3):** Sub-microsecond send-lateness truncation via `as_micros()`, fixed 8-core headroom threshold ignoring actual host CPU count, elapsed time captured before writing/regenerating reports, and pilot boundary test missing exact 99% passing boundary & 200/s (2,000/6,000) schedule.
  6. **REQ-018, 019 (Entries 3, 5):** Pilot/record qualification accepts arbitrary rates/clocks and inherits prior pilot decisions without checking method version; reversed-order confirmation checks opposite `reversed` flags without verifying distinct passes, actual opposite path order, matching deployments, or matching hardware.
  7. **REQ-015, 019 (Entries 1, 5):** Completed calls omit scheduled index and question index, and provider receipts record only a boolean recognition, preventing exact scheduled-sequence reconstruction and mismatch detection.
  8. **AGENTS.md Rustdoc & cleanup (`agent.rs`, `stack.rs`, `mod.rs`, `client.rs`, `corpus.rs`):** Interrupted `Remove` in `agent.rs` drops the stack before awaiting `down()` (breaking interrupted-cleanup guarantee), four missing rustdoc invariants/preconditions, and `TASK-005-gateway-leaderboard.md` elapsed time mismatch (276 s vs 230.44 s in clean smoke record).

### TASK-005 Round 2 — `FIX_REQUIRED` (`9947d11e8..7fcb5250a`, repair `06e86a0aa..7fcb5250a`)

- **Reviewer:** Codex Astra 6.3 medium (`$wyrd-task-review`, read-only)
- **Verdict:** `FIX_REQUIRED` — Closed 7 of 8 Round 1 findings (#1, #2, #4, #5, #6, #7, #8) and confirmed `lint:workspace:governance` exits 0; 1 remaining blocking finding:
  1. **R2-1 (REQ-016, REQ-018):** `leaderboard/main.rs:696-701` and `agent.rs:366-379` split the 60 s persistence deadline across `stopped.elapsed()` before sending `AwaitLogs` plus a second clock started after the agent receives the command, dropping command serialization/transport/scheduling delay from the 60 s boundary check.

### TASK-005 Round 3 — `PASS` (`9947d11e8..f37b83b34`, repair `13396c2fc..f37b83b34`)

- **Reviewer:** Codex Astra 6.3 medium (`$wyrd-task-review`, read-only)
- **Verdict:** `PASS` — R2-1 and all 8 Round 1 findings closed; `lint:workspace:governance` and `git diff --check` clean; 291 focused tests + Clippy + fmt clean; smoke `20270101T181904Z` passed (`227.78 s`, 100% logging, 0 errors across all 10 runs, `--report` byte-for-byte parity); zero production server crate changes; Linux pilot, `dist` LTO builds, official rankings, and live `/proc/<pid>/smaps_rollup` validation deferred under approved maintainer exception.
