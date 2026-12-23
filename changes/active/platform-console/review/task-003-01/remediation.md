---
id: TASK-003-R1-spa-shell
kind: remediation
review_id: task-003-01
spec: SPEC-platform-console
spec_revision: 4
original_task: TASK-003
base: 843fad2544f2a46d2985239cdc0ee0a676304418
reviewed_candidate: c2afaab98c2096e02f17ac2dc46a1d09dc6ef847
tested_revision: cd68f55c93707503ebabcc3409458bf8ea755df2
findings:
  - FIND-003-1
  - FIND-003-2
  - FIND-003-3
  - FIND-003-4
  - FIND-003-5
  - FIND-003-6
  - FIND-003-7
  - FIND-003-8
  - FIND-003-9
  - FIND-003-10
  - FIND-003-11
  - FIND-003-12
  - FIND-003-13
  - FIND-003-14
  - FIND-003-15
  - FIND-003-16
  - FIND-003-17
  - FIND-003-18
  - FIND-003-19
---

# Complete the Rust-served SPA shell and Account acceptance

A human can enter through the installed Rust server, complete the supported access workflows, manage personal credentials and move between workspaces without exposing stale private data or losing independent work.

Use the original TASK-003, approved revision 4 and `findings-validation.md` as the acceptance authority for this correction. Preserve credited observations. Implement and verify the two disjoint workstreams below, then submit one integrated remediation candidate.

## Ownership and coordination

| Workstream | Exclusive write scope | Primary findings |
|---|---|---|
| A — Rust, build and fixture | `scripts/build.sh`, `mise.toml`, SPA build verification scripts if needed, `crates/wyrd/wyrd-server/build.rs`, `src/http/`, `tests/integration/`, necessary existing Rust test-support owners, `wyrd-ui/{package.json,pnpm-lock.yaml,vite.spa.config.ts,tsconfig.spa.json}`, package build configuration if required | FIND-003-1–5 |
| B — UI and browser | `wyrd-ui/spa/`, `wyrd-ui/app/lib/`, `wyrd-ui/app/components/`, affected shared browser-safe UI source under `wyrd-ui/packages/ui/src/` | FIND-003-6–19 |

Workstream A owns Rust fixture support for FIND-003-9, FIND-003-13, FIND-003-15–18. Workstream B owns the corresponding browser actions and assertions.

The integration owner alone appends final evidence to `changes/active/platform-console/tasks/TASK-003-spa-shell.md`. Preserve the original reviewed identities and prior evidence.

### Shared fixture agreement

Extend `identity_ui_e2e.rs::board_ui_journey` and its existing Account branch. Preserve `WYRD_UI_BOARD_SUITE=account` as the focused execution entry point and the existing mixed-board branch.

Agree on fixture data before writing dependent assertions.

- Two real workspace keys, distinct seeded viewer identities and known profile expectations.
- Independently known credential IDs, ordering, active/revoked state and a genuine continuation beyond the first 50 records. Include a one-record measurement case.
- Controlled delay and completion/cancellation observation for a real authenticated Account read.
- Existing provider, mail, invitation and recovery setup sufficient for migrated entry workflows. Reuse existing setup from identity journeys.
- Provide independent expected values through fixture metadata. Keep credentials and one-time proofs out of persisted reports and request diagnostics.

Place coordination behind test-support boundaries. Do not add production control endpoints, artificial authentication bypasses or a Node proxy.

## Workstream A — Rust, build and fixture

### A1. Produce and validate current build inputs

**Closes FIND-003-1 and FIND-003-2.**

At the existing Vite configuration and Rust freshness owner, make the standalone SPA build resolve the current tenant implementation on a checkout without generated workspace package output.

Prefer direct consumption of the existing browser-safe tenant source if compatible with both builds. Otherwise prepare the narrowly required package dependency before every standalone build.

Cover the actual consumed inputs, including the browser problem projection, dependency lockfile and Tailwind source directories. Account for generated files rewritten by legacy package preparation so unchanged content does not make the prescribed build sequence unusable.

Preserve all of the following.

