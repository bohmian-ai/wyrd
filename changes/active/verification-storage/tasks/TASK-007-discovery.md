---
id: TASK-007
kind: implementation
status: review
spec: SPEC-verification-storage
spec_revision: 2
requirements: [REQ-001, REQ-003, REQ-010, REQ-011, REQ-012, REQ-015]
depends_on: [TASK-004]
---

# Preserve discovery windows and query costs

Use 004's authorized records in wyrd-server-analytics query/executions
and the binding and Drift readers under the [consumer design](../design/notes.md#activation-and-acceptance).
Use [focused checks](TASK-001-hosted-restart.md#delivery-order-and-shared-evidence).

## Revision for F2 — two execution sources and one discovery query

Implement [approved revision 2](../spec.md#readers-and-downstream-work)
under the [finalized design](../design/notes.md#public-sql). Preserve
revision 1 evidence at its tested revision. Keep F2 open until independent
review verifies the repair. Finish 007 before starting 008.

At `3cb740f31`, Verify reads lifecycle versions through a discovery
exception. `VerifySql::page` separately builds `executed_sql` from records
that withhold queued progress until terminal selection. The editor cannot
distinguish pending from running. Fix the shared source and caller access
first. A second SQL builder, early progress disclosure or a hidden Open in
Query action would leave the mismatch in place.

### Shared source and caller access

Extend 004's catalog and Oracle readers in the isolated storage composition.
Use the [settled mapping](../design/sql-grants.md) and existing permission
checker. Expose only `bifrost.verification.executions` and
`bifrost.verification.execution_history` for execution SQL. Register stable
tenant-scoped logical `TableUid` identities for summary, input, progress and
output independently of physical creation. They add no SQL names or stores.
Preserve approval, evidence and destination delivery ownership.

Resolve effective grants in the pinned catalog before planning or source IO.
Summary grants cover the latest activated lifecycle, including unfinished
and unsuccessful work. History returns only granted input, progress and
output kinds with their typed detail. Refuse any uncovered source. Apply
tenant, trusted-parent and sensitive controls before caller operations.
Carry the contributing identities and visibility boundary through plans,
peer validation, caching and paging. In Oracle's `profile/document.rs`,
record contributing rights so reopening a profile checks them again. Never widen roles,
expose raw records or run caller SQL as SYSTEM.

Reuse selected-record assembly, lifecycle ordering and
[visibility rules](../design/notes.md#selection-and-access). A permitted
output may require internal assembly but confers no progress access.
Keep dedicated live reads and both physical storage contracts intact.

### Migrate consumers and remove superseded work

In wyrd-server-analytics `ExecutionSelection` and wyrd-server-verification
`control/sql.rs` and `control/search.rs`, build one authorized lifecycle
selection and typed binds for Verify and Open in Query. Preserve filters,
PR joins, grouping, ordering and requested limit. Only the page adds
continuation and lookahead. Use the same source for summaries and facets.
Remove discovery-only authority, special cache handling and independent
status reconstruction from the new path. Reauthorize edited SQL normally.

Move Home, Service starters, Drift and other execution SQL consumers in
the new path to these sources. Filter `result_id IS NOT NULL` before
judgment joins, counts, ordering or limits. Keep admission and finish
windows distinct. Preserve F1's scoped predecessor pruning. Leave private
group and GitHub selection with their existing owners.

Remove obsolete registrations, providers, schemas, query builders, grants
and fixtures from the isolated path. Update affected query producers and
their focused assertions together. Inventory remaining serving-only uses
by owner in the execution record. Keep only what the ordinary installation
still needs until 008. No compatibility views, aliases, extra writes or
production switch. 008 owns atomic removal of that serving path, rollout
to shipped surfaces and documentation, and integrated proof.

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
  each execution, under the reader's row filter. That build still
  restricted discovery to server-authored statements.
- **Verify and Drift.** The shared selection reads that source, so membership,
  order and verdict come from one scan. Ordinary stores keep their statements.
- **Home.** The outcomes starter selected winners by finish time.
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
- Home and the Service starters stay caller SQL.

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

3. **F2 · REQ-010–012, REQ-015.** Extend the isolated `pg_verify_search`
   case. On fixed data execute the returned SQL and binds as the same
   scoped caller. Check ordered IDs, status and result fields against
   known rows for running work with no visible progress, waiting work
   and a PR join. Check the first page and export against the same rows.
   On continuation, expect the next slice in Verify and the unchanged
   base query, binds and first slice in Query. Reuse summary and facet
   assertions. Publish completion then a late older running version.
   Both running queries must drop that ID. Count the judgment once. Exclude
   cancellation from judgments and unactivated work from discovery.
   Reuse items 1–2 for unchanged costs. A summary history scan, extra
   request or discovery privilege fails.
4. **F2 · REQ-003, REQ-011.** Adapt Oracle's existing selection, grant
   and hidden-row cases in `oracle/verification/sources/tests.rs`. Check
   exactly two execution names and stable independent rights across
   catalog reopen. Verify direct input and outcome before summary, queued
   input after activation, validated terminal progress and winning output
   only. An output-only caller must count only outputs even without a
   predicate. A summary-only caller cannot read history. Check that
   editing the SQL cannot recover denied kinds or raw fields. Deny
   a missing joined grant and revoked access on plan or profile reuse.
   Check that revoked rights cannot return more pages or stream batches.
   Reuse 004's visibility probes and the existing stream revocation test
   in analytics `query/service.rs` for unchanged behavior. Exercise only
   changed permission bindings locally. Leave real peer execution to 008.
5. **F2 · REQ-003, REQ-012.** Inspect the isolated catalog and consumer
   inventory. Fail on an obsolete execution SQL name, fallback, duplicate
   writer or bypass in the new path. Reuse focused consumer assertions
   for winner selection and F1 pruning wherever still valid. Record only
   activation-dependent removals for 008. No open F2 work passes to 008.
