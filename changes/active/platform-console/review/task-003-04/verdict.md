---
review_id: task-003-04
task: TASK-003
remediation_task: TASK-003-R3-spa-shell
spec: SPEC-platform-console
spec_revision: 4
spec_object: 4f297594e7c83180d1207cceb2b4e7963efaa6e8
base: 843fad2544f2a46d2985239cdc0ee0a676304418
original_candidate: c2afaab98c2096e02f17ac2dc46a1d09dc6ef847
prior_candidate: c210dfc68e29b97d0b12642c266b8c74b2f56659
prior_review_commit: a4e9c634ede07ae75120f4cec03a1b53f30dc977
tested_revision: 0f900a8ff59864c783c35375f8d3ee8fd04c8dc3
candidate: 9bb93f100b0aa4356667f95c29328be6d3e47844
tested_tree: 29c2c1fa464eea3154f801cb586378e3967db734
candidate_tree: 98ff702c70fa79e873a88f9c348f5f5b76f44222
source_objects:
  crates: ac1ddbda43302bf178f70299ddd9ac4c861ce80a
  scripts: b5294ab74e61e1b9108cebcd8734c75e63b5dfec
  mise.toml: 0f2a6a8126e236f6331c5553ba248aed9b2a80f2
verdict: FIX_REQUIRED
remediation_round: 3
previously_closed_findings: 14
previously_closed_findings_retained: 14
newly_closed: 6
total_findings_closed: 20
prior_findings_open: 1
new_findings: 0
blocking_findings: 1
lost_or_weakened_assertions: 2
---

# TASK-003 remediation closure verdict

**FIX_REQUIRED**

R3 closes six of the seven outstanding findings.

FIND-003-15 remains open solely for the restoration privacy observations in part A. The populated refusal and confirmed relogin cancellation observations in parts B and C are accepted.

All fourteen previously closed finding dispositions remain credited. However, the populated restoration journey associated with FIND-003-10 lost two assertions when the cold-document and synthetic persisted-page scenarios were separated. Their restoration belongs to the remaining FIND-003-15 evidence correction.

The review did not establish a new production defect.

The approved behavior remains sufficiently clear. No specification revision is required.

## Immutable subject

Repository `/Users/stevenforrester/Documents/GitHub/wyrd`.

The cumulative base, prior reviewed candidate, persisted review, tested source and evidence candidate form an uninterrupted ancestry.

The prior review commit changes only the three `task-003-03` review artifacts.

The tested source and evidence candidate have identical `crates`, `scripts` and `mise.toml` objects. The complete tree difference consists of 53 appended lines in `tasks/TASK-003-spa-shell.md`.

The review used the following ranges.

    git diff 843fad2544f2a46d2985239cdc0ee0a676304418...9bb93f100b0aa4356667f95c29328be6d3e47844 -- crates/ scripts/ mise.toml

    git diff c210dfc68e29b97d0b12642c266b8c74b2f56659 9bb93f100b0aa4356667f95c29328be6d3e47844 -- crates/ scripts/ mise.toml

    git diff a4e9c634ede07ae75120f4cec03a1b53f30dc977 9bb93f100b0aa4356667f95c29328be6d3e47844

The cumulative source range contains 104 changed files. The R3 source range contains seven changed files. The full R3 delta includes the appended task evidence.

The scoped cumulative and remediation whitespace checks passed.

HEAD remained `9bb93f100b0aa4356667f95c29328be6d3e47844` and the working tree remained clean throughout review.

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
- Original `tasks/TASK-003-spa-shell.md`
- `review/task-003-01/verdict.md`
- `review/task-003-02/verdict.md`
- `review/task-003-03/verdict.md`
- `review/task-003-03/findings-validation.md`
- `review/task-003-03/remediation.md`

The revision-4 specification object is `4f297594e7c83180d1207cceb2b4e7963efaa6e8`.

The candidate's current specification is revision 5. Its subsequent cutover sequencing does not expand this revision-4 closure review.

## Independent assignments

