---
review_id: task-003-05
task: TASK-003
remediation_task: TASK-003-R4-restoration-privacy
spec: SPEC-platform-console
spec_revision: 4
spec_object: 4f297594e7c83180d1207cceb2b4e7963efaa6e8
base: 843fad2544f2a46d2985239cdc0ee0a676304418
original_candidate: c2afaab98c2096e02f17ac2dc46a1d09dc6ef847
prior_candidate: 9bb93f100b0aa4356667f95c29328be6d3e47844
prior_review_commit: 6e5d4e2dc7af75c9ae07a94cfc0c47d51b08b5cb
tested_revision: f9458faf23a65969c1dd78edaabd7232e4f0c579
candidate: 5dfcc5133375190b1246fa38ba1b70b70b3b2499
tested_tree: 28c9950336be2a20f1a188f7dea333590bc6622b
candidate_tree: 82071d99950f981894efe53f8b7ef659e9eaf87f
source_objects:
  crates: f878db22cf820f704a4428fddc13183a7b014e60
  scripts: b5294ab74e61e1b9108cebcd8734c75e63b5dfec
  mise.toml: 0f2a6a8126e236f6331c5553ba248aed9b2a80f2
verdict: PASS
remediation_round: 4
previously_closed_findings: 20
previously_closed_findings_retained: 20
newly_closed: 1
total_findings_closed: 21
prior_findings_open: 0
new_findings: 0
blocking_findings: 0
lost_or_weakened_assertions: 0
---

# TASK-003 remediation closure verdict

**PASS**

R4 closes the remaining evidence gap in FIND-003-15A.

The cold-document restoration journey maintains its privacy observation
through genuine Rust selected-session confirmation while browser delivery
remains held.

The separate populated persisted-page journey restores both previously
displaced privacy assertions and retains successful manual recovery.

All twenty previously closed findings remain closed. The accepted refusal
and relogin observations under FIND-003-15B and FIND-003-15C remain intact.

All 21 parent findings are closed.

No validated blocking finding, additional production correction or
specification revision remains within TASK-003.

## Immutable subject

Repository `/Users/stevenforrester/Documents/GitHub/wyrd`.

The cumulative base, prior reviewed candidate, persisted review, tested
source and evidence candidate form an uninterrupted ancestry.

| Revision | Role |
|---|---|
| `843fad2544f2a46d2985239cdc0ee0a676304418` | Original cumulative base |
| `9bb93f100b0aa4356667f95c29328be6d3e47844` | Prior reviewed candidate |
| `6e5d4e2dc7af75c9ae07a94cfc0c47d51b08b5cb` | Persisted task-003-04 review |
| `f9458faf23a65969c1dd78edaabd7232e4f0c579` | R4 tested source |
| `5dfcc5133375190b1246fa38ba1b70b70b3b2499` | R4 evidence candidate |

The persisted prior review adds only the three task-003-04 review
artifacts.

The R4 source change contains 21 insertions and four deletions in one
file.

    crates/wyrd/wyrd-server/wyrd-ui/app/lib/account.integration.test.ts

The complete difference between the tested revision and evidence candidate
consists of 17 appended lines in `tasks/TASK-003-spa-shell.md`.

The tested revision and evidence candidate have identical `crates`,
`scripts` and `mise.toml` objects.

The review used the following ranges.

    git diff 843fad2544f2a46d2985239cdc0ee0a676304418...5dfcc5133375190b1246fa38ba1b70b70b3b2499 -- crates/ scripts/ mise.toml

    git diff 9bb93f100b0aa4356667f95c29328be6d3e47844 5dfcc5133375190b1246fa38ba1b70b70b3b2499

    git diff 6e5d4e2dc7af75c9ae07a94cfc0c47d51b08b5cb..5dfcc5133375190b1246fa38ba1b70b70b3b2499

The cumulative source range contains 104 changed files.

The scoped cumulative, prior-candidate and persisted-review whitespace
checks passed.

HEAD remained `5dfcc5133375190b1246fa38ba1b70b70b3b2499` and the
working tree remained clean during review.

## Governing authority

