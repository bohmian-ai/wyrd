# TASK-002 — Identity and authorization

## Verdict

**FIX_REQUIRED**

Three implementation findings and three evidence gaps remain within approved revision 4. No specification change is required.

## Immutable subject

| Field | Value |
|---|---|
| Repository | `/Users/stevenforrester/Documents/GitHub/wyrd` |
| Branch | `spike/platform-console` |
| Base | `ea2c9e59e543215bdd439eefbac02ab0ec836495` |
| Candidate | `17b3878242e137cf5628823d9818f59cf2b90eb0` |
| Specification | `SPEC-platform-console`, approved revision 4 |
| Original task | `changes/active/platform-console/tasks/TASK-002-identity-authorization.md` |
| Review | Initial candidate validation |
| Exclusion | Maintainer-authorized lint changes in `1817809c0` |

## Authority

- `AGENTS.md` and applicable documentation and SDK directory rules.
- `.agents/skills/wyrd-task-review/SKILL.md`.
- `changes/spec-driven-development.md`.
- `agent_docs/maintainer-style.md`.
- `TESTING.md`.
- `architecture/wyrd-security-posture.md`, first-party browser sessions.
- `changes/active/platform-console/spec.md`, revision 4.
- `changes/active/platform-console/acceptance.md`.
- Original TASK-002 implementation and verification record.

## Review assignments

| Reviewer | Assignment and disposition |
|---|---|
| `behavior-rev` | Primary implementation, requirements, consumer coverage, assertions, repository rules and execution evidence. Report received. |
| `domain-rev` | Security, tenancy and Oracle boundary. Report received with its explicit investigation limitation. |
| Independent domain follow-up | Documented Rust authorization and Oracle functional contracts, existing assertions and the additional Experiment origin finding. Source validation completed. |
| `ponytail-rev` | Independent reconciliation of discovery findings, requirement coverage, proof quality, affected consumers and remediation scope. |

Separate invariant and system reviewers were omitted because this candidate retains the existing session persistence, recovery, migration and recording mechanisms. The relevant lifecycle and failure behavior was assigned to the primary and domain reviews.

Separate repository and maintainer reviewers were omitted because the primary review covered the cross-tier changes and owner conventions. The candidate introduces no independent storage subsystem or replacement application architecture.

The domain review remains limited to documented behavior and source-backed functional coverage. Independent vulnerability investigation was outside the completed assessment.

## Reconciled acceptance matrix

Statuses cover the portion assigned to TASK-002.

| Requirement | Implementation and proof | Status | Findings |
|---|---|---|---|
| RT-4 | Rust selection, enumeration, bearer precedence, session revocation, Origin, suspension and audit assertions at `pg_browser_sessions.rs:242–625,676–923,2675–3106`. Current UI loses matching cookie multiplicity. | **FAIL** | FIND-002-3 |
| RT-6 | Clean CLI reset, safe URL, replay refusal, renewal revocation, surviving administrator key and fresh login at `principal_journey.rs:668–1002`. Migrated startup and browser fixtures remain inconsistent. Identity executions incomplete. | **FAIL** | FIND-002-1, 2, 6 |
| ADM-1 | Shared operation definitions, scope checks, catalog and independent compilation at `wyrd-spec/src/auth/access.rs:458–530,571–957,991–1036`. Catalog and custom-role journeys recorded. | **PASS** | — |
| STORE-2 | Explicit assignment behavior and cold reload at `pg_principal_roles.rs:2750–2847`. No migration, compatibility route or inferred execution grant introduced. | **PASS** | — |
| AC-1 | Clean initialization and recovery recorded. Current-host and deployment authentication journeys incomplete. | **FAIL** | FIND-002-1, 2, 3, 6 |
| AC-5 | Four-grant matrix, direct execution access, publication delivery, SQL identities and counts, active revocation and retained GitHub controls at `pg_principal_roles.rs:2380–2847` and `pg_github_pull_requests.rs:3323–3769`. | **PASS** | — |
| DATA-1 | Existing storage ownership preserved. Changed Oracle performance evidence incomplete. | **UNRESOLVED** | FIND-002-5 |
| READ-1 | Catalog request isolation and measured-subject cardinalities present. Probe sensitivity unproven. | **UNRESOLVED** | FIND-002-4 |
| READ-2 | Functional grant enforcement and revocation assertions are substantive. The active UI still discards ambiguous session input. | **FAIL** | FIND-002-3 |
| READ-3 | Authentication baselines, grants and zero-product-work assertions present. Positive control gap remains. | **UNRESOLVED** | FIND-002-4 |
| PERF-1 | No new SPA navigation or query-cache owner in this assignment. Catalog is one direct operation. Browser navigation instrumentation remains assigned to 003. | **PASS** | — |
| PERF-2 | Source wait inventory complete. Connected warm Oracle and delayed-recording proof incomplete. | **UNRESOLVED** | FIND-002-5 |
| AC-P | Catalog probe sensitivity and changed Oracle execution evidence remain open. | **UNRESOLVED** | FIND-002-4, 5 |
| AC-I | Active grant revocation and cold reload are exercised. SPA cache reconciliation and interaction timing remain assigned to later tasks. | **PASS** | — |

The three recorded Board failures assigned to later tasks do not create TASK-002 findings. The Trigger and Operator vocabulary cutover remains assigned to TASK-005.

## Validated findings

| Stable ID | Classification | Required closure |
|---|---|---|
| FIND-002-1 | INCORRECT | Align startup origins and demonstrate human login and browser-key refusal on Linux. |
| FIND-002-2 | INCORRECT | Align production-host and Experiment fixture origins with Rust and execute both journeys. |
| FIND-002-3 | INCORRECT | Preserve cookie multiplicity through the existing UI and verify ambiguous-session refusal without mutation. |
| FIND-002-4 | EVIDENCE_GAP | Establish positive SQL and Oracle observations on the catalog probes. |
| FIND-002-5 | EVIDENCE_GAP | Establish cold, connected warm and delayed-recording behavior on the affected Oracle path. |
| FIND-002-6 | EVIDENCE_GAP | Supply missing identity and Rust SDK execution evidence with reproducible selectors. |

Detailed source validation is recorded in `findings-validation.md`.

## Acceptance criteria for re-review

1. All six stable findings have observable closure against a new immutable candidate.
2. The shared public-origin corrections preserve strict Rust Origin validation.
3. The current UI preserves workspace selection, independent sessions, unrelated workspace cookies and existing enumeration behavior.
4. Catalog measurements register positive controls and retain authenticated baselines at both cardinalities.
5. The retained-review Oracle journey produces correct populated results with zero additional warm catalog statements and caller completion during delayed recording.
6. The missing identity and SDK journeys execute with nonempty selections.
7. Both official startup lanes pass on Linux, with the tested source revision and image provenance recorded.
8. Execution evidence identifies the corrected revision, exact commands, actual test counts, results and limitations.
9. Re-review checks the remediation delta and affected cumulative consumers. Unchanged credible evidence may carry forward.

## Verification limits

This was a read-only source and evidence audit. No application test runs, benchmarks, builds or deployments were performed.

The current host is macOS arm64. The official image build explicitly requires Linux. This prevents local startup execution but does not prevent source validation or preparation of the required Linux verification.

No prior formal remediation verdict was supplied. The implementation record’s earlier corrective work is treated as candidate evidence.

**Completion gate remains closed.**