| Assignment | Scope |
|---|---|
| `ponytail-rev` | Fresh independent remediation validator covering all 21 existing finding dispositions, cumulative and remediation evidence, authority, proof strength, prior assertion preservation and specialist reconciliation. |
| `domain-rev` | Tenant binding, SQL measurement, work classification, production query correspondence, restricted plan execution, Oracle controls and production waits. |
| `invariant-rev` | Same-viewer identity replacement, browser cancellation, restoration privacy, resource refusal, late-response isolation and affected prior lifecycle assertions. |
| `behavior-rev` | Provider and invitation journeys, direct visual comparisons, launcher provisioning, suite selection, failure propagation, teardown and remaining affected behavioral boundaries. |
| Focused restoration validation | Separate independent source examination of the displaced populated restoration assertions and the observer's termination point. Confirmed the residual FIND-003-15 evidence gap. |

The validator received and reconciled the selected independent reports.

A separate repository-wide reviewer was unnecessary because the R3 changes remain concentrated in existing measurement and journey owners. The domain reviewer covered the sole production instrumentation change and its SQL boundary.

A separate maintainer reviewer was unnecessary because the changes introduce no new production ownership model or substantial abstraction.

The behavior reviewer covered launcher failure propagation and teardown. R3 introduces no new production recovery architecture, distributed coordination protocol or deployment mechanism requiring a separate system reviewer.

All selected independent reviews were completed.

## Requirement coverage

Source abbreviations are defined in `findings-validation.md`.

| Requirement and original scenario | Implementation and verification evidence | Result |
|---|---|---|
| RT-1 §1, anonymous shell, routing, assets and non-page responses | `S/src/http/spa.rs:55–200,301–515`, `T/pg_router_smoke.rs:2666–2775,3313–3442`, prior verified executions | PASS |
| RT-1 §1, release assembly, freshness and isolated rebuild | `S/build.rs:194–269,539–581`, `scripts/build.sh:33–65`, `scripts/checks/verify-spa-rebuild.sh:7–127`, `S/src/http/spa.rs:516–903`, `E:217–219` | PASS |
| RT-1 §1, missing lazy chunk and unsaved form | `P/router.tsx:29–85`, `P/components/PreloadErrorBanner.tsx`, `A:1027–1048`, step 2485 | PASS |
| RT-4, DATA-1 §2, selected authentication, Origin, bearer and platform separation | Existing authentication consumers, `T/pg_browser_sessions.rs:676–917,1100–1590,1879–2233,2636–3110`, retained integration evidence | PASS |
| RT-4 §§1–2, session ownership, client disposal and storage notification | `P/main.tsx`, `P/lib/session.ts:264–338`, `P/spa.test.ts:84–113`, `P/primitives.dom.test.tsx:262–290`, step 2473 | PASS |
| RT-4, RT-6 §§2–3, password correction, shared logout and manual recovery | `P/lib/session.ts:341–362`, `P/query-lifecycle.test.ts:198–318`, `A:519–814,1227–1262,1432–1459` | PASS for recovery |
| RT-4, RT-6, READ-2 §2, same-viewer and changed-viewer provider transitions | `P/lib/session.ts:264–338`, `A:1999–2110`, `P/primitives.dom.test.tsx:262–290`, steps 2473 and 2485 | PASS |
| RT-4, READ-2, AC-1 §2, protected restoration through confirmation | `P/routes/tenant/TenantLayout.tsx:77–146,182–192,237–285`, `A:1070–1262`, step 2485 | UNRESOLVED — FIND-003-15A |
| RT-4, READ-2, PERF-1 §2, populated refusal and same-user relogin isolation | `P/primitives.dom.test.tsx:109–260`, `P/spa.test.ts:84–103`, `A:1264–1431`, steps 2473 and 2485 | PASS |
| RT-5 §3, shell geometry, keyboard and narrow navigation | `P/components/WorkspaceShell.tsx`, `A:148–258`, step 2485 | PASS |
| RT-5, VIS-1, AC-1 §3, assigned visual comparisons | `A:1506–1691`, visual summary, six directly inspected empty-state captures and retained comparisons | PASS |
| RT-6, READ-2 §3, discovery continuation recovery | `P/routes/entry/WorkspacesVerifyPage.tsx:45–100`, `A:932–1012`, step 2485 | PASS |
| RT-6, AC-1 §3, signup, invitation, provider and recovery journeys | `T/identity_ui_e2e.rs:1286–1320,1842–1846,1967–1973`, `A:1700–2110`, step 2485 | PASS |
| RT-6 §3, personal key terms, disclosure and revocation | `P/routes/tenant/AccountPage.tsx`, `A:519–814`, step 2485 | PASS |
| READ-1, READ-3, DATA-1, PERF-2, AC-P §1, statement work and analytical submissions | `tenant_conn.rs:52–57,106–110`, `statements.rs:62–67,135–161`, `T/pg_browser_sessions.rs:3130–3639`, step 2481 | PASS |
| READ-1, READ-3, PERF-1, AC-P §1, paging and same-session reuse | `P/router.tsx:188–202`, `TenantLayout.tsx:78–90`, `A:334–343,397–440,472–477`, step 2485 | PASS |
| RT-4, PERF-1, AC-P, AC-I §§1–2, startup, cache lifecycle and affected-only refresh | `P/query-lifecycle.test.ts:19–197,320–372`, `A:362–391,582–618`, steps 2473 and 2485 | PASS |
| AC-P §2, whole-interaction cancellation recording | `U/app/lib/spa-recorder.ts:150–224`, `A:871–931`, step 2485 | PASS |
| TASK-003 §1, existing browser launcher and temporary host containment | `mise.toml:937–952`, `T/identity_ui_e2e.rs:1393–1565,2005–2025`, step 2485 | PASS for provisioning, complete selection and failure propagation |
| DATA-1, PERF-2, persistence and production waits | Existing server owners, constant tenant-binding event and test-only fixture wiring | PASS |
| TASK-003 exclusions | Temporary host retained, subsequent cutover and analytical work excluded | PASS |

