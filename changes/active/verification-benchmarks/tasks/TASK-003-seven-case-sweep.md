---
id: TASK-003
kind: implementation
status: complete
spec: SPEC-verification-benchmarks
spec_revision: 2
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009, REQ-010, REQ-011, REQ-012]
depends_on: [TASK-001, TASK-002]
---

# Activate the seven-case Verification sweep

Combine [001's hosted controls](TASK-001-direct-and-queued.md) with
[002's shared clocks and readers](TASK-002-gateway-l1.md). Add the two engine
cases and Mixed. The [launcher](../../../../scripts/benchmarks/l1.sh#L51-L54)
currently builds both addons for every Verification run. Make preparation
follow the selected cases. Switch the default, help, history and reports
together. The engine-only proof is independent of the hosted cases.
The combined default needs both inputs. Follow the [shared checks](README.md#evidence-shared-by-the-tasks).

## Acceptance and execution record

1. **REQ-001, 005–007 · focused engine proof.** Run the [empty Verifier](../design/notes.md#engine-speed)
   on one shared engine with c1 and c64 on 16 workers, bounded memory and
   no hosted dependencies. Check one execution per task at a time, normal
   planning through result construction, distinct identities, consumed
   inconclusive results and recording counts. Reuse the [engine](../../../../crates/vala/vala-verify/src/engine/tests.rs)
   and [empty-graph control](../../../../crates/vala/vala-verify-eval/src/graph/tests/inputs.rs#L446).
   Report executions/s, c1 elapsed and p99, c64 CPU/execution and matched
   scaling. Separate engine CPU from driver saturation and hosted units.
2. **REQ-002–004, 007, 008 · Mixed.** Verify simultaneous direct Rust at
   3,000/s and paced queued Rust on one server, up to 64 outstanding each.
   Compare with direct alone. In every direct window check invocation to
   usable result and scheduled arrival to usable result each at p99 < 2 ms,
   and outer HTTP arrival to encoded handoff at p99 < 500 µs. A delayed
   start can miss only the scheduled goal. Check admissions, settlements,
   opening and closing outstanding work,
   job and Scribe trends and reconciliation by stream. Exercise misses,
   refusals, errors and loss. Final drain cannot rescue sustained growth.
   Inconclusive trends leave the rate unproven.
3. **REQ-004, 008, 012 · reference.** Use unequal counts and durations to
   check [half the solo depth-64 rate](../design/notes.md#mixed-load-baseline)
   from summed durable work and time. Check source and rate in the record.
   A first result, missing independent variation evidence or a repeat
   below the independently established range stays provisional and outside
   comparisons and history. A slow repeat cannot widen its own tolerance
   to qualify. Confirm within the independent range on
   the unchanged build. A slower later build must face the original pace.
   Reject diagnostic and mismatched sources. Mixed alone needs a matching
   saved reference. Reusing a reference cannot promote it to confirmed.
   Without a matching reference or valid preceding solo run, report
   Mixed unmeasured.
4. **REQ-005–007, 010 · launcher.** Check build-free listing, early refusal,
   actual order and [both clocks](../design/notes.md#one-registry-two-clocks).
   Default to seven Fast cases with Queued before Mixed. Full adds 001's
   queued Agent and original direct Agent cases. Exercise explicit order,
   targeted controls, extra engine concurrency and queue depth. Preserve
   mutable isolation and deadlines. Inspect resolved features and rebuilt
   units for one optimized server and driver build, no test contamination
   and no engine dependency in the driver. Check Rust-only, either SDK and
   both, including profiling. Build each selected addon once per invocation
   and start only the runtimes each case uses.
5. **REQ-007, 008, 011, 012 · reports and history.** Reuse 002's shared
   refusal and lifecycle checks. Exercise Verification-specific records
   with a missed slot, excessive lateness, inadequate samples on just one
   stream and a failing window hidden by pooling. Distinguish INVALID,
   NOT RUN and a missed goal. Verify the [history decision](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/sweep.rs#L277-L320)
   accepts only an otherwise eligible Verification Full sweep on the
   designated Linux host with a confirmed matching reference. Refuse Mac
   Full history, Mac calibration for Linux and incompatible workloads or
   references. Verify these restrictions leave Gateway and Bifrost unchanged.
   Reuse 002's history checks with representative Verification Full records,
   including Mixed and Agent histograms. Confirm each file fits 1 MiB
   with its required evidence intact.
6. **REQ-002, 008, 012 · shared rate.** With controlled records match
   independent Full repeats per SDK and rate. From those reports bracket
   the highest confirmed pass across all three SDKs with the next tested
   failure on the same build and resources. Check intervening passes,
   missing confirmation, mismatched higher points, limiting resource and
   first missed goal. Driver saturation leaves the server ceiling unknown.
   Keep equal-load comparison strict. A [documented reading of saved reports](../design/notes.md#highest-shared-sdk-rate)
   suffices without an official rate search.
7. **REQ-009–011 · diagnostics.** Reuse 002's collector checks. Inspect
   [role-specific evidence](../design/notes.md#diagnostics-for-verification-and-gateway)
   on Verification selections and sweeps across both clocks. Verify
   symbolized CPU, per-window CPU and cost per completion, RSS, sampled
   cumulative and live bytes and objects with their capture scope. Distinguish
   engine, server, driver, selected SDKs, native modules and Python workers.
   Check Python tracemalloc and Node V8 evidence. A missing capture cannot
   establish support.
8. **REQ-001–009, 011 · macOS before merge.** Run
   `mise run benchmark:l1:verification` on the candidate. Require seven VALID
   cases and 21 windows, 30,000 scheduled calls per direct window, real
   overlap in Mixed, effective resources and placement, exact reconciliation,
   cleanup and regenerated reports. Record wall and phase times separately
   from 4 min 40 s of scheduled traffic. A measured goal miss or provisional
   first Mixed result is acceptable. Separately confirm Full selection
   and real direct and queued Agent fanout and retention with focused
   evidence. Reuse 001 where equivalent. Keep the task open until this
   [Mac proof](../design/notes.md#task-acceptance-on-macos) passes.

## Execution record

Base `1de47a4fe`, branch `vb/task-003`. Implementation and focused checks ran
on macOS arm64.

### Deferred to Linux

The maintainer limited macOS to implementation and functional checks for this
task: official benchmarks run later on Linux. Under that explicit exception:

- **Entry 8 is deferred.** No `dist` build and no `mise run
  benchmark:l1:verification` sweep was run on the Mac, so the seven-VALID-case
  sweep, its 21 windows, phase times and live Mixed overlap are unproven.
- **Live profiling is deferred.** No `samply` or `pprof` capture was taken or
  inspected for a Verification case. Entry 7 is proved by tests of selection,
  process roles and missing-capture handling only.
- **Mixed has not run live.** Its runtime is covered by tests of each part.

### What was delivered

| Entry | Result | Evidence |
|---|---|---|
| 1 | New opt-in binary `verification-engine` in `vala-verify-bench` runs the real `VerificationEngine::execute` on 16 workers over bounded in-memory hosts. The driver runs it with no server, PostgreSQL, Docker or SDK. | `windows_account_for_every_execution` (1 and 64 tasks), `late_tasks_share_the_one_interval`, `a_task_scheduled_after_the_end_starts_nothing`, `a_full_host_refuses_and_records_nothing`, `windows_read_the_engine_process_answer`, `engine_cases_run_without_postgres` |
| 2 | `mixed-verify-assert-r3000`: direct and paced queued streams on one server, with separate readings, reconciliation and goals. | `the_mixed_step_judges_both_streams`, `the_mixed_case_separates_missed_goals_from_invalid_runs`, `a_queued_stream_accounts_for_every_due_submission`, `a_queued_submission_is_timed_where_it_starts`, `an_expired_direct_slot_is_missed` |
| 3 | Saved queue reference per host, build profile, clock and workload. Two later runs fix the tolerance; the next within it confirms. Without a reference Mixed is `UNMEASURED` and not started. | `half_the_pooled_solo_rate_is_offered`, `only_an_independent_repeat_confirms_the_rate`, `one_run_counts_once`, `ineligible_and_mismatched_runs_set_no_rate` |
| 4 | Seven routine cases on the fast clock; `--soak` adds six on the full one. Each SDK and the engine are built once and only when selected. | `soak_changes_only_the_clock_of_a_selection`, `category_listing_scripts_build_nothing` (call log per selection, with `--profile`), `a_run_uses_only_its_steps_languages` |
| 5 | Verification history needs the Linux host the measured commit designates and a reference the record itself proves. Gateway and Bifrost rules are unchanged. Comparison leaves provisional Mixed out. | `verification_history_needs_the_designated_host_and_a_confirmed_reference` (publishes all 13 Full cases with wide histograms under the 1 MiB limit and renders them), `eligible_sweeps_publish_compact_records_to_history` |
| 6 | `capacity report` over several records brackets the highest rate all three SDKs share. | `a_confirmed_rate_is_bracketed_by_the_next_failure`, `a_miss_is_blamed_only_on_what_the_run_shows`, `a_pass_never_outranks_a_miss`, `unmatched_or_saturated_runs_leave_the_ceiling_unknown` |
| 7 | Profiled cases start and capture only the processes they use, the `engine` role included. | `a_run_uses_only_its_steps_languages`, `client_captures_name_their_gaps`, `a_profiled_case_profiles_the_engine_process`, `a_profiled_case_profiles_its_server_and_sdk`, `cpu_targets_keep_driver_and_server_roles_separate`, the profiled rows of the launcher call log |

### Round 1 repairs

The review of `1de47a4fe..66867b167` returned seven findings. All are fixed in
`vala-verify-bench` and `wyrd-capacity`; no production crate changed.

1. **Engine interval.** All tasks share one start and one end, and yield after
   every 64 executions. The engine process reports that interval and its own
   CPU over it. A task that started nothing makes the window INVALID
   (`idle_tasks`). The test runs 64 tasks on one worker.
2. **Queued validity.** `queued-sent` is now a validity rule, and
   `queued-lateness` holds the queued p99 to the direct stream's 5 ms.
   Lateness is read in the submission's own task, immediately before the SDK
   call. Nothing starts at or after the window's end. Tests cover a miss,
   5 ms and 5.001 ms on both streams, and a delayed task.
3. **Backlog growth.** Growth established at three standard errors misses at
   any size; the test uses 0.4% a second. `queued_outstanding` leaves out admissions that
   returned in the drain, and `queued_opening` is recorded. The summary
   divides by `queued_seconds`, the interval the completions were counted in.
4. **Profiles.** A case forwards `--profile` to its plan. An engine run is
   complete with the engine process and no server. Tests cover `cpu`, `heap`,
   `both`, bare and none for the engine and all three SDKs, and a collector
   that is not installed.
5. **History.** The designated host is read from the measured commit with
   `git show`. Each Mixed record carries its whole reference. History checks
   its key, sources and rates, and replays its runs to confirm it again. The
   test uses a real repository and changes 25 fields one at a time.
6. **Shared rate.** An arrival-only miss blames neither the SDK nor the
   server. A driver that saturated at the failing rate itself, or no server
   miss there, leaves the server's ceiling unknown.
7. **Panics and docs.** A panicking engine task is an `Err`, `set_stream`
   documents its errors, and the rustdoc of changed items was audited.

### Round 2 repairs

The review of `66867b167..41aea8374` closed findings 1, 4, 6 and 7 and returned
three. All are fixed in `wyrd-capacity`; no production crate changed.

1. **Direct deadline and precision.** Direct calls now start through the same
   `dispatch` check as queued ones, so a caller that reaches its slot at or
   after the window's end never calls, and the slot is missed. A Python or
   TypeScript call reported to have started at or after the end is missed too.
   Lateness stays in nanoseconds until judged: 5,000,000 ns passes and
   5,000,001 ns is INVALID on both streams. Tests:
   `an_expired_direct_slot_is_missed`,
   `the_mixed_case_separates_missed_goals_from_invalid_runs`.
2. **Backlog growth.** The 0.2% margin is gone. Bounds wholly above zero miss,
   bounds with nothing above zero pass, and bounds across zero leave the rate
   unproven. The review's counterexample is a test case and is unsettled.
3. **History.** Each Verification entry's record must hold the measured step
   of that entry's case alone, so a Mixed entry always proves its reference.
   The real-repository test refuses a Mixed record whose step is dropped,
   substituted, renamed or unmeasured.

Engine, Mixed and profiled cases have still not run live with these repairs;
the Linux sweep covers them.

### Functional runs on debug binaries

Two short fast-clock runs used the debug driver directly, before the
maintainer's rule against it was restated. They are diagnostic and no number
from them is a result. They led to three fixes or findings:

- `engine-verify-c1` was VALID. Both `engine-verify-c64` runs were INVALID
  only for exceeding the 150 s drain allowance. Every window was correct: no
  error, wrong, repeated or unrecorded execution. Checking over 31 million ids
  for repeats took about 35 s a window in unoptimized code. The check now
  merges presorted ids, but that did not shorten the debug run. Its time in an
  optimized build is unmeasured; confirm it in the Linux sweep.
- Engine cases started a PostgreSQL project. They no longer start PostgreSQL
  or call Docker.
- `queued-verify-assert-d64` was VALID and wrote a provisional reference.

A record test also found that the Mixed queued-rate line always read
`unavailable`; it now sums the windows.

### Decisions to confirm

- No Linux host is designated yet. Until a maintainer commits its record
  fingerprint as `benchmarks/verification-host`, no Verification sweep enters
  history.
- Any established backlog growth fails the Mixed rate, and a trend whose bounds
  span zero leaves it unproven. A healthy backlog that wavers around a level
  therefore reads `unsettled`, not `met`; only a constant or falling one is
  `met`.
- Confirming a queue reference takes at least four solo runs of one build.

### Checks

| Command | Result |
|---|---|
| `cargo nextest run --locked -p vala-verify-bench -p wyrd-capacity -E 'not test(pg_)'` | 283 passed, 9 skipped, after the Round 2 repairs |
| `cargo clippy --locked -p vala-verify-bench -p wyrd-capacity --all-targets -- -D warnings` | clean |
| `cargo check --locked -p wyrd-server -p wyrd-server-verification` | clean, without `bench`, in Round 0; those crates are unchanged since |
| `cargo tree` of `wyrd-capacity` (normal, build) | no `vala-*` crate |
| `cargo tree` of `wyrd-server --features bench` (features) | no `test-support` or `test-utils` feature |
| `scripts/checks/deps.sh`, `mise run check:workspace-hack` | pass |
| `l1.sh`: listing, invalid selector, Bifrost `--soak` | listed; both refused with exit 2 before any build |
| `cargo fmt --all --check`, `git diff --check` | clean |

The `pg_` smoke tests, including the new `l1_smoke_engine`, were compiled and
not run: they need the `dist` build.
