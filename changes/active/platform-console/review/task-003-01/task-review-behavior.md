# TASK-003 · Stage 1 behavior review

## Scope & Subject Reviewed

| Field | Reviewed subject |
|---|---|
| Reviewer | `behavior-rev` |
| Round | `task-003-01` |
| Repository | `/Users/stevenforrester/Documents/GitHub/wyrd` |
| Base | `843fad2544f2a46d2985239cdc0ee0a676304418` |
| Candidate | `c2afaab98c2096e02f17ac2dc46a1d09dc6ef847` |
| Verification revision | `cd68f55c93707503ebabcc3409458bf8ea755df2` |
| Contract | SPEC-platform-console, approved revision 4 |
| Task | `TASK-003-spa-shell.md`, sections 1–3 |

**Discovery result — implementation defects and material evidence gaps require independent validation.**

The candidate and verification revision have identical `crates`, `scripts` and `mise.toml` object hashes. The working tree remained clean. The cumulative diff contains 98 changed files. I treated the duplication audit and proposed TASK-003B as supporting records without extending the approved contract.

I inspected the production owners, consumers, browser journeys, Rust assertions and recorded verification evidence. This was a static discovery review. The read-only workspace prevented executing builds, rerunning tests and writing the requested report file. Recorded execution results are attributed to the implementer.

The intended report path is `changes/active/platform-console/review/task-003-01/task-review-behavior.md`.

### Authority

- `AGENTS.md`
- `.agents/skills/wyrd-task-review/SKILL.md`
- `agent_docs/maintainer-style.md`
- `changes/spec-driven-development.md`
- `TESTING.md`
- `architecture/wyrd-security-posture.md`
- `changes/active/platform-console/spec.md`, revision 4
- `changes/active/platform-console/tasks/TASK-003-spa-shell.md`
- `changes/active/platform-console/acceptance.md`
- `changes/active/platform-console/design/ui-architecture.md`, agreed production runtime, HTTP caching, startup, identity lifecycle, freshness, retention and retries
- `changes/active/platform-console/design/new_style/account/review.md`
- `changes/active/platform-console/design/new_style/review.md`, Type and color

### Location conventions

The following prefixes shorten source references throughout this report.

| Prefix | Repository path |
|---|---|
| `S/` | `crates/wyrd/wyrd-server/` |
| `UI/` | `crates/wyrd/wyrd-server/wyrd-ui/` |
| `T/` | `crates/wyrd/wyrd-server/tests/integration/` |
| `C/` | `changes/active/platform-console/` |

## Requirement & Scenario Coverage Matrix

`PASS` applies to the specific observation in that row. `FAIL` indicates a source-backed implementation defect. `UNRESOLVED` indicates inadequate proof or an incomplete verification boundary.

### 1. Open a protected Account link

| Requirement / Scenario | Implementation | Actual assertions / evidence | Status |
|---|---|---|---|
| RT-1 · Separate SPA build | `UI/vite.spa.config.ts:1–46`, `UI/tsconfig.spa.json:1–26`, `UI/package.json:7–14` | Separate browser root, React and Tailwind plugins, split hashed output. SPA source audit and recorded bundle search exclude legacy runtime imports. | PASS |
| RT-1 · Clean production build | `scripts/build.sh:44–49`, `mise.toml:1388–1391`, `UI/spa/lib/session.ts:6` | The SPA depends on a generated workspace package artifact that the standalone build does not produce. BEH-1. | FAIL |
| RT-1 · Clean server-only development | `S/build.rs:77–90`, `S/src/http/spa.rs:91–99` | Generator tests exercise missing optional output, required output refusal and unembedded HTTP behavior. | PASS |
| RT-1 · Stale local output | `S/build.rs:181–206,455–502` | Synthetic file and directory changes are exercised. Actual imported inputs and deletion of individually tracked files remain uncovered. BEH-2. | FAIL |
| RT-1 · Changed asset reaches served binary | `S/src/http/spa.rs:686–769` | Real Vite builds produce different URLs and bytes. The test reads disk and generated Rust source without compiling or serving either result. BEH-3. | UNRESOLVED |
| RT-1 · Explicit document route parity | `S/src/http/spa.rs:55–83`, `UI/spa/router.tsx:56–218` | Direct inventory comparison confirms matching entry, tenant, Account and placeholder routes. No wildcard document fallback. | PASS |
| RT-1 · Anonymous deep link | `S/src/http/router.rs:223–227`, `T/pg_router_smoke.rs:2569–2657` | Real router asserts anonymous HTML, caching, no cookie creation, fingerprinted script and nonempty asset body. | PASS |
| RT-1 · GET, HEAD, ETag, 304 | `S/src/http/spa.rs:91–200,301–449`, `T/pg_router_smoke.rs:2716 onward` | Conditional requests, body suppression, cache headers, ETags and immutable asset behavior are directly exercised. | PASS |
| RT-1 · Missing asset and unknown API | `S/src/http/spa.rs:113–125,452–510`, `T/pg_router_smoke.rs:2533–2562` | Actual missing asset and unknown API responses remain non-HTML. | PASS |
| RT-1, AC-1 · Private responses, callbacks and streams | `T/pg_router_smoke.rs:2666–2708` | Checks content type and `no-store` on unauthenticated requests. No successful private payload, live callback or stream body is established by this test. BEH-4. | UNRESOLVED |
| RT-1 · Missing lazy chunk with unsaved work | `UI/spa/router.tsx:24–45,154–194`, `UI/spa/components/PreloadErrorBanner.tsx:12–44` | Browser journey proves the special placeholder import preserves a sidebar filter. Other lazy route imports lack that guard. BEH-5. | FAIL |
| RT-4 · Real Rust-origin sign-in | `T/identity_ui_e2e.rs:1204–1235,1372–1410`, `UI/app/lib/account.integration.test.ts:15–43` | Direct Account navigation, password authentication, seeded tenant and username, rendered profile and exactly one profile request. | PASS |
| READ-1/3, PERF-1 · Cold request count and parallel starts | `UI/spa/routes/tenant/AccountPage.tsx:57–70`, `UI/app/lib/account.integration.test.ts:145–215` | Fresh tab, established cookie and four-request barrier establish concurrent browser request starts and expected endpoint counts. | PASS |
| READ-1/3, AC-P · Seeded credential result and cursor-only paging | `UI/app/lib/account.integration.test.ts:170–192,217–225` | Injected cursor and fabricated empty next page bypass actual server pagination. BEH-6. | UNRESOLVED |
| READ-3, DATA-1, AC-P · Zero Bifrost and bounded underlying work | `UI/app/lib/account.integration.test.ts:147–149,204–215` | URL filtering cannot observe underlying SQL or Oracle submissions. No independently seeded credential population or positive probe control. BEH-7. | UNRESOLVED |
| RT-1 · Legacy harness containment | `T/identity_ui_e2e.rs:1274–1410`, `UI/app/lib/board-test-support.ts:181–253` | Separate Account and mixed-board branches retain their respective hosts. Recorded production-host test exercises legacy delivery. | PASS |

