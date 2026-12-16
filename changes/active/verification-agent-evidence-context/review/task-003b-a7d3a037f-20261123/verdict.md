# TASK-003B review — FIX_REQUIRED

## Immutable subject and authority

- Candidate: `a7d3a037f7e3893780252ef540bffa29de831d0e`.
- Destination checkpoint/base: `9b31998b280ab1b28b57bde6c34aaec8dd0cb48f`.
- Merge: `d85a22b8d34a6e0dd0faaa5647f67895a0811422`.
- Pinned source: `05fc05138a0a72d59a2fd9b96fae5e6e4ad6f285`.
- Original task: [TASK-003B](../../tasks/TASK-003B-merge-authorization-parent.md),
  checkpoint contract and candidate execution record.

The maintainer's direct integration instruction governs: no separate spec,
TDD or benchmarks. Existing architecture, root/directory AGENTS, bounded
implementation execution, maintainer style and TESTING govern preservation,
ownership, safety and proof. This review does not reopen the parent's feature
review or authorize further experiment features.

Inspected checkpoint-to-candidate and both-parent/remerge comparisons. HEAD
remained the candidate and tracked source stayed unchanged. Only this new review
directory was written; no implementation, merge, commit, push or deployment.

## Independent assignments

- `task003b_behavior`, fresh behavior-rev: all four acceptance entries,
  cross-language consumers/projections, session preservation, ordinary repo
  rules, Git completion and scope. [Report](task-review-behavior.md).
- `task003b_domain`, fresh domain-rev: permission/Card scopes/external ToolId,
  MCP tenant/egress/credential boundaries, shared KMS and startup/per-request
  failure containment, including the renewal fixture repair.
  [Report](task-review-domain.md).
- `task003b_invariant`, fresh invariant-rev with scoped system recovery:
  Bifrost fence/replay, experiment history/coordination, migration collision,
  process-root memory accounting and interruption/recovery proof.
  [Report](task-review-invariants.md).
- `task003b_validation`, fresh ponytail-rev: independently checked coverage,
  proof strength, specialist applicability and every proposal.
  [Validation](findings-validation.md).

No separate repo reviewer: behavior-rev retained cross-tier rule coverage.
No separate maintainer reviewer: integration adds no substantial owner or
abstraction. No separate system reviewer: domain and invariant assignments
explicitly cover the affected failure/recovery paths. All selected reports
were obtained; no reviewer validated its own finding.

## Reconciled coverage

| Task acceptance | Implementation and available proof | Result |
| --- | --- | --- |
| 1. Both inputs survive | Correct merge parents, both input ancestry checks exit 0, no MERGE_HEAD; checkpoint session/runtime and review records preserved. Candidate adds only task evidence after merge. Independently checked Git outcomes in [git-verification](git-verification.md). | PASS |
| 2. Existing Agent/MCP journeys | Exact ToolId and Card permissions, hosted target checks, real protected MCP credential write/open, tenant/egress/refusal/revocation assertions, shared OperatorSecrets wiring, session status/media replay. Candidate records focused permission/session/MCP/hosted/connection successes. | PASS |
| 3. Tracking and recovery | Five Bifrost tables, unchanged tracking/history owner, deterministic IDs, partial-delivery/completeness journeys and negative real-SQL recovery inspected. Positive accepted replay through production SQL fence resolution lacks credible executed proof; see validated finding. | FAIL — FIND-TASK-003B-1 |
| 4. Parent behavior/projections | Auth/contact/gateway/SQL and touched SDK authoring/verification proof recorded; exports/stubs/native projections inspected. Hardware migration is a byte-identical later-version rename within the recorded unpublished/disposable scope. Forge fixture accounts for shared Scribe bytes without weakening refusal or cleanup; renewal fixture uses the correct operation shape; future boxing preserves the awaited operation. | PASS |

Behavioral verification: **FIX_REQUIRED for one EVIDENCE_GAP**. No validated
production implementation defect was established. Passing source inspection
does not substitute for the missing required recovery seam proof.

TDD compliance: **NOT_APPLICABLE**, by explicit integration instruction.
Benchmarks: **NOT_REQUIRED**, by the packet waiver. No historical RED,
benchmark or new performance instrumentation is requested.

## Validated finding and correction

Retain **FIND-TASK-003B-1 — EVIDENCE_GAP**, independently confirmed from
discovery proposal INV-1. Its full diagnosis, authority, source/assertion
locations and smallest correction are recorded once in
[findings-validation](findings-validation.md).

The existing positive restart fixture bypasses SQL fence resolution. The
real-Postgres/WAL crash case proves unfenced suppression and subsequently
acknowledges retries, but does not restart those accepted batches. Together
they do not establish acceptance entry 3's positive production recovery claim.

One bounded remediation task:
[TASK-003B-R1](TASK-003B-R1-prove-accepted-sql-recovery.md). Locate equivalent
executed proof or extend the existing owner test to recover its accepted retry.
No production change or broad suite is prescribed.

## Verification limits and dispositions

Historical runs are evidenced by the committed task record, checked against
actual assertion bodies and selectors. Review independently executed read-only
Git checks, not builds, journeys or migrations. No extra raw-log archive format
is required by authority, so its absence alone is not a finding.

- Full Bifrost lane: 1081/1082 before a test-only Forge correction; the exact
  failing test then passed. That focused rerun is appropriate for this bounded
  assertion repair; repeating the full lane is not required to close this review.
- Python/TypeScript experiment journeys were not run. Existing touched
  authoring/verification journeys ran; further recording SDK delivery belongs
  to TASK-004. This omission is not retained as a separate integration defect.
- Live Slack/PagerDuty smoke needs credentials and is outside this task;
  actual protected external MCP proof is a different, executed fixture.
- Keyless startup and unchanged remote KMS backend tests were not separately
  rerun here. Shared-owner source and actual file-KMS MCP integration were
  inspected; no per-backend MCP repetition obligation is added.
- Retained database migration history was not inspected. Acceptance is limited
  to the recorded unpublished/disposable determination. A retained database
  with the old version still needs a separate non-destructive migration decision.
- Clean-working-tree `git diff --check` passes. The full checkpoint-to-candidate
  range reports nine inherited blank lines at EOF: eight in changes/active and
  one in examples/finance-release/finance_service.ts. The task's location summary
  is inaccurate. No full-range form of that check was prescribed, and these
  inherited whitespace differences do not become a new behavioral blocker.
- Source-worktree nonmutation and no-push claims are historical execution
  records; current source-branch movement does not change the pinned candidate.

First TASK-003B review; no remediation convergence history applies. Review stops
at this verdict and returns the remediation task to the caller.
