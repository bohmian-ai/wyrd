# TASK-009 findings validation

Subject: cumulative base `0fcf7c6daae6c28d482b2894379af68d754213e8` to immutable candidate `e3fb240b8c18d4b3b57ec0656d9abf701f8060d0`; approved spec revision 4; original task `changes/active/wyrd-ui-refresh/tasks/TASK-009-expiration.md`. First review, no prior findings or integrated predecessors.

Reviewed all three discovery reports: `task-review-behavior.md`, `task-review-domain.md`, and `task-review-ui.md`. Independently traced the proposed defects through callers, heartbeat/cancellation and settlement, existing maintenance membership, policy SQL, and the pinned Iceberg SQL catalog implementation. The specialist split covers the material boundaries: primary public contracts/HTTP/authorization/audit/CLI and remaining repository rules; domain persistent policy, tenant isolation, Forge lifecycle/concurrency/recovery; UI visible behavior, mock ruling, BFF and query audit. Separate invariant/system reviewers would duplicate the domain scope; no uncovered material boundary requires them.

Authority: root AGENTS.md; designated revised task-review skill, TESTING.md and workflow documents from the maintainer worktree; approved spec and task; implementation-plan.md decisions and hard rules; architecture/bifrost-design.md Forge fencing and Convergence, retention, and cleanup; architecture/wyrd-design.md Coordination clock; security posture; maintainer-style guide and UI skill. The final reconciled coverage matrix belongs in `verdict.md`.

## Retained findings

### FIND-TASK-009-1 — VIOLATION — expiration can submit after losing its task fence

Discovery proposal DOMAIN-1: CONFIRMED, with the material scenario kept independent of a concurrent policy change.

Requirement: REQ-031 preserves Forge lease/fence/recovery rules throughout. The Bifrost authority requires authority loss to cancel physical work and every destructive effect to hold exclusive maintenance authority through its known outcome.

Location: `crates/vala/vala-bifrost-redux/src/forge/worker.rs:7839` and `crates/vala/vala-bifrost-redux/src/forge/expiration.rs:156`. Relevant shared owners: `worker.rs:8289` heartbeat, `worker.rs:5122` settlement, and `forge/lease.rs:143` fence renewal.

Starting state and trigger: a valid partition-expiry attempt passes its initial fence renewal, then stalls in catalog or manifest preparation. Its heartbeat loses the claim or fails, cancelling its operation/authority tokens. Preparation later resumes while the Iceberg head is unchanged.

Expected: an attempt that lost authority must stop before initiating a new destructive overwrite. Actual: dispatch checks cancellation only at entry and renews before all preparation. It passes neither lease nor stop token into `commit_partition_expiry`, which awaits the policy, table and manifests and then submits the overwrite without another authority check or commit-window proof. The caller awaits dispatch directly; there is no outer cancellation selection. Settlement joins the heartbeat only after the effect and cannot undo the overwrite.

Independent dependency check: the pinned `iceberg-catalog-sql` revision `e849bc4fa46430e6278a4c201106cdd68dc5b244`, `crates/catalog/sql/src/catalog.rs:1355`, validates Iceberg requirements and metadata-location CAS. It does not validate a Forge task claim. An unchanged table head therefore permits the stale attempt's destructive publication. The catalog timeout starts at submission and does not bound prior preparation by the lease.

Consequence: a worker can remove live data after relinquishing exclusive task authority, violating a mandatory destructive-effect boundary. This is an implementation defect, not merely missing test evidence. Existing integration proof checks refusal while another task already owns the table, not authority loss after admission.

Smallest correction: preserve the existing lease and cancellation authority through expiration preparation; check authority after asynchronous preparation and immediately before submission, with the existing commit-window and uncertain-effect rules. Reuse Forge's current fencing mechanism. Focused real Forge integration proof must hold preparation, lose authority, resume it, and assert no new overwrite from the stale attempt; successor execution must revalidate policy and retain newly protected inputs. No new scheduler or lock owner is required.

### FIND-TASK-009-2 — VIOLATION — partition-expiration eligibility uses host time

Discovery proposal DOMAIN-2: CONFIRMED.

Requirement: root AGENTS.md Time and `architecture/wyrd-design.md:2731` Coordination clock assign retention cutoffs to PostgreSQL `statement_timestamp()` in the owning SQL statement. REQ-031 does not waive that invariant.

Location: `crates/vala/vala-bifrost-redux/src/forge/expiration.rs:70`, `:162`, and `:211`; existing clock implementation `forge/clock.rs:54`; new SQL owners `crates/vala/vala-sql/src/queries/forge_catalog_operator.rs:60` and `queries/table_expiration.rs:151`.

Starting state and trigger: a one-day tenant horizon is active and Forge's host clock runs ahead of database time across a UTC partition boundary. A complete partition is still retained under the database-owned horizon.

Expected: database time determines the destructive cutoff consistently across replicas. Actual: planning and pre-commit revalidation call `core.clock.now()`. Independent inspection of `ForgeClock` confirms production `System` delegates directly to `Utc::now()`; it is not the PostgreSQL-anchored ingest clock. Neither discovery nor stored-horizon SQL returns a database instant or cutoff. Taking the earlier of two cutoffs derived from the same fast host still expires the partition early.

Consequence: host-clock skew can remove a whole partition before the database-owned retention horizon passes, and replica turnover can change eligibility without a policy change. Existing manual-clock tests establish horizon arithmetic but cannot prove the required database ownership.