### 2. Switch identities without stale results

| Requirement / Scenario | Implementation | Actual assertions / evidence | Status |
|---|---|---|---|
| RT-4 · Cookie ambiguity and bearer precedence | `S/src/http/middleware/authenticate.rs:100–205`, `T/pg_browser_sessions.rs:2675 onward` | Recorded selected test exercises two tenants, enumeration, selected metadata, catalog scope, duplicate cookies, bearer precedence and selective logout. | PASS |
| RT-4, DATA-1 · Platform isolation and mutation Origin | `S/src/http/middleware/authenticate.rs:177 onward`, `T/pg_browser_sessions.rs:676 onward` | Existing dedicated coverage is identifiable. The candidate’s recorded focused selection omits that case. BEH-8. | UNRESOLVED |
| RT-4 · One session-owned QueryClient | `UI/spa/main.tsx:19–40`, `UI/spa/lib/session.ts:225–240` | Controller unit test checks replacement, cache removal and Recent clearing. DOM test verifies keyed provider rebinding. | PASS |
| RT-4, PERF-1 · Session and chunk overlap | `UI/spa/router.tsx:134–145`, `UI/spa/lib/queries.ts:28–44` | Loader prefetch exists. Browser recorder excludes module requests, so overlap and live-navigation reuse are unobserved. BEH-9. | UNRESOLVED |
| RT-4 · No private Router loader result | `UI/spa/router.tsx:137–144` | Loader initiates Query prefetch and returns `null`. | PASS |
| RT-4 · Freshness and retention constants | `UI/spa/lib/query.ts:8–17`, `UI/spa/spa.test.ts:15–30` | Exact tier values, disabled focus/reconnect refresh and disabled mutation retries are asserted. | PASS |
| RT-4, PERF-1, AC-P · Pending, fresh and stale behavior | `UI/spa/lib/queries.ts:47–89`, `UI/spa/spa.test.ts:15–51` | Constants and policy functions are tested. No observed pending rerender, fresh return, retained stale refresh or expiration behavior. BEH-9. | UNRESOLVED |
| RT-4, AC-I · Retry behavior | `UI/spa/lib/query.ts:23–60`, `UI/spa/routes/entry/SignupWorkspacePage.tsx:57–67` | Pure retry classification is covered. Some entry reads bypass the shared policy and exhausted methods reads lack manual recovery. BEH-10. | FAIL |
| RT-4 · Differentiate expired session from rejected password | `UI/spa/lib/problems.ts:59–60`, `UI/spa/routes/tenant/AccountPage.tsx:226–247` | Every 401 becomes session expiry, including a wrong current password. BEH-11. | FAIL |
| RT-4, READ-2 · Resource-only refusal | `UI/spa/routes/tenant/AccountPage.tsx:104–123`, `UI/app/lib/account.integration.test.ts:353–365` | A cold mocked credentials 403 leaves the profile visible. Unit test independently removes a populated query. No live populated-result refusal is exercised. BEH-12. | UNRESOLVED |
| RT-4 · Cross-tab logout | `UI/spa/lib/session.ts:189–194,249–264`, `UI/app/lib/account.integration.test.ts:386–392` | Real sibling logout ends with both tabs at login. | PASS |
| RT-4 · Cross-tab login and password reset | `UI/spa/routes/tenant/LoginPage.tsx:79–87`, `UI/spa/routes/tenant/ResetPage.tsx:68–82`, `S/src/auth/browser.rs:354–368` | Password login broadcasts. Provider completion and successful reset lack equivalent notification. BEH-13. | FAIL |
| RT-4/6 · Independent workspace tabs | `UI/spa/routes/tenant/AccountPage.tsx:250–267`, `UI/spa/lib/session.ts:189–194` | A local workspace switch broadcasts a reset to other tabs still using the source tenant. BEH-14. | FAIL |
| RT-4, AC-1 · Back restoration and same-user relogin | `UI/spa/routes/tenant/TenantLayout.tsx:119–145`, `UI/app/lib/account.integration.test.ts:367–384` | Synthetic `pageshow` and eventual profile visibility establish a recheck. No actual Back, held recheck, same-user relogin or stale-content observation. BEH-12. | UNRESOLVED |
| RT-4, PERF-1 · Cancellation through the server | `UI/spa/lib/session.ts:56–86,225–235` | Query signals reach fetch and teardown calls cancellation. No delayed real Account response or server cancellation observation. BEH-12. | UNRESOLVED |
| RT-4 · Remote storage exclusion | `UI/spa/lib/session.ts:249–264`, `UI/spa/lib/theme.ts:14–54`, `UI/app/lib/account.integration.test.ts:227–233,272–281` | Browser checks preference keys, empty session storage and absence of issued secret after reload. Source confines remote results to memory. | PASS |
| AC-P · Recorder validity and whole-interaction measurement | `UI/app/lib/spa-recorder.ts:39–138`, `UI/spa/recorder.test.ts:5–32` | Synthetic intervals exercise grouping. No live failure controls, first-useful-render measurement or verified final settlement. BEH-15. | UNRESOLVED |

