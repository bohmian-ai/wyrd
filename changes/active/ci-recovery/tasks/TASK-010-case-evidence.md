---
id: TASK-010
kind: implementation
status: review
spec: SPEC-ci-recovery
spec_revision: 2
requirements: [REQ-003]
depends_on: [TASK-002]
---

# Make collected cases and outcomes visible before recovery sign-off

Use the run and job identifiers from [TASK-002](TASK-002-runtime-and-cost.md)
on the first PR that includes case reporting. Reuse earlier reports only
where they already contain the required identities.
Start with the [Python integration lane](../../../../mise.toml#L1689), where
quiet pytest output can hide a case substitution behind identical totals.
Connect native runner results to the existing [PR](../../../../.github/workflows/lints-test.yml#L130)
and [nightly](../../../../.github/workflows/nightly.yml) evidence. Fill only
missing case detail. TASK-002 owns timing and totals. Preserve selection,
failure propagation and runner limits. Estimate 150–350 handwritten lines.

## Acceptance

1. **Trace one real selection (REQ-003).** For `mise run py:test:integration`
   on a recovered PR worker, follow selected pytest identities through
   execution to the retained job evidence. A reviewer must be able to
   distinguish collected cases, passes, failures, skips and cases never
   reached, including parametrized variants. Tie results to the tested SHA,
   job, environment and attempt. A failing test still fails the lane.
2. **Check the other consumers (REQ-003).** Inspect [gate shards](../../../../mise.toml#L2320),
   SDK platform jobs and the [standalone UI job](../../../../.github/workflows/lints-test.yml#L282)
   for the same evidence by surface, package, target and case. On a full PR,
   compare the expected [Vitest cases](../../../../crates/wyrd/wyrd-server/wyrd-ui/vitest.config.ts#L10)
   with collection and outcomes from [`mise run ui:check`](../../../../mise.toml#L1823).
   Track these cases separately from the Chromium integration journeys.
   Reuse existing Rust, Python, TypeScript and browser results where
   complete. Check each distinct reporting path once, including multiple
   invocations on one worker. Preserve earlier results when a later command
   fails or retries. Verify nightly uses the same reporting where it runs
   these lanes. Leave live nightly proof to TASK-009.
3. **Demonstrate the comparison (REQ-003).** Use [lane ownership](../../../../TESTING.md#which-lane-do-i-run),
   required journeys and prior case identities independently of the
   selector. Identify the pre-repair base SHA and use its retained results
   where available. The [failed main run](https://github.com/bohmian-ai/wyrd/actions/runs/51460394497)
   provides no results for suites blocked at installation. Where prior
   records are missing, use the base revision's test sources and focused
   runner collection to resolve generated or parametrized cases. Record
   reviewed changes since that revision. Source counts cannot prove execution.
   Show with recorded or representative results that an equal-count
   substitution, a required skip and a missing environment remain visible
   under a green summary. Retain expected identities by environment,
   including the standalone UI suite, or reproducible references to them.
   Give TASK-009 that baseline, reviewed changes, report locations and a
   worked PR comparison. Mark unresolved identities unverified.
   No new selection policy, aggregate gate or duplicate suite run.

## Execution record

Candidate: working tree on `fdeb11ce4`. The lane runner from TASK-002 now records
each lane's cases through [`ci_cases.py`](../../../../.github/scripts/ci_cases.py),
which also holds the comparison. Lane selection, order, failure status and runners
are unchanged. No workflow calls the comparison.

### How a case reaches the evidence

`ci_report.py lanes` writes one JSON Lines file per lane to `.dev/ci-cases`: job
name and id, environment, run, attempt and tested SHA, then the start, the cases
collected, each outcome, and the exit code. The job uploads them as
`cases-<job-id>-<attempt>` for 90 days, also after a failure. The lane summary
gives the counts and names each case that failed, was skipped or was `unreached`.

- **pytest** loads [a plugin](../../../../.github/scripts/case_reporters/ci_pytest_cases.py)
  that records the collected node ids before the first test and each outcome after.
  JUnit XML was not used because pytest writes it only when the session ends and
  omits cases it never reached.
- **nextest** records each run natively before its first test. The lane turns that on
  through nextest's user configuration and reads the selected cases every second, so
  every invocation counts, also one whose output is redirected or hidden by an outer
  pytest journey. Outcomes come from the output and, for a run that ended, from the
  same record. Reading it needs the `zstd` command, which the runner images ship.
- **Vitest** loads [a reporter](../../../../.github/scripts/case_reporters/ci-vitest-cases.mjs)
  through one shared plugin in each package's configuration. It is added after the command line is read, so
  the Chromium harness's `--reporter=json` does not replace it. It records each
  file's cases before they run, and a file that never loaded as `<collection>`.
  `*.integration.test.ts` cases are the `browser` surface; standalone UI cases are
  `vitest` in environment `ui`. Cases that `-t` leaves out are not recorded.

No suite runs twice and no lane compiles anything more. A recording error is printed
and never changes the lane's result, and neither does an unwritable step summary.
A last line cut short is dropped; any other malformed or misordered record rejects
the report.

### 1. Trace one real selection: verified locally

Ran the real `mise run py:test:integration` lane through `ci_report.py lanes` on a
clean clone of `2ac4f085e`, with the Postgres wrapper and Python 3.12.3. To keep it
short, `PYTEST_ADDOPTS` limited it to `test_verifier_building_blocks.py` and
`test_local_development.py`. The lane exited 1, as pytest did, and the next lane was
recorded as `unreached`. Pytest printed 6 failed, 57 passed, 2 skipped and 4 errors.
The report holds the same 69 cases by name, plus the lane's one migration case.
Its ten failures are ten of the eleven that run 51534761878 printed, including the
separate `[False]` and `[True]` variants. The eleventh is in a file not selected here.
A self-test kills pytest mid-run and finds the remaining cases `unreached`.

### 2. Check the other consumers

| Consumer | Before | Now |
|---|---|---|
| Rust gate shards, `rust client`, images | nextest names in the log only | Case files. Images are separate environments |
| `test:rust-sdk:journey` | names only in its redirected log | collected cases live, outcomes from its log and record |
| Rust and TypeScript cases nested in installed-CLI pytest journeys | hidden | recorded under their own identity |
| CLI gateway journeys | `cargo test`, no package in its output | the same three ignored cases under nextest |
| Python gate, `python` jobs | quiet totals | collected cases and outcomes, by Python version |
| `ts:test:unit`, `ts:test:integration`, `docs:test`, `ui:check` | file totals | each case |
| Chromium journeys | verbose names in the log | `browser` surface, separate from `ui` |
| Nightly gate | log only | same step and upload as the PR gate |

- `mise run ui:check` through the runner recorded 43 cases, 42 passed and one
  failed, and exited 1. That equals the `ui` job of run 51534761878. The names equal
  `vitest list` at the base.
- The reporter ran under the three locked versions with each package's own
  configuration: 3.2.7 (UI, 43 cases), 4.0.16 (SDK, 15 cases; the other unit files need
  the native addon, and each read as a failed `<collection>`) and 4.1.9 (docs, 92 cases).
  UI and docs names equal the expected ones. Both packages typecheck.
- The three CLI gateway cases passed under nextest against Postgres, the same three
  that `cargo test` ran in run 51511789208.
- The `rust client` job's inline nextest command became the task `test:wyrd-client`.
- Nightly's isolated Postgres checks and the image startup scripts are shell
  assertions without case names. Their lane status is the evidence.

### 3. Expected identities and comparison

[`expected-cases.json`](../results/expected-cases.json) holds 12,777 expected
(environment, case) pairs at `2ac4f085e`. `git diff 2ac4f085e fdeb11ce4` touches no
file under `crates`, `sdks`, `docs`, `examples` or `scripts`, so runs on the merged
repairs collected the base's cases. Nothing was derived from `select-ci.py`: lanes
come from `TESTING.md` and the `gate:*` tasks. It also lists the lanes each
environment requires. The file is 991,596 bytes.

| Identities | Source |
|---|---|
| `test:wyrd`, Bifrost, gateway, storage, identity and browser journeys, images, macOS Rust | names in the logs of runs 51511789208, 51529230749, 51534761878 and 51541741780 |
| `test:skald`, `test:shared`, `test:vala`, Rust SDK journeys, examples, KMS Vault | `cargo nextest list` at the base with each lane's arguments. No recovered run reached these lanes |
| Python | the plugin under `pytest --collect-only` at the base, with each lane's markers |
| UI, docs and TypeScript | `vitest list --json` at the base |
| 34 Chromium Board cases | `BOARD_INVESTIGATION_CASES`, equal by name to the tests in `board.integration.test.ts` |
| Four Rust and TypeScript cases nested in installed-CLI journeys | their test sources and the commands in `test_local_development.py` |
| Installed-CLI Rust cases, CLI gateway journeys | exact names in `mise.toml` and `gateway_server_journey.rs` |

Reviewed changes since the base:

- **TASK-003, merged to `main` at `6fbd01873d`, not in this branch.** The base never selects the 57
  ordinary Oracle cases. They are expected, and match TASK-003's list by name. Its
  feature also enables four unit cases that its record does not mention:
  `forge::clock::tests::forge_clock_control_is_monotonic_and_tick_consistent`,
  `forge::worker::tests::completion_observer_preserves_early_completion` and
  `forge::worker::tests::completion_observer_preserves_registration_race` in
  `bifrost-forge`, and
  `oracle::analytical_supervisor::tests::distributed_metrics_settle_within_the_graph_deadline`
  in `bifrost-oracle`. They are expected too. All 61 read
  `not collected` in runs older than that merge.
- **TASK-004, not merged (PR run 51539967714).** The file keeps the four base names.
  After it lands each shows as one `not collected` and one `additional` case. Rename
  them in the file with that review.
- **TASK-001 and TASK-002, on `fdeb11ce4`.** No case changed.
- `local_development::cli_bootstrap_saved_config_connects` and the TypeScript cases
  `cli_bootstrap_saved_config`, `cli_gateway_setup` and `cli_gateway_revoked` run only
  inside the installed-CLI pytest journeys. They are expected under their own names,
  because a passing outer journey does not prove them. The two Python equivalents skip in `py:test:integration` and are recorded when the
  same journeys run them.

Still `unverified`, and listed in every comparison until an artifact confirms them:

- Python names under 3.13 and 3.14, and on macOS. Collection used 3.12.3. Totals
  match CI: 729 unit, 4 TensorFlow, 2 harness, 479 integration, 7 identity.
- TypeScript names on macOS. The total, 140, matches.
- The 34 Board cases. `test:board:ui` runs them only after the Account suite passes,
  and it failed in every retained run.
- The four nested Rust and TypeScript cases. No retained log names them.

`check:ci-selection` runs the self-tests. Green lanes with an equal-count
substitution, a required skip, a missing environment or an unreached case each
report `INCOMPLETE` and name the case. So does a required lane that is missing, was
cut off or exited nonzero, even when all its cases passed. A report without a valid
job id is rejected, also when a newer attempt would replace it. Real nextest
and Vitest runs are killed mid-suite, and the cases they never reached read
`unreached` while unselected ones are absent. Thirty deliberate defects across these
rules each failed the tests.

#### Worked comparison: run 51534761878

Full PR, attempt 1, tested SHA `8a0c2a7ad3d7bb68b61a2ee3d11963a33fbef08d`. The run
predates the artifacts, so its reports were rebuilt from the retained job logs with
the same reader.

| Environment | Expected | Passed | Failed | Not collected |
|---|---|---|---|---|
| Linux-X64 | 9543 | 4182 | 68 | 5293 |
| Linux-X64-py3.13 | 1236 | 0 | 11 | 1225 |
| Linux-X64-py3.14 | 729 | 0 | 0 | 729 |
| macOS-ARM64 | 484 | 344 | 0 | 140 |
| macOS-ARM64-py3.13 | 733 | 0 | 0 | 733 |
| ui | 43 | 0 | 0 | 43 |
| three image environments | 9 | 9 | 0 | 0 |

- No case was additional. The 4,500 Rust passes, the image cases and the 26 browser
  passes are confirmed by name.
- `not collected` mixes two causes that this run cannot separate by name. All seven
  gate jobs failed, so later lanes never ran, such as `test:skald` after
  `test:wyrd`. The comparison names the eight failed lanes with their job ids; only
  the `gate:typescript` half of the RunsOn job passed. Pytest and Vitest printed totals only, so 466 Python integration
  passes, both green Python jobs, the 140 macOS TypeScript passes and 42 UI passes
  have no identity and stay unverified. The new reporting closes that gap.
- Renaming one case in the green macOS Rust report kept 344 passes. The comparison
  then listed the old name as `not collected` and the new one as `additional`.

#### For TASK-009

```bash
gh run download <run-id> -p 'cases-*' -D <dir>
python3 .github/scripts/ci_cases.py compare \
  changes/active/ci-recovery/results/expected-cases.json <dir>
```

It exits 1 until every required lane exited 0, every expected case passed and
`unverified` is empty. It reads one run and one SHA and takes each lane's newest attempt. For nightly, name its
environments: `Linux-X64 Linux-X64-py3.13`. A scoped PR cannot satisfy it.

### Checks

- `mise run check:ci-selection`: 92 route, 7 required-job, 15 report and 15 case
  tests passed.
- `ty` and `ruff` (E, F, I, B, UP, ANN) passed on the changed Python, apart from an
  existing `zip()` without `strict=` in `ci_report.py`, which this diff leaves alone.
- `actionlint` 1.7.12 without shellcheck passed on both workflows, and
  `mise exec -- git diff --check` passed.

### Pending on the PR

- `cases-*` artifacts from hosted, macOS, RunsOn and image jobs, with job ids.
- The full `py:test:integration` lane under Python 3.13, and the first comparison
  from artifacts. Clear each `unverified` entry it confirms.
- Rust SDK journey, Board and nested installed-CLI cases in a real run.
- `mise.toml` (`check:ci-selection`) also changed on `main` with TASK-003. Keep both
  sides when rebasing.
- Nightly artifacts, left to TASK-009.