- `AGENTS.md`
- `crates/wyrd/wyrd-sql/AGENTS.md`
- `.agents/skills/wyrd-task-review/SKILL.md`
- `changes/spec-driven-development.md`
- `changes/implementation-execution.md`, including equivalent verification
- `agent_docs/maintainer-style.md`
- `TESTING.md`
- `architecture/wyrd-security-posture.md`, first-party browser sessions and Postgres tenant binding
- `architecture/operations/deployment-and-release.md`, SPA assembly and delivery
- `changes/active/platform-console/spec.md`, approved revision 4 at `8b9714377d452a0429e68c11a2522d76be153441`
- Revision-4 acceptance and delivery assignments
- Applicable runtime architecture and visual studies
- Original `tasks/TASK-003-spa-shell.md`, including its appended verification evidence
- Prior review and remediation records under `review/task-003-01/` through `review/task-003-04/`
- `review/task-003-04/verdict.md`
- `review/task-003-04/findings-validation.md`
- `review/task-003-04/TASK-003-R4-restoration-privacy.md`

The approved revision-4 specification object is
`4f297594e7c83180d1207cceb2b4e7963efaa6e8`.

The specification at candidate HEAD is revision 5. Its subsequent cutover
sequencing does not expand this revision-4 closure review.

## Review scope and independent assignments

| Assignment | Scope |
|---|---|
| `ponytail-rev` | Fresh independent remediation validator covering the complete R4 source delta, restoration privacy, populated reconciliation, prior assertion preservation, all 21 finding dispositions, execution evidence, affected consumers and specialist applicability. |

The independent validator inspected the prior validated findings and the
actual candidate against the governing requirements.

The validator traced the Rust-origin browser launcher, selected-session
request, session consumer, restoration observer, held response, authenticated
rendering and downstream lifecycle assertions.

The R4 correction changes one existing browser journey. It introduces no
production implementation, new fixture architecture, shared lifecycle
owner, security boundary, SQL behavior or deployment mechanism.

The previous independent behavior, invariant and domain reviews remain
applicable to their unchanged boundaries.

Separate discovery, invariant, domain, repository, maintainer and system
reviewers were unnecessary for this remediation round. The affected
restoration ordering and assertion preservation were examined directly by
the fresh validator.

No new proposed blocker required separate focused validation.

All selected independent review coverage was completed.

## Requirement coverage

Source abbreviations are defined in `findings-validation.md`.

The matrix reconciles the current closure results with the previously
accepted source-backed evidence. Execution step numbers refer to the
recorded verification evidence identified below and in the prior verdict.

