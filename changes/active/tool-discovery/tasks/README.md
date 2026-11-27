# Tool-discovery task packet

Contract: [SPEC-tool-discovery revision 2](../spec.md), approved by the
maintainer's instruction to apply the scheduling and authority corrections.
[Finalized design](../design/notes.md).

| Task | Outcome | Inputs | Output |
|---|---|---|---|
| [TASK-009](TASK-009-compact-mcp-discovery.md) | Shared progressive discovery for public MCP and Wyrd-bound Agents | This worktree's existing catalog, completed selected-tool/recording/Artifact-reader capabilities, approved contracts | Compact public catalog and three hosted controls using existing exact dispatch |

TASK-009 is ready to start in this worktree. It does not require completion of
verification-workflow-ui TASK-008, its live GitHub proof, or a source-worktree
merge. Those were erroneous prerequisites and are removed. The original source
TASK-009 remains superseded by the approved scope transfer; do not implement two
copies. Finding feedback stays HTTP-only, not a required MCP operation.

Implement TASK-009 here, then converge the branches before Experiment TASK-006.
At integration, reconcile any additional operations with the shared discovery
path and exercise affected behavior. The source task's deferred live proof stays
its own obligation and is not made a discovery prerequisite. No merge or commit
is performed by this packet update.

Experiment revision 16 reconciles REQ-010 to the existing accepted-run authority:
checks retain the accepted authority to its deadline; grant revocation takes
effect at the next accepted run. Current external source revocation remains an
independent check. That wording conflict is resolved, not an implementation gate.

Experiment TASK-007 consumes compact hosted tools and supplies complete context
accounting/compaction proof; TASK-008 supplies the native/MLflow review smoke.
Neither is a prerequisite for TASK-009's existing continuation seam tests. Keep
one task acceptance list, focused affected verification and existing owner proof;
no per-scenario RED/GREEN mandate or duplicate surface-parity work.

The prior independent comprehension evidence remains applicable to unchanged
behavior; the corrected scheduling/authority handoff is checked separately.
Local links and requirement/revision references are verified. No production
verification result is claimed by these planning documents.
