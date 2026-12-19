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
