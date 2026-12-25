---
id: TASK-026
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [BILL-1, BILL-2, STORE-1, DATA-1, AC-6, READ-3]
depends_on: [TASK-004]
---

# Reconcile accepted ingress and storage lifetimes

Keep physical effects and coverage in recorded storage, accepted deliveries in Scribe and the report in `UsageReports`. Supply measured capacity, acceptance times, coverage and a bounded overview summary. Keep subscription logic out of collection.

**[Focused proof](README.md#focused-checks)** — Use `wyrd-server-analytics` arithmetic checks, focused `scribe/usage` and the Identity usage browser case. Restore actual Chromium with the shared launcher. Retain [recovery observations](../acceptance.md#r--corrections-after-review-01) until the real restart and unaffected-tenant checks pass.

## Acceptance

1. **BILL-1** — Observe create, resize and confirmed deletion through the hourly writer and report. Sixty GiB for one minute is one GiB-hour. Check both tenants, coverage including idle origins, missing facts, coherent corrections, calendar denominators and retention. Keep current capacity distinct.

2. **BILL-1, STORE-1** — Replay after restart and lose an acknowledgement without restart separately. Count identical independent deliveries twice at original acceptance times. During outage prove the other tenant still publishes. No charge for compaction, internal reads or cleanup.

3. **BILL-2, READ-3** — Compare source bytes, priced and unpriced amounts, provisional, incomplete, denied and measured-zero states on actual reads. Preserve supported client projections. Use four report metadata reads and at most two pruned aggregates. Local charts and exports issue no reads. Supply the narrower summary to 025.

## Execution evidence

Base `576cc7bd400311849399010beb42a27482bddd1a`. The first candidate was `c2686661d961a7b68248a697e1d1555381b9dcec`. Its review asked for nine fixes, made in `c57f9b27df0d93fb98bff92418d9b3a3d3e46266`. A second review closed five of them and asked for more on FIND-026-03, 04, 06 and 09, made in `0014ca3477bccd43e75d2bbcced377ff53442b50`, `501782b8eb3601239b6617c0654e0d05de665710` and `5cf4ff9b678588d9b1a12f7bb910f8cbc9a676e9`. Each command below ran on that last commit, clean. A third review left only FIND-026-09 open. `21baad81b923be07c61ac38800fbef28394ace22` closes it and changes only `usage.integration.test.ts`, so only `ui:check` and the Chromium usage journey ran again, and both passed. The journey ran on that commit, clean. The commit that adds this sentence changes only this file.

### What changed

- **Storage lifetimes.** Each server registers as a storage producer before it changes an object, and reports how far its recorded effects are complete. The hourly worker integrates confirmed creates, resizes and deletes. It publishes a UTC hour only when every producer covers it and its effects have a provable order.
- **Corrections.** Each publication is a whole-hour revision with every origin. The report reads the highest revision and its proof in one statement, and charges only when every due hour is proven. A late fact reopens its own hour onwards. A lost server or effects with no provable order end coverage until a new listing sets a baseline.
- **Migration.** `20261204100000_storage_coverage.sql` adds `wyrd.storage_coverage`, which leads with `data_tenant_id`, and `wyrd.storage_producers`, which holds server incarnations and no tenant data. Both force RLS.
- **Contract.** `UsageReport.storage` is null before the first measurement. `storage_period.complete` separates a measured zero from an unknown. `GET /v1/tenants/{tenantKey}/usage/summary` returns `UsageSummary` for 025.
- **Console.** Settings → Usage reads one report per month. Chart, table, legend and CSV export use the report already read.

### Acceptance

| Criterion | Proof |
|---|---|
| 1. 60 GiB for one minute costs $0.01. Both tenants, idle zero, late correction and ambiguous order are checked | `scribe usage::storage_minutes_are_charged_exactly_corrected_whole_or_withheld` |
| 1. Month denominators of 28, 29, 30 and 31 days | `wyrd-server-analytics` lib `console_storage_minute` |
| 1. Create, resize and delete through the server's storage | `usage::console_storage_lifetime` |
| 1. Capacity distinct from history | `usage::console_capacity_is_not_history` |
| 1. Partial or conflicting revisions, open hours | `usage::late_effects_replace_whole_hours_and_partial_revisions_are_unproven` |
| 1. A degraded report read or a permanent gap is never charged | `wyrd-server-analytics` lib `storage_time_is_complete_only_when_every_due_hour_was_read_whole` |
| 1. Restart, then a lost server | `usage::storage_history_survives_restart_and_stops_at_a_lost_server` |
| 1. Retention: 13 calendar months declared, a day from 12 months ago read exactly | `usage::a_year_old_storage_day_is_retained_and_read_exactly` |
| 1. Coverage fences, gaps and RLS | `wyrd-sql` `pg_storage_coverage::pg_tests::*` |
| 2. Replay after restart | `usage::staged_summaries_survive_restart_and_an_ambiguous_publication_once` |
| 2. Lost acknowledgement without restart. Identical deliveries in one hour count twice, each at its own acceptance time | `usage::console_ambiguous_publication` |
| 2. The other tenant publishes during one tenant's outage, then the blocked usage counts once after recovery | `usage::pending_usage_keeps_boundary_period_provisional_and_recovers_from_usage_outage` |
| 2. No charge for compaction, internal reads or cleanup | `forge live_rewrite::property_less_public_table_is_compacted_by_default`, `gateway operations::a_captured_speech_answer_is_standalone_storage_not_ingress` |
| 3. Four metadata reads per report and three per summary, at 1 and 50 objects | `usage::a_read_resolves_its_principal_state_and_accounting_start_once` |
| 3. Two aggregates at most, whatever the range or inventory | `usage::a_read_issues_two_queries_whatever_its_range_sources_or_inventory` |
| 3. Both aggregates open only the files in range (executed plan) | `usage::late_summaries_update_their_original_hours_and_days` |
| 3. Client projections | Rust, Python, TypeScript and MCP usage journeys |
| 3. Priced, incomplete, denied, unavailable and zero-read local actions | Chromium cases below |

The first three rows of criterion 2 close the recovery observations in [Corrections after review 01](../acceptance.md#r--corrections-after-review-01).

### Review findings closed

| Finding | Fix at the owner | Proof |
|---|---|---|
| FIND-026-01 | Usage rows carry `accepted_at` to the microsecond through the memtable, staging, replay and publication. Hours are computed only when a report is read | `usage::console_ambiguous_publication` and `usage::staged_summaries_survive_restart_and_an_ambiguous_publication_once` accept identical rows at :10 and :50 of one hour |
| FIND-026-02 | A mutation with an unknown outcome stays a gap. A later HEAD no longer settles it | `wyrd-storage` lib `a_lost_reply_is_a_gap_whatever_happened_to_the_object_since` |
| FIND-026-03 | An effect is identified by backend and path. Each records which recorder saw it and when it was issued. Two disagreeing effects are ordered only when the second was provably issued after the first was confirmed, allowing for clock difference between servers. Otherwise their hours are withheld, including hours already published. Arrival order is no longer used. A completed upload takes both instants from its database session, so a retry on any server records the identical fact | `usage::a_write_answered_after_another_replicas_deletion_is_never_charged` applies a write, then another replica's deletion, and confirms the write last; `usage::an_unproven_order_across_two_passes_withdraws_the_earlier_hour`; `wyrd-server-registry` lib `effects_without_a_provable_order_are_ambiguous`, `a_conflict_across_the_opening_boundary_is_ambiguous`, `one_path_on_two_backends_is_two_objects`, `effects_keep_their_backend_and_every_unsettled_state`; `wyrd-storage` lib `a_completion_replayed_by_another_server_is_the_identical_fact`; `pg_card_declaration_route` `completed_objects_use_one_inventory` and `card_reconciler_recovers_after_storage_retry` for the retried completion |
| FIND-026-04 | The report reads capacity and live coverage in one statement. Revisions fence publication, and measurement time fences capacity. A baseline starts only from the revision and the gap its pass withdrew, so a gap widened meanwhile stays until its own hours are withdrawn | `usage::a_gap_widened_during_a_withdrawal_withdraws_its_own_hours_first`; `usage::reported_storage_follows_corrections_whatever_else_fails`; `pg_storage_coverage` `a_report_reads_the_proof_as_it_stands_and_the_newest_capacity` |
| FIND-026-05 | `StorageHourlyTable::latest_hours_sql` is the only definition of a whole hour. The report and the worker both use it | `bifrost-storage` lib `an_hour_is_its_highest_revision_only_when_that_is_whole`; `usage::late_effects_replace_whole_hours_and_partial_revisions_are_unproven` |
| FIND-026-06 | A report runs one wave of four metadata reads, then one wave of two aggregates. A summary runs one wave of three reads, then one aggregate | `usage::a_reports_metadata_and_aggregates_each_run_as_one_wave` holds each wave at locks, and leaves a report both before dispatch (no submission) and while an aggregate is held in an object read (Oracle then runs no query and holds no memory, with the read still held); `usage::a_read_resolves_its_principal_state_and_accounting_start_once` for submissions at 1 and 50 objects; `usage::late_summaries_update_their_original_hours_and_days` for pruning; `pg_tenant_policies` for the seeded plan |
| FIND-026-07 | The metering journeys are no longer ignored. The default profile gives them the PostgreSQL fixture group | `cargo nextest list -p wyrd-testing -E 'binary(scribe) & test(/^usage::/)'` lists them without `--run-ignored`, and they ran without it |
| FIND-026-08 | The generated browser contract marks the byte and count fields as exact. The shared transport parses them exactly, and only chart coordinates become floating point | Chromium `available: bytes past 2^53 stay exact in the totals, the table and the export` |
| FIND-026-09 | The browser cases record product and external requests until they settle, and assert the ceilings. That includes unavailable accounting (one attempt and two retries) and another workspace's page: its own load, its session, its sign-in page and that page's sign-in methods. Page loads are listed exactly, and no request may leave the origin. A temporary detour through another origin that returned to the same page failed the case. Keyboard, focus and clipping are checked at 1440, 1280, 820 and 390 pixels | Chromium cases for rows 75, 124 and 139, and the 1280 comparison below |

The storage producer no longer holds its lock across a PostgreSQL call.

The two new journeys, the withdrawn-hour journey and the summary wave were each run with their fix removed, and each failed.

### Closed Usage browser transfers

`acceptance.md` rows 75, 124 and 139 of `app/lib/server/usage.integration.test.ts` now run in `tests/usage.integration.test.ts` under the same titles, through the shared launcher from `identity_ui_e2e::usage_ui_journey`.

### Commands

```sh
mise run ui:build:spa
mise run fmt:check
mise run check:deps
mise run check:tenant-isolation
mise run ui:check
mise run codegen:check
git diff --check 576cc7bd400311849399010beb42a27482bddd1a HEAD
mise exec -- cargo clippy --locked -p wyrd-spec -p wyrd-sql -p wyrd-storage -p bifrost-storage -p wyrd-server-registry -p wyrd-server-analytics -p wyrd-server-mcp -p wyrd-server-outbox -p wyrd-server-auth -p bifrost-ingest -p wyrd-server -p wyrd-testing -p wyrd-ai -p wyrd-cli -p bifrost-oracle --all-targets -- -D warnings
mise run dev:journey -- scribe 'test(/^usage::console_/)'
flock /tmp/wyrd-identity-providers.lock env WYRD_UI_FILTER='^(available|unavailable): ' mise run test:identity:ui
```

The `wyrd-spec`, `wyrd-storage`, `wyrd-server-registry`, `wyrd-server-analytics`, `wyrd-server-outbox`, `wyrd-server-auth`, `bifrost-storage`, `bifrost-ingest` and `wyrd-server` library tests ran with `cargo nextest run --locked --lib`. The selection covered every non-PostgreSQL test in the storage, registry, analytics, outbox and Bifrost crates, plus the tenant policy, usage and SPA host tests in the other three: 1,064 passed. They need the test PostgreSQL, because some `bifrost-ingest` library tests use its fixture.

The metering journeys ran in the normal lane's profile inside `scripts/postgres/with-test-postgres.sh`, with no ignored-test option: `cargo nextest run --locked -p wyrd-testing --test scribe -E 'test(/^usage::/)'`, 26 passed. The same command with `list` finds the same 26.

The other PostgreSQL journeys ran inside `scripts/postgres/with-test-postgres.sh` after `mise run db:migrate:all:inner`, with `--run-ignored=all --no-tests=fail`:

| Package and target | Filter |
|---|---|
| `wyrd-sql --test integration` | `test(/^pg_storage_coverage::\|^pg_tenant_policies::/)` |
| `bifrost-storage --features test-support --lib` | `test(/production_pin_tests::/)` |
| `wyrd-storage --test integration` | `test(/^pg_sweeper::/)` |
| `wyrd-testing --test forge` | `test(/partition_expiry\|property_less_public_table_is_compacted_by_default/)` |
| `wyrd-testing --test server_registry` | `test(/storage\|reconcil\|inventory\|replay/)` |
| `wyrd-testing --test server_verification` | `test(/exhausted_object_capacity_refuses/)` |
| `wyrd-testing --test gateway` | `test(/a_captured_speech_answer/)` |
| `wyrd-testing --test server_platform` | `test(/platform_admin_e2e::tenant_policy::/)` |
| `wyrd-testing --test server_transport` | `test(/pg_openapi_contract::/)` |
| `wyrd-cli --test cli` | `test(/card_lifecycle_cli_journey/)` |
| `wyrd-mcp` | `test(/an_agent_reads_its_tenant_usage/)` |
| `wyrd-ai --test integration` | `test(/accepted_events_and_source_maps_count_once/)` |
| Python SDK | `pytest tests/integration/test_usage.py` |
| TypeScript SDK | `vitest run tests/integration/usage.test.ts` |

### Visual comparison

Compared at 1440, 1280, 820 and 390 pixels, light and dark, with `design/new_style/usage/{c,dark,narrow,table}.png`. For 1280 the study page itself was rendered at that width: both show one column with the four figures in pairs below the tables. Differences:

- Source colours use theme tokens, so Gateway is mauve instead of pink.
- Axis labels carry their unit, and byte totals show one decimal.
- Settings lists only the sections that exist.
- Charges show amounts, with no plan name or included allowance, because plans are outside collection.

### Limits

- The month in which coverage starts has no storage charge. A crash or an ambiguous storage outcome also withholds that month's storage charge, for every tenant after a crash.
- Servers on an older version do not register as producers. Coverage is trustworthy only once every replica runs this version.
- A closed month with an unproven hour stays provisional, because the architecture makes a range final only with continuous proven coverage. The TypeScript usage journey expected `provisional: false` for a month older than retention, so its expectation is corrected.
- `storage_hourly` gains a `revision` column and `usage_hourly` replaces its hour with `accepted_at`, so a pre-release warehouse and staged data must be rebuilt. `bifrost.storage.objects` gains `recorder_id` and `began_at`, which needs the same rebuild.
- If one server writes an object and another deletes or replaces it within four seconds, their order cannot be proven. The same holds for an upload deleted within four seconds of its completion on any server, since the database's clock stamps the completion. That month's storage charge is withheld for the workspace.
- A tenant whose recorded objects remain on another backend cannot start a new baseline, because this server cannot list them.
- The TypeScript SDK still types these counts as `number`. Only the browser contract admits `bigint`.
- Setting a baseline holds one tenant's object list in memory.