### 3. Navigate and manage a human account

| Requirement / Scenario | Implementation | Actual assertions / evidence | Status |
|---|---|---|---|
| RT-5, VIS-1 · Typography and geometry | `UI/spa/main.tsx:6–14`, `UI/app/app.css:1–45`, `UI/spa/components/WorkspaceShell.tsx:304–456` | Browser loads all three font families, checks Inter 14px and measures 56/208/48/24 geometry. | PASS |
| RT-5 · Eight products, sidebar search, resize and collapse | `UI/spa/components/WorkspaceShell.tsx:50–81,139–184`, `UI/app/lib/account.integration.test.ts:59–89,109–143` | Eight accessible link names, keyboard resize, filtered sidebar, collapse and expansion are exercised. | PASS |
| RT-5 · Narrow keyboard navigation | `UI/spa/components/WorkspaceShell.tsx:112–121,344–370` | Hand-built modal drawer lacks focus transfer, containment and restoration. The browser test checks only expanded state. BEH-16. | FAIL |
| RT-5, VIS-1, AC-1 · Visual fidelity and responsive behavior | `UI/app/lib/account.integration.test.ts:44–92` | Both themes and three viewport widths are visited. No assigned-study comparison, screenshot differences, focus inspection or populated narrow overflow proof. BEH-17. | UNRESOLVED |
| RT-5 · Empty tab-local Recent | `UI/spa/lib/session.ts:118,225–235,266–271`, `UI/spa/components/WorkspaceShell.tsx:279–298` | Empty state and controller clearing are covered. The navigation controls are exercised before the recorder is attached. BEH-15. | UNRESOLVED |
| RT-6 · Pasted workspace URL | `UI/spa/routes/entry/HomeEntry.tsx:21–34`, `UI/app/lib/account.integration.test.ts:304–308` | External pasted origin resolves to the fixture’s tenant login URL. | PASS |
| RT-6 · Advertised discovery and unavailable methods | `UI/spa/routes/entry/WorkspacesPage.tsx:19–48`, `UI/spa/routes/entry/SignupPage.tsx:22–26,53–66` | Discovery form appears before positive advertisement. Signup reports disabled on failed method discovery. BEH-18. | FAIL |
| RT-6, AC-1 · Signup, invitation, provider order and mandatory SSO | `UI/spa/routes/entry/Signup*.tsx`, `UI/spa/routes/tenant/{LoginPage,InvitationPage}.tsx` | Browser case checks several headings. It never completes the corresponding workflows. BEH-19. | UNRESOLVED |
| RT-6 · Generic discovery and wrong-browser proofs | `UI/app/lib/onboarding.ts:123–132,219–243`, `UI/app/components/onboarding.tsx:179–193` | Shared proof code exists, including fragment removal. No real two-browser SPA proof is recorded. BEH-19. | UNRESOLVED |
| RT-6 · Recovery with and without mail, no automatic login | `UI/spa/routes/tenant/ResetPage.tsx:40–99`, `UI/app/components/settings/RecoveryEmail.tsx:40–60` | Heading checks do not redeem a code, exercise recovery email or inspect resulting sessions. BEH-19. | UNRESOLVED |
| RT-6 · Personal key creation and one-time disclosure | `UI/spa/routes/tenant/AccountPage.tsx:149–200,414–435,516–573` | Real creation, initial empty permissions, default value, displayed secret, persisted metadata and absence after reload are exercised. | PASS |
| RT-6 · Bounds, deliberate scope selection and revocation | `UI/app/lib/browser-contracts.test.ts:71–81`, `UI/app/lib/account.integration.test.ts:254–288` | Pure bounds checks, HTML attributes and confirmation notice exist. Rejected submissions, issued ceiling/term and durable revocation remain unverified. BEH-20. | UNRESOLVED |
| RT-6 · Account-only validated switching | `UI/spa/routes/tenant/AccountPage.tsx:250–267,607–624`, `UI/spa/routes/tenant/TenantHomePage.tsx:10–37` | Destination lookup and canonical Home exist. The browser journey never switches to the second seeded workspace. BEH-12. | UNRESOLVED |
| READ-2, DATA-1, PERF-2 · Server ownership and waits | `crates/wyrd/wyrd-auth/src/authority.rs:930–945`, `S/src/http/middleware/authenticate.rs:332–339`, `S/src/grpc/mod.rs:413–422` | Existing cached route resolution is consolidated without an additional lookup. No new analytical store, synchronous audit, evidence write or execution dependency found. | PASS |
| Single-owner requirement | `UI/app/lib/{account,browser-contracts,problems,tenant-navigation,theme}.ts`, shared primitives, settings controls and onboarding | Material consolidation is present. Session logout remains independently implemented twice in the SPA. BEH-21. | FAIL |

## Proposed Findings

### BEH-1 — Clean standalone SPA build depends on prior package output

**Classification:** `INCORRECT`  
**Authority:** RT-1, TASK-003 §1, clean build requirement.

**Locations**

