---
review_id: task-003-02
task: TASK-003
remediation_task: TASK-003-R1-spa-shell
spec: SPEC-platform-console
spec_revision: 4
base: 843fad2544f2a46d2985239cdc0ee0a676304418
prior_candidate: c2afaab98c2096e02f17ac2dc46a1d09dc6ef847
candidate: c573b7a3a272b4784601c3bf892155036f994548
tested_revision: 97039274a1c3faab4f1fed40702ef2500df977fd
candidate_tree: 468bf7733817bfe502cfdb6297527632fb25017e
tested_tree: ca20f299f260014c802ef14e051484bf01e129f8
source_objects:
  crates: 8a3f1de0751042a9dc1ddb8267d9dfd04d14e233
  scripts: a1a683070a37e257d5d6f334fd8876471b259e57
  mise.toml: f7b9934fce7524886848f331a1bd080f18a109bd
verdict: FIX_REQUIRED
prior_findings_closed: 8
prior_findings_open: 11
new_findings: 1
blocking_findings: 12
---

# TASK-003 remediation closure verdict

**FIX_REQUIRED.** The remediation corrects important build, authentication, logout, navigation and credential behavior. Two user-visible implementation defects remain. Discovery continuation recovery is hidden during a transient outage, and ordinary same-workspace navigation repeats selected-session reads. Required identity-isolation, performance, build and visual evidence remains incomplete.

The approved behavior is settled. No specification revision is required.

## Immutable subject and authority

Repository ` /Users/stevenforrester/Documents/GitHub/wyrd` with the leading space excluded from the path.

The cumulative base and prior candidate are verified ancestors of the candidate. The tested and reviewed revisions have identical source objects listed above. Their full trees differ through planning and evidence records.

Reviewed the remediation range `c2afaab98..c573b7a3a` and relevant cumulative changes from `843fad254..c573b7a3a`, restricted to the assigned source scope.

Governing references include `AGENTS.md`, `.agents/skills/wyrd-task-review/SKILL.md`, `changes/spec-driven-development.md`, `agent_docs/maintainer-style.md`, `TESTING.md`, the applicable security-posture and deployment sections, the original TASK-003 contract, revision-4 acceptance requirements and the complete `task-003-01` verdict, validation and remediation records.

Revision 5 changes delivery sequencing and evidence ownership for subsequent work. TASK-003 was judged against its original revision-4 contract.

## Independent assignments

| Assignment | Coverage |
|---|---|
| `ponytail-rev` | Fresh independent closure validation of all 19 retained findings, affected source, assertions, execution records, sibling callers and carried-forward evidence. |
| Focused build validation | Independently checked rebuild fixture isolation, cleanup behavior, module test count and dedicated HTTP execution. Confirmed the residual FIND-003-3 issue. |
| Focused router validation | Independently traced installed Router and Query behavior and reproduced extra selected-session fetches in a bounded dependency probe. Confirmed FIND-003-20. |

The prior behavior and domain reviews remain applicable to unchanged server authentication, Origin, tenancy and permission boundaries. The changed lifecycle and browser paths receive direct closure review. No new durable storage, migration, production authentication protocol or distributed recovery mechanism requires another specialist assignment.

## Requirement coverage

Location conventions and canonical finding details are in `findings-validation.md`.

