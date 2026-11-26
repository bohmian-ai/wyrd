---
id: TASK-004
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 2
obligations: [REQ-001, REQ-012, REQ-013, REQ-014, REQ-015, REQ-016, REQ-030]
start_after: []
review_after: [TASK-009]
---

# Background ingress accounting and tenant Usage

## Outcome and scope

A tenant can read/export exact logical ingress by hour/day/source with honest
freshness, while ordinary appends keep their existing acceptance path. Own meter,
object completion integration, durable recovery, batching, read contracts/clients
and tenant Usage UI as one complete task. Commercial billing/caps stay enterprise-owned.

## Existing owners and connected flow

Reuse ImmutableGeneration/persistence, staged records/publication manifests,
publication SQL transaction, ObjectInventory and the existing process ScribeOutbox.
Accepted rows/completed inventory facts → background logical summaries → durable
unique publication contributions → immutable bulk deliveries → usage_hourly deltas
→ authorized tenant summaries/export. No second collector/outbox/request usage row.
Use `design/usage.md`, decisions 2 and the revision-2 contribution clarification.
Its accepted recovery details govern; private SQL names remain implementation-owned.

## Ownership and dependencies

Own usage types/table/read API/client/UI and background meter/delivery owner;
extend `scribe/persistence.rs`, `scribe/hot_stage.rs`, publication custody,
`components/storage/inventory.rs`, inventory completion producers and ScribeOutbox
as needed. Coordinate common outbox/peer/schema/catalog/module roots, SQL migration
numbers and shared architecture with TASK-005/TASK-006/TASK-007/TASK-008. Generic
new managed data is metered; platform diagnostic/accounting exclusions use trusted
identity, not caller attributes.

Each task has one implementer in its own worktree. You are not alone in the
codebase: do not revert another task's work. Coordinate overlap and preserve the
approved spec. `review_after` names real integrated inputs required for complete
review; it does not prevent independent scenarios from starting. Shared-file
coordination and the review/remediation loop are in
[the orchestrator runbook](../implementation-plan.md).

## Ordered acceptance and execution evidence

Follow one RED → GREEN → REFACTOR scenario at a time. Add actual assertion locations,
exact focused commands, observed RED/GREEN results and limitations directly beneath
each entry. Test-owner paths identify runners, not invented test names. Do not
claim missing-behavior RED from setup/compilation errors.

Scenario suffixes divide existing acceptance groups into individual cycles; they
do not add tasks or requirements. Retain existing proof where behavior already
holds rather than manufacturing RED.

### S01a — Scalar meter

Maps: REQ-012.

Pass accepted scalars, Booleans, nulls and UTF-8/binary values through the owner. Assert exact logical widths/content lengths and integer-byte/decimal-GB units.

Proof owner/tier: Pure owner unit tests plus accepted-row integration;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: `crates/vala/vala-bifrost-redux/src/usage/tests.rs` `scalars_count_declared_widths_and_content_lengths` (fixed widths, Booleans as 1 byte, nulls as 0, UTF-8/binary content lengths) via `cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/^usage::tests::/)'`: PASS (10 tests). Accepted-row integration: `crates/wyrd/wyrd-testing/tests/bifrost/scribe/usage.rs` `accepted_rows_are_counted_once_and_read_by_their_tenant` asserts that three appended rows count at exactly 30 logical bytes (`PG -p wyrd-testing --test scribe 'test(/^usage::/)'`: PASS). The decimal-GB unit is UI presentation (`ui-pages.test.ts` asserts that 312,500,000 bytes shows as `0.31 GB`). Pre-implementation RED was not separately recorded: the meter did not exist, so the first run was a compile failure, which the task says not to count as RED.

### S01b — Encoded and recursive values

Maps: REQ-012.

Meter containers, dictionaries/RLE, canonical Variant and equivalent slices/transport representations. Assert the agreed expanded logical-byte equivalence.

Proof owner/tier: Pure owner unit tests plus accepted-row integration;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: `usage/tests.rs` `encodings_and_slices_count_their_expanded_logical_values` (dictionary/RLE/run-end and sliced arrays count the same as their expanded equivalent), `containers_recurse_over_visible_values_and_keys` (lists, structs, maps over visible slices) and `variants_count_compact_canonical_json`: PASS with the S01a command. `an_unsupported_type_is_refused` fails closed instead of approximating. The meter runs over the frozen generation in `scribe/member_stager.rs`, so the accepted-row journey above exercises this path.

### S01c — Inclusion and recursion

Maps: REQ-012.

Meter generated evidence and trusted accounting/platform diagnostic identities. Assert evidence contributes, bookkeeping is excluded and source categories remain closed.

