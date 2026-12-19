# TASK-003 independent findings validation

| Field | Value |
|---|---|
| Review | `task-003-01` |
| Validator | `ponytail-rev` |
| Specification | `SPEC-platform-console`, approved revision 4 |
| Base | `843fad2544f2a46d2985239cdc0ee0a676304418` |
| Candidate | `c2afaab98c2096e02f17ac2dc46a1d09dc6ef847` |
| Tested revision | `cd68f55c93707503ebabcc3409458bf8ea755df2` |

Both discovery reports were available. The candidate resolves to the supplied commit. The tested revision and candidate have identical `crates`, `scripts` and `mise.toml` objects. Their difference concerns the implementation evidence in the task record. The tracked working tree remained unchanged during validation.

This is a static validation of implementation, assertions and recorded execution evidence. The read-only environment prevented independent build and browser execution. Recorded successful runs retain credit for the assertions they actually exercised.

## Reference conventions

| Prefix | Repository-relative path |
|---|---|
| `S/` | `crates/wyrd/wyrd-server/` |
| `T/` | `crates/wyrd/wyrd-server/tests/integration/` |
| `U/` | `crates/wyrd/wyrd-server/wyrd-ui/` |
| `P/` | `crates/wyrd/wyrd-server/wyrd-ui/spa/` |
| `C/` | `changes/active/platform-console/` |

Requirement identifiers refer to `C/spec.md` revision 4. Task section references refer to `C/tasks/TASK-003-spa-shell.md`.

## Proposal reconciliation