- `UI/spa/lib/session.ts:6`
- `UI/packages/ui/package.json:94–102`
- `UI/package.json:7–13`
- `UI/vite.spa.config.ts:22–29`
- `scripts/build.sh:44–49`
- `mise.toml:1388–1391`

**Trigger.** Build the standalone SPA from a clean checkout without `packages/ui/dist`.

**Expected.** The production build produces all required inputs before Rust compilation.

**Actual.** The SPA imports `wyrd-ai-ui/tenant`. The package export resolves to `./dist/tenant.js`. Neither the standalone Vite command nor its preceding install builds that file. The working environment contains the generated file, which is absent from the committed tree.

The legacy build invokes `pnpm package`, but the release script invokes that build after the SPA and Rust compilation.

**Consequence.** A previously prepared developer checkout can pass while a clean release or server build fails. An existing package output can also carry an older tenant helper into a new SPA.

**Smallest correction.** Resolve the SPA’s browser-safe tenant import directly to the existing source owner or produce that exact dependency before Vite runs. Exercise the actual production command from a checkout without either generated output directory.

### BEH-2 — Freshness enforcement misses actual build inputs

**Classification:** `INCORRECT`  
**Authority:** RT-1, TASK-003 implementation path 1 and §1.

**Locations**

- `S/build.rs:181–206,455–502`
- `UI/app/app.css:1–7`
- `UI/app/lib/problems.ts:7`
- `UI/packages/ui/package.json:94–97`

**Trigger.** Change the browser-imported problem catalog, dependency lockfile or another Tailwind source outside the enumerated shared files after producing `dist-spa`. Alternatively, delete one individually listed source.

**Expected.** A stale local bundle fails before embedding.

**Actual.** The build script tracks the canonical Rust problem example file but omits the actual imported `packages/ui/src/lib/problems.json`. It omits the lockfile and most files under the declared Tailwind source directories. Individually selected missing paths are skipped. Tracking the tenant TypeScript source also does not ensure Vite consumed its current generated JavaScript.

**Consequence.** Rust can embed an older bundle after a source change that affects its delivered behavior or styling.

**Smallest correction.** Align freshness inputs with the actual build graph, including package resolution, generated projections and CSS sources. Distinguish absent optional output from missing required inputs. Add representative edit and deletion tests against production inputs.

### BEH-3 — Rebuild evidence stops before the served artifact

**Classification:** `EVIDENCE_GAP`  
**Authority:** RT-1, TASK-003 §1.

**Locations**

- `S/src/http/spa.rs:686–769`
- `C/tasks/TASK-003-spa-shell.md:135–141`

**Trigger.** Replace a SPA source asset and rebuild the consuming server.

**Expected.** The rebuilt server serves the new fingerprinted URL, corresponding changed bytes and correct ETag.

**Missing proof.** The test runs Vite twice, disables freshness checking, generates two Rust source files and compares filesystem bytes and generated source. It never compiles or serves either generated module. The generated source also contains different temporary paths, so source inequality alone cannot establish ETag correctness.

The real rebuild case carries a new `#[ignore]` attribute. Its recorded explicit execution supplies useful evidence for the Vite portion.

**Consequence.** Broken Cargo invalidation or embedding could survive this test.

**Smallest correction.** Exercise the production embedding boundary twice and request the resulting document and assets. Compare served URL, bytes and conditional responses with each independently built artifact. Keep the required check in an executable focused lane.

### BEH-4 — Non-page coverage does not prove successful private responses or streams

**Classification:** `EVIDENCE_GAP`  
**Authority:** RT-1, AC-1, TASK-003 §1.

**Location:** `T/pg_router_smoke.rs:2666–2708`.

**Trigger.** Read authenticated private data, complete a callback or open a streaming response on the embedded host.

**Expected.** The actual endpoint retains its protocol, body and required cache policy.

**Missing proof.** The loop issues unauthenticated GET requests, checks that their content type is outside HTML and inspects `no-store`. It does not require the expected status or body for each operation. It contains no actual streaming operation. A generic non-HTML error could satisfy several cases.

**Consequence.** A successful endpoint could lose its cache policy or streaming behavior while the smoke case continues passing.

**Smallest correction.** Exercise representative authenticated success, typed API failure, real callback outcome and stream. Assert expected status, content type, body or stream data and cache policy.

### BEH-5 — Missing-chunk draft preservation is confined to placeholder navigation

**Classification:** `INCORRECT`  
**Authority:** RT-1, AC-1, agreed HTTP caching and deployment updates.

**Locations**

- `UI/spa/router.tsx:24–45,57–174,176–194`
- `UI/spa/components/PreloadErrorBanner.tsx:12–24`
- `UI/app/lib/account.integration.test.ts:324–335`

**Trigger.** Open a deployed SPA, retain unsaved input and navigate to an actual lazy page whose old chunk has disappeared.

**Expected.** The current route, draft and URL remain available until manual reload.

**Actual.** `ensureChunkLoaded` guards only `PlaceholderPage`. Entry, Home, Account and tenant layout use ordinary lazy components. The banner handles the preload event but provides no equivalent navigation cancellation for those routes.

The browser test deliberately intercepts only `PlaceholderPage-*.js` and preserves a sidebar filter.

**Consequence.** Ordinary page navigation can replace the current component or enter a route error state while the banner claims the user's input remains available.

**Smallest correction.** Apply the same recovery behavior to real lazy page transitions. Exercise a real dirty form and a missing non-placeholder chunk, including dismissal and explicit reload.

### BEH-6 — Credential paging uses an invented cursor and fabricated result

**Classification:** `EVIDENCE_GAP`  
**Authority:** READ-1, READ-3, AC-P, AC-I Administration, TASK-003 §1.

**Locations**

