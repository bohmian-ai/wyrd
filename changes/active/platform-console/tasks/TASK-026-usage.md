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

Base `576cc7bd400311849399010beb42a27482bddd1a`. The commit that adds this section is the tested candidate. Each command below ran on it.

### What changed

- **Storage lifetimes.** Each server registers as a storage producer before it changes an object, and reports how far its recorded effects are complete. The hourly worker integrates confirmed creates, resizes and deletes. It publishes a UTC hour only when every producer covers it and its effects have a provable order.
- **Corrections.** Each publication is a whole-hour revision with every origin. The report reads the highest revision and charges only when every due hour is proven. A late fact reopens its own hour onwards. A lost server or effects with no provable order end coverage until a new listing sets a baseline.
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
| 2. Lost acknowledgement without restart. Identical deliveries count twice at their acceptance hours | `usage::console_ambiguous_publication` |
| 2. The other tenant publishes during one tenant's outage, then the blocked usage counts once after recovery | `usage::pending_usage_keeps_boundary_period_provisional_and_recovers_from_usage_outage` |
| 2. No charge for compaction, internal reads or cleanup | `forge live_rewrite::property_less_public_table_is_compacted_by_default`, `gateway operations::a_captured_speech_answer_is_standalone_storage_not_ingress` |
| 3. Four metadata reads per report and three per summary, at 1 and 50 objects | `usage::a_read_resolves_its_principal_state_and_accounting_start_once` |
| 3. Two aggregates at most, whatever the range or inventory | `usage::a_read_issues_two_queries_whatever_its_range_sources_or_inventory` |
| 3. Both aggregates open only the files in range (executed plan) | `usage::late_summaries_update_their_original_hours_and_days` |
| 3. Client projections | Rust, Python, TypeScript and MCP usage journeys |
| 3. Priced, incomplete, denied, unavailable and zero-read local actions | Chromium cases below |

The first three rows of criterion 2 close the recovery observations in [Corrections after review 01](../acceptance.md#r--corrections-after-review-01).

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
mise exec -- cargo clippy --locked -p wyrd-spec -p wyrd-sql -p wyrd-storage -p bifrost-storage -p wyrd-server-registry -p wyrd-server-analytics -p wyrd-server-mcp -p wyrd-server-outbox -p wyrd-server -p wyrd-testing -p wyrd-ai --all-targets -- -D warnings
mise run dev:journey -- scribe 'test(/^usage::console_/)'
flock /tmp/wyrd-identity-providers.lock env WYRD_UI_FILTER='^(available|unavailable): ' mise run test:identity:ui
```

The `wyrd-spec`, `wyrd-storage`, `wyrd-server-registry`, `wyrd-server-analytics`, `wyrd-server-outbox`, `bifrost-storage` and `wyrd-server` library tests ran with `cargo nextest run --locked --lib`. The selection covered every non-PostgreSQL test in the storage, registry, analytics, outbox and Bifrost storage crates, plus the usage and SPA host tests in the other two.

The ignored journeys ran inside `scripts/postgres/with-test-postgres.sh` after `mise run db:migrate:all:inner`, with `--run-ignored=all --no-tests=fail`:

| Package and target | Filter |
|---|---|
| `wyrd-sql --test integration` | `test(/^pg_storage_coverage::/)` |
| `bifrost-storage --features test-support --lib` | `test(/production_pin_tests::/)` |
| `wyrd-storage --test integration` | `test(/^pg_sweeper::/)` |
| `wyrd-testing --test scribe` | `test(/^usage::/)` |
| `wyrd-testing --test forge` | `test(/property_less_public_table_is_compacted_by_default/)` |
| `wyrd-testing --test server_registry` | `test(/storage\|reconcil/)` |
| `wyrd-testing --test server_verification` | `test(/exhausted_object_capacity_refuses/)` |
| `wyrd-testing --test gateway` | `test(/a_captured_speech_answer/)` |
| `wyrd-testing --test server_platform` | `test(/platform_admin_e2e::tenant_policy::/)` |
| `wyrd-testing --test server_transport` | `test(/pg_openapi_contract::/)` |
| `wyrd-mcp` | `test(/an_agent_reads_its_tenant_usage/)` |
| `wyrd-ai --test integration` | `test(/accepted_events_and_source_maps_count_once/)` |
| Python SDK | `pytest tests/integration/test_usage.py` |
| TypeScript SDK | `vitest run tests/integration/usage.test.ts` |

### Visual comparison

Compared at 1440, 820 and 390 pixels, light and dark, with `design/new_style/usage/{c,dark,narrow,table}.png`. Differences:

- Source colours use theme tokens, so Gateway is mauve instead of pink.
- Axis labels carry their unit, and byte totals show one decimal.
- Settings lists only the sections that exist.
- Charges show amounts, with no plan name or included allowance, because plans are outside collection.

### Limits

- The month in which coverage starts has no storage charge. A crash or an ambiguous storage outcome also withholds that month's storage charge, for every tenant after a crash.
- Servers on an older version do not register as producers. Coverage is trustworthy only once every replica runs this version.
- A closed month with an unproven hour stays provisional, because the architecture makes a range final only with continuous proven coverage. The TypeScript usage journey expected `provisional: false` for a month older than retention, so its expectation is corrected.
- `storage_hourly` gains a `revision` column, so a pre-release warehouse must be rebuilt.
- Setting a baseline holds one tenant's object list in memory.
