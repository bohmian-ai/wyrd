---
id: TASK-002
kind: implementation
status: review
spec: SPEC-ci-selection
spec_revision: 1
requirements: [REQ-003, REQ-005]
depends_on: [TASK-001]
---

# Correct downstream consumer selection and explicit test routing

[Design](../design/notes.md#resolve-consumers-before-reducing-work) · [Spec](../spec.md)

Fix under-selection in [select-ci.py](../../../../.github/scripts/select-ci.py)
and strengthen [check:ci-selection](../../../../mise.toml#L1575) before
TASK-003 switches PR diffing to `base..merge` and activates neutral record
exclusion. Retain the existing PR `base..head` diff during this slice.

Reuse the landed TASK-001 plan, `Workspace.closure()`, `Selection`,
`ci_jobs()`, `build_plan()` and [family runner](../../../../scripts/run-family-tests.sh).
Fix the two root selector bugs on `main`: (1) remove the premature
`if bifrost_only:` early return before `workspace.closure(changed)` so
`verify:bifrost` is treated as an obligation combined with uncovered downstream
consumers, and (2) gate `wyrd-cli` server packaging on `shipped` rather than
`affected` so a direct CLI dev edge adds tests without selecting images. Encode
the reviewed test-only and fixture exceptions explicitly beside the selector's
existing ownership constants; route anything unclassified or ambiguous to the
full gate.

Use the [shared delivery and proof rules](TASK-001-required-jobs.md#delivery-order-and-shared-proof).
This slice leaves a deployable revision that fixes missed downstream consumers
on `main` without narrowing diff inputs yet.

## Explicit non-goals and guardrails

- No Rust source parsing, tokenization, attribute interpretation, macro
  expansion, module traversal or automatic fixture-reader discovery.
- No nextest filter evaluator or independent implementation of Cargo, mise or
  shell semantics.
- No repository-wide source scans during detection or selector self-tests.
- No new test inventory, generated dependency index, selection framework or
  parallel plan contract.
- No obligation to narrow unlisted test inputs. Conservative full coverage is
  an accepted outcome for unresolved ownership.
- Reviewers must demonstrate a missing required consumer, incorrect route or
  failed contract. Hypothetical Rust syntax variants do not justify expanding
  the selector.
- If declared rules cannot express a required route safely, retain full
  coverage and return the ownership question to planning.
- Out of scope here: PR `base..merge` diff switch and neutral-record activation
  ([TASK-003](TASK-003-merge-diff-and-records.md)), live integrated workflow
  qualification and recovery case reconciliation (`$wyrd-change-review`),
  target-only compilation, partitioning, runner moves and test cuts.

## Acceptance

1. **REQ-003, REQ-005 — Validate selector declarations in `mise run check:ci-selection`.**
   Validate only the declarations owned by [select-ci.py](../../../../.github/scripts/select-ci.py)
   and the existing plan: package sets, declared Cargo target roots, required
   features and referenced mise lanes against locked `cargo metadata` (loaded
   once per test process), `mise.toml` and workflow consumers. Remove retired
   `wyrd-auth-check` from both `IDENTITY_PACKAGES` and `SPA_IDENTITY_PACKAGES`.
   Prove via small mutations of loaded data that a stale package, missing
   target, unavailable required feature and unresolved lane each fail the check
   naming the cause. Retain [family checks](../../../../scripts/test-family-runner.sh)
   including empty intersections and Oracle feature selection.
   - *Evidence (`ac4ee178d0` + working tree):* Removed retired `wyrd-auth-check`
     from both `IDENTITY_PACKAGES` and `SPA_IDENTITY_PACKAGES` in
     `.github/scripts/select-ci.py`, exported `DECLARED_PACKAGE_SETS`,
     `EXPLICIT_ROUTE_RULES`, `DECLARED_MISE_LANES`, `WORKFLOW_OUTPUT_KEYS`, and
     `validate_declarations()`, and wired `.github/scripts/tests/test_select_ci.py`
     into `mise.toml` `[tasks."check:ci-selection"]`. Verified via
     `mise run check:ci-selection` (50.0s normal; 51.8s simulated PR CI env):
     `test_declaration_validation_and_mutation_proofs` validates live selector
     declarations once against locked `cargo metadata`, `mise.toml`, and
     `lints-test.yml`/`nightly.yml`, and proves via in-memory mutations that
     reintroducing `wyrd-auth-check`, missing/moved Cargo targets
     (`wyrd-testing::server_registry`, `wyrd-testing::server_platform`),
     unavailable required feature (`storage-emulator`), unresolved mise lane
     (`test:board:ui`), and missing workflow consumers/outputs each fail naming
     the exact cause. `scripts/test-family-runner.sh` passed all 14 checks.
2. **REQ-003, REQ-005 — Resolve shipped consumers before shortcuts and isolate CLI dev edges.**
   Reuse `Workspace.closure()` as the single dependency authority (normal and
   build edges transitively; direct dev consumers for tests only). Compare
   `crates/wyrd/wyrd-server-outbox/src/lib.rs` against independently traced
   normal, build and direct dev consumers: observe `verify:bifrost`, uncovered
   downstream server and other consumer checks, both Debian image jobs and the
   Rocky bundle and image. Retain ordinary checks for Bifrost contracts
   (`crates/wyrd-spec/src/vala/...`) and SDK inputs. Replace stale assertions
   in [selector tests](../../../../.github/scripts/tests/test-detect-changes.sh)
   that assumed shipped Bifrost production paths stop at one job with proof of
   focused work plus every required downstream environment. Verify shipped
   server and platform-specific packaging inputs independently, and confirm a
   direct CLI dev edge adds tests without propagating or selecting images.
   - *Evidence (`ac4ee178d0` + working tree):* Removed the premature
     `if bifrost_only:` early return in `.github/scripts/select-ci.py` so
     `Workspace.closure()` runs first for every shipped input, and gated
     `wyrd-cli` server packaging on `"wyrd-cli" in shipped` (retaining
     `test:local-dev:journey` on `affected`). Verified via
     `mise run check:ci-selection` (`test_select_ci.py`,
     `test-detect-changes.sh` 105/105, `test_verify_required_jobs.py` 18/18):
     `crates/wyrd/wyrd-server-outbox/src/lib.rs` matches independent raw-metadata
     closure (19 affected, 15 shipped incl. `wyrd-server`; `wyrd-cli` dev-only)
     and selects `verify:bifrost` (without duplicating `test:bifrost:gate`),
     uncovered downstream server/SDK/family/journey/storage/docs checks, Debian
     amd64/arm64, and Rocky bundle + image. Shipped `bifrost-forge`,
     `bifrost-oracle`, `wyrd-server-bifrost`, `crates/wyrd-spec/src/vala/error.rs`,
     and Bifrost SDK inputs retain `verify:bifrost` plus uncovered consumers.
     Direct CLI dev edge (`crates/wyrd/wyrd-testing/src/lib.rs`) includes
     `wyrd-cli` in `rust_packages` and `test:local-dev:journey` without
     propagating to `wyrd-server` or selecting images; shipped `wyrd-cli`,
     `wyrd-server`, and platform Dockerfiles select their expected image jobs.
3. **REQ-003, REQ-005 — Explicit reviewed ownership for test-only and fixture exceptions.**
   Narrow only explicitly reviewed test-only inputs and known fixture consumers
   whose Cargo target and consuming environments are identified in this task.
   Encode ownership in [select-ci.py](../../../../.github/scripts/select-ci.py)
   using exact paths or reviewed, bounded path groups. Combine all declared
   consumers across changed inputs. Keep shipped inputs on `Workspace.closure()`.
   An unclassified test, fixture, helper, ambiguous ownership or unresolved
   deletion selects the full gate with all SDKs and images. A `tests/` or
   directory prefix alone never establishes test-only ownership.
   - *Evidence (`ac4ee178d0` + working tree):* Encoded the 9 reviewed test-only
     and shared-fixture routes in `EXPLICIT_ROUTE_RULES` in
     `.github/scripts/select-ci.py` with explicit `CargoTargetRef` metadata,
     moved `docker-compose.yml` to `GLOBAL`, removed bare `tests/` prefixes from
     `IDENTITY`, `STORAGE`, and `BIFROST_ONLY`, added `Workspace.owner_with_dir()`
     overlap/duplicate rejection (`AmbiguousOwnershipError`), and routed
     unlisted crate `tests/` files, unknown top-level `tests/` files, and
     deleted explicit test/fixture paths to full gate with all SDKs and images.
     Verified in `test_select_ci.py` and `test-detect-changes.sh`.
4. **REQ-003, REQ-005 — Named test-only and fixture routes.**
   Verify effective planned jobs, lanes, targets, features, filters and
   environments for each reviewed exception:
   - [pg_analytics.rs](../../../../crates/wyrd/wyrd-testing/tests/server_registry/pg_analytics.rs):
     common checks and `test:wyrd` with `wyrd-testing` (ordinary
     `server_registry` cases against repository Postgres); no SDK platform,
     Debian, Rocky bundle or Rocky image jobs. Preserve server build and
     migrations.
   - [identity_ui_e2e.rs](../../../../crates/wyrd/wyrd-testing/tests/server_platform/identity_ui_e2e.rs):
     `test:board:ui` (default account execution), `test:identity:ui` (real
     browser identity, onboarding and usage journeys plus
     `WYRD_UI_BOARD_SUITE=providers`) and `test:identity:ui:container` on
     Debian amd64, Debian arm64 and Rocky amd64 (with bundle). Verify lane
     commands and suite environment confirm both board executions — a single
     `board_ui_journey` case name cannot prove both.
   - [storage_e2e.rs](../../../../crates/wyrd/wyrd-testing/tests/server_registry/storage_e2e.rs):
     common checks and `test:storage:matrix` with `storage-emulator` covering
     local, S3, GCS and Azure emulators.
   - [startup_image_journey.rs](../../../../crates/wyrd/wyrd-testing/tests/server_transport/startup_image_journey.rs):
     common checks and `test:server:startup` on both Debian architectures and
     Rocky (with bundle).
   - `crates/wyrd/wyrd-testing/tests/bifrost/scribe/write_read.rs`: focused
     `verify:bifrost` alone when its real lane covers all required cases.
   - Moved Bifrost `server_transport` smoke modules (`pg_bifrost_bulk_load_journeys`,
     `pg_grpc_ingest_smoke`, `pg_grpc_smoke`, `pg_merge_http_protected`,
     `pg_router_smoke` and reviewed submodules): `verify:bifrost` retaining the
     [server_transport filters](../../../../mise.toml#L664-L665), including
     `console_configured_origin` where required. Leave the separate Caddy
     ingress journey outside CI per [TESTING.md](../../../../TESTING.md#L352-L359).
   - Known shared fixtures declared explicitly from their owning consumers:
     identity provider fixtures (`tests/fixtures/identity/keycloak-realm.json`,
     `keycloak-realm-2.json`, `dex-config.yaml` mounted in `docker-compose.yml`,
     plus `scripts/identity/with-identity-providers.sh`) select the union of
     `test:identity:journey`, `test:identity:ui`, `test:board:ui` and
     `test:identity:ui:container` (Debian amd64/arm64 + Rocky bundle/image);
     `docs/src/content/docs/operate/connect-github.mdx` (read by
     `crates/wyrd/wyrd-cli/tests/github_journey.rs` and
     `crates/wyrd/wyrd-server/src/config.rs`) retains `docs` plus `wyrd-cli`
     and `wyrd-server` (`test:wyrd` + common Rust checks);
     `crates/wyrd/wyrd-testing/tests/server_transport/pre_tenant_mount_operations.txt`
     (read by `crates/wyrd/wyrd-testing/tests/server_transport/pg_openapi_contract/tenant_mount.rs`)
     reaches its owning `wyrd-testing` `test:wyrd` coverage.

   Before narrowing any route, follow the [shared pre-merge proof rules](TASK-001-required-jobs.md#delivery-order-and-shared-proof):
   derive expected obligations independently, run the resulting owner commands
   with their selected filters and services (reusing equivalent real platform
   jobs only where command, candidate inputs and environment match), and
   preserve owner-level negative checks so empty required filters, wrong
   targets and missing fixtures or services fail explicitly.
   - *Evidence (`ac4ee178d0` + working tree):* Verified effective `ci_plan`
     jobs, lanes, packages, targets, features, filters, and environments for
     every named test-only and shared-fixture route in
     `test_select_ci.py::test_named_test_only_and_shared_fixture_routes` (plus
     `test_verify_required_jobs.py` round-trip for `scribe/write_read.rs`).
     `identity_ui_e2e.rs` retains `test:wyrd` (`wyrd-testing`) for its 4
     non-ignored `identity_ui_e2e::launcher_tests` unit tests alongside
     `test:board:ui`, `test:identity:ui` (with `WYRD_UI_BOARD_SUITE=providers`
     pinned in plan filters), and Debian amd64/arm64 + Rocky bundle/image
     (`test:identity:ui:container`); ran
     `mise exec -- cargo nextest run --locked -p wyrd-testing --test server_platform -E 'test(/^identity_ui_e2e::launcher_tests::/)'`
     directly (passed, exit 0). **Open pre-merge gate:** live Postgres,
     browser, storage-emulator, and built Debian/Rocky image executions of the
     full PR gate run on PR CI (editing `.github/scripts/select-ci.py` selects
     full CI coverage).
5. **REQ-003, REQ-005 — Combinations and fail-closed fallbacks.**
   Verify combinations of multiple known test inputs, a shared fixture with
   multiple consumers, a test plus shipped input (full union across
   environments) and mixed Bifrost plus other Rust (e.g. Scribe `write_read.rs`
   plus `pg_analytics.rs` → full gate). Confirm global inputs, unknown files
   (including under `tests/` and `tests/fixtures/identity/`), unresolved
   deletions, ambiguous ownership and unreadable metadata on a verified tree
   each select the full unfiltered gate with all SDKs and images.
   - *Evidence (`ac4ee178d0` + working tree):* Verified in
     `test_select_ci.py::test_combinations_and_fail_closed_fallbacks`:
     `pg_analytics.rs + storage_e2e.rs`, `connect-github.mdx + startup_image_journey.rs`,
     `storage_e2e.rs + wyrd/src/lib.rs`, and `pg_analytics.rs + wyrd-cli/src/init.rs`
     produce their exact unions; mixed `scribe/write_read.rs + pg_analytics.rs`,
     global inputs (`Cargo.lock`, `docker-compose.yml`), unknown `tests/` and
     `tests/fixtures/identity/unknown.sh` files, unlisted crate `tests/` files,
     deleted crates/submodules/explicit tests/fixtures, duplicate and nested
     package directories (`AmbiguousOwnershipError`), and unreadable metadata
     each fail closed to the full unfiltered 17-job PR gate with all SDKs and
     images.
6. **REQ-005 — Fast self-tests and accurate documentation.**
   Exercise selector routing through table-driven, in-process tests sharing
   loaded Cargo metadata so `mise run check:ci-selection` remains fast (no
   per-test repository walks), while retaining real shell/Git tests at the
   detector boundary and keeping shallow single-commit checkouts green. Update
   [What CI selects](../../../../TESTING.md#what-ci-selects) for the landed
   consumer and test-only rules.
   - *Evidence (`ac4ee178d0` + working tree):* `.github/scripts/tests/test_select_ci.py`
     loads locked `cargo metadata`, `mise.toml`, and workflow YAML once per
     process and completes in ~3.0s without repository-wide source scans;
     full `mise run check:ci-selection` (including real Git/shell detector
     boundary tests in `test-detect-changes.sh`, `test-family-runner.sh`,
     `test-rust-disk.py`, `test-verify-required-jobs.sh`, `test_ci_report.py`,
     and `test_ci_cases.py`) completed in 50.0s normal and 51.8s in simulated PR
     CI env (`GITHUB_EVENT_NAME=pull_request`, `GITHUB_SHA`, `GITHUB_RUN_ID=99999`,
     `GITHUB_RUN_ATTEMPT=1`). Updated `TESTING.md` `#what-ci-selects` for
     shipped-first consumer resolution, CLI dev-edge image isolation, explicit
     reviewed test-only/fixture routes, fail-closed fallbacks, and declaration
     validation.
