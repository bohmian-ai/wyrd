# TASK-003 persistent-data and authorization review

Subject: base d2b87ea153f82be189d8532e2d4bd497cbc58010; candidate f5aef60f6f2b62f9100d371046f2615957550040. First cumulative review, spec revision 4. Source remained immutable.

Scope: tenant SQL capability/RLS, immutable revisions, reference/archive/sharing lifecycle, definition versus source authority, exact Service population, audit and expiration seams. This report proposes findings for independent validation; it is not the consolidated verdict.

Authority read: root AGENTS.md; wyrd-sql/AGENTS.md; revised wyrd-task-review skill, TESTING.md, implementation-execution.md and spec-driven-development.md from the maintainer-designated worktree; maintainer-style.md; spec REQ-007–011 and REQ-031; implementation-plan.md maintainer rulings; architecture/wyrd-design.md Saved analytics; architecture/wyrd-security-posture.md Saved analytics access; architecture/bifrost-design.md immutable planning and source authority. CodeGraph was consulted before tracing source.

## Boundary coverage

| Boundary | Source and inspected proof | Assessment |
|---|---|---|
| Tenant persistence | Migration 20261125003000 forces RLS on all three tables, tenant-qualified primary/foreign keys. Production queries take TenantConn, never raw pools, and caller owns commit. | Structurally consistent. No manual tenant filters added to TenantConn reads. |
| Revisions and pins | append_revision uses conditional UPDATE plus immutable insert in the same transaction; exact foreign keys pin revisions. pg_analytics::saved_assets_persist_as_pinned_immutable_revisions exercises reopen through replica, unchanged query pins, revision conflict and independent copy. | Core persistence credible; listed race proof is sequential stale-save proof, not simultaneous racing writers. No coordination redesign proposed. |
| Archive | check_references rejects archived newly referenced asset IDs/revisions, while execute resolves existing archived pins. | D2 below: placement multiplicity is lost. |
| Sharing | grant walks dependencies and writes ordinary scoped role bindings in one TenantConn. Rollback on error prevents partial publication; authorization revision advances after mutation. | D3 below: traversal skips another pinned revision of the same chart. |
| Viewer execution | BoundedQuery uses caller identity and existing QueryAuthority/Oracle; population remains server-resolved, signed in forwarded context. Definition grants do not themselves add Bifrost rights. | Existing sharing and recovery journeys assert viewer denial/revocation. D1 concerns saving, not unauthorized telemetry execution. |
| Creator lifetime and recovery | No account foreign keys on creator/maintainer. Actual archive_blocks_new_placements_and_recovery_grants_no_data test revokes creator, verifies teammate execution, unchanged maintainer, another viewer's 404, and manager recovery without source rights. | Actual assertions cover deactivation despite stale task prose saying pending. |
| Associated authority | create/copy require family Card write; version-qualified list/execute checks selected Service. | D4 below: maintainer shortcut survives removal of Service definition rights. |
| Scheduling/cancellation | run_bounded uses buffer_unordered(4), request-local dedup includes SQL/params/population, cancellation token drop guard. panel_reads_never_exceed_the_concurrency_cap asserts peak=4 and every outcome's slot. | Deterministic cap test exists despite stale task prose. Repeated pin resolution is assigned to the UI query audit, not duplicated here. |
| Audit | Existing process Scribe outbox stages permission outcomes; no SQL or parameter values in the analytics record calls. Audit does not gate operation success. | Structurally consistent for inspected analytics decisions. |
| Expiration seam | TASK-003 changes no Forge policy, admission/group-commit or expiry code. Scoped query wrapper passes population to the existing query path; no new expiration lookup or expiry coordination is added there. | REQ-031 no-added-query-wait boundary preserved structurally. Generic expiration behavior remains integrated TASK-009 ownership. |

## Proposed findings

### D1 — VIOLATION: updating a definition omits the every-save query capability check

Authority: architecture/wyrd-security-posture.md:1062, “Every save requires bifrost_query:read”; REQ-009 distinct definition and data authority. Location: crates/wyrd/wyrd-server/src/components/analytics/service.rs:756–837 (update), compared with create:572–578 and copy:867–873.

