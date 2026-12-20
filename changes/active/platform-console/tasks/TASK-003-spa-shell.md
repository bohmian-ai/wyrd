---
id: TASK-003
kind: implementation
status: ready
spec: SPEC-platform-console
spec_revision: 4
requirements: [RT-1, RT-4, RT-5, RT-6, VIS-1, AC-1, DATA-1, READ-1, READ-2, READ-3, PERF-1, PERF-2, AC-P, AC-I]
depends_on: [TASK-002]
---

# Enter the TanStack console and manage your account

Use 001’s Rust host and 002’s human session, recovery and catalog. Start on the existing Account journey. Use the [approved theme](../design/new_style/review.md#type-and-color) and [runtime and deployment](../design/ui-architecture.md#agreed-production-runtime). The palette and font projections already exist. Preserve documentation reading faces.

Follow the [task handoff](../acceptance.md#before-starting-a-task) and
[approved requirements](../spec.md). Use the [study assignments](../design/delivery-sequence.md#study-coverage)
and [command key](../acceptance.md#command-key). Record proof in each journey.

## Implementation path

1. **Build one SPA entry.** In `wyrd-ui/package.json`, its lockfile and Vite
   configuration add TanStack Router and Query beside the existing React
   and Vite toolchain. Use a browser entry, a typed route tree and split
   page imports. Keep the React Router build isolated for unmigrated
   callers. Do not load its server modules, Node SDK or executor in the SPA.
   Virtualized waterfall rows belong to 004. Build static output separately
   from SSR and embed the versioned Vite output in Rust. Use a dedicated
   Vite SPA build with the existing Tailwind plugin and aliases, without
   the React Router server plugin. Include both trees in `mise run ui:check`
   while the old host still has callers. Wire the build
   before the consuming Rust compile and track asset changes. Keep a clean
   server-only development/test build possible without stale local output.
   Register document routes explicitly after API and asset handlers.
   Document navigation never turns a missing asset or unknown API into HTML.
2. **Port the entry routes.** Use `app/routes.ts` as the starting inventory.
   Move `/`, signup, workspace discovery, tenant login, invitation/signup,
   reset, contact verification and `/t/$tenantKey/settings/account` to the
   SPA. Keep auth protocol endpoints in Rust. Follow the approved
   [entry](../design/new_style/workspace-entry/index.html),
   [login](../design/new_style/workspace-login/index.html),
   [invitation](../design/new_style/invitation/index.html),
   [reset](../design/new_style/password-reset/index.html) and
   [Account](../design/new_style/account/review.md) states. Preserve fixed
   provider redirects. Validate the tenant before protected loaders run.
3. **Use a single session and query lifecycle.** In the authenticated
   parent start the selected session request alongside the page import.
   Reuse that result across nested loaders. Supply the session-owned
   QueryClient via router context. Loaders and components share query
   options. Use Query's AbortSignal through same-origin fetch and cancel
   before clearing and discarding the old client. Prevent router loader data
   from retaining private responses. Use tenant-scoped cross-tab change
   notifications without credentials. Hide on page restoration until the
   selected session reconciles. Preserve the distinction between expiry,
   resource denial and unavailable authority. Apply [all cache tiers](../design/ui-architecture.md#agreed-query-freshness)
   including retention and retries. Keep remote data out of browser storage.
4. **Deliver Account first.** Replace the loader and actions in
   `app/routes/tenant-settings-account.tsx` using 002's operations. Once
   selected metadata supplies the principal ID, start profile, personal
   credential page, methods and live-session enumeration together. At most
   one each on cold Account, one product wave after session, zero Bifrost
   work. Share the profile with the layout. A cursor changes only the
   credential page. No role editor or administration count read. Keep
   one-time secrets out of caches, URLs, storage, telemetry and history.
   Use `app/components/Shell.tsx`, existing primitives and generated tokens
   with the [approved shell](../design/new_style/shells/index.html).
   For 003 prove switching by checking the selected destination identity,
   canonical Home URL and a direct Account visit there. Home content and
   seeded Verify navigation are 004 proof. Do not fabricate destination
   content, redirect Home to Account or bridge the two hosts.

## Acceptance in delivery order

### 1. Open a protected Account link (RT-1/4)

In `http/router.rs::build_router` serve the Vite artifact and pass requests through existing `auth/browser.rs`, `components/auth` and middleware. Move Account and entry responsibilities out of `app/{root.tsx,routes.ts,server/}` and tenant layout loaders with split TanStack routes and one QueryClient per active session. Use `brand/{DESIGN.md,palette.json,gen-theme.mjs}`, `app/components/ui/primitives.tsx` and internal components. Prove anonymous deep entry and asset miss in `pg_router_smoke.rs:2513,2549` (X). Check actual headers and bodies on hashed assets, private data, API errors, streams and callbacks. Simulate an old chunk with a dirty form.

Build and embed the actual Vite shell. Known pages return anonymous revalidated HTML, hashed assets immutable for a year and private responses no-store. Retain 001’s non-page checks. Use the Rust fixture origin for migrated B and I tests in `identity_ui_e2e.rs` and `app/lib/board-test-support.ts`. Keep the existing Node build and launcher confined to unmigrated journeys on their existing host until each page owner ports its assertions. Never proxy or fall through from the SPA to Node. Each subsequent owner moves its own tests and removes obsolete page loaders. Task 011 deletes unused launcher and package infrastructure after the final consumer check. In B and I use the fixture server origin and real password session. Open Account directly and verify the returned profile against its seed. A script tag or a successful login redirect alone cannot pass. Preserve browser coverage for each existing page through its conversion, without adding a compatibility route.

Inspect `scripts/build.sh` and the image build inputs. Ensure current Vite assets exist before Rust embeds them. Start from a clean build without prior UI output. Change an asset in a test build, rebuild and compare the served bytes and hashed URL with the new artifact. A stale local build must fail. Keep mixed browser journeys on their existing harness until the last linked page migrates.

Run `pg_router_smoke::console_deep_link` and the focused
`app/lib/account.integration.test.ts` browser case in the handoff.
It opens Account directly on Rust, signs in, compares the one profile
response and rendered username with the seed, and checks the shell in both
themes at three widths. Extend this journey for the remaining Account cases.

For cold-load counts use a fresh tab with an established password cookie
and empty Query cache. Start recording before navigation. Hold each Account
response until all four requests arrive, then release them and verify
the seeded profile and credential page. Count the preceding session request
separately. Page credentials and verify only that request repeats. Keep the
unauthenticated deep link separate so login traffic cannot skew the count.

The mixed journeys in `app/lib/board.integration.test.ts` still need the original host's human login, Account, Home
and execution pages together. Keep those dependencies available to that
harness alone. In 004 port the mixed journey as a unit, using RT-4's empty
Recent after switching identities in place of the old restoration assertion.
Prove the same isolation on Account in 003 without depending on 004.

### 2. Switch identities without stale results (RT-4/5)

In migrated B and I cases use only the Rust build and human login. Observe one selected-session request alongside import, normalized tenant/viewer keys, RT-4 freshness/retention, stale background refresh, preloading, read retries and non-retry cases on available operations. Hold the populated Account response across workspace switch, logout in another tab, Back restoration and same-user relogin. Assert cancellation at the server, no old DOM, cache or Recent, and resource-only eviction on refusal. Check cookie ambiguity, bearer precedence, platform isolation and same-origin mutations. Verify all eight rail entries, keyboard, reduced width, theme, resizable navigation and empty tab-local Recent without reads.

Use TanStack Router for validated location and code splitting. Route and component share TanStack Query options keyed by tenant, viewer, operation and normalized inputs. Apply RT-4 freshness, retention and retry values directly. No generation field or persisted remote cache. Hide, cancel, clear and discard before switching identities. Reconcile tab signals and restored history before revealing data. Capture browser timing before preload, including retries and cancelled requests. Validate the recorder with an extra request and deliberately delayed sibling. Typed POST, Metrics and populated Recent checks run on real pages in 004.

### 3. Navigate and manage a human account (RT-5/6)

Use Inter 14px, IBM Plex Mono and Caprasimo. Measure the 56px rail, initially 208px collapsible resizable sidebar, 48px header and 24px status line. Reuse B’s desktop and narrow layout checks on Account. Exercise sidebar search, keyboard, accessible focus, status without color, theme switching and highlighted code. Test the eight navigation entries as shell controls. Each subsequent page owns its live destination test. Verify all destinations together in 011.

In I drive `signup*`, `tenant-login*`, invitation, reset, contact and `tenant-settings-account*` against 002. Verify the pasted URL stays on this origin, advertised order, mandatory SSO, generic discovery, wrong-browser proofs, recovery with and without mail, no automatic login and Account-only switching. Check one-time personal key display, explicit scopes, 30-day default, 1–365 day bounds and revocation. Account cannot read administration totals.

## Completion

An installed Rust build serves the styled application and a human can enter, change workspace and leave Account safely. Publish the shared route, Query options, primitives and Chromium harness to 004. Task 004 owns Verify data.

### Verification Evidence

- **Immutable candidate commit:** `cd68f55c93707503ebabcc3409458bf8ea755df2` (base after TASK-002 PASS: `843fad254`)
- **Immutable source tree hashes (verified on `cd68f55c93707503ebabcc3409458bf8ea755df2`):**
  - `crates`: `b6432c6d96f99f50f4ab317aedf9f73f75564025`
  - `scripts`: `83979ac4dc32f0981394f0d2a7670fe00a5a553f`
  - `mise.toml`: `744504a2b7a73ab94b80643deacad5b051fab98e`
- **Maintainer-directed single-owner consolidation included in range:**
  - `12a88a1aa` (UI/TS `DUP-01..04, 07..08, 11..18`): consolidated shared tenant helpers (`packages/ui/src/lib/tenant.ts`), browser-safe contracts (`app/lib/browser-contracts.ts` + schema-parity test `app/lib/browser-contracts.test.ts`), problem normalization (`app/lib/problems.ts`), tenant navigation (`app/lib/tenant-navigation.ts`), Account helpers (`app/lib/account.ts`), theme init (`app/lib/theme.ts`), UI primitives (`app/components/ui/core.tsx`), settings controls (`app/components/settings/controls.tsx`), `RecoveryEmail`, `onboarding.tsx`, and test helpers (`app/lib/board-test-support.ts`); deleted duplicate `spa/components/{EntryLayout,RecoveryEmail,primitives}.tsx` and invented error codes.
  - `5e1fe0156` (Rust `DUP-05, 06, 09, 10` + route parity): consolidated `AuthorityCache::require_route`, single-pass `CatalogTenantSelector` auth middleware, `wyrd_spec::auth::is_bare_http_origin`, `wyrd_testing::human_login`, 1-to-1 route parity between `src/http/spa.rs` and `spa/router.tsx` (removing unmounted `/repositories`, `/gateway`, `/bifrost`, `/rum`), and tracked all shared SPA inputs in `build.rs`.
  - `cd68f55c9` (CSS single owner): consolidated `app/app.css` with explicit Tailwind v4 `@source` directives (`./components`, `./lib`, `../packages/ui/src`, `../spa`), removed duplicate `spa/app.css`, and added `app/app.css` to `build.rs` freshness inputs.
  - Note: `175ebdd79` (`changes/active/platform-console/review/duplication-audit-001-003.md`) and `e27a2a507` (`changes/active/platform-console/tasks/TASK-003B-single-owner-contracts-and-spa-cutover.md`, `status: proposed`) are planning/audit records in `changes/` only.
- **Implementation summary:**
  - **Rust SPA build & embedding (`crates/wyrd/wyrd-server/build.rs`):** Stdlib-only build script generating `$OUT_DIR/spa_assets.rs` (`SPA_EMBEDDED`, `SPA_INDEX_HTML`, `SPA_INDEX_ETAG`, `SPA_ASSETS`) with deterministic 128-bit FNV-1a strong ETags, MIME detection, `.vite/*` & dotfile exclusion, recursive file + directory mtime freshness enforcement (catching additions, edits, and deletions), referenced `/assets/...` and `/assets/*.js` validation, `WYRD_SPA_DIST_DIR` / `WYRD_REQUIRE_SPA` / `WYRD_SKIP_SPA_FRESHNESS_CHECK` env support, and clean server-only dev/test builds when `dist-spa` is absent and `WYRD_REQUIRE_SPA` is unset.
  - **Embedded SPA router (`crates/wyrd/wyrd-server/src/http/spa.rs`, `src/http/mod.rs`, `src/http/router.rs`):** Mounted after `.with_state(state)` outside OpenAPI and `protected` edge; explicit `GET`/`HEAD` document routes matching `spa/router.tsx` 1-to-1 with `wyrd_spec::TenantSlug::new` validation; anonymous `text/html; charset=utf-8` with `Cache-Control: no-cache`, strong `ETag`, `X-Content-Type-Options: nosniff`, no `Set-Cookie`, and `304 Not Modified`; `/assets/{*path}` with `Cache-Control: public, max-age=31536000, immutable`, strong `ETag`, `304`, and plain-text `404` `no-store` on misses/traversal/dotfiles.
  - **Build pipeline (`scripts/build.sh`, `mise.toml`):** `scripts/build.sh::bundle()` builds `dist-spa` before `WYRD_REQUIRE_SPA=1 cargo build`; `mise.toml` wires `ui:build:spa` and `WYRD_REQUIRE_SPA=1` into `build:server`, `test:board:ui`, `test:wyrd:inner`, and `test:bifrost:integration:server:inner`, and verifies both SPA and legacy trees in `ui:check`.
  - **TanStack Router + Query SPA (`crates/wyrd/wyrd-server/wyrd-ui/spa/`, `vite.spa.config.ts`, `tsconfig.spa.json`):** Isolated browser entry (`index.html`, `main.tsx`, `router.tsx`, `lib/{session,queries,problems,theme}.ts`, `components/{WorkspaceShell,PreloadErrorBanner}.tsx`, split `routes/entry/*` and `routes/tenant/*`) with zero `react-router`, `wyrd-ai`, or `app/server/*` imports; single session-owned `QueryClient` keyed by `SessionController` version, `AbortSignal` cancellation before clear/discard, tenant-scoped cross-tab `BroadcastChannel` without credentials, `pageshow`/BFCache hide-until-reconcile, RT-4 freshness/retention/retry tiers, stale-chunk guard preserving dirty forms, approved 56px rail / 208px resizable sidebar / 48px header / 24px status bar shell in both light/dark themes, and full Account journey (4-way parallel cold fetch, cursor-only paging, personal API key creation/30d default/1-365 bounds/one-time secret/revocation, workspace switching, logout, recovery email, entry/login/signup/invitation/reset/discovery/contact-verify routes).
  - **Chromium & Postgres harnesses (`crates/wyrd/wyrd-server/tests/integration/{pg_router_smoke.rs,identity_ui_e2e.rs}`, `wyrd-ui/app/lib/{spa-recorder.ts,account.integration.test.ts,board-test-support.ts}`):** Dedicated `account.integration.test.ts` runs directly against bound `WyrdTestServer` (`WYRD_PUBLIC_URL == http://{http_addr}`, no Node BFF) while `board.integration.test.ts` and `production-host.integration.test.ts` keep legacy coverage intact.
- **Verification commands and results (all executed directly on `cd68f55c93707503ebabcc3409458bf8ea755df2`):**
  - `mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui run build:spa` → **PASS** (1.78s; hex-hashed `/assets/index-*.js`, `/assets/index-*.css` 66.57 kB including shared component utilities).
  - `rg -n 'react-router|wyrd-ai|app/server|app/lib/server' crates/wyrd/wyrd-server/wyrd-ui/dist-spa/` → **PASS** (0 matches).
  - `mise exec -- cargo nextest run --locked -p wyrd-server --lib --run-ignored=all -E 'test(/http::spa::tests::/)'` → **4/4 PASS** (`serves_document_and_assets_with_caching_and_304`, `misses_reserved_keys_and_unembedded_builds_never_return_html`, `build_script_handles_absent_required_stale_and_rebuilt_bundles`, `real_vite_rebuild_produces_new_hash_bytes_and_etag`).
  - Managed Postgres (`mise exec -- scripts/postgres/with-test-postgres.sh -- bash -c '...'`):
    - `WYRD_UI_BOARD_SUITE=account cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all --no-capture --no-fail-fast -E "test(=pg_browser_sessions::browser_session_cookie_selection_on_shared_catalog_and_two_workspaces) | test(=pg_principal_roles::console_permission_catalog) | test(=pg_principal_roles::console_card_execution_split_and_revocation) | test(=pg_principal_roles::console_known_workspace) | test(=pg_principal_roles::console_changed_workspace) | test(=pg_router_smoke::console_deep_link) | test(=pg_router_smoke::console_resource_miss) | test(=pg_router_smoke::console_shell_etag_and_revalidation) | test(=pg_router_smoke::console_non_html_surfaces_and_private_no_store) | test(=pg_openapi_contract::console_live_route_inventory) | test(=identity_ui_e2e::board_ui_journey)"` → **11/11 PASS**, including `identity_ui_e2e::board_ui_journey` (**5/5** live Chromium Account integration tests in 8.649s).
    - `WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run app/lib/server/production-host.integration.test.ts` → **1/1 PASS** (11.73s).
  - `mise run fmt:check && mise run check:deps && mise run lints && CI=true mise run ui:check && bash -n scripts/build.sh && mise exec -- git diff --check` → **PASS** (workspace clippy 0 warnings; `ui:check` **53/53** test files, **321/321** tests passed; both `build:spa` and legacy `build` passed).

### Remediation Verification Evidence (`TASK-003-R1-spa-shell` / `task-003-01` → `FIND-003-1..19`)

- **Immutable tested source revision:** `97039274a1c3faab4f1fed40702ef2500df977fd` (remediation commits `7f633033a`, `b331f3495`, `97039274a` over reviewed candidate `c2afaab98c2096e02f17ac2dc46a1d09dc6ef847`; cumulative base `843fad2544f2a46d2985239cdc0ee0a676304418`).
- **Immutable source tree hashes (verified identical between `97039274a` and HEAD):**
  - `crates`: `8a3f1de0751042a9dc1ddb8267d9dfd04d14e233`
  - `scripts`: `a1a683070a37e257d5d6f334fd8876471b259e57`
  - `mise.toml`: `f7b9934fce7524886848f331a1bd080f18a109bd`
- **Note on unrelated `changes/` commits in history:** `27d5056fa`, `4a6f58f2b`, and `e9d2c7654` touch only `changes/active/platform-console/` for the `TASK-003B` readiness review (`READY`) and spec rev 5 packet updates; they do not modify `crates/`, `scripts/`, `mise.toml`, or `TASK-003-spa-shell.md`.
- **Summary of finding closures (`FIND-003-1..19`):**
  - **`FIND-003-1` & `FIND-003-2`:** Aliased `wyrd-ai-ui/tenant` directly to `packages/ui/src/lib/tenant.ts` in `vite.spa.config.ts` and `tsconfig.spa.json` so clean standalone `ui:build:spa` succeeds with neither `dist-spa/` nor `packages/ui/dist/`. Updated `crates/wyrd/wyrd-server/build.rs` to watch/check `pnpm-lock.yaml`, `app/components`, `app/lib`, `packages/ui/src`, `packages/ui/src/lib/problems.json` (canonical byte-equality against `ui_problem_examples.json`), fail on missing/deleted individually tracked required inputs, and align exclusions with Tailwind (`catalog.json` legacy-only).
  - **`FIND-003-3`:** Added `http::spa::tests::embedded_spa_serves_expected_dist_bytes_and_etag` and `scripts/checks/verify-spa-rebuild.sh` (`mise run verify:spa-rebuild`) executing two real Vite builds into one fixed `DIST_DIR`, real Cargo `build.rs` consumption & live loopback HTTP serving for version A, stale-build refusal on a watched SPA input change, same-path rebuild to version B, and HTTP verification that new fingerprinted bytes/ETag are served and version A's ETag returns `200` (not `304`).
  - **`FIND-003-4`:** Asserted exact `WYRD_AUTH_400_INVALID_STATE` on `/auth/callback?error=access_denied&state=bogus` (`no-store`, non-HTML) in `pg_router_smoke::console_non_html_surfaces_and_private_no_store`, and executed `bare_http_origin_accepts_origins_and_rejects_extras`, `callback_failures_preserve_unavailable_classification`, `browser_session_requests_enforce_origin_and_bearer_precedence`, `local_signup_login_and_password_lifecycle`, `user_keys_preserve_owner_scope_and_credential_lifecycle`, `console_service_key_is_headless_only`, and `console_private_responses` directly on `97039274a`.
  - **`FIND-003-5`:** Added `pg_browser_sessions::console_account_read_budget_and_zero_bifrost` with positive SQL and Oracle probes, per-bucket SQL classification (`session_auth`, `credentials`, `principals`, `tenant_coord`, `other`) pinned identically across 1 and 55 credentials and real cursor page 2 (50 + 5 exact IDs/order), zero Bifrost submissions across all Account reads, and normal-planner `EXPLAIN (FORMAT JSON)` against 5,000+ `ANALYZE`d rows of `wyrd.auth_api_keys` proving `auth_api_keys_page` `Index Scan` with zero `Seq Scan` and zero `Sort`.
  - **`FIND-003-6`:** Wrapped all split lazy routes in `spa/router.tsx` (`createGuardedLoader` + `ensureChunkLoaded`) while preserving parallel selected-session prefetch before layout chunk await; verified real non-placeholder chunk failure (`TenantHomePage-*.js` -> `404`) preserves mounted form draft, allows dismissal, and recovers via explicit `Reload` on the same Rust origin.
  - **`FIND-003-7`:** Added `recovery` slot to `app/components/onboarding.tsx::Entry` so Retry buttons render on 5xx while forms remain suppressed; separated pending, advertised, disabled-policy, and unavailable states across entry routes; wired `AbortSignal` through `onboarding.ts` and `discoveryPageQueryOptions` / `signupProofQueryOptions` in `spa/lib/queries.ts`; removed unused `toQueryError`/`auth` re-exports.
  - **`FIND-003-8`:** Classified `401` with `WYRD_AUTH_401_PASSWORD_INVALID` as `'client'` in `spa/lib/problems.ts` so wrong current password keeps the live session intact; verified wrong password -> correct password rotation -> sibling session teardown -> new password login.
  - **`FIND-003-9`:** Made local workspace switching non-broadcasting (`broadcast: false`) so independent source tabs retain drafts; added fixed-return-scoped, login/invitation-cleared `markPendingProviderLogin` / `consumePendingProviderLogin` for provider login broadcasts, `ResetPage` tenant reset broadcast, and single-owner `TenantLayout` profile/session expiry broadcasts.
  - **`FIND-003-10`:** Unified cross-tab reset, persisted `pageshow` restoration, and manual Retry through `TenantLayout::reconcileSession` (cancelling obsolete pre-restore session prefetches via `cancelQueries`, using `staleTime: 0` and the client retry policy, and revealing same-viewer sessions at `version === 0` only after confirmation).
  - **`FIND-003-11`:** Replaced hand-built narrow drawer in `WorkspaceShell.tsx` with Radix Dialog (`Dialog.Root`/`Overlay`/`Content`/`Title`), restoring focus to `navTriggerRef` on Escape and closing automatically on crossing `min-width: 1280px`; verified full forward/backward Tab trap, Escape focus restoration, and desktop-resize auto-close in Chromium.
  - **`FIND-003-12`:** Consolidated single authoritative `SessionController.logout(tenantKey)` exposed via `TenantLayout::useTenantLogout()` to both `WorkspaceShell` and `AccountPage`; verified both controls across 2xx, 401, and 503 outcomes.
  - **`FIND-003-13` & `FIND-003-14`:** Extended `app/lib/spa-recorder.ts` (category separation `module`/`session`/`product`/`other`, query-param redaction, `firstUsefulRenderMs`, `lastCompletedMs`, `settledMs`, `parallelPaths` overlap checks), `spa/recorder.test.ts`, and `spa/query-lifecycle.test.ts` (production `profileQueryOptions` + `credentialsQueryOptions` on `CACHE_TIERS.settings`, `QueryObserver` pending/fresh/stale/retention, incremental backoff timers, real `AbortSignal` cancel, failing `MutationObserver` zero-retry, `focusManager`/`onlineManager` zero reads), plus live Chromium negative controls (extra request, forbidden path, live sequential sibling).
  - **`FIND-003-15` & `FIND-003-16`:** Added test-only `wyrd_testing::request_gate::RequestGate` (with monotonic generation counter) wired onto the real bound HTTP router via `#[cfg(feature = "test-support")] WyrdServer::wrap_http_for_test`; seeded `board-a` (55 credentials + revoked ID) and `board-b` (1 credential) in `identity_ui_e2e.rs::board_ui_journey`; verified real server cancellation (`cancelledCount >= 1`), local workspace switch preserving tab 2 draft, real Back + `pageshow` 503 exhaustion (`>= 3`) + manual Retry recovery, populated 403 credentials refusal without reload, same-user relogin late-response isolation, sibling logout leaving workspace B authenticated, and real server `next_cursor` continuation (50 + 5 exact IDs/names).
  - **`FIND-003-17`:** Added `platformToken`, numeric `u16` `mail.port`, and `board-sso` active Keycloak/Dex wiring in `identity_ui_e2e.rs`; exercised live Chromium journeys for invitations (valid + revoked), direct admin reset codes (invalid/valid/sibling teardown/no auto-login/reuse refused), Mailpit verified signup, generic + wrong-browser/initiating-browser discovery, recovery email + wrong-browser/initiating-browser contact verify, mailed password reset, and live Keycloak SSO login + mandatory SSO + fixed tenant Home redirect.
  - **`FIND-003-18`:** Verified empty-scope & `0`/`366` rejection, `1`/`30` (untouched default)/`365`-day key creation with authoritative `permission_ceiling` & `expires_at`, secret cleanup across Dismiss, reload, shell logout, workspace switch, and 401 expiry (boolean assertions only), plus positive/negative `/auth/token` exchange (`200` before revocation -> `400 invalid_request` + authoritative `revoked_at` after).
  - **`FIND-003-19`:** Verified all 6 assigned studies (`shells`, `workspace-entry`, `workspace-login`, `invitation`, `password-reset`, `account`) across `1440×900`, `1280×800`, and `390×844` in both dark and light themes (`Inter 14px`, `IBM Plex Mono`, zero horizontal overflow, zero page/console errors; 30 sanitized study PNGs captured to scratch outside the repository).
- **Exact verification commands and results (all executed directly on `97039274a1c3faab4f1fed40702ef2500df977fd`):**
  - Clean standalone build (`rm -rf .../dist-spa .../packages/ui/dist && mise run ui:build:spa`) → **PASS** (`1.49s`, 0 matches for `react-router|wyrd-ai|app/server|app/lib/server` in `dist-spa/`).
  - Clean server-only check + required binary build (verified on `7f633033a` with identical `crates/wyrd/wyrd-server/{build.rs,src/}` & `scripts/`): `WYRD_SPA_DIST_DIR=/tmp/wyrd-absent-spa-check cargo check --locked -p wyrd-server --bin wyrd-server` → **PASS**; `WYRD_REQUIRE_SPA=1 cargo build --locked -p wyrd-server --bin wyrd-server` → **PASS**.
  - `mise exec -- cargo nextest run --locked -p wyrd-spec --lib -E 'test(=auth::browser::tests::bare_http_origin_accepts_origins_and_rejects_extras)'` → **1/1 PASS**.
  - `mise exec -- cargo nextest run --locked -p wyrd-testing --lib -E 'test(/request_gate::tests::/)'` → **PASS**.
  - `mise exec -- env WYRD_REQUIRE_SPA=1 cargo nextest run --locked -p wyrd-server --lib --no-fail-fast -E 'test(/http::spa::tests::/)'` → **4/4 PASS**.
  - `mise run verify:spa-rebuild` → **PASS** (`VERIFIED SAME-PATH SPA REBUILD: /assets/index-e13e7a0a.js "dc2cc88243b1d2afe2cea2cd35a2dd89" -> /assets/index-e2025dac.js "2357424ff5bc9ab0f63b17706235445b"`).
  - Managed Postgres (`mise exec -- scripts/postgres/with-test-postgres.sh -- bash -c '...'`):
    - `WYRD_REQUIRE_SPA=1 cargo nextest run --locked -p wyrd-server --lib --no-fail-fast -E "test(=auth::browser::pg_tests::callback_failures_preserve_unavailable_classification)"` → **1/1 PASS**.
    - Focused 16-test auth/router/Account-budget integration selector (`browser_session_cookie_selection_on_shared_catalog_and_two_workspaces`, `browser_session_requests_enforce_origin_and_bearer_precedence`, `local_signup_login_and_password_lifecycle`, `user_keys_preserve_owner_scope_and_credential_lifecycle`, `console_service_key_is_headless_only`, `console_account_read_budget_and_zero_bifrost`, `console_permission_catalog`, `console_card_execution_split_and_revocation`, `console_known_workspace`, `console_changed_workspace`, `console_deep_link`, `console_resource_miss`, `console_shell_etag_and_revalidation`, `console_non_html_surfaces_and_private_no_store`, `console_private_responses`, `console_live_route_inventory`) → **16/16 PASS** (`45.136s`).
    - `WYRD_REQUIRE_SPA=1 WYRD_UI_BOARD_SUITE=account WYRD_KEYCLOAK_ISSUER=http://localhost:8180/realms/wyrd-test WYRD_DEX_ISSUER=http://localhost:5556 scripts/identity/with-identity-providers.sh -- cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all --no-capture --no-fail-fast -E "test(=identity_ui_e2e::board_ui_journey)"` → **1/1 PASS** (`27.129s`; `app/lib/account.integration.test.ts` **10/10 PASS** in `22.029s`).
    - `pnpm --dir crates/wyrd/wyrd-server/wyrd-ui build && WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run app/lib/server/production-host.integration.test.ts` → **1/1 PASS** (`10.680s`).
  - `mise run fmt:check && mise run check:deps && mise run lints && CI=true mise run ui:check && mise run ui:build:spa && bash -n scripts/build.sh && bash -n scripts/checks/verify-spa-rebuild.sh && mise exec -- git diff --check -- crates/ scripts/ mise.toml` → **PASS** (workspace clippy 0 warnings; `ui:check` **54/54** test files, **327/327** tests passed).

### Remediation Verification Evidence (`TASK-003-R2-spa-shell` / `task-003-02` → `FIND-003-1, 3, 5, 7, 9, 13, 14, 15, 16, 17, 19, 20`)

- **Immutable tested source revision:** `fa923d1a9025153e0fd02ca10b3d6a74b40ae849` (R2 commits `0f445fe92`, `399d2834f`, `fa923d1a9` over prior reviewed candidate `c573b7a3a272b4784601c3bf892155036f994548` / `97039274a1c3faab4f1fed40702ef2500df977fd`; cumulative base `843fad2544f2a46d2985239cdc0ee0a676304418`).
- **Immutable source tree hashes (verified identical between `fa923d1a9` and evidence HEAD):**
  - `crates`: `fab1f4c85c6d950274fb0924982a75430f1a7223`
  - `scripts`: `b5294ab74e61e1b9108cebcd8734c75e63b5dfec`
  - `mise.toml`: `f7b9934fce7524886848f331a1bd080f18a109bd`
- **Note on unrelated governance commit in history:** `8204af4eb` modifies only `AGENTS.md` and `.agents/skills/*`; it does not touch `crates/`, `scripts/`, `mise.toml`, or `changes/`.
- **Summary of R2 finding closures (`FIND-003-1, 3, 5, 7, 9, 13, 14, 15, 16, 17, 19, 20`):**
  - **`FIND-003-1` & `FIND-003-3`:** Rewrote `scripts/checks/verify-spa-rebuild.sh` to execute inside a disposable detached `git worktree add --detach "$worktree" HEAD` sharing `CARGO_TARGET_DIR` so caller source files, pre-existing probe paths, and directory mtimes are never mutated. Verified clean release assembly (`mise exec -- scripts/build.sh bundle`) directly on `fa923d1a9` in a disposable detached checkout with neither `dist-spa/` nor `packages/ui/dist/` present, alongside standalone `mise run ui:build:spa` and `WYRD_REQUIRE_SPA=1 cargo build --locked -p wyrd-server --bin wyrd-server`.
  - **`FIND-003-5`:** Updated `crates/wyrd/wyrd-server/tests/integration/pg_browser_sessions.rs::console_account_read_budget_and_zero_bifrost` to pin exact fixed integer SQL totals and per-bucket counts (catching constant-overhead regressions as well as row-count growth) and to `EXPLAIN (FORMAT JSON)` the exact production SQL of `crates/wyrd/wyrd-sql/src/queries/auth/api_keys.rs::page_api_key_metadata` through restricted `TenantConn` (RLS, no extra `tenant_id` predicate, no `enable_seqscan = off`) after superuser `ANALYZE wyrd.auth_api_keys` on 5,000+ rows.
    - Exact pinned SQL totals and buckets (identical at 1 key, 55 keys, and page-2 cursor; 0 Bifrost submissions on every operation):
      - `GET /auth/browser/session?tenant={tenant}`: **9** (`session_auth=1, credentials=1, principals=2, tenant_coord=1, other=4`)
      - `GET /v1/tenants/{tenant}/principals/me`: **9** (`session_auth=1, credentials=1, principals=2, tenant_coord=1, other=4`)
      - `GET /v1/tenants/{tenant}/principals/{principal_id}/credentials?limit=50` (page 1 & page 2): **10** (`session_auth=1, credentials=2, principals=2, other=5`)
      - `GET /auth/browser/methods?tenant={tenant}`: **8** (`other=8`)
      - `GET /auth/browser/session`: **9** (`session_auth=1, credentials=1, principals=2, tenant_coord=1, other=4`)
    - Normal-planner `EXPLAIN`: `Index Scan` on `auth_api_keys_page`, **0** `Seq Scan`, **0** `Sort`.
  - **`FIND-003-7`:** Fixed `spa/routes/entry/WorkspacesVerifyPage.tsx` so continuation 5xx renders `<ProblemNotice>` + accessible `Retry` inside `<Proof>` children below retained page-1 workspaces rather than replacing the list via `Entry.issue`. Seeded 21 real workspaces (`disc-00..disc-20`) for `pager@example.test` in `identity_ui_e2e.rs` and verified real Mailpit discovery proof → real `POST /auth/browser/workspaces/verify` (20 items + real `next_cursor` + `wyrd_discovery` cookie) → 3 injected 503s on `GET /auth/browser/workspaces?cursor=*` (retaining page 1, `verifyPosts=1`) → manual `Retry` hitting the real Rust server and appending `disc-20` (21 total, zero duplicates, `verifyPosts=1`, `continuationAttempts=4`), plus real `RequestGate` cancellation of an in-flight `/auth/browser/methods` GET on navigation away (`arrivedCount=1`, `cancelledCount>=1`).
  - **`FIND-003-13, FIND-003-14, FIND-003-16, FIND-003-20`:** Updated `spa/router.tsx` (`beforeLoad` skips selected-session prefetch when `controller.activeTenant === params.tenantKey && controller.activeViewer && !controller.hidden`) and `spa/routes/tenant/TenantLayout.tsx` (`staleTime: Infinity` on `sessionQuery`, `enabled: validTenant && !hidden`, per-version deduplicated `reconcileSession` with `activeRef` teardown guard). Extended `app/lib/spa-recorder.ts` (`'module'` `.js` vs `'asset'` `.css`/fonts, `quietMs = 650`, `assertSessionBudget`, `assertIntervalsOverlap`), `spa/recorder.test.ts`, and `spa/query-lifecycle.test.ts` (mounted `QueryClient` `client.mount()` stale-return, `focusManager`/`onlineManager` zero reads, 1h `gcTime`, exact `250ms`/`500ms` backoff timers, memory-router `1 -> 1 -> 1 -> 1` same-tenant session reuse).
    - Measured live Chromium metrics (`TASK003_METRICS` on `fa923d1a9`):
      - **Cold Account:** `firstUsefulRenderMs=138ms`, `lastCompletedMs=95ms`, `settledMs=761ms`, `moduleCount=5`, `assetCount=5`, `sessionCount=1`, `productCount=4`, `waveCount=1` (lazy `AccountPage`/`TenantLayout` JS module overlaps selected-session request; all 4 product reads overlap in wave 1).
      - **Real cursor continuation (`limit=50` → remaining 5 exact IDs/names):** `settledMs=738ms`, `sessionCount=0`, `productCount=1`, `waveCount=1`.
      - **Warm Home → Account return:** `firstUsefulRenderMs=114ms`, `lastCompletedMs=43ms`, `settledMs=710ms`, `sessionCount=0`, `productCount=0`, `waveCount=0`.
      - **Confirmed credential mutation (Create key):** `sessionCount=0`, `productCount=2` (1 POST + 1 GET `/credentials`), zero `/principals/me`, `/auth/browser/methods`, or `/auth/browser/session` reads.
      - **Live negative controls:** extra product read, forbidden path, live serialized siblings, and `assertSessionBudget(0)` all throw on actual recorded browser traffic.
  - **`FIND-003-9` & `FIND-003-15`:** Replaced proxy transitions in `app/lib/account.integration.test.ts` with real causal transitions: `RequestGate` cancellation driven directly by local workspace switch (A → B while `/credentials` GET held, independent A tab keeps draft) and by sibling logout (while unrelated B stays authenticated); real Back navigation with held 503 session check installed *before* restoration (private profile hidden during hold, `>= 3` attempts, manual Retry recovery); same-key populated 403 credentials refusal evicting the normalized page-1 cache entry (proved by fresh GET on Home → Account return) while profile and session survive; same-tab same-user relogin late-response isolation (`lateTab` replaces its own `QueryClient` on `'login'` broadcast, loads real `markerKeyName` on second GET, and drops late-fulfilled first GET `'stale-should-never-appear'`); real Keycloak provider completion covering both same-viewer (`alice` → `alice`) and changed-viewer (`alice` → `bob`) sibling reconciliation (with 0 requests on unrelated `board-a` and 0 broadcasts on ordinary Home visit); confirmed expiry sibling reconciliation (`1..=2` session checks, zero loop — caught and fixed a 4-request duplicate-fetch bug in `TenantLayout.tsx`).
  - **`FIND-003-17`:** Configured and enabled fake Google and GitHub via `wiremock` + `/platform/social/providers/{google,github}` with independent `EXPECTED_SOCIAL_PROVIDERS = ["google", "github"]`, seeded dedicated mandatory-SSO tenant `board-sso-only` (`require_company_sso: true`, `password: false`), backdated both `expiredInvitationCode` (`wyrd.auth_user_invitations`) and `expiredResetCode` (`wyrd.auth_password_resets`), exercised both expired codes directly through `/t/board-a/signup` and `/t/board-a/reset`, and enforced fail-closed requirements for Mailpit and Keycloak/Dex fixtures in both `identity_ui_e2e.rs` and `account.integration.test.ts`.
  - **`FIND-003-19`:** Restored hard `56px` rail, `208px` initial sidebar, `48px` header, and `24px` status-line assertions (`account.integration.test.ts:215–230`), aligned `AccountPage.tsx` API keys table to the reference `Name / prefix` column layout with non-wrapping scopes (eliminating desktop clipping and mid-word scope wraps), disabled screenshot transition fade (`animations: 'disabled'`), and captured all **78** matrix entries (`6` studies × `13` states × `3` widths `1440×900`, `1280×800`, `390×844` × `2` themes `dark`/`light`, `max_overflow=0`, `consoleErrors=0`, unconditional `visual-summary.json`).
    - **Sanitized visual comparison against `changes/active/platform-console/design/new_style/`:**
      - `shells` (`account-populated` with active workspace switcher): matches 56px product rail, 208px collapsible/resizable sidebar, 48px topbar, 24px status bar, dark/light tokens, Inter 14px + IBM Plex Mono, and narrow 390px Radix dialog drawer; intentional deviation: sidebar shows `Home` and `Account` plus empty `No recent items` because TASK-004..011 product destinations and Recent population are out of scope.
      - `workspace-entry` (`available`, `disabled`, `unavailable`): centered single-column card with Wyrd mark, crisp focus rings, muted policy guidance on disabled discovery, and typed problem notice + Retry on 503; zero overflow at 390/1280/1440.
      - `workspace-login` (`default`, `failure`, `mandatory-sso`): matches advertised provider button ordering (`Continue with Google`, `Continue with GitHub`), password form hidden on `board-sso-only` mandatory SSO, and inline problem alert on wrong credentials.
      - `invitation` (`default`, `expired`) & `password-reset` (`default`): centered entry card with readable password policy hints, inline non-color alert banners on expired/refused codes, and back-to-sign-in link.
      - `account` (`populated`, `editor-modal`, `recovery`, `empty`): matches combined `Name / prefix` column, non-wrapping monospace scopes, active/revoked status pills with icon + text (non-color), opaque centered Radix modals (`Create personal API key`, `Update recovery email`), local horizontal table scroll at 390px without document overflow, and clean empty-state card; intentional deviation: profile/password/recovery/session sections stack in a single `max-w-[1120px]` column rather than the two-column top cards in the static mock so every control remains cleanly aligned across 1280/1440/390 without crowding.
- **Exact R2 verification commands and results (executed against `fa923d1a9025153e0fd02ca10b3d6a74b40ae849`, plus unchanged-build-owner `verify:spa-rebuild` on `0f445fe92`):**
  - Clean release bundle in disposable detached worktree at `fa923d1a9` (verified absent `dist-spa/` and `packages/ui/dist/`): `mise exec -- scripts/build.sh bundle` → **PASS** (`wyrd-server 0.4.2`, `release/wyrd-server` 445M, `release/ui/package.json` + Node smoke imports passed; disposable worktree and target removed cleanly).
  - Standalone SPA + required server binary build on `fa923d1a9`: `mise run ui:build:spa && WYRD_REQUIRE_SPA=1 mise exec -- cargo build --locked -p wyrd-server --bin wyrd-server` → **PASS** (`1m 54s`).
  - Isolated same-path rebuild (`scripts` tree `b5294ab74e61e1b9108cebcd8734c75e63b5dfec`, unchanged across `0f445fe92..fa923d1a9`): `mise run verify:spa-rebuild` → **PASS** (`VERIFIED ISOLATED SAME-PATH SPA REBUILD: /assets/index-9eee1c4f.js "721d12a1d62024864858458b1f4bda2f" -> /assets/index-b49b5dcf.js "c11004b25332573c0037b0567b4d1e05"`, `BEFORE_MTIME=1797715295 AFTER_MTIME=1797715295`, `ZERO_CALLER_MUTATION=OK`).
  - Workspace & UI gates (`399d2834f`, identical Rust/TS production code; `tsc --noEmit` re-verified on `fa923d1a9`):
    - `mise run fmt:check && mise run check:deps && mise run lints && CI=true mise run ui:check && mise run ui:build:spa && mise exec -- bash -n scripts/build.sh && mise exec -- bash -n scripts/checks/verify-spa-rebuild.sh && mise exec -- git diff --check -- crates/ scripts/ mise.toml` → **PASS** (workspace clippy 0 warnings; `ui:check` **54/54** test files, **328/328** tests passed).
    - `WYRD_REQUIRE_SPA=1 mise exec -- cargo nextest run --locked -p wyrd-server --lib --no-fail-fast -E 'test(/http::spa::tests::/)'` → **4/4 PASS**.
    - `mise exec -- cargo nextest run --locked -p wyrd-testing --lib -E 'test(/request_gate::tests::/)'` → **PASS**.
  - Managed Postgres (`scripts/postgres/with-test-postgres.sh -- bash -c '...'`):
    - `WYRD_REQUIRE_SPA=1 mise exec -- cargo nextest run --locked -p wyrd-server --test integration --no-capture --no-fail-fast -E "test(=pg_browser_sessions::console_account_read_budget_and_zero_bifrost)"` → **1/1 PASS** (`2.760s`).
    - `pnpm --dir crates/wyrd/wyrd-server/wyrd-ui build && WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run app/lib/server/production-host.integration.test.ts` on `fa923d1a9` → **1/1 PASS**.
    - `WYRD_REQUIRE_SPA=1 WYRD_UI_BOARD_SUITE=account WYRD_KEYCLOAK_ISSUER=http://localhost:8180/realms/wyrd-test WYRD_DEX_ISSUER=http://localhost:5556 scripts/identity/with-identity-providers.sh -- mise exec -- cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all --no-capture --no-fail-fast -E "test(=identity_ui_e2e::board_ui_journey)"` on `fa923d1a9` → **1/1 PASS** (`53.518s`; `app/lib/account.integration.test.ts` **10/10 PASS** in `36.73s`; **78/78** visual entries, 0 overflow, 0 console errors).
