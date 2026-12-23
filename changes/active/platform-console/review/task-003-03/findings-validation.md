# TASK-003 R2 independent closure validation

| Field | Value |
|---|---|
| Review | `task-003-03` |
| Original task | `TASK-003` |
| Remediation | `TASK-003-R2-spa-shell` |
| Governing specification | `SPEC-platform-console`, approved revision 4 |
| Base | `843fad2544f2a46d2985239cdc0ee0a676304418` |
| Prior candidate | `c573b7a3a272b4784601c3bf892155036f994548` |
| Candidate | `c210dfc68e29b97d0b12642c266b8c74b2f56659` |
| Tested revision | `fa923d1a9025153e0fd02ca10b3d6a74b40ae849` |
| Verdict | **FIX_REQUIRED** |

Six prior findings close. Eight previously closed findings retain their accepted evidence. Six prior evidence gaps remain open. One newly discovered regression received independent focused confirmation.

## Reference conventions

| Prefix | Repository-relative path |
|---|---|
| `C/` | `changes/active/platform-console/` |
| `S/` | `crates/wyrd/wyrd-server/` |
| `T/` | `crates/wyrd/wyrd-server/tests/integration/` |
| `U/` | `crates/wyrd/wyrd-server/wyrd-ui/` |
| `P/` | `crates/wyrd/wyrd-server/wyrd-ui/spa/` |
| `A` | `crates/wyrd/wyrd-server/wyrd-ui/app/lib/account.integration.test.ts` |
| `E` | `changes/active/platform-console/tasks/TASK-003-spa-shell.md` |
| `R2` | `changes/active/platform-console/review/task-003-02/remediation.md` |

Source references denote the reviewed candidate unless another revision is explicitly identified.

## Closure record

| Finding | Disposition | Source and evidence assessment |
|---|---|---|
| FIND-003-1 | **CLOSED** | `scripts/build.sh:33–65`, `E:217–218`. Clean release bundle, standalone SPA and required consuming binary execution are recorded separately. |
| FIND-003-2 | **CLOSED — preserved** | `S/build.rs:194–269,539–581`, `S/src/http/spa.rs:516–775`. Prior freshness, failure, projection, deletion and rebuild coverage remains applicable. |
| FIND-003-3 | **CLOSED** | `scripts/checks/verify-spa-rebuild.sh:7–127`, `S/src/http/spa.rs:777–903`, `E:219`. Disposable checkout isolates the mutation while retaining actual Cargo embedding and HTTP validator proofs. |
| FIND-003-4 | **CLOSED — preserved** | `T/pg_router_smoke.rs:2666–2775,3313–3442`, `T/pg_browser_sessions.rs:676–917,1100–1590,1879–2233,2636–3110`. Existing Origin, bearer, callback, ambiguity and private-response cases remain intact. |
| FIND-003-5 | **OPEN — revised** | Fixed numerical ceilings and production-query plan are accepted. The statement classifier does not distinguish actual work classes. |
| FIND-003-6 | **CLOSED — preserved** | `P/router.tsx:29–85`, `P/components/PreloadErrorBanner.tsx`, `A:976–997`. Real missing chunk, retained draft, dismissal and explicit reload remain covered. |
| FIND-003-7 | **CLOSED** | `P/routes/entry/WorkspacesVerifyPage.tsx:45–100`, `A:832–961`. Real browser-bound discovery retains the previous page, exposes retry and appends the genuine continuation after exhaustion. |
| FIND-003-8 | **CLOSED — preserved** | `P/lib/problems.ts`, `P/routes/tenant/AccountPage.tsx:229–249`, `A:519–814`. Password correction, subsequent success and termination behavior retain the credited assertions. |
| FIND-003-9 | **OPEN — revised** | Provider completion, changed-viewer replacement and expiry now run. Same-viewer provider replacement remains insufficiently distinguished from retaining the existing profile. |
| FIND-003-10 | **CLOSED — preserved** | `P/routes/tenant/TenantLayout.tsx:109–146`, `A:1076–1090`. Manual retry after unavailable reconciliation preserves the version-zero regression coverage. Actual restoration timing remains under FIND-003-15. |
| FIND-003-11 | **CLOSED — preserved** | `P/components/WorkspaceShell.tsx`, `A:148–258`. Keyboard traversal, Escape, restored focus, desktop transition and navigation controls remain exercised. |
| FIND-003-12 | **CLOSED — preserved** | `P/lib/session.ts:341–362`, `P/query-lifecycle.test.ts:198–318`, `A:1224–1250`. Shared logout outcomes and real sibling logout retain applicable proof. |
| FIND-003-13 | **OPEN — revised** | Cold and warm measurement, selected-session bounds, retry exhaustion and live controls are accepted. Browser cancellation recording remains untested through settlement. |
| FIND-003-14 | **CLOSED** | `P/query-lifecycle.test.ts:19–197`, `A:362–391,582–618`. Mounted focus and reconnect, stale observer return, pending reuse, eviction, retry timers, lazy overlap and affected-only mutation refresh are exercised. |
| FIND-003-15 | **OPEN — revised** | Real switch and sibling logout cancellation are accepted. Actual restoration privacy, refusal eviction and terminal late-response isolation remain inadequately observed. |
| FIND-003-16 | **CLOSED** | `A:334–343,397–426,472–477`. Genuine cursor, exact 50+5 results, ordered names and independent selected-session and product budgets are established. |
| FIND-003-17 | **OPEN — revised** | Advertised order, mandatory SSO, managed fixtures and reset cases are materially improved. Expired invitation refusal and a lost exact status assertion remain. |
| FIND-003-18 | **CLOSED — preserved** | `P/routes/tenant/AccountPage.tsx`, `A:519–814`. Explicit scope, duration boundaries, disclosure, exchange, revocation and persisted changes retain prior behavioral proof. |
| FIND-003-19 | **OPEN — revised** | Geometry is restored and comparison evidence expanded. The six empty-state observations cannot establish their claimed state or error count. |
| FIND-003-20 | **CLOSED** | `P/router.tsx:188–202`, `TenantLayout.tsx:78–90,109–146`, `P/query-lifecycle.test.ts:320–372`, `A:397–440`. Same-tenant navigation and cursor changes reuse the confirmed session. |
| FIND-003-21 | **OPEN — confirmed new regression** | Existing default browser launcher does not provision the newly mandatory identity fixtures. Independently confirmed through the actual caller chain. |

