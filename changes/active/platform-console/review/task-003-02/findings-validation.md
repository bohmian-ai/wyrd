# TASK-003 remediation closure validation

| Field | Value |
|---|---|
| Review | `task-003-02` |
| Validator | `ponytail-rev` |
| Original task | `TASK-003` |
| Remediation | `TASK-003-R1-spa-shell` |
| Governing specification | `SPEC-platform-console`, approved revision 4 |
| Base | `843fad2544f2a46d2985239cdc0ee0a676304418` |
| Prior candidate | `c2afaab98c2096e02f17ac2dc46a1d09dc6ef847` |
| Candidate | `c573b7a3a272b4784601c3bf892155036f994548` |
| Tested revision | `97039274a1c3faab4f1fed40702ef2500df977fd` |

**FIX_REQUIRED.** Eight prior findings are closed. Eleven remain open. One additional implementation defect has independent focused validation.

The candidate and tested revision have identical `crates`, `scripts` and `mise.toml` objects. Both supplied range ancestors were verified. The intervening specification and readiness records do not change TASK-003's acceptance scope.

## Reference conventions

| Prefix | Repository-relative path |
|---|---|
| `S/` | `crates/wyrd/wyrd-server/` |
| `T/` | `crates/wyrd/wyrd-server/tests/integration/` |
| `U/` | `crates/wyrd/wyrd-server/wyrd-ui/` |
| `P/` | `crates/wyrd/wyrd-server/wyrd-ui/spa/` |
| `E` | `changes/active/platform-console/tasks/TASK-003-spa-shell.md` |
| `A` | `crates/wyrd/wyrd-server/wyrd-ui/app/lib/account.integration.test.ts` |
| `R1` | `changes/active/platform-console/review/task-003-01/remediation.md` |
| `C/` | `changes/active/platform-console/` |

Source locations refer to the candidate unless explicitly qualified. References to recorded runs identify implementer-supplied evidence. The review independently checked source and assertions. It did not rerun the complete build, Postgres or Chromium lanes.

## Closure matrix