- Clean server-only development with no `dist-spa`.
- Required-output refusal for a consuming production build.
- Rejection of stale or incomplete present output.
- Independent legacy host preparation for unmigrated callers.
- No React Router server plugin, Node SDK or executor dependency in the SPA.

**Closure observations**

1. Starting without `dist-spa` or `packages/ui/dist`, the standalone build succeeds.
2. A current build embeds successfully.
3. A representative consumed source edit, browser projection change, dependency-resolution change and required-source deletion are detected.
4. Rebuilding restores successful embedding.
5. The prescribed legacy and SPA build sequence leaves usable current output.

### A2. Exercise the actual embedded rebuild

**Closes FIND-003-3.**

Extend the existing Vite rebuild verification through the consuming Rust compilation and served HTTP response. Use an isolated fixture or disposable clean checkout. Never modify the reviewed immutable candidate to simulate a changed asset.

Preserve the existing generator tests. Replace the newly added ignored build-dependent check with an explicitly executed build verification that exercises its assertions and the missing serving boundary.

**Closure observations**

1. Build and serve version A through the production embedding mechanism.
2. Read the anonymous HTML and resolve its real fingerprinted script.
3. Compare served bytes with the Vite artifact and check its ETag.
4. Change a controlled SPA source input, demonstrate stale refusal, rebuild and serve version B.
5. Verify the changed fingerprint and bytes, correct new validator and conditional request behavior.
6. Confirm a prior validator does not incorrectly produce 304 for changed content.

The correction must exercise Cargo's consumption of the artifact. Comparing generated source strings alone cannot close this finding.

### A3. Restore authentication and non-page execution coverage

**Closes FIND-003-4.**

Run the existing private-response, exact-Origin, platform isolation, catalog selection and shared origin predicate cases.

Use `pg_router_smoke::console_private_responses` for real authenticated JSON, query streams, typed refusals and platform responses. Preserve exact `no-store` guarantees and protocol-specific handlers.

Extend the existing composed-router callback assertion where necessary, or capture the corresponding real provider callback through the migrated browser journey. Establish expected status, location when applicable, media type or body, cache policy and absence of SPA fallback.

Do not change the approved cache contract merely to add an additional directive.

### A4. Measure the actual Account operations

**Closes FIND-003-5. Supports FIND-003-13 and FIND-003-16.**

Reuse the request-scoped capture pattern and positive controls in `pg_principal_roles.rs::permission_catalog`.

Measure the actual selected-session, profile, personal credentials, authentication methods and session-enumeration operations consumed by Account. Distinguish shared authorization and coordination from product reads.

**Closure observations**

- A known SQL operation registers on the SQL probe.
- A known analytical operation registers on the Oracle submission probe.
- Each relevant measurement is drained and independently scoped.
- One and fifty populated records produce the expected independently seeded results.
- No per-record read growth or Account Bifrost submission occurs.
- The real continuation reloads only its credential page.
- Existing indexed SQL-owner proof is cited where applicable. Missing required plan proof is added beside the owner without unauthorized schema changes.

Reuse `T/pg_browser_sessions.rs` or `T/pg_principal_roles.rs` for the focused Account measurement. Keep measurement out of production request handling.

### A5. Supply the affected browser fixtures

**Supports FIND-003-9, FIND-003-15–18.**

Extend existing Rust fixtures instead of creating another application host.

- Seed two distinguishable authenticated workspaces through supported operations.
- Seed known credential populations with a real continuation.
- Allow a populated Account request to reach the server, remain pending and expose cancellation or completion to the test.
- Provide mail-enabled and no-mail recovery cases, provider fixtures and browser-bound proofs through the existing identity infrastructure.
- Preserve unrelated board and legacy fixture behavior.

The delayed-read observation belongs at the actual Rust request boundary. Browser interception alone cannot demonstrate server cancellation.

## Workstream B — UI and browser

### B1. Preserve drafts during real lazy navigation

**Closes FIND-003-6.**

Apply the existing stale-chunk recovery behavior to live split-route navigation. Remove the placeholder-only distinction where the same mechanism serves both.