Proof owner/tier: Pure owner unit tests plus accepted-row integration;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: `usage/tests.rs` `inclusion_excludes_bookkeeping_and_keeps_sources_closed` (generated evidence contributes; the usage table itself and platform/system-owner bookkeeping, identified by trusted tenant and table identity rather than caller attributes, are excluded) and `every_namespace_meters_under_a_closed_source` (every `BifrostNamespace` maps to one of the 8 closed `UsageSource`s; the match is exhaustive, so TASK-008's `Rum` namespace must name `OtherManaged`, as the coordinator directed, before it compiles): PASS.

### S02a — Staging custody

Maps: REQ-013.

Append via real SDK/Scribe, stage cross-hour generations and recover before/after staged durability. Assert original-hour summaries survive required WAL/staged retirement.

Proof owner/tier: Scribe/persistence/SQL seam tests and real Scribe recovery journey with existing fixture seams;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: `wyrd-testing/tests/bifrost/scribe/usage.rs` `staged_summaries_survive_restart_and_an_ambiguous_publication_once`. Two batches are staged, the WAL backing each is retired (`await_wal_retired`), the pod restarts on its retained root, and the restored summaries count exactly `2 × 30` bytes and 6 rows (`PG -p wyrd-testing --test scribe 'test(/^usage::/)'`: PASS). Mutation proof: making `StagedHotSourceRecordV1.usage` `#[serde(skip)]` fails it with `usage did not reach 60 custom-data bytes`, then reverted. Cross-hour splitting is proven in the owner (`a_generation_splits_by_ingestion_hour`); the journey cannot place rows in two ingestion hours on a real clock. Legacy staged records: `scribe/hot_stage.rs` `a_record_keeps_its_usage_and_a_legacy_record_has_none` (`cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(=scribe::hot_stage::tests::a_record_keeps_its_usage_and_a_legacy_record_has_none)'`: PASS).

### S02b — Publication identity

Maps: REQ-013.

Recover/reconcile ambiguous publication and assert one identical contribution under its unique tenant-qualified publication identity.

Proof owner/tier: Scribe/persistence/SQL seam tests and real Scribe recovery journey with existing fixture seams;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: the same journey arms `fail_next_post_commit_response`. The publication commits while its caller is told it failed, and the retry reconciles it. Usage records 60 bytes once. Mutation proof: forcing `record_usage_contribution(..., fresh = true)` on replay fails it with `unique constraint violated: usage_contributions_pkey` (the contribution identity is the tenant-qualified publication identity: tenant, node, writer epoch, LSN range), then reverted. A replay whose pending contribution differs is refused (`file_list_writer.rs` `record_usage_contribution`).

### S02c — Foreground path

Maps: REQ-013.

Stall projection while normal admitted appends ACK. Audit/test for no added usage traversal, lock, send, WAL/fence field, SQL/sync or wait; separate source-based evidence from measured latency.

Proof owner/tier: Scribe/persistence/SQL seam tests and real Scribe recovery journey with existing fixture seams;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: the `accepted_rows_are_counted_once_and_read_by_their_tenant` journey acknowledges appends and publishes with the projector never ticking. It then asserts zero recorded totals, `pending_summaries >= 1`, `oldest_pending_at` set and no `last_projected_at`. Source audit (no measured latency claimed): the task diff changes no append/WAL/admission file. Metering is in `member_stager.rs` (persistence CPU lane, before encoding); the contribution insert is inside the existing `insert_artifact_set_fenced` publication transaction; delivery is the background `UsageProjector` (60 s tick). `git diff change/wyrd-ui-refresh...HEAD --stat -- crates/vala/vala-bifrost-redux/src/scribe/` lists only claim_publication, file_list_writer, hot_stage, member_stager, persistence (publication reconciler) and staging.

### S03a — Object intake

Maps: REQ-014.

Complete real opaque uploads and retained binary producers via ObjectInventory/shared meter. Assert accepted content length plus distinguishable metadata and no second usage event/collector/ACK.

Proof owner/tier: Storage completion → Scribe → meter integration and server/client storage journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: `crates/wyrd/wyrd-server/tests/integration/pg_card_declaration_route.rs` `deleted_objects_survive_completion_replay`. A real Card artifact upload whose completion is recorded three times (replays) counts once in `GET /v1/usage` under `object_content`, at exactly its content length with `objects == 1` (`PG:all -p wyrd-server --test integration 'test(/deleted_objects_survive_completion_replay/)'`: PASS). Owner: `usage/tests.rs` `object_intake_counts_content_once_apart_from_metadata`. Intake rides the existing ObjectInventory → ScribeOutbox → memtable path (`components/storage/routes.rs`, `scribe_outbox.rs`); no second collector, event or ACK.

### S03b — Object retry and rewrite

Maps: REQ-014.

Retry/reconcile completion across generations and perform reads/copies/compaction. Assert stable intake identity and no repeated charge.

Proof owner/tier: Storage completion → Scribe → meter integration and server/client storage journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: completion retries are covered by S03a. Reads, copies and compaction add no charge: only Scribe claim publication writes `vala.usage_contributions`. Source audit: `insert_artifact_set_fenced` is the only INSERT and `ScribePublicationReconciler::publish` its only caller; Forge rewrite paths never reach it. The compaction test `forge/managed_rewrite.rs` `compaction_publishes_replacements_without_deleting_inputs` additionally proves the stored-bytes measure follows the live cut across compaction (`PG:all -p vala-bifrost-redux --test integration 'test(/compaction_publishes_replacements_without_deleting_inputs/)'`: PASS; removing the `is_alive` filter fails it, 19338 vs 14787). Limit: no journey runs real compaction and then reads usage; the harness has no compaction trigger on `WyrdTestServer`.

### S04a — Persisted batch

Maps: REQ-015.

Publish real contributions and aggregate matching keys. Assert immutable persisted delivery identity/membership and at most one delivery per contribution.

Proof owner/tier: Real publication/SQL/outbox/Scribe recovery journey and bounded owner tests;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: `crates/vala/vala-sql/tests/integration/pg_usage_custody.rs` `a_claim_groups_contributions_within_its_bounds`. Matching keys sum into one row each, and each contribution belongs to at most one persisted delivery (`PG -p vala-sql --test integration 'test(/^pg_usage_custody::/)'`: PASS, 3 tests). Real publication → delivery → `usage_hourly`: the `usage::` journeys.

### S04b — Batch bounds

Maps: REQ-015.

Cross row/encoded-size limits with real contribution keys. Assert 4,096-row/1-MiB bounds and additional bounded deliveries instead of per-request rows.

Proof owner/tier: Real publication/SQL/outbox/Scribe recovery journey and bounded owner tests;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: the same test crosses a 2-row bound and a 300-byte body bound, and each produces an additional bounded delivery. The body length is asserted to be at or below the bound, and an oversized contribution is delivered alone. Production bounds are 4,096 rows and 1 MiB (`projector.rs` `BOUNDS`).

### S04c — Ambiguous ACK and takeover

Maps: REQ-015.

Lose delivery ACK/checkpoint and transfer ownership. Assert identical retry/takeover delivery identity/content and exact totals once.

Proof owner/tier: Real publication/SQL/outbox/Scribe recovery journey and bounded owner tests;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: `pg_usage_custody.rs` `a_lapsed_delivery_is_taken_over_identically_and_resolves_once` (a lapsed lease is taken over with an identical delivery, a live delivery blocks another, and completion is idempotent) and the journey `usage::a_resent_or_taken_over_delivery_counts_once` (a delivery sent twice, then taken over after its lease lapses, records 30 bytes once): PASS.

### S04d — Receipt cleanup and tenant progress

Maps: REQ-015.

Attempt cleanup with unresolved delivery while one tenant retries. Assert required source/dedup custody, safe resolved cleanup and progress for another tenant.

Proof owner/tier: Real publication/SQL/outbox/Scribe recovery journey and bounded owner tests;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: `pg_usage_custody.rs` `one_tenants_retry_never_blocks_another` (a retrying tenant and a fresh tenant are both due, and the other tenant claims and resolves; freshness is per tenant on RLS connections), and `pg_scribe_batch_commits.rs` `usage_receipts_stay_while_a_delivery_is_unresolved` (cleanup deletes only the non-usage receipt until the delivery resolves) (`PG -p vala-sql --test integration 'test(/usage_receipts_stay_while_a_delivery_is_unresolved/)'`: PASS).

### S05a — Usage read/export

Maps: REQ-001, REQ-016.

Read actual hourly/daily sums and sources through API/client/tenant Settings and deny another tenant. Assert exact totals, separate physical storage/compression and no commercial cap.

Proof owner/tier: Real read API/client/browser journey, retention/SQL integration and matched light/dark responsive Usage mock;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: the HTTP and Rust client journey `usage::accepted_rows_are_counted_once_and_read_by_their_tenant` asserts exact totals, meter version, accounting start, retained-from and in-range buckets. It also asserts separate stored bytes, that another tenant reads zero usage and zero storage, the `WYRD_PERMISSION_403_DENIED_RBAC` refusal without `usage:read`, and `WYRD_SPEC_400_VALIDATION` for an over-long hourly range. The other surfaces:
- MCP `crates/wyrd/wyrd-mcp/tests/bifrost/mcp/usage.rs` `an_agent_reads_its_tenant_usage`.
- Python `sdks/wyrd-sdk-python/tests/integration/test_usage.py`: 3 passed.
- TypeScript `sdks/wyrd-sdk-ts/wyrd/tests/integration/usage.test.ts`: 3 passed.
- UI `ui-pages.test.ts` `Usage reads its month once and shows a refusal or outage as a problem, never zero`: one BFF read per load, all 8 sources in server order in chart, tables and CSV, stored bytes, and the 403/503 problem states.

There is no commercial cap anywhere in OSS. Stored, compressed bytes come from a server measure (`UsageStorage`: live Iceberg data files of each table's current snapshot plus undeleted completed objects). `Accepted data it holds` and `Compression` show `Not measured`, as ruled.

### S05b — Cutoff and retention

Maps: REQ-001, REQ-016.

Exercise accounting cutoff, legacy staged records, late original-hour projection and configured history retention. Assert no fabricated backfill and the specified late-hour/expiry behavior. TASK-009 owns physical expiry under REQ-031; this scenario consumes its reviewed Forge/policy output with the explicit 13-calendar-month default/minimum and longer configurable accounting retention.

Proof owner/tier: Real read API/client/browser journey, retention/SQL integration and matched light/dark responsive Usage mock;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence:
- Cutoff: `accounting_start` is the migration's `statement_timestamp()` row in `vala.usage_accounting`, reported by every read, and the UI shows `Counted from …`.
- Legacy staged records add no backfill (`a_record_keeps_its_usage_and_a_legacy_record_has_none`).
- Late deltas: `usage::a_late_summary_updates_its_original_hour` delivers two summaries for an hour five hours ago, one after another, and both add to that hour's bucket (42 bytes, 2 rows) and no other: PASS.
- History bound: reads clamp `from` to `retained_from` (13 calendar months; `service.rs` `retention_starts_at_a_calendar_month`).

Physical expiry of `usage_hourly` belongs to TASK-009 (not on the change branch at this candidate). This task keeps the read-time bound only, as directed.

### S05c — Outage freshness

Maps: REQ-001, REQ-016.

Delay staging/projection or fail the sink. Assert backlog/oldest age/provisional status, missing distinct from zero, durable custody and no forced seals. Delivery count follows grouped keys, not requests.

Proof owner/tier: Real read API/client/browser journey, retention/SQL integration and matched light/dark responsive Usage mock;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: the backlog assertions in `accepted_rows_are_counted_once_and_read_by_their_tenant` (S02c): a published but unrecorded summary reports pending, oldest age and provisional status with zero totals, never as recorded zero. A failed or lapsed sink retains custody until takeover (S04c). Delivery count follows grouped keys (S04a/b). The UI shows `Not counted yet` or `Counted through … · updated …` plus `May still grow` for provisional data; a 503 renders the unavailable problem, not zero (`ui-pages.test.ts`).

### S05d — Usage layout

Maps: REQ-001, REQ-016.

Compare actual populated/unavailable Usage in both modes/narrow widths against approved mock.

Proof owner/tier: Real read API/client/browser journey, retention/SQL integration and matched light/dark responsive Usage mock;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: see the Usage layout comparison below, which pairs production and mock screenshots, light and dark, at 1440 and 390 px (the mock's admin breakpoints).

## Verification and handoff

Meter/Scribe/publication owners, repository SQL/storage fixtures and real Usage SDK/HTTP/MCP consumers on shipped surfaces. No performance benchmark without explicit maintainer request.

Owning lanes: `mise run ui:check`, `mise run test:sql`, `mise run test:bifrost:journey:scribe`, `mise run test:storage:e2e`, `mise run codegen:check`, `mise run check:tenant-isolation`.
Use the focused subset while iterating, plus applicable format/lint/typechecks and
changed storage/SQL/dependency boundaries from the runbook. Full integrated journey
lanes belong to closeout; do not rerun broad aggregates as a checklist per scenario.
For every new test record its exact supported runner/selector before RED, with
repository-managed services. Do not add benchmarks or weaken gates.

Update owning architecture/contracts and consumed generated/client projections
within this task's scope (REQ-030). UI changes use `$wyrd-ui` and compare actual
production against the approved mock where one exists. New durable/client behavior
requires real user journeys on every surface it ships, not disconnected fixtures.

Return IMPLEMENTED with evidence and behavioral/TDD status to the orchestrator;
that is not task PASS. The orchestrator invokes independent Codex `$wyrd-task-review`
on an immutable candidate. On FIX_REQUIRED, the original implementer uses
`$wyrd-implement` with the review-produced remediation, fixes it in the same worktree,
updates evidence and returns for focused re-review. Do not self-review, merge, push,
spawn a reviewer or rewrite approved behavior. A material ambiguity returns
SPEC_REVISION_REQUIRED with the exact missing decision; ordinary private mechanics
remain implementation-owned.
