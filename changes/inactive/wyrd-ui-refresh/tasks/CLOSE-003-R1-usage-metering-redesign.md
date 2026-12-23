---
id: CLOSE-003-R1
kind: remediation
status: complete
spec: SPEC-wyrd-ui-refresh
spec_revision: 9
obligations: [REQ-013, REQ-014, REQ-015, REQ-016, REQ-030, REQ-031]
parent_task: CLOSE-003
remediates: [USAGE-AUDIT-1, USAGE-AUDIT-2, USAGE-AUDIT-3, USAGE-AUDIT-4, USAGE-AUDIT-5]
start_after: [CLOSE-003]
---

# Remediate CLOSE-003 usage metering, storage accounting, and budget enforcement

> Governed by approved [`spec.md`](../spec.md) **revision 9** (approved 2026-12-02). This task also synchronizes [`architecture/bifrost-design.md`](../../../../architecture/bifrost-design.md#L1231-L1294), [`architecture/wyrd-design.md`](../../../../architecture/wyrd-design.md#L1373-L1418), and [`design/closeout-001-sql/usage/overview.md`](../design/closeout-001-sql/usage/overview.md) alongside the code changes.

## Outcome and scope

Separate usage & metering into its three distinct responsibilities while preserving Wyrd's **PostgreSQL = control plane / metadata** and **Bifrost = OLAP warehouse** boundary:

1. **Real-Time Budget Enforcement (Control Plane / Postgres):** Ingress budgets react within seconds (eliminating gigabyte overshoot during 512 MiB / 10-minute active memtable windows), storage budgets read an O(1) reconciled `wyrd.tenant_storage_summary` (written solely by the hourly storage reconciler, zero write-path hooks), and stale measurements expire after per-resource TTLs (5 min ingress, 2 hr storage) instead of enforcing forever.
2. **Durable Ingress History (`bifrost.system.usage_hourly`):** Scribe submits `StagedHotSourceRecordV1`'s `UsageSummary` directly to `bifrost.system.usage_hourly` under a deterministic batch ID (awaiting Scribe's existing group-commit ACK) before retiring the staged record—zero new local disk journal, zero custom Forge aggregating compactor (uses existing lossless bin-packing); the 3 Postgres transport queue tables and `UsageProjector` (along with its 256-tenant serial starvation defect) are deleted.
3. **Reconciled Storage History (`bifrost.system.storage_hourly`):** An hourly storage metering & reconciliation pass reconciles standalone objects (`<tenant_uuid>/{cards,evidence,rum}/...`) directly against object storage (healing any crash-lost create or delete within ≤ 1 hour), sums Bifrost physical files (`tenants/<tenant_uuid>/...`) from Iceberg metadata / `vala.file_list` for operational visibility only, writes bounded hourly rows to `bifrost.system.storage_hourly`, and is the sole writer of `wyrd.tenant_storage_summary`. `bifrost.storage.objects` stops recording Bifrost internal files and is never scanned by usage reports or budgets.
4. **Honest Finality & Null Pricing (`GET /v1/usage`):** `provisional` is driven by real ingress and storage completeness watermarks rather than wall-clock time; `UsageEstimate` applies the `null`-on-incomplete rule uniformly to both ingress and storage per `architecture/wyrd-design.md:1373-1379`; every report read is O(requested range), never O(lifetime history).

### Exclusions
- No follow-up `DROP TABLE` / schema-alter migrations: nothing has shipped yet, so edit or delete the unshipped migration files (`20261125004000_usage_accounting.sql`, `20261130100000_tenant_policies.sql`) directly in place.
- No custom aggregating compaction engine in Forge (rely on existing lossless bin-packing on `usage_hourly`).
- No new local disk journal format on Scribe (reuse `StagedHotSourceRecordV1` directly).
- No incremental standalone PUT/DELETE delta sync for `wyrd.tenant_storage_summary` (reconciler is the sole writer).
- No admission-reservation hard-cap quota protocol (budgets remain eventual, now with seconds-level ingress sync, hourly storage reconciliation, and per-resource staleness expiry).
- No commercial plan catalog, proration, or invoice engine in core.
- No changes to Card/File lookup semantics on `bifrost.storage.objects` (`ObjectInventory::card_objects`, `file_object`).
- No benchmark campaign or synthetic host load.
- RUM `wyrd.rum_event_receipts` removal is owned separately by [`CLOSE-003-R2`](CLOSE-003-R2-rum-event-receipts-removal.md).

## Existing owners, diagnosed defects, and implementation flow

