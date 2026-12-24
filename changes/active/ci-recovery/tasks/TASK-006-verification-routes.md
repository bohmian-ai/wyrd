---
id: TASK-006
kind: implementation
status: review
spec: SPEC-ci-recovery
spec_revision: 2
requirements: [REQ-002, REQ-003]
depends_on: [TASK-001]
---

# Reconcile PR, push and nightly verification routes

Use TASK-001's working installs to follow [actual events](../design/notes.md#reconcile-the-eight-workflows)
through [detection](../../../../.github/scripts/detect-changes.sh),
[selection](../../../../.github/scripts/select-ci.py) and the consuming jobs.
Repair only demonstrated mismatches in existing routes and lanes. Keep
broad fallbacks, runner limits and the current division of work.
Selection redesign and narrowing are out of scope. Estimate 200–500
handwritten lines.

## Acceptance

1. **Check routing (REQ-002).** Run `mise run check:ci-selection`. Use
   current workspace inputs and [lane ownership](../../../../TESTING.md#which-lane-do-i-run)
   to verify a scoped change and a global change. Follow changed paths
   through package filters to actual targets, features, services and
   commands. Compare [PR and push](../../../../.github/workflows/lints-test.yml)
   job results with their events and tested SHAs. Use prior equivalent
   push evidence or confirm the landed push on `main`. Preserve the event's
   SDK OS and Python combinations, docs and UI checks.
2. **Check images (REQ-002).** Trace the full PR's Debian amd64 and
   arm64 builds and the Rocky amd64 bundle through its artifact handoff.
   Check both startup modes and the container identity journey use each
   exact built image ID. A bundle or build alone proves neither journey.
3. **Check shared coverage (REQ-002, REQ-003).** Compare the full PR
   and [nightly](../../../../.github/workflows/nightly.yml) plans against
   the [mise gate](../../../../mise.toml#L2313). Account for each shard,
   including TypeScript and Rust journeys sharing a worker. Verify the
   nightly-only Postgres tasks remain wired and use the existing contract,
   concurrency and inventory checks for affected wiring. Leave activation
   to TASK-009.
4. **Reject missing work (REQ-003).** Trace empty selections and missing
   prerequisites to their distinct owners. Reuse evidence once per shared
   check, including [storage setup](../../../../mise.toml#L1418) across
   its emulator callers. Where proof is missing, exercise the affected
   selection with no matches or its required service unavailable. Check
   for successful returns before fixture startup. The owning lane must
   fail while intentionally unselected work stays out. Compare
   actual results with expectations even if [aggregation](../../../../.github/scripts/verify-required-jobs.sh)
   accepts a skip. Lost coverage or missing proof of this repair blocks
   merge. For an unrelated omission, link the matching base failure or
   show the same cause in base source or configuration if startup stopped
   earlier. Identify the owner and leave unreached work unverified under
   the [temporary policy](../../../initiatives/test-gate-runtime/design.md#temporary-ci-recovery-policy).
   Reuse Oracle and SQL results from TASK-003 and TASK-004 when available.
   Give TASK-008 the successful build and family results. TASK-009 checks
   integrated coverage against the recovered run records.

## Execution record

Tested the working tree on `4052bd52c` (Linux x64). Nine routing or coverage
defects were found and repaired. Product code, `release.yml`,
`publish-docs.yml`, `nightly.yml`, `ci-debug.yml` and the case catalog are
unchanged. Normal CI is still red on `main` from the unrelated failures listed in
section 4, so later lanes in several shards remain unverified.

### Repairs

| Defect on base | Repair | Regression check |
|---|---|---|
| A PR touching only `wyrd-spec` Vala files or SDK Bifrost files ran `verify:bifrost`, which has no codegen check, `wyrd-spec` tests or SDK static checks | `.github/scripts/select-ci.py:108-110,375-377,521-525`: these changes keep `verify:bifrost` and add the ordinary selection; beside unrelated Rust they still take the complete gate | seven selection cases, `test-detect-changes.sh:156-175` |
| A scoped TypeScript change ran no TypeScript format or lint check | `.github/scripts/select-ci.py:507-509` adds `ts:format:check` and `ts:lints` | the TypeScript selection and job cases |
| `lint:bifrost:file-lines` failed on any host without `WYRD_VORTEX_FORK_DIR`, so no Bifrost-only PR could pass | `mise.toml:1077-1082` uses Cargo's checkout of the pin | `test-detect-changes.sh` runs the lint with the variable empty |
| The gateway CLI journey used filtered `cargo test`, which exits 0 on no match | `mise.toml:380` uses nextest | no task reachable from `gate` or `verify:bifrost` may run `cargo test` |
| `test:bifrost:unit:rust` omitted `wyrd-client` Bifrost tests outside `query` and `sdk` | `mise.toml:621` selects all of `bifrost::` | the selection itself; 61 cases run and pass, 44 before |
| `test:wyrd` compiled `wyrd-storage`'s emulator tests through feature unification and ran them without emulators, failing 17 cases | `scripts/run-family-tests.sh:51-56` leaves them to `test:storage:matrix` and the cloud lanes | `scripts/test-family-runner.sh` runs the lane with real nextest over a fixture crate whose emulator tests fail if selected |
| `test:postgres:contract` failed since `8af68a708` because its fake Docker answered no Mailpit port | `scripts/postgres/test-contract.sh:33-35` | the contract test |
| Vitest `-t` exits 0 for a missing or skipped caller in the local-development journey | `run_typescript` requires exactly one passed test | `test_typescript_caller_must_run`, run by `test:local-dev:journey` |
| The bootstrap journey accepted a skipped Python caller, because pytest exits 0 on a skip | it calls the existing `run_python`, which requires `1 passed` | `test_python_caller_must_run`: a missing name and a skipped fixture both fail |

`lints-test.yml:64` had a comment stating the wrong event for the extra Python
version. Only the comment changed. `test-detect-changes.sh` now also pins
nightly's three Postgres tasks, which were still wired. `TESTING.md` records the
routing and storage ownership.

### 1. Check routing: verified

`WYRD_CHANGED_FILES=<list> .github/scripts/detect-changes.sh` gave:

- **Scoped**, `crates/wyrd/wyrd-storage/src/lib.rs`: `full_gate=false`, 26 consumer
  packages, seven jobs. Families run `test:wyrd test:vala test:shared` with
  `WYRD_TEST_PACKAGES`; storage runs `test:storage:matrix`. Python, TypeScript,
  Rust client, docs, identity and all images are selected; `ui` is not.
- **Global**, `mise.toml`: `full_gate=true`, reason `global input mise.toml`, and
  the seven complete-gate shards.
- **Bifrost contract**, `bifrost-query.test.ts` alone: `verify:bifrost`,
  `codegen:check` and the TypeScript lanes. With `crates/wyrd/wyrd/src/lib.rs`:
  `full_gate=true`.

A PR job checks out the merge commit, not the PR head. Every checkout log read
for a run names the same merge commit.

| Run | Event | PR head | Tested commit | Selection |
|---|---|---|---|---|
| 51511789208 | PR | `bff0933c74` | merge `2a701ec277` | full |
| 51534761878 | PR | `12ca884978` | merge `8a0c2a7ad3` | full |
| 51541741780 | PR | `07fda50b85` | merge `e66229cb64` | full |
| 51558043623 | PR | `a47babced0` | merge `ca1f17e69c` | scoped |
| 51560047633 | PR | `2de82a3c36` | merge `bf27aad353` | full |
| 51529230749 | push | none | `dc99bf229a` | full |
| 51552486990 | push | none | `fdeb11ce41` | full |
| 51560054982 | push | none | `6fbd01873d` | full |
| 51579007254 | push | none | `4052bd52c0` | scoped, still running |

In run 51579007254, `gateway` (159416414221) and `storage` (159416414227) passed.
`checks` (159416414249) and `docs` (159416414001) failed as listed in section 4.
Families, Bifrost, Python, TypeScript journeys, macOS and image jobs had not
finished.

Results match the events. A full PR and a full push both run the seven shards,
macOS Rust, TypeScript and Python 3.13, `ui` and three images, and skip the
`docs` job because `gate:checks` owns it. Only a PR adds Linux Python 3.14
(159197217443). A scoped run adds Linux Rust, TypeScript and Python 3.13
(159346308383, 159346308429, 159346308468), runs `docs`, and skips `ui`. Every SDK
platform job in the completed runs passed.

### 2. Check images: verified, no repair

All three image jobs passed in the completed runs. In the jobs below, the
development, production and container identity journeys printed the ID that the
same job built.

| Run | Image | Job | Image ID |
|---|---|---|---|
| 51511789208 | Debian amd64 | 159197170734 | `sha256:03574a45f053ad62e438af3135187e860df891721ba18cb8407a3daf6f5e78c0` |
| 51511789208 | Debian arm64 | 159197170721 | `sha256:a4c728e79575137bb243e000c6cce7d482e6eaa89c05f6fa33f3766df17d3aa6` |
| 51511789208 | Rocky amd64 | 159216279867 | `sha256:4ec1782863d926efa13ec2d8b071d925edb00ad74e9686fe211d4607aa5bfbc4` |
| 51534761878 | Debian amd64 | 159269543164 | `sha256:c52d964201783d4eecee1495e2bd05cc724aa9d208b419b5f74fa5867b800558` |
| 51534761878 | Debian arm64 | 159269543166 | `sha256:116b19eb270627b381d29b06c67d159e2b69131194084954fde927c9d8a089b5` |
| 51534761878 | Rocky amd64 | 159290320267 | `sha256:ea8a5c8a0f14468c9b88a98ef92b31edb58b03d4e424ce86eebd5f0b46fcd64b` |
| 51560054982 | Rocky amd64 | 159377979103 | `sha256:ac40a66c6d12812c5422cb84c4159ee0c45b1de48d1a1940952dba07a051f74a` |

Each Rocky job downloaded the artifact its bundle job uploaded, with equal
digests: 159197170633 (`8fbcc798…`), 159269543250 (`46eb886a…`) and 159352992405
(`8214776c…`). `lints-test.yml:337-340` and `:407-416` pass the ID to both
journeys. `scripts/server/startup-common.sh:219-226` rejects an empty, malformed
or absent ID, and `:69` checks the running container.

### 3. Check shared coverage: verified as wired, partly unreached

`select-ci.py --gate`, which nightly uses, returns the same seven jobs as a full
PR, and together they cover all eight `[tasks.gate]` dependencies. `ui`, macOS
SDK and image jobs are PR and push jobs only, by design. Nightly's `postgres` job
lists `test:postgres:contract test:postgres:concurrency test:postgres:inventory`.
Its schedule stays disabled for TASK-009.

| Shard | Latest full-gate job | Hosted result |
|---|---|---|
| `gate:checks` | 159352992561 | fails in `lints`; every later member unreached |
| `gate:rust:families` | 159352992588 | `test:wyrd` 3657 passed, 60 failed; `test:skald`, `test:vala`, `test:shared` never reached |
| `gate:rust:bifrost` | 159352992641 | 427 of 430 passed; other runs fail 1 to 4 |
| `gate:rust:gateway` | 159352992608 | passed: native 22, Vault 2, CLI 3, MCP 1 |
| `gate:storage` | 159352992851 | passed: RustFS, GCS, Azurite, end-to-end, handle CRUD |
| `gate:python` | 159352992633 | 466 passed, 7 failed, 4 errors, 2 skipped; wheel boundary, unit, TensorFlow and DataCard unreached |
| `gate:typescript` | 159352992731 | passed: 49 integration files (371 passed, 3 skipped), 16 unit files (140 passed) |
| `gate:rust:journeys` | 159352992731 | `test:identity:journey` and `test:identity:ui` passed; `test:board:ui` failed; later members unreached |
| `ui` | 159352992631 | 42 of 43 passed |
| `docs` | 159346254547 | failed; generated errors page out of date |

All seven completed full-gate runs gave the same result for the combined
TypeScript and journeys job. The three TypeScript skips are the saved-login
callers that `test:local-dev:journey` runs.

`test:rust-sdk:journey` has not started in a complete gate. It ran in scoped job
159346254723, with 279 of 280 passed. `test:local-dev:journey`, `test:examples`
and `test:kms:vault` have not started in any run read, so they are unverified.

### 4. Reject missing work: verified for the owners below

| Condition | Result |
|---|---|
| nextest selects nothing | exit 4, `no tests to run`; the same filter under `cargo test` exits 0 |
| Vitest `-t` names nothing or a skipped test | exit 0, 0 passed; `run_typescript` now fails |
| pytest names nothing, or a test that skips | exit 4, or exit 0 with `1 skipped`; `run_python` fails both |
| Docker unavailable: `storage:up`, `test:storage:matrix`, `test:identity:journey`, `test:board:ui`, `test:postgres:concurrency`, `test:sql` | each exits 1 with no test started |
| `integration_rustfs` run without RustFS | 4 of 4 fail, so the bucket setup's ignored status (`crates/wyrd/wyrd-storage/docker/docker-compose.yml:36`) cannot hide a missing service |

TASK-003 and TASK-004 supply the Oracle and SQL proof. The aggregator accepts
skips, so the comparisons in sections 1 and 3 were made by hand.

Unrelated failures on base, left to their owners under the temporary policy:

| Failure | Evidence | Owner |
|---|---|---|
| Clippy, `wyrd-testing/tests/server_verification/pg_verify_search.rs:820,1963` | 159352992561, 159346254717, 159416414249; recorded in TASK-001 | Verification tests |
| 43 to 45 `test:wyrd` failures left after the storage repair | 159269543401, 159292377254, 159327907295, 159352992588 | `wyrd-spec`, capacity, verification, gateway, platform |
| `usage::storage_reconciler_replaces_disappeared_origins_and_only_finalizes_completed_hours`, in every completed Bifrost run read | 159197170865, 159269543400, 159292377165, 159327907422, 159346254638, 159352992641, 159353025943 | Scribe usage |
| `platform_telemetry::tenant_work_reads_back_as_a_safe_platform_trace` | 159197170865, 159269543400, 159346254638, 159352992641 | Platform |
| `verification_runtime::an_execution_read_runs_the_same_postgres_statements_at_one_and_fifty_members` | 159197170865, 159292377165, 159327907422, 159346254638 | Verification |
| `distributed::pg_bifrost_selective_predicate_spans_hot_and_compacted_reads`, `shared_wal::the_wal_cap_flushes_only_keys_pinning_the_oldest_segment`, `published::struct_and_variant_share_physical_pushdown`, once each | 159197170865, 159292377165, 159352992641 | Oracle, Scribe |
| `gateway_cache_remote_preparation`, once | 159269543356, pool timeouts | Gateway |
| `exhausted_object_capacity_refuses_new_storage_and_finishes_accepted_uploads`, intermittent | 159197170874, 159251503458, 159269543364 | Tenant policy |
| `test_verifier_building_blocks.py` and `test_usage.py` | 159197170862, 159327907364, 159352992633, identical | Python SDK |
| `board_ui_journey`: `account.integration.test.ts` deep link | 159197170855, 159251503602, 159269543535, 159292377132, 159327907429, 159352992731, 159353026049 | Wyrd UI |
| `hosted_agent_tools::agent_writes_private_workspace_files` (`hosted_agent_tools.rs:773`): expected `k-list` to return `[]`, but it returned `/work/mine.md` (4 bytes), which the same step writes through `k-write` in the same turn (`:470-479`) | 159346254723 | Hosted agent tools; the test is in the Rust SDK |
| `tests/boundaries.test.ts:441` | 159352992631; recorded in TASK-001 | Wyrd UI |
| Generated `docs/src/content/docs/api/errors.md` | 159346254547, 159416414001 | Docs |
| `hosted runner lost communication` (also runs 51529230749 and 51560047633) | 159197170822, 159251503455, 159251503760, 159353025843 | CI runners; cause unknown |

### Unverified and known gaps

- Not run live after the edits, because this host has no running Docker: the gateway CLI
  journey, the full `test:wyrd` lane, `test:local-dev:journey` and
  `test:postgres:concurrency`. The gateway filter lists the same three cases CI
  ran. The storage filter, on the real case list, drops 17 emulator cases and
  keeps `local_handle_crud` and three `pg_sweeper` cases.
- `test_standalone_examples_use_saved_local_setup` always skips in CI, because
  its three example repositories are not checked out. Owner: local development.
- `hardware_perf_tests.rs:576` returns success when performance counters are
  unavailable. Owner: that test.
- A nextest union or multi-file Vitest command can still hide one missing member.
  TASK-010 owns case identity.
- The developer-only `test:cards:*` tasks still use filtered `cargo test`. They
  are outside the gate.

### For TASK-008

Normal CI has not yet replaced the recorder. `scripts/ci/diagnose-build.sh`
builds `cargo build --locked --workspace --tests` without the three SDK binding
packages. The jobs below built and ran only `test:wyrd`'s 53 test binaries:

| Job | Tested commit | Result |
|---|---|---|
| 159269543401 | merge `8a0c2a7ad3` | 3655 passed, 62 failed |
| 159292377254 | merge `e66229cb64` | 3655 passed, 62 failed |
| 159327907295 | `fdeb11ce41` | 3657 passed, 60 failed |
| 159352992588 | `6fbd01873d` | 3657 passed, 60 failed |

Still missing: one normal CI build with the recorder's workspace coverage, any
hosted run of `test:skald`, `test:vala` or `test:shared`, and a green family run.
Three family jobs (159197170822, 159251503455, 159353025843) also lost their
runner. TASK-008 should keep `ci-debug.yml` and the recorder until these close.

### Final checks

| Command | Result |
|---|---|
| `mise run check:ci-selection` | passed: 102 selection, 14 report and 7 aggregation cases, and the family runner |
| `mise run lint:bifrost:file-lines` | passed, also with an empty Cargo home |
| `mise run test:postgres:inventory`; `scripts/postgres/test-contract.sh` | passed |
| `wyrd-client --lib`, `test(/^bifrost::/)` | 61 passed |
| `test_python_caller_must_run`, `test_typescript_caller_must_run` | 4 passed |
| `ruff check` and `ty check` on `.github/scripts/select-ci.py` | passed |
| `mise run py:lints`, `py:format:check`, `py:typecheck` | passed |
| `mise exec -- git diff --check` | passed |
