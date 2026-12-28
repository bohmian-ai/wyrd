# Verification SQL grants

At activation, [Oracle](../../../../architecture/bifrost-design.md#L2648-L2684)
checks source authority and current `executions:read` on each trusted
parent before expressions, joins, counts or pages, locally and on peers.
An uncovered source refuses the query. An unprovable or unauthorized
parent contributes no rows. No caller can address raw storage.

| Execution SQL under `bifrost.verification` | Logical permission (`TableUid`) | Direct visibility | Queued visibility |
|---|---|---|---|
| `executions` | Summary | Published summary | Latest published lifecycle after activation |
| `execution_history` | Input | Delivered input | Exact input after published activation |
| `execution_history` | Progress | Delivered progress | Validated selected progress after terminal publication |
| `execution_history` | Output | Delivered outcome | Validated detail of a published winner |

Each permission has a stable tenant-scoped catalog identity independent
of physical storage. Oracle applies existing `bifrost_query:read` scopes
to those identities. Summary access alone permits no history. At least
one history permission is required to query history. The caller sees only
permitted kinds, even with `SELECT *` or `COUNT(*)`. A predicate grants
nothing. See [selection and access](notes.md#selection-and-access).
[Live capture authorization](notes.md#live-capture-authorization) binds
each physical source separately. A history-only read may use the lifecycle
to select authorized records without granting access to `executions`.
Output access requires no progress permission. A winning summary can
precede detail. Cancellation carries no verdict. Conflicting terminal
identities fail closed. Use dedicated reads for live progress.

Evidence and approvals each require their own table and parent grants.
Only `verifier:approve` authorizes a decision.