| Requirement and original scenario | Implementation and verification evidence | Result |
|---|---|---|
| RT-1, AC-1 §1, anonymous shell, routing, assets and non-page responses | `S/src/http/spa.rs:55–200,301–515`, `T/pg_router_smoke.rs:2666–2775,3313–3442`. Retained routing, header, response and asset-miss evidence. | PASS |
| RT-1 §1, release assembly, freshness and isolated rebuild | `S/build.rs:194–269,539–581`, `scripts/build.sh:33–65`, `scripts/checks/verify-spa-rebuild.sh:7–127`, `S/src/http/spa.rs:516–903`, original task evidence lines 217–219. | PASS |
| RT-1 §1, missing lazy chunk and unsaved form | `P/router.tsx:29–85`, `P/components/PreloadErrorBanner.tsx`, `A:1027–1048`, step 2485. | PASS |
| RT-4, DATA-1, READ-2 §§1–2, selected authentication, Origin, bearer and platform separation | `S/src/auth/browser.rs:463–518`, `T/pg_browser_sessions.rs:676–917,1100–1590,1879–2233,2636–3110`. Retained authentication and isolation evidence. | PASS |
| RT-4 §§1–2, session ownership, disposal and storage notification | `P/main.tsx`, `P/lib/session.ts:264–338`, `P/spa.test.ts:84–113`, `P/primitives.dom.test.tsx:262–290`, steps 2473 and 2550. | PASS |
| RT-4, READ-2, PERF-1, AC-1 §2, genuine cold-document restoration through confirmation | `P/router.tsx:188–202`, `P/lib/queries.ts:40–54`, `P/routes/tenant/TenantLayout.tsx:77–146,237–285`, `A:1070–1239`. Step 2550 establishes execution of the corrected held-response observation. | PASS |
| RT-4, READ-2, AC-1 §2, populated persisted-page reconciliation and manual recovery | `P/routes/tenant/TenantLayout.tsx:108–146,182–192,237–285`, `A:1239–1279`. Both displaced assertions and version-zero manual recovery execute in step 2550. | PASS |
| RT-4, RT-6, READ-2 §2, workspace switch, sibling logout and expiry | `P/lib/session.ts:264–362`, `P/query-lifecycle.test.ts:198–318`, `A:1112–1137,1450–1522`, steps 2473 and 2550. | PASS |
| RT-4, RT-6, READ-2 §2, same-viewer and changed-viewer provider transitions | `P/lib/session.ts:264–338`, `A:2016–2127`, `P/primitives.dom.test.tsx:262–290`, steps 2473 and 2485. | PASS |
| RT-4, READ-2, PERF-1 §2, populated refusal and same-user relogin isolation | `P/primitives.dom.test.tsx:109–260`, `P/spa.test.ts:84–103`, `A:1281–1448`, steps 2473, 2485 and 2550. | PASS |
| RT-5 §3, shell geometry, keyboard and narrow navigation | `P/components/WorkspaceShell.tsx`, `A:148–258`, step 2485. | PASS |
| RT-5, VIS-1, AC-1 §3, assigned visual comparisons | `A:1523–1708`, prior visual summary, six directly inspected empty-state captures and retained study comparisons. | PASS |
| RT-6, READ-2 §3, discovery continuation recovery | `P/routes/entry/WorkspacesVerifyPage.tsx:45–100`, `A:932–1012`, step 2485. | PASS |
| RT-6, AC-1 §3, signup, invitation, provider and recovery journeys | `T/identity_ui_e2e.rs:1286–1320,1842–1846,1967–1973`, `A:1717–2127`, step 2485. | PASS |
| RT-6 §3, password correction, personal key terms, disclosure and revocation | `P/lib/problems.ts`, `P/routes/tenant/AccountPage.tsx`, `A:519–814`, step 2485. | PASS |
| READ-1, READ-3, DATA-1, PERF-2, AC-P §1, statement work and analytical submissions | `tenant_conn.rs:52–57,106–110`, `statements.rs:62–67,135–161`, `T/pg_browser_sessions.rs:3130–3639`, step 2481. | PASS |
| READ-1, READ-3, PERF-1, AC-P §1, paging and same-session reuse | `P/router.tsx:188–202`, `P/routes/tenant/TenantLayout.tsx:78–90`, `A:334–343,397–440,472–477`, step 2485. | PASS |
| RT-4, PERF-1, AC-P, AC-I §§1–2, startup, cache lifecycle and affected-only refresh | `P/query-lifecycle.test.ts:19–197,320–372`, `A:362–391,582–618`, steps 2473, 2485 and 2550. | PASS |
| AC-P §2, whole-interaction cancellation recording | `S/wyrd-ui/app/lib/spa-recorder.ts:150–224`, `A:871–931`, step 2485. | PASS |
| TASK-003 §1, existing browser launcher and temporary host containment | `mise.toml:937–952`, `T/identity_ui_e2e.rs:1393–1608,2008–2025`, steps 2485 and 2550. Managed provisioning, selection, teardown and failure propagation remain intact. | PASS |
| DATA-1, PERF-2, persistence and production waits | Existing server owners, retained tenant-binding measurement and unchanged production paths. | PASS |
| TASK-003 exclusions | Temporary host containment preserved. Subsequent cutover, populated Verify and analytical work remain excluded. | PASS |

No assigned requirement remains unresolved.

## Finding disposition

| Disposition | Stable IDs |
|---|---|
| Previously closed and retained | FIND-003-1, FIND-003-2, FIND-003-3, FIND-003-4, FIND-003-5, FIND-003-6, FIND-003-7, FIND-003-8, FIND-003-9, FIND-003-10, FIND-003-11, FIND-003-12, FIND-003-13, FIND-003-14, FIND-003-16, FIND-003-17, FIND-003-18, FIND-003-19, FIND-003-20, FIND-003-21 |
| Newly closed | FIND-003-15A |
| Accepted and preserved | FIND-003-15B, FIND-003-15C |
| Parent finding closed | FIND-003-15 |
| Remaining findings | None |
| New findings | None |

The canonical closure assessment is recorded in
`findings-validation.md`.

Parts A, B and C are subdivisions of the existing FIND-003-15. They do
not increase the parent finding count.

## Restoration privacy closure

### Genuine cold-document restoration

The corrected route obtains the matching genuine Rust response at
`A:1181` and records its status before signaling arrival.

Browser delivery remains held at `A:1184`.

The test then establishes the following observations.