| Proposal | Disposition | Retained finding | Independent validation |
|---|---|---|---|
| BEH-1 | CONFIRMED | FIND-003-1 | `P/lib/session.ts:6` imports the package export backed by untracked `dist/tenant.js`. The standalone build runs before package preparation. |
| BEH-2 | CONFIRMED | FIND-003-2 | `S/build.rs:181–206,455–502` skips missing inputs and omits the imported problem projection, lockfile and declared Tailwind source trees. |
| BEH-3 | REVISED | FIND-003-3 | `S/src/http/spa.rs:686–769` demonstrates changed Vite output. It skips freshness and never serves the rebuilt embedded artifact. Require the consuming boundary and remove the newly introduced ignored-test dependency. |
| BEH-4 | REVISED | FIND-003-4 | `T/pg_router_smoke.rs:3244–3375` already exercises authenticated private JSON, query streams and typed refusals. Execute it and supply the missing live callback observation. |
| BEH-5 | CONFIRMED | FIND-003-6 | `P/router.tsx:24–45,148–194` protects only placeholder imports. Real Home and Account transitions lack the same preservation mechanism. |
| BEH-6 | CONFIRMED | FIND-003-16 | `U/app/lib/account.integration.test.ts:170–192,217–225` substitutes the continuation and response. No real populated continuation is demonstrated. |
| BEH-7 | REVISED | FIND-003-5 | Browser request names cannot establish SQL or Oracle work. Reuse the existing probes and applicable owner evidence. Do not impose analytical stream tests assigned to 004. |
| BEH-8 | CONFIRMED | FIND-003-4 | The existing Origin, cross-plane and audit journey at `T/pg_browser_sessions.rs:676–917` is absent from candidate execution evidence. |
| BEH-9 | CONFIRMED | FIND-003-14 | Tier constants and predicate tests do not exercise actual cache return, cancellation, retries or module overlap. |
| BEH-10 | REVISED | FIND-003-7 | Signup-proof GET and discovery continuation GET lack signal propagation. Methods failures lack consistent manual recovery. Single-use proof submissions remain outside automatic retries. |
| BEH-11 | CONFIRMED | FIND-003-8 | `P/lib/problems.ts:60` collapses distinct 401 codes. `P/routes/tenant/AccountPage.tsx:226–247` consequently treats an incorrect current password as expiry. |
| BEH-12 | CONFIRMED | FIND-003-15 | The browser tests lack delayed identity transitions, real workspace switching, actual Back navigation and refusal of a previously populated resource. |
| BEH-13 | CONFIRMED | FIND-003-9 | Provider redirects and successful reset lack the confirmed session-change signal present for password login. |
| BEH-14 | CONFIRMED | FIND-003-9 | Account broadcasts `switch` to the unchanged source tenant. Its receiver discards the independent source tab's client and Recent. |
| BEH-15 | CONFIRMED | FIND-003-13 | The recorder tests constructed intervals. The browser assertions sample before proving settlement and omit useful-render measurements and live controls. |
| BEH-16 | CONFIRMED | FIND-003-11 | `P/components/WorkspaceShell.tsx:344–370` declares a modal without moving or containing keyboard focus. |
| BEH-17 | REVISED | FIND-003-19 | Assigned-study comparisons, focus and populated narrow states are missing. Require code presentation checks only on applicable assigned content. |
| BEH-18 | CONFIRMED | FIND-003-7 | Discovery exposes its form before positive advertisement. Signup interprets an unavailable methods response as disabled deployment policy. |
| BEH-19 | CONFIRMED | FIND-003-17 | `U/app/lib/account.integration.test.ts:294–325` checks route availability. Existing BFF journeys do not exercise the migrated components. |
| BEH-20 | CONFIRMED | FIND-003-18 | The journey checks input attributes and a local revoke notice without proving the accepted ceiling, lifetime bounds or durable revocation. |
| BEH-21 | CONFIRMED | FIND-003-12 | Both Account and TenantLayout own the same session logout request, failure interpretation, teardown, broadcast and redirect. The authenticated parent already supplies the shell action. |
| DOM-1 | CONFIRMED | FIND-003-8 | Rust documents distinct `PASSWORD_INVALID` and `INVALID_TOKEN` failures at `S/src/auth/browser.rs:690–708`. The existing password journey retries successfully with the same session. |
| DOM-2 | REVISED | FIND-003-9 | Confirmed provider completion, reset and detected expiry need scoped notification. Preserve loop suppression for received events and avoid treating initial anonymous entry as detected expiry. |
| DOM-3 | CONFIRMED | FIND-003-10 | The persisted restoration handler leaves `hidden` set on failed reconciliation. Same-viewer manual retry does not rerun the identity-binding effect at controller version zero. |
| DOM-4 | REJECTED | — | RT-1 and TASK-003 §1 require private data to be `no-store`. The existing protected edge and session helper supply it. The design's additional `private` directive does not establish an unmet approved storage guarantee. TASK-001 retained exact `no-store` assertions. No header rewrite is required. |
| DOM-5 | CONFIRMED | FIND-003-15 | The controller and provider tests establish local replacement. Neither exercises an outstanding populated Account response across the required browser transitions. |
| DOM-6 | REVISED | FIND-003-14, FIND-003-16 | Runtime cache behavior and real cursor paging need separate observations. Typed POST and Metrics remain assigned to 004. |
| DOM-7 | CONFIRMED | FIND-003-17 | The migrated entry routes have heading coverage without the required successful and negative human workflows. |
| DOM-8 | CONFIRMED | FIND-003-18 | Component-local secret state exists. The journey does not prove dismissal, transition cleanup, rejected submissions or transmitted and persisted terms. |
| DOM-9 | REVISED | FIND-003-4 | Reuse the existing candidate-relevant integration and origin-predicate tests. The earlier execution record cannot establish behavior after the shared authentication changes. |

**Result:** 29 proposals retained in whole or in part, one rejected, consolidated into 19 findings. Ten concern implementation and nine concern evidence.

## Canonical retained findings

### FIND-003-1 — Clean standalone SPA build lacks its tenant dependency

**Classification:** INCORRECT  
**Authority:** RT-1, TASK-003 implementation path 1 and §1, `architecture/operations/deployment-and-release.md:320–327`.

**Locations:** `P/lib/session.ts:6`, `U/packages/ui/package.json:94–104`, `U/package.json:7–14`, `U/vite.spa.config.ts:22–29`, `mise.toml:1388–1391`, `scripts/build.sh:44–49`.

