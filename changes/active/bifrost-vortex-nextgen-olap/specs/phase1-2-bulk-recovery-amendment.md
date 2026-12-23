---
id: SPEC-phase1-2-bulk-recovery
revision: 1
status: rejected
parent: phase1-2-remediation.md revision 2; structural-plan.md Phase 2 recovery
---

# Rejected: upload-spanning PostgreSQL operation sessions

> Rejected by the maintainer. This document is historical and must not be
> implemented. Use [Iceberg-style bulk orphan cleanup](phase1-2-bulk-orphan-cleanup.md).

The structural Phase 2 gate requires crash-before-commit orphan recovery.
Current request cleanup keeps uploaded keys only in memory. A process crash
loses that list, and Forge's orphan GC intentionally recognizes only
`ForgeOutputIdentity`. This amendment supplies the missing BulkIngest-owned
recovery authority. It retains the no-new-PostgreSQL-table decision and all
existing durability, idempotency and performance targets.

This is a concrete contract proposal for approval with the
[complete remediation packet](../review/phase1-2-decision-complete-remediation/phase1-2-R2-complete-remediation.md).
It is not an already approved change to the owning architecture.

## Selected mechanism and cost

Use a narrowly typed Vala SQL operation session, held by `BulkIngest`, with a
PostgreSQL session-level advisory lock for the exact data tenant, immutable
table identity and `bulk_op_id`. Object paths already retain the table version
and operation identity. Lock identity spans all versions of that same table
operation; a table-version change must not create independent ownership for
the same idempotency key. A deterministic domain-separated lock-key derivation
is shared by request and recovery owners. A hash collision may serialize work
but never establishes tenant authority or permission to delete an object.

There is one dedicated physical SQL session per active bulk operation, bounded
by existing bulk concurrency, and at most one additional active recovery
session per hosting process. Open lazily and close after work; empty owners
retain no connection. These are ordinary tenant-constrained sessions, not
migration/superuser capabilities. Do not hold the shared runtime query pool's
connections across uploads or create an unbounded connection pool. Existing
bulk concurrency refusal remains `CapacityExceeded`. Bound the complete new
session-connect/operation-lock acquisition by one `BulkIngestConfig.commit_timeout`
duration from its start (currently 30 seconds by default), with cancellation;
expiry returns existing `BulkIngestError::Timeout`/`BulkLoadTimeout`, and
shutdown/cancellation retains existing `ShuttingDown`/disconnect routing.
Update the timeout variant's now stream-only documentation/detail as touched
code; introduce no new public error code. There is no current whole-request
bulk deadline: preserve existing idle-read and commit bounds rather than
inventing one or applying this acquisition timeout to the upload lifetime.
The added
connection/lock acquisition and short final transaction count in measured
load time. There is no new per-frame SQL call or query-path statement.

## Required behavior

**BR-1 — Serialize publication authority before upload.** After existing
authentication, permission and table binding, acquire the operation lock before
any new object upload. Same-key requests serialize and recheck committed
lineage under that authority; different operation keys retain existing
concurrency. Preserve existing replay/table-version validation and receipt
semantics. Waiting uses the single acquisition bound above and cancellation. A durable
already-committed replay does not require another upload.

**BR-2 — Fence final commit with the same physical backend.** The final
PostgreSQL catalog-reference CAS and existing table-maintenance/version fence
run on the exact backend that holds the operation lock. Metadata/object-store
preparation may precede that short transaction as today. A capability may not
silently reacquire a connection or commit via the general pool. If the backend
is lost, its old attempt cannot publish on a replacement backend. Observed
loss cancels/settles workers; unresolved effects are reconciled before cleanup
or another attempt, using new operation ownership and authoritative lineage.

**BR-3 — Settle uploads before releasing request ownership.** A healthy owner
keeps its operation lock until all upload/merge workers have settled and its
known-failure cleanup or commit reconciliation has completed. Indeterminate
completion preserves potentially referenced objects. Closing a failed physical
session releases its advisory ownership through PostgreSQL; never put a
possibly locked backend into the general pool. The lock is not a clock lease:
recovery never force-steals ownership based on file age or an assumed timeout.

