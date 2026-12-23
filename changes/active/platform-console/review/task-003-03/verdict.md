---
review_id: task-003-03
task: TASK-003
remediation_task: TASK-003-R2-spa-shell
spec: SPEC-platform-console
spec_revision: 4
base: 843fad2544f2a46d2985239cdc0ee0a676304418
original_candidate: c2afaab98c2096e02f17ac2dc46a1d09dc6ef847
prior_candidate: c573b7a3a272b4784601c3bf892155036f994548
prior_tested_revision: 97039274a1c3faab4f1fed40702ef2500df977fd
candidate: c210dfc68e29b97d0b12642c266b8c74b2f56659
tested_revision: fa923d1a9025153e0fd02ca10b3d6a74b40ae849
candidate_tree: 4e3e771e778bcd14893304d432331495a99bed3a
tested_tree: dbe4b57b03dc009f6beb293221d34e714e4a954f
source_objects:
  crates: fab1f4c85c6d950274fb0924982a75430f1a7223
  scripts: b5294ab74e61e1b9108cebcd8734c75e63b5dfec
  mise.toml: f7b9934fce7524886848f331a1bd080f18a109bd
verdict: FIX_REQUIRED
remediation_round: 2
previously_closed_preserved: 8
newly_closed: 6
prior_findings_closed: 14
prior_findings_open: 6
new_findings: 1
blocking_findings: 7
---

# TASK-003 remediation closure verdict

**FIX_REQUIRED**

R2 closes six of the twelve outstanding findings. All eight previously closed findings remain closed.

The two outstanding production defects from the previous review, discovery continuation recovery and redundant selected-session reads, are corrected. Six acceptance evidence gaps remain. A newly validated regression breaks the existing default browser journey launcher when its environment lacks separately configured identity providers.

The review also identified one lost prior assertion concerning the exact HTTP status of the mixed-SSO methods response.

The approved behavior remains sufficiently clear. No specification revision is required.

## Immutable subject

Repository `/Users/stevenforrester/Documents/GitHub/wyrd`.

The cumulative base and prior reviewed candidate are verified ancestors of the current candidate.

The reviewed source and tested source have identical `crates`, `scripts` and `mise.toml` objects. Their complete trees differ through the appended TASK-003 evidence record.

The independent review examined the remediation and cumulative ranges.

```bash
git diff c573b7a3a..c210dfc68 -- \
  crates/ scripts/ mise.toml \
  changes/active/platform-console/tasks/TASK-003-spa-shell.md

git diff 843fad254..c210dfc68 -- crates/ scripts/ mise.toml
```

The remediation range contains thirteen changed files within those paths. The cumulative source range contains 102 changed files.

Commit `8204af4eb` changes only `AGENTS.md` and three repository skill files. Its workflow changes do not alter the implementation source or expand the approved product contract.

Both scoped diff whitespace checks passed. The candidate remained immutable throughout review.

## Governing authority

- `AGENTS.md`
- `.agents/skills/wyrd-task-review/SKILL.md`
- `changes/spec-driven-development.md`
- `changes/implementation-execution.md`
- `agent_docs/maintainer-style.md`
- `TESTING.md`
- `architecture/wyrd-security-posture.md`, first-party browser sessions and affected authorization boundaries
- `architecture/operations/deployment-and-release.md`, SPA embedding and delivery
- `changes/active/platform-console/spec.md`, approved revision 4, preserved at `8b9714377d452a0429e68c11a2522d76be153441`
- Original `tasks/TASK-003-spa-shell.md`
- Applicable acceptance, runtime architecture and assigned visual study references
- `review/task-003-01/verdict.md`
- `review/task-003-02/verdict.md`
- `review/task-003-02/findings-validation.md`
- `review/task-003-02/remediation.md`

The revision-4 specification object is `4f297594e7c83180d1207cceb2b4e7963efaa6e8`.

Revision 5 introduces subsequent cutover sequencing and browser evidence transfer obligations. TASK-003B remains excluded.

## Independent assignments

| Assignment | Scope and disposition |
|---|---|
| `ponytail-rev` | Fresh independent remediation validator. Reviewed all twenty prior finding dispositions, actual diffs, acceptance coverage, affected consumers, assertions, execution evidence and specialist conclusions. |
| `invariant-rev` | Reviewed the changed authenticated parent, selected-session reuse, QueryClient lifecycle, restoration, refusal, relogin and delayed identity transitions. |
| `domain-rev` | Reviewed the materially changed tenant and session journeys, browser recorder, gate triggers, fixture selection, visual observations and preservation of prior assertions. |
| Focused SQL validation | Independently examined the unresolved Account statement classification, restricted tenant context, production query correspondence and plan evidence. |
| Focused launcher validation | Independently traced the newly proposed default browser launcher regression through the existing mise task, provider lifecycle, Rust fixture and browser consumers. Confirmed FIND-003-21. |

