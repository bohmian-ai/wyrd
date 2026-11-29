# One fence transaction per WAL group

Status: finalized design decision (maintainer, 2026-11-29); specified as approved spec
revision 6. Supplements
[notes.md](notes.md) and [write-path-redesign.md](write-path-redesign.md).

## Problem

The shared volume WAL already gives every tenant in a group one WAL write and
one fsync. The PostgreSQL batch fence that follows does not: it opens one
tenant-bound transaction per tenant in the group. A group carrying 30 tenants
therefore pays about 30 connection checkouts, 30 `BEGIN` plus tenant bindings,
30 inserts and 30 commits before any request in it can be acknowledged.

TASK-004 checkpoint 5 (record `20261129t170327902z-05e951243`, all cases VALID)
measured this: otlp-logs-tenants-c64 reached 0.51× the single-key rate, with a
fence p50 of 39.3 ms per group against 3.25 ms for one tenant, while insert
time stayed about 1.9 ms in both. Running the tenant fences concurrently
(dirty variant, `target/benchmarks/l1/bifrost-writes/20261129t182150596z`)
cut the fence p50 to 8.59 ms and raised the ratio to 0.67×. That is still well
short: each tenant still costs its own round trips and pool connection.

## Decision

Fence each WAL group with one PostgreSQL transaction that covers every tenant
in the group: one multi-row insert, at most one batched conflict read, and one
commit. Fence cost then depends on the group, not on how many tenants it
carries, which is the same shape the single-tenant case already has.

The transaction runs on the existing audited operator session
(`OperatorPool`), which `vala.scribe_batch_commits`' `operator_access` policy
already admits, so no migration is needed. Scribe already uses that session
for cross-tenant WAL-stream reads (`vala.scribe_wal_newest_fence`), the
file_list writer and receipt cleanup. Each fence row's tenant comes only from
its batch's authenticated tenant; statements name `data_tenant_id` explicitly
instead of relying on the policy.

Why the per-tenant rule does not buy isolation here: the WAL group already
writes every tenant into one shared record and sync. The fence rows are
server-written control rows for tenants Gate has already authenticated, and the
fence returns only per-batch accept/conflict outcomes, never another tenant's
rows. Tenant reads of fences stay RLS-bound through `TenantConn`.

## Alternatives rejected

- **Concurrent per-tenant fences.** Measured above: it helps, but each tenant
  still pays a pool connection and four round trips, so cost still grows with
  tenant count.
- **Receipts off the acknowledgement path, idempotency held in the WAL.**
  Removes the remaining per-group commit, but a retry that reaches another pod
  before the receipt is written would be stored twice. Closing that window
  needs owner-pod routing or row-level batch ids. Revisit only if the
  per-group commit is shown to limit throughput.
