# TASK-003 R3 independent closure validation

| Field | Value |
|---|---|
| Review | `task-003-04` |
| Original task | `TASK-003` |
| Remediation | `TASK-003-R3-spa-shell` |
| Governing specification | `SPEC-platform-console`, approved revision 4 |
| Specification object | `4f297594e7c83180d1207cceb2b4e7963efaa6e8` |
| Base | `843fad2544f2a46d2985239cdc0ee0a676304418` |
| Prior candidate | `c210dfc68e29b97d0b12642c266b8c74b2f56659` |
| Persisted prior review | `a4e9c634ede07ae75120f4cec03a1b53f30dc977` |
| Tested revision | `0f900a8ff59864c783c35375f8d3ee8fd04c8dc3` |
| Candidate | `9bb93f100b0aa4356667f95c29328be6d3e47844` |
| Verdict | **FIX_REQUIRED** |

Six of seven outstanding findings close. Twenty of twenty-one finding dispositions are closed.

The successful version-zero recovery fix remains credited, but its populated restoration journey lost two assertions. The remaining work belongs to FIND-003-15A.

No additional production defect was established.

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
| `R3` | `changes/active/platform-console/review/task-003-03/remediation.md` |

Source references denote the reviewed candidate unless another revision is explicitly identified.

## Closure record

| Finding | Disposition | Source and evidence assessment |
|---|---|---|
| FIND-003-1 | **CLOSED — preserved** | `scripts/build.sh:33–65`, `E:217–218`. The clean bundle, standalone SPA and consuming binary evidence remains applicable. |
| FIND-003-2 | **CLOSED — preserved** | `S/build.rs:194–269,539–581`, `S/src/http/spa.rs:516–775`. No change to freshness, projection, removal or required-build paths. |
| FIND-003-3 | **CLOSED — preserved** | `scripts/checks/verify-spa-rebuild.sh:7–127`, `S/src/http/spa.rs:777–903`, `E:219`. The isolated mutation, real embed and served validator observations remain applicable. |
| FIND-003-4 | **CLOSED — preserved** | `T/pg_router_smoke.rs:2666–2775,3313–3442`, `T/pg_browser_sessions.rs:676–917,1100–1590,1879–2233,2636–3110`. Origin, explicit bearer, cookie selection, callback and private response assertions are intact. |
| FIND-003-5 | **CLOSED** | `tenant_conn.rs:52–57,106–110`, `statements.rs:62–67,135–161`, `T/pg_browser_sessions.rs:3130–3639`. Successful tenant binding emits a constant event. Handler-scoped SQL shapes distinguish shared authority, coordination, targets, product and provider work. Exact maps exclude unclassified work at one and 55 keys and on continuation. Two bindings accompany SQLx totals of 9/9/10/8/9 and 10. SQL, binding and Oracle controls, zero submissions, ordered IDs, genuine cursor and restricted normal-planner index proof survive. Step 2481 passed 2/2 and 1/1. |
| FIND-003-6 | **CLOSED — preserved** | `P/router.tsx:29–85`, `P/components/PreloadErrorBanner.tsx`, `A:1027–1048`. Real chunk failure, retained draft, dismissal and explicit reload remain exercised. |
| FIND-003-7 | **CLOSED — preserved** | `P/routes/entry/WorkspacesVerifyPage.tsx:45–100`, `A:932–1012`. Genuine browser-bound continuation, retained first page, exhaustion, manual recovery and append remain exercised. |
| FIND-003-8 | **CLOSED — preserved** | `P/lib/problems.ts`, `P/routes/tenant/AccountPage.tsx:229–249`, `A:519–814`. Wrong-password correction, success and session termination remain exercised. |
| FIND-003-9 | **CLOSED** | `A:1999–2110`, `P/primitives.dom.test.tsx:262–290`, `P/lib/session.ts:264–338`. Alice's profile and empty credential page precede independent marker creation. Ordinary Home and marker controls establish no intervening sibling request. Matched session success precedes credential dispatch and the marked response, which renders in the sibling. Incoming storage notification hides the view, discards the old client and clears both caches. Bob and unrelated workspace checks remain. |
| FIND-003-10 | **CLOSED — recovery preserved** | `P/routes/tenant/TenantLayout.tsx:108–146,182–192,262–283`, `A:1227–1262`. A populated version-zero persisted event still exhausts transient failures and restores the same profile on manual retry. Two privacy assertions were weakened. The residual evidence gap is recorded once under FIND-003-15. |
| FIND-003-11 | **CLOSED — preserved** | `P/components/WorkspaceShell.tsx`, `A:148–258`. Modal traversal, Escape, focus restoration and narrow-to-desktop behavior survive. |
| FIND-003-12 | **CLOSED — preserved** | `P/lib/session.ts:341–362`, `P/query-lifecycle.test.ts:198–318`, `A:1432–1459`. Shared logout handling, real sibling cancellation and unaffected workspace remain covered. |
| FIND-003-13 | **CLOSED** | `A:871–931`, `U/app/lib/spa-recorder.ts:150–224`. Recording precedes SPA dispatch and survives Back, terminal browser abort and Rust gate settlement. Step 2485 measured one attempt, one browser cancellation, one server arrival and cancellation, zero completions and in-flight requests, 669 ms quiet and 788 ms settlement. The matched request must be failed, cancelled and timestamped. |
| FIND-003-14 | **CLOSED — preserved** | `P/query-lifecycle.test.ts:19–197`, `A:362–391,582–618`. Mounted cache lifecycle, retry timing, overlap and affected-only refresh remain exercised. |
| FIND-003-15 | **OPEN — revised** | A real cold history traversal and a separate populated persisted event run. Part A still lacks complete privacy coverage. Parts B and C close as detailed below. |
| FIND-003-16 | **CLOSED — preserved** | `A:334–343,397–426,472–477`. Ordered 50+5 credentials, genuine cursor and separate product and selected-session budgets survive. |
| FIND-003-17 | **CLOSED** | `T/identity_ui_e2e.rs:1286–1320,1842–1846,1967–1973`, `A:1749–1777`. Mixed and mandatory methods require exact 200 alongside body checks. The submitted invitation matches the expired fixture and returns 401 `WYRD_AUTH_401_ONE_TIME_CODE_INVALID`. The alert and signup path remain and selected-session lookup returns 401 before valid enrollment. |
| FIND-003-18 | **CLOSED — preserved** | `P/routes/tenant/AccountPage.tsx`, `A:519–814`. Scope selection, lifetime boundaries, one-time disclosure, exchange and revocation remain exercised. |
| FIND-003-19 | **CLOSED** | `A:134–145,1643–1691`. The empty page has its own pre-navigation error observer, 200 empty credential payload, rendered empty text, no loading or alert and a final empty error list. The six inspected images and summary corroborate the comparison within the limits below. |
| FIND-003-20 | **CLOSED — preserved** | `P/router.tsx:188–202`, `P/routes/tenant/TenantLayout.tsx:78–90`, `P/query-lifecycle.test.ts:320–372`, `A:397–440`. Confirmed-session reuse on navigation and credential paging survives. |
| FIND-003-21 | **CLOSED — launcher regression corrected** | `mise.toml:937–952`, `T/identity_ui_e2e.rs:1393–1565,2005–2025`. Managed dependencies and mandatory fixtures reach both suites. Each server shuts down before aggregate failure propagation. Step 2485 ran Board 30/32 and Account 10/10. Aggregate exit was 100. |

