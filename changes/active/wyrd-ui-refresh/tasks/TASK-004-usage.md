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

r1 remediation, shredded Variant (found while running the Python and TypeScript journeys; not a review finding): the journey logs showed `Scribe generation staging failed ... VariantArray::try_value cannot materialize typed_value ... which usage meter version 1 does not count` on `bifrost.system.audit_log`. Shredded audit `detail` generations were retained and never published.
- Symptom: audit generations retained on every staging attempt.
- Evidence: the WARN in the journey log; `usage.rs` `add_sizes` called `variant_to_json` on the stored shredded array.
- Cause: `variant_to_json` cannot read a shredded `typed_value` struct.
- Fix site: `add_sizes` unshreds a shredded Variant (`unshred_variant`, only when `typed_value` is present) before measuring, so shredding never changes the count.
- Test: `usage/tests.rs` `shredded_variants_count_as_their_reconstructed_json` (30 bytes for two shredded rows and a null). It FAILS with the unshred disabled and passes with it. After the fix, the Python journey log has 0 staging failures.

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

Evidence: `crates/wyrd/wyrd-server/tests/integration/pg_card_declaration_route.rs` `deleted_objects_survive_completion_replay`. A real Card artifact upload whose completion is recorded three times (replays) counts once in `GET /v1/usage` under `object_content`, at exactly its content length with `objects == 1` (`PG:all -p wyrd-server --test integration 'test(/deleted_objects_survive_completion_replay/)'`: PASS).

r1 FIND-TASK-004-1a (replay after receipt cleanup) was rejected by maintainer ruling (implementation-plan.md, proportionality rule, 62ee60139). Idempotency holds within Scribe's receipt window, and the out-of-window replay is a documented limit (Limits). The intake fence column, migration and mark sequencing built for it were removed.

r1 FIND-TASK-004-2 (retained Gateway binary producer). `CallCapture::persist` returns an `ObjectFact` for each retained payload object (`gateway/capture.rs` `PayloadObjects::facts`). `GatewayInvocation::capture` stages each one through the existing `ObjectInventory`, using the new non-waiting `ObjectInventory::stage`, beside its capture record. Each row has origin `gateway_capture`, the object's one path, state `completed`, its exact size, and an intake `"<call id>/<digest>"`. Two calls with identical bytes are two intakes of one stored object. The shared meter then counts each intake's content once (`object_intake_counts_content_once_apart_from_metadata`), and stored bytes include it through the inventory aggregate.
- Proof: `components::gateway::pg_invocation_tests::gateway_payload_objects_are_authorized_convergent_and_stable_when_expired`. It decodes the recorded `bifrost.storage.objects` frames and asserts 2 rows, `gateway_capture`, path, `completed`, size and 2 distinct intakes ending with the digest, in the tenant's own frame (`PG:all -p wyrd-server --lib 'test(/gateway_payload_objects_are_authorized/)'`: PASS).
- Changed assertion: that test's existing "no storage path reaches Bifrost" check now excludes inventory frames. The inventory records the path for the platform, as it does for Card files, and every other frame, the call record included, is still asserted locator-free.
- All 41 `pg_invocation_tests` pass. Owner: `usage/tests.rs` `object_intake_counts_content_once_apart_from_metadata`. Intake rides the existing ObjectInventory → ScribeOutbox → memtable path (`components/storage/routes.rs`, `scribe_outbox.rs`); no second collector, event or ACK.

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

r1 FIND-TASK-004-1b (stale offer after takeover and cleanup). `UsageReports::rows` sums `SELECT DISTINCT delivery_id, hour_start, source, …` inside the existing grouped sum. A delivery's rows are immutable with one row per key, so exact duplicates appended after the receipt was cleaned count once.
- Journey: `usage::a_stale_offer_after_takeover_and_cleanup_counts_once`.
  1. A projector claims under a 1 s lease and holds its delivery.
  2. The pod's projector takes it over and records 30 bytes.
  3. The pod restarts on its durable root, which retires Scribe's in-process fences.
  4. Every usage receipt is deleted (asserted `rows_affected > 0`).
  5. The held delivery is offered and acknowledged, and the total stays (30, 3).
- Diagnosis of the first version:
  - Symptom: with `DISTINCT` removed, the first version (no restart) still passed.
  - Evidence: receipts were deleted, yet the totals were unchanged.
  - Cause: the live Scribe also dedups the batch id in process.
  - Fix site: the restart in the test.
- Mutation: with the restart and without `DISTINCT` it FAILS `(60, 6)` vs `(30, 3)`. With `DISTINCT` it passes.
- Command: `PG -p wyrd-testing --test scribe 'test(/^usage::/)'`: 6 passed.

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

