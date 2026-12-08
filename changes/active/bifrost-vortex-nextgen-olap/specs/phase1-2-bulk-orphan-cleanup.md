---
id: SPEC-phase1-2-bulk-orphan-cleanup
revision: 1
status: draft
parent: phase1-2-remediation.md revision 2; structural-plan.md Phase 2 recovery
---

# Iceberg-style bulk orphan cleanup

The maintainer selected Iceberg-style delayed orphan cleanup with a bounded
bulk-write lifetime and rejected upload-spanning PostgreSQL sessions. This
amendment specifies that selected pattern for the Phase 2 crash-recovery gate:
publish through a short catalog transaction, retain authoritative references,
and reclaim sufficiently old unreferenced output through existing maintenance.
There is no operation lock or database connection held while uploading.

The mechanism is selected; the policy values and exact authority changes below
form the concrete specification draft for approval with the
[complete remediation packet](../review/phase1-2-decision-complete-remediation/phase1-2-R2-complete-remediation.md).
The rejected session proposal and its readiness verdict are not operative.

## Reference baseline and repository fit

[Iceberg orphan cleanup](https://iceberg.apache.org/docs/latest/maintenance/#delete-orphan-files)
uses age plus metadata reachability and explicitly requires retention longer
than writes can remain in progress. Java's default is three days; its SQL
procedure normally enforces a 24-hour minimum. Wyrd's pinned iceberg-rust
`9850dfd7161fb7f654ad6ef02625142775ad5189` already exports
`RemoveOrphanFilesAction`, with a seven-day default. Those defaults are not
an active-writer safety proof or a requirement to choose one upstream value.

That pinned action recursively scans the table, materializes unbounded sets
and exposes no bounded candidate-prefix or extra-protected-root hooks. Do not
call it across Wyrd's entire table and filter its results afterwards. Reuse
the equivalent age/reachability algorithm through Wyrd's existing bounded
Forge listing, reference-protection, cursor, deletion-batch and retry owners.
The required extension is recognizing canonical bulk output as another owned
candidate class; it is not another GC service, scheduler or SQL operation table.

## Policy and writer behavior

**OC-1 — A fixed publication lifetime is shorter than every bulk grace.** A
bulk load has a maximum publication lifetime of **12 hours**, measured from
its PostgreSQL admission instant. Bulk orphan eligibility uses
`max(forge.orphan_gc_ttl, 24 hours)`. The existing default is 24 hours, leaving
a 12-hour margin. These are explicit Wyrd policy values, not claims about
upstream defaults or measured performance. No new public tuning option is
needed. Lowering a process's existing orphan TTL cannot reduce the bulk floor;
raising it delays cleanup. Different new-policy replicas therefore cannot
make active writers eligible by configuring a shorter local grace.

**OC-2 — Admit once; never renew an attempt's publication deadline.** Reuse
the existing short PostgreSQL admission-clock read to derive admission time
and the 12-hour deadline in SQL from a bound duration. Thread the resulting
typed deadline through IPC ingress, sorting, upload, retries and final commit.
Use cancellation-aware runtime timers for early termination, preserving the
existing 60-second idle-read and per-commit timeout as separate bounds. The
hard lifetime includes the whole admitted load, not just inactivity. Internal
retries cannot reset it. A fresh client retry uploads fresh uncommitted output;
it cannot attach an old expired attempt's objects to a renewed deadline.

Expiry stops admission/descendants, settles workers and uses existing
`BulkLoadTimeout` routing, with no partial publication. Failure cleanup remains
best effort for confirmed-uncommitted keys. Late PUT completion can leave an
orphan for the ordinary maintenance pass; expiry never authorizes deleting
potentially committed data. A replay proven already committed still returns
its existing receipt, including after the original deadline. Unknown commit
outcomes remain reconciled from authoritative lineage rather than guessed
expired or absent.

**OC-3 — Check expiry at the actual short publication boundary.** Bulk's
ordinary catalog transaction must serialize with the collector using the
existing table-maintenance authority, and acquire all contended maintenance
and catalog-reference row locks before checking time. Lock the maintenance
authority row with `FOR SHARE`, which conflicts with maintenance's existing
exclusive `FOR NO KEY UPDATE` lock. Acquire the catalog-reference row lock
second. Hold both through final CAS and transaction settlement.

After those locks are held, evaluate PostgreSQL `statement_timestamp()` against
the admitted deadline in a **new SQL statement**, together with the existing
definition/version/reference-CAS predicates. A timestamp captured before a
lock wait cannot authorize a later expired commit. A load that expires while
waiting is rejected. If a valid final transaction is already protected,
cleanup waits for its settlement and refreshes references afterwards. Preserve
existing definite-conflict and indeterminate-commit handling. Any retry on a
new ordinary connection uses the same original deadline; no physical-session
continuity requirement is added.

The existing SQL publication function only checks maintenance authority; it
does not currently acquire this serialization. The implementation therefore
includes a **new forward Vala SQL migration and its Rust bindings** to add
the ordered lock acquisition/expiry predicate at the existing publication
owner (`olap_catalog::publish_snapshot` /
`vala.bifrost_publish_table_snapshot`). Do not edit the applied migration or
duplicate the catalog transaction. Bulk must not omit its deadline; non-bulk
publication retains its existing behavior. No new table, per-frame SQL,
upload-held transaction or query-path statement is authorized.

## Maintenance and crash recovery

**OC-4 — Extend the existing bounded maintenance owner, with exact identities.**
Keep `ForgeOutputIdentity`'s grammar unchanged. Add an explicit bulk identity
parser using the existing BulkIngest output formatter's tenant/table root,
table version, operation and file identity. Recognize only canonical bulk
data outputs. Unknown/malformed paths and unknown modification times are
protected. Add that owned prefix/class to existing orphan-maintenance planning
and cursors; do not sweep arbitrary table-root files or create a per-API-pod
recovery worker. Existing metadata cleanup retains its own owner; its bytes
remain included in measured storage.

Use existing bounded pages, candidate batches, memory accounting, retries,
leases, tenant confinement and supervisor lifecycle. A task's age cutoff is
fixed for its candidate batch using PostgreSQL time and the bulk grace.
Use the storage backend's modification timestamp for this test. The age
policy assumes that the backend timestamp and PostgreSQL time cannot make
an object appear older by 12 hours or more over an admitted attempt. This
includes clock steps and failover. Document that prerequisite in the rollout
instructions and suspend bulk deletion during known loss of clock integrity
until the affected writers have settled and the grace period has elapsed
under reliable clocks. An object with an unknown timestamp stays protected.
Obtain existing exclusive table-maintenance authority
**before** refreshing all current/retained snapshot, metadata/definition and
durable active-output protection roots. Delete only exact bulk objects older
than the cutoff and absent from every protected root. A current-snapshot or
operation-summary miss is insufficient. Incomplete references, uncertain
authority, changed object identity or I/O errors cause preservation/retry.

This lock/read ordering is required for bulk cleanup; current Forge code's
pre-lock protection read cannot be assumed sufficient. The same short
maintenance boundary excludes OC-3 publication while deletion checks execute.
Bound its work and release between batches; no upload lifetime is locked.

**OC-5 — Crash residue is invisible first and reclaimed after grace.** Process
death loses request-local key lists but leaves canonical objects discoverable.
Before grace, preserve them. After grace and refreshed protection checks,
normal maintenance reclaims unreferenced objects. A paused expired writer
cannot later publish them because OC-3 rejects its original deadline. A late
PUT is young again and is found by a later pass; failed/uncertain deletes are
idempotently revisited. Temporary empty listings do not permanently mark a
prefix clean. No immediate post-restart reclamation is promised.

Committed and retained historical files remain protected even when the
original bulk-operation summary has expired. Dependency outages delay cleanup
without stopping unrelated queries. Existing Forge ownership/recovery and
maintenance deployment supply the cleanup duty; no long-lived per-load SQL
session or new coordination service is introduced.

**OC-6 — Enable cleanup only after the writer bound applies.** Existing
pre-policy binaries can stream indefinitely and have no final expiry check.
Stop admission on the old writers and drain or abort their in-flight loads.
Keep bulk orphan planning and execution inactive until those writers have
settled and the workers consuming the tasks have been upgraded. Apply the same
ordering in reverse for rollback, stopping and settling bulk orphan tasks
before restoring an unbounded writer. For this fresh-storage experiment, qualification
starts with the revised writer/collector pair and no old in-flight loads.
For deployment, the owning rollout instructions must keep bulk deletion
inactive until the old writer cohort is drained; no new distributed runtime
version-negotiation or lease service is required.

## Authority changes and scope

On approval, amend Bifrost Design's BulkIngest durability/cleanup paragraphs to
state OC-1–OC-6, the 12-hour admitted lifetime and short final database fence.
Amend orphan-maintenance ownership to admit the explicit canonical bulk
candidate class and its grace/protection rules, preserving the Forge identity
grammar and existing resource/tenant boundaries. Record the finite rollout
precondition in the owning deployment instructions. This is an explicit
extension of the former Forge-only orphan-candidate scope, not an unannounced
generic table-prefix deletion permission.

All changes remain owned by existing BulkIngest, Vala SQL/catalog publication,
Forge maintenance and operations components. The forward publication-function
migration is required and specified; no new operation registry, public source
mode, database connection pin, clock lease or external maintenance framework
belongs in this amendment. All original Phase 1–2 and final targets remain.

## Falsifiable closure

- Kill a real load process after uploads and before commit. It publishes no
  partial rows, retains young output, and standard maintenance reclaims it
  only after the real grace/protection conditions are represented by the
  fixture. Use controlled fixture timestamps; never sleep for a day or lower
  the production safety floor just to make a test pass.
- Keep an unexpired writer active during cleanup: its files cannot be old
  enough under the supported policy. Resume a paused expired writer after its
  old unreferenced files are reclaimed: the final SQL check rejects its old
  deadline and no snapshot can reference missing output.
- Hold the relevant row/maintenance locks across the deadline, then release
  them: publication must fail using fresh post-wait time. A valid publication
  settled before collection is retained by the refreshed protection set.
- Verify the original deadline survives definite-CAS retries, reconnects and
  client replay rules. Preserve landed-unacknowledged/indeterminate commits,
  historical roots, late PUTs, unknown timestamps and uncertain deletes.
- Verify malformed/cross-tenant prefixes are never candidates; bounded listing
  and delete work survives restart/dependency failure; old writers must be
  drained before bulk task activation.
- Exercise the age cutoff with a conservatively backdated object inside the
  supported clock margin and an unexpired writer. Its file must survive.
  Verify the documented pause and resume sequence for bulk deletion after a
  known clock integrity incident.
- The existing fresh-load ≤75 s, ≤7.0 GiB total storage, zero dead data-object
  bytes on successful load, all-query verification and full-SDK latency gates
  still apply. Delayed crash cleanup does not excuse garbage from a successful
  normal load. No new benchmark family is introduced.