Use the existing `PreloadErrorBanner` and router owner. Preserve the active form and URL until explicit reload. Avoid automatic reload loops and serializing the selected-session request behind route download.

**Closure observations**

- Interrupt a real non-placeholder lazy import while a mounted form has unsaved input.
- The banner appears without destruction of the draft.
- Dismissal leaves the current page usable.
- Explicit reload proceeds through the current Rust origin.

### B2. Correct advertised access states and read recovery

**Closes FIND-003-7.**

Update the shared entry query options, `app/lib/onboarding.ts` and affected entry and tenant routes.

Represent pending, advertised, explicitly unavailable by policy and transiently unavailable states separately. Do not expose discovery until advertised. Do not describe a failed methods read as deployment policy.

Propagate cancellation through signup-proof and discovery continuation GETs. Reuse the session-owned QueryClient's transient read policy and expose manual retry after exhaustion. Preserve the existing typed error projections.

**Closure observations**

- Delayed methods responses do not enable unadvertised actions.
- Successful enabled and disabled responses show the corresponding controls and guidance.
- Recoverable methods and eligible GET failures allow retry without a full reload.
- Leaving a pending read cancels its request.
- Single-use proofs, reset, login and other mutations are submitted once per deliberate action.

### B3. Correct authentication transitions and share logout

**Closes FIND-003-8, FIND-003-9, FIND-003-10 and FIND-003-12.**

Use the existing `SessionController`, authenticated parent and shared problem handling.

1. Treat `WYRD_AUTH_401_PASSWORD_INVALID` as a correctable password-change refusal. Preserve actual invalid-session handling.
2. Keep workspace departure local to the switching tab. Tear down its prior client and Recent without invalidating unaffected source tabs.
3. Notify the affected tenant's sibling tabs following confirmed provider login, successful reset and detected loss of a previously active session. Preserve password-login and invitation notifications.
4. Preserve fixed provider redirects. Ordinary Home visits and received notifications do not originate another session-change event.
5. Route persisted restoration and manual recovery through one successful reconciliation path, including same-viewer recovery at version zero.
6. Remove Account's duplicate logout orchestration. Both shell and Account use the same existing session owner, retaining local error presentation and disclosure cleanup.

**Closure observations**

- Wrong password leaves the user signed in and permits correction. Successful change ends affected local sessions.
- Actual expiry clears the client and private view.
- Provider return and reset reconcile affected siblings, including same-viewer sign-in.
- A separate workspace and an independent source-workspace draft survive local switching.
- Failed restoration remains hidden and offers recovery. Successful manual retry reveals only the confirmed viewer.
- Both logout controls agree on success, already-ended session and temporary failure.
- Notifications contain no credentials or private payload.

### B4. Restore narrow keyboard navigation

**Closes FIND-003-11.**

Use the existing accessible dialog mechanism in the shared UI primitives for the narrow navigation drawer, or equivalent behavior with the same guarantees.

Verify keyboard opening, visible focus inside navigation, traversal without background focus, Escape dismissal and trigger focus restoration. Preserve all eight entries, narrow actions and desktop resize and collapse behavior.

### B5. Prove the shared recorder and Query lifecycle

**Closes FIND-003-13 and FIND-003-14.**

Extend `app/lib/spa-recorder.ts`, its existing tests and the Account browser journey. Keep the recorder browser-side and avoid persisting request secrets.

**Required measurements**

- Start before preload, navigation or input.
- Record route import and selected-session timing separately from product HTTP work.
- Observe all attempts, redirects, failures, cancelled requests and final settlement.
- Record first useful rendered data and completion milliseconds for cold and warm navigation.
- Observe the existing four-request barrier and successful results.
- Demonstrate a known extra request and deliberately serialized sibling cause the relevant assertion to fail.
- Measure sidebar search, collapse, resize, theme and empty Recent without product reads.

**Required Query observations**

Use the real shared QueryClient with controlled time where helpful.