## Finding disposition

| Disposition | Stable IDs |
|---|---|
| Previously closed and retained | FIND-003-1, FIND-003-2, FIND-003-3, FIND-003-4, FIND-003-6, FIND-003-7, FIND-003-8, FIND-003-10, FIND-003-11, FIND-003-12, FIND-003-14, FIND-003-16, FIND-003-18, FIND-003-20 |
| Newly closed in R3 | FIND-003-5, FIND-003-9, FIND-003-13, FIND-003-17, FIND-003-19, FIND-003-21 |
| Partially closed | FIND-003-15B, FIND-003-15C |
| Remaining evidence gap | FIND-003-15A |
| New findings | None |

The canonical retained finding is recorded once in `findings-validation.md` under FIND-003-15.

## Prior assertion preservation

The corrected mixed-SSO status assertion removed during R2 has been restored. Mandatory SSO methods also require exact HTTP 200.

The populated restoration scenario lost two existing assertions during R3.

| Prior observation | Candidate disposition |
|---|---|
| `c210dfc68:A:1082` requires `Checking session` while the populated persisted reconciliation is held. | The assertion now runs on cold history restoration at `A:1203`. It is absent from the populated persisted scenario. |
| `c210dfc68:A:1086` requires zero profile elements after unavailable reconciliation exhausts its attempts. | The assertion now runs on cold history restoration at `A:1208`. The populated persisted scenario proceeds from Retry visibility to recovery without rechecking profile absence. |

The populated version-zero manual retry still succeeds. FIND-003-10 retains credit for that correction.

The cold document starts without the same populated session and query state. Its assertions cannot establish the corresponding populated-page guarantees.

Consequently, R3 does not establish zero lost or weakened assertions. The remaining work is consolidated under FIND-003-15.

No other material prior assertion loss was identified.

## Verification attribution

The supplied execution evidence was inspected against the immutable source.

Evidence root:

    /Users/stevenforrester/.gemini/antigravity-cli/brain/af8b0a3f-4560-469b-9c92-360b88377800/

| Evidence | Observed result |
|---|---|
| `.system_generated/steps/2473/output.txt` | Exit 0. Formatting, dependency checks, linting, UI checks and SPA build completed. UI suite passed 54 files and 330 tests. Focused suite passed four files and 18 tests. |
| `.system_generated/steps/2481/output.txt` | Exit 0. Two tenant-connection tests and one Account budget integration test passed. |
| `.system_generated/steps/2485/output.txt` | Exit 100. Board executed 32 cases with 30 passing. Account executed all ten cases successfully. The wrapper reported the Board branch failure. |
| `scratch/task-003-r3-visuals/visual-summary.json` | 78 unique entries, zero excess document width and zero tracked errors. |
| `scratch/task-003-r3-visuals/account-empty-{dark,light}-{1280,1440,390}.png` | All six images inspected directly against the assigned empty Account study. |

The focused DOM execution emitted `act` and `scrollTo` warnings. Its assertions completed successfully.

The following measurements receive credit within their actual observation boundaries.

