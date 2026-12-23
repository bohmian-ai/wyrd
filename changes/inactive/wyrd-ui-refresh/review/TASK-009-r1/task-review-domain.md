# TASK-009 domain review

Subject: cumulative base 0fcf7c6daae6c28d482b2894379af68d754213e8 to candidate e3fb240b8c18d4b3b57ec0656d9abf701f8060d0. HEAD remained the candidate after inspection. Approved spec revision 4, REQ-031. No integrated predecessor or prior review.

Scope: Forge partition selection and commit, tenant SQL policy persistence and discovery, maintenance membership, claim/fence loss, recovery and existing reclamation roots. This report supplies boundary evidence to the primary coverage matrix; it does not introduce requirements.

Authority read: root AGENTS.md; revised wyrd-task-review skill and TESTING.md, changes/implementation-execution.md and changes/spec-driven-development.md from the maintainer-specified wyrd-ui-refresh worktree; agent_docs/index.md, rust.md and maintainer-style.md; packet spec, TASK-009 and implementation-plan decisions/hard rules; architecture/bifrost-design.md Scheduling, admission, and fences, Convergence, retention, and cleanup, and snapshot preparation; architecture/wyrd-design.md Coordination clock; architecture/wyrd-security-posture.md expiration tenant-isolation rules. No nested AGENTS.md applies to the changed Vala source.

## Navigation and verified coverage

Policy durable flow: table_expiration_policies migration -> TenantConn table_expiration queries -> server policy handler -> operator-only expiration roster -> Forge::expire_partitions -> expire_table_partitions -> ForgeWorker::execute_accepted -> dispatch_partition_expiry -> commit_partition_expiry -> terminal success plus cut notification -> existing snapshot expiry and expired cleanup.

Table declarations live on DomainTable::EXPIRATION and BuiltinTableDefinition. table_expiration resolves built-ins from their declaration, datasets as tenant-owned without a default and other names as retained. Consumer-task-specific declarations are legitimately deferred to TASK-004/006/007/008. They are not silently claimed proven here.

Source and assertions support these bounded claims:

- Policy SQL uses the tenant capability, explicit data_tenant_id predicates, a tenant-qualified table foreign key, ENABLE/FORCE RLS, and an explicitly operator-owned cross-tenant roster. pg_table_expiration::pg_tests::policies_are_tenant_scoped_and_listed_for_forge asserts real SQL durability, isolation, raw cross-tenant RLS refusal, registration bounds and exact discovery rows. Administrative updated_at is SQL statement_timestamp().
- Each maintenance pass performs one discovery SELECT joining active registrations and policies, including declared defaults. Per candidate, the Forge planning path loads that tenant's Iceberg table, reads one manifest list and only data manifests whose lower time summary can contain an expired partition. Commit revalidation performs one tenant policy SELECT and a fresh table/manifest read. These are maintenance reads, not UI page-load queries. Cross-tenant enumeration is deliberately on OperatorPool; the tenant policy SELECT is explicitly tenant-pruned. No OLAP row aggregation or row scan is added.
- Selection uses each DataFile's own partition spec and complete typed partition tuple; unknown time identity retains the file. Whole-partition end bounds preserve straddling partitions. One overwrite deletes data files and adds no data or delete files. The maintainer-approved manifest source avoids losing rewrite outputs that have no file_list row.
- daily_expiry_removes_only_complete_partitions_before_the_cutoff asserts exact surviving day/spec sets, two retained specs, an identity dimension, metadata-only operation/counts and another tenant unchanged. hourly_expiry_keeps_the_straddling_hour covers hour plus identity dimensions and rows older than the cutoff inside an ineligible partition.
- expiry_revalidates_the_policy_before_its_commit drives production worker tasks with a deliberately overbroad recorded plan. No policy removes nothing; a current three-day horizon narrows it. It proves pre-dispatch policy revalidation, not policy changes during asynchronous commit preparation or fence loss.
- expiry_respects_custody_roots_then_hands_off_to_reclamation proves an active attempt prevents admission, unpromoted Scribe custody remains, removed data objects survive the six-hour snapshot root, and existing cleanup removes expired objects and terminal file_list rows after aging. It retains one leader throughout reclamation.
- expiry_discovers_quiet_tables_after_leader_turnover_and_late_promotion changes leader before live-file expiration, then proves durable discovery and late-promotion revisit. It does not change leader after removal while the reader window still protects the old objects.
- The real Forge journey tenant_horizon_expires_old_partitions_while_ingest_and_query_continue sets policy over HTTP, holds an admitted Scribe append while maintenance and public query finish, checks tenant-separated results, releases the append and verifies its rows, and verifies an audited unauthorized refusal. Source introduces no policy lookup into ingest, Scribe admission/group commit or query.