| Requirement and scenario | Verified implementation and evidence | Result |
|---|---|---|
| RT-1 §1, anonymous shell, routing, asset policy and non-page responses | `S/src/http/spa.rs:55–200,301–515`, `T/pg_router_smoke.rs:2666–2775,3313–3442`, `E:173,177` | PASS |
| RT-1 §1, clean release assembly and isolated rebuild | `S/build.rs:194–269,539–581`, `scripts/build.sh:33–65`, rebuild verification script, `E:169–174` | UNRESOLVED — FIND-003-1, FIND-003-3 |
| RT-1 §1, missing lazy chunk | `P/router.tsx:29–85,99–239`, `A:797–818` | PASS |
| RT-4, DATA-1 §2, session selection, Origin, bearer and platform separation | Existing authentication consumers, `T/pg_browser_sessions.rs:676–917,2636–3110`, `E:171,176–177` | PASS |
| RT-4 §§1–2, controller replacement and storage | `P/main.tsx:19–35`, `P/lib/session.ts:264–338`, `P/spa.test.ts:84–113` | PASS for the structural mechanism |
| RT-4, RT-6 §§2–3, password correction, shared logout and restoration retry | `P/routes/tenant/AccountPage.tsx:229–249,276–284`, `TenantLayout.tsx:107–144,205–221`, `A:670–706,879–900` | PASS |
| RT-4, RT-5, READ-2 §2, live sibling and delayed identity transitions | `A:824–948,1295–1317`, bound request gate and session controller | UNRESOLVED — FIND-003-9, FIND-003-15 |
| RT-5 §3, narrow keyboard navigation and shell controls | `P/components/WorkspaceShell.tsx:358–391`, `A:158–193,233–255` | PASS |
| RT-5, VIS-1, AC-1 §3, geometry and assigned study comparisons | `A:196–206,954–1015`, `E:167` | UNRESOLVED — FIND-003-19 |
| RT-6, READ-2 §3, advertised methods and continuation recovery | `P/routes/entry/WorkspacesVerifyPage.tsx:45–83`, `U/app/components/onboarding.tsx:75–95,211–224` | FAIL — FIND-003-7 |
| RT-6, AC-1 §3, migrated signup, discovery, invitation, SSO and recovery | `A:1021–1321`, `T/identity_ui_e2e.rs:1432–1517` | UNRESOLVED — FIND-003-17 |
| RT-6 §3, personal key terms, disclosure and revocation | `A:441–664`, Account credential owner and server lifecycle | PASS |
| READ-1, READ-3, DATA-1, AC-P §1, Account statement and analytical budgets | `T/pg_browser_sessions.rs:3127–3457`, SQL credential owner | UNRESOLVED — FIND-003-5 |
| READ-1, READ-3, PERF-1, AC-P §1, real paging and same-session reuse | `P/router.tsx:187–200`, `P/lib/queries.ts:40–54`, `A:341–388` | FAIL — FIND-003-16, FIND-003-20 |
| RT-4, PERF-1, AC-P, AC-I §§1–2, startup, recorder, cache and cancellation | `U/app/lib/spa-recorder.ts`, `P/query-lifecycle.test.ts`, `A:233–410` | UNRESOLVED — FIND-003-13, FIND-003-14 |
| DATA-1, PERF-2, production waits and durable ownership | Prior validated server boundaries and test-only gate wiring | PASS |
| Temporary host containment and exclusions | `T/identity_ui_e2e.rs:1359–1520`, `E:179` | PASS |

## Finding disposition

| Disposition | Stable IDs |
|---|---|
| CLOSED | FIND-003-2, FIND-003-4, FIND-003-6, FIND-003-8, FIND-003-10, FIND-003-11, FIND-003-12, FIND-003-18 |
| OPEN from prior review | FIND-003-1, FIND-003-3, FIND-003-5, FIND-003-7, FIND-003-9, FIND-003-13, FIND-003-14, FIND-003-15, FIND-003-16, FIND-003-17, FIND-003-19 |
| Newly validated OPEN | FIND-003-20 |

The remaining work is concentrated in two implementation corrections, verification isolation and observations that exercise the intended boundary. The eleven open prior findings retain their original IDs.

This is the first unsuccessful remediation round. The two-round convergence assessment is not yet due.

## Verification attribution and limits

The implementation record reports the following executions against the matching source objects.

- Clean standalone SPA build, four Rust SPA module tests and successful same-path HTTP rebuild verification.
- Shared Origin predicate, callback classification, request-gate tests and sixteen focused Postgres integrations.
- The Rust-origin Account wrapper with ten reported Chromium tests and the separate legacy production-host test.
- Formatting, dependency checks, linting and UI verification covering 54 files and 327 tests.

The reported clean server-only check and required binary build were performed at `7f633033a`. The cited Rust server and script inputs were verified unchanged. They do not establish the separately prescribed clean release bundle.

The independent review verified committed identities, ancestry, source object equivalence, relevant cumulative and remediation diffs, actual assertions and `git diff --check`. A focused dependency experiment corroborated FIND-003-20. The review environment was read-only. No independent full runtime rerun was performed.

Passing execution receives credit only for the observed assertions. In particular, the ten-test count does not establish the missing provider transition, delayed identity scenarios or visual differences.

## Production waits and persistence

| Dependency | Assessment |
|---|---|
| PostgreSQL | No new direct production database wait in R1. The existing permission and tenant-resolution owners remain unchanged. FIND-003-20 introduces avoidable repeated browser requests to an existing session operation. |
| Scribe | No added or moved production wait. Existing audit staging remains unchanged. |
| Object storage | No added or moved production wait. |
| Vault | No added or moved production wait. |

The request gate is confined to test support through `S/src/app/server.rs:192–199` and `crates/wyrd/wyrd-testing/src/server.rs:4942–4954,6277–6292`.

No verification execution, direct verification, gateway, Oracle or Scribe ingest implementation changed in this remediation. No benchmark or migration is required.

## Next step

Implement `TASK-003-R2-spa-shell` in `remediation.md` and submit one immutable corrected candidate with revised execution evidence.

TASK-003 remains incomplete. Subsequent implementation remains gated on PASS.