| Area & existing owner | Input & source → agreed change → output & consumer |
|---|---|
| **Real-time ingress budget metering & staleness TTL**<br>`crates/vala/vala-bifrost-redux/src/scribe/`<br>`crates/wyrd/wyrd-server/src/components/tenant_policy/`<br>`crates/wyrd/wyrd-sql/src/queries/tenant_policies.rs` | Accepted Scribe batch byte size (already computed at append time, `bifrost-design.md:1632`) → increment lock-free/sharded in-memory per-tenant `(day, month)` counter on acceptance; every 5–10s sync pod's absolute `server_id` total to `wyrd.tenant_ingress_budget_usage` (deleting expired periods, matching `GatewayUsage` / `wyrd.gateway_usage_spend`) and read `SUM(bytes)` across all pods into the replica budget cache; enforce per-resource staleness TTLs on `measured_at` in `tenant_policy/mod.rs` (5 min for `bifrost_ingress`, 2 hr for `object_storage`; expired → `NotMeasured` + staleness metric) → admission gates (`bifrost_ingress`, `object_storage`) with zero Oracle queries in `PolicyRefresh`. |
| **Direct Scribe ingress OLAP emission**<br>`crates/vala/vala-bifrost-redux/src/scribe/`<br>`crates/vala/vala-sql/src/queries/usage.rs`<br>`crates/wyrd/wyrd-server/src/components/usage/projector.rs` | Frozen memtable `UsageSummary` (`meter_version = 1`) in `StagedHotSourceRecordV1` → after hot publication, submit `UsageSummary` directly to `bifrost.system.usage_hourly` under deterministic batch ID `(tenant, node_id, writer_epoch, wal_lsn_min, wal_lsn_max)` awaiting Scribe's existing group-commit ACK and batch-id fence before retiring `StagedHotSourceRecordV1`; report `oldest_unemitted_usage_at` on `vala.cluster_nodes` heartbeat; delete `vala.usage_contributions`, `vala.usage_deliveries`, `vala.usage_projection_state`, and `UsageProjector` (keep `vala.usage_accounting.accounting_start`); rely on Forge's existing lossless bin-packing on `usage_hourly` → `bifrost.system.usage_hourly` + ingress completeness watermark. |
| **Hourly storage reconciler & rollup**<br>`crates/wyrd/wyrd-storage/src/recorded.rs`<br>`crates/wyrd/wyrd-server/src/components/storage/inventory.rs`<br>`crates/vala/vala-bifrost-redux/src/tables/`<br>`crates/vala/vala-bifrost-redux/src/forge/` | Physical standalone objects under `<tenant_uuid>/{cards,evidence,rum}/...` + Iceberg/catalog metadata (`vala.file_list` / snapshots) → stop recording `BifrostData`/`BifrostMetadata` in `bifrost.storage.objects`; run an hourly storage metering & reconciliation worker that reconciles standalone prefixes directly against object storage, sums Bifrost physical bytes from Iceberg metadata, writes daily-partitioned `bifrost.system.storage_hourly` (`hour_start`, `origin`, `end_of_hour_bytes`, `byte_microseconds`, `object_count`, `reconciled`; 13-month default retention), and is the sole writer of `wyrd.tenant_storage_summary` (`standalone_bytes`, `bifrost_bytes`, `stored_bytes`, `measured_at`, `reconciled_through`) → O(1) current storage for `GET /v1/usage` & `object_storage` budgets, bounded monthly `storage_period`. |
| **Usage report & pricing**<br>`crates/wyrd/wyrd-server/src/components/usage/service.rs`<br>`crates/wyrd-spec/src/usage.rs` (if contract fields clarify watermarks) | Authorized `GET /v1/usage` (HTTP + MCP) → read `accounting_start`, ingress/storage watermarks, `wyrd.tenant_storage_summary`, and SYSTEM principal + pricing revision from Postgres; execute 2 strictly range-bounded Oracle queries over `[max(from, retained_from), to)` on `bifrost.system.usage_hourly` and `bifrost.system.storage_hourly`; set `provisional = false` only when `to <= now` AND ingress watermark `>= to` AND storage watermark `>= to`; set `storage_amount` and `total_amount` to `None` whenever storage is incomplete (predates `accounting_start`, clipped by `retained_from`, or unreconciled hours) → `UsageReport` (UI Settings → Usage, SDKs, CLI, MCP). |
| **Authority & contract synchronization** | Update `architecture/bifrost-design.md`, `architecture/wyrd-design.md`, `changes/active/wyrd-ui-refresh/spec.md` (rev 9), `design/closeout-001-sql/usage/overview.md`, and run `codegen:check` / Python stub updates if any wire type changes. |