| Interaction | First useful render | Settlement | Selected session | Product requests |
|---|---:|---:|---:|---:|
| Cold Account | 149 ms | 758 ms | 1 | 4 |
| Credential continuation | — | 723 ms | 0 | 1 |
| Warm Home to Account | 93 ms | 702 ms | 0 | 0 |

The cancellation execution reported the following values.

| Observation | Value |
|---|---:|
| Browser attempts | 1 |
| Browser cancellations | 1 |
| Server arrivals | 1 |
| Server cancellations | 1 |
| Server completions | 0 |
| Server requests still in flight | 0 |
| Quiet interval | 669 ms |
| Settlement | 788 ms |

The relogin execution reported `TASK003_RELOGIN_OLD_OUTCOME=cancelled`.

The successful Account execution establishes that the restoration case ran. Its existing assertions leave the intervals described in FIND-003-15 unobserved.

## Default launcher reconciliation

The original FIND-003-21 regression concerned the existing default launcher's inability to supply mandatory provider fixtures and reach the required Account branch.

R3 provisions the managed dependencies, retains unconditional fixture checks for unfiltered execution, runs both complete branches, shuts down the servers and propagates the aggregate failure.

The default launcher remains red.

| Board case | Observed failure |
|---|---|
| `Rust deep link boots an interactive sign-in page without the Node host` | `WYRD_AUTH_403_ORIGIN_REFUSED`. The mixed fixture configures its public origin through the proxy while the case addresses the direct listener. |
| `Verify loads the seeded first page through three tenant searches` | The proxy observed five raw query POSTs. |

Revision-4 `acceptance.md:38–50,60–66,96–98,182` assigns the Rust Account journey to TASK-003 and the populated Verify behavior to subsequent work.

Both Board assertions predate R3. The historical acceptance evidence establishes the outstanding Verify work. It does not independently establish that the exact current Origin refusal occurred during the historical execution.

The original launcher regression is corrected. The two deferred assertions remain active, visible and failing.

This disposition does not certify a successful aggregate browser gate or transfer completion credit to subsequent tasks.

## Visual verification limits

The four desktop empty-state captures show the empty API keys panel, helper text and creation action.

Both narrow captures show the mobile navigation trigger, identity and stacked Account sections. The empty keys panel is below the captured fold. Its presence is established through the rendered text assertions.

The light desktop captures retain the `dark` footer label because the capture changes the CSS theme class directly while the footer reads React state. The actual theme control is exercised separately at `A:181–190`.

The error collector excludes designated failed-resource messages. The reported zero count applies to its tracked errors.

These limitations do not invalidate the corrected empty-state observations.

## Production waits and persistence

| Dependency | Assessment |
|---|---|
| PostgreSQL | No added or moved production wait. The constant tracing event follows the existing successful bound transaction acquisition. |
| Scribe | No added or moved production wait. |
| Object storage | No added or moved production wait. |
| Vault | No added or moved production wait. |

The binding counter, classification, fixture seeding, Chromium gates and suite orchestration are verification concerns.

No migration, new production query, additional durable cache or benchmark is indicated.

## Verification limits

Independent reviewers examined immutable source, actual diffs, assertions, recorded executions and supporting visual artifacts.

The read-only review environment prevented independent build, Postgres and Chromium reruns.

The review relies on the supplied execution records for runtime results. Source identity correspondence was independently verified.

## Convergence assessment

This is the third unsuccessful remediation round.

| Category | Assessment |
|---|---|
| Corrected implementation regression | The default launcher now supplies mandatory providers and reaches both complete suites. |
| Corrected evidence gaps | SQL classification, same-viewer replacement, cancellation settlement, invitation refusal, exact provider status and empty-state observations are accepted. |
| Partially corrected evidence | Populated refusal eviction and confirmed relogin cancellation close under FIND-003-15. |
| Incomplete fix | The cold restoration observer terminates before successful confirmation. |
| Fix-induced evidence regression | Two accepted populated restoration assertions moved to a different starting state. |
| Newly established production defects | None. |
| Expanding expectations | None. |

The remaining correction is confined to one existing browser journey and its execution evidence.

No further production redesign, broad browser rerun, new fixture architecture or subsequent-task implementation is justified by this finding.

## Next step

Implement `TASK-003-R4-restoration-privacy.md` and submit one immutable corrected candidate with focused Rust-origin browser execution evidence.

TASK-003 remains incomplete. PASS remains its completion gate.