| Scenario | Required observation |
|---|---|
| Cold startup | One selected-session request overlaps route-module loading. |
| Pending preload and rerender | One request for the same normalized input. |
| Fresh return | Reused result without another product request. |
| Retained stale return | Previously loaded content remains available during one background refresh. |
| Inactive retention | Applicable tier expires as contracted. Session disposal overrides retention. |
| Input change | Only the changed result is requested. |
| Confirmed mutation | Affected result is invalidated without unrelated work. |
| Transient read | Initial attempt and at most two retries with backoff, no fourth automatic attempt, successful manual retry. |
| Terminal failure or cancellation | No automatic retry for invalid input, authentication, refusal, mutation or cancellation. |
| Focus and reconnect | No automatic network work. |

Account and existing available reads supply the runtime scenarios. Typed POST searches and Metrics remain with TASK-004.

### B6. Exercise live identity isolation and credential paging

**Closes FIND-003-15 and FIND-003-16.**

Consume Workstream A's delayed-read and populated Account fixture through the existing Rust-origin Chromium journey.

Start with known private data and hold a real request during each required transition.

| Transition | Required observation |
|---|---|
| Account switch | Prior view and cache discarded, server cancellation observed, destination selected identity and canonical Home URL confirmed, direct destination Account correct. |
| Sibling logout | Private DOM disappears, old work is cancelled, affected tabs reconcile without stale results. |
| Actual browser Back | Previously private content stays hidden while reconciliation is delayed. Include unavailable recovery and successful same-viewer retry. |
| Same-user relogin | Old work cannot populate the replacement client, even when released last. |
| Previously populated resource refused | Refused data disappears and its cache entry is removed. Independent profile and valid session survive. |

Check empty tab-local Recent throughout. Do not introduce populated destination behavior assigned to TASK-004.

Remove the injected `page-2` continuation and fabricated empty response. Use the real server cursor, assert exact visible credential identities and ordering before and after paging, and wait for settlement before asserting zero unrelated reads.

### B7. Complete the migrated human access journeys

**Closes FIND-003-17. Supports FIND-003-4 and FIND-003-9.**

Port applicable assertions from the existing onboarding and production-auth journeys to the Rust-origin Account fixture. Keep unmigrated workflows on their existing host.

Exercise the actual browser controls and observe server results.

- Pasted URL continues on the fixture origin.
- Advertised provider order and mandatory company SSO are enforced.
- Provider completion uses the fixed redirect and produces the expected session.
- Verified signup creates the intended workspace and human access.
- Valid invitation succeeds. Expired and revoked invitations fail without unintended access.
- Discovery remains generic until browser-bound proof.
- Discovery and contact verification reject the wrong browser and accept the initiating browser.
- Recovery email and password reset work in the available mail configuration.
- Direct reset code entry works without mail.
- Invalid, used and expired codes fail without disclosing account state.
- Successful reset ends applicable password sessions and returns to sign-in without implicit authentication.
- Workspace switching remains available only through Account.

Preserve existing server-owned password, proof and authorization policies. Reuse predecessor API proof for unchanged server-only guarantees.

### B8. Prove personal key creation, disclosure and revocation

**Closes FIND-003-18.**

Extend the real Account key journey.

- Reject empty permission selection and invalid lifetime values, including 0 and 366.
- Accept deliberate permitted scopes and valid 1-, default 30- and 365-day terms.
- Compare transmitted and authoritative credential metadata with independently expected scope and lifetime.
- Confirm that dismissal, reload, logout, expiry and workspace change remove the disclosed secret.
- Assert absence of the secret from remote caches, URLs, history and persisted browser storage.
- Revoke through the existing confirmation and verify authoritative revoked state or refused subsequent use.

Do not print issued secrets in failure messages or include them in screenshots and retained traces.

### B9. Complete assigned visual evidence

**Closes FIND-003-19. Supports FIND-003-11.**

Use the existing browser viewport and theme journey. Compare the delivered shell and the five assigned access studies.

| Study | Minimum relevant states |
|---|---|
| `shells` | Navigation, resize, collapse, narrow drawer, focus and theme |
| `workspace-entry` | Available, disabled and unavailable actions |
| `workspace-login` | Advertised methods, mandatory SSO and failure |
| `invitation` | Acceptance and expired/refused state |
| `password-reset` | Mail and direct-code redemption |
| `account` | Populated credentials, empty state, key editor, recovery and switching |