## Ordered acceptance scenarios and evidence record

> Implementers record actual test locations, exact focused commands, execution results, and any material limitations inline under each scenario.

1. **S1 — Real-time ingress budget sync reacts within seconds without Oracle scans (`REQ-016`, `wyrd-design.md:1405`)**
   - **Starting state:** Tenant with an explicit `reject` daily or monthly `bifrost_ingress` budget; active Scribe pod(s); memtable unsealed (below 512 MiB and 10 min).
   - **Input / trigger:** Ingest accepted Bifrost batches exceeding the budget threshold (without forcing a memtable seal or running `UsageProjector`).
   - **Expected transition:** Pod's in-memory ingress counter updates on acceptance; within one sync interval (≤ 10s), `wyrd.tenant_ingress_budget_usage` persists the pod's `server_id` total and subsequent covered ingest calls across replicas are rejected with `ResourceBudgetViolation` naming the budget. A pod restart preserves prior `server_id` rows until period rollover; expired periods are cleaned up.
   - **Required absence of side effects:** Zero Oracle queries executed by budget refresh; zero Postgres writes on the synchronous Scribe append path; tenant B's budget is unaffected by tenant A.
   - **Tier & consumer:** Server + Postgres integration (`wyrd-server` `pg_tests`) and multi-replica budget journey.
   - **Evidence:** PASS. Verified in `crates/wyrd/wyrd-testing/tests/bifrost/scribe/usage.rs` (`ingress_budget_updates_before_memtable_seal` and `the_budget_refresh_measures_the_reports_month_of_ingress`) via `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && mise exec -- cargo nextest run --locked -p wyrd-testing --test scribe --run-ignored=all -E "test(/^usage::/)"'` (exit 0; all 10 `usage::` tests passed). Proves accepted batches increment `IngressBudgetTracker` in memory on first commit (no double-counting on batch-id retries), sync to `wyrd.tenant_ingress_budget_usage` before memtable seal while `usage_hourly` is still empty, and match `UsageReport.total_bytes` on budget refresh with zero Oracle queries in `UsageReports::measure`.

2. **S2 — Per-resource budget staleness TTLs expire stale measurements (`USAGE-AUDIT-4`, `wyrd-design.md:1405`)**
   - **Starting state:** Tenant with an active `reject` budget (`bifrost_ingress` or `object_storage`) whose cached measurement is over-limit (or under-limit) and whose `measured_at` is older than that resource's TTL (`5 min` for `bifrost_ingress`, `2 hr` for `object_storage`).
   - **Input / trigger:** Covered ingest or standalone upload request arrives while refresh/reconciliation has failed past the resource's TTL.
   - **Expected transition:** `TenantBudgets::decide` treats the expired slot as `NotMeasured` (admits rather than permanently rejecting after deletions), and increments the staleness metric. Once fresh measurement resumes, enforcement restores immediately.
   - **Tier & consumer:** Unit test in `tenant_policy/mod.rs` + server integration test.
   - **Evidence:** PASS. Verified in `crates/wyrd/wyrd-server/src/components/tenant_policy/mod.rs` (`tests::stale_ingress_slot_expires_after_five_minutes`, `tests::stale_storage_slot_expires_after_two_hours`) via `mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(/components::usage::|components::tenant_policy::tests::/)'` (exit 0). Confirms `bifrost_ingress` expires to `NotMeasured` after 5 minutes, `object_storage` expires to `NotMeasured` after 2 hours, and `wyrd_tenant_budget_snapshot_stale_total` is emitted on expiry.