- `T/identity_ui_e2e.rs:1204–1235`
- `UI/app/lib/account.integration.test.ts:170–192,217–225`

**Trigger.** Open Account with enough personal credentials to require a subsequent page.

**Expected.** Rust supplies a real continuation cursor. The browser requests only the corresponding credential page and renders the expected additional records.

**Missing proof.** The fixture creates a human User without the required credential population. Playwright replaces `next_cursor` with `page-2` and directly fulfills the next request with an empty page. The test checks the requested URL without checking returned credential identities or order.

**Consequence.** Incorrect cursor encoding, invalid server cursor handling, an incorrect principal or discarded page data could pass.

**Smallest correction.** Seed a real multi-page credential population through the existing owner. Follow the returned cursor without response substitution and assert exact visible records, ordering and absence of unrelated reads.

### BEH-7 — Browser URL counts cannot establish the underlying read budget

**Classification:** `EVIDENCE_GAP`  
**Authority:** READ-1–3, DATA-1, AC-P.

**Locations**

- `UI/app/lib/account.integration.test.ts:145–149,198–215`
- `T/identity_ui_e2e.rs:1204–1235,1372–1410`
- `C/acceptance.md:350–358`

**Trigger.** Load Account at the required populated cardinalities.

**Expected.** Product HTTP, selected session, authorization, SQL and Bifrost work remain separately attributable. Metadata-only work produces zero Bifrost submissions.

**Missing proof.** The recorder filters browser URLs and searches for `/query` and `/access/counts`. It cannot detect analytical work behind a profile, credential or session endpoint. The selected fixture provides no SQL or Oracle measurement for this interaction.

No equivalent predecessor measurement is identified for the full Account composition.

**Consequence.** Behind-endpoint fan-out, additional statements or analytical submissions could escape detection.

**Smallest correction.** Reuse existing `StatementCapture` and Oracle submission instrumentation at the appropriate server owners. Establish positive controls and compare populated results at the required sizes. Carry forward unchanged owner evidence where its coverage can be demonstrated.

### BEH-8 — Candidate execution omits relevant Origin and platform isolation coverage

**Classification:** `EVIDENCE_GAP`  
**Authority:** RT-4, DATA-1, TASK-003 §2.

**Locations**

- `S/src/http/middleware/authenticate.rs:100–205`
- `T/pg_browser_sessions.rs:668–676`
- `C/tasks/TASK-003-spa-shell.md:137–141`

**Trigger.** Exercise browser-authenticated mutations with absent or foreign Origin and submit workspace credentials to isolated surfaces.

**Expected.** The candidate verifies exact-origin enforcement and plane separation alongside the changed authentication middleware.

**Missing proof.** The recorded shared-catalog and two-workspace case covers important selection and bearer behavior. The separately identifiable `browser_session_requests_enforce_origin_and_bearer_precedence` case is absent from the reported selection.

**Consequence.** The evidence does not establish these existing guarantees after the middleware consolidation.

**Smallest correction.** Execute the existing focused Origin and isolation cases on the candidate and record their results. Add assertions only where the existing cases do not cover the changed path.

### BEH-9 — Runtime cache behavior and session-module overlap lack executable proof

**Classification:** `EVIDENCE_GAP`  
**Authority:** RT-4, PERF-1, AC-P, TASK-003 §2.

**Locations**

- `UI/spa/router.tsx:134–145`
- `UI/spa/lib/queries.ts:28–89`
- `UI/spa/lib/query.ts:8–60`
- `UI/spa/spa.test.ts:15–51`
- `UI/app/lib/account.integration.test.ts:145–215`

**Trigger.** Start a cold protected route, rerender while pending, leave and return fresh, return stale, change one input, then focus or reconnect.

**Expected.** One selected-session read overlaps the module import. Fresh data is reused, retained stale data refreshes in the background and independent interaction does not produce unrelated requests.

**Missing proof.** The unit tests assert configuration and classification functions. The browser recorder excludes module downloads and exercises neither the cache lifecycle nor warm route reuse.

**Consequence.** Incorrect option wiring, duplicate work, foreground stale loading or excess session preflights can pass the supplied suite.

**Smallest correction.** Observe the real QueryClient with controlled time and held responses. Capture module and session timings before navigation and verify the required request counts and rendered data at each transition.

### BEH-10 — Entry reads bypass cancellation and lack manual recovery

**Classification:** `MISSING`  
**Authority:** RT-4, PERF-1, agreed request retries.

**Locations**

- `UI/spa/routes/entry/SignupWorkspacePage.tsx:57–67`
- `UI/app/lib/onboarding.ts:50–60,169–172,233–236`
- `UI/spa/routes/entry/SignupPage.tsx:15–26,53–66`
- `UI/spa/routes/tenant/LoginPage.tsx:31–55,103–115`
- `UI/spa/routes/tenant/ResetPage.tsx:21–37`

**Trigger.** A signup-proof or discovery-page read remains pending during navigation, or an advertised-methods read exhausts transient retries.

**Expected.** Obsolete reads are cancellable and exhausted transient reads offer manual retry.

**Actual.** Signup proof uses a raw fetch followed by a `gone` flag. The effect suppresses a late state update without cancelling the request. Discovery continuation also uses the shared raw fetch without a signal. The entry methods consumers do not expose a manual retry equivalent to Account.

**Consequence.** Abandoned reads continue unnecessarily. Users encountering a temporary methods outage can lose the entry workflow until a document reload.

**Smallest correction.** Route these read operations through the existing cancellable read policy or an equivalent owner with explicit signal propagation. Provide manual retry for exhausted entry reads. Keep single-use proof submissions and mutations outside automatic retries.

### BEH-11 — Wrong current password incorrectly expires a live session

**Classification:** `INCORRECT`  
**Authority:** RT-4, RT-6, READ-2.