| Observation | Location |
|---|---|
| Genuine upstream HTTP 200 | `A:1229` |
| Zero profile elements | `A:1230` |
| Document-start observer remains armed | `A:1231–1232` |
| No recorded private reveal | `A:1233` |
| Observer disarmed after those checks | `A:1234–1236` |
| Browser delivery released | `A:1237` |
| Original upstream response forwarded | `A:1185` |
| Matching browser HTTP 200 received | `A:1238` |
| Expected authenticated profile rendered | `A:1239` |

The observer retains the existing profile, credential-row, Recent and
private-username markers.

The original unobserved upstream confirmation interval has been removed.
An early invocation of the existing disarm operation fails the armed
assertion.

This establishes the held-response alternative explicitly accepted by the
R4 remediation packet.

### Populated persisted-page reconciliation

The recovered authenticated profile at `A:1239` establishes the populated
starting state.

The synthetic persisted event at `A:1266–1268` exercises the separate
reconciliation path.

| Prior observation | Restored observation |
|---|---|
| `c210dfc68:A:1082` requires `Checking session` while populated reconciliation is held. | `A:1270–1272` requires zero profiles and visible `Checking session` before release. |
| `c210dfc68:A:1086` requires zero profiles after unavailable reconciliation exhausts its attempts. | `A:1273–1276` requires visible Retry, the existing attempt threshold and zero profiles before availability is restored. |

Manual Retry still restores the original authenticated profile at
`A:1277–1278`.

Both displaced assertions are restored in their original populated
starting state. Their corresponding cold-document assertions also remain.

## Prior assertion preservation

The R4 diff removes four lines.

- Two comments are replaced or expanded.
- The observer projection retains its prior fields and additionally exposes
  `armed`.
- The former inline reveal assertion is replaced by an empty-record
  assertion on the same snapshot that establishes the observer is armed.

No prior assertion is removed without equal or stronger proof.

The corrected journey retains the following observations.

- Real workspace switching and cancellation of held reads.
- Independent workspace state and preservation of the source-tab draft.
- Ordinary Home behavior.
- Genuine cold-document history restoration.
- Populated version-zero reconciliation and manual recovery.
- Populated resource refusal and selective eviction.
- Confirmed same-user relogin cancellation.
- Replacement marker rendering and warm cache reuse.
- Empty Recent after replacement.
- Sibling logout, confirmed expiry and unaffected workspace isolation.

The browser recorder, SQL measurement, fixture requirements, invitation
assertions, visual evidence and default launcher remain unchanged.

**Lost or weakened assertions remaining at closure: 0.**

## Verification attribution

The R4 task evidence is recorded in
`tasks/TASK-003-spa-shell.md:283–298`.

The inspected execution log is:

    /Users/stevenforrester/.gemini/antigravity-cli/brain/af8b0a3f-4560-469b-9c92-360b88377800/.system_generated/steps/2550/output.txt

The log reports exit 0 and total duration of 2m59s.

### R4 execution

| Command | Observed result |
|---|---|
| `CI=true mise run ui:check` | PASS. 54/54 test files and 330/330 tests. TypeScript and SPA checks completed. |
| `PAGER=cat WYRD_UI_BOARD_SUITE=account WYRD_UI_BOARD_FILTER='^Delayed identity transitions' mise run test:board:ui` | PASS. The named Chromium case executed successfully. One Account case passed and nine were filtered out. |
| `mise exec -- git diff --check -- crates/ scripts/ mise.toml` | PASS according to the execution record. Independent committed-range whitespace checks also passed. |

The selected browser case was:

    Delayed identity transitions cancel real server reads, preserve source tabs, recover Back retry, and evict only refused resource

| Execution boundary | Result |
|---|---|
| Rust wrapper | `wyrd-server::integration identity_ui_e2e::board_ui_journey` |
| Rust selection | 1 passed, 701 filtered out |
| Nextest summary duration | 22.175s |
| Account selection | 1 passed, 9 skipped |
| Account test execution duration | 6.34s |
| Relogin outcome | `TASK003_RELOGIN_OLD_OUTCOME=cancelled` |

The focused execution reaches the corrected restoration assertions and
the subsequent refusal, relogin, logout and expiry observations.

The source contains no conditional exit that bypasses these observations
within the selected case.

### Carried-forward execution

