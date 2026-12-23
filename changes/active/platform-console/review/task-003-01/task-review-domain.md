# TASK-003 — Domain review

## Boundary & Subject Reviewed

**Stage 1 independent discovery · `domain-rev` · `task-003-01`**

| Subject | Identity |
|---|---|
| Repository | `/Users/stevenforrester/Documents/GitHub/wyrd` |
| Base | `843fad2544f2a46d2985239cdc0ee0a676304418` |
| Candidate | `c2afaab98c2096e02f17ac2dc46a1d09dc6ef847` |
| Tested revision | `cd68f55c93707503ebabcc3409458bf8ea755df2` |
| Contract | SPEC-platform-console revision 4, TASK-003 |
| Boundary | Tenancy, authentication, session lifecycle, cache disposal, static hosting and associated execution evidence |

The candidate and tested revision have identical `crates`, `scripts` and `mise.toml` identities matching the supplied hashes. Their only difference is the TASK-003 evidence record. The candidate remained unchanged during inspection.

I reviewed the committed diff, governing requirements, UI architecture, security posture, production consumers and test assertions. Execution results below refer to the recorded candidate runs. I did not independently rerun them.

The consolidated authentication owners are `wyrd-auth/src/authority.rs` and `wyrd-server/src/http/middleware/authenticate.rs`. I followed those actual owners through the HTTP, permission catalog and gRPC consumers.

**Discovery result — blocking candidates identified.** These are proposed findings for independent validation, without a final acceptance verdict.

## Boundary Coverage Summary

Paths below are relative to `crates/wyrd/wyrd-server/` unless otherwise identified. `UI/` denotes `wyrd-ui/`.

