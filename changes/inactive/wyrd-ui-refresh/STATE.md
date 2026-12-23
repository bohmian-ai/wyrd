# wyrd-ui-refresh state

Current: 2026-12-01. [CLOSE-001](tasks/CLOSE-001-server-storage-foundations.md)
PASSED (maintainer, 2026-12-01; candidate `close001/r1` at e3563a285).
[CLOSE-002](tasks/CLOSE-002-observe-verify-reconciliation.md) is next; use the
closeout tasks rather than the historical implementation plan.

CLOSE-001–003 collectively reconcile the original TASK-001–TASK-010 and their
remediations: retain correct code, apply approved simplifications, remove obsolete
machinery, integrate outstanding selected work and verify the combined change.
CLOSE-001 owns its assigned foundations; it does not restart the original tasks.

## Repository and sequence

- Core: change/wyrd-ui-refresh, checked at b857207b5, with uncommitted design
  reconciliation. No commit, push, worktree deletion or branch merge performed.
- Exactly three sequential closeout tasks: CLOSE-001 foundations/PR/Oracle;
  CLOSE-002 Observe/Verify; CLOSE-003 Cards/Home/settings/integrated proof.
- PR-REVIEWS exists at b73be90b1 and is approved. Core integration and the approved
  flat-row adaptation remain implementation work. Dirty FIND-8 stays excluded.
  [Exact disposition](design/closeout-001-disposition.md).
- The earlier complexity audit is not still running. Old branch snapshots,
  proposed approval lists and task-split drafts do not define current decisions.

## Merged into the change branch

| Work | Merge | Last review |
|---|---|---|
| TASK-003 Saved analytics | merged | PASS |
| TASK-004 Usage | merged | PASS |
| TASK-005 Gateway | merged | PASS |
| TASK-006 Platform performance | merged | PASS |
| TASK-007 Query workbench | merged | PASS |
| TASK-008 RUM | `26db70f9b` | UIPERF r3 PASS |
| TASK-009 Expiration | merged | PASS |
| TASK-010 Gateway cache remediation | `7d156e9c4` | r3 PASS |
| verification-workflow-ui (PR review UI) | `5c678f69a` | finished on its own branch |
| UIPERF-UNOWNED (`cards.lookup`, `cards.related`, inbound pages) | `ae8887d72` | r5 PASS (`ca8ea8fcf`) |

Merged code is not exempt from the complexity audit. A PASS verdict there
checked budgets and proofs, not simplicity or mock alignment.

## Current handoff

All product/design approvals for CLOSE-001 are settled. The proposed task covers
the shared foundation and selected branch integration; no CLOSE-002/CLOSE-003
packet was created by this planning pass. Runtime SQL/EXPLAIN,
statement budgets, journeys and retained Oracle scenarios must be verified by
the task. Historical PASS records do not prove the new integrated candidate.
No new ledger or audit artifact is needed; the existing design notes link the
owning contracts and each page retains its own approved SQL file.