## Canonical retained finding

### FIND-003-15 — Restoration privacy remains incompletely observed

**Validation:** REVISED  
**Classification:** EVIDENCE_GAP  
**Authority:** RT-4, READ-2, PERF-1, AC-1, TASK-003 §2, R3 §2 and prior assertion preservation.

The invariant reviewer identified the remaining gap. The independent validator and separate focused restoration reviewer confirmed it against the prior and current source.

#### Starting conditions and trigger

Restore protected Account through real Back with selected-session confirmation held. Exhaust transient failures and manually retry.

Separately, start with an authenticated populated Account and trigger persisted `pageshow` at controller version zero.

#### Expected behavior

Prior private content remains hidden until successful confirmation.

The populated unavailable state retains the accepted privacy observations and subsequent manual same-viewer recovery.

#### 15A — Actual protected restoration

`A:1070–1110,1139–1225` installs an observer before document startup, verifies the restored path and `back_forward` navigation, and observes no private content during the initial hold, failure exhaustion and manual retry hold.

The revised journey establishes genuine cold-document history restoration.

The remaining gap occurs at `A:1175–1180,1217–1225`.

The route handler holds the outbound selected-session request before proceeding to Rust.

The test then performs these operations in order.

1. Observe zero profile elements.
2. Observe an empty `privateReveals` collection.
3. Disconnect the restoration observer.
4. Release the intercepted request.
5. Await the genuine HTTP 200.
6. Observe the recovered profile.

A reveal during the outstanding request between steps 4 and 5 falls outside observation.

The existing assertions can pass even if the protected page becomes visible during that interval.

The successful response and eventual profile demonstrate recovery. They do not establish that privacy was maintained continuously through confirmation.

#### 15A — Lost populated restoration assertions

At `c210dfc68:A:1082,1086`, the populated persisted scenario required both of the following observations.

