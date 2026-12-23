---
id: TASK-002
kind: implementation
status: ready
spec: SPEC-platform-console
spec_revision: 4
requirements: [RT-4, RT-6, ADM-1, STORE-2, AC-1, AC-5, DATA-1, READ-1, READ-2, READ-3, PERF-1, PERF-2, AC-P, AC-I]
depends_on: [TASK-001]
---

# Sign in, recover access and enforce explicit grants

Use 001’s mounted API, public origin and bearer transport. Rust owns human sessions, recovery and grant decisions. Exercise HTTP and CLI directly using existing users, credentials and recorded results. The SPA consumes these operations in 003. Role editing ships in 008.

Follow the [task handoff](../acceptance.md#before-starting-a-task) and
[approved requirements](../spec.md). Use the [study assignments](../design/delivery-sequence.md#study-coverage)
and [command key](../acceptance.md#command-key). Record proof in each journey.

## Implementation path

1. **Retain the existing flows.** Use the [browser security contract](../../../../architecture/wyrd-security-posture.md#first-party-browser-sessions).
   In `auth/{browser,social,callback}.rs` preserve `/auth/browser/methods`,
   `/auth/signup` and its proof and completion operations, browser
   `workspaces/{request,verify}`, password signup/login/change, email
   request/verify and the bound provider callback. Follow into
   `wyrd-auth/src/{browser_sessions,passwords,cli_logins,social,social/contacts}.rs`
   and `wyrd-sql/src/queries/auth/local_passwords.rs`. Keep existing digests,
   database time, contact and password revisions. No new recovery table.
2. **Prove a replacement before removing key entry.** Extend
   `principal/user.rs::UserCommand` with `wyrd principal user password-reset <principal-id>`
   using the existing `TenantEndpoint` and `wyrd_client::Principals`.
   In `init.rs::disclose_admin` explain how to find the local admin ID via
   `wyrd principal list --kind user` with the saved administrator credential.
   Use `--server` or `WYRD_SERVER_URL`. Never put credentials in arguments.
   Call 001's tenant-scoped `POST /principals/users/{principal_id}/password-reset`
   in `components/principals/accounts.rs`. Reuse its authorization, one-time
   response and safe reset URL. Display the code once, separately from the
   URL. Exercise a clean `init`, lost initial password, administrator issuance
   without SMTP, reset and fresh human login. Only then remove the
   `/auth/browser/api-key` registration, key session creation and consumers,
   including `tenant-login-api-key.tsx`, route registration and fallback
   instructions. Preserve headless token exchange. Update the current host
   and fixtures before 003 replaces these pages.
3. **Select only the requested session.** Share selection across
   `auth/browser.rs` and `http/middleware/authenticate.rs::authenticate_tenant_http`.
   Resolve the path or bootstrap selector, filter cookie names before
   resolving the opaque value, then compare verified authority as in 001.
   Reject duplicate matches. Preserve the explicit access-token branch
   even on refusal. Apply 001's origin check to cookie mutations. Keep
   `GET /auth/browser/session?tenant=<key>` distinct from unfiltered
   enumeration. Keep twelve-hour absolute expiry, no-store, revocation
   and unavailable-store errors. Never merge privileges across sessions.
4. **Compile and enforce grants.** Use `auth/access.rs` in wyrd-spec,
   `wyrd-auth/src/authority.rs`, and `components/principals/access.rs`.
   Serve the shared catalog separately from the tenant product group.
   Use `?tenant=<key>` as on session metadata for cookie calls to the shared
   catalog and the verified principal for bearer calls. Return a typed list
   of resource, action, label, description, compatible scopes and custom-role
   eligibility from the same operation definitions as the compiler.
   Retain existing explicit assignments. Remove implicit execution reads
   from scope expansion and check built-ins, ceilings and direct analytical
   authorization against the same recorded parent.

**Catalog test boundary.** Run `pg_principal_roles::console_permission_catalog`
against 001's scoped access route and the shared catalog. It checks concrete
built-in operations, independent reads, uniqueness, metadata, refusal and
unchanged grants. Check scope compatibility against the live enforcement
matrix below. The separate `console_delivery_permissions` belongs to 005.

## Acceptance in delivery order

### 1. Join and recover (RT-6)

Use `auth/{callback,social,cli_login}.rs`, `components/{admin/identity,platform/recovery}.rs` and `crates/wyrd/wyrd-cli/src/{init.rs,principal/}`. Through HTTP in `pg_browser_sessions.rs` follow advertised methods, proof-bound discovery, signup, invitation acceptance and required SSO. Reject revoked, expired, replayed, wrong-user and wrong-browser proofs without enumeration or email linking.

Prove CLI-issued no-mail reset and working first administrator before removing key exchange. Assert generic mail response, single-use reset, password renewal revocation, surviving headless keys, no auto-login, recovery contact revision and prior-address notice. Test the APIs behind Account switch, key scope/lifetime and one-time display. Inspect links and logs for leaked proofs.

### 2. Select the right workspace session (RT-4)

Move cookie selection and mutation Origin checks to `auth/browser.rs`, `components/auth` and HTTP middleware. Accept exactly one matching host-only HttpOnly Secure SameSite=Lax workspace cookie under the approved local policy. Verify resolved identity, reject ambiguity and wrong audience, preserve explicit bearer precedence and keep enumeration separate. Scope platform cookies to `/platform`. Drive two live workspaces, expiration, suspension, credential changes and per-session revocation. Assert response bodies, cookie attributes and audit attribution.

X exercises real bearer scope, password, invitation and Arrow durability. Y at `pg_browser_sessions.rs:2538` exchanges a valid machine key and rejects a browser cookie for the same key. R exercises a personal key at 1808 and password sessions at 242 and 674. Keep password revision, suspension, expiry, audit attribution, ambiguous cookies and per-session logout independent of both key refusals.

Retain E’s `pg_browser_sessions.rs:674` proof of Origin and explicit bearer precedence.

Prove the first administrator can actually sign in after CLI setup and single-use reset without mail before retiring browser key exchange. Update existing sign-in callers and fixtures to use human authentication in the same change. Reject Service and personal key exchange while retaining their bearer journeys. Exercise 15-minute reset and contact proofs, the five-minute login condition, identical 202 responses, initiating browser and purpose, expiry and atomic contact revision under RT-6.

Convert the API-key login success assertion in `scripts/server/startup-common.sh` and the key-based setup in `app/lib/board.integration.test.ts` now. Both dev and production startup must establish a working human session and verify key refusal. Measure the catalog GET alone using 001’s request-scoped StatementCapture.
Drain setup and the before-grants read first, take the capture before reading
grants again and compare against the same authenticated miss. One request,
zero product SQL, zero Bifrost submissions. Keep authentication visible.
Repeat with one and fifty bindings. The grant snapshots must match.

### 3. Delegate the intended access (ADM-1, STORE-2)

Use the existing publication and GitHub generation fixtures for positive and denied controls. In `pg_github_pull_requests.rs` prove the allowed reader sees the three seeded generations while the sibling-family and table-only readers receive no unauthorized history. Check direct membership as well as the list. Repeat in 007.

Start in `crates/wyrd-spec/src/auth/access.rs::compile_binding`. C5 at line 438 evaluates exact, family and workspace scopes for all four combinations of read grants. The catalog test above calls the real catalog. Expose `GET /v1/access/permissions`. One authorized cold request, no product statements or preview fetch.

R at `pg_verification_routes.rs:2814` requests the plan and content independently for a file and a nested path. Preserve scope mismatch concealment and the no-grant refusal. R at `pg_principal_roles.rs:435,532` exercises creation with absent, refused and scoped assignments. Check role definition versus assignment, compatible contribution, empty rejection, explicit built-ins, workspace/family/version boundaries, independent audit and narrower key ceilings. Publish identifiers, labels, descriptions, compatible scopes and custom-role eligibility for current operations. Deliver the Card and execution split now. Task 005 alone replaces the Trigger and Operator catalog entries, persisted scopes and enforcement with destination and connection operations in the declaration cutover. In `pg_principal_roles.rs` and authenticated HTTP use identical populated inputs for Card-only, execution-only, both and neither. Assert direct HTTP, aggregates, links, downloads and Bifrost SQL agree. Revoke while active, reconcile affected results and verify no expansion on upgrade.

## Completion

The same authorized subject succeeds where a denied subject cannot enumerate or read evidence. First login, recovery and revocation work without browser keys. Supply the live session operations and permission catalog to 003. Preserve historical access under explicit grants only.

## Verification evidence (Worker 1 — Backend & CLI)

- **Contract & permission catalog (`ADM-1`, `STORE-2`)**
  - `crates/wyrd-spec/src/auth/access.rs`: removed implicit `executions:read` inheritance from `compile_binding`, added `PermissionScopeKind`, `PermissionCatalog`, `PermissionCatalogEntry`, `compatible_scopes`, and `permission_catalog()` (preserving `operators:*` and `triggers:write` for TASK-005).
  - `crates/wyrd-spec/src/auth/permission.rs`: `Permission::validate` delegates to `compatible_scopes` so catalog and validator share one source of truth (preserving exact `scope`/`action`/`resource` error fields).
  - `crates/wyrd/wyrd-server/src/components/principals/access.rs` + `http/router.rs`: served `GET /v1/access/permissions` outside `/v1/tenants/{tenantKey}`, supporting `?tenant=<key>` for cookie calls and verified principal for bearer calls, `Cache-Control: no-store`, 0 product SQL, 0 Bifrost submissions.
  - `crates/vala/vala-bifrost-redux/src/oracle/{mod,planner,profile}.rs`: added shared `is_parent_scoped_table` covering both `bifrost.verification.*` and `bifrost.github.pull_request_reviews` so Oracle's plan cache (`VerificationRowScope::for_query`) and `record_sources` never cache an unrestricted `viewer` plan under `NotApplicable` for `table_only` or sibling-family readers.
- **Offline CLI recovery & browser API-key retirement (`RT-6`)**
  - `crates/shared/wyrd-client/src/principals/handle.rs`: added `Principals::password_reset`.
  - `crates/wyrd/wyrd-cli/src/principal/user.rs`: added `wyrd principal user password-reset <principal-id>` printing `reset_code` once, separately from safe `reset_url` (no credentials in argv).
  - `crates/wyrd/wyrd-cli/src/init.rs`: updated `disclose_admin` non-terminal notice to direct recovery via `wyrd principal list --kind user` + `wyrd principal user password-reset <principal-id>` instead of browser API-key sign-in.
  - Removed `/auth/browser/api-key` route, `auth::browser::api_key` handler, `BrowserApiKeyRequest`, and `BrowserSessions::recover`/`recover_in` while preserving headless `/auth/token` exchange. Updated `openapi.rs`, `pre_tenant_mount_operations.txt`, `pg_openapi_contract.rs`, `pg_router_smoke.rs`, `company_sso.rs`, `wyrd-testing/src/github.rs` (`GithubBrowser::sign_in_password`), and `identity_ui_e2e.rs` (`WYRD_UI_USAGE`).
- **Strict per-workspace browser cookie selection (`RT-4`)**
  - `crates/wyrd/wyrd-server/src/auth/browser.rs` + `http/middleware/authenticate.rs`: shared `select_session_cookie` filters cookie names by path selector (or `?tenant=<key>` on `/v1/access/permissions`) before resolving any opaque value, ignores unrelated workspace cookies, rejects duplicates for the requested workspace (`400 browser_session_ambiguous`), and keeps unfiltered `GET /auth/browser/session` enumeration separate.
- **Executed checks (all passing)**
  - `wyrd-spec`: `auth::access::tests::console_independent_reads`, `auth::access::tests::compile_applies_operations_at_the_binding_scope`, and all `auth::permission::tests::*` — **30/30 passed** (rerun after `matches!` cleanup below).
  - `wyrd-server --test integration` (with Postgres):
    - `pg_browser_sessions::console_service_key_is_headless_only` — PASS
    - `pg_browser_sessions::browser_session_requests_enforce_origin_and_bearer_precedence` — PASS
    - `pg_browser_sessions::browser_session_authority_is_tenant_bound_and_revocable` — PASS
    - `pg_browser_sessions::local_signup_login_and_password_lifecycle` — PASS
    - `pg_browser_sessions::user_keys_preserve_owner_scope_and_credential_lifecycle` — PASS
    - `pg_browser_sessions::scoped_invitations_enroll_exactly_their_assignments` — PASS
    - `pg_browser_sessions::browser_session_cookie_selection_on_shared_catalog_and_two_workspaces` — PASS
    - `pg_openapi_contract::the_served_inventory_is_the_pre_mount_inventory_under_the_tenant_mount` — PASS
    - `pg_openapi_contract::tenant_login_operations_publish_their_contract` — PASS
    - `pg_openapi_contract::console_live_route_inventory` — PASS
    - `pg_principal_roles::console_permission_catalog` (with `StatementCapture` at 1 and 50 bindings: 0 product SQL, 0 Bifrost submissions, `no-store`, unchanged grant snapshots) — PASS
    - `pg_principal_roles::console_card_execution_split_and_revocation` (Card-only, exec-only, both, neither across HTTP Card inventory & Bifrost SQL + immediate revocation) — PASS
    - `pg_principal_roles::exact_card_grants_must_name_a_registered_version_of_their_family` — PASS
    - `pg_principal_roles::provisioning_a_services_roles_requires_tenant_administration` — PASS
    - `pg_verification_routes::local_publication_downloads_redeem_under_verifier_read` (`sibling` -> `404`, `other card`/`definition`/`neither` -> `403 WYRD_PERMISSION_403_DENIED_RBAC`, allowed -> exact bytes) — PASS
    - `pg_verification_routes::local_publication_downloads_follow_the_tenant_route` — PASS
    - `pg_github_pull_requests::retained_reads_resolve_current_and_history_membership` (allowed -> 3 generations, `elsewhere_cards` -> `403`, `executions:read` sibling -> `[]`/`0`/`404`, `table_only` -> `[]`/`0`) — PASS
    - `platform_admin_e2e::company_sso::a_company_administrator_enables_and_disables_required_sso` — PASS
  - `wyrd-cli --test cli`: `principal_journey::password_reset_recovers_local_admin_without_smtp` — **1/1 passed** (`4.930s`).
  - `mise run fmt:check && cargo clippy --locked -p wyrd-spec -p wyrd-auth -p wyrd-cli -p wyrd-server -p vala-bifrost-redux -p wyrd-client -p wyrd-testing --all-targets -- -D warnings && git diff --check` — **PASS**.
- **Astra 6.3 review remediation (all 9 P1 findings fixed)**
  1. **Persisted `ApiKey` browser sessions refused (`wyrd-auth/src/browser_sessions.rs`)**: `authorize()` rejects `BrowserSessionAuthority::ApiKey(_)` with `session_invalid()`. Verified by `pg_browser_sessions::persisted_api_key_browser_session_is_rejected` (refuses metadata and catalog reads with `401`, while headless `/auth/token` exchange continues to succeed).
  2. **Duplicate cookies on logout & CLI login (`auth/browser.rs`, `auth/cli_login.rs`)**: both `logout()` and `signed_in()` use shared `select_session_cookie` before performing side effects, refusing duplicate cookies with `400 browser_session_ambiguous` (leaving neither session revoked on logout), and `cli_login::signed_in()` propagates `503 WYRD_AUTH_503_VERIFY_UNAVAILABLE`. Verified in `browser_session_cookie_selection_on_shared_catalog_and_two_workspaces` and `cli_login_propagates_unavailable_browser_session_store`.
  3. **Shared catalog `GET /v1/access/permissions` cookie vs bearer selection (`http/middleware/authenticate.rs`, `components/principals/access.rs`)**: cookie calls require one explicit `?tenant=<key>` selector (`400 tenant_required` when absent, `400 tenant_ambiguous` when duplicated, `404 tenant_mismatch` when mismatched); bearer calls ignore `?tenant=` and preserve bearer precedence even on refusal (`400 WYRD_AUTH_400_BAD_TOKEN_FORMAT` over valid cookies). Verified in `browser_session_cookie_selection_on_shared_catalog_and_two_workspaces`.
  4. **Single-source-of-truth scope compatibility & custom-role eligibility (`wyrd-spec/src/auth/{access,permission,mod}.rs`, `components/principals/access.rs`)**: consolidated `TENANT_OPERATION_CATALOG` with `compatible_scopes`, `validate_operation_scope`, and `is_custom_role_operation`; `Permission::validate()` delegates to `validate_operation_scope`; `put_access_role` rejects uncatalogued/non-custom-role-eligible ops with `400 WYRD_SPEC_400_VALIDATION`. Verified by `wyrd-spec` (`31/31` passing, including `catalog_matches_compile_binding_and_custom_role_eligibility`) and `pg_principal_roles::custom_role_rejects_uncatalogued_and_ineligible_operations`.
  5. **Removed `GithubBrowser::sign_in` & migrated all callers (`wyrd-testing/src/{github.rs,server.rs,bin/dev_github.rs}`, `pg_github_connection.rs`, `github_journey.rs`, `wyrd-mcp/tests/bifrost/mcp/github.rs`, `sdks/wyrd-sdk-rust/tests/integration/{github_connection,deferred_evidence,repository_declaration,experiment_tracking,support/mod}.rs`, `sdks/wyrd-sdk-python/src/testing.rs`, `sdks/wyrd-sdk-ts/native-testing/src/github.rs`)**: zero live `GithubBrowser::sign_in(` or `/auth/browser/api-key` callers remain. Added `WyrdTestServer::bootstrap_password_user_in_tenant` and `bootstrap_password_user_key_in_tenant`. Verified `pg_github_connection::installation_tokens_follow_repository_access` plus Python & TypeScript SDK integration suites.
  6. **Catalog `StatementCapture` budget evidence (`pg_principal_roles::console_permission_catalog`)**: captures full HTTP request (`catalog.request` span including auth) plus `list_access_permissions` handler span at **1 and 50 bindings ON THE MEASURED SUBJECT**, for both bearer and selected-cookie (`?tenant=<key>`) requests against the authenticated miss baseline (0 handler SQL, <= miss baseline SQL, 0 Bifrost submissions, unchanged grant snapshots), plus cold restart route resolution (at most one `platform.tenants` lookup, 0 product SQL, 0 Bifrost submissions, 0 handler SQL on warm follow-up).
  7. **Complete four-grant evidence isolation matrix (`pg_principal_roles::console_card_execution_split_and_revocation`)**: seeds a Service Card, recorded verification execution, and publication; verifies all four grant combinations (`cards_only`, `exec_only`, `both`, `neither`) across HTTP Card inventory, direct execution read, publication list (`items`), download plan & bytes, and real SDK-decoded Bifrost SQL identities and row counts (`wyrd_client::Bifrost::query_only`); revokes `executions:read` while active; restarts via `restart_bound` and verifies zero privilege expansion on cold reload.
  8. **Real clean `wyrd init` recovery journey (`wyrd-cli/src/init.rs`, `wyrd-cli/tests/{pg_tests,principal_journey}.rs`)**: updated `init.rs` recovery notice to reference `--server` / `WYRD_SERVER_URL`, `wyrd principal list --kind user`, `wyrd principal user password-reset <principal-id>`, and the returned reset URL. Rewrote `principal_journey::password_reset_recovers_local_admin_without_smtp` to run actual clean `wyrd init --tenant local --non-interactive` on a pty, lose the initial password, read the saved admin key via `GlobalConfig::local_api_key`, discover the `admin` user id, refuse non-admin issuance, issue and redeem the one-time code without SMTP (no auto-login, separate safe reset URL, replay refused), confirm old password session AND CLI refresh token revocation while the headless admin key survives, and complete a fresh human login.
- **Remediation verification (all passing)**
  - `wyrd-spec`: `auth::access::tests::*` | `auth::permission::tests::*` — **31/31 passed** (`0.054s`, rerun after `matches!` clippy fix).
  - `wyrd-server --test integration` (with Postgres):
    - All 18 previously passing TASK-002 tests + `persisted_api_key_browser_session_is_rejected`, `cli_login_propagates_unavailable_browser_session_store`, `custom_role_rejects_uncatalogued_and_ineligible_operations`, `pg_github_connection::installation_tokens_follow_repository_access`, all `platform_admin_e2e::contacts::*` and `platform_admin_e2e::resets::*` — **PASS** (full batch: 26/31 initial -> 5 fixed -> 2/5 passed, 3 fixed -> 1/3 passed, 2 fixed -> 1/2 passed, final 1/1 `console_permission_catalog` PASS).
  - `WYRD_PUBLIC_URL=https://console.example.test:8443` `wyrd-server --test integration` `pg_router_smoke::console_configured_origin` — **1/1 passed** (`2.371s`).
  - `wyrd-cli --test cli` `principal_journey::password_reset_recovers_local_admin_without_smtp` (real clean `wyrd init`) — **1/1 passed** (`10.878s`).
  - `mise run fmt:check && mise run codegen:check && mise run check:deps && mise run check:tenant-isolation && mise run docs:check && mise run lints && git diff --check` — **PASS** (0 errors, 0 warnings across `--workspace --all-features --all-targets -- -D warnings` and `wyrd-server --bin wyrd-server`; final test-only clippy fixes were `Box::pin(permission_catalog())` in `pg_principal_roles.rs` and replacing `vec![...]` with `[...]` in `pg_browser_sessions.rs`).
  - **Python SDK testing harness & callers (`sdks/wyrd-sdk-python`)**: exposed `bootstrap_password_user_key` and `bootstrap_password_user_key_in_tenant` on `WyrdTestServer`, updated `python/wyrd/testing/__init__.pyi` (`sign_in_password` + new helpers), and migrated `test_github_connection.py`, `test_deferred_evidence.py`, and `test_repository_declaration.py`. Rebuilt via `mise run py:setup` (PASS), `mise run py:format:check` (216 files PASS), `mise run py:lints` (`ruff check` + `check_stubs.py` PASS), `mise run py:typecheck` (`ty check` PASS), and `pytest -q tests/integration/test_github_connection.py` under managed Postgres (**3/3 passed in 9.21s**).
  - **TypeScript SDK testing harness & callers (`sdks/wyrd-sdk-ts`)**: exposed `bootstrapPasswordUserKey` and `bootstrapPasswordUserKeyInTenant` on `NativeWyrdTestServer`, rebuilt `@wyrd/testing` via `mise run ts:build:testing` (PASS, regenerating `testing/native.d.cts`), and migrated `github-connection.test.ts`, `deferred-evidence.test.ts`, and `repository-declaration.test.ts`. Verified `mise run ts:format:check` (90 files PASS), `mise run ts:lints` (90 files PASS), `tsc --noEmit` in `sdks/wyrd-sdk-ts/wyrd` (PASS), and `vitest run tests/integration/github-connection.test.ts` under managed Postgres (**2/2 passed in 4.79s**); removed `target/aarch64-apple-darwin` afterward (`46Gi` free).
  - **Follow-up review fixes (Astra 5 P1s + `board_ui_journey` Origin fix)**:
    1. **CLI `WYRD_PUBLIC_URL` (`crates/wyrd/wyrd-cli/src/init.rs`, `tests/principal_journey.rs`)**: `wyrd init` now passes `WYRD_PUBLIC_URL=http://{ui}` to the spawned `wyrd-server` (matching the UI child's `ORIGIN`); `password_reset_recovers_local_admin_without_smtp` uses `format!("http://{}", local.ui)` and asserts exact `reset_url == format!("{ui_origin}/t/{tenant}/reset")`. Verified: `password_reset_recovers_local_admin_without_smtp` (**PASS**, `19.719s`) and `pg_tests::init_first_use_discloses_admin_password_once` (**PASS**, `25.501s`).
    2. **Bearer precedence on `GET /v1/access/permissions` (`components/principals/access.rs`, `pg_browser_sessions.rs`)**: query parsing/validation now runs only when `browser.is_some()`. Valid bearers succeed on `?tenant=a&tenant=b` and `?tenant=INVALID%21` alongside cookies. Verified: `browser_session_cookie_selection_on_shared_catalog_and_two_workspaces` (**PASS**, `4.049s`).
    3. **Catalog SQL budget auth-only baseline (`pg_principal_roles::console_permission_catalog`)**: switched baseline to `/v1/tenants/{tenant}/principals/not-a-uuid/access` (rejected in path extraction before `authorize`, zero product/handler SQL) and asserted exact statement sequence equality (`==`) for both bearer and cookie at 1 and 50 bindings on the measured subject. Verified: **PASS** (`5.204s`).
    4. **Already-issued download URL refusal (`pg_principal_roles::console_card_execution_split_and_revocation`)**: captures the authorized download URL before revocation and asserts `403` (no bytes leaked) for `cards_only`, `neither`, revoked `both`, and cold-reloaded `cards_cookie` / `both_cookie`. Verified: **PASS** (`8.992s`).
    5. **Parameterized SSO setup (`identity_ui_e2e.rs`)**: `activate_connection` now takes `slug: &str` and uses `/v1/tenants/{slug}/identity/oidc/...` (callers pass `"test-tenant-1"`, `"acme"`, and `slug`).
    6. **`GithubBrowser::sign_in_password_with_origin` (`wyrd-testing/src/github.rs`, `pg_github_pull_requests.rs`)**: added `sign_in_password_with_origin` and passed `&server.public_origin()` from `pg_github_pull_requests::install`, fixing the `403 Forbidden` startup failure in `board_ui_journey` and verified in `retained_reads_resolve_current_and_history_membership` (**PASS**, `8.471s`). In live Chromium UI runs under managed Postgres: `identity_ui_e2e::usage_ui_journey` **PASS (3/3)**; `identity_ui_e2e::board_ui_journey` **30/30 existing tests passed** (the 3 failures out of 33 are the pre-authored future-task acceptance tests from `acceptance.md`: `Workspace shell keeps` [TASK-003], `Rust deep link` [TASK-003/004], and `Verify loads the seeded first page through three tenant searches` [TASK-007]).
    - `mise run fmt:check && cargo clippy --locked -p wyrd-cli -p wyrd-server -p wyrd-testing --all-targets -- -D warnings && git diff --check` — **PASS** (0 errors, 0 warnings).
  - **Formal review remediation (`task-002-01` — Rust backend, measurements & execution evidence)**:
    - Predecessor SHA: `17b3878242e137cf5628823d9818f59cf2b90eb0`.
    - **`FIND-002-2` (`pg_experiment_ui_e2e.rs`, `experiment.integration.test.ts`, `production-host.integration.test.ts`)**: configured `.with_public_url_for_test(&origin)` on `WyrdTestServerBuilder` before `.start_bound()` in `pg_experiment_ui_e2e.rs`; pre-allocated `bffPort` and set `WYRD_PUBLIC_URL=http://127.0.0.1:${bffPort}` before `serverTest()` starts `WyrdTestServer` in `production-host.integration.test.ts`; fixed zero-grant human-user setup (`assignments: []`) in both `production-host.integration.test.ts` and `experiment.integration.test.ts`. Verified: `pg_experiment_ui_e2e::experiment_ui_journey` **PASS (1/1, 4/4 Chromium scenarios in `43.78s`, total `76.10s`)**; `WYRD_UI_INTEGRATION=1 vitest run app/lib/server/production-host.integration.test.ts` **PASS (1/1 in `10.99s`)**.
    - **`FIND-002-1` (`scripts/server/startup-common.sh`, `scripts/server/test-startup-prod.sh`)**: `start_app()` now allocates a free ephemeral loopback port via Python before `docker run`, sets `http="http://127.0.0.1:$http_port"`, publishes `-p "127.0.0.1:${http_port}:8080"`, and passes `-e "WYRD_PUBLIC_URL=$http"` unless `serving_env` already specifies `WYRD_PUBLIC_URL=`. `test-startup-prod.sh` now exercises `ui_sign_in "$api_key"` under the production profile as well (`passed` count `4`). Verified `bash -n scripts/server/startup-common.sh scripts/server/test-startup-dev.sh scripts/server/test-startup-prod.sh scripts/server/test-startup-identity.sh` — **exit 0**. *Host limitation (`Darwin arm64`):* `mise run test:server:startup:dev` and `mise run test:server:startup:prod` invoke `scripts/build.sh:71-82`, which exits on non-Linux (`mise.toml:1802`); both lanes require execution on a Linux CI/host environment.
    - **`FIND-002-3` (`wyrd-ui/app/server/cookies.ts`, `app/lib/server/auth/browser-sessions.ts`, `browser-sessions.test.ts`, `production-host.integration.test.ts`)**: replaced single-value `Map<string, string>` storage in `newJar()` with ordered `Array<{ name: string; value: string }>` preserving duplicate incoming cookie pairs; `BrowserSessions.{read,logout,changePassword}` forward every matching workspace cookie via `selectedCookie()` while excluding unrelated workspace cookies and preserving `400 browser_session_ambiguous` without clearing cookies. Verified: `pnpm test` **49/49 files, 307/307 tests passed** (includes new duplicate-cookie unit test); real built `production-host.integration.test.ts` **1/1 passed (`10.99s`)** covering ambiguous protected access (`400`, no protected content), ambiguous logout (`400`, both sessions stay live), ambiguous password change (`400`, password unchanged), independent usability of both original sessions, unrelated workspace cookie coexistence, and ordinary single-session logout.
    - **`FIND-002-4` (`pg_principal_roles::permission_catalog`)**: added positive SQL probe (`GET /v1/tenants/{tenant}/principals/{id}/access` -> non-empty SQL) and positive Gate/Oracle submission probe (`POST /v1/tenants/{tenant}/query` on `bifrost.verification.results` -> `1` Gate submission) under the same `catalog.request` span before draining and measuring bearer/cookie catalog GETs at both `1` and `50` bindings on the measured subject. Verified: `console_permission_catalog` **PASS (`11.959s`)** with `0` handler SQL, exact auth-only baseline sequence equality, `0` Bifrost submissions, `no-store`, and unchanged grant snapshots.
    - **`FIND-002-5` (`pg_github_pull_requests::retained_review_warm_query_and_delayed_recording` + `console_transport_controls`)**: made `TransportListener` and `authentication_cost` `pub(crate)` in `pg_principal_roles.rs` and reused them on `bifrost.github.pull_request_reviews`. Verified positive cold `oracle_read_table_cut` lookup (`submitted=1`, 2 populated member rows), sibling-family / table-only (`[]`) and Card-only (`403 WYRD_PERMISSION_403_DENIED_RBAC`) denied controls, connected warm query matching auth-only baseline (`0` extra catalog statements, `submitted=1`), and delayed recording via `stall_next_bifrost_write_into("bifrost.verification.execution_inputs")` returning the exact populated result (`0` extra SQL, `submitted=1`) before `held.release()`. Verified: `retained_review_warm_query_and_delayed_recording` **PASS (`5.988s`)**, `console_transport_controls` **PASS (`5.256s`)**.
    - **`FIND-002-6` (execution evidence, Sections 6.B, 6.C, 6.D, 6.E, 6.F)**:
      - **Section 6.B (`wyrd-server --test integration --run-ignored=all`, managed Postgres, `bash -c`)**: **12/12 passed** (`11/12` in first batch + `retained_review_warm_query_and_delayed_recording` `1/1`):
        - `pg_browser_sessions::console_service_key_is_headless_only` (`5.272s`)
        - `pg_browser_sessions::persisted_api_key_browser_session_is_rejected` (`5.274s`)
        - `pg_browser_sessions::cli_login_propagates_unavailable_browser_session_store` (`6.027s`)
        - `pg_browser_sessions::browser_session_requests_enforce_origin_and_bearer_precedence` (`10.371s`)
        - `pg_browser_sessions::browser_session_cookie_selection_on_shared_catalog_and_two_workspaces` (`12.348s`, nextest `LEAK` flagged on process handle cleanup after passing)
        - `pg_browser_sessions::browser_session_authority_is_tenant_bound_and_revocable` (`13.239s`)
        - `pg_principal_roles::console_transport_controls` (`5.256s`)
        - `pg_browser_sessions::local_signup_is_tenant_bound_and_rate_limited` (`16.338s`)
        - `pg_github_pull_requests::retained_reads_resolve_current_and_history_membership` (`16.618s`)
        - `pg_principal_roles::console_permission_catalog` (`11.959s`)
        - `pg_principal_roles::console_card_execution_split_and_revocation` (`14.836s`)
        - `pg_github_pull_requests::retained_review_warm_query_and_delayed_recording` (`5.988s`)
      - **Section 6.C (`wyrd-ai --test integration --run-ignored=all`, managed Postgres, `bash -c`)**: `github_connection::pg_tests::connections_associate_only_after_github_confirms_them` — **1/1 passed (`2.894s`)**.
      - **Section 6.D (`production-host.integration.test.ts`, managed Postgres + built `wyrd-ui`)**: **1/1 passed (`10.99s`)**.
      - **Section 6.E (`pg_experiment_ui_e2e::experiment_ui_journey`, managed Postgres + built `wyrd-ui`)**: **1/1 passed (`76.10s`, 4/4 Chromium scenarios in `43.78s`)**.
      - **Section 6.F (real Keycloak + Dex + Mailpit + 2 BFF replicas + 2 Wyrd replicas, built `wyrd-ui`)**:
        - `identity_ui_e2e::production_ui_bff_journey` — **PASS**
        - `identity_ui_e2e::usage_ui_journey` — **PASS (`14.09s`, 3/3 scenarios)**
        - `identity_ui_e2e::onboarding_ui_journey` — **PASS (`25.67s`, 12/12 Chromium scenarios in `20.73s`)** after updating `onboarding.integration.test.ts:510-514` so `enableGoogle()` asserts `callback.origin === journey.origin` and delivers `${callback.pathname}${callback.search}` to `journey.server` (matching `identity_ui_e2e.rs:447-452`).
      - **Section 6.H gates**: `mise run ui:check`, `mise run fmt:check`, `cargo clippy --locked -p wyrd-server -p wyrd-ai --all-targets -- -D warnings`, and `git diff --check` — **PASS** (0 errors, 0 warnings). Carried-forward evidence: `wyrd-spec` (31/31), `wyrd-cli` (`password_reset_recovers_local_admin_without_smtp`, `init_first_use_discloses_admin_password_once`), `wyrd-sdk-python` (`test_github_connection.py` 3/3), `wyrd-sdk-ts` (`github-connection.test.ts` 2/2), `codegen:check`, `check:deps`, `check:tenant-isolation`, `docs:check`, and workspace `mise run lints` remain valid because no production Rust crate, spec, CLI, SDK, or doc file changed in this remediation pass.
  - **Formal review remediation (`task-002-02` / `TASK-002-R2` — session-survival direct assertions, exact retained-review membership, and full workspace lints)**:
    - **Tested source revision:** `9618fc5c52efa3a4d562ca3ad5df49553838f012` (all three `TASK-002-R2` executions below ran against the exact working tree committed as `9618fc5c52efa3a4d562ca3ad5df49553838f012`, with immutable source tree hashes `crates/`=`cb99d456910d2d5eac80a93d0d8b1334fc99b5ee`, `scripts/`=`3d1fd6f30ee4e53d4b5531f6e2b42c94cc8b5c93`, `sdks/`=`842a2d08561844a33848a018c8a28eac03b735bd`, `docs/`=`01c967409e29c8e4c26fbcf907fe4c69b925c31d`; zero production or test files changed after those runs, including in the `TASK-002-R3` provenance commit).
    - Predecessor reviewed candidate: `92d9acaf031e2db2a39e36ebe942f07ae7740c1d` (review commit `89e776f0b`); original base `ea2c9e59e543215bdd439eefbac02ab0ec836495`. Host: `Darwin arm64`.
    - **`FIND-002-3` (`wyrd-ui/app/lib/server/production-host.integration.test.ts`)**: added `expectProtectedDetail(cookie)` sending `GET ${detailUrl}` with `redirect: 'manual'`, asserting `status === 200`, `location === null`, body contains `modelCard.name`, and body omits `name="intent" value="password"` across all four positive reads (first original session `cookieA`, second original session `cookieA2`, selected session alongside unrelated workspace cookie `${cookieB}; ${cookieA}`, and surviving `cookieA2` after ordinary logout of `cookieA`), plus asserted `location === /t/${tenantA}/login` on revoked `cookieA`.
      - Command: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -c 'set -e; mise run db:migrate:all:inner; WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run app/lib/server/production-host.integration.test.ts'` — **1/1 file, 1/1 test passed (`12.05s`)**.
    - **`FIND-002-5` (`crates/wyrd/wyrd-server/tests/integration/pg_github_pull_requests.rs::retained_review_warm_query_and_delayed_recording`)**: constructed independent `expected_rows: Vec<(String, String)>` from `sorted(accepted(&first))` mapped to `(first_generation, execution_id)` (2 rows), decoded every `(generation, execution_id)` row across all Arrow batches from the full SDK stream, asserted exact ordered equality `assert_eq!(observed, expected_rows)` on cold, warm-loop, warm, and stalled-recording (delayed) executions, and asserted exact full-sequence SQL equality `assert_eq!(warm_sql, authentication)` and `assert_eq!(during_sql, authentication)` with `submitted == 1` before `held.release()`. Preserved cold `oracle_read_table_cut`, `table_only` (`[]`), `sibling` (`[]`), and `cards_only` (`403 WYRD_PERMISSION_403_DENIED_RBAC`) controls.
      - Command: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -c 'set -e; mise run db:migrate:all:inner; cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all -E "test(=pg_github_pull_requests::retained_review_warm_query_and_delayed_recording) | test(=pg_principal_roles::console_transport_controls)"'` — **2/2 passed (`6.021s`, 697 skipped)**: `console_transport_controls` (`2.121s`), `retained_review_warm_query_and_delayed_recording` (`6.016s`).
    - **`FIND-002-6` (mandatory full workspace gates on final remediation source)**:
      - Command: `mise run fmt:check && mise run lints && mise run ui:check && mise exec -- git diff --check` — **PASS (exit 0, `10m29s`)**: `cargo fmt --all -- --check` clean; full workspace `cargo clippy --locked --workspace --all-features --all-targets -- -D warnings` + `wyrd-server --bin wyrd-server` clean (0 errors, 0 warnings under `unwrap_used = "deny"` and `allow_attributes_without_reason = "deny"`); `mise run ui:check` **49/49 files, 307/307 tests passed**; `git diff --check` clean.
      - Carried-forward evidence: `FIND-002-2` (`experiment_ui_journey` 1/1 [4/4 scenarios]), `FIND-002-4` (`console_permission_catalog`), `identity_ui_e2e::{production_ui_bff_journey, onboarding_ui_journey, usage_ui_journey}`, `wyrd-cli` recovery, `wyrd-ai` Rust SDK `github_connection` (1/1), `wyrd-sdk-python` (`test_github_connection.py` 3/3), and `wyrd-sdk-ts` (`github-connection.test.ts` 2/2) remain valid because none of their source or runtime dependencies changed in `TASK-002-R2`.
    - **`FIND-002-1` (official Linux image startup status)**: source fix accepted in `task-002-02` (`scripts/server/startup-common.sh`, `scripts/server/test-startup-prod.sh`, `bash -n` exit 0); `mise run test:server:startup:dev` and `mise run test:server:startup:prod` remain pending Linux host / CI image job (`.github/workflows/lints-test.yml:296-322`) because `scripts/build.sh:71-82` exits on `Darwin arm64`.