**Trigger and expected result.** Build the production SPA from a checkout without prior workspace package output. Vite must resolve current browser-safe inputs before Rust compilation.

**Actual and consequence.** The tenant export resolves to `dist/tenant.js`. That file is untracked. Neither the frozen install nor standalone Vite command builds it. The subsequent legacy build prepares the package too late. A prepared checkout can conceal a broken clean build or consume older tenant code.

**Smallest correction.** Resolve the existing tenant source directly for the SPA or prepare its exact dependency before standalone builds. Keep the shared tenant implementation authoritative. Demonstrate a clean standalone build and consuming server compilation.

### FIND-003-2 — Freshness checks omit consumed SPA inputs

**Classification:** INCORRECT  
**Authority:** RT-1, TASK-003 §1.

**Locations:** `S/build.rs:181–206,455–502`, `U/app/app.css:1–7`, `U/app/lib/problems.ts:7`, `U/packages/ui/scripts/catalog.ts:24–49`, `U/pnpm-lock.yaml`.

**Trigger and expected result.** Change a consumed dependency, generated browser problem projection or Tailwind input after producing `dist-spa`, or remove a required source. Rust must refuse stale embedded output.

**Actual and consequence.** The enumerated inputs omit actual browser inputs and skip missing paths. Consequently an earlier bundle can survive changes affecting browser behavior or styling.

**Smallest correction.** Cover actual source, dependency-resolution and CSS inputs using the existing freshness mechanism or an equivalent build-owned manifest. Detect deletion of required inputs. Preserve optional absence of the entire SPA in server-only development. Test representative edits and deletions without relying on a permanently prepared local package.

### FIND-003-3 — Rebuild verification stops before Rust serves the changed artifact

**Classification:** EVIDENCE_GAP  
**Authority:** RT-1, TASK-003 §1, AGENTS.md Testing.

**Locations:** `S/src/http/spa.rs:686–769`, `S/build.rs:77–158`, `C/tasks/TASK-003-spa-shell.md:135–141`.

**Trigger and expected result.** Change an actual SPA input, rebuild the consuming server and request the document and referenced asset. The new served URL, bytes and validator must correspond to the rebuilt artifact.

**Missing proof and consequence.** The test runs Vite twice, bypasses freshness and compares files and generated Rust source. Different temporary paths can change generated source independently of the validator. Cargo invalidation and actual embedding remain untested.

**Smallest correction.** Exercise two real embedding and serving cycles, comparing each response against its built artifact and checking revalidation. Put the real build-dependent assertion in an explicit executable verification lane without adding an ignored test to evade normal verification. Preserve the existing useful generator assertions.

### FIND-003-4 — Changed authentication and non-page boundaries lack complete execution evidence

**Classification:** EVIDENCE_GAP  
**Authority:** RT-1, RT-4, DATA-1, AC-1, TASK-003 §§1–2.

**Locations:** `S/src/http/middleware/authenticate.rs:100–211,332–352`, `S/src/components/auth/routes.rs:550–568`, `T/pg_router_smoke.rs:2666–2708,3244–3375`, `T/pg_browser_sessions.rs:676–917`, `crates/wyrd-spec/src/auth/browser.rs:416–443`.

**Trigger and expected result.** Exercise the composed candidate router with authenticated data, a stream, refusal, callback, exact and foreign Origin, bearer precedence and cross-plane credentials.

**Missing proof and consequence.** The executed non-HTML loop accepts generic non-HTML responses. The recorded selection omits existing stronger private-response, Origin and platform assertions, and the shared origin-predicate unit test. A routing or authentication regression could evade the executed selection.

**Smallest correction.** Execute the existing assertions. Add only missing composed-router callback observations, including expected redirect or typed failure, cache policy and absence of SPA fallback. Reuse the provider journey in FIND-003-17. Retain actual response bodies and media-type assertions.

### FIND-003-5 — Account's underlying work budget is unmeasured

**Classification:** EVIDENCE_GAP  
**Authority:** READ-1, READ-3, DATA-1, AC-P, `C/acceptance.md:350–356`.

**Locations:** `U/app/lib/account.integration.test.ts:145–215`, `T/identity_ui_e2e.rs:1204–1235,1372–1410`, `T/pg_principal_roles.rs:1920–2061`.

**Trigger and expected result.** Load populated Account data at one and fifty records and follow a real credential cursor. Capture independently attributable authorization, metadata, SQL and Oracle work. Account must issue zero Bifrost submissions and avoid per-row work.

**Missing proof and consequence.** Browser URL exclusions demonstrate only client-visible traffic. The catalog control measures a different operation. No Account-specific server measurement establishes the claimed underlying cost.

**Smallest correction.** Reuse `StatementCapture`, the existing Gate/Oracle submission probe and positive controls at the actual Account operations. Compare exact independent results at both sizes, separate authorization and product work, and retain applicable existing SQL-plan proof or add missing owner-level proof. No new analytical operation or production instrumentation is warranted.

### FIND-003-6 — Missing-chunk recovery protects only placeholders

**Classification:** INCORRECT  
**Authority:** RT-1, AC-1, TASK-003 §1, `C/design/ui-architecture.md:273–278`.

**Locations:** `P/router.tsx:24–45,57–194`, `P/components/PreloadErrorBanner.tsx:12–44`, `U/app/lib/account.integration.test.ts:324–335`.

**Trigger and expected result.** Navigate from an active page containing unsaved input to a real split route whose chunk disappeared following deployment. The current draft must remain usable until explicit reload.

**Actual and consequence.** Only placeholder routes use the import guard that cancels failed navigation. The global banner prevents the preload event's default handling but does not preserve every real route transition. The test exercises a placeholder and sidebar filter.

**Smallest correction.** Apply one recovery mechanism to supported lazy navigation, preserving the current location and mounted draft. Test a non-placeholder chunk failure, dismissal and explicit reload. Preserve parallel session/module startup.

### FIND-003-7 — Entry discovery and recovery do not consistently respect advertised availability

**Classification:** INCORRECT  
**Authority:** RT-4, RT-6, READ-2, PERF-1, TASK-003 §§2–3.

**Locations:** `P/routes/entry/WorkspacesPage.tsx:12–48`, `SignupPage.tsx:15–66`, `SignupWorkspacePage.tsx:57–67`, `WorkspacesVerifyPage.tsx:24–32,50–56`, `P/routes/tenant/LoginPage.tsx:31–55,103–115`, `ResetPage.tsx:21–37`, `U/app/lib/onboarding.ts:50–60,169–172,233–236`.

**Trigger and expected result.** Delay or fail methods discovery, exhaust a transient GET, or navigate away while reading signup proof or a discovery continuation.

**Actual and consequence.** Discovery renders a usable email form without positive advertisement. Signup can report disabled policy on an unavailable response. Entry reads lack consistent manual recovery, and raw GET helpers omit cancellation. Users can see unavailable actions, receive incorrect guidance or become stranded.

**Smallest correction.** Distinguish pending, advertised, explicitly disabled and unavailable results. Reuse cancellable read options and bounded retries for eligible GETs, preserving typed refusals and manual recovery. Keep proof redemption, email submission and other mutations free of automatic retries.

### FIND-003-8 — Incorrect current password destroys a valid browser session

**Classification:** INCORRECT  
**Authority:** RT-4, RT-6, READ-2, `architecture/wyrd-security-posture.md:669–685`.

**Locations:** `P/lib/problems.ts:59–71`, `P/routes/tenant/AccountPage.tsx:125–134,226–247`, `S/src/auth/browser.rs:690–741`, `T/pg_browser_sessions.rs:1243–1265`.

**Trigger and expected result.** A signed-in local user submits the wrong current password with a valid replacement. The user must be able to correct it while retaining the valid session.

**Actual and consequence.** The classifier treats every 401 as unauthenticated. The form invokes expiry teardown, broadcasts and redirects even for `WYRD_AUTH_401_PASSWORD_INVALID`. Rust permits a subsequent correct submission on the same session.

**Smallest correction.** Distinguish this operation's typed password refusal from confirmed invalid session. Verify the failed submission, retained authenticated access and successful retry, alongside actual expiry and successful password-change teardown.

### FIND-003-9 — Session notifications omit real changes and broadcast local navigation

**Classification:** INCORRECT  
**Authority:** RT-4, RT-6, `C/design/ui-architecture.md:253–257,308–319`, Account study handoff.

**Locations:** `P/lib/session.ts:189–194,225–264`, `P/routes/tenant/AccountPage.tsx:250–267`, `LoginPage.tsx:60–88`, `InvitationPage.tsx:43–63`, `ResetPage.tsx:68–82`, `TenantLayout.tsx:68–85,119–136`, `S/src/components/auth/routes.rs:550–568`.

**Trigger and expected result.** Complete provider sign-in, reset a password or detect loss of a previously live session while another tab displays Account. Separately, navigate one tab from workspace A to B while another continues using A.

**Actual and consequence.** Provider completion and password reset lack equivalent sibling notification. Selected-session expiry suppresses notification. Conversely, Account navigation broadcasts `switch` to source-workspace tabs, whose receiver discards unchanged session state. Old private content may remain after a known change, while independent drafts can be discarded during ordinary navigation.

**Smallest correction.** Centralize the distinction between local workspace departure, confirmed credential changes and received notifications. Signal confirmed transitions for the affected tenant only, including provider completion through the existing fixed redirect flow. Avoid ordinary Home-visit signals, anonymous-entry broadcasts and notification loops. Verify same-user and changed-user transitions plus unaffected sibling workspaces.

### FIND-003-10 — Successful restoration retry can leave Account hidden

**Classification:** INCORRECT  
**Authority:** RT-4, AC-I, TASK-003 §2.

**Locations:** `P/routes/tenant/TenantLayout.tsx:67–71,87–89,119–145,214–236`, `P/lib/session.ts:197–218`.

**Trigger and expected result.** Restore a previously authenticated page at controller version zero. Exhaust transient session failures, restore availability and manually retry with the same viewer.

**Actual and consequence.** Restoration sets the hidden flag. Failure retains it. Manual retry only refetches. The unchanged identity dependencies do not rerun binding, and the separate reconciliation effect excludes version zero. The private page can remain indefinitely at “Checking session…”.

**Smallest correction.** Complete restoration and its manual retry through the same reconciliation path. Keep private content hidden until successful confirmation and reveal it after confirmation. Test delayed failure, same-viewer recovery and actual expiry.

### FIND-003-11 — Narrow navigation lacks modal keyboard behavior

**Classification:** INCORRECT  
**Authority:** RT-5, VIS-1, AC-1, TASK-003 §3.

**Locations:** `P/components/WorkspaceShell.tsx:112–121,344–370`, `U/app/components/ui/core.tsx:483–509`, `U/app/lib/account.integration.test.ts:63–76`.

**Trigger and expected result.** Open the narrow navigation from the keyboard, traverse its links and dismiss it.

**Actual and consequence.** The drawer declares `aria-modal` without moving focus into it, preventing background traversal or restoring focus to the trigger. Expanded-state assertions do not establish a usable keyboard journey.

**Smallest correction.** Reuse the existing accessible dialog owner or equivalent native behavior. Verify focused controls, Tab traversal, Escape and trigger restoration in the narrow layout.

### FIND-003-12 — Two components independently orchestrate logout

**Classification:** DRIFT  
**Authority:** AGENTS.md Code, maintainer-directed single-owner consolidation recorded in TASK-003.

**Locations:** `P/routes/tenant/TenantLayout.tsx:165–184,252`, `AccountPage.tsx:270–290,627`, `P/components/WorkspaceShell.tsx:425–435`.

**Trigger and expected result.** Sign out through either the shell or Account. Both controls must use the same session transition and failure semantics.

**Actual and consequence.** Both components independently POST logout, handle 401, construct failures, discard the client, broadcast and redirect. Maintaining separate copies requires updating both for every session-transition correction.

**Smallest correction.** Delete the duplicated orchestration and route both controls through the existing authenticated parent or session owner. Retain local presentation and secret cleanup. Exercise success, already-ended session and unavailable logout without duplicating shared test machinery.

### FIND-003-13 — Browser measurements do not cover the complete interaction

**Classification:** EVIDENCE_GAP  
**Authority:** AC-P, TASK-003 §2, `C/acceptance.md:350–354`.

**Locations:** `U/app/lib/spa-recorder.ts:39–138`, `P/recorder.test.ts:5–32`, `U/app/lib/account.integration.test.ts:109–149,198–235`.

**Trigger and expected result.** Measure cold and warm navigation, preload, cursor changes, local shell actions, retries and cancellation through final settlement.

**Missing proof and consequence.** Constructed intervals establish grouping logic only. The cold snapshot follows initial profile visibility. Pagination stops on request appearance. Sidebar actions precede recording. No interaction-level first-useful and settlement timings or live failure controls are recorded. Additional or unfinished work can escape measurement.

**Smallest correction.** Attach before input or preload, observe actual request completion and cancellation, record useful-render and settlement milliseconds, and demonstrate that an extra request and deliberately serialized sibling fail the measurement. Include zero-read shell interactions. Keep timings diagnostic.

### FIND-003-14 — Query lifecycle and startup overlap lack runtime proof

**Classification:** EVIDENCE_GAP  
**Authority:** RT-4, PERF-1, AC-P, AC-I, TASK-003 §2.

**Locations:** `P/router.tsx:134–145`, `P/lib/queries.ts:18–89`, `P/lib/query.ts:8–60`, `P/spa.test.ts:15–65`, `U/app/lib/account.integration.test.ts:145–215`.

**Trigger and expected result.** Start a cold authenticated route, rerender pending work, return while fresh and stale, change an input, expire inactive retention and deliver transient and terminal failures.

**Missing proof and consequence.** Constants and retry predicates are asserted. The browser excludes route-module downloads and does not observe live navigation reuse, retention or actual retry scheduling. A duplicate prefetch, missing background refresh or broken manual retry could pass.

**Smallest correction.** Exercise the real session-owned QueryClient with controlled time and request observation. Establish the selected-session/import overlap, pending deduplication, fresh reuse, retained stale refresh, inactive eviction, mutation invalidation, bounded backoff, manual retry, non-retry cases and no focus/reconnect traffic. Use available operations. Leave typed analytical POST and Metrics to 004.

### FIND-003-15 — Delayed identity transitions and populated refusal lack end-to-end proof

**Classification:** EVIDENCE_GAP  
**Authority:** RT-4, RT-5, READ-2, PERF-1, AC-P, AC-1, TASK-003 §§1–2.

**Locations:** `T/identity_ui_e2e.rs:1204–1235,1372–1410`, `U/app/lib/account.integration.test.ts:341–395`, `P/spa.test.ts:84–113`, `P/primitives.dom.test.tsx:71–104`.

**Trigger and expected result.** Hold a populated Account read across workspace switch, sibling logout, browser Back and same-user relogin. Refuse a previously authorized resource.

**Missing proof and consequence.** Two tenants are seeded, but the Account cases use the first. The tests simulate `pageshow`, check eventual visibility and inject a cold refusal. The client replacement tests lack outstanding real work. Server cancellation, absence of stale DOM and rejection of late replies remain unverified.

**Smallest correction.** Give the existing bound-server fixture a controlled delayed read and server cancellation observation. Exercise all required transitions with independently distinguishable data. Verify the destination selected identity, canonical Home URL, direct destination Account, hidden restoration state, disposed cache, empty Recent and targeted populated-resource eviction. Keep analytical stream-drop and populated Recent destinations in 004.

### FIND-003-16 — Credential pagination bypasses the delivered continuation

**Classification:** EVIDENCE_GAP  
**Authority:** READ-1, READ-3, AC-P, TASK-003 §1, Account study handoff.

**Locations:** `T/identity_ui_e2e.rs:1204–1235`, `U/app/lib/account.integration.test.ts:163–192,217–225`, `U/app/lib/account.ts:24–28`.

**Trigger and expected result.** Load real populated personal credentials and follow the server's opaque cursor.

**Missing proof and consequence.** Playwright injects `page-2`, then fulfills the next response with an empty page. The test could pass with incorrect server cursor transport, row ordering or rendering.

**Smallest correction.** Seed a real continuation through the credential owner, preserve the genuine response and assert exact independently known rows, ordering and absence of unrelated reads after settlement.

### FIND-003-17 — Migrated human entry journeys end at route availability

**Classification:** EVIDENCE_GAP  
**Authority:** RT-6, AC-1, TASK-003 §3.

**Locations:** `U/app/lib/account.integration.test.ts:294–325`, `T/identity_ui_e2e.rs:1372–1450`, `U/app/lib/server/auth/onboarding.integration.test.ts:215–445`, `U/app/lib/server/auth/production-auth.integration.test.ts:460–812`, `P/routes/entry/`, `P/routes/tenant/{LoginPage,InvitationPage,ResetPage,ContactVerifyPage}.tsx`.

**Trigger and expected result.** A visitor completes signup, discovery, invitation, contact verification, recovery or mandatory SSO against the migrated Rust-served SPA.

**Missing proof and consequence.** Five route headings and the pasted-URL journey do not establish form submission, browser binding, policy enforcement, recovery behavior or final session state. Earlier Node-hosted journeys cannot establish those migrated interactions.

**Smallest correction.** Port applicable existing assertions to the Rust-origin fixture. Exercise advertised provider ordering, mandatory SSO and fixed redirects, verified signup, valid and expired or revoked invitations, generic discovery, wrong-browser proofs, recovery contact, reset with and without mail and return to sign-in without automatic authentication. Reuse existing provider and mail fixtures.

### FIND-003-18 — Personal key contract lacks lifecycle proof

**Classification:** EVIDENCE_GAP  
**Authority:** RT-4, RT-6, TASK-003 §§2–3, Account study handoff.

**Locations:** `P/routes/tenant/AccountPage.tsx:72–102,149–213,414–435,516–573`, `U/app/lib/account.integration.test.ts:241–291`, `U/app/lib/browser-contracts.test.ts:71–81`.

**Trigger and expected result.** Submit missing scopes, invalid terms, valid boundary terms and the default term. Dismiss or leave an active disclosure and revoke an issued key.

**Missing proof and consequence.** The existing case observes input defaults, initial scope selection, creation, reload and a revoke notice. It does not establish the transmitted and persisted ceiling and lifetime, rejected submissions, disclosure cleanup during identity changes or effective revocation.

**Smallest correction.** Extend the existing journey with rejected zero-scope and invalid-term submissions, accepted 1-, 30- and 365-day terms, actual metadata, dismissal and transition cleanup, and authoritative post-revocation state. Keep secrets out of diagnostics, persisted captures, URLs, history and caches.

### FIND-003-19 — Assigned visual and responsive states lack comparison evidence

**Classification:** EVIDENCE_GAP  
**Authority:** VIS-1, RT-5, AC-1, TASK-003 §3, `C/design/delivery-sequence.md:62–63`, `C/acceptance.md:357`.

**Locations:** `U/app/lib/account.integration.test.ts:44–92,109–143`, `P/components/WorkspaceShell.tsx:304–456`, `C/tasks/TASK-003-spa-shell.md:135–141`.

**Trigger and expected result.** Inspect the real shell, entry, login, invitation, reset and Account states at 1280, 1440 and the approved narrow width in both themes.

**Missing proof and consequence.** The recorded checks establish useful geometry, font availability, controls and page width. They do not supply assigned-study difference records, populated narrow content behavior, complete focus checks or applicable rendered typography and status observations. Clipped actions and inaccessible states could pass.

**Smallest correction.** Capture and compare the six assigned studies against actual routes and applicable populated, empty and failure states. Record differences, keyboard and focus behavior, local scrolling, visible identity and actions, non-color status and relevant code presentation. No pixel-perfect threshold or additional page scope is imposed.