r1 remediation:
- FIND-TASK-004-4: the Rust SDK `wyrd-ai` re-exports `Usage` with its module. `sdks/wyrd-sdk-rust/tests/integration/usage.rs` `written_rows_read_back_as_exact_daily_and_hourly_usage` writes rows and reads exact nonzero daily and hourly usage (`PG:all -p wyrd-ai --test integration 'test(/usage/)'`: PASS).
- FIND-TASK-004-5 (data-bearing exact results), each reading known writes back exactly:
  - MCP `an_agent_reads_its_tenant_usage`: daily exact 6 bytes / 3 rows (`PG:all -p wyrd-mcp --test mcp 'test(/usage/)'`: PASS).
  - Python `test_usage.py`: 4 passed, including a default-day exact read of 6 bytes / 3 rows and isolation from another tenant.
  - TypeScript `usage.test.ts`: 4 passed, data-bearing.
  - Each uses the `project_usage` harness hook on `WyrdTestServer`, the Python `wyrd.testing` and the TS `@wyrd/testing`.
  - The daily sum of hourly deltas is exact in `usage::late_summaries_update_their_original_hours_and_days`.
- FIND-TASK-004-6: the MCP tool description now states that storage is reported apart. The Python `.pyi` default granularity is `day`, matching the wire.
- FIND-TASK-004-7: rustdoc with `# Errors` added on every changed Rust item named in the finding. `mise run lints` exit 0.
- FIND-TASK-004-9 (real browser path): `identity_ui_e2e::usage_ui_journey` drives `src/lib/server/usage.integration.test.ts` in real Chromium through a production BFF (`node build`) in front of a real server. Its 3 cases: the administrator reads exact data, switches month (1 load) and Chart/Table (0 loads) and exports CSV (0 loads); a viewer without `usage:read` sees the refusal, never zero; unreadable accounting shows the problem, never zero.
  - Its first run failed at sign-in: its `route.fulfill` proxy lost the sign-in redirect. It now maps the public origin to the BFF with Chromium `--host-rules`, as the onboarding journey does.
  - `mise run test:identity:ui`: `usage_ui_journey` PASS (3 runs). It was added to `test:identity:ui:suite`.
- FIND-TASK-004-11: `StackedBars` exposes `hidden` as `$bindable` and the page owns it (`bind:hidden`), so a series hidden in Chart stays hidden after Table → Chart. The browser journey covers it.
- FIND-TASK-004-8: accepted as-is by maintainer ruling (adaptive units).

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
- History bound and physical expiry (wired after TASK-009 integrated, 6f13dfc33):
  - Declaration: `UsageHourlyTable::EXPIRATION` is `Tenant { minimum: 13 months, default: 13 months }`. TASK-009's Forge expiry therefore removes whole daily `usage_hourly` partitions past the effective cutoff with no tenant policy, and a tenant administrator may store a longer horizon through the existing expiration API and panel. A shorter one is refused.
  - Read bound: `UsageReports::tenant_state` reads the backlog, the stored horizon and the PostgreSQL-derived cutoff (`table_expiration::{stored_horizon, earliest_cutoff}`, exactly as Forge derives it) in one RLS tenant transaction. `retained_from` is the start of the UTC day holding the cutoff, so an expired hour is never served as zero.
  - Journey: `wyrd-testing/tests/bifrost/forge/partition_expiry.rs` `usage_history_keeps_thirteen_months_by_default_and_longer_by_policy`.
    1. Usage 14 months old (40 bytes) and 1 day old (2 bytes) is recorded and promoted.
    2. With no policy, `retained_from` is the day 13 months back and the old hour reads 0.
    3. 12 months is refused with `WYRD_VALA_400_EXPIRATION_BELOW_MINIMUM`.
    4. 24 months serves the old hour exactly (40).
    5. After the policy is cleared, the leader's maintenance pass expires the old partition. Storing 24 months again reads 0 for it while the recent hour still reads 2.
    - `PG -p wyrd-testing --test forge 'test(/partition_expiry::/)'`: 2 passed.
    - Mutation: ignoring the stored policy in the read FAILS it.
  - Units: `tables::tests::table_expiration_resolves_declarations` (usage declaration) and `usage::service::tests::retention_starts_at_the_cutoffs_day`.
  - Consequence: every tenant's expiration list now includes its own `bifrost.system.usage_hourly`. TASK-009's `expiration_refusals_leave_the_policy_unchanged` assertion that another tenant's list is empty is narrowed to its intent: the other tenant lists only its own `bifrost.system.usage_hourly`, never this tenant's dataset. `PG -p wyrd-testing --test server 'test(/expiration/)'`: 2 passed.

### S05c — Outage freshness

Maps: REQ-001, REQ-016.

Delay staging/projection or fail the sink. Assert backlog/oldest age/provisional status, missing distinct from zero, durable custody and no forced seals. Delivery count follows grouped keys, not requests.