- `Checking session` while reconciliation was held.
- Zero profile elements after unavailable reconciliation exhausted its attempts.

`c573b7a3a:A:894–899` also protected post-exhaustion privacy.

Candidate `A:1251–1261` checks initial profile absence, Retry visibility, attempt count and eventual recovery.

The two former assertions now run only on a cold document at `A:1203–1209`.

`P/routes/tenant/TenantLayout.tsx:77–90,108–146,182–192,237–285` distinguishes initial loading from reconciliation with an existing authenticated session.

A populated profile retained beneath a Retry banner after exhaustion can pass the revised synthetic journey.

No equivalent populated assertion was identified elsewhere.

The successful version-zero manual recovery remains accepted under FIND-003-10.

#### Consequence

The required privacy guarantee remains incompletely demonstrated in two distinct states.

- A genuine cold history restoration while successful confirmation is outstanding.
- A populated persisted page after reconciliation becomes unavailable.

Passing the recorded Chromium journey cannot rule out either regression.

This finding establishes a deficiency in verification. It does not establish that production currently exposes private content.

#### Accepted 15B — Populated resource refusal

`P/primitives.dom.test.tsx:109–260` mounts the actual router, authenticated layout and Account consumer.

The test populates the normalized credential key and captures the independent profile and session references.

It performs one exact refused credential refetch and observes removal from the QueryCache.

The profile and session retain their original object references.

The helper-level test in `P/spa.test.ts:84–103` and the existing browser journey remain applicable.

The consumer-level assertion distinguishes actual eviction from a later request caused by invalidation.

Step 2473 establishes execution.

This portion closes.

#### Accepted 15C — Same-user relogin

`A:1315–1431` correlates the old request with browser cancellation and rejects successful completion of that request.

The Rust gate establishes the following state before replacement delivery.

| Observation | Count |
|---|---:|
| Arrivals | 2 |
| Cancellations | 1 |
| Completions | 0 |
| In flight | 1 |

The replacement response returns HTTP 200 with the independently created marker.

The marker renders in the replacement Account.

Warm Home-to-Account navigation performs no additional credential GET. Recent remains empty.

Step 2485 reports `TASK003_RELOGIN_OLD_OUTCOME=cancelled`.

The switch and sibling logout cancellation evidence remains accepted.

This portion closes.

#### Smallest correction

Restore the two populated assertions.

Keep the cold observation active through actual confirmation and freeze its record in browser event order before a legitimate authenticated render can race the check.

One acceptable approach is to observe completion of the matching real selected-session fetch in the existing init script, sample the private DOM and latch the reveal log before returning the successful response to the SPA.

An equivalent approach may obtain the genuine Rust response while browser delivery remains held, verify the response, observe the complete pre-delivery interval and forward the unchanged response.

Require successful confirmation, an empty reveal record through that boundary and the recovered profile.

Preserve the real request and response.

No production change or native BFCache execution is indicated.

## SQL verification reconciliation

The production event at `crates/wyrd/wyrd-sql/src/tenant_conn.rs:52–57` follows successful transaction acquisition.

Its constant target and message contain no tenant value or SQL text.

`crates/wyrd/wyrd-testing/src/statements.rs:62–67,135–161` accounts for successful binding events separately within captured request spans.

The distinction is necessary because the existing transaction begin sequence does not contribute a normal SQLx query event for the binding operation.

The measured Account work is partitioned through normalized SQL shapes and appropriate handler attribution.

| Operation | SQLx statements | Tenant bindings | Unclassified | Bifrost submissions |
|---|---:|---:|---:|---:|
| Selected session | 9 | 2 | 0 | 0 |
| Profile | 9 | 2 | 0 | 0 |
| Credential page | 10 | 2 | 0 | 0 |
| Methods | 8 | 2 | 0 | 0 |
| Session enumeration | 9 | 2 | 0 | 0 |
| Credential continuation | 10 | 2 | 0 | 0 |

The exact expected maps distinguish the following work.

| Operation | Required work classes |
|---|---|
| Selected session and enumeration | Session validation, authentication login settings, tenant admission, authentication principal lookup, authorization snapshot, directory lookup, session username read and two commits. |
| Profile | Session validation, authentication login settings, tenant admission, authentication principal lookup, authorization snapshot, directory lookup, profile read and two commits. |
| Credential page and continuation | Session validation, authentication login settings, tenant admission, authentication principal lookup, authorization snapshot, service-account target lookup, user target lookup, credential page read and two commits. |
| Methods | Slug resolution, OIDC connections, login policy, platform settings, social providers, mail settings and two commits. |

The production owners and the independently specified expected maps distinguish authorization work from credential paging and methods resolution.

