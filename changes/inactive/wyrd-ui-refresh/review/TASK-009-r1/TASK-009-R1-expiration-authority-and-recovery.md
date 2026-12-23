---
id: TASK-009-R1
kind: remediation
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 4
requirements: [REQ-031]
parent_task: TASK-009
remediates: [FIND-TASK-009-1, FIND-TASK-009-2, FIND-TASK-009-3]
---

# Preserve expiration authority and finish reclamation after turnover

## Subject and outcome

Original task: `changes/active/wyrd-ui-refresh/tasks/TASK-009-expiration.md`.
Reviewed base: `0fcf7c6daae6c28d482b2894379af68d754213e8`.
Reviewed candidate: `e3fb240b8c18d4b3b57ec0656d9abf701f8060d0`.
Full diagnosed evidence and authority are in this directory's
`findings-validation.md`; the verdict is `verdict.md`.

A configured tenant horizon must remove data only under current Forge authority
and database-owned time. After removal, a successor must finish existing
snapshot/object cleanup once reader and custody roots permit, without new ingest.

## Diagnosed gaps and bounded correction

- FIND-TASK-009-1: expiration dispatch renews its fence before asynchronous
  preparation, but the commit owner receives no lease/cancellation authority and
  can submit an overwrite after heartbeat authority loss. Correct the boundary
  between ForgeWorker expiration dispatch and Forge::commit_partition_expiry.
  Reuse existing ForgeLease, authority cancellation, commit-window and uncertain
  effect handling through preparation and submission. Terminal settlement alone
  cannot protect an already-published effect.
- FIND-TASK-009-2: planning and destructive revalidation use ForgeClock::System,
  which is host Utc::now, despite PostgreSQL owning retention cutoffs. Correct the
  new expiration decisions through the existing policy/discovery SQL owner and
  its Forge consumers. Both decisions must use database time while preserving
  UTC day/calendar-month, declaration/default/minimum and earlier-cutoff rules.
  Do not redesign inherited Forge timing generally.
- FIND-TASK-009-3: after live-file removal and leader turnover, durable discovery
  finds the table but empty selection returns before maintenance membership is
  restored. Correct expiration discovery's handoff to the existing schedule so
  snapshot expiry/object cleanup can complete even with no new eligible file.
  Reuse existing membership and root-aware cleanup owners.

Affected consumers are Forge planning/worker publication, policy/discovery SQL,
successor maintenance scheduling and snapshot/expired-object cleanup. Preserve
tenant RLS and privileged roster scope, metadata-only whole-partition removal,
current policy revalidation, unpromoted custody, reader windows and existing
exclusive maintenance/reconciliation rules. HTTP, CLI and UI policy behavior
remains unchanged. Consumer-specific table bindings remain with their original
tasks. No new scheduler, lock, clock abstraction, row deletion mechanism, hot-path
lookup, benchmark, or broader product surface is required.

## Observable closure scenarios

1. REQ-031 / FIND-TASK-009-1: run a valid expiry attempt against real Iceberg/SQL,
   deterministically hold catalog/manifest preparation after admission, lose its
   maintenance authority and resume. Assert the stale attempt initiates no new
   overwrite. A successor must acquire authority and revalidate the current
   horizon; newly retained inputs stay live. Exercise the existing uncertain
   effect/reconciliation boundary when submission was already in flight, preserving
   its known/unknown outcome rather than declaring unsafe success or deletion.
2. REQ-031 / FIND-TASK-009-2: use real Postgres and a complete UTC partition near
   the retention boundary. Move only the process clock ahead across the boundary;
   planning and destructive revalidation must retain the partition according to
   database time. Confirm truly expired partitions remain eligible and existing
   calendar-month/default/minimum behavior is preserved. Process time must not
   authorize premature deletion, including across replica turnover.
3. REQ-031 / FIND-TASK-009-3: remove all eligible files from a quiet table while
   preserving a nonzero reader window, change leader before reclamation and run
   production maintenance without fresh writes. Protected snapshots/objects must
   remain before the window; once existing roots permit, subsequent maintenance
   must reclaim replaced snapshots, removed objects and matching terminal
   file-list rows. Retain unpromoted/protected and other-tenant objects. Also cover
   the same no-new-removal discovery path when newer live files remain, if it is
   behaviorally distinct after the correction.

Use focused tier-2 production Forge integration in the existing redux
`tests/integration/forge/partition_expiry.rs` owner, with real Postgres and
Iceberg storage. Add SQL seam proof in the existing vala-sql expiration test
owner if SQL time evaluation changes. Record actual new test names and exact
nextest selections after implementation; do not invent placeholder test names.
Retain and run the existing connected Forge HTTP/query journey as affected-path
proof. No new browser or CLI workflow is needed for these server-owner fixes.

## Focused verification and delivery

Use mise and serialize Cargo work. Postgres commands use
`scripts/postgres/with-test-postgres.sh`; CARGO_BUILD_JOBS=8 and the supplied warm
target apply where writable. Existing narrow runners include:

```sh
scripts/postgres/with-test-postgres.sh -- mise exec -- cargo nextest run --locked -p vala-bifrost-redux -P journey --run-ignored=all -E 'test(/partition_expiry::/)'
scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && mise exec -- cargo nextest run --locked -p wyrd-testing --test forge -P journey --run-ignored=all -E "test(/partition_expiry::/)"'
```

Run exact new regression selections and the affected SQL owner tests, then the
applicable format/lint and tenant/dependency/storage boundary checks. Run codegen
only if a generated contract changes; these corrections require no public
contract expansion. Inspect the hot paths to confirm no new waits, and run
`git diff --check`. Do not run full journey suites or gate for this bounded
remediation. Record real results and setup limitations under the closure entries;
historical RED or production churn is not required. Return the immutable
remediation candidate and evidence for maintainer-initiated review.
