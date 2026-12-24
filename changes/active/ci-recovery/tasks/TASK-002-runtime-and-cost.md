---
id: TASK-002
kind: implementation
status: review
spec: SPEC-ci-recovery
spec_revision: 2
requirements: [REQ-004]
depends_on: [TASK-001]
---

# Show where CI time and runner minutes go

Start with TASK-001's first recovered run. The [PR loop](../../../../.github/workflows/lints-test.yml#L130)
writes duration only after success. The [nightly loop](../../../../.github/workflows/nightly.yml#L68)
has no lane summary. Use existing Actions records and summaries for
[elapsed time and cost](../design/notes.md#prove-coverage-and-measure-cost).
TASK-010 uses the same job attempts for case outcomes. Keep the commands,
runner capacity and job plan unchanged. Estimate 200–450 handwritten lines.

## Acceptance

1. **Explain a run (REQ-004).** On the tested SHA, compare reported
   phases with job and step records. Distinguish queue, checkout, tools,
   services, cache outcomes, compilation and linking, tests, cleanup and
   reporting. Identify unavailable measurements as unknown. When the first
   of two lanes on a worker fails, its duration and failure remain visible,
   the job fails and the later lane is identified as unreached. Preserve
   skips and retries. Check the shared behavior once at its owner.
2. **Check the arithmetic (REQ-004).** Use overlapping jobs and a retry
   from recorded or representative inputs. Elapsed time runs from creation
   to the last required finish. Runner-minutes sum occupied time across
   jobs and attempts, excluding queue time. Mark in-progress summaries
   partial. Use completed Actions records after the run to include final
   cleanup and finish times. Leave missing totals unknown.
3. **Verify the consumer (REQ-004).** Inspect the actual Actions summary
   against the run. Keep scoped PR, full PR and nightly results separate.
   Link each observation to its event, run, tested SHA, job, attempt and
   lane so TASK-010 can use the same records. Verify distinct PR, push and
   nightly wiring. TASK-009 checks the completed nightly after authorized
   activation. No extra jobs, second reporting pipeline or time threshold.

## Execution record

Candidate: working tree on `dc99bf229`. One script,
[`ci_report.py`](../../../../.github/scripts/ci_report.py), runs lanes for the
PR `ci` job, the nightly `gate` job and nightly's Postgres checks, and reports
finished or running workflow runs from their Actions records. Lane commands,
runners and jobs are unchanged. Nightly's three Postgres checks now share one
step in the same order, still stopping at the first failure.

### Local proof

1. **Explain a run.** Each lane summary carries class, event, ref, run,
   attempt, job name and id, tested SHA, PR head and Rust cache outcome, which
   are the identifiers TASK-010 joins on. Tests run the real script against a
   stand-in `mise`. A first-lane failure keeps its status and duration, returns
   the lane's exit code, never starts the second lane and lists it as
   `unreached`. Another test kills the Python wrapper locally and shows that
   it writes `started, no result recorded` before the lane finishes. That does
   not cover a lost GitHub runner, which never uploads its step summary. For
   that case only the job records remain, with the lane time unknown.
2. **Check the arithmetic.** Tests cover overlapping jobs, a partial rerun,
   queue exclusion, partial runs, missing finishes, undivided steps and run
   classes. Deliberate defects, including removed rerun deduplication, queue
   counted as occupied time and a hidden missing finish, each failed the tests.
   A job counts as zero only when its record shows it never ran: skipped, or
   cancelled with no runner, no steps and a start equal to its creation, as in
   run [40930496165](https://github.com/bohmian-ai/wyrd/actions/runs/40930496165).
   Other jobs without runner or step records keep their measured time, and a
   missing start or finish makes the run total unknown. Unfinished runs show
   their minutes as a partial subtotal.
   Real retry [40353367016](https://github.com/bohmian-ai/wyrd/actions/runs/40353367016)
   showed that GitHub relists untouched jobs under the new attempt with new ids
   and their original runner and timestamps. Summing the raw records gives
   870.7 minutes. The report counts each execution once and gives 530.5.
3. **Verify the consumer.** `mise run check:ci-selection` passed and pins the
   PR and nightly gate-lane wiring. `actionlint` 1.7.12 without shellcheck passed
   on both workflows, and `mise exec -- git diff --check` passed. Live records
   classified as full PR (51511789208), full main push (51529230749, partial
   while running), nightly (41056992194) and scoped PR
   ([40759184466](https://github.com/bohmian-ai/wyrd/actions/runs/40759184466),
   54m09s elapsed, 392.0 runner-minutes). Until lane jobs show the plan, scope
   stays unknown.

### Recovered run 51511789208

`python3 .github/scripts/ci_report.py run 51511789208`: full PR, attempt 1,
head `bff0933c74ac056ad078a9cc0c14232c3ed79fc0`, 20 jobs, result failure.
A separate sum over the raw job records matched both totals.

- Elapsed 116m25s, from 04:45:40Z to `ci complete` at 06:42:05Z. The ARM image
  job (110m38s) finished last before it. The first 5m02s passed before any job
  existed, while the superseded run 51507344942 was still stopping.
- Occupied 636.7 runner-minutes. Queue time was 1m07s summed across jobs.

| Phase | Measured, all jobs | Jobs with unknown time |
| --- | --- | --- |
| checkout | 3m17s | 0 |
| tools, including cache restore | 45m47s | 0 |
| services | 0m04s | 14 |
| compilation and linking | 36m43s | 14 |
| tests | 0m42s | 14 |
| undivided services, compilation and tests | 479m29s | 1 |
| cleanup, including cache save | 6m54s | 1 |
| reporting | 0m00s | 1 |
| other | 0m10s | 0 |
| unattributed | 62m50s | 0 |

- `ci (gate:rust:families)` has no finish for `Run lanes` and no log, so its
  lane, cleanup and reporting times are unknown. That accounts for 61m44s of
  the unattributed time. The records do not say why the worker stopped.
- Services, compilation and tests share one step in 14 jobs. Their separate
  times stay unknown because no Actions record divides them.
- Cache outcomes are absent from job records. The job logs, read by hand, show
  exact Rust cache hits on the three macOS jobs; partial restores on gateway,
  Python gate, Bifrost, storage and Ubuntu Python; and misses on checks,
  TypeScript with journeys, the three images and the Rocky bundle. Families is
  unknown. The action reports partial restores and misses alike, so lane
  summaries say `no exact hit` for both.

### Limits and pending observation

- `ci complete` reports before its own finish, so its summary is always
  `partial`. Rerun the command above after completion for final totals.
- Only `ci complete` has `actions: read`, as the [design](../../../initiatives/test-gate-runtime/design.md#what-a-passing-check-means)
  allows for listing jobs. If the listing fails, the summary says `unknown` and
  the required result is unaffected.
- Nightly has no final job, so its run totals come from the same command after
  the run. Actions no longer holds step records for the October nightly, so its
  phases are unknown.
- Pending on the PR: lane summaries and the `ci complete` report rendered in
  Actions, job ids present on hosted and RunsOn workers, and the completed run
  compared with its records.
- Pending on `main` and TASK-009: the push summary and a completed nightly.
