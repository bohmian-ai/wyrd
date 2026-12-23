# Wyrd UI refresh closeout handoff

Status: current scope and approval reconciliation, 2026-11-30. This existing file
replaces its stale 2026-11-27 branch snapshot and open-question inventory.

Progress comes from [CLOSE-001 execution state](../closeout-001-state.md), not
the historical source-branch snapshot below. CLOSE-002's actual-consumer audit
and finalized decisions are kept in [its design folder](closeout-002/README.md).

## Authority

Read [current design notes](notes.md), [closeout scope/standards](closeout.md),
then the owning supplement and per-page SQL file. Earlier review drafts, old
packet read tables and branch code are evidence, not alternate design contracts.
Do not create another decision ledger or request approval of settled decisions.

## Approved task sequence

1. CLOSE-001: server/storage/contracts and selected PR/Oracle integration.
2. CLOSE-002: Observe/Verify pages.
3. CLOSE-003: Cards/Home/settings and integrated checks.

Experiment page work remains deferred. The closeout-001-sql folder organizes
approved per-page SQL; it does not change task ownership.

## Existing PR implementation — checked 2026-11-30

- Worktree: ../wyrd-ui-refresh-UIPERF-PR-REVIEWS.
- Branch: task/wyrd-ui-refresh/UIPERF-PR-REVIEWS, committed head b73be90b1.
- Core checked at b857207b5 does not contain that head or its PR table.
- The branch implements the protected PR table/writer, page work and Oracle
  fixes. Its committed schema still stores frozen_members as a nested list.
- CLOSE-001 selectively integrates the approved fixes and adapts that writer to
  the approved flat execution rows. Later page implementations belong to
  CLOSE-002. Existing code is the source to reuse, not a claim of final integration.
- Dirty acknowledged-handoff/FIND-8 files and migration remain excluded. Leave
  the source worktree intact; no branch deletion, blanket merge or commit is
  authorized by this design reconciliation.
- User clarification: all PR work was already approved. Remove stale proposed/
  approval-needed labels; do not ask for PR approval again.

[Disposition](closeout-001-disposition.md) owns the exact keep/adapt/defer/exclude
list. [Schema](closeout-001-schema.md) owns fields, linkage and layout. Neither
historical review PASS nor implementation existence proves integrated correctness.

## Pending execution evidence

Verify the integrated Oracle fixes and the three named native scenarios in the
disposition, flat PR recording/access and verifier independence. Implement and
verify policy/cache/accounting/storage behavior in its owners. Preserve existing
[RUM evidence](closeout-001-runtime-sql-proof.md) within its actual scope; it is
not published-file pruning or all-page proof. Do not add a proof framework,
benchmark or automatic review/remediation loop.
