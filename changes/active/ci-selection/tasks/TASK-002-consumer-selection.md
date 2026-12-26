---
id: TASK-002
kind: implementation
status: proposed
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
3. **REQ-003, REQ-005 — Explicit reviewed ownership for test-only and fixture exceptions.**
   Narrow only explicitly reviewed test-only inputs and known fixture consumers
   whose Cargo target and consuming environments are identified in this task.
   Encode ownership in [select-ci.py](../../../../.github/scripts/select-ci.py)
   using exact paths or reviewed, bounded path groups. Combine all declared
   consumers across changed inputs. Keep shipped inputs on `Workspace.closure()`.
   An unclassified test, fixture, helper, ambiguous ownership or unresolved
   deletion selects the full gate with all SDKs and images. A `tests/` or
   directory prefix alone never establishes test-only ownership.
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
5. **REQ-003, REQ-005 — Combinations and fail-closed fallbacks.**
   Verify combinations of multiple known test inputs, a shared fixture with
   multiple consumers, a test plus shipped input (full union across
   environments) and mixed Bifrost plus other Rust (e.g. Scribe `write_read.rs`
   plus `pg_analytics.rs` → full gate). Confirm global inputs, unknown files
   (including under `tests/` and `tests/fixtures/identity/`), unresolved
   deletions, ambiguous ownership and unreadable metadata on a verified tree
   each select the full unfiltered gate with all SDKs and images.
6. **REQ-005 — Fast self-tests and accurate documentation.**
   Exercise selector routing through table-driven, in-process tests sharing
   loaded Cargo metadata so `mise run check:ci-selection` remains fast (no
   per-test repository walks), while retaining real shell/Git tests at the
   detector boundary and keeping shallow single-commit checkouts green. Update
   [What CI selects](../../../../TESTING.md#what-ci-selects) for the landed
   consumer and test-only rules.