## Canonical retained findings

### FIND-003-5 — Account SQL work classes are not meaningfully distinguished

**Validation:** REVISED  
**Classification:** EVIDENCE_GAP  
**Authority:** READ-1, READ-3, PERF-2, AC-P, `R2 §2`.

**Starting conditions and trigger**

Execute the five Account operations against independently seeded workspaces and request the genuine credential continuation.

**Expected**

The measurement distinguishes authorization, coordination and product work in addition to enforcing absolute statement totals and zero analytical submissions.

**Actual evidence**

`T/pg_browser_sessions.rs:3271–3311` discards the captured handler information and assigns statements using the first recognized table-name substring.

The production tenant binding uses `set_config` at `crates/wyrd/wyrd-sql/src/tenant_conn.rs:20–23,103–106`. The test's `set local` classifier misses that operation.

All eight methods statements fall into `other`, despite the tenant resolution, policy and provider work performed through `S/src/auth/social.rs:76–97` and the underlying authentication owners.

The credential bucket combines shared authentication work with the actual credential page.

A substitution between work classes that preserves the overall statement count can pass.

**Accepted evidence**

- Fixed statement totals of 9, 9, 10, 8 and 9.
- Ten statements on credential continuation.
- SQL and Oracle positive controls.
- Independently seeded credential identities at the required sizes.
- Zero Bifrost submissions.
- Normal-planner restricted tenant execution at `T/pg_browser_sessions.rs:3424–3506`, matching the production query at `crates/wyrd/wyrd-sql/src/queries/auth/api_keys.rs:96–119`.

**Consequence**

The reported totals constrain overall work but cannot establish the separately required authorization, coordination and product-read accounting.

**Smallest correction**

Use captured owner information or actual SQL shape to classify the measured operations. Pin the meaningful classes independently and retain the existing numerical ceilings and plan proof.

