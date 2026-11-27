# TASK-005 — FIX_REQUIRED

TASK-005 does not yet satisfy its assigned inspection contract. Independent
discovery and validation retained eight blocking findings: seven concrete
implementation defects and one retention evidence gap. No implementation,
commit, merge or push was performed by this review.

## Immutable subject and authority

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping`.
- Base: `512b8cbbab58d2043be9fb2c37a1506756d6d189`.
- Candidate: `b4e1ed3632c8190681773f67fa1d6f3e615e316b`.
- Reviewed range: `git diff 512b8cbba..b4e1ed363`; base is the merge base,
  so the three-dot range describes the same change.
- Original task: [TASK-005](../../tasks/TASK-005-artifact-inspection.md), read
  only at the candidate with its restored scenario order.
- Assigned requirements: REQ-007 and REQ-013–016 in
  [the approved spec](../../spec.md), using its committed revision-9 content.
  TASK-005 labels itself revision 10; the unrelated working-tree spec is
  revision 15. This report does not claim those are identical revisions.
- The current maintainer instruction controls the two settled decisions:
  artifact tools are Agent-only, and accepted run authority lasts until its
  deadline, with grant revocation applying at the next run. No finding demands
  standalone surfaces or mid-run grant refresh. The label discrepancy does not
  prevent auditing the unchanged assigned inspection requirements.

Governing references include root and applicable nested AGENTS, the
spec-driven-development workflow, maintainer/Rust/error/agent-surface guides,
TESTING, the architecture authority map, Artifact inspection and hosted capacity
in `architecture/wyrd-design.md`, security authorization/custody boundaries in
`architecture/wyrd-security-posture.md`, and the approved Artifact tool design.
The user-reported limitations are implementation evidence, not scope removal.

## Independent assignments

| Reviewer | Boundary and report |
| --- | --- |
| behavior-rev | Complete assigned requirements, scenarios, consumers, repository rules and maintainability: [behavior report](task-review-behavior.md). |
| domain-rev | Sensitive authority, tenant isolation, verified transfer, no-overwrite placement, cleanup and retention: [domain report](task-review-domain.md). |
| invariant-rev | Shared readers, media correctness, cursor limits, buffer lifetimes and managed memory: [invariant report](task-review-invariants.md). |
| ponytail-rev | Fresh independent source validation of every proposal, coverage reconciliation and specialist applicability: [validation](findings-validation.md). |

The primary retained coverage outside specialist assignments. No additional
repo/maintainer/system reviewer was selected: the change introduces no new
deployment topology, coordination schema or broad owner replacement requiring
separate expertise. Existing Tracking, MCP, provider, resource and citation
owners were traced across seams. All selected reports are present. No validator
finding required another independent validation pass.

## Reconciled coverage

The detailed reconciled matrix, implementation locations, assertions and
execution records are in
[independent coverage reconciliation](findings-validation.md#independent-coverage-reconciliation).
It is the coverage matrix of this verdict. Its passing rows establish mounted
PNG/CSV delivery, Run discovery and exact output identity, the delayed-CI
publication seam, verified original transfer, path cleanup/no overwrite,
tenancy, next-run revocation and direct external MCP media delivery.

The failed rows cover supported selection discovery, managed memory,
GIF disposal, table continuation limits, named PDF/TIFF visual pages,
external-file selection, dynamically accepted citations and retention proof.
Passing transport or custody tests do not close those failures.

## Validated blockers and remediation

Full findings are recorded once in
[findings-validation.md](findings-validation.md#retained-findings).

| Stable ID | Classification | Blocking result |
| --- | --- | --- |
| FIND-TASK-005-1 | INCORRECT | Provider-advertised schema excludes supported page/sheet/text/auto selections. |
| FIND-TASK-005-2 | VIOLATION | Source charges expire before retained bytes; workspace/selection buffers bypass managed admission. |
| FIND-TASK-005-3 | INCORRECT | Ignored GIF disposal silently returns wrong later-frame pixels. |
| FIND-TASK-005-4 | VIOLATION | Edited continuation can exceed the mandatory 200-row maximum. |
| FIND-TASK-005-5 | MISSING | Specifically required bounded PDF/TIFF page pixels are unavailable. |
| FIND-TASK-005-6 | MISSING | No admitted external-file handle can enter artifacts.open. |
| FIND-TASK-005-7 | MISSING | Newly discovered sources cannot supply accepted verification citations. |
| FIND-TASK-005-8 | EVIDENCE_GAP | Exact retained-source rereading and unavailable-retention reporting lack proof. |

Duplicate schema proposals were consolidated. The PDF/TIFF disagreement was
resolved against the specific requirement and approved design: the general
unsupported-format clause does not waive named conversion behavior. GIF closure
permits correct rendering or an explicit unsupported refusal, never silently
incorrect pixels. Retention remains an evidence gap; production changes are
required there only if focused proof exposes missing behavior.

Execute the cohesive
[TASK-005-R1 remediation](TASK-005-R1-complete-artifact-inspection.md).
There is no prior remediation round or convergence history for this review.
Removing a named approved promise instead of implementing it requires an
explicit contract revision; this review does not choose that alternative.

## Verification limits

Reviewers inspected source, actual test assertions and recorded execution
evidence. The implementation records and caller report 56 Python journeys,
50 hosted library tests, 21 hosted Artifact integration tests, and passing
format/lint/type/dependency/tenant/codegen/docs checks. These are recorded results,
not fresh reviewer executions. No tests or benchmarks were rerun against the
checkout's unrelated dependency and spec modifications, and no runtime result
is claimed from that modified environment. No historical RED recreation is
required.

The range passed `git diff --check`. HEAD and relevant implementation, security
authority and TASK-005 immutability were checked during review and again before
delivery. Unrelated worktree edits were preserved. The candidate remains the
reviewed subject; missing retention proof is classified separately from the
source-backed implementation defects.