| Invariant / Requirement | Location | Actual Proof | Status |
|---|---|---|---|
| RT-1 explicit anonymous document routes and OpenAPI separation | `src/http/router.rs:213–226`, `src/http/spa.rs:55–83` | Explicit route inventory mounted outside protected API and OpenAPI composition. Recorded deep-link and live-route-inventory runs passed. | PASS |
| RT-1 HTML revalidation, asset caching and anonymous delivery | `src/http/spa.rs:91–200`, `build.rs:107–158,380–390` | Embedded bytes, quoted ETags, conditional responses, `nosniff`, anonymous document and immutable asset assertions in `pg_router_smoke.rs:2570–2657,2716–2794`. | PASS |
| RT-1 asset misses, invalid tenant syntax and API failures | `src/http/spa.rs:113–158,203–215`, `src/http/router.rs:160` | Static-owner tests and composed-router negative assertions in `pg_router_smoke.rs:2534–2562,2666–2707`. | PASS |
| Reserved tenant keys | `src/http/spa.rs:146`, `crates/wyrd-spec/src/ids.rs:541–557` | The validator enforces syntax. The purported reserved-key test supplies malformed slugs. No separate reserved-key vocabulary was established by the reviewed authority. | UNRESOLVED |
| Private session and API cache directives | `src/auth/oauth.rs:142–151`, `src/http/middleware/authenticate.rs:346–352` | Both emit `no-store` alone. The approved UI architecture specifies `private, no-store`. | FAIL |
| RT-4 verified tenant binding | `wyrd-auth/src/authority.rs:930–945`, `src/http/middleware/authenticate.rs:325–340`, `src/components/principals/access.rs:90–110` | Verified tenant determines the canonical route. Two-workspace catalog test checks mislabeled cookies, missing selectors and ambiguity. | PASS |
| RT-4 bearer precedence and cookie selection | `src/http/middleware/authenticate.rs:90–168`, `src/auth/browser.rs:96–131` | Explicit token precedes cookie selection. `pg_browser_sessions.rs:2675–2984` exercises enumeration, duplicate rejection, bearer precedence and selected logout. | PASS |
| RT-4 mutation Origin, platform isolation and audit attribution | `src/http/middleware/authenticate.rs:179–214`, `tests/integration/pg_browser_sessions.rs:676–921` | Relevant existing integration assertions are present. The TASK-003 execution filter omits that journey following middleware consolidation. | UNRESOLVED |
| Origin validation consolidation | `crates/wyrd-spec/src/auth/browser.rs:416–443`, `src/config.rs:2980–2983`, `crates/shared/wyrd-client/src/transport/credential.rs:108–118` | Both callers use the shared HTTP-origin predicate. The candidate records no execution of its new Rust unit test. | UNRESOLVED |
| RT-4 session-owned QueryClient and private loader data | `UI/spa/lib/session.ts:225–240`, `UI/spa/main.tsx:21–35`, `UI/spa/router.tsx:139–144` | Cancellation precedes cache clearing and replacement. Loader returns `null`. Controller and keyed-provider tests exercise replacement. | PASS |
| RT-4 cross-tab notification payload | `UI/spa/lib/session.ts:90–105,189–194,250–263` | Sender constructs tenant, event and nonce only. Receiver validates fields and filters unrelated tenants. Real sibling logout is exercised. | PASS |
| RT-4 notification completeness | `UI/spa/routes/tenant/{LoginPage,InvitationPage,ResetPage}.tsx`, `TenantLayout.tsx:79–85` | Password login broadcasts. Provider completion and successful password reset lack corresponding notification wiring. | FAIL |
| RT-4 confirmed expiry versus operation refusal | `UI/spa/lib/problems.ts:59–71`, `UI/spa/routes/tenant/AccountPage.tsx:226–247` | Password-change API distinguishes two 401 reasons. Browser treats both as expired sessions. | FAIL |
| RT-4 restored-page reconciliation | `UI/spa/routes/tenant/TenantLayout.tsx:119–145` | Synthetic `pageshow` checks a successful response. No delayed real Back restoration or unavailable-then-retry recovery is established. | FAIL |
| RT-4 resource-only eviction | `UI/spa/routes/tenant/AccountPage.tsx:104–123`, `UI/spa/lib/session.ts:243–247` | Unit test observes targeted removal. Chromium receives a cold 403 and retains the profile. Eviction of previously populated data remains unproved. | UNRESOLVED |
| RT-4/AC-P freshness, retries and cancellation | `UI/spa/lib/query.ts:9–61`, `UI/spa/spa.test.ts:15–65` | Configuration and predicate assertions exist. Required runtime observations of retention, retry timing, cancellation and recovery are incomplete. | UNRESOLVED |
| RT-5 viewer/workspace separation and Recent | `UI/spa/lib/session.ts:225–240,266–270` | Controller clears Recent and browser checks empty Recent. No populated Account transition with outstanding work is demonstrated. | UNRESOLVED |
| RT-6 personal key disclosure | `UI/spa/routes/tenant/AccountPage.tsx:72–102,174–190,434` | Ephemeral component state, dismissal handler and keyed remount. Browser checks creation, reload, URL, storage and revocation. Transition and bounds assertions are incomplete. | UNRESOLVED |
| RT-6 same-origin navigation and theme initialization | `UI/app/lib/tenant-navigation.ts:7–20`, `UI/app/lib/theme.ts:8–43`, `UI/vite.spa.config.ts:15–22` | Origin and tenant-prefix checks, external pasted URL journey, synchronous theme injection and both-mode browser checks. | PASS |
| RT-6/AC-1 migrated human access journeys | `UI/app/lib/account.integration.test.ts:294–339`, `tests/integration/identity_ui_e2e.rs:1372–1410` | The five Account cases include route headings and password login. Full migrated invitation, signup, recovery, discovery and SSO behavior remains unproved. | UNRESOLVED |

No additional or moved PostgreSQL, Scribe, object-storage or Vault wait was identified in the reviewed authentication consolidation. `require_route` retains the existing authority route lookup and cache behavior.

## Proposed Findings

### DOM-1 — Incorrectly treating a rejected password as session expiry

**Classification:** `INCORRECT`  
**Authority:** RT-4, RT-6, `architecture/wyrd-security-posture.md:669–685`.

**Locations**

- `UI/spa/lib/problems.ts:59–61`
- `UI/spa/routes/tenant/AccountPage.tsx:125–134,226–247`
- `src/auth/browser.rs:690–708`
- `tests/integration/pg_browser_sessions.rs:1243–1265`

**Starting conditions and trigger**

A signed-in password user opens Change password and submits an incorrect current password with an otherwise valid replacement.

**Expected**

The Account page reports the rejected password and allows another attempt. The valid session, unrelated queries and sibling tabs remain intact.

**Actual**

Rust explicitly distinguishes `WYRD_AUTH_401_PASSWORD_INVALID` from `WYRD_AUTH_401_INVALID_TOKEN`. The SPA classifies every 401 as `unauthenticated`. Password change consequently invokes `handleExpired()`, discards the client, broadcasts expiry and redirects to login.