**Locations**

- `S/src/auth/browser.rs:685–714,727–741`
- `UI/spa/lib/problems.ts:59–60`
- `UI/spa/routes/tenant/AccountPage.tsx:125–134,226–247`

**Trigger.** A signed-in password User mistypes the current password while changing it.

**Expected.** The User remains signed in and receives the typed password refusal. Confirmed session expiry follows the session teardown path.

**Actual.** Rust distinguishes `WYRD_AUTH_401_PASSWORD_INVALID` from `WYRD_AUTH_401_INVALID_TOKEN`. The SPA classifies every 401 as `unauthenticated`. `submitPasswordChange` consequently calls `handleExpired`, clears the client, broadcasts expiry and redirects to login.

**Consequence.** A correctable form error disrupts the current Account session and sibling tabs even though Rust did not revoke the session.

**Smallest correction.** Respect the operation’s typed refusal before invoking session teardown. Test wrong current password, subsequent successful authenticated access, actual expiry and successful password change separately.

### BEH-12 — Delayed identity transitions and populated refusal are unproven

**Classification:** `EVIDENCE_GAP`  
**Authority:** RT-4, RT-6, PERF-1, AC-1, AC-P, TASK-003 §§1–2.

**Locations**

- `UI/app/lib/account.integration.test.ts:341–395`
- `UI/spa/spa.test.ts:76–110`
- `UI/spa/primitives.dom.test.tsx:71–104`
- `T/identity_ui_e2e.rs:1383–1392`

**Trigger.** Hold a populated Account response across workspace switching, sibling logout, Back restoration and same-user relogin. Separately refuse a previously populated resource.

**Expected.** Obsolete work is cancelled, stale content remains hidden, discarded data cannot populate a new client, and the selected destination identity is verified at Home and Account.

**Missing proof.**

- Two workspaces are seeded, but the browser only uses `fixture.tenants[0]`.
- The 403 is introduced before a full reload, which starts with an empty cache.
- The restoration case dispatches a synthetic event against a live page and checks eventual success.
- No response is held across an identity transition.
- No server cancellation, late response, same-user relogin or actual Back navigation is observed.
- The successful logout assertion checks final URLs without checking intermediate protected content.

**Consequence.** A race, stale cache reuse or incorrect destination could survive all five recorded Chromium cases.

**Smallest correction.** Extend the existing Rust-origin journey with two distinct seeded identities, delayed real reads, actual history restoration and same-user relogin. Assert the visibility gate before releasing reconciliation, server cancellation, late-response isolation, destination Home URL, selected identity and direct destination Account result.

### BEH-13 — Provider completion and successful reset omit sibling notification

**Classification:** `MISSING`  
**Authority:** RT-4, RT-6, agreed identity lifecycle.

**Locations**

- `UI/spa/routes/tenant/LoginPage.tsx:66–87`
- `UI/spa/routes/tenant/InvitationPage.tsx:43–63`
- `UI/spa/routes/tenant/ResetPage.tsx:68–82`
- `S/src/auth/browser.rs:354–368,1143–1155`
- `UI/spa/lib/session.ts:189–194,249–264`

**Trigger.** A second tab completes provider sign-in for an existing workspace or successfully resets a password that revokes existing local sessions.

**Expected.** Known identity changes notify the affected workspace’s other tabs and cause reconciliation.

**Actual.** Password login and password change explicitly broadcast. Provider completion redirects through Rust to Home without a corresponding SPA completion notification. Successful password reset redirects directly to login without signalling the affected tenant.

**Consequence.** A sibling can continue presenting its previous authenticated view after a known login replacement or password-session revocation.

**Smallest correction.** Deliver a credential-free, tenant-scoped notification at confirmed completion for the missing paths. Preserve fixed provider redirects and avoid treating an ordinary Home visit as a new login. Exercise both flows with a populated sibling tab.

### BEH-14 — Workspace switching resets independent source-workspace tabs

**Classification:** `INCORRECT`  
**Authority:** RT-4, RT-6, Account study handoff, agreed identity lifecycle.

**Locations**

- `UI/spa/routes/tenant/AccountPage.tsx:250–267`
- `UI/spa/lib/session.ts:189–194,225–240`
- `UI/spa/main.tsx:22–35`

**Trigger.** Two tabs use workspace A. One tab switches to an already signed-in workspace B.

**Expected.** The switching tab discards its A context. The other tab remains independently signed in to A with its current work intact.

**Actual.** The switching tab broadcasts `switch` for A. Every active A receiver calls `resetForIdentityChange`, clears queries and Recent, and remounts its QueryClient provider. No underlying A session changed.

**Consequence.** Switching one tab unnecessarily disrupts another tab’s Account state, including unsaved dialogs and pending reads.

**Smallest correction.** Keep workspace navigation teardown local when no workspace credential changed. Reserve sibling invalidation for actual session changes. Verify an unsaved source-tab form and in-flight work survive an independent switch.

### BEH-15 — Recorder does not establish complete interaction measurements

**Classification:** `EVIDENCE_GAP`  
**Authority:** AC-P, `C/acceptance.md:350–358`, TASK-003 §2.

**Locations**

- `UI/app/lib/spa-recorder.ts:39–138`
- `UI/spa/recorder.test.ts:5–32`
- `UI/app/lib/account.integration.test.ts:109–149,198–235`

**Trigger.** Measure cold and warm navigation, retries, delayed siblings, cancellation, sidebar actions and credential paging.

**Expected.** Capture begins before preload or input and ends after all resulting work settles or cancellation completes. First useful render, final settlement, attempts and prohibited work remain observable.

**Missing proof.**