The task records passing execution of the focused SQL test, five Forge integration tests, manifest-pruning unit test and Forge journey. Assertions were inspected independently. No fresh execution is claimed here: Cargo execution is coordinated with the primary reviewer, which reported the supplied warm cache is read-only. Setup limits are not product findings. The new strategy has no executable fence-loss/uncertain-commit replay test; its recovery claim is currently source-only.

## Proposed blocking findings

### DOMAIN-1 — VIOLATION: partition expiry can submit a destructive commit after its fence was lost

Authority: REQ-031 requires existing Forge lease/fence/recovery rules throughout. architecture/bifrost-design.md Scheduling, admission, and fences requires authority loss to cancel and drain physical work; Convergence, retention, and cleanup requires every destructive effect to retain exclusive maintenance authority through its known outcome.

Locations: crates/vala/vala-bifrost-redux/src/forge/worker.rs:7846-7861; crates/vala/vala-bifrost-redux/src/forge/expiration.rs:156-204. Related authority producer: worker.rs:8289-8321 and forge/lease.rs:143-147.

Starting condition and trigger: a running partition-expiry task has passed its initial renewal and read the stored horizon. Its subsequent catalog or manifest IO stalls. Its claim heartbeat then fails or its claim lapses, cancelling authority_stop; the read later resumes, with no intervening catalog-head mutation. This is a normal storage/database-failure and takeover boundary, explicitly governed by the task.

Expected: the stale task must not initiate a new destructive Iceberg effect after losing authority. A successor must retain/revalidate current policy and exclusive ownership before deciding any effect.

Actual: dispatch_partition_expiry checks stop only once, renews once, and calls commit_partition_expiry without passing either lease or stop token. That method awaits policy, catalog and manifest IO, then unconditionally calls transaction.commit. Heartbeat cancellation is never observed on this path, nor is the fence renewed immediately before submission. The only later fence check is settlement, after the data was already removed. The pinned iceberg-catalog-sql e849bc4 update_table implementation at crates/catalog/sql/src/catalog.rs:1355-1436 validates metadata CAS only; it does not validate Forge claim ownership. A CAS can succeed when no other writer changed the head. The outer catalog timeout starts only at submission and does not bound preceding manifest IO by the lease.

Consequence: an expired or failed-owner task can remove live data after it no longer owns the table. For example, a policy may have been cleared while the old attempt was stalled; its already-read horizon still authorizes its later overwrite. Fenced terminal SQL refusal cannot undo that Iceberg mutation.

Smallest correction: carry existing ForgeLease and authority cancellation through the expiration preparation/commit boundary; observe authority loss after asynchronous preparation, renew/check the existing commit window immediately before starting the destructive effect, and preserve the existing uncertain-effect handling. Reuse the current claim/fence machinery rather than a new lock or scheduler. Add a focused real Forge integration test that stalls preparation, loses the fence, resumes and asserts no new overwrite, plus successor revalidation without deleting newly retained inputs. The existing five tests do not cover this condition.

### DOMAIN-2 — VIOLATION: destructive expiration cutoffs use host wall time

Authority: root AGENTS.md Time and architecture/wyrd-design.md:2731-2748 Coordination clock explicitly assign retention cutoffs to PostgreSQL statement_timestamp(), with durations bound to the owning SQL operation. REQ-031 must preserve this repository invariant.

