# TASK-002 — Identity and authorization remediation review

## Verdict

**FIX_REQUIRED**

The production corrections address the prior source defects. Four evidence gaps prevent acceptance. No specification revision is required.

## Immutable subject

| Field | Value |
|---|---|
| Repository | `/Users/stevenforrester/Documents/GitHub/wyrd` |
| Branch | `spike/platform-console` |
| Original base | `ea2c9e59e543215bdd439eefbac02ab0ec836495` |
| Prior candidate | `17b3878242e137cf5628823d9818f59cf2b90eb0` |
| Prior review commit | `f83e3eae8ea9b97524a7df2557d04b338d06bdba` |
| Remediation candidate | `92d9acaf031e2db2a39e36ebe942f07ae7740c1d` |
| Specification | `SPEC-platform-console`, approved revision 4 |
| Task | `TASK-002-identity-authorization.md` |
| Review | `task-002-02` |
| Exclusion | Maintainer-directed lint policy changes in `1817809c0` |

The prior review commit contains only review artifacts. The remediation delta contains twelve files, 512 insertions and 42 deletions.

## Authority

- Root `AGENTS.md` and `TESTING.md`.
- `.agents/skills/wyrd-task-review/SKILL.md`.
- `changes/spec-driven-development.md`, review and remediation.
- `changes/implementation-execution.md`, equivalent verification.
- `agent_docs/maintainer-style.md`.
- `architecture/wyrd-security-posture.md`, first-party browser sessions.
- `changes/active/platform-console/spec.md`, revision 4.
- `changes/active/platform-console/acceptance.md`.
- Original TASK-002 and `review/task-002-01/` findings, verdict and remediation.

## Reviewer assignments

| Reviewer | Boundary |
|---|---|
| `ponytail-rev` | Independent remediation validation, prior closure, affected consumers, source changes and execution evidence. |
| `oracle_check` | Independent focused validation of retained-review result assertions and delayed recording. |
| `session_check` | Independent focused validation of browser-session survival and redirect behavior. |
| `gate_check` | Independent focused validation of workspace Clippy equivalence and carry-forward. |

The focused checks corroborated the retained evidence gaps. No fresh broad discovery pass was necessary. The remediation retains the previously reviewed Rust authorization, persistence, Oracle production and recording owners. The prior functional domain assessment carries forward within its documented limits.

## Reconciled acceptance matrix

| Requirement | Implementation and evidence | Status | Findings |
|---|---|---|---|
| RT-4 | Rust selection, bearer precedence and current UI multiplicity corrected. Independent survival assertions incomplete. | UNRESOLVED | 3 |
| RT-6 | CLI recovery and human identity journeys credited. Official image execution outstanding. | UNRESOLVED | 1, 6 |
| ADM-1 | Shared permission definitions, catalog metadata, compatible scope enforcement and grant assertions retained. | PASS | — |
| STORE-2 | Explicit assignments, independent execution grants and cold reload evidence unchanged. | PASS | — |
| AC-1 | Production-host, Experiment and identity executions recorded. Image and session-survival proof incomplete. | UNRESOLVED | 1, 3, 6 |
| AC-5 | Existing permission matrix, active revocation and retained-history controls remain credible. | PASS | — |
| DATA-1 | Storage ownership retained. Delayed-result membership insufficiently asserted. | UNRESOLVED | 5 |
| READ-1 | Catalog positive probes, cardinalities and request measurements established. | PASS | — |
| READ-2 | Rust enforcement and ambiguous refusal established. Positive session preservation incomplete. | UNRESOLVED | 3 |
| READ-3 | Exact authentication baselines, zero product SQL and zero submissions established for catalog. | PASS | — |
| PERF-1 | Existing TASK-002 scope unchanged. SPA navigation ownership remains with TASK-003. | PASS | — |
| PERF-2 | Connected warm cost and recording order established. Exact delayed result incomplete. | UNRESOLVED | 5 |
| AC-P | Catalog measurement closed. Retained-review exact IDs and delayed SQL accounting incomplete. | UNRESOLVED | 5 |
| AC-I | Existing active revocation and cold reload assertions retained for this assignment. | PASS | — |
| Repository gates | Updated workspace lint and revision-linked evidence outstanding. | UNRESOLVED | 6 |

## Validated finding disposition

| Stable ID | Disposition |
|---|---|
| FIND-002-1 | Open — Linux official-image execution |
| FIND-002-2 | Closed |
| FIND-002-3 | Open — direct authenticated session-survival proof |
| FIND-002-4 | Closed |
| FIND-002-5 | Open — exact retained membership and delayed SQL comparison |
| FIND-002-6 | Open — mandatory lint and reproducible execution evidence |

Detailed validation is recorded in `findings-validation.md`.

## Linux execution decision

The startup source correction is accepted at the source level.

The Darwin restriction is genuine. Linux CI is the repository's designated execution environment. The existing image job supplies an appropriate verification path.

The missing execution remains an evidence gap under the explicit TASK-002 acceptance scenario and prior remediation §6.G. A CI handoff alone cannot establish the expected runtime behavior.

The appropriate candidate verdict is `FIX_REQUIRED`.

## Verification limits

- The independent audit was read-only.
- Candidate HEAD, branch and original merge base matched the supplied identities.
- All four startup scripts passed individual syntax checks.
- The remediation diff passed `git diff --check`.
- The cumulative diff excluding prior review artifacts passed whitespace checking. The prior Markdown review artifacts contain trailing whitespace and are excluded from source findings.
- Application suites, container builds and lint lanes were not rerun during this audit. Reported execution counts were reconciled against source and the implementation record.
- No Linux image execution result or provenance was available in the reviewed evidence.
- No files were created or modified.

## Convergence

This is the first formal remediation re-review. The remaining scope is substantially narrower than the initial review.

The production corrections should be preserved. The next remediation needs two focused test corrections and completion of the outstanding verification evidence.

**TASK-002 remains incomplete. TASK-003 should await independent PASS.**

**Verdict path** `changes/active/platform-console/review/task-002-02/verdict.md`

**Remediation path** `changes/active/platform-console/review/task-002-02/remediation.md`

These are intended report locations. The read-only instruction precludes writing them.