No production SQL change or migration is indicated.

The focused SQL reviewer independently confirmed this residual gap.

### FIND-003-9 — Same-viewer provider completion can retain the previous profile without failing the journey

**Validation:** REVISED  
**Classification:** EVIDENCE_GAP  
**Authority:** RT-4, RT-6, `R2 §5`.

**Starting conditions and trigger**

Populate an existing sibling with Alice's Account, then complete another real provider login as Alice.

**Expected**

The affected sibling reconciles the replacement session and discards previous identity-owned state, even when the displayed principal remains Alice.

**Actual evidence**

`A:1754–1789` performs the repeated provider login and observes a successful selected-session response and Alice's visible identity.

The existing fresh Alice profile already satisfies the final identity assertion. Retaining that profile while performing the session request can pass.

The same-user password relogin scenario exercises a different transition and cannot independently establish provider notification behavior.

**Accepted evidence**

- Actual provider completion with an already-open sibling.
- Changed-viewer replacement from Alice to Bob.
- Unaffected workspace isolation.
- Ordinary Home navigation without a new notification.
- Confirmed expiry reconciliation.
- Existing local switch and reset behavior.

Relevant observations appear at `A:1024–1039,1252–1290,1694–1709,1771–1809`.

**Consequence**

The current assertions cannot distinguish a legitimate replacement from reuse of prior private state following same-viewer provider completion.

**Smallest correction**

Establish distinguishable old-client state before the second provider login. Observe its disappearance or a fresh independently authoritative product result in the existing sibling after the fixed provider return.

The evidence gap concerns the provider transition specifically. Existing password, expiry and changed-viewer proof remains credited.

### FIND-003-13 — Browser cancellation is outside the recorded interaction

**Validation:** REVISED  
**Classification:** EVIDENCE_GAP  
**Authority:** AC-P, TASK-003 §2, `R2 §4`.

**Starting conditions and trigger**

Start an eligible methods request, hold it at the Rust request gate and navigate away.

**Expected**

The browser recorder observes dispatch, cancellation and terminal settlement. The server observes cancellation. No automatic retry follows.

**Actual evidence**

`A:832–879` disposes the retry recorder at line 867 before the cancellation case begins.

The subsequent case observes the Rust gate and resets it after checking cancellation. It does not establish the recorder's cancellation classification or absence of another attempt through settlement.

The switch and logout cases at `A:1024–1034,1224–1246` also lack browser recording through cancellation.

An implementation with broken browser cancellation classification could pass the entire recorded journey.

**Accepted evidence**

- Separate selected-session and product budgets.
- Real lazy-module overlap.
- Cold and warm measurements.
- Live extra-request and serialized-sibling controls.
- Retry exhaustion and successful manual recovery.
- The shared 250 ms and 500 ms retry scheduling assertions.
- Real server cancellation observations.

**Consequence**

The shared measurement mechanism has no executable proof that its reported cancellation results reflect the actual browser lifecycle.

**Smallest correction**

Keep the recorder active from before dispatch until observable cancellation and settlement. Correlate the browser result with the existing Rust gate and assert the absence of retry attempts.

Reuse the existing scenario and measurement owner.

### FIND-003-15 — Three delayed identity observations remain non-discriminating

**Validation:** REVISED  
**Classification:** EVIDENCE_GAP  
**Authority:** RT-4, READ-2, PERF-1, AC-1, TASK-003 §2, `R2 §5`.

#### Actual restoration

`A:1047–1090` installs the delayed session response before navigating Back. After same-document navigation reaches Account, it dispatches a synthetic persisted `pageshow` before awaiting the held request or checking private visibility.

`P/router.tsx:188–202` reuses the confirmed active tenant. `P/routes/tenant/TenantLayout.tsx:182–192` handles the persisted page event.

A temporary reveal of cached Account content before the artificial event can pass.

The existing version-zero manual recovery case remains valuable and accepted.

**Required observation:** Drive actual protected restoration with the delay installed and observe privacy from restoration through successful confirmation. Preserve the synthetic regression case separately where needed.

#### Populated resource refusal