Starting state: an existing private dashboard or inline-query chart is readable/editable by a tenant-bound analytics_manager or analytics_editor that has no bifrost_query:read. This is an expressly shipped role combination, and builtin_roles.rs tests that these roles do not grant query rights. Trigger: PUT a valid new definition using the current base revision.

Expected: the same capability refusal applied to creating/copying/saving analytics, with no new revision. Actual: update checks only loaded.access.edit, references and structure before append_revision; it never calls the bifrost_query_read authorization. A manager can save an inline definition despite the explicit every-save rule. The existing recovery test checks create and execute refusal but never tries update. This does not claim the user can execute telemetry without source rights.

Smallest correction: apply the existing audited save-capability authorization at the update owner, with a focused real-server test asserting 403 and unchanged current revision for an analytics-only editor/manager. Preserve definition management and source denial as independent permissions.

### D2 — INCORRECT: adding a new placement of an already-pinned archived chart is accepted

Authority: REQ-008 and TASK-003 S02e, archive blocks new placements while preserving existing references. Location: service.rs:792–809 builds kept as BTreeSet<(asset, revision)>; check_references:398 checks only membership of that pair.

Starting state: dashboard D has panel p0 pinning chart C revision 1. Archive C. Trigger: save D from its current revision with unchanged p0 plus new panel p1 also pinning C revision 1. This is a normal duplicate/add-panel operation, not an unsupported input.

Expected: p0 remains usable, but the newly added placement is refused. Actual: both references find (C,1) in kept; both pass, then SQL deduplicates reference edges. The new dashboard revision is saved. The archive journey only tries to create a completely new chart referencing an archived query, so it cannot detect this path.

Smallest correction: distinguish retained placements from newly added placements at the existing reference-validation owner, retaining valid old pins and rejecting the new panel. Add a focused HTTP journey that archives an already-placed chart, rejects adding/duplicating its placement, and still allows preserving/rearranging the existing placement. No extra durable state or archive protocol is needed.

### D3 — INCORRECT: sharing skips dependencies of another pinned revision of the same chart

Authority: REQ-008 exact revision pins; REQ-009 explicit dependency sharing; security-posture.md:1063–1068 requires pinned dependencies walked transitively. Location: service.rs:1073–1087, seen.insert(dependency) uses only asset identity.

Starting state: chart C revision 1 references query Q1; C revision 2 references a different private query Q2. Dashboard D places both C revisions. Recipient already has read on C and Q2 but not Q1. Trigger: share D without include_dependencies. The traversal pops the second panel first, walks C revision 2/Q2, then skips C revision 1 entirely because C was seen.

Expected: refuse with PRIVATE_DEPENDENCY naming Q1 and grant nothing. Actual: sharing succeeds without checking Q1. Similarly, include_dependencies shares only one revision's query tree, so one placed panel remains denied after a successful “include dependencies” share. Viewer execution still checks Q1, preventing source disclosure; the defect is incomplete/incorrect sharing of the pinned dashboard.

Smallest correction: deduplicate dependency traversal by exact pinned revision while deduplicating grant writes as appropriate. Extend the real-server sharing journey with two revisions of one chart pointing to different saved queries; verify atomic refusal without inclusion and both references readable/executable with explicit inclusion. Reuse ordinary role bindings and the current transaction.

### D4 — VIOLATION: associated asset maintainer retains definition access after Service access is revoked

Authority: REQ-010 says reading a placement in an exact-version view checks that version's definition authority; security-posture.md:1054–1056 says associated definitions follow Service family Card authority; wyrd-design.md:2793–2795 distinguishes private library maintenance from Service-associated authority. Location: service.rs:199 and 217–219: read starts with maintainer || even when association is Some.

Starting state: an editor creates a Service-family chart/dashboard, then an administrator removes the editor's Card read/write rights while leaving the account active and with ordinary viewer/query capability. Trigger: GET the associated asset by known ID or list analytics, rather than executing a selected Service.

