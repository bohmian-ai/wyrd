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

## Grant one reader outputs alone

Sign in as a User administrator. The identities belong to one tenant, so
read its ID first: `Principals::me` returns it as `tenant_id`. Each
identity is then the version 5 UUID, in namespace
`6b1f0c52-8a7e-4d39-9e64-2f5dc0a87b13`, of the tenant ID, a slash and the
name below, all lowercase. For tenant
`018f0000-0000-7000-8000-000000000001`:

| Permission | Name | `table_uid` |
|---|---|---|
| Summary | `summary` | `a92049ef-cebb-522c-8614-db2aa96e9aea` |
| Input | `input` | `100a1749-2056-5985-a7f5-6602ec133e09` |
| Progress | `progress` | `afe4ae44-215f-5bf2-98e8-c33a76260deb` |
| Output | `output` | `4d6f7773-98b3-5202-992e-471609931c95` |

[`ExecutionGrant`](../../../../crates/vala/vala-sql/src/queries/olap_catalog.rs)
derives them, and its unit test pins these four.

Define a role that can only query. Bind it at the identity, then bind the
parent the reader may see:

```bash
wyrd principal access put-role --role execution_records --operation bifrost_query:read
wyrd principal access grant --principal <principal-id> --kind service \
  --grant 'execution_records:{"bifrost":{"table":{"catalog":"bifrost","schema":"verification","table_uid":"4d6f7773-98b3-5202-992e-471609931c95"}}}'
wyrd principal access grant --principal <principal-id> --kind service \
  --grant viewer:Service/support-reply
```

The reader now sees the winning outputs of `support-reply`:

```sql
SELECT execution_id, result_id, output FROM bifrost.verification.execution_history
```

With either binding alone, or once either is revoked, it sees none. For
another permission, bind the same role at that row's `table_uid`. Another
tenant's identity cannot be bound. The UID the catalog registers for a
stored table can be, and grants no rows.