`A:1092–1141` populates credentials, invalidates the query, receives a refusal and observes a subsequent GET after returning.

`P/routes/tenant/AccountPage.tsx:193,433–445` invalidates the credential query and suppresses rows on error. An invalidated entry can refetch on return even when the refusal consumer at `AccountPage.tsx:122–124` fails to evict it.

`P/spa.test.ts:84–103` establishes the helper's behavior in isolation.

The observed subsequent GET cannot distinguish eviction from ordinary invalidated-query refetch.

**Required observation:** Establish removal of the populated normalized entry through the actual refusal consumer. Preserve independent profile and session state.

#### Same-user relogin

`A:1163–1219` performs a genuine second login and observes independently distinguishable replacement content.

The delayed route fulfillment suppresses errors. The final observation waits for document readiness and a fixed 150 ms delay.

Neither successful late delivery nor terminal cancellation is established before the final private-state assertion.

**Required observation:** Await the actual terminal outcome of the old request, then verify the replacement result and absence of stale content or cache population.

#### Accepted evidence

- Real cancellation caused by local workspace switching.
- Real cancellation caused by sibling logout.
- Independent source-tab draft retention.
- Destination identity, canonical Home URL and direct Account entry.
- Genuine second login and replacement marker.
- Existing version-zero reconciliation recovery.

**Consequence**

A stale reveal, retained refused entry or delayed write occurring outside the observation window can escape detection.

**Smallest correction**

Strengthen the three affected observations using existing browser, Query and request-gate owners. Production changes are required only if those observations expose a defect.

The lifecycle and domain reviewers independently corroborated the delayed restoration and terminal-response gaps.

### FIND-003-17 — Expired invitation refusal and exact provider status remain insufficiently protected

**Validation:** REVISED  
**Classification:** EVIDENCE_GAP  
**Authority:** RT-6, AC-1, TASK-003 §3, `R2 §6`, prior assertion preservation.

#### Expired invitation

`A:1522–1529` submits a backdated invitation and checks for an alert while remaining on the signup path.

A generic unavailable response can satisfy those observations. The case does not establish the intended invitation refusal or demonstrate that the attempted signup granted no authenticated access.

The independently backdated fixture is accepted.

**Required observation:** Observe the real expected invitation refusal and verify absence of unintended authenticated access before proceeding to the valid invitation.

#### Lost mixed-SSO status assertion

At `c573b7a3a`, `A:1286–1289` explicitly required HTTP 200 from the mixed-SSO methods operation.

The replacement at `T/identity_ui_e2e.rs:1829–1844` parses and checks the response body without asserting the exact status. `P/lib/session.ts:152–161` treats successful HTTP statuses generically.

The original response-status assertion has therefore been weakened.

**Required observation:** Restore exact HTTP 200 alongside the existing mixed-SSO body and policy assertions.

#### Accepted evidence

- Independently configured Google and GitHub provider ordering.
- Mandatory SSO expectations on login and invitation surfaces.
- Real provider completion.
- Managed mail and provider prerequisites.
- Expired reset submission.
- Existing valid and revoked invitation, discovery, signup, contact verification and recovery journeys.

**Consequence**

An incorrect invitation failure or changed successful methods status can pass the revised acceptance selection.

**Smallest correction**

Extend the existing invitation journey and restore the exact status at the current methods-response owner. Preserve the strengthened mandatory-policy and provider-order checks.

### FIND-003-19 — Empty Account visual entries do not establish empty credentials or browser error counts

**Validation:** REVISED  
**Classification:** EVIDENCE_GAP  
**Authority:** RT-5, VIS-1, AC-1, `R2 §7`.

**Starting conditions and trigger**

Open the dedicated empty Account fixture at the three assigned widths in both themes.

**Expected**

Each observation establishes the actual empty credential state, applicable controls, comparison result and browser error count for that page.

**Actual evidence**

`A:1434–1467` waits for the username on `emptyPage` without requiring the delivered empty credential state.

The summary supplies `consoleErrors: 0` directly. The existing error assertion observes another page.

A loading, failed or populated credentials section can satisfy the username wait. An error confined to the empty Account page can escape the reported count.