- The recorder’s unit test supplies constructed interval objects directly to `computeWaves`.
- No live control introduces an extra browser request or serial dependency and demonstrates failure.
- The cold assertions snapshot after the username appears without requiring every request to finish successfully.
- The pagination assertions stop after observing one request.
- Sidebar search, resize and Recent checks occur before recorder attachment.
- The evidence supplies suite durations without interaction-level first-useful and settlement timings.

**Consequence.** Late requests, incomplete sections, cancellations and extra work can escape the measured interval.

**Smallest correction.** Exercise the recorder through real browser events with positive and negative controls. Wait for measured settlement, capture useful-render timing, preserve individual attempts, and record the complete cold and warm observations.

### BEH-16 — Narrow navigation modal does not manage keyboard focus

**Classification:** `INCORRECT`  
**Authority:** RT-5, VIS-1, AC-1.

**Locations**

- `UI/spa/components/WorkspaceShell.tsx:112–121,344–370`
- `UI/app/components/ui/core.tsx:483–509`
- `UI/app/lib/account.integration.test.ts:63–76`

**Trigger.** At a narrow viewport, focus Navigation, press Enter and continue with Tab.

**Expected.** Keyboard users enter the drawer, navigate its controls, close it and return to the invoking control.

**Actual.** The drawer is a conditionally rendered `div` with `role="dialog"` and `aria-modal="true"`. Its DOM precedes the trigger. Opening only changes React state. No focus is moved inside, background controls remain available and closing does not explicitly restore focus.

The browser case checks `aria-expanded` after Enter and Escape without inspecting active focus.

**Consequence.** Keyboard users can continue through obscured page controls while the navigation modal is open.

**Smallest correction.** Reuse the existing accessible dialog mechanism or implement equivalent focus management. Verify actual focused elements, keyboard traversal, Escape and focus restoration at narrow width.

### BEH-17 — Required visual comparison and interaction evidence is incomplete

**Classification:** `EVIDENCE_GAP`  
**Authority:** VIS-1, RT-5, AC-1, `C/acceptance.md:350–358`.

**Locations**

- `UI/app/lib/account.integration.test.ts:44–92,109–143`
- `UI/spa/components/WorkspaceShell.tsx:304–456`
- `C/tasks/TASK-003-spa-shell.md:135–141`

**Trigger.** Compare the delivered Account and entry surfaces with their approved studies in both themes at 1280, 1440 and narrow widths.

**Expected.** The review can verify composition, accessible focus, identity, selection, local scrolling, populated tables, status presentation, highlighted code and documented visual differences.

**Missing proof.** The browser test checks loaded font faces, body font, page scroll width, rail visibility and selected measurements. It does not establish the rendered machine-value and wordmark faces, capture study differences, inspect populated narrow tables or exercise highlighted code. The entry routes receive heading checks only.

**Consequence.** Significant clipping, inaccessible controls or visual deviations can pass the existing geometry assertions.

**Smallest correction.** Capture the actual assigned routes and states with populated data in the required viewport/theme combinations. Record differences and add focused interaction checks for clipping, local scrolling, visible focus and applicable code presentation.

### BEH-18 — Entry pages confuse unavailable or pending methods with policy

**Classification:** `INCORRECT`  
**Authority:** RT-6, READ-2, `architecture/wyrd-security-posture.md:432–438`.

**Locations**

- `UI/spa/routes/entry/WorkspacesPage.tsx:19–48`
- `UI/spa/routes/entry/SignupPage.tsx:22–26,53–66`

**Trigger.** Navigate directly to workspace discovery while the methods response is pending or unavailable. Separately exhaust a signup methods request.

**Expected.** Discovery and signup are offered only after Rust advertises them. Unavailability remains distinct from a confirmed disabled feature.

**Actual.** Discovery enters its disabled branch only after a successful negative response. During loading or failure it renders the email request form. Signup defaults missing methods to `false` and displays the disabled-deployment message after a failed methods lookup.

**Consequence.** Users can attempt an unadvertised discovery action or receive an incorrect policy explanation during an outage.

**Smallest correction.** Render separate pending, unavailable, explicitly disabled and advertised states. Verify delayed methods, 503, disabled and enabled responses for both routes.

### BEH-19 — Entry and recovery journeys are represented by heading checks

**Classification:** `EVIDENCE_GAP`  
**Authority:** RT-6, AC-1, TASK-003 §3, `C/acceptance.md:331–340`.

**Locations**

- `UI/app/lib/account.integration.test.ts:294–322`
- `T/identity_ui_e2e.rs:1372–1410`
- `UI/app/lib/server/auth/onboarding.integration.test.ts:215–445`
- `UI/app/lib/server/auth/production-auth.integration.test.ts:407–926`

**Trigger.** Complete the migrated signup, discovery, invitation, provider and recovery journeys against Rust.

**Expected.** Real browser workflows establish the advertised policies and server outcomes on the new SPA.

**Missing proof.** The recorded Account browser case navigates to five paths, expects HTTP 200 and checks their headings. It does not exercise the following required outcomes.

- Verified-contact signup and completed workspace creation.
- Generic discovery and wrong-browser proof refusal.
- Invitation acceptance, expiry and revocation.
- Advertised provider ordering, fixed redirects and mandatory SSO.
- Recovery email request and verified replacement.
- Mailed and administrator-issued reset codes, invalid or reused codes, and return to sign-in without automatic authentication.

The existing identity tests remain tied to the legacy production host. The recorded `production-host.integration.test.ts` case does not establish migrated SPA behavior.

**Consequence.** Incorrect payload fields, disabled methods, broken proof handling or callback failures can pass the recorded acceptance selection.

**Smallest correction.** Port the relevant existing assertions to the Rust-origin SPA harness. Reuse real provider, mail and server fixtures where required. Record focused execution for the migrated cases.