The existing Rust journey demonstrates that the same session can successfully retry following the rejected password.

**Consequence**

An ordinary password typo interrupts a valid session and unnecessarily resets other tabs.

**Smallest testable correction**

Distinguish the password operation's invalid-current-password refusal from confirmed session expiry using the existing stable error code. Exercise both responses through the real Account form. Verify that only actual expiry tears down the session.

### DOM-2 — Missing cross-tab notification on authentication transitions

**Classification:** `MISSING`  
**Authority:** RT-4, RT-6, UI architecture lines 308–319.

**Locations**

- `UI/spa/routes/tenant/LoginPage.tsx:79–87`
- `UI/spa/routes/tenant/InvitationPage.tsx:55–63`
- `UI/spa/routes/tenant/ResetPage.tsx:78–82`
- `UI/spa/routes/tenant/TenantLayout.tsx:68–85,128–136`
- `src/components/auth/routes.rs:550–563`
- `UI/spa/lib/session.ts:189–194,250–263`

**Starting conditions and trigger**

One tab displays authenticated Account data. Another tab completes a provider login for the same workspace or successfully resets the local password.

**Expected**

The initiating browser notifies sibling tabs of the confirmed session transition. Affected tabs hide old data, discard prior state and reconcile the selected workspace. Unrelated workspaces remain unaffected.

**Actual**

Password login and password invitation acceptance explicitly broadcast. Provider login navigates away and Rust returns to the fixed tenant destination. The destination's initial identity binding emits no session-change notification.

Successful password reset navigates directly to login without notifying other tabs, despite advancing the password revision and ending local sessions. Selected-session expiry paths also explicitly suppress broadcasting.

**Consequence**

An already-open tab can continue displaying the previous viewer's Account information or one-time key after a known authentication transition.

This differs from the approved exception for a missed notification or undetected silent revocation. These paths lack a notification producer.

**Smallest testable correction**

Connect confirmed provider completion, password reset and locally detected expiry to the existing tenant-scoped notification lifecycle. Preserve fixed provider redirects and suppress notification loops.

Prove the result using two tabs, including a changed viewer, same-user login and an unaffected workspace.

### DOM-3 — Restored Account can remain hidden after a successful manual retry

**Classification:** `INCORRECT`  
**Authority:** RT-4, AC-I, UI architecture lines 308–313.

**Locations**

- `UI/spa/routes/tenant/TenantLayout.tsx:67–71,87–89,119–145,214–236`
- `UI/spa/lib/session.ts:197–218`

**Starting conditions and trigger**

A normally loaded Account has controller version zero and an authenticated viewer. Restore the document from browser history. Let session reconciliation exhaust transient failures, then restore availability and click Retry.

**Expected**

Private content stays hidden during failure. Successful confirmation of the same tenant and viewer reveals Account again.

**Actual**

The persisted `pageshow` handler sets `hidden` and leaves it set after failure. Retry calls `sessionQuery.refetch()` without completing the restoration lifecycle.

When the response returns the same tenant and principal, the identity-binding effect's dependencies remain unchanged. The separate reconciliation effect explicitly excludes version zero. Neither path clears `hidden`.

**Consequence**

A recovered session can remain on “Checking session…” until a full reload.

**Smallest testable correction**

Use the existing reconciliation owner for both initial restoration and manual recovery. Reveal only after a successful selected-session confirmation.

Test persisted restoration with delayed failures followed by a successful same-viewer retry, checking both hidden content and eventual recovery.

### DOM-4 — Private response directives differ from the approved runtime design

**Classification:** `INCORRECT`  
**Authority:** RT-1, TASK-003 acceptance 1, `design/ui-architecture.md:267–271`.

**Locations**

- `src/http/middleware/authenticate.rs:346–352`
- `src/auth/browser.rs:209–219,476–516`
- `src/auth/oauth.rs:142–151`
- `tests/integration/pg_browser_sessions.rs:2730–2737`
- `tests/integration/pg_router_smoke.rs:2695–2704,3283`

**Starting conditions and trigger**

Request authenticated session metadata or an authenticated tenant API response.

**Expected**

The approved runtime design specifies `Cache-Control: private, no-store` for these responses.

**Actual**

The protected edge supplies `no-store`. The browser session owner also supplies `no-store` through its shared response helper. Existing assertions either require that exact value or check only for the `no-store` directive.