Authority reconciliation: the narrower Bifrost expiration section specifies policy revalidation but grants no host-clock exception. Reusing an inherited Forge clock and implementation comments cannot override the explicit coordination-time rule. The correction is confined to the newly added partition-expiration decisions; no general Forge clock rewrite is required.

Smallest correction: derive planning and destructive-revalidation cutoffs from the existing policy/discovery SQL owner using database time, retaining UTC day/calendar-month arithmetic and declaration/default/minimum semantics. Add real Postgres/Forge proof that moving only the process clock across a partition boundary does not advance destructive eligibility. Reuse the SQL owner; do not add a clock abstraction, safety margin or source scanner.

### FIND-TASK-009-3 — INCORRECT — successor loses cleanup membership after removal

Discovery proposal DOMAIN-3: CONFIRMED.

Requirement: REQ-031 requires existing snapshot expiry and cleanup to reclaim removed objects when reader/custody roots permit and preserves recovery. S02b and S03b exercise reclamation and background progress through leader turnover without fresh writes.

Location: `crates/vala/vala-bifrost-redux/src/forge/expiration.rs:126`; consumers `forge/gc.rs:175` and `forge/leader.rs:652`; successor initialization `forge/leadership.rs:330`.

Starting state and trigger: a quiet table's old partitions have been removed from the live snapshot, while the nonzero reader window still protects the replaced snapshot and data objects. Leadership changes before reclamation, without a new write or policy change.

Expected: subsequent healthy maintenance rediscovers the table and eventually reclaims its removed snapshots and objects once roots permit. Actual: each successor starts with empty volatile maintenance sets. Durable policy discovery finds this table, but `expired_files` finds no newly expired live files, so `expire_table_partitions` returns before `refresh_membership`. `run_maintenance` obtains snapshot-expiry and cleanup work only from those sets. The partition-expiry terminal transition sends a cut notification rather than restoring membership. No production roster hydration supplies the missing entry; `list_active_tables_for_operator` has no production caller.

Consequence: removed snapshots and physical objects remain indefinitely after their reader window unless a later event happens to re-register maintenance membership. Physical expiration therefore fails to complete across a supported quiet-table restart. It is not limited to an entirely empty table: the same early return occurs when all surviving files are too new.

Independent proof check: `expiry_respects_custody_roots_then_hands_off_to_reclamation` retains the same leader; `expiry_discovers_quiet_tables_after_leader_turnover_and_late_promotion` changes leader before live-file removal. Neither exercises the failing ordering. The supplied passing results do not contradict the source-proven gap.

Smallest correction: restore existing maintenance membership for durably discovered expiration tables even when this pass removes no additional live file, so the existing snapshot-expiry/object-cleanup owners can finish their work. A focused Forge integration test must remove all eligible live files, preserve the reader window, change leader, advance past the existing window without fresh writes, and assert eventual snapshot/object and terminal file-list reclamation while protected roots remain. Reuse the current schedule; no second scheduler or new retention semantics is needed.

## Coverage reconciliation and rejected blockers

Public proof was inspected independently: HTTP restart compares the complete stored policy and unchanged published files; refusal tests assert exact statuses/codes, unchanged policy and tenant-local audit decisions; the production Forge journey holds an admitted append through maintenance and query, checks the other tenant, then releases the append and reads its rows. The browser uses a forwarding recording hop, actual BFF/server and durable policy readback; CLI calls the shipped server surface. Composing these real producers and the same durable consumer owner is sufficient. A single combined browser/CLI/Forge fixture is not a missing product requirement.

Consumer table declarations/configuration remain explicitly owned by TASK-004/006/007/008, with no predecessors integrated here. Missing consumer-specific wiring in this generic-owner task is not retained as a defect. Generic default/minimum/deployment semantics have declaration-owner proof; their real consumer journeys remain those tasks' responsibility.

The mock contains no expiration page, and the maintainer explicitly substitutes the Secrets list pattern with inline set/clear. The UI report's supplied screenshot inspection and source comparison find no unruled expiration-specific omission. The absent Secrets Active/Revoked strip is not an expiration policy promise.

The independent UI query audit agrees with the source: one tenant-pruned inventory SELECT per list load; accepted set/clear plus reload use registration SELECT, mutation and list SELECT, three policy data statements. Transaction tenant binding/control and shared auth are separate fixed costs. There is no OLAP event query, range aggregate, N+1, duplicate parallelizable policy read, or applicable event-time pruning predicate. The production browser regression asserts exactly one Bifrost inventory request and no query request for navigation and direct load. Interaction counts are source-audited; the hard rule requires a query-count regression test, which exists. No query-count finding is retained.

Historical per-scenario RED order is not an acceptance gate. Existing recorded setup failures are not behavioral RED, but do not invalidate current production assertions or create a finding under the revised workflow. Audit delivery remains the unchanged nonblocking outbox owner; no new delivery-result path can alter the authorization decision, so no new audit workflow is demanded.

## Evidence limits and recommendation

Recorded focused tests and required checks bind to `766ac1f47`; its diff to this candidate changes only TASK-009 evidence Markdown, preserving the reviewed production/test source. Those results remain supplied evidence; mutation claims were not independently rerun. Review-time Cargo reached the supplied cache but could not open its read-only build lock; no executable ran. UI package/runtime attempts were also limited by mise trust-state permissions. These are execution limits, not product findings. Source inspection establishes the three implementation defects without claiming a runtime reproduction in this review.

Recommend FIX_REQUIRED for FIND-TASK-009-1, FIND-TASK-009-2 and FIND-TASK-009-3. No contract clarification is required: each correction preserves settled approved behavior. There are no validator-originated blockers requiring another discovery pass.