A separate first-review behavior assignment was unnecessary for this remediation round. The validator retained coverage of the remaining requirements, build isolation, repository rules and verification attribution.

The existing server authentication, Origin, durable ownership and deployment boundaries retain applicable prior specialist evidence. R2 introduces no new authorization protocol, migration, shared persistence mechanism or distributed recovery architecture requiring additional repository, maintainer or system reviewers.

All selected independent reports were received and reconciled.

## Requirement coverage

Source abbreviations are defined in `findings-validation.md`. References to `E` identify implementation evidence independently checked against source.

| Requirement and original scenario | Implementation and evidence | Result |
|---|---|---|
| RT-1 §1, anonymous shell, routing, asset policy and non-page responses | `S/src/http/spa.rs:55–200,301–515`, `T/pg_router_smoke.rs:2666–2775,3313–3442`, prior verified executions | PASS |
| RT-1 §1, clean release assembly, freshness and isolated rebuild | `S/build.rs:194–269,539–581`, `scripts/build.sh:33–65`, `scripts/checks/verify-spa-rebuild.sh:7–127`, `S/src/http/spa.rs:516–903`, `E:217–219` | PASS |
| RT-1 §1, missing lazy chunk and unsaved form | `P/router.tsx:29–85`, `P/components/PreloadErrorBanner.tsx`, `A:976–997` | PASS |
| RT-4, DATA-1 §2, selected authentication, Origin, bearer and platform boundaries | Existing authentication consumers and `T/pg_browser_sessions.rs:676–917,1100–1590,1879–2233,2636–3110` | PASS |
| RT-4 §§1–2, session ownership, client disposal and storage | `P/main.tsx`, `P/lib/session.ts:264–338`, `P/spa.test.ts:84–113` | PASS for the structural mechanism |
| RT-4, RT-6 §§2–3, password correction, shared logout and manual restoration recovery | `P/lib/session.ts:341–362`, `P/query-lifecycle.test.ts:198–318`, `A:519–814,1076–1090,1224–1250` | PASS |
| RT-4, RT-5, READ-2 §2, active sibling and delayed identity transitions | `P/routes/tenant/TenantLayout.tsx:109–192`, `A:1024–1290,1754–1809` | UNRESOLVED — FIND-003-9, FIND-003-15 |
| RT-5 §3, shell geometry, keyboard and narrow navigation | `P/components/WorkspaceShell.tsx`, `A:148–258` | PASS |
| RT-5, VIS-1, AC-1 §3, assigned visual comparisons | `A:1306–1467`, `E:209–216` | UNRESOLVED — FIND-003-19 |
| RT-6, READ-2 §3, discovery continuation recovery and cancellation | `P/routes/entry/WorkspacesVerifyPage.tsx:45–100`, `A:832–961` | PASS |
| RT-6, AC-1 §3, migrated signup, invitation, provider and recovery journeys | `T/identity_ui_e2e.rs:1685–1996`, `A:1522–1834` | UNRESOLVED — FIND-003-17 |
| RT-6 §3, personal key terms, disclosure and revocation | `P/routes/tenant/AccountPage.tsx`, `A:519–814` | PASS |
| READ-1, READ-3, DATA-1, PERF-2, AC-P §1, statement work and analytical submissions | `T/pg_browser_sessions.rs:3127–3506`, production credential owner, `E:191–198` | UNRESOLVED — FIND-003-5 |
| READ-1, READ-3, PERF-1, AC-P §1, actual paging and same-session reuse | `P/router.tsx:188–202`, `TenantLayout.tsx:78–90`, `A:334–343,397–440,472–477` | PASS |
| RT-4, PERF-1, AC-P, AC-I §§1–2, startup, mounted cache lifecycle and affected-only refresh | `P/query-lifecycle.test.ts:19–197,320–372`, `A:362–391,582–618` | PASS |
| AC-P §2, whole-interaction recording through cancellation | `U/app/lib/spa-recorder.ts`, `A:832–879,1024–1034,1224–1246` | UNRESOLVED — FIND-003-13 |
| TASK-003 §1, existing browser launcher and temporary host containment | `mise.toml:937–950`, `T/identity_ui_e2e.rs:1423–1562,1685–1996`, `A:1370,1719–1721` | FAIL — FIND-003-21 |
| DATA-1, PERF-2, persistence and production waits | Existing server owners and test-only fixture wiring | PASS |
| TASK-003 exclusions | Temporary host retained, subsequent product and cutover work excluded | PASS |