**BR-4 — Recover through a bounded BulkIngest worker.** BulkIngest owns one
supervised, bounded/cancellation-aware recovery loop on processes hosting that
capability. It walks canonical bulk output paths within authorized registered
table storage roots, with bounded paginated listings, memory and delete
concurrency; bound each candidate's connect/ownership/inspection/deletion pass
by `commit_timeout` with shutdown cancellation, preserving unknown I/O outcomes
for a later pass. It resumes scans after restart without needing a new durable cursor
table. It derives operation identity from validated paths under the table's
actual root, not caller-provided tenant names. A malformed/unrecognized path
is not deletion authority. Dropped-table storage retains its existing separate
lifecycle owner.

For a candidate operation, recovery tries the same operation lock without
waiting behind active loads. If acquired, it obtains existing exclusive
table-maintenance authority in that order, reloads authoritative catalog state
and all retained/protected snapshot references, then deletes only exact bulk
data objects proven unreferenced. Retain objects referenced by any protected
root, even if the original operation summary has expired. A missing operation
summary or a current-snapshot miss alone is insufficient. Incomplete reference
enumeration or unresolved commit authority causes retry without deletion.
Table-maintenance authority is held only for its bounded inspection/deletion
critical section, never for the upload lifetime. No code acquires these locks
in reverse order.

**BR-5 — Tolerate crashes, late PUTs and dependency failures.** When a process
dies, recovery proceeds once PostgreSQL establishes that its backend no longer
owns the operation. A disconnected but still-live backend remains protected;
do not claim a fixed recovery time while PostgreSQL cannot resolve ownership.
An old writer whose session was lost may have late I/O completion, but cannot
commit it under BR-2. Repeated bounded scans reclaim such late objects; no
transient empty listing permanently marks a prefix clean. Failed/uncertain
deletes are retried idempotently. Keep live/new attempts and committed files
safe throughout. Database/storage unavailability delays this operation's
recovery; it does not stop the shared server or unrelated query capabilities.
Startup/shutdown use the existing one server supervisor, not a new service.

## Exact architecture amendment to apply on approval

In Bifrost Design's BulkIngest durability paragraph, retain the current
idempotency/atomic-append and zero-new-table requirements, and replace the
incomplete request-only cleanup statement with BR-1 through BR-5's operation
ownership, same-backend final CAS, request settlement and BulkIngest recovery
contract. State explicitly that Forge `orphan_gc` remains restricted to
`ForgeOutputIdentity`; BulkIngest recovery owns canonical `/data/bulk/` output
and uses existing reference protection/table-maintenance authority without
broadening Forge's grammar. Name the bounded dedicated-session cost and the
new bulk-admission/recovery waits here; no additional query wait is authorized.

The narrow SQL capability belongs in Vala's durable SQL owner, exported through
its tier boundary, and is consumed by BulkIngest/catalog publication. Reuse
existing catalog CAS transaction logic on the supplied protected session;
do not duplicate catalog orchestration or reuse privileged `MigrationLease`
or unrelated Forge/verification rows as operation state. No DDL, new row
registry, clock-expiry protocol, public API or persisted file-edition change
is required. Exact private helper signatures remain implementation-owned.

## Acceptance

The packet's S9 must kill a real process after objects exist and before final
CAS, restart through normal startup, and observe no partial published rows and
eventual reclamation of confirmed-unreferenced bulk objects. Also exercise:
an active same-key owner which recovery skips; different-key concurrency;
backend loss before final CAS which prevents publication through another
connection; landed-unacknowledged/indeterminate commit preserving referenced
objects; late PUT and interrupted deletion recovered by later scans; retained
historical references; storage/database interruption with unrelated queries
remaining available. Existing table-version/maintenance fences and tenant
isolation remain required. No process test may substitute disconnect-only
cleanup for the crash boundary.

Functional proof uses the existing managed PostgreSQL and process harness.
The existing fresh-load benchmark includes operation-session cost and still
must meet ≤75 s load, ≤7.0 GiB total storage and zero dead data-object bytes
on successful completion. No new benchmark family or threshold is introduced.