Locations: crates/vala/vala-bifrost-redux/src/forge/expiration.rs:75,162,211-218; crates/vala/vala-bifrost-redux/src/forge/clock.rs:40-56; crates/vala/vala-sql/src/queries/forge_catalog_operator.rs:64-82 and queries/table_expiration.rs:151-166.

Starting condition and trigger: a tenant stores a one-day horizon; Forge runs on a replica whose host UTC clock is ahead of PostgreSQL across an hourly/day partition boundary. A complete partition is still within the database-owned retention horizon.

Expected: the retention cutoff is derived from database time, so different hosts enforce the same horizon and no host-clock skew expires currently retained data.

Actual: both planning and destructive revalidation derive now from core.clock.now(). ForgeClock::system delegates directly to Utc::now(); no SQL-owned instant/cutoff is returned by either the discovery query or stored_horizon. Taking min(planned,current) does not help when both are derived from the same skewed host clock. Existing tests use a manually controlled ForgeClock and therefore cannot prove the required database ownership.

Consequence: a fast host can remove a whole partition before the tenant's database-owned horizon has passed; a slow host delays expiration. Replica turnover can change retention decisions solely through host skew.

Specific-authority reconciliation: the Bifrost expiration section describes policy revalidation and minimum cutoffs but does not grant a host-clock exception. The new wyrd-spec ExpirationHorizon comment says Forge evaluates its own clock, which is implementation documentation and cannot override the Coordination clock contract. The correction need only cover the new partition-expiration cutoff path; this finding does not demand an unrelated redesign of all inherited Forge timing.

Smallest correction: return the SQL-owned evaluated cutoff or necessary database-owned decision from the existing policy/discovery owner, preserving calendar-month and day semantics and the minimum/default declaration rule. Revalidation must also use database time. Add focused real-Postgres/Forge proof that changing only the process clock cannot advance destructive eligibility. Do not introduce a new production clock abstraction, safety margin or permanent scanner.

### DOMAIN-3 — INCORRECT: quiet-table reclamation is lost when leadership changes after live-file removal

Authority: REQ-031 requires existing snapshot expiry and cleanup to reclaim removed objects when reader/custody roots permit, and existing recovery throughout. TASK-009 S02b and S03b require eventual reclamation and background revisit across leader turnover without fresh writes.

Locations: crates/vala/vala-bifrost-redux/src/forge/expiration.rs:126-137; forge/gc.rs:168-184; forge/leader.rs:515-543,652-658; forge/worker.rs:5478-5501.

Starting condition and trigger: an eligible quiet table has only old partitions. A leader removes every live file successfully; the reader retention window still protects the replaced snapshot and objects. The leader restarts before that window expires, with no new ingest. The policy remains durable and unchanged.

Expected: the successor rediscovers the table and, after the existing reader window expires, runs the existing snapshot-expiry/expired-cleanup path to reclaim its removed objects.

Actual: the successor starts with empty volatile maintenance sets. Durable policy discovery finds the table, but expired_files now returns an empty live data set. expire_table_partitions returns at lines 130-131 before schedule.refresh_membership at line 137. The later snapshot-expiry and cleanup pass obtains members only from those volatile sets, which remain empty on every subsequent pass. No PartitionsExpired terminal notice restores leader membership; it sends only the Oracle cut notification. With no live file left or later write, nothing rejoins the table. The same gap appears if the overwrite commits but its settlement/membership update is lost.

Consequence: expired snapshots and their data objects remain indefinitely after their reader window, despite durable policy discovery and healthy subsequent maintenance. Physical expiration fails to complete for an empty quiet table across a supported restart.

Smallest correction: reconnect discovered expiration tables that still require the existing snapshot/object maintenance to the existing schedule even when there are no newly eligible live files. Reuse maintenance membership and existing roots rather than introducing another scheduler. Add a focused Forge integration case that removes all live files, preserves a nonzero reader window, changes leader, ages the window and runs production maintenance; assert old snapshots/objects and matching terminal file_list rows are reclaimed, while protected objects remain. Existing turnover proof changes leader before removal and does not cover this gap.