Use 1280px, 1440px and the approved narrow layout in both themes. Record screenshot differences and verify readable typography, visible focus, non-color status, local scrolling, retained actions and identity, absence of unintended horizontal overflow and browser errors. Exercise highlighted code wherever applicable to the assigned pages.

Keep the existing geometry assertions. Do not introduce new visual targets or unrelated page implementations.

## Verification commands

Run from the repository root using `mise`. Record exact executed commands, selected tests, results and immutable tested revision.

### 1. Clean production prerequisites and embedding

Run the following in a disposable clean checkout of the corrected candidate with no generated UI package or SPA output.

```bash
mise run ui:build:spa
mise exec -- env WYRD_REQUIRE_SPA=1 cargo build --locked -p wyrd-server --bin wyrd-server
mise exec -- bash -n scripts/build.sh
mise exec -- scripts/build.sh bundle
```

Verify the release build also starts without prior generated UI output. Use a separate clean checkout for that observation if the preceding standalone build has already produced artifacts.

Use a clean server-only checkout without SPA output for the optional-development case.

```bash
mise exec -- cargo build --locked -p wyrd-server --bin wyrd-server
```

### 2. Focused Rust unit and build verification

```bash
mise exec -- cargo nextest run --locked -p wyrd-spec --lib \
  -E 'test(=auth::browser::tests::bare_http_origin_accepts_origins_and_rejects_extras)'

mise exec -- env WYRD_REQUIRE_SPA=1 cargo nextest run --locked \
  -p wyrd-server --lib --no-fail-fast \
  -E 'test(/http::spa::tests::/)'
```

The SPA module selection must exercise the retained generator assertions without silently skipping the required real rebuild proof. If the build-dependent check moves to a dedicated verification task, the implementation record must include that task's exact command and successful two-build HTTP observations.

For deterministic remediation handoff, use the following command if a separate lane is necessary, registering it in `mise.toml` with the actual build verification implementation.

```bash
mise run verify:spa-rebuild
```

This is a proposed remediation command, not an existing candidate task. Do not add it if the existing focused module execution already proves the entire rebuild boundary.

### 3. Focused authentication, router and measurement checks

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc '
set -e
mise run db:migrate:all:inner
export WYRD_REQUIRE_SPA=1

cargo nextest run --locked -p wyrd-server --lib --no-fail-fast \
  -E "test(=auth::browser::pg_tests::callback_failures_preserve_unavailable_classification)"

cargo nextest run --locked -p wyrd-server --test integration \
  --run-ignored=all --no-capture --no-fail-fast \
  -E "test(=pg_browser_sessions::browser_session_cookie_selection_on_shared_catalog_and_two_workspaces) | test(=pg_browser_sessions::browser_session_requests_enforce_origin_and_bearer_precedence) | test(=pg_browser_sessions::local_signup_login_and_password_lifecycle) | test(=pg_browser_sessions::user_keys_preserve_owner_scope_and_credential_lifecycle) | test(=pg_browser_sessions::console_service_key_is_headless_only) | test(=pg_principal_roles::console_permission_catalog) | test(=pg_principal_roles::console_card_execution_split_and_revocation) | test(=pg_principal_roles::console_known_workspace) | test(=pg_principal_roles::console_changed_workspace) | test(=pg_router_smoke::console_deep_link) | test(=pg_router_smoke::console_resource_miss) | test(=pg_router_smoke::console_shell_etag_and_revalidation) | test(=pg_router_smoke::console_non_html_surfaces_and_private_no_store) | test(=pg_router_smoke::console_private_responses) | test(=pg_openapi_contract::console_live_route_inventory)"
'
```

Add the Account measurement to the existing focused integration owners. Use the following selector for newly introduced Account-specific integration cases.

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc '
set -e
mise run db:migrate:all:inner
WYRD_REQUIRE_SPA=1 cargo nextest run --locked -p wyrd-server \
  --test integration --no-capture --no-fail-fast \
  -E "test(/^(pg_browser_sessions|pg_principal_roles)::console_account/)"
'
```