## Finding disposition

| Disposition | Stable IDs |
|---|---|
| Previously closed and preserved | FIND-003-2, FIND-003-4, FIND-003-6, FIND-003-8, FIND-003-10, FIND-003-11, FIND-003-12, FIND-003-18 |
| Newly closed in R2 | FIND-003-1, FIND-003-3, FIND-003-7, FIND-003-14, FIND-003-16, FIND-003-20 |
| Remaining evidence gaps | FIND-003-5, FIND-003-9, FIND-003-13, FIND-003-15, FIND-003-17, FIND-003-19 |
| Newly confirmed regression | FIND-003-21 |

Canonical findings and supporting evidence are recorded once in `findings-validation.md`.

## Prior assertion preservation

The eight previously closed findings retain their accepted behavioral assertions.

The direct rail, sidebar, header and status dimensions lost during R1 have been restored. The mounted QueryClient and stale-return replacements retain pending, fresh, refresh and eviction observations. The real workspace-switch and sibling-logout cancellation checks supersede the earlier tab-close proxy.

One prior assertion was weakened outside the eight previously closed findings. The mixed-SSO methods response previously required exact HTTP 200. Its replacement checks the response body without preserving that exact status requirement.

Consequently, the full candidate does not establish zero lost or weakened assertions. FIND-003-17 retains this correction.

## Verification attribution and limits

The implementation record reports the following successful executions.

| Execution | Recorded result |
|---|---|
| Clean release bundle at `fa923d1a9` | PASS |
| Standalone SPA and required server binary at `fa923d1a9` | PASS |
| Isolated same-path rebuild at `0f445fe92` | PASS |
| Formatting, dependency checks and linting at `399d2834f` | PASS |
| UI checks at `399d2834f` | 54 files, 328 tests passed |
| SPA module tests | 4 passed |
| Request-gate tests | PASS |
| Focused Account Postgres measurement | 1 passed |
| Legacy production-host integration at `fa923d1a9` | 1 passed |
| Focused Rust-origin Account Chromium execution at `fa923d1a9` | 1 Rust wrapper, 10 browser tests passed |
| Visual summary | 78 recorded entries |

The separate rebuild execution receives credit because the relevant build and verification owners remain unchanged. The later production UI adjustment does not alter the isolated rebuild mechanism.

The final test-only change at `fa923d1a9` received a reported TypeScript check and complete focused Account execution. Earlier applicable structural and unit evidence remains usable.

The following reported measurements receive credit within their actual assertion boundaries.

| Interaction | First useful render | Settlement | Selected session | Product requests |
|---|---:|---:|---:|---:|
| Cold Account | 138 ms | 761 ms | 1 | 4 |
| Credential continuation | — | 738 ms | 0 | 1 |
| Warm Home to Account | 114 ms | 710 ms | 0 | 0 |

The independent reviewers inspected pinned source, actual assertions, prior records and execution claims. The read-only environment prevented independent build, Postgres and Chromium reruns.

The recorded focused execution does not establish successful execution of the default browser launcher. The visual summary does not independently establish every claimed visual state or error observation.

## Production waits and persistence

| Dependency | Assessment |
|---|---|
| PostgreSQL | No added or moved production wait in R2. Same-workspace navigation removes repeated browser requests to the existing selected-session operation. |
| Scribe | No added or moved production wait. Existing audit behavior remains unchanged. |
| Object storage | No added or moved production wait. |
| Vault | No added or moved production wait. |

The fixture seeding, plan analysis, request gates and browser measurements remain test concerns.

No migration, benchmark, new durable client behavior or additional production storage mechanism is required.

## Convergence assessment

This is the second unsuccessful remediation round.

| Category | Assessment |
|---|---|
| Corrected implementation defects | Discovery continuation recovery and redundant selected-session reads are closed. |
| Incomplete fixes | Six existing findings retain narrower evidence gaps. Their credited portions remain accepted. |
| Fix-induced regression | FIND-003-21 arises from strengthening required provider prerequisites without updating the existing default launcher. |
| Lost prior proof | FIND-003-17 retains the exact mixed-SSO response status assertion removed during R2. |
| Missed original product defects | No additional production defect was retained in this round. |
| Expanding expectations | None authorized. No additional product capability, cutover, migration or benchmark enters remediation. |

The remaining work is concentrated in assertion discrimination, measurement attribution and fixture provisioning.

R3 should preserve the corrected production implementation unless a focused regression test demonstrates an actual defect.

## Next step

Implement `TASK-003-R3-spa-shell` from `remediation.md` and submit one immutable corrected candidate with focused execution evidence.

TASK-003 remains incomplete. PASS remains the completion gate.
