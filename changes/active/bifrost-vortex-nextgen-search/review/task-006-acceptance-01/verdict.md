# TASK-006 acceptance review 01

**ACCEPTANCE_FIX_REQUIRED**. No implementation release for this submission.
[Independent validation](findings-validation.md) retained six evidence gaps
under settled requirements. Return cases 1, 2, 4, 5 and 6 to `$wyrd-plan`
for the bounded scenario corrections. Preserve case 3 and its shared lookup
controls. Resubmit cases 1–4 first. Review cases 5–6 with the actual posting
reader from cases 1–2 and the approved Task 005 histories.

## Subject and review boundaries

First acceptance review of [TASK-006](../../tasks/TASK-006-file-indexes.md#acceptance-in-order)
under [approved revision 4](../../spec.md), [file-local design](../../design/notes.md#file-local-indexes-e3-a3-and-t1),
[Bifrost write editions](../../../../../architecture/bifrost-design.md#vortex-write-editions)
and [executable acceptance](../../../../spec-driven-development.md#executable-acceptance).
Only repository reviewed was `/home/thorrester/orca/workspaces/wyrd/searc`.
WORKING_TREE at `a90a6e71888a05543da10dd83d91fe22a952835d`. SHA-256 identities follow.

```text
552b819cd75e242196173e981d9a4544ca41cef2fd3a24dcd149cbc838e37508  git diff --binary HEAD
6e33db5a2cb86cee186a5060d1ed6012ad46c8db52eb3cb02710c6642121b9c3  untracked manifest
7e07e27fdb198d02bc2ae7554429087ac4e2f78ebecb18b2d047a198b0b939f9  spec.md
4402149d7828fcbad1a300a635fea6f455287ffe83f7230b43d9040ae8aa6dd6  plan.md
9d4fd864c721326eab672979381b512d187095c5f7813f9aab4f56edf625ab8c  tasks/TASK-006-file-indexes.md
```

The untracked digest covers the output of `sha256sum` for repository-relative
nonignored untracked files sorted in C-locale byte order, excluding only
this review directory. The subject remained unchanged through close.

[Behavior discovery](task-review-behavior.md) covered all six cases,
repository rules, existing controls and consumer handoffs.
[Domain discovery](task-review-domain.md) covered encoded data integrity,
fallback and restricted visibility. A fresh [validator](findings-validation.md)
reconstructed the paths, assessed coverage and reconciled the proposals.
The proposed component uses supplied grants, batches and visibility.
There is no shared service lifecycle, cross-tier rollout, architectural
ownership change or distributed recovery work requiring separate invariant,
repository, maintainer or system review.

## Acceptance matrix

Results concern proposed proof. Paths start in
`crates/vala/vala-bifrost-redux/src/`. The [validation record](findings-validation.md)
contains the source evidence and corrections for each finding.

| Case and REQ | Decision and observable boundary | Proof |
|---|---|---|
| 1 · 002, 003, 009, 013, 016 | Bind final rows at vortex/text/mod.rs and compare reopened ranges with labeled E1 results. Covered phrase reads and exact fallback on incompatible coverage need distinguishing controls. | FAIL · FIND-006-1 |
| 2 · 005, 009, 012, 016 | Use supplied statistics and observe work and cleanup in vortex/text/work.rs. The existing in-memory corruption control in index.rs cannot prove detection of a bad position in readable bytes. | FAIL · FIND-006-2 |
| 3 · 016, 019, 022 | tables/traces/projection.rs and spans.rs supply binary owner keys. Full equality, two hours, suffix differences, positive lookup and decode controls, fallback and damage cover the outcome with case 4’s shared probes. | PASS |
| 4 · 012, 016, 019, 022 | Resolve visible repeated targets before owner expansion. The proposed rows do not distinguish file-local expansion or owners derived from hidden witnesses. | FAIL · FIND-006-3 |
| 5 · 005, 009, 016–018 | Trace reopened archive.rs endpoints to occurrences.rs before search.rs reduces winners in vortex/variant/history. Token counts and winners alone cannot prove compact storage or occurrence preservation. | FAIL · FIND-006-4 and shared restrictions in FIND-006-6 |
| 6 · 004, 009, 012, 016–018 | Apply supplied selections and restrictions to each occurrence on exact and indexed reads. Exercise every named sensitive field, recorded roles and both within-part operators. | FAIL · FIND-006-5 and FIND-006-6 |

## Verification and timing

**Behavioral evidence.** [Task 005](../../tasks/TASK-005-history-bytes.md)
records eight focused passes and 121 component passes at the pinned HEAD.
The maintainer confirmed implementation approval. The older plan status
predates that evidence. The recorded runs cover predecessor behavior only.
Cases 5–6 also require the real reader from cases 1–2 under the
[plan](../../plan.md#next-action). Recheck their handoff with that reader
before releasing them.

**TDD.** All six cases describe new byte paths or new joins over existing
components. TDD is `NOT_APPLICABLE`. No baseline test delta, selectors or
RED/GREEN results were submitted for Task 006. No runtime tests or benchmarks
ran. Implementation must record actual assertions, probes and results under
the [component lane](../../plan.md#component-lane).

**Prior review.** This is the initial Task 006 review before implementation.
No late acceptance or earlier remediation applies. Writer registration,
Oracle execution, managed policy, SDK delivery and timing remain outside scope.
