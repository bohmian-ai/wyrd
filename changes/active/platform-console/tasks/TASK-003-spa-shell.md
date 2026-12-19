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