Proof owner/tier: Real read API/client/browser journey, retention/SQL integration and matched light/dark responsive Usage mock;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: the backlog assertions in `accepted_rows_are_counted_once_and_read_by_their_tenant` (S02c): a published but unrecorded summary reports pending, oldest age and provisional status with zero totals, never as recorded zero. A failed or lapsed sink retains custody until takeover (S04c). Delivery count follows grouped keys (S04a/b). The UI shows `Not counted yet` or `Counted through … · updated …` plus `May still grow` for provisional data; a 503 renders the unavailable problem, not zero (`ui-pages.test.ts`, and the real browser journey's `unavailable` case).

r1 FIND-TASK-004-3 (freshness before publication): rejected by maintainer ruling (implementation-plan.md 7bbf60488). Reads sum `usage_hourly` deltas and report the projection time, backlog and provisional status that REQ-016 names, from state the server already has. Late deltas update their original hour, and settlement happens at period close. No Scribe inspection was added.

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

## Implementation record

### Commands

`PG <args>` above means `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner >/dev/null && CARGO_BUILD_JOBS=8 cargo nextest run --locked <args> -P journey --run-ignored=all -E <filter>'`; `PG:all` uses `db:migrate:all:inner`.

Final scoped checks at the candidate:
- `mise run fmt`: clean.
- `mise run lints`: exit 0.
- `mise run codegen:check`: exit 0.
- `mise run check:tenant-isolation`: passed.
- `mise run ui:check`: 125 passed.
- `mise run py:format && py:lints && py:typecheck`: clean.
- `ts:lints`, `ts:typecheck`, `ts:napi:check`, `ts:test:unit`, `ts:format:check`: clean.
- `git diff --check`: clean.
- Focused journeys and tests named in each scenario: PASS.
- Python integration: `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q tests/integration/test_usage.py'` (after `py:setup` and `build:server`): 4 passed.
- TypeScript integration: `... && cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/usage.test.ts` (after `ts:build` and `ts:build:testing`): 4 passed.
- Browser: `mise run test:identity:ui`: 3 passed (onboarding, production BFF, usage), three consecutive runs after the onboarding fix below.

r1 diagnosis of the onboarding journey (failed 2 of 3 runs; outside TASK-004, fixed because a red gate is ours):
- Symptom: `onboarding.integration.test.ts` timed out waiting for the teammate in "Pending invitations".
- Evidence: in both failed logs, the `list_user_invitations` span closes before `create_user_invitation`. The invite POST returned 201. The People page reads its list once.
- Cause: the test navigated right after clicking "Send invitations". The `use:enhance` POST was still in flight, so the list could load before the invitation existed. The server's ordering is sound.
- Fix site: the test waits for the `?/invite` POST response before it navigates, as the sibling `ui-pages` journeys wait on the action result. No timeout or sleep was changed.
- Result: 3/3 consecutive `test:identity:ui` runs passed.

r1 remediation, on the merged tree (change/wyrd-ui-refresh at ec991935a, TASK-009 included). All of the following passed:
- `fmt`; `lints`; `codegen:check`; `check:tenant-isolation`; `ui:check` (130 passed); `py:format`, `py:lints` and `py:typecheck`; `ts:lints`, `ts:typecheck` and `ts:napi:check`; `git diff --check`.
- `PG:all -p wyrd-testing --test scribe --test forge --test server '/^usage::/ | /partition_expiry::/ | /expiration/'`: 11 passed.
- `PG:all -p wyrd-server --lib --test integration '/deleted_objects_survive_completion_replay|gateway_payload_objects|usage/' - identity_ui`: 16 passed.
- `PG:all -p vala-sql -p vala-bifrost-redux -p wyrd-mcp -p wyrd-ai --lib --test integration --test mcp '/usage|expiration|compaction_publishes_replacements_without_deleting_inputs/'`: 32 passed.
- `gateway::pg_invocation_tests`: 41 passed. Run once before the merge, alongside the Card inventory tests.

r1 final merge (change/wyrd-ui-refresh at dac45a831: TASK-005 Gateway, TASK-007 query workbench, TASK-003 review records). Resolutions and the gates each one turned red:
- `gateway/invocation.rs`: TASK-005's per-step deadline capture was kept. `persist` still returns the retained objects' facts, which are staged through `ObjectInventory::stage` before the record. `ObjectInventory::stage` ignores the outbox's new queued flag because the outbox counts a shed row itself.
- `mcp/gateway.rs`: `gated()` listed `get_status` before `get_capture_policy`, against its documented `TOOLS` order and the discovery journey. The entries were swapped at the owner. The discovery catalog is now 66 tools, with `bifrost.query_profile` and `usage.read`.
- `tables/{mod,audit/mod}.rs`, `scribe_outbox.rs`: both new tables registered (16 built-ins, 12 Scribe destinations). `UsageReports::rows` sets the new `profile: false`.
- `tables::tests::every_builtin_partitions_and_sorts_on_its_time_column` (read-only diagnosis first):
  - Symptom: it panicked on `usage_hourly` with no pinned time column.
  - Evidence: its match had no `usage_hourly` row on either side. `usage_hourly` declares no shared dimensions because the projector's rows have none.
  - Cause: the ledger test was not extended when the table was added.
  - Fix site: an exact usage row (daily `hour_start`, sort hour then source, Bloom `delivery_id`) and an assertion that the table declares no shared dimension. Every other table's checks are unchanged, and the `SHARED_DIMENSIONS` rustdoc names the exception.
- `server::expiration::expiration_refusals_leave_the_policy_unchanged` (same diagnosis):
  - Symptom: another tenant's list also held the deployment-owned `query_profiles`.
  - Evidence: every built-in is created for every tenant, and the list shows every non-retained table.
  - Cause: the test pinned the exact built-in list.
  - Fix site: the test asserts every listed table is a built-in and that this tenant's dataset is absent, which keeps its intent. The 404 refusals still prove it cannot be changed.
- `wyrd-ai` `verifier_orchestration.rs`: the combined server state made `Desk::start_with`'s future exceed Clippy's `large_futures` limit. The helper boxes its inner start once, rather than boxing at its 4 callers.
- `test_gateway_inference.py`: `ty` inferred the policy target as a dict. It is annotated `GatewayPolicyTarget`.
- Results on the merged tree. All of the following passed:
  - `fmt`; `lints`; `codegen:check`; `check:tenant-isolation`; `ui:check`; `py:lints` and `py:typecheck`; `ts:lints` and `ts:typecheck`; `git diff --check`.
  - Focused PG batch, gateway `pg_invocation_tests`, MCP discovery/usage/query_profile, scribe `usage::`, forge `partition_expiry::` (3, with TASK-007's query history), server expiration, wyrd-server usage and outbox, vala-bifrost-redux `tables::`/`usage::`, `wyrd-ai` `usage::`: 175 passed. The 2 failures above were fixed, and the rerun of them with all `tables::`/`usage::` units passed 76.
  - `test:identity:ui`: 3 passed.
  - Python `test_usage.py`: 4 passed. TS `usage.test.ts`: 4 passed.

r2 remediation (TASK-004-R2, FIND-TASK-004-7 rustdoc): `usage/tests.rs` `batch`, `bytes_of` and `shredded_variants_count_as_their_reconstructed_json` gained `# Panics` sections naming their existing fixture, metering and assertion failures. No code changed. Merged change/wyrd-ui-refresh (TASK-006):
- the gallery keeps both `StackedBars` and TASK-006's `LineChart`;
- `partition_expiry.rs` keeps both appended journeys;
- `expiration.rs` takes the change branch's equivalent outsider assertion;
- `card-types.ts` was regenerated with `codegen:regen`, so the `Resource` union carries both `platform_telemetry` and `usage`;
- discovery `ADVERTISED_TOOLS` is the branch's 65 tools plus `usage.read`, so 66.

Results, all passed:
- `fmt`, `lints`, `codegen:check`, `git diff --check`;
- `ui:check` (149 passed);
- usage unit lane `cargo nextest run --locked -p vala-bifrost-redux -p wyrd-server --lib -E '(package(vala-bifrost-redux) & test(/usage::|tables::/)) | (package(wyrd-server) & test(/usage::/)) - test(/pg_/)'` (80 passed);
- `PG -p wyrd-mcp --test mcp 'test(/discovery::/)'` (2 passed).

Not run: `mise run gate` (forbidden for this task) and benchmarks (not requested). There is no CLI usage surface: the spec names none.

### Bifrost query audit: Settings → Workspace → Usage

The page is new; before this change there were no queries.

| Trigger | Requests / queries | Purpose | Tables | Predicates and bounds |
|---|---|---|---|---|
| Page load | 1 BFF `GET /v1/usage` (`granularity=day`) | the month's report | — | one read per load (`ui-pages.test.ts`) |
| ↳ server | 1 Oracle grouped query | sums per day and source | `bifrost.system.usage_hourly` (tenant's own binding) | `meter_version = 1 AND hour_start >= $1 AND hour_start < $2`, bound; `from` clamped to `retained_from`; `GROUP BY` in SQL; ≤ 31 × 8 rows (daily ≤ 400 days) |
| ↳ server | 1 Oracle aggregate | stored object bytes now | `bifrost.storage.objects` (tenant's own binding) | completed and not deleted, distinct path, `SUM` in SQL, 1 row; no time predicate by definition ("all periods, now") |
| ↳ server | 1 Postgres | accounting start | `vala.usage_accounting` | 1 row |
| ↳ server | 3 Postgres statements, one RLS tenant transaction | freshness, then the history bound | `vala.usage_contributions`, `vala.usage_projection_state`; `vala.table_expiration_policies`; no table (cutoff) | `data_tenant_id = $1`, count/min in SQL, 1 row; the stored horizon by `(tenant, fqn)` PK, ≤ 1 row; `earliest_cutoff` derives the cutoff from `statement_timestamp()`. Runs before the grouped Oracle query, which binds its bound |
| ↳ server | 1 catalog list + 1 cut statement for every table | live data file bytes | `bifrost` catalog rows and the Iceberg metadata/manifests of the tenant's tables | `read_cut_cached` reads every table's cut in one statement; metadata comes from the metadata cache and manifests from the shared manifest cache, so an unchanged snapshot is not re-read; alive entries summed in Rust (`pin_iceberg_snapshot`), ≤ 8 concurrent |
| Chart ↔ Table | 0 | client view | — | measured in the live app: 0 data loads |
| Month change | 1 load (same set) | another month | — | measured: 1 data load |
| Export CSV | 0 | `data:` URL from the loaded report | — | measured: 0 data loads |

The accounting start, storage and (tenant state, then grouped sums) run concurrently (`tokio::try_join!` in `UsageReports::read`); there is no N+1. The sums' `DISTINCT delivery_id` dedup and `GROUP BY` both run in SQL. Rust only folds the ≤ 31 × 8 grouped rows into totals and sums alive file sizes.

Regression test `usage::a_read_issues_two_queries_whatever_its_range_or_sources` (FIND-TASK-004-10), `PG -p wyrd-testing --test scribe 'test(/^usage::a_read/)'`: PASS.
- It registers three tenant tables with data, then reads a 1-hour hourly range, a 30-day hourly range and a 366-day daily range, each after a warm read.
- `oracle_query_profiles_total` grows by exactly 2 for every read.
- Each read takes ≤ 3 cut reads (`reset_cut_reads_for_test`) and 0 Iceberg metadata re-reads (`reset_metadata_reads_for_test`, new under `test-support`).

### Usage layout (S05d) and mock differences

Production ran against `mise run dev:backend`'s script with an isolated config dir, the UI dev server, and real OTLP logs, traces and metrics. The mock ran via `selfcheck.mjs --shots`, comparing its `usage-self-hosted-*` and `usage-table-*` shots. Screenshots (light and dark, 1440 and 390 px):
- production: `/tmp/claude-1000/-home-thorrester-Documents-GitHub-wyrd-worktrees-wyrd-ui-refresh/962c14f9-149f-4ef2-a27f-dd4a8e50721f/scratchpad/shots/prod-usage-{light,dark}-{1440,390}.png`
- mock: `/tmp/claude-1000/-home-thorrester-Documents-GitHub-wyrd-worktrees-wyrd-ui-refresh/962c14f9-149f-4ef2-a27f-dd4a8e50721f/scratchpad/wyrd-ui-refresh-mock-D6jwio/usage-self-hosted-{light,dark}-{1440,390}.png`

The side-by-side comparison found that at 390 px the card header did not wrap and source names broke mid-word, overflowing the page to 405 px. This was fixed page-locally with the mock's `.card > header` wrap and `.nowrap`; the page now measures 390 px.

| # | Difference | Basis | Ruling |
|---|---|---|---|
| 1 | Eight server sources in chart, legend (wraps to two lines), table and CSV, instead of the mock's four groups | spec closed source set; the UI never regroups | RULED (coordinator) |
| 2 | Retained storage: `Stored, compressed` from the server measure; `Accepted data it holds` and `Compression` show `Not measured` | no server-owned measure; no inference | RULED (coordinator) |
| 3 | Y-axis unit adapts (bytes, kB, MB, GB) instead of fixed GB | small tenants otherwise show a flat chart | RULED accepted (maintainer, FIND-TASK-004-8) |
| 4 | `◐ May still grow` provisional pill, pending-summaries line, `Counted from …` | REQ-016 provisional status, backlog, accounting start | spec-required |
| 5 | 403 and 503 problem states instead of zero | REQ-016 "missing accounting is unavailable" | spec-required |
| 6 | No `Sample data` / `Sample plan` tags | mock-only demo tags | not a deviation |
| 7 | No SaaS plan card, cap, or overage states | commercial billing stays out of OSS (REQ-030) | out of scope |

Shell differences (the Changes nav, LLM Gateway settings entry, rail collapse control) belong to other tasks.

### Shared files touched

`Cargo.lock`; architecture `bifrost-design.md`, `wyrd-design.md`, `wyrd-security-posture.md`; `wyrd-client/src/lib.rs`; vala-bifrost-redux `catalog/bifrost_catalog.rs`, `lib.rs`, `scribe/{claim_publication,file_list_writer,hot_stage,member_stager,persistence,staging}.rs`, `tables/{mod,audit/mod,storage/mod,storage/objects}.rs`, `tests/integration/forge/managed_rewrite.rs`; vala-sql `Cargo.toml`, `queries/{mod,scribe_batch_commits}.rs`, `tests/integration/{main,pg_scribe_batch_commits}.rs`; wyrd-spec `examples/gen_schemas.rs`, `auth/permission.rs`, `lib.rs`; wyrd-mcp `tests/bifrost/mcp/{connectivity,discovery,main}.rs`; wyrd-server `app/server.rs`, `components/{mod,cards/service,storage/inventory,storage/routes}.rs`, `http/router.rs`, `mcp/mod.rs`, `scribe_outbox.rs`, `tests/integration/{pg_card_declaration_route,pg_verification_routes}.rs`; wyrd-ui `brand/components.json`, `packages/ui/src/lib/index.ts`, `src/lib/{console.css,icons.ts,ui-fixtures.ts,ui-library.test.ts,ui-pages.test.ts}`, `routes/_gallery/+page.svelte`, `settings/(admin)/+layout.svelte`; wyrd-sql `queries/storage/multipart_uploads.rs`; wyrd-storage `service.rs`; wyrd-testing `tests/bifrost/scribe/{main,recovery}.rs`; `scripts/{check_tenant_isolation,gen_ts_types}.py`; Python SDK `src/lib.rs`, `tests/unit/test_sdk_client_instantiation.py`; TS SDK `native/src/lib.rs`, `index.d.{ts,cts}`, `src/{card-types,index}.ts`, `tests/unit/sdk-client-instantiation.test.ts`.

r1 remediation added:
- architecture: `bifrost-design.md` (Ingress accounting).
- vala-bifrost-redux: `catalog/{mod,bifrost_catalog}.rs`, `tables/{mod,audit/usage_hourly,storage/objects}.rs`, `usage.rs` and `usage/tests.rs`.
- wyrd-server: `components/gateway/{capture,invocation,pg_invocation_tests}.rs`, `components/storage/inventory.rs` (`stage`), `components/usage/service.rs`, `tests/integration/identity_ui_e2e.rs`.
- wyrd-testing: `tests/bifrost/scribe/usage.rs`, `tests/bifrost/forge/partition_expiry.rs`, `tests/bifrost/server/expiration.rs` (TASK-009 assertion narrowed, S05b), and the testing harness `project_usage`.
- wyrd-mcp: the usage tool description and test.
- wyrd-ui: `StackedBars`, the usage page, `src/lib/server/usage.integration.test.ts`, `src/lib/server/auth/onboarding.integration.test.ts`.
- `mise.toml` (`test:identity:ui:suite`).
- Rust SDK `lib.rs` and `tests/integration/usage.rs`; Python `.pyi`, `wyrd.testing` and `tests/integration/test_usage.py`; TS `@wyrd/testing` and `tests/integration/usage.test.ts`.
- Merge resolutions with TASK-009: vala-sql `queries/mod.rs` and `tests/integration/main.rs`, wyrd-spec `examples/gen_schemas.rs`, wyrd-ui `icons.ts` and `settings/(admin)/+layout.svelte`. TS `card-types.ts` was regenerated, not edited.
- Final merge: wyrd-server `mcp/gateway.rs`, `scribe_outbox.rs`; vala-bifrost-redux `tables/audit/mod.rs`; wyrd-mcp `tests/bifrost/mcp/discovery.rs`; Rust SDK `tests/integration/verifier_orchestration.rs`; Python `tests/integration/test_gateway_inference.py`.

### Limits

- Out-of-window completion replay (FIND-TASK-004-1a): a completed-upload record replayed after Scribe's receipt for its batch has been cleaned can count that object's content again. This was rejected by maintainer ruling (implementation-plan.md, proportionality rule, 62ee60139). Idempotency holds within the receipt window.
- Gateway capture inventory rows (FIND-TASK-004-2) are staged unreserved. Under outbox pressure they can be shed, with a log and a count, so that payload's content is not counted. The payload itself is unaffected.
- The read query-count test (FIND-TASK-004-10) counts Oracle queries, cut reads and Iceberg metadata re-reads. It does not count `SqlCatalog::load_table`, which the read path no longer calls.
- No journey runs real compaction and then reads usage; source audit plus the compaction stored-bytes test stand in (S03b).
- Cross-hour splitting is proven in the owner, not the journey (S02a).
- The task file still says spec_revision 2. Revisions 3 and 4 do not touch TASK-004.

## UI performance remediation

Audit: `review/ui-performance-audit/TASK-004.md` (UIPERF-004-1..5). Pre-fix commit `ea8f60ea1`; fix commit `9cf05947b`. The rows above in "Bifrost query audit" for tenant state, the catalog cut, and the object aggregate describe the pre-fix shape, and this section supersedes them. The UI loader, page and BFF already made one backend GET per month and none for Chart/Table, legend or CSV. Every fix is in the server's report path behind `GET /v1/usage`.

| Finding | Status | Fix | Pinning test |
| --- | --- | --- | --- |
| UIPERF-004-1 (blocking) | closed | Migration `20261126004000` adds the definer `vala.bifrost_table_metadata_locations()`. It joins the tenant's authority rows to `iceberg_catalog.iceberg_tables` as a set on that table's primary key, and derives the physical namespace from `wyrd.current_tenant()`. `BifrostCatalog::stored_bytes` reads it in one statement through `olap_catalog::list_table_metadata_locations`. That replaces the registry listing and the Oracle cut, which ran T nested pointer SELECTs and read every unpublished hot file and revision map. A registered table with no pointer is still an error. Live-snapshot accounting and tenant path validation are unchanged. | `vala-sql pg_oracle_membership::…::table_pointers_list_in_one_tenant_scoped_statement` checks: 1 statement for 2 tables and for 14, tenant isolation, a NULL pointer, the definer's privileges, and no scalar pointer call in its body. `scribe usage::a_read_resolves_its_principal_state_and_pointers_once` checks 1 listing per read and at most the two queries' cuts. `usage::a_read_issues_two_queries_whatever_its_range_or_sources` is tightened from at most 3 cuts to at most 2. `forge::managed_rewrite::compaction_publishes_replacements_without_deleting_inputs` checks exact bytes after a rewrite. |
| UIPERF-004-2 (blocking) | closed (r1: physical plan pinned; r2: old-partition object proven) | `ObjectInventory::stored_bytes` reads `bifrost.storage.objects` once. A window over `subject_card_uid` flags rows of deleted Cards. Grouping by path keeps the largest completed size from a row whose Card is not deleted, and drops any path a deletion names. There is no month filter, so old live objects still count. r1 changed no production SQL: the plan showed no repeated scan. | `pg_card_declaration_route::deleted_objects_survive_completion_replay` explains the real `stored_bytes_sql` through the production SYSTEM-authority Oracle path, using test-support `ObjectInventory::explain_stored_bytes`, which issues `EXPLAIN` through `ObjectInventory::query`. It asserts 1 `TableScan: bifrost.storage.objects` in the logical plan. In the physical plan it asserts exactly 1 `UnionExec`, 1 `DataSourceExec` (published files) and 1 `LiveScribeExec: storage.objects` (live rows): one scan in the provider's normal published-plus-live form, under one `WindowAggExec` and one path `AggregateExec`. Result: PASS. The same test asserts exact totals: a Card file and envelope replayed three times count once each; a deleted Card counts 0, including after a late completion; an object with no Card replayed twice counts 11 bytes; after its path is deleted it counts 0. `scribe usage::a_read_resolves_its_principal_state_and_pointers_once` asserts that a 1-hour read and a 366-day read report the same non-zero current storage. The r0 text-only unit test was deleted, because the plan assertion replaces it. r2: the same test records a 29-byte object whose intake `accepted_at` is 120 days ago, flushes Bifrost, and asserts that exactly 1 published `storage.objects` row sits in that old day's partition. It asserts `stored_bytes` is exactly 11 + 29. It reads `GET /v1/usage` for a 30-day window around the old day and a 30-day window ending now, and asserts both report the same `storage.stored_bytes`, at least 40. After the 11-byte path is deleted, it asserts 29 remain. r2 changed no production code. |
| UIPERF-004-3 (blocking) | closed | `UsageReports::read` resolves the SYSTEM principal once, in parallel with the tenant state. It passes the principal to the usage sums and to `ObjectInventory::executed_by`. | `usage::a_read_resolves_its_principal_state_and_pointers_once` checks one SYSTEM SELECT per read, for both the hourly and the 366-day daily read. |
| UIPERF-004-4 (blocking) | closed | `UsageCustody::tenant_state` replaces `freshness`, `stored_horizon` and `earliest_cutoff` with one statement. It reads the backlog aggregate, LEFT JOINs the tenant policy, and computes the cutoff from the declaration's bounding horizons at `statement_timestamp()`. | `pg_usage_custody::…::one_statement_reads_backlog_and_retention_cutoff` checks 1 statement for each case: no policy, a 24-month policy, a policy shorter than the minimum, a deployment horizon, a retained table, and a tenant table with no default. Calendar months are checked against `ExpirationHorizon::cutoff`. `forge partition_expiry::usage_history_keeps_thirteen_months_by_default_and_longer_by_policy` also covers it. |
| UIPERF-004-5 (minor) | closed | Each listing row carries its own binding and pointer, so the per-cut `find` is gone. Work is linear in T. | The listing test matches every table once (14 rows for 14 tables). |

### r2 closure (`review/uiperf-004-r2/TASK-004-R2-old-object-proof.md`)

| Packet row | Test | Assertion | Selector | Result |
| --- | --- | --- | --- | --- |
| UIPERF-004-2; audit:84-86; R1 scenario 2; REQ-016: an old live object stays in current storage across selected months, and removing it fails | `pg_card_declaration_route::deleted_objects_survive_completion_replay` | It records an object with `intake.accepted_at` 120 days ago. After `flush_bifrost`, `published_hot_files_for_test(storage, objects)` shows exactly 1 row in that day's partition. `ObjectInventory::stored_bytes` == 11 + 29 exactly, so removing the old object gives 11 and fails. `GET /v1/usage?granularity=day` returns the same `storage.stored_bytes`, at least 40, for a window around the old day and for the current window. After the sibling path is deleted, 29 remain. | `mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all -E 'test(=pg_card_declaration_route::deleted_objects_survive_completion_replay)'` | PASS |
| UIPERF-004-2; hard rule 2: the plan pins, the one object-total statement, and deletion/replay semantics stay green | `pg_card_declaration_route::deleted_objects_survive_completion_replay` (1 logical `TableScan`; 1 `UnionExec`, 1 `LiveScribeExec`, 1 `DataSourceExec`; replay, Card-deletion and path-deletion totals), plus scribe `usage::a_read_resolves_its_principal_state_and_pointers_once` and `usage::a_read_issues_two_queries_whatever_its_range_or_sources` (per-read statement counts) | Unchanged assertions | the selector above, plus `mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-testing --test scribe -P journey --run-ignored=all -E 'test(/^usage::/)'` | PASS; 7 passed |

Limit: the report windows reuse the tenant's real table bytes, so the Usage check asserts that the two months agree and both hold at least the object bytes. The exact object contribution is asserted on `ObjectInventory::stored_bytes`, which is the summand the report uses.

### Before/after optimization report

Usage page, `/t/{tenant}/settings/usage`. The loader calls `GET /v1/usage` for one month of daily buckets.

| Page / interaction | HTTP requests before -> after | SQL/Bifrost statements before -> after | Sequential waves before -> after | Measured load latency before -> after |
| --- | --- | --- | --- | --- |
| Usage initial load | 1 -> 1 backend GET. A full browser-session navigation stays at 7, because the shell is unchanged. | PG data reads: 7, plus 0–1 cut that runs T nested pointer SELECTs on a miss -> 4. PG wire round trips: about 15 -> 10. Bifrost statements: 2 -> 2. Object-table scans: 3 -> 1. | Before the ingress query could start: 3 sequential state SELECTs, then the principal read -> 1 state SELECT and 1 principal read, in parallel. | median 63.40 ms -> 55.58 ms (-12%) |
| Pick another month | 1 -> 1 page-data request | same as initial load | same as initial load | same route as initial load |
| Chart/Table, legend, CSV export | 0 -> 0 | 0 -> 0 | 0 -> 0 | unchanged |

The before-counts come from the audit's source trace, because the new count tests fail by design on `ea8f60ea1`. The after-counts are what three tests assert: `a_read_resolves_its_principal_state_and_pointers_once`, `one_statement_reads_backlog_and_retention_cutoff` and `table_pointers_list_in_one_tenant_scoped_statement`.

The 4 direct PG data reads after the fix are the accounting start, the tenant state, the SYSTEM principal, and the pointer listing. Cold query-authority work is unchanged. The 10 wire round trips are 3 tenant transactions (state, principal, listing), each an open, a read and a commit, plus the autocommit accounting read.

Latency was measured with a temporary probe test in the scribe journey binary. It was not committed. Setup: `WyrdTestServer::start_bound`, one tenant with 10 registered custom tables of 3 rows each, one projected usage summary, and no objects. The probe made 2 warm-up reads, then timed 5 `Usage::read` calls over 30 days at day granularity, through the HTTP route.
- Runs before: 59.82, 62.48, 63.40, 64.27, 66.34 ms.
- Runs after: 53.59, 55.25, 55.58, 57.96, 59.90 ms.

Both runs used the same seed, the same machine and the same repository Postgres.

### Commands run

All passed.
- `cargo check --locked -p wyrd-server -p vala-sql -p vala-bifrost-redux -p wyrd-testing --tests`.
- `cargo clippy --locked -p vala-sql -p vala-bifrost-redux -p wyrd-server -p wyrd-testing --all-targets --features wyrd-server/test-support -- -D warnings`, plus `mise run fmt` and `mise run codegen:check`.
- `scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p vala-sql --test-threads=1`: 100 passed.
- r1: `mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all -E 'test(=pg_card_declaration_route::deleted_objects_survive_completion_replay)'`: PASS. `mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-testing --test scribe -P journey --run-ignored=all -E 'test(/^usage::/)'`: 7 passed. `cargo clippy --locked -p wyrd-server -p wyrd-testing --all-targets --features wyrd-server/test-support -- -D warnings`: clean. `cargo fmt --all --check`: clean.
- r2: the old-object selector above: PASS. The scribe `usage::` journey lane: 7 passed. `cargo clippy --locked -p wyrd-server --tests --all-features -- -D warnings`: clean. `mise run fmt`: clean.
- `cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all -E 'test(/deleted_objects_survive_completion_replay|usage/)'`: 3 passed, including `identity_ui_e2e::usage_ui_journey`.
- `cargo nextest run --locked -p wyrd-testing --test scribe --test forge -P journey --run-ignored=all -E 'test(/^usage::/) | test(/usage_history_keeps_thirteen_months/)'`: 8 passed.
- `cargo nextest run --locked -p vala-bifrost-redux --test integration --run-ignored=all -E 'test(/compaction_publishes_replacements_without_deleting_inputs/)'`.

No TypeScript or UI file changed, so the ts and ui checks and the browser journeys were not rerun.

Managed-column ruling: no query applies. The object aggregate already partitions on the managed `subject_card_uid` column. The ingress sum filters only `meter_version` and the `hour_start` range, and groups by `source`. No query rebuilds Service, version, environment or Card membership through joins or attribute maps.