**Consequence**

The delivered header differs from the explicit runtime design. The existing `no-store` directive still prohibits storage. This finding does not establish that private data was cached.

**Smallest testable correction**

Apply both directives at the existing response owners for the affected session and authenticated API surfaces. Preserve unrelated protocol-specific policies. Assert both directives on successful and refused responses without depending on their order.

### DOM-5 — Identity-transition isolation and cancellation lack end-to-end proof

**Classification:** `EVIDENCE_GAP`  
**Authority:** RT-4, RT-5, AC-P, AC-1, TASK-003 lines 63–69 and 100–104.

**Locations**

- `UI/app/lib/account.integration.test.ts:341–395`
- `UI/spa/spa.test.ts:84–113`
- `UI/spa/primitives.dom.test.tsx:71–104`
- `tests/integration/identity_ui_e2e.rs:1384–1405`

**Starting conditions and trigger**

Start with populated Account data and a delayed private read. Switch workspace, sign out from another tab, restore Back and sign in again as the same user.

**Expected**

Observe cancellation at the server, absence of the previous private DOM and Recent, disposal of the old cache, and rejection of late results. Verify the switched workspace's selected identity, canonical Home URL and direct Account visit.

**Missing proof**

- The Rust fixture seeds two workspaces. Every Account browser case uses `fixture.tenants[0]`.
- The logout case observes navigation to login without holding a populated response across the transition.
- Restoration dispatches a synthetic `pageshow` and observes HTTP 200. It never traverses Back or inspects visibility during reconciliation.
- The keyed-provider test manually replaces a populated sample client. It exercises observer rebinding without an outstanding request.
- The refusal case reloads before returning 403, so it never demonstrates removal of previously authorized credentials.
- No test observes server-side cancellation or a late response arriving after same-user relogin.

**Consequence**

The recorded five successful browser cases cannot establish the central isolation guarantee of TASK-003.

**Smallest testable correction**

Extend the existing Rust-origin Account fixture with a controllable delayed read and observable server cancellation. Exercise the four required transitions, use distinct seeded identities and verify the new cache and rendered result after releasing prior work.

Include a previously populated resource followed by refusal. Preserve the explicit TASK-004 deferral for populated Recent and Metrics.

### DOM-6 — Runtime cache and retry guarantees are asserted primarily as configuration

**Classification:** `EVIDENCE_GAP`  
**Authority:** RT-4, AC-P, AC-I, TASK-003 lines 100–104.

**Locations**

- `UI/spa/spa.test.ts:15–65`
- `UI/spa/lib/query.ts:9–61`
- `UI/spa/lib/queries.ts:29–88`
- `UI/app/lib/account.integration.test.ts:98–235`

**Starting conditions and trigger**

Navigate with a live session while Account reads are pending, fresh, stale and inactive. Deliver transient and terminal failures through available reads.

**Expected**

Observe request coalescing, fresh reuse, stale background refresh, retention expiry, bounded retries with backoff, manual recovery and zero focus/reconnect work. Verify the selected-session request overlaps the route import.

**Missing proof**

The unit tests compare configuration values and call the retry predicate directly. The browser journey establishes the four-request barrier and initial request counts, but does not observe the cache lifecycle or actual retry sequence.

The four-request barrier does not establish session/import overlap. Pagination injects a cursor and fulfills the second page with an empty synthetic result.

**Consequence**

A browser lifecycle that duplicates requests, retries incorrectly or fails to reuse retained data could pass the recorded assertions.

**Smallest testable correction**

Exercise the actual shared QueryClient and migrated Account operations with controlled time, request observation and deliberate transient failures. Record attempts through settlement, including cancellation. Verify a real populated credential page and cursor result.

Keep typed POST and Metrics-specific observations with TASK-004.

### DOM-7 — Migrated human access journeys stop at route availability

**Classification:** `EVIDENCE_GAP`  
**Authority:** RT-6, AC-1, TASK-003 acceptance 3.

**Locations**

- `UI/app/lib/account.integration.test.ts:294–325`
- `tests/integration/identity_ui_e2e.rs:1372–1424`
- `UI/spa/routes/tenant/LoginPage.tsx:137–180`
- `UI/spa/routes/tenant/InvitationPage.tsx:23–63`
- `UI/spa/routes/tenant/ResetPage.tsx:32–82`