### BEH-20 — Key lifecycle assertions stop short of the issued contract

**Classification:** `EVIDENCE_GAP`  
**Authority:** RT-6, AC-I, Account study handoff.

**Locations**

- `UI/app/lib/account.integration.test.ts:254–288`
- `UI/app/lib/browser-contracts.test.ts:71–81`
- `UI/spa/routes/tenant/AccountPage.tsx:149–213,516–573`

**Trigger.** Submit a key with no permission, invalid and boundary lifetimes, then revoke a successfully created key.

**Expected.** The requested ceiling and expiration match the resulting credential. Invalid submissions do not issue credentials. Revocation produces durable server state.

**Missing proof.** The browser case checks an empty initial selection and the `min` and `max` attributes. It selects the first permission and creates a key without inspecting the transmitted or persisted ceiling and term. The revocation assertion checks the local success notice.

Pure helper tests establish arithmetic and range checks, but they cannot establish the complete browser operation.

**Consequence.** Incorrect payload construction or misleading success handling could pass.

**Smallest correction.** Verify rejected empty and invalid submissions, accepted boundary terms, actual issued metadata and explicit scope. After revocation, observe the persisted revoked state or a refused authenticated use through the existing owner.

### BEH-21 — Account and shell independently own logout orchestration

**Classification:** `DRIFT`  
**Authority:** `AGENTS.md` single-owner rule, `agent_docs/maintainer-style.md`, TASK-003 shared session lifecycle.

**Locations**

- `UI/spa/routes/tenant/TenantLayout.tsx:165–184`
- `UI/spa/routes/tenant/AccountPage.tsx:270–290`
- `UI/spa/components/WorkspaceShell.tsx:425–435`

**Trigger.** Sign out through Account or the shell account menu.

**Expected.** Both controls use the same authoritative logout request, failure classification, cache disposal, broadcast and redirect.

**Actual.** Both routes independently issue the same POST, interpret the same 401, construct equivalent failures, dispose the session and redirect. Account additionally clears local secret state before teardown.

**Consequence.** Fixes to logout behavior must be made twice. The two user-visible paths can diverge in retry, refusal or session handling despite sharing a controller.

**Smallest correction.** Reuse the authenticated parent’s logout operation through the existing session context or another existing session owner. Keep presentation-specific error display local. Exercise both controls against the same successful and failed logout cases.

## Single-owner assessment

The maintainer-directed consolidation materially reduced duplication. The following shared owners are appropriate for the reviewed scope.

| Responsibility | Shared owner | Assessment |
|---|---|---|
| Tenant grammar and extraction | `packages/ui/src/lib/tenant.ts` | Consolidated. Build consumption remains defective under BEH-1. |
| Account wire projections | `app/lib/browser-contracts.ts` | Shared browser-safe definitions with bidirectional Account type checks. |
| Problem catalog and guidance | `app/lib/problems.ts` | Shared catalog projection. SPA-specific lifecycle classification retains a distinct responsibility. |
| Post-login return validation | `app/lib/tenant-navigation.ts` | Shared validation across hosts. |
| Account lifetimes, pagination and presentation | `app/lib/account.ts` | Shared helper ownership is appropriate. |
| Theme initialization | `app/lib/theme.ts` | Shared pre-paint and preference ownership. |
| Primitive controls | `app/components/ui/core.tsx` | Reused by migrated and existing surfaces. |
| Settings and recovery | `app/components/settings/{controls,RecoveryEmail}.tsx` | Shared controls and recovery request workflow. |
| Signup and discovery operations | `app/lib/onboarding.ts` | Shared operation ownership. Read cancellation and recovery remain incomplete under BEH-10. |
| Rust tenant-route validation | `AuthorityCache::require_route` | Existing route-cache resolution preserved. |
| Browser logout | `TenantLayout.tsx`, `AccountPage.tsx` | Duplicate workflow remains under BEH-21. |

I found no basis to require removal of the remaining legacy host or mixed-board dependencies during TASK-003. Their staged removal belongs to the later assigned tasks.

## Hot-path and persistence assessment

The reviewed candidate introduces no new execution, direct verification, Oracle query or Scribe ingest operation.

| Dependency | Added or moved wait | Assessment |
|---|---|---|
| PostgreSQL | Existing `AuthorityCache::route` call consolidated into `require_route` | Same cached tenant resolution and preexisting cold lookup. No additional statement identified. |
| Scribe | None identified | Existing audit staging remains unchanged. |
| Object storage | None identified | No new synchronous object access. |
| Vault | None identified | No new synchronous secret access. |
| Bifrost | No direct Account analytical query identified | The zero-submission assertion remains unproven under BEH-7. |

No migration or new durable client behavior was introduced. No benchmark was requested for this task.

## Verification limits and handoff

The recorded candidate evidence contains three attribution limitations.

- `mise run ui:check` invokes package preparation, typechecking and Vitest. Its definition does not invoke both production builds. The recorded standalone SPA build and legacy production-host execution should be attributed separately.
- The reported Rust test name `misses_reserved_keys_and_unembedded_builds_never_return_html` differs from the candidate’s `misses_invalid_slugs_and_unembedded_builds_never_return_html` at `S/src/http/spa.rs:452`. The reported module-wide regex would select the current name.
- The five Chromium cases are substantive proof of the operations they actually exercise. They do not establish the complete entry, identity-transition, measurement or visual acceptance contract.

**Stage 1 disposition:** Forward BEH-1 through BEH-21 for independent validation. The implementation defects and evidence gaps are within settled revision 4 behavior. I found no material requirement ambiguity requiring a specification revision.

No final task verdict, stable `FIND-003-*` identifiers or remediation task is issued by this discovery report. The repository remains unchanged.