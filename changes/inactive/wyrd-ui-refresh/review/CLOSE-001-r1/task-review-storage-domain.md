# CLOSE-001 storage/accounting domain review

Immutable candidate: `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh-CLOSE-001`, `aa3d20f1e16fa4d2d17180d602222824530a9ea3`; base `b857207b5`, requested triple-dot diff. HEAD matched at start and end. No candidate/source files changed. Discovery report; findings require independent validation.

## Boundary and authority

Assigned S6–S8 and storage/retention S9: physical recording, persistent custody/accounting, report authority/read budgets, cleanup and standalone File deletion. Read the supplied main-worktree approved spec revision 6, original task, storage-recording, resource-accounting and Usage SQL design owners; candidate architecture inventory/ingress/Usage and File sections, security usage:read/storage:delete, nested wyrd-sql rules, workflow, maintainer style and TESTING. CodeGraph used before source tracing. Requirements: REQ-012–016, REQ-019, REQ-030/031 and shared policy foundation.

Navigation: StorageHandle local atomic/cloud IO and BifrostStorage::objects → RecordedObjectStore/verified completion → ObjectStage reserved capacity → existing inventory outbox → ObjectInventory aggregates → UsageReports::read/measure → HTTP/TypeScript and policy snapshots. Forge retains catalog/Iceberg/custody deletion safety.

## Boundary coverage

| Scenario | Source and assertions inspected | Assessment |
|---|---|---|
| S6 shared confirmed effects | recorded.rs put/multipart/delete_stream/copy/rename; handle.rs local atomic recording; service.rs::finish_upload. Shared tests put_records_only_confirmed_creations, multipart_records_once_at_completion, a_full_inventory_refuses_before_mutating, rename_records_both_ends and path classification. | Capacity reserved before controlled mutation; unsuccessful backend outcome confirms no fact. Multipart confirms completion, not parts. |
| S6 composition/replay/producers | AppState binds both storage recorders to outbox. a_retried_bifrost_fact_keeps_its_recorded_at asserts identical stamped facts across outbox failure/retry. put_file_writes_a_new_object_identity_on_every_call asserts new paths and matching stored/fact times. storage_e2e checks actual cloud completion facts. Forge managed_rewrite.rs:797–910 checks physical replacements once at actual sizes, metadata and unchanged inputs; expired_cleanup now inspects deletion facts. | Former main-task assertion omissions have source closures. Runtime limits below. |
| S7 nonoverlapping accounting | usage_source excludes inventory/internal bookkeeping and standalone content; durable contributions remain at persistence/publication. Forge compares contribution state before/after compaction. Gateway/usage tests cover capture standalone storage/no spend refund; Card tests include artifact-only tenant without typed ingress. | Source/assertions support approved categories and unchanged custody recovery; no duplicate per-producer accounting is needed. |
| S8 authority/budgets/estimates | UsageReports authorizes before downstream reads; metadata starts concurrently, restricted exact-table authority then launches three aggregates concurrently. measure reuses ingress/current storage owners. Inventory current state is all-history; storage time retains pre-month state and DISTINCT replays; decimal128 byte-time and existing GatewayCost rating preserve precision. Pricing selected once in SYSTEM principal query. scribe/usage.rs checks usage-only reader/raw table refusal, exact three SELECTs at 1/50 objects, no listing, bounded HEADs, three Oracle profiles, native ingress pruned files and worker/report month equality. | Source closes former assertions gaps. No arbitrary SYSTEM SQL grant. Executed proof remains unbound to final candidate. |
| S9 retention/client-upload deletion | Existing Forge roots remain authoritative. pg_table_expiration covers defaults/retain/operator ceilings; CLI uses server owner. explicit_storage_delete_removes_only_standalone_files covers explicit grant, denied/wildcard/verifier-only, cross-tenant, Card-owned and retry. measured_capacity_refusal_clears_after_explicit_deletion drives actual measurement. | Source supports external uploads; internally published Files omitted as detailed below. |

## Proposed blocking findings

### STORAGE-1 — MISSING: internally published standalone Files cannot use deletion

Requirement: S9; storage-recording design “Completed standalone File deletion”; architecture/wyrd-design.md:3635–3641 says a standalone completed File bound to no Card is deleted through DELETE /v1/storage/files/{upload_id}. Security authority :979–985 applies explicit deletion authority to a completed File bound to no Card. Internal publication deliberately opens no upload session (wyrd-design.md:2366–2369 and publication section around 2657).

Starting state/trigger: a hosted verification publishes a path as a File; after its inventory fact is visible, an explicitly authorized administrator attempts to reclaim it by its existing UploadId (recorded in inventory/path).

Expected: resolve trusted tenant ownership and confirmed object using that identity; delete through shared recorder while preserving cross-tenant and Card ownership boundaries.

Actual and locations: wyrd-storage/src/service.rs:773–807 mints an UploadId/evidence path, writes and records the File, but performs no upload-session SQL. verification/hosted/publications.rs:231–239 retains only file.stored. service.rs::delete_file:833–846 resolves exclusively through load_upload against multipart-upload metadata. This completed File has no row and returns WYRD_STORAGE_404_UPLOAD_NOT_FOUND before deletion. The deletion journey creates client-uploaded Files only.

Consequence: real hosted output bytes consume standalone storage but the approved explicit deletion operation cannot reclaim them. This is an actual producer/consumer gap.

Smallest correction boundary: extend existing storage File ownership/deletion resolution for both externally completed and internally published Files using existing trusted persisted identities. Reuse inventory/publication owner as appropriate; preserve no-upload-session-round-trip publication, explicit grants, tenant binding, Card-owned refusal and recorded confirmed effects. No arbitrary-path API, new File identity, new foreground accounting ledger or automatic expiry.

Closure: publish an actual hosted File, then delete by UploadId after visibility; assert physical bytes gone, confirmed inventory deletion and later measured capacity recovery. Verify denied/other-tenant calls cannot delete it; preserve existing uploaded-File/Card-owned cases. Use focused hosted-File server journey and existing deletion/measurement owners.

### STORAGE-E1 — EVIDENCE_GAP: later S6–S9 proof lacks obtainable execution results

The main task detailed execution table is for ad9efe12c plus then-uncommitted fixes and reports failures. Later commits 1897cbb0f/50936ae1c and state describe added assertions/accepted streams but do not supply executed results. The candidate task copy named in the request is absent. Added retry/Forge/cloud-completion, usage-only/SELECT/pruning and measured-recovery assertions cannot inherit pre-addition passes. The state says round-2 final verification stopped. This is missing execution evidence, not a claim of test failure.

Closure: obtain the newer implementation record/results bound to relevant source, or execute affected changed/new tests through existing runners with exact selectors, including shared-outbox checks coordinated by root. No production change follows from this evidence gap. Carry forward unchanged custody evidence where dependencies remain valid; do not run unrelated suites. Narrow/reject this proposal if newer execution evidence arrives.

## Limits

Source/assertion review only; no Cargo, migration, formatter or generator executed. No runtime success claimed. No benchmark required. Native inventory queries/plans are exercised in server fixtures and DataFusion units; proof must still have executed. No optional style/refactoring findings. HEAD remained aa3d20f1e16fa4d2d17180d602222824530a9ea3.