**Starting conditions and trigger**

A visitor uses the migrated Rust-hosted SPA to discover a workspace, accept an invitation, complete signup, recover access or follow mandatory company SSO.

**Expected**

The browser completes the approved human journeys against the TASK-002 operations, preserving provider ordering, browser-bound proofs, generic discovery, recovery availability and fixed redirects.

**Missing proof**

The recorded SPA entry case checks pasted-URL navigation, absence of a login-key string and headings for five routes. It does not submit the corresponding forms or verify their effects.

The existing identity harness contains broader journeys, but the recorded Account selection executes the five Account cases. Earlier host coverage cannot establish the behavior of the migrated React components.

**Consequence**

Incorrect request bodies, provider ordering, proof handling, recovery behavior or completion redirects could ship with all recorded Account tests green.

**Smallest testable correction**

Port and execute the existing relevant identity assertions through the bound Rust origin. Cover successful and expired invitations, advertised methods and mandatory SSO, browser-bound discovery and contact proof, recovery with and without mail, and return to sign-in without automatic authentication.

### DOM-8 — Personal key lifetime and one-time disclosure assertions are incomplete

**Classification:** `EVIDENCE_GAP`  
**Authority:** RT-4, RT-6, TASK-003 acceptance 2–3.

**Locations**

- `UI/app/lib/account.integration.test.ts:241–291`
- `UI/spa/routes/tenant/AccountPage.tsx:72–102,145–190,434`
- `UI/app/lib/account.ts:8–23`

**Starting conditions and trigger**

Create a personal key with omitted scopes, boundary lifetimes and invalid lifetimes. Leave a newly issued key visible during dismissal or an identity transition.

**Expected**

Only explicit scopes and valid 1–365-day lifetimes are accepted. The default is 30 days. The secret disappears on dismissal, logout, expiry or switch and never enters remote caches, persisted storage, URL or history.

**Missing proof**

The browser checks initial input attributes and unchecked permissions, then creates one default-lifetime key with a selected scope. It checks reload, URL, local/session storage and revocation.

It does not submit invalid scopes or lifetime values, inspect the accepted lifetime and permission ceiling, dismiss the secret or exercise identity changes while disclosure is open.

**Consequence**

The test would pass if controls advertised correct bounds while submitting incorrect values, or if transition-specific disclosure cleanup failed.

**Smallest testable correction**

Extend the existing key journey with rejected and accepted boundary submissions, inspect the resulting credential metadata and exercise dismissal and transition cleanup. Keep secret values out of test diagnostics and persisted captures.

### DOM-9 — Consolidated authentication boundaries lack complete candidate execution evidence

**Classification:** `EVIDENCE_GAP`  
**Authority:** RT-4, TASK-003 acceptance 1–2, repository journey-test requirements.

**Locations**

- `tests/integration/pg_browser_sessions.rs:676–921,2675–2984`
- `tests/integration/pg_router_smoke.rs:3243–3373`
- `crates/wyrd-spec/src/auth/browser.rs:429–443`
- `changes/active/platform-console/tasks/TASK-003-spa-shell.md:135–142`

**Starting conditions and trigger**

Run the candidate after consolidation of tenant-route comparison, catalog selection, origin validation and SPA router registration.

**Expected**

Candidate execution evidence establishes the changed authentication and static-host boundaries, including exact mutation Origin, platform separation, audit attribution, authenticated API and streaming responses, and shared origin validation.

**Missing proof**

The recorded Rust integration selection includes the shared catalog journey, four principal-role cases, four SPA router cases, OpenAPI inventory and the Account harness.

The broader existing `browser_session_requests_enforce_origin_and_bearer_precedence` and `console_private_responses` journeys are absent from that selection. The new origin predicate's unit test is outside the recorded SPA-only Rust unit filter.

The predecessor records demonstrate earlier executions. They do not independently exercise the consolidated candidate.

**Consequence**

The changed shared authentication consumers and composed routing boundary have incomplete regression evidence.

**Smallest testable correction**

Run the existing focused authentication, private-response, platform isolation and origin-validation cases against the corrected immutable candidate. Retain their revision, exact filters and results. Reuse existing assertions wherever they already exercise the required boundary.

---

**Verification limit:** The workspace is read-only, so I could not create `changes/active/platform-console/review/task-003-01/task-review-domain.md`. This response contains the report for that path. No source or review artifacts were modified.