| Finding | Disposition | Source, assertions and execution assessment |
|---|---|---|
| FIND-003-1 | **OPEN** | `U/vite.spa.config.ts:27`, `U/tsconfig.spa.json:12` resolve the current tenant source used by `P/lib/session.ts:6`. `E:169–170` establishes clean standalone Vite and a consuming binary build. The clean release bundle required by `R1:340–350` remains unrecorded. |
| FIND-003-2 | **CLOSED** | `S/build.rs:194–269,539–581` covers required paths, directory changes, dependency lockfile, shared sources and canonical problem bytes. `S/src/http/spa.rs:516–775` exercises absence, stale inputs, identical rewrites, projection divergence, lockfile edits, deletion and rebuild. `E:169–174,179–180` records the applicable executions. |
| FIND-003-3 | **OPEN** | `S/src/http/spa.rs:777–903` and `scripts/checks/verify-spa-rebuild.sh:41–104` establish real same-path Cargo consumption, served HTML and JS equality, changed fingerprints, current 304 and prior-validator 200. `E:174` records both fingerprints. The source mutation and cleanup at script lines 7–14,58–78 violate the isolated-fixture requirement in `R1:96–105`. |
| FIND-003-4 | **CLOSED** | `T/pg_router_smoke.rs:2666–2775,3313–3442` checks composed callbacks, problem bodies, private responses and cache policy. `T/pg_browser_sessions.rs:676–917,1100–1590,1879–2233,2636–2674,2675–3110` covers the selected authentication boundaries. `crates/wyrd-spec/src/auth/browser.rs:434` and `S/src/auth/browser.rs:1629` supply the focused predicate and callback tests. `E:171,176–178` records successful executions. |
| FIND-003-5 | **OPEN** | `T/pg_browser_sessions.rs:3127–3380` supplies useful positive controls, real requests, zero submissions, populated IDs and constant relative counts. Its EXPLAIN at `3426–3443` changes the production SQL in `crates/wyrd/wyrd-sql/src/queries/auth/api_keys.rs:96–119`. Counts at `3317–3346` are learned from the first execution. `E:155,177` supplies neither the actual statement totals nor a production-query plan. |
| FIND-003-6 | **CLOSED** | `P/router.tsx:29–85,99–239` applies the guard to real lazy routes. `P/components/PreloadErrorBanner.tsx:13–42` owns explicit reload and dismissal. `A:797–818` interrupts a real Home chunk, checks the unchanged URL and mounted draft, dismisses and explicitly reloads. `E:156,178` records execution. |
| FIND-003-7 | **OPEN** | `P/routes/entry/WorkspacesPage.tsx:19–53`, `SignupPage.tsx:22–68`, `P/lib/queries.ts:67–93` and `U/app/lib/onboarding.ts:51–62,174–175,239–243` correct substantial parts of the finding. `A:727–782` exercises methods recovery. The continuation Retry at `P/routes/entry/WorkspacesVerifyPage.tsx:45–50,79–83` is hidden by `U/app/components/onboarding.tsx:75–95,211–224` during the failure it handles. `E:157,178` does not establish continuation recovery or cancellation. |
| FIND-003-8 | **CLOSED** | `P/lib/problems.ts:59–64` distinguishes the typed password refusal. `P/routes/tenant/AccountPage.tsx:229–249` preserves correction and tears down on success. `P/query-lifecycle.test.ts:180–216` and `A:670–706` exercise classification, wrong-password correction, sibling teardown and new-password authentication. `A:612–641` separately checks the expiry response path. `E:158,178,180` records execution. |
| FIND-003-9 | **OPEN** | `P/lib/session.ts:52–112,264–269,300–338`, `P/routes/tenant/TenantLayout.tsx:146–185`, `LoginPage.tsx:84–93`, `InvitationPage.tsx:66–75`, `ResetPage.tsx:78–83` and `AccountPage.tsx:253–269` implement the intended distinctions. `A:845–852,1116–1121,1257–1260` gives credible switch and reset evidence. `A:1295–1317` opens the sibling after provider completion and performs no second login. `E:159,165,178` overstates the observed notification coverage. |
| FIND-003-10 | **CLOSED** | `P/routes/tenant/TenantLayout.tsx:107–144,177–187,256–278` routes restoration and manual retry through the same successful reconciliation path. `A:879–900` exhausts unavailable responses, checks hidden profile and restores the same viewer manually. `E:160,178` records execution. Real delayed Back isolation remains separately open under FIND-003-15. |
| FIND-003-11 | **CLOSED** | `P/components/WorkspaceShell.tsx:111–126,358–391` uses the modal dialog owner and trigger restoration. `A:158–193` drives keyboard opening, forward and reverse traversal, Escape, restored focus, eight entries and breakpoint dismissal. `E:161,178` records execution. |
| FIND-003-12 | **CLOSED** | `P/lib/session.ts:341–362`, `P/routes/tenant/TenantLayout.tsx:205–221,285–304` and `AccountPage.tsx:276–284,620–624` share one logout operation. `P/query-lifecycle.test.ts:220–272` exercises successful, already-ended, ambiguous and unavailable outcomes at that owner. `A:555–579,937–948` exercises real shell logout. `E:162,178,180` supplies sufficient shared-owner evidence. |
| FIND-003-13 | **OPEN** | `U/app/lib/spa-recorder.ts:109–180,183–217,235–261,317–330`, `P/recorder.test.ts:34–97` and `A:233–255,258–410` establish useful measurement machinery and live controls. `A:348–380` excludes selected-session traffic from warm and cursor limits. `E:163,178` contains no measured cold/warm milliseconds or complete failure/cancellation totals. |
| FIND-003-14 | **OPEN** | `P/query-lifecycle.test.ts:19–115,118–216` exercises real Query objects, deduplication, backoff, eviction and terminal failures. `A:309–336` counts modules and session independently without comparing their intervals. The focus/reconnect case lacks a mounted client, and the stale case explicitly fetches instead of exercising return. Confirmed mutation invalidation lacks an affected-only request assertion. `E:163,178,180` cannot establish these observations. |
| FIND-003-15 | **OPEN** | `crates/wyrd/wyrd-testing/src/request_gate.rs:105–110,123–180,189–202`, `crates/wyrd/wyrd-testing/src/server.rs:4942–4954` and `T/identity_ui_e2e.rs:1432–1461` provide a real bound-server gate. `A:845–948` tests different events than the required delayed transitions. The only asserted cancellation follows closing a separate tab. `E:164,172,178` overstates closure. |
| FIND-003-16 | **OPEN** | `T/identity_ui_e2e.rs:1241–1295,1450–1453`, `U/app/lib/account.ts:24–28`, `P/routes/tenant/AccountPage.tsx:489–503` and `A:289–295,341–388` establish genuine 50+5 paging, exact IDs, rendered ordering and one-row results. `A:363–368` checks product traffic alone. The selected-session repeat confirmed under FIND-003-20 prevents cursor-only closure. `E:164,177–178` records the passing partial assertions. |
| FIND-003-17 | **OPEN** | `T/identity_ui_e2e.rs:1432–1517`, `A:1021–1135,1138–1266,1268–1321` establish substantial migrated access coverage. The browser exercises revoked and valid invitations, successful provider completion, signup, discovery, contact and reset. It never compares advertised provider order, conditionally checks mandatory SSO, and omits the expired invitation journey. `E:165,178` does not establish those remaining cases. |
| FIND-003-18 | **CLOSED** | `P/routes/tenant/AccountPage.tsx:73–80,95–103,171–219,426–429,531–558` keeps disclosure in transient component state and issues explicit scope and duration. `A:441–535,539–610,612–664` checks invalid submissions, three effective lifetimes, authoritative metadata, disclosure cleanup, token exchange before and after revocation and persisted revocation. `E:166,177–178` records execution. |
| FIND-003-19 | **OPEN** | `P/components/WorkspaceShell.tsx:332–391,469–471`, `P/routes/tenant/AccountPage.tsx:433–484` and `A:143–209,954–1015` establish useful layout, navigation and typography observations. `E:167,178` reports screenshots without study differences. Prior `A:124–127` at `c2afaab98` measured all four dimensions. The replacement omits direct sidebar, header and status-height checks. |
| FIND-003-20 | **OPEN** | New independently validated implementation defect. `P/router.tsx:187–200`, `P/lib/queries.ts:40–54` and `A:348–380` permit repeated selected-session reads on same-tenant navigation. The focused installed-dependency probe observed cumulative session requests of 1, 2, 3 and 4 across cold entry, cursor, Home and Account return. |

## Canonical open findings

### FIND-003-1 — Clean release build remains unverified

**Classification** `EVIDENCE_GAP`  
**Authority** RT-1, TASK-003 §1, `R1:340–350`.

The tenant dependency defect is corrected. The standalone and consuming builds deserve credit.

`scripts/build.sh:33–65` additionally performs frozen installation, the release-profile cloud build, legacy preparation and bundle assembly. `E:169–180` records standalone Vite, a normal binary build, legacy build and shell syntax checking. It does not record `mise exec -- scripts/build.sh bundle` from a clean checkout.

The installed artifact is an explicit acceptance boundary. A syntax check cannot establish successful assembly.

**Smallest correction.** Execute the prescribed bundle in a disposable checkout without generated UI outputs. Record the revision, command and successful result. No additional packaging implementation is required unless that run exposes a failure.

### FIND-003-3 — Rebuild verification mutates its invoking checkout

**Classification** `VIOLATION`  
**Authority** RT-1, immutable candidate procedure, `R1:96–105`.

The same-path HTTP rebuild proof is credible. Preserve it.

`scripts/checks/verify-spa-rebuild.sh:7–14,58–78` creates a fixed probe under the invoking `spa/` source directory, overwrites that pathname, unconditionally removes it on EXIT and rewinds the directory modification time. `mise.toml:1393–1395` provides no isolation. A pre-existing file at that path can be removed even if the first build fails before the probe is created.

`E:174` establishes the two served builds but supplies no disposable-checkout evidence.

**Smallest correction.** Isolate source mutation in a disposable source checkout or equivalent fixture. Preserve the same output path, real Cargo rebuild, stale refusal and HTTP observations. Ensure cleanup cannot remove pre-existing caller files or alter caller timestamps.

A separate focused reviewer confirmed this issue and the existing four-test module count. It remains under the original rebuild finding.

### FIND-003-5 — Account work evidence does not establish the actual SQL plan or fixed counts

**Classification** `EVIDENCE_GAP`  
**Authority** READ-1, READ-3, DATA-1, AC-P, `R1:123–141`, repository testing rules.

`S/src/components/principals/accounts.rs:119–151` invokes `page_api_key_metadata`. Its SQL at `crates/wyrd/wyrd-sql/src/queries/auth/api_keys.rs:103–118` filters by principal and cursor within `TenantConn`.

`T/pg_browser_sessions.rs:3426–3443` instead supplies an additional explicit `data_tenant_id` predicate. That predicate constrains the leading column of `auth_api_keys_page`, defined at `crates/wyrd/wyrd-sql/migrations/20261102000000_local_users_personal_keys.sql:160–161`. The test therefore cannot establish the planner's treatment of the actual production statement under its tenant policies.

The measured HTTP calls, SQL and Oracle positive controls, exact credential results and absence of per-row growth are credible. However, `T/pg_browser_sessions.rs:3296–3346,3368–3372` derives the expected statement counts and buckets from the initial measurement. A fixed additional statement on every request passes. `E:155` reports no numerical per-operation SQL totals.

**Smallest correction.** Exercise the actual SQL owner and tenant context in the seeded plan check. Pin independently established statement and work-class counts for the five operations and continuation. Record the observed totals and retain positive controls, exact populated results and zero Bifrost submissions. No migration is authorized.

### FIND-003-7 — Discovery continuation recovery is unreachable

**Classification** `INCORRECT`  
**Authority** RT-4, RT-6, READ-2, PERF-1, `R1:174–190`.

After successful browser-bound discovery, request another page and exhaust transient GET retries.

`P/routes/entry/WorkspacesVerifyPage.tsx:45–50,79–83` supplies the continuation problem to `Proof` and places Retry inside its children. `U/app/components/onboarding.tsx:211–224` passes that problem to `Entry`. `Entry:75–95` suppresses all children for a 5xx problem.

The user loses the existing workspace list and the only continuation Retry control. A failed continuation can strand the user after the one-time proof has already been consumed.

The methods recovery journey at `A:727–782` does not reach this path. The new AbortSignal wiring also lacks an observed departure during an eligible entry GET.

**Smallest correction.** Keep accepted discovery results and continuation recovery accessible during transient failure through the existing `Proof` and `Entry` owners. Exercise exhaustion, manual continuation retry, preserved earlier results, cancellation on departure and absence of automatic proof resubmission.

### FIND-003-9 — Provider and expiry sibling reconciliation remain unproven

**Classification** `EVIDENCE_GAP`  
**Authority** RT-4, RT-6, `C/design/ui-architecture.md:253–257,308–319`, `R1:192–213`.

The implementation now distinguishes local switching, provider return, reset and expired sessions. Continue to credit the independent source-tab draft and reset assertions.

`A:1295–1305` completes the initial provider login. `A:1307–1317` then opens a sibling, observes its initial profile and closes it. The second provider login described by the comment never occurs. `P/query-lifecycle.test.ts:276–299` verifies marker bookkeeping, without observing an existing sibling's response.

`A:619–641` simulates an Account 401 in one tab. It does not establish that detected loss of a live selected session reconciles an already-open sibling.

A missing notification or unchanged same-viewer cache could pass every recorded assertion.

**Smallest correction.** Establish the sibling before the credential transition. Complete provider sign-in again, observe the affected sibling reconcile and prove the prior state is discarded. Cover same-viewer and changed-viewer behavior, confirmed session loss and unaffected tenant state. Preserve the fixed callback destination and avoid ordinary Home notifications.

### FIND-003-13 — Whole-interaction measurement omits required observations

**Classification** `EVIDENCE_GAP`  
**Authority** AC-P, TASK-003 §2, revision-4 `C/acceptance.md:350–355`, `R1:223–237`.

The recorder now observes browser request events, classifies traffic, tracks completion and provides useful failure controls. The four-request barrier and live serialized-sibling control merit credit.

Three remaining omissions affect acceptance.

- `U/app/lib/spa-recorder.ts:85–89,258–261` separates the selected session from product traffic. `A:348–380` checks only product limits for paging and warm navigation. It permits the repeated session work in FIND-003-20.
- `U/app/lib/spa-recorder.ts:203–217` declares settlement after 300 ms of inactivity. The second retry delay is 500 ms at `P/lib/query.ts:37–40`. A measurement started before a failing read can finish before its last retry. The live retry and cancellation journeys at `A:727–759,860–870` do not use the recorder through those outcomes.
- `A:304–311,375–380` computes diagnostic times, but `E:163,178` supplies only aggregate test runtime. The task record lacks cold and warm first-useful and settlement measurements and corresponding complete attempt totals.

**Smallest correction.** Measure through observable terminal success, exhausted failure or cancellation, including scheduled retries. Check selected-session and product totals separately on each interaction. Record sanitized cold/warm milliseconds and attempt totals. Retain the existing controls and avoid an absolute latency threshold.

### FIND-003-14 — Query lifecycle proof skips the behavior being claimed

**Classification** `EVIDENCE_GAP`  
**Authority** RT-4, PERF-1, AC-P, AC-I, `R1:239–256`.

`A:309–336` establishes a selected-session request and module traffic. The actual parallel-path assertion contains only the four product operations. `U/app/lib/spa-recorder.ts:85–89` additionally categorizes every asset as a module. A serial session lookup followed by route download can pass.

`P/query-lifecycle.test.ts:19–75` creates a QueryClient and an observer but never mounts the client before toggling focus and connectivity. The QueryClient's normal manager subscriptions are therefore absent. `P/query-lifecycle.test.ts:67–102` explicitly calls `fetchQuery` while the original observer remains subscribed, instead of exercising a stale return.

`P/routes/tenant/AccountPage.tsx:193,216` invalidates credentials after confirmed changes. The key journey does not count the resulting requests or exclude unrelated refreshes.

The existing tests do establish pending coalescing, fresh reuse, observer data, inactive eviction, actual retry scheduling, cancellation and terminal failure behavior.

**Smallest correction.** Demonstrate overlap against the actual lazy route request, exercise a mounted client through stale return and focus/reconnect, and measure the confirmed credential mutation through affected-only refresh. Retain the existing retry and retention proofs.

### FIND-003-15 — Delayed transitions and populated refusal are not exercised

**Classification** `EVIDENCE_GAP`  
**Authority** RT-4, RT-5, READ-2, PERF-1, AC-P, AC-1, `R1:258–276`.

The bound-server gate is useful and its cancellation counter is observable. The journey does not hold that work across the required events.

| Required transition | Actual assertion |
|---|---|
| Workspace switch | `A:845–852` switches before arming the gate. It verifies destination and source draft without outstanding work. |
| Sibling logout | `A:937–948` signs out after the gate has been reset. |
| Back restoration | `A:872–877` completes Back and observes the old profile before installing the unavailable route at `879–890`. `A:891–900` separately dispatches synthetic `pageshow`. |
| Same-user relogin | `A:920–935` reloads the existing tab, creates another tab and releases the held request before the new tab opens Account. No login occurs during this sequence. |
| Populated refusal | `A:902–918` conditionally clicks Older keys, which requests a different cursor key under `P/lib/queries.ts:28–29`. The previous populated key is never refused or checked for eviction. |
| Server cancellation | `A:860–870` closes a separate browser tab. This demonstrates transport cancellation on tab destruction alone. |

`P/spa.test.ts:84–113` provides useful isolated controller evidence. It cannot establish these live transitions, late-response ordering or absence of stale private state during reconciliation.

**Smallest correction.** Use the existing gate across each required transition. Observe cancellation before releasing old work, actual identity replacement and absence of stale DOM, cached results and Recent. For Back, install the delay before restoration and observe the hidden interval. For refusal, populate and refuse the same query key, then demonstrate eviction and independent profile survival. Remove conditional omission of required assertions.

### FIND-003-16 — Cursor-only work remains unestablished

**Classification** `EVIDENCE_GAP`  
**Authority** READ-1, READ-3, AC-P, TASK-003 §1, `R1:276`.

The fabricated continuation is gone. Preserve the independently seeded IDs, exact rendered names, returned cursor, empty continuation and one-row workspace assertions at `A:289–295,341–388`.

`A:363–368` applies the prohibition on `/auth/browser/session` to the product slice only. `U/app/lib/spa-recorder.ts:87,259–260` removes the selected-session request before that assertion. The prior candidate's `A:221` counted all requests.

The browser can consequently perform an additional session read and still pass the cursor-only limit. FIND-003-20 establishes that it does.

**Smallest correction.** After settlement, assert exactly the genuine continuation request across Account data and session traffic. Retain the independent result and ordering checks. Correct the repeated request at its router owner under FIND-003-20.

### FIND-003-17 — Migrated provider ordering, mandatory policy and expired invitation coverage remain incomplete

**Classification** `EVIDENCE_GAP`  
**Authority** RT-6, AC-1, TASK-003 §3, `R1:278–299`.

The migrated journeys now establish substantially more than route availability. Credit the submitted invitation, mail, recovery, discovery, reset and provider actions.

`A:1285–1293` reads only `password` and `company_sso` from the methods response. It neither obtains nor compares the ordered provider array with the rendered controls. The mandatory-password exclusion is conditional on the observed response. A regression that re-enables password access in the mandatory fixture can bypass the assertion.

`A:1057–1077` covers revoked and valid invitations. It does not exercise expired invitation entry. TASK-002's recorded server proof at `C/tasks/TASK-002-identity-authorization.md:185` and `T/pg_browser_sessions.rs:1640–1668` remains valid for server enforcement. AC-1 separately calls for the migrated human journey.

`A:1138–1142` can return successfully without mail configuration. Preserve the recorded managed Mailpit run, but make the required fixture presence observable when executing the acceptance selection.

**Smallest correction.** Use independently configured advertised order and mandatory SSO expectations. Exercise expired invitation entry through the SPA. Retain the existing server-only expiry guarantees and cite applicable predecessor reset-expiry proof or execute the missing case. Ensure the focused acceptance run cannot silently omit required mail or provider journeys.

### FIND-003-19 — Visual comparisons and retained geometry checks remain incomplete

**Classification** `EVIDENCE_GAP`  
**Authority** VIS-1, RT-5, AC-1, revision-4 `C/acceptance.md:357`, `R1:316–333`, `AGENTS.md:202–203`.

`A:954–1015` captures four signed-out route defaults and populated Account at the assigned widths and themes. It checks page width, heading visibility and one machine-value font. The screenshot operation is conditional. `E:167` reports 30 screenshots outside the repository without recording differences against the assigned studies.

The test does not establish accessible local table scrolling, retained narrow actions and identity, or the assigned empty, failure, editor, recovery and switching states. The assigned Account review at `C/design/new_style/account/review.md:3–13,22–26` identifies those states.

The old `A:124–127` directly checked rail, sidebar, header and status dimensions. The new `A:196–206,233–248` checks the rail and resize behavior but removes direct measurements of the initial sidebar, header and status line.

**Smallest correction.** Restore the existing geometry assertions. Compare the assigned states at all requested widths and themes, record concrete differences and verify local scrolling, visible actions, identity, focus, status and applicable code presentation. Preserve the new dialog checks. No pixel-difference threshold or new visual scope is required.

### FIND-003-20 — Same-tenant navigation repeats selected-session work

**Classification** `INCORRECT`  
**Authority** RT-4, PERF-1, READ-3, AC-P, TASK-003:61–62,90–92,102–104.

Start on authenticated Account, follow Older keys, navigate Home and return to Account while the same workspace session remains active.

`P/router.tsx:187–200` invokes `prefetchQuery(selectedSessionQueryOptions(...))` from the parent `beforeLoad` on every valid tenant match. `P/lib/queries.ts:40–54` gives that query `staleTime: 0`. `P/routes/tenant/AccountPage.tsx:496–503` and `TenantHomePage.tsx:24–30` use the affected navigation paths.

The installed dependency versions are pinned in `U/pnpm-lock.yaml:1345,1381`. A separate focused reviewer traced retained-parent execution through router-core `src/load-client.ts:389–453,1994–2017` and stale fetch execution through query-core `src/queryClient.ts:679–704` and `src/query.ts:567–581`.

An independent read-only memory-router experiment using those installed dependencies and the same parent/query options observed the following cumulative selected-session fetch counts.

| Interaction | Expected | Observed |
|---|---:|---:|
| Cold Account | 1 | 1 |
| Credential continuation | 1 | 2 |
| Home | 1 | 3 |
| Fresh Account return | 1 | 4 |

This focused experiment corroborates the source path. It is separate from the recorded Chromium run.

`A:348–380` permits the extra work because `U/app/lib/spa-recorder.ts:85–89,258–261` excludes selected-session requests from its product assertions.

**Smallest correction.** Reuse the already confirmed live selected session during ordinary same-tenant navigation. Preserve cold parallel startup, explicit target selection, identity teardown, expiry and restoration reconciliation. Assert zero additional selected-session reads during cursor changes and fresh navigation.

## Scope reconciliation

The original exclusions remain intact. No TASK-003B removal, TASK-004 analytical journey, populated Recent destination, later administration workflow or final image certification is required here. Rejected DOM-4 remains excluded.

No additional production wait on PostgreSQL, Scribe, object storage or Vault was identified in the remediation. The new HTTP gate is test-only. FIND-003-20 concerns repeated browser session work through an existing endpoint.