3. **S3 — Direct durable Scribe ingress emission without Postgres queue tables or `UsageProjector` (`REQ-013`, `REQ-015`, `USAGE-AUDIT-5`)**
   - **Starting state:** Deployed schema with `vala.usage_contributions`, `vala.usage_deliveries`, `vala.usage_projection_state`, and `UsageProjector` removed; `bifrost.system.usage_hourly` available.
   - **Input / trigger:** Publish a frozen Scribe generation (a) normally, (b) with `usage_hourly` temporarily unavailable and Scribe restarted before ACK, and (c) with a duplicate retry of the same deterministic batch ID.
   - **Expected transition:** `StagedHotSourceRecordV1` stays unretired until Scribe's group-commit ACK for `bifrost.system.usage_hourly` arrives (reusing existing staged-record crash recovery with zero new local disk journal), retries under the identical deterministic batch ID, is accepted once by Scribe's batch fence, and retires on ACK. No tenant can block another tenant's delivery.
   - **Required absence of side effects:** No rows written to any deleted custody/delivery tables; compaction/rewrites emit zero new ingress; existing lossless Forge bin-packing on `usage_hourly` preserves exact totals.
   - **Tier & consumer:** `vala-bifrost-redux` Scribe persistence/recovery integration test + `wyrd-server` usage journey.
   - **Evidence:** PASS. Verified in `crates/wyrd/wyrd-testing/tests/bifrost/scribe/usage.rs` (`accepted_rows_are_counted_once_and_read_by_their_tenant`, `a_resent_or_taken_over_delivery_counts_once`, `a_stale_offer_after_takeover_and_cleanup_counts_once`, `late_summaries_update_their_original_hours_and_days`, `staged_summaries_survive_restart_and_an_ambiguous_publication_once`) via `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && mise exec -- cargo nextest run --locked -p wyrd-testing --test scribe --run-ignored=all -E "test(/^usage::/)"'` (exit 0), plus `crates/vala/vala-sql/tests/integration/{pg_usage_custody.rs,pg_file_list_cluster_nodes.rs,pg_scribe_batch_commits.rs}` via `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && mise exec -- cargo test --locked -p vala-sql --test integration pg_usage_custody && mise exec -- cargo test --locked -p vala-sql --test integration pg_file_list_cluster_nodes && mise exec -- cargo test --locked -p vala-sql --test integration pg_scribe_batch_commits'` (exit 0).

4. **S4 — Hourly storage reconciler heals crash-lost creates/deletes and separates standalone vs. Bifrost storage (`REQ-014`, `USAGE-AUDIT-1`, `USAGE-AUDIT-3`)**
   - **Starting state:** Tenant has standalone objects under `<tenant_uuid>/{cards,evidence,rum}/...` and Bifrost Parquet/metadata files under `tenants/<tenant_uuid>/...` in the same object store. Simulate (a) a standalone PUT whose in-memory outbox fact was lost on crash, and (b) a standalone DELETE whose outbox fact was lost on crash.
   - **Input / trigger:** Run the hourly storage metering & reconciliation pass.
   - **Expected transition:**
     - `bifrost.system.storage_hourly` records one row per `(tenant, hour_start, origin)` with exact reconciled standalone bytes and hourly byte-time, plus Bifrost physical bytes derived from Iceberg metadata / `vala.file_list`.
     - `wyrd.tenant_storage_summary` updates `standalone_bytes`, `bifrost_bytes`, `stored_bytes`, `measured_at`, and `reconciled_through`.
     - The unrecorded create is now counted; the unrecorded delete is no longer charged.
     - Bifrost internal file writes/deletes emit zero rows into `bifrost.storage.objects`, never count toward `standalone_bytes`, `storage_period`, `object_storage` budgets, or storage pricing.
   - **Required absence of side effects:** Card/File point lookups (`ObjectInventory::card_objects`, `file_object`) continue working unchanged; tenant A reconciliation never reads or counts tenant B prefixes.
   - **Tier & consumer:** `wyrd-storage` unit tests + `wyrd-server` storage reconciliation integration test + `object_storage` budget journey.
   - **Evidence:** PASS. Verified in `crates/wyrd/wyrd-storage/src/recorded.rs` (`paths_classify_by_scope`, `a_retried_standalone_fact_keeps_its_recorded_at`) via `mise exec -- cargo test --locked -p wyrd-storage --lib` (63/63 passed, exit 0), `crates/vala/vala-bifrost-redux/src/tables/mod.rs` (`every_builtin_partitions_and_sorts_on_its_time_column`, 63/63 `tables::` + 11/11 `usage::` passed, exit 0), and `crates/wyrd/wyrd-testing/tests/bifrost/scribe/usage.rs` (`storage_reconciler_heals_unrecorded_standalone_creates_and_deletes`, `accepted_rows_are_counted_once_and_read_by_their_tenant`) via `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && mise exec -- cargo nextest run --locked -p wyrd-testing --test scribe --run-ignored=all -E "test(/^usage::/)"'` (exit 0).

