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
- **Follow-ups outside Worker 1's selector/write set**
  - `GithubBrowser::sign_in` (still in `wyrd-testing/src/github.rs` for `pg_github_connection.rs`, `github_journey.rs`, `dev_github.rs`, and `wyrd-mcp/tests/bifrost/mcp/github.rs`) should be migrated to `GithubBrowser::sign_in_password` when those suites are updated.
  - `identity_ui_e2e.rs` now exposes `server`, `adminUser`, `viewerUser`, and `readerUser` in `WYRD_UI_USAGE` for Worker 2 to switch `app/lib/server/usage.integration.test.ts` off `/login/api-key`.
  - `pg_router_smoke::console_configured_origin` was updated to use `POST /auth/browser/password/login` (not re-run here since it requires a non-default `WYRD_PUBLIC_URL` env var in an isolated process).