The last selector assumes new tests named with the `console_account` prefix. If extending an existing selected case instead, record the exact existing selector and its new observations. Zero matching tests cannot establish closure.

### 4. UI checks and real Chromium Account journey

```bash
CI=true mise run ui:check
mise run ui:build:spa

mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui \
  exec playwright install --only-shell chromium
```

Run the complete Account branch without the historical first-case filter. Use the existing identity provider lifecycle for the migrated provider cases.

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc '
set -e
mise run db:migrate:all:inner
export WYRD_REQUIRE_SPA=1
export WYRD_UI_BOARD_SUITE=account
export WYRD_KEYCLOAK_ISSUER=http://localhost:8180/realms/wyrd-test
export WYRD_DEX_ISSUER=http://localhost:5556
unset WYRD_UI_BOARD_FILTER
scripts/identity/with-identity-providers.sh -- \
  cargo nextest run --locked -p wyrd-server \
  --test integration --run-ignored=all --no-capture --no-fail-fast \
  -E "test(=identity_ui_e2e::board_ui_journey)"
'
```

Ensure the selected Account branch actually executes all added migrated journeys. A successful Rust wrapper with filtered, skipped or empty Chromium coverage is insufficient.

Retain the independent legacy production-host check after preparing its build.

```bash
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui build

mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc '
set -e
WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui \
  exec vitest run app/lib/server/production-host.integration.test.ts
'
```

Rebuild the SPA before additional consuming Rust executions if legacy package preparation changes an embedded input.

### 5. Final repository checks

```bash
mise run fmt:check
mise run check:deps
mise run lints
CI=true mise run ui:check
mise exec -- bash -n scripts/build.sh
mise exec -- git diff --check
```

Run `mise run check:tenant-isolation` if the correction changes tenant handling beyond test fixtures. Run `mise run codegen:check` if it changes a generated projection or its generator.

## Evidence and closure requirements

| Findings | Required closure evidence |
|---|---|
| FIND-003-1–3 | Clean build prerequisites, stale edit/deletion refusal, two actual embedded builds and served artifact comparisons |
| FIND-003-4 | Exact focused Rust results and real callback outcome |
| FIND-003-5 | Positive SQL and Oracle controls, measured Account operations and independently verified populated results |
| FIND-003-6–7 | Live chunk failure with retained draft, advertised availability, cancellation and manual recovery |
| FIND-003-8–10, FIND-003-12 | Password refusal, true expiry, provider/reset notification, independent switching, shared logout and restoration recovery |
| FIND-003-11, FIND-003-19 | Keyboard focus observations and assigned-study differences at all required widths and themes |
| FIND-003-13–14 | Recorder failure controls, complete cold and warm timing, cache behavior, retries and cancellation |
| FIND-003-15–16 | Delayed real browser transitions, server cancellation and genuine populated continuation |
| FIND-003-17–18 | Completed human access journeys, effective key terms, disclosure cleanup and durable revocation |

Record the corrected commit, tested revision, relevant source-tree identities, exact commands, assertion locations and measured results in the original task's evidence section. Include only sanitized artifacts.

## Preserved exclusions

- No TASK-004 Verify, Metrics, populated Recent, analytical stream-drop or typed search implementation.
- No TASK-011 final production-host retirement or complete image deployment certification.
- No new authentication protocol, compatibility route, generation field or persisted remote cache.
- No new migration, durable client behavior or performance benchmark.
- No additional caching directive required by rejected DOM-4.
- No expansion of the proposed TASK-003B into this remediation.

## Review handoff

Submit one immutable remediation candidate with the latest diff against `c2afaab98c2096e02f17ac2dc46a1d09dc6ef847` and cumulative range from `843fad2544f2a46d2985239cdc0ee0a676304418`.

The next independent reviewer checks all 19 findings, affected sibling paths and unchanged evidence dependencies. Preserve the stable finding IDs. TASK-003 advances only after PASS.