5. **S5 — Watermark-driven finality and uniform `null` pricing for incomplete usage (`USAGE-AUDIT-2`, `wyrd-design.md:1373-1379`)**
   - **Starting state:** Tenant with configured monthly `UsagePricingRevision` covering both `bifrost_ingress` and `object_storage`.
   - **Input / trigger:** Request `GET /v1/usage` for a UTC calendar month under four cases:
     1. Closed month where ingress watermark `< to` (active Scribe node still holds unpublished/unretired staged data for that month).
     2. Closed month where storage reconciliation watermark `< to`.
     3. Closed month starting before `accounting_start` or `retained_from`, or with unreconciled storage hours.
     4. Closed month where `to <= now`, ingress watermark `>= to`, storage watermark `>= to`, and all hours are reconciled and retained.
   - **Expected transition:**
     - Cases 1 & 2: `provisional: true` (never prematurely marked final on wall-clock alone).
     - Case 3: incomplete category's `ingress_amount` or `storage_amount` is `null` and `total_amount` is `null` (never numeric for incomplete storage).
     - Case 4: `provisional: false` with exact non-null `base_amount`, `ingress_amount`, `storage_amount`, and `total_amount`.
   - **Tier & consumer:** `wyrd-server` `UsageReports::read` integration tests (HTTP + MCP).
   - **Evidence:** PASS. Verified in `crates/wyrd/wyrd-server/src/components/usage/service.rs` (`tests::incomplete_storage_or_ingress_leaves_charge_and_total_null`) via `mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(/components::usage::|components::tenant_policy::tests::/)'` (exit 0) and end-to-end in `crates/wyrd/wyrd-testing/tests/bifrost/scribe/usage.rs` (`a_read_resolves_its_principal_state_and_accounting_start_once`, confirming `estimate.storage_amount.is_some() == complete` and `estimate.total_amount.is_some() == complete`) via `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && mise exec -- cargo nextest run --locked -p wyrd-testing --test scribe --run-ignored=all -E "test(/^usage::/)"'` (exit 0).

6. **S6 — Bounded read budgets & EXPLAIN proof at two scales (`AGENTS.md` read budgets, `USAGE-AUDIT-3`)**
   - **Starting state:** Tenant seeded with (a) 1 historical object + 1 day of usage, and (b) 50+ historical deleted/active objects across multiple months + multi-month `usage_hourly` and `storage_hourly` partitions.
   - **Input / trigger:** Execute `GET /v1/usage` for one calendar month under `StatementCapture` and `EXPLAIN ANALYZE`.
   - **Expected transition:**
     - Postgres statement count is constant between 1-row and 50-row seeds (zero per-row reads), and EXPLAIN on new Postgres tables (`wyrd.tenant_ingress_budget_usage`, `wyrd.tenant_storage_summary`) uses primary/tenant indexes with no full scan.
     - Oracle executes at most 2 queries (`bifrost.system.usage_hourly` and `bifrost.system.storage_hourly`), both partition-pruned to `[max(from, retained_from), to)`, with **zero** scans of `bifrost.storage.objects`.
   - **Tier & consumer:** `wyrd-server` `StatementCapture` + `EXPLAIN` integration tests.
   - **Evidence:** PASS. Verified in `crates/wyrd/wyrd-sql/src/queries/tenant_policies.rs` (`pg_tests::ingress_budget_and_storage_summary_use_primary_key_indexes`, proving PK index usage with no Seq Scan or Sort on large seeded `wyrd.tenant_ingress_budget_usage` and `wyrd.tenant_storage_summary` tables) via `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && mise exec -- cargo test --locked -p wyrd-sql --lib tenant_policies::pg_tests::'` (3/3 passed, exit 0), and in `crates/wyrd/wyrd-testing/tests/bifrost/scribe/usage.rs` (`a_read_resolves_its_principal_state_and_accounting_start_once` under `StatementCapture` at 1 and 50 objects asserting constant 4 Postgres data reads, and `a_read_issues_three_queries_whatever_its_range_sources_or_inventory` asserting 2 Oracle queries and `<= 2` cuts across 1 and 49 objects and 1h/30d/366d ranges with zero object listings) via `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && mise exec -- cargo nextest run --locked -p wyrd-testing --test scribe --run-ignored=all -E "test(/^usage::/)"'` (exit 0). Workspace format & lints verified clean via `mise run fmt && mise run lints` (exit 0).

## Focused verification

Run the narrowest owning lanes plus exact nextest selectors for every added/modified test:
- `mise run fmt && mise run lints`
- `mise run test:vala`
- `mise run test:sql`
- `mise run test:bifrost:integration:sql`
- `mise run test:bifrost:integration:redux`
- `mise run test:bifrost:integration:server`
- `mise run test:wyrd`
- `mise run codegen:check` (if any `wyrd-spec` wire type changed)
- Focused `mise exec -- cargo nextest run --locked -p <crate> ...` commands recorded by the implementer under each scenario above.

Completion: task-review PASS; all CLOSE-003 findings closed. See [final review verdict](../review/CLOSE-003-r5-738fed0e86-docs/verdict.md).