The original numerical ceilings, SQL and Oracle controls, binding control, independently seeded identities, genuine cursor, descending order and restricted normal-planner EXPLAIN remain intact.

Step 2481 establishes successful execution of the two tenant tests and Account budget integration test.

FIND-003-5 closes.

## Visual evidence reconciliation

The inspected visual directory was:

    /Users/stevenforrester/.gemini/antigravity-cli/brain/af8b0a3f-4560-469b-9c92-360b88377800/scratch/task-003-r3-visuals/

The comparison reference was `C/design/new_style/account/empty.png`.

| Capture | Direct observation |
|---|---|
| `account-empty-dark-1280.png` | Empty keys panel, helper text, Create key action and desktop shell are present. |
| `account-empty-dark-1440.png` | Empty keys panel and desktop Account layout remain visible at the wider width. |
| `account-empty-light-1280.png` | Light palette and empty keys panel are present. The footer retains the dark theme label. |
| `account-empty-light-1440.png` | Light palette and desktop empty panel remain visible. The footer retains the dark theme label. |
| `account-empty-dark-390.png` | Mobile menu, identity and stacked cards remain within the viewport. The empty panel is below the captured fold. |
| `account-empty-light-390.png` | Light mobile composition retains the menu, identity and stacked cards. The empty panel is below the captured fold. |

The narrow rendered empty state is additionally demonstrated through the browser assertions.

`A:1643–1691` establishes the empty credential response, genuine empty-state text, absence of loading and alerts, and measured error collection.

The error observation is attached to the actual empty page before navigation.

`visual-summary.json` contains 78 unique entries. No entry reports excess document width or a tracked error.

The error collector excludes designated failed-resource messages.

The light desktop footer discrepancy follows direct CSS theme manipulation during capture while the footer reads React state at `P/components/WorkspaceShell.tsx:104,479`.

The real theme control is separately exercised at `A:181–190`.

The visual comparison establishes the requested empty-state evidence within those observation limits.

FIND-003-19 closes.

## Default launcher reconciliation

`mise.toml:937–952` supplies managed Keycloak and Dex issuers and invokes the existing identity-provider lifecycle inside the managed Postgres environment.

`T/identity_ui_e2e.rs:1393–1565,2005–2025` retains both default selections and mandatory unfiltered Account fixture checks.

The Board result is collected before server teardown. Account execution proceeds after the Board branch returns a failing status. The aggregate reports failures after both branches complete.

Step 2485 establishes the following results.

| Selection | Executed | Passed | Failed |
|---|---:|---:|---:|
| `board.integration.test.ts` | 32 | 30 | 2 |
| `account.integration.test.ts` | 10 | 10 | 0 |
| Combined browser cases | 42 | 40 | 2 |

Aggregate command exit was 100.

The direct Rust deep-link case encountered `WYRD_AUTH_403_ORIGIN_REFUSED`. The mixed fixture's public origin points to the proxy while that case addresses the direct listener.

The Verify case observed five raw query POSTs before satisfying its required typed-search behavior.

Revision-4 `acceptance.md:38–50,60–66,96–98,182` limits TASK-003's assigned Rust browser journey to Account and reserves populated Verify behavior for subsequent work.

The later TASK-003B and TASK-004 split does not enlarge the current review.

Both outstanding Board cases predate R3. The historical acceptance record does not independently prove that the exact current Origin refusal occurred in the earlier run.

The R3 launcher regression is corrected. Both deferred assertions remain active and their failure propagates honestly.

FIND-003-21 closes for its original provisioning and execution scope.

The aggregate browser command remains unsuccessful.

## Execution evidence and limits

The tested revision and evidence candidate share identical `crates`, `scripts` and `mise.toml` objects. Only the task evidence record changed between them.

Both scoped diff whitespace checks passed.

The R3 source delta touches seven files. The only production addition is a constant trace event following an existing successful transaction acquisition.

No PostgreSQL, Scribe, object storage or Vault wait was added or moved.

Step 2473 passed formatting, dependency checks, linting, UI checks, SPA build and the focused UI execution.

The UI suite reported 54 files and 330 tests. The focused execution reported four files and 18 tests.

The focused DOM execution emitted `act` and `scrollTo` warnings.

Step 2481 passed both tenant tests and the Account measurement.

Step 2485 executed all ten Account cases successfully.

The recorded executions do not establish the missing restoration observations.

No independent build, Postgres or Chromium rerun was performed in the read-only review environment.

## Final validation

The residual work is confined to the original restoration proof and the populated assertions weakened when that journey was split.

The independent focused review confirmed the retained finding.

No additional finding, contract change, migration, benchmark, production session redesign or broader cutover is warranted.

**Validated disposition: FIX_REQUIRED.**

**Retained finding: FIND-003-15, part A only.**
