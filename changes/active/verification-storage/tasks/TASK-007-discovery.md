---
id: TASK-007
kind: implementation
status: review
spec: SPEC-verification-storage
spec_revision: 1
requirements: [REQ-001, REQ-003, REQ-010, REQ-012, REQ-015]
depends_on: [TASK-004]
---

# Preserve discovery windows and query costs

Use 004's authorized records in wyrd-server-analytics query/executions
and the binding and Drift readers under the [consumer design](../design/notes.md#activation-and-acceptance).
Use [focused checks](TASK-001-hosted-restart.md#delivery-order-and-shared-evidence).

## Execution record

Tested tree: `248d4a708`, on `task/verification-storage/TASK-007` from
`4fa28d593`. Isolated journeys start a server on the renamed queue with the two
private tables. No ordinary server selects them.

| Command | Result |
|---|---|
| `mise run dev:journey -- server_verification` with `test(pg_verify_search::published::)`, `test(selected_progress::reads::)`, `test(selected_progress::visibility::)` and, on the ordinary path, exactly `pg_verify_search::verify_search_summary_values_and_progressive_reads` and `verify_statements_bound_every_scan_and_sort` | 10 passed |
| `mise run dev:journey -- server_registry` with `test(/^pg_analytics::home_/)` and, as callers of the changed panel run, exactly `a_preset_refuses_every_other_selection_of_what_runs`, `a_missing_chart_pin_fails_only_its_own_panel`, `dashboard_pins_cost_constant_statements_whatever_the_panel_count`, `the_service_preset_runs_one_version_beside_its_family_or_starters` and `unsaved_definitions_run_in_one_request` | 10 passed |
| `mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-sql --test integration -E 'test(=pg_verification_activation::a_binding_names_what_it_admitted_last_whatever_ends_last)'` | 1 passed |
| `mise run dev:test -- bifrost-oracle 'test(/^oracle::verification::/)'` | 8 passed |
| `mise run dev:test -- wyrd-server-verification 'test(/^control::(sql\|search\|reviews)::/)'` | 6 passed |
| `mise run dev:test -- wyrd-server-analytics` with `test(a_published_lifecycle_answers_every_selection_in_one_scan)` and `test(built_in_starters_are_valid_dashboards)` | 2 passed |
| `mise run dev:journey -- server_verification 'test(=pg_operator_delivery::failed_verdict_fans_out_to_every_provider_independently)'`, a caller of the split fixture helper | 1 passed |
| `mise run fmt:check`, `mise run lints`, `mise run check:tenant-isolation`, `mise run lint:bifrost:file-lines`, `mise exec -- git diff --check` | passed |

The `server_registry` journeys, lints and static checks cover that tree. The
other rows ran on `b7f37d868` or `7eed2e90b`, before Home's starters stopped
opening a transaction, which none of them runs.

What was built:

- **Discovery source.** On a store that publishes lifecycles, a statement Wyrd
  wrote may name `executions`. Oracle answers it with the current version of
  each execution, judged by the same rules as the four public sources and under
  the reader's row filter. A caller's SQL still may not name it.
- **Verify and Drift.** The shared selection reads that source, so membership,
  order and verdict come from one scan. Ordinary stores keep their statements.
- **Home.** The outcomes starter reads `results` by finish time alone, which
  holds only winners.
- **Finish windows.** Oracle first finds the executions with a matching version,
  then reads every version of those. The join skips files of other days.
- **Binding.** `last_execution_id` needed no change: PostgreSQL keeps settled
  and published rows and orders them by admission.

Failures corrected during the work:

- `a_claim_reads_any_history_in_one_statement` failed on this branch without
  involving this change. It pinned `sequence` at the position it had before
  the history read gained a column. The assertion names the new position.
- A scoped reader's Drift read of one execution opened every published
  lifecycle and history file, because the row mask hides the join key. The
  statement now names the execution, and the history scan takes the unmasked
  filter.

- Home's starters opened and committed an empty PostgreSQL transaction, on
  ordinary stores too. They name nothing stored there, so they no longer do.

Limits:

- A finish window has no admission bound, so its versions scan checks the
  statistics of every file, though it opens only the days needed.
- Each read sorts the versions it holds by execution once, beside its page sort.
- Discovery statements bypass the logical plan cache, which would rebind
  `executions` to the raw table.
- Home and the Service starters stay caller SQL. After activation a reader
  needs the `results` grant that [sql-grants.md](../design/sql-grants.md)
  describes.

### Repair of review round 1

Tested tree: `d61d1579e`. It repairs F1 of [review.md](../review.md). F2
awaits a maintainer decision, and nothing it concerns has changed.

| Command | Result |
|---|---|
| `mise run dev:test -- bifrost-oracle 'test(/^oracle::verification::/)'` | 8 passed |
| `mise run dev:journey -- server_verification 'test(pg_verify_search::published::discovery_opens_only_the_days_its_window_needs) \| test(pg_verify_search::published::discovery_costs_the_same_at_one_and_at_fifty)'` | 2 passed |
| `mise run fmt:check`, `mise run lints`, `mise run lint:bifrost:file-lines`, `mise exec -- git diff --check` | passed |

- **F1, cause.** The predecessors' join offers the identities it seeks to the
  outputs' scans. For a scoped reader it offers them over the masked key, which
  reads the subject columns too, so neither scan could take them.
- **F1, repair.** The published source offers that filter over the stored
  identity, only when it already drops every row the mask hides. The key and
  the column then agree on every row it returns. The reader's row filter stays
  above it, the statement is unchanged, and no other filter is rewritten.
- **F1, proof.** `discovery_opens_only_the_days_its_window_needs` now reads the
  predecessors as a reader of one Service and as a reader of two. Neither opens
  a lifecycle or history file of the day long past, and both get the
  administrator's six rows, each with its output. With the repair disabled, the
  scoped read opens all six lifecycle files and all three history files, and the
  test fails.

## Local verification for discovery

Test window predicates, ordering and binding selection with focused
reader cases. For actual counts and plans, select only affected probes
in pg_verify_search and the Home and Drift owners. Reuse the progressive
read and scan-plan assertions when they already cover the changed query.
Record server statements and pruning here. Do not run the Verify target,
browser, CLI or SDK suites to prove these queries.

For local handoff, stop when the changed assertions and acceptance
entries have focused evidence and required checks pass. Use exact test
filters, combining related cases once. No `all()`, unfiltered journey
targets or family sweeps for routine task proof. If a mandatory gate or
a specific uncovered regression requires more, name it and use the
narrowest covering check. Reuse valid results on repair and review.
Keep cross-surface integration in 008.

## Acceptance

1. **REQ-001, REQ-003, REQ-010, REQ-012.** Cross UTC midnight with late,
   reordered summaries. Compare exact membership and ordering for Verify
   admission, Home finish, Drift and latest admitted binding. Detect a
   missing previous-day admission or duplicate loser.

   **Evidence.** `windows_hold_each_execution_once_across_midnight` compares
   Verify's list, pages, groups, order, summary and facets, and Drift's history
   and scores, for an administrator and a scoped reader. The newest versions
   arrive first, then stale and repeated ones.
   `home_counts_a_published_execution_on_the_day_it_finished` counts one admitted
   the day before and not one that ended the day after.
   `a_binding_names_what_it_admitted_last_whatever_ends_last` gives the later
   admission the lower identity and settles and publishes it first.

   Each was seen to fail under a temporary production fault, since reverted:

   | Fault | Failure |
   |---|---|
   | Verify also bounds by finish | the running and next-day executions are missing |
   | Drift history bounded by admission | the predecessor admitted the day before is missing |
   | Home also bounds by start | the failure admitted the day before is missing |
   | Binding ordered by identity | the earlier admission is named |
   | Superseded versions shown | Verify lists executions up to three times |
   | A result shown twice | Home counts two |
2. **REQ-015.** Extend pg_verify_search's progressive read and seeded plan
   assertions for server statements, batched labels, catalog reads, facets
   and pruning across admission days. Check Home and Drift discovery costs.
   Manually issued requests cannot prove browser traffic. 008 owns that proof.

   **Evidence.** Counted on the isolated store with warm table cuts, at 1 and
   50 executions. Each test first makes a PostgreSQL read the capture must see:
   a cold table's lookup for Verify and Drift, a saved-asset list for Home.

   | Read | Bifrost statements | PostgreSQL reads |
   |---|---|---|
   | Verify open, both facets (three requests) | 1 + 2 + 2 | one label batch each for list and summary |
   | Verify open, facets closed (two requests) | 1 + 2 | the same |
   | A later page, order, grouping or one facet, no labels asked | 1 | 0 |
   | Home starters | 1 each | 0 |
   | Drift, the execution then its predecessors | 1 each | 0 |

   `discovery_opens_only_the_days_its_window_needs` runs the plans over three
   admission days, each window for an administrator and a scoped reader. An admission window is one scan opening exactly its days'
   files, with one grouping sort beside the page's. A finish window across
   midnight opens both days it needs and not one nine days earlier. Drift opens
   no lifecycle or history file of that day, for either reader. Home uses the same
   finish-window statement. Browser traffic is left to 008.