The relevant production empty result is rendered at `P/routes/tenant/AccountPage.tsx:494–496`.

The general capture helper at `A:1306–1327` also makes screenshot persistence conditional on configuration. A summary entry count alone cannot establish exported visual captures.

**Accepted evidence**

- Restored direct 56 px rail, 208 px sidebar, 48 px header and 24 px status measurements.
- Keyboard and narrow-layout behavior.
- Typography and local table scrolling observations.
- Expanded assigned visual states.
- Recorded comparison notes and intentional deviations for the other credited observations.

**Consequence**

Six of the reported visual entries can claim successful empty-state review without observing the claimed content or errors.

**Smallest correction**

Attach error observation to the empty Account page before navigation. Require the rendered empty credential result before comparison. Record measured errors and actual comparison evidence with visual output enabled.

No pixel-difference threshold or additional study is required.

### FIND-003-21 — Newly mandatory provider fixtures break the default browser journey launcher

**Validation:** CONFIRMED  
**Classification:** REGRESSION  
**Authority:** TASK-003 §1, revision-4 browser launcher handoff, `AGENTS.md` journey integrity.

**Starting conditions and trigger**

Use the existing supported command from an environment without externally configured Keycloak and Dex issuers.

```bash
mise run test:board:ui
```

**Expected**

The default launcher provisions the required dependencies and runs both existing browser branches.

**Actual behavior**

`mise.toml:937–950` provisions the managed Postgres environment and launches `board_ui_journey`. It does not supply the identity-provider lifecycle or issuer variables.

`T/identity_ui_e2e.rs:1423–1448` selects both suites by default.

`T/identity_ui_e2e.rs:1523–1562,1685–1996` permits the default path to proceed without the provider configuration, which omits the corresponding SSO fixtures.

`A:1370,1719–1721` now requires those fixtures.

The prior candidate's `A:1270–1274` returned when issuer configuration was absent. Strengthening that prerequisite exposed an uncorrected caller.

The recorded successful command at `E:228` explicitly supplies the issuers and managed identity wrapper while selecting Account alone. It does not exercise the existing default entry point.

**Consequence**

The repository's default browser journey fails in its ordinary clean environment even though the separately prepared Account selection passes.

**Smallest correction**

Reuse the managed identity lifecycle and issuer configuration already present at `mise.toml:918–924`. Preserve both browser branches and fail-closed fixture assertions.

Execute the default unfiltered launcher with no pre-exported identity issuers and record both suite results.

The independent focused launcher reviewer confirmed this caller chain. No new production behavior is required.

## Prior assertion audit

| Prior observation | R2 assessment |
|---|---|
| Freshness, embedding and HTTP validator controls | Preserved through isolated source mutation. |
| Origin, selected authentication and callback boundaries | Preserved. |
| Missing-chunk draft retention and recovery | Preserved. |
| Typed password correction and successful termination | Preserved. |
| Version-zero manual reconciliation retry | Preserved. |
| Modal keyboard and focus restoration | Preserved. |
| Shared logout outcomes | Preserved. |
| Personal key duration, disclosure and revocation | Preserved. |
| Four direct shell dimensions | Restored. |
| Pending, fresh, stale and eviction observations | Preserved through mounted lifecycle coverage. |
| Credential IDs, ordering and cursor assertions | Preserved and strengthened. |
| Cancellation following tab closure | Superseded by real workspace-switch and sibling-logout cancellation. |
| Direct provider Account entry | Preserved through the established sibling. |
| Mandatory SSO policy | Strengthened through unconditional expectations. |
| Mixed-SSO methods exact HTTP 200 | **Lost. Retained under FIND-003-17.** |

No additional lost contractual assertion was identified in the previously closed findings.

## Scope reconciliation

The remaining evidence gaps do not establish additional production defects.

The review accepts the corrected discovery owner, session reuse, asset isolation, fixed statement totals, actual credential plan and mounted cache lifecycle.

R2 adds no production PostgreSQL, Scribe, object storage or Vault wait.

The next remediation remains bounded to the seven retained findings. TASK-003B, TASK-004, populated Recent destinations, analytical stream behavior, migrations, benchmarks and integrated release certification remain excluded.