Expected: current Service definition authority governs access; the former maintainer cannot retain this associated definition merely because they created it. Actual: row.maintainer == caller independently makes access.read true. load/get/list return the definition despite removal of the family's Card authority. Maintaining a library asset may grant private definition access; the associated case is the exception promised by the contract.

Smallest correction: restrict the implicit maintainer shortcut to unassociated library assets and check associated paths through their existing Card authority (and approved broader authority). Add a real authorization-revocation journey; preserve private library maintainer access, explicit tenant recovery and exact-version-view reads. Independent validation should reconcile the general “comes from its maintainer” wording with its Service-associated exception before retaining this proposal.

## Population wording requiring reconciliation

REQ-010: applicable scans match workload_card_uid “or component subject_card_uid.” Candidate bifrost-design.md:1243–1251 explicitly chooses workload column when present, otherwise subject column. Oracle mod.rs:4106–4118 implements that fallback; every managed physical table carries both columns (tables/managed_columns.rs:80–82), so the subject branch does not apply to those tables. An otherwise authorized component-only row whose workload is null or another UID is excluded even though its directly declared subject UID matches.

This is recorded as an authority reconciliation point, not an instruction to widen the population. The task accepts mock difference 7 and its journey expects the same shared agent component's spans to remain separated by workload version. The unit population test uses separate schemas with one population column each, so it does not settle the both-column semantics. If the approved meaning is workload precedence, reconcile the spec's apparent union wording at its owner; if it is union, reconcile the architecture and implementation. Do not choose new semantics through remediation or add a new coordination mechanism.

## Verification limits

This boundary report uses independent source and assertion inspection plus the task's supplied candidate evidence; it does not claim newly executed runtime tests. The shared review environment initially rejects mise's trusted-config symlink outside its writable roots. Runtime command scheduling and lint-log verification remain with the orchestrator. No source or test changes were made, no benchmark was run, and no historical RED requirement was applied. Proposed fixes stay inside conventional revision, authorization and dependency-sharing behavior.

## Focused authority follow-up: population semantics

The single conflict follow-up inspected the original request, the agreed decision 1, finalized design/observe-rum-dashboards.md:189–201, spec REQ-010, the full relevant Orchestrator decisions and TASK-003 mock-difference entry 7, the base-to-candidate architecture change, and shared memory search for a specific precedence ruling. No explicit maintainer-approved ruling was found that chooses workload-column precedence over a union for tables carrying both columns.

Exact evidence:

- The base commit already contains REQ-010's “workload_card_uid or component subject_card_uid.” The finalized design says “At each source scan, restrict to matching workload_card_uid, or a subject_card_uid in that declared component set.” Neither says “otherwise,” “only if the column is absent,” or “ignore a matching component when workload differs.”
- Agreed decision 1 says “selected exact version/component population.” This fixes exact identifiers, not precedence between them. Two Service releases can declare the same exact component UID, so this phrase alone does not decide whether that component's telemetry from another workload belongs in the selected population.
- Implementation-plan.md:476 accepts that the “population note uses the real dimensions.” Task difference 7 likewise accepts the note's dimension names. This approves replacing illustrative service_card_uid wording; it does not explicitly approve a row-selection precedence rule. The current user identifies mock differences 1–7 as accepted but states no further selection semantics.
- The fallback sentence in bifrost-design.md:1243–1251 is newly added by the candidate itself. It is not a carried-forward architecture constraint from the base. The candidate's fallback implementation and its 2/4-span assertion establish its chosen behavior, not human approval of that choice.
- The shared memory search returned general authority/preferences, with no specific population precedence decision.

Conclusion: a material observable conflict remains between the approved union-like wording and the candidate's newly written architecture fallback. It cannot be settled merely from “exact release,” the accepted UI note, or passing assertions. Apply SPEC_REVISION_REQUIRED to this conflict rather than proposing a code change that silently broadens the population. The smallest required maintainer decision is whether a table carrying both managed columns includes an otherwise authorized row whose subject is a directly declared exact component when its workload UID is null or belongs to another Service release. Union says yes; workload precedence says no. Record that decision at the governing owner and align the spec and architecture before implementing or accepting any semantic correction. This follow-up does not request a new coordination protocol or any additional durable state.