| Evidence | Retained scope |
|---|---|
| R2 build and isolated rebuild evidence | Clean assembly, embedding, freshness and changed served assets. |
| Step 2473 | UI checks, build and focused lifecycle and consumer evidence. |
| Step 2481 | Tenant-binding tests and Account statement-budget integration evidence. |
| Step 2485 | All ten Account cases, browser measurements, provider and invitation journeys, default selection and failure propagation. |
| R3 visual summary and inspected captures | Assigned visual comparisons within the previously recorded observation limits. |

The sole R4 source change does not alter the dependencies or assertions
underlying these retained results.

## Default launcher and deferred Board evidence

The previous default execution remains recorded as follows.

| Selection | Executed | Passed | Failed |
|---|---:|---:|---:|
| Board | 32 | 30 | 2 |
| Account | 10 | 10 | 0 |
| Combined | 42 | 40 | 2 |

The prior aggregate command exited 100.

The two outstanding Board cases remain active.

| Board case | Previously observed failure |
|---|---|
| `Rust deep link boots an interactive sign-in page without the Node host` | `WYRD_AUTH_403_ORIGIN_REFUSED` on the direct-listener journey with the mixed fixture's proxy origin. |
| `Verify loads the seeded first page through three tenant searches` | The proxy observed five raw query POSTs. |

Revision-4 `acceptance.md:38–50,60–66,96–98,182` assigns the Rust
Account journey to TASK-003 and reserves populated Verify behavior for
subsequent work.

The accepted FIND-003-21 correction covers managed provisioning, complete
selection, teardown and honest failure propagation.

R4 changes none of these owners and suppresses neither deferred assertion.

This verdict does not certify a successful unfiltered Board aggregate or
grant completion credit to subsequent tasks.

## Visual verification limits

The carried-forward visual comparison retains the limitations recorded in
`review/task-003-04/verdict.md`.

- The narrow captures establish the mobile composition. The empty API
  keys panel is below the captured fold and is additionally established by
  rendered text assertions.
- Direct CSS theme manipulation in the light desktop captures leaves the
  footer's React-owned theme label unchanged. The actual theme control is
  exercised separately.
- The error collector excludes designated failed-resource messages.

The prior visual evidence remains applicable within those boundaries.
R4 changes no visual implementation, capture mechanism or study assignment.

## Production waits and persistence

| Dependency | R4 assessment |
|---|---|
| PostgreSQL | No added or moved production wait. |
| Scribe | No added or moved production wait. |
| Object storage | No added or moved production wait. |
| Vault | No added or moved production wait. |

The genuine selected-session request uses the existing Rust endpoint.
The response hold and observation are browser-test mechanisms.

The previously accepted production instrumentation and query evidence
remain unchanged.

R4 introduces no migration, new production query, durable cache, session
generation field, authentication mechanism or shipping surface.

No benchmark is required.

## Verification limits

The independent validator examined immutable source, the actual
remediation diff, affected consumers, prior closure evidence, the appended
task record and the supplied execution log.

The read-only review environment prevented independent build, Postgres
and Chromium reruns.

Runtime attribution relies on the supplied execution record. The log
identifies the executed case and its result. The task record supplies the
tested revision, and Git independently establishes source correspondence.

Individual intermediate DOM values are established by the executed
assertions and their source ordering. The execution log does not separately
print each value.

The genuine cold-document history traversal and synthetic persisted-page
event are distinct observations. Native BFCache execution is outside the
R4 requirement.

No broader browser aggregate was required or rerun for this bounded
assertion correction.

## Convergence assessment

R4 resolves the remaining common cause identified after the third
unsuccessful remediation round.

| Category | Assessment |
|---|---|
| Previously incomplete fix | The restoration observer now remains armed through genuine upstream confirmation while browser delivery is held. |
| Previously fix-induced evidence regression | Both displaced populated reconciliation assertions are restored in the correct starting state. |
| Previously accepted corrections | All twenty closed finding dispositions and accepted parts 15B and 15C remain intact. |
| Newly identified production defects | None. |
| Newly identified evidence gaps | None. |
| Expanding expectations | None. |
| Further bounded remediation | None required. |

The correction remains confined to the established verification owner.
The approved behavioral contract is unchanged.

## Completion

**TASK-003 passes its independent completion gate.**

All 21 parent findings are closed. No validated blocking finding remains.

No R5 remediation task is issued.

The completed task supplies the accepted SPA shell, Account journey,
session and Query lifecycle, shared primitives and Chromium harness for
its assigned downstream consumers.

This verdict completes TASK-003 only. It does not approve subsequent
cutover work, TASK-004, integrated change review, merge or deployment.
