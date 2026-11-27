# Shared progressive tool discovery

Status: finalized — maintainer agreed the shared public/hosted direction and
requested task revision. Specification approval and implementation are separate.

## Problem and desired outcome

Keep whole-catalog authoring without growing every initial model request as
internal and external catalogs expand. Use shared discovery/schema/validation
mechanics with boundary-specific catalogs and existing dispatch owners.

## Agreed flow and rationale

Public MCP keeps its seven direct tools plus operation search/describe/read and
scoped write. Hosted Wyrd sessions expose search_tools/describe_tool/tool over
selected built-ins and registered external tools. Inspect one exact schema and
invoke the original handler under its accepted context. Preserve exact
permissions, IDs, call IDs, recording, budgets, cancellation, media and citations.
Discovery adds turns; nested arguments need selected-schema validation. No native
provider loading API, dynamic schema injection or new execution runtime.

The [hosted design](../../verification-agent-evidence-context/design/hosted-tool-discovery.md)
is the finalized current hosted contract/flow and research. The
[original public design](task-009-mcp-discovery.md) and
[research](task-009-mcp-research.md) preserve source rationale. Those imported
public supplements are historical input (their source-task ordering is superseded
by the current handoff below): feedback examples are superseded by
source revision 13's HTTP-only decision and the transferred spec/task. Their
historical catalog count is not a cap on the integrated inventory.

## Integration and handoff

The maintainer explicitly directed two corrections: remove source UI TASK-008
completion/merge as a discovery prerequisite, and reconcile Experiment REQ-010
to the existing accepted-run authority. Approved discovery revision 2 and
Experiment revision 16 record those corrections. TASK-009 can start here using
this worktree's actual catalog and completed tool/recording/reader capabilities.
Do not require source-only operations or the source task's deferred live proof.

After discovery, converge the branches before Experiment TASK-006 and reconcile
additional operations then. The source TASK-009 remains superseded by the
approved transfer. Private Rust layout and focused verification scheduling remain
implementation-owned. No new material interface decision or authorization-policy
change is introduced, and this update performs no production change or merge.
