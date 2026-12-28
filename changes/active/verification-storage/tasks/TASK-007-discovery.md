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

### Repair of F2 under revision 2

Tested tree: `6f22971ed`. The three deliberate faults below ran on it and were
reverted.

| Command | Result |
|---|---|
| `mise run dev:journey -- server_verification 'test(pg_verify_search::) + test(selected_progress::visibility::) + test(a_claim_reads_any_history_in_one_statement)'` | 9 passed |
| `mise run dev:journey -- server_verification` with `test(a_refused_target_settles_without_an_input)`, `test(exactly_the_committed_lifecycle_is_published)`, `test(a_held_history_never_delays_the_reply)` and `test(an_interrupted_selection_admits_its_generation_once)` | 4 passed |
| `mise run dev:journey -- server_registry` with `test(home_counts_a_published)`, `test(home_costs_the_same)`, `test(pg_pull_request_reservations::)`, `test(a_restarted_owner_sends_only_the_missing)` and `test(a_refused_reservation_is_delivered_once)` | 11 passed |
| `mise run dev:test -- bifrost-oracle 'test(/^oracle::verification::/) + test(/^oracle::planner::/) + test(/^oracle::tests::/) + test(/^gate::tests::/)'` | 93 passed |
| `mise run dev:test -- vala-sql 'test(an_execution_grant_keeps_its_identity)'` | 1 passed |
| `mise run dev:test -- wyrd-server-analytics 'test(/executions::tests/) + test(built_in_starters_are_valid_dashboards)'` | 4 passed |
| `mise run dev:test -- wyrd-server-verification 'test(/control::(sql\|search\|reviews)/)'` | 6 passed |
| `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server-analytics --lib -E "test(s10_revalidated_bypasses)"'`, the stream revocation test | 1 passed |
| `mise run fmt:check`, `mise run lints`, `mise run check:tenant-isolation`, `mise run check:deps`, `mise run lint:bifrost:file-lines`, `mise exec -- git diff --check` | passed |

What changed:

- **Grants.** `ExecutionGrant` in vala-sql derives one table identity for each
  of summary, input, progress and output from the tenant. A Role names it like
  any table. No table, migration or catalog row was added.
- **Oracle.** One `ExecutionAccess` is resolved before anything is pinned. The
  plan, both plan cache keys, the permission digest peers compare and a
  recorded profile take it from there. A source with no grant is refused.
  `execution_history` holds only the granted kinds, with or without a predicate.
- **One selection.** `VerifySql::page` builds the page and `executed_sql` from
  one string. Only the page adds its cursor and lookahead. Summary, facets,
  Drift, reviews and slot reads use the same sources.
- **Removed from the isolated path.** The discovery-only authority, its plan
  cache bypass, status rebuilt from events, and the four older names, which no
  longer resolve there for anyone, SYSTEM included.

This supersedes the two revision 1 limits on the plan cache and Home's starters.

Limits:

- A Role scoped to a Card needs a grant of the records too. `viewer` at a Card
  alone is refused.
- A direct execution without a summary yet has no versions of its Cards in its
  history rows. They come from its frames, which do not hold them.
- `GET` of the catalog does not list the four identities. 008 owns how an
  administrator finds them.

Corrected during the work: two assertions that no older table is written read
those tables by name. The name no longer resolves, so they would have passed
whatever was written. They now count the rows Scribe published.

### Repair of review round 2

Tested tree: `85f55c996`. It repairs F2 to F6 of [review.md](../review.md).
The four `server_verification` journeys and the wyrd-runtime, wyrd-auth and
wyrd-server-bifrost tests ran just before the commit. Only lint fixes in two
other test files followed, and those two were run again on the commit.

| Command | Result |
|---|---|
| `mise run dev:test -- bifrost-oracle` with `test(boundary::)`, `test(public_result_table_writes_are_refused_for_every_principal)`, `test(verification::sources::tests::)`, `test(dispatcher::)`, `test(profile::document::)`, `test(eligible_metadata)`, `test(laned)`, `test(preparation_cancel)`, `test(verification_row_scope)` and `test(explained)` | 39 passed |
| `mise run dev:journey -- server_verification 'test(open_in_query_reads_what_verify_shows) + test(discovery_opens_only_the_days_its_window_needs) + test(inspection_follows_the_queue_and_sql_the_publication) + test(a_hidden_execution_explains_like_an_absent_one)'` | 4 passed |
| `cargo nextest run --locked -p wyrd-testing --test oracle -P journey --test-threads 1 --run-ignored=all -E 'test(=peer_network::security::leaf_predicates_round_trip_and_execute)'` through `mise exec` and `with-test-postgres.sh` | 1 passed |
| `mise run dev:test -- wyrd-runtime 'test(ceilings_only_restrict_current_grants)'` | 1 passed |
| `mise run dev:test -- wyrd-auth 'test(verify_cached_current)'` | 2 passed |
| `mise run dev:test -- wyrd-server-bifrost 'test(peer_authority::)'` | 4 passed |
| `mise run fmt:check`, `mise run lints`, `mise run check:tenant-isolation`, `mise run check:deps`, `mise run lint:bifrost:file-lines`, `mise exec -- git diff --check` | passed |

- **F2.** `AuthorizationBoundary` holds the tenant, operation, tables with the
  grants that contribute to them, authorization revision, ceilings and managed
  parent scope. The permission digest is its hash. A live fragment carries the
  boundary itself. Before it opens a source, the peer recomputed the digest and
  checked, by name only, that the boundary covers the assigned table; round 3
  below replaces that check. An analytical stage
  compares the digest with its pinned one as before. Peers do not refuse a
  boundary because a later unrelated revision exists; the leader rechecks
  current rights as it streams. The peer protocol version moves to 6.
- **F3.** A reader whose managed rows or kinds are restricted sees one
  `RestrictedExec` in place of the operators, in `EXPLAIN`, `EXPLAIN ANALYZE`
  and the recorded profile. `EXPLAIN ANALYZE` adds only the count of rows the
  reader may see. Profile coverage says metrics are unavailable. Readers of
  every execution keep their operators. The pruning probe reveals them through
  a test-support hook the shipped server does not contain.
- **F4.** Gate reserves `executions` and `execution_history` beside the older
  names, which stay reserved.
- **F5.** The visibility journey reads the whole history with no predicate and
  asserts the refusal codes. The digest is tested as built. The CSV claim under
  item 3 is corrected.
- **F6.** Every fallible item added or changed since `4fa28d593` has `# Errors`.

Each new test failed under a temporary production fault, since reverted:

| Fault | Failure |
|---|---|
| The boundary leaves out the revision | two revisions share a digest |
| Gate does not reserve `executions` | an ordinary user's write is accepted |
| Restricted operators are not withheld | the scoped profile shows six nodes, not one |
| The peer skips the boundary check | a fragment naming no authorization opens a stream |

Limits:

- Elapsed times and the query class stay in a restricted profile. The hidden
  and absent comparison leaves out only the times. The class is the path that
  ran, which every query terminal already names; the planner picks it from the
  whole statement's cost, so it is not a promise that hidden data had no effect.
- A profile recorded by an earlier build keeps its operators until it expires,
  after seven days by default.

The maintainer kept `85f55c996` and settled the diagnostic rule, now recorded in
[Bifrost's design](../../../../architecture/bifrost-design.md) beside execution
profiles. The repair was audited against it and no production code changed:

| Surface | How the rule holds |
|---|---|
| `EXPLAIN` | the logical plan is the statement and the reader's own filters; the physical row is `RestrictedExec` |
| `EXPLAIN ANALYZE` | one `RestrictedExec` with the final authorized row count, on both execution paths |
| Returned and retained profiles | one document serves both; `a_hidden_execution_explains_like_an_absent_one` compares each, reopened too |
| Distributed execution | every way a root enters a profile takes the same withheld snapshot: no stage, edge, metric or missing-metrics gap |
| Other managed sources | Oracle filters rows by authorization only in `bifrost.verification.*` and `bifrost.github.pull_request_reviews`; `VerificationRowScope` covers both. Gateway payloads refuse the whole query instead |

Distributed profiles had no test of their own, so
`a_withheld_profile_says_nothing_of_the_root_that_ran` was added:
`mise run dev:test -- bifrost-oracle 'test(profile::document::)'`, 5 passed.
Real distributed execution stays with 008.

### Repair of review round 3

Tested tree: `a30da4c80`. It repairs F2 and F6 of [review.md](../review.md).
Earlier rounds' results stand for everything else and were not run again.

| Command | Result |
|---|---|
| `mise run dev:test -- bifrost-oracle 'test(boundary::) + test(dispatcher::) + test(preparation_cancel)'` | 20 passed |
| `mise run dev:test -- wyrd-server-bifrost 'test(peer_authority::)'` | 4 passed |
| `cargo nextest run --locked -p wyrd-testing --test oracle -P journey --test-threads 1 --run-ignored=all -E 'test(=peer_network::security::leaf_predicates_round_trip_and_execute)'` through `mise exec` and `with-test-postgres.sh` | 1 passed |
| `mise run fmt:check`, `mise run lints`, `mise run check:tenant-isolation`, `mise run check:deps`, `mise run lint:bifrost:file-lines`, `mise exec -- git diff --check` | passed |

- **F2.** A matching digest only shows that a boundary was not changed after it
  was taken. The peer now also judges each part, before it decodes the plan or
  resolves a provider:

  | Part | Admitted only when |
  |---|---|
  | Operation | it is the Bifrost query read |
  | Ceilings | the digest is present and well formed |
  | Table identity | it is the one identity the peer's own catalog has for that table |
  | Published `executions` and `execution_history` | every identity is one of the tenant's grants for that table's rows; the lifecycle read beside a history alone is held under that history's grants |
  | The same tables as stored | the authority has no revision; round 4 below requires the SYSTEM principal instead |
  | Managed rows | they are stated when a managed table is read, and absent otherwise |

  The identity comes from the catalog's registration cache. While that cache
  is not listening it cost a second statement, which round 4 below removes.
  `Scribe::catalog()` therefore no longer depends on the `bench` feature.
  The network fixture now sends a complete boundary. Its refusals take the
  digest anew, so only the part under test is wrong.
- **F6.** `run_observed_leader_attempt` has its `# Errors` section.

Each check was seen to fail its tests under a temporary production fault, since
reverted:

| Fault | Failure |
|---|---|
| The operation is not checked | the unit test admits a boundary with no operation |
| The ceilings are not checked | the unit test admits a boundary with no ceilings |
| Managed rows are not checked | the unit test admits missing rows; over the network an ordinary table with managed rows opens a stream |
| Only the table's name is checked | the unit tests admit another identity; over the network a fragment for another table identity opens a stream |

The network journey covers an ordinary table and `approvals`. Published
executions are covered by the unit test alone, from the leader's boundary to
the peer's decision. Real distributed execution of them stays with 008.

### Repair of review round 4

Tested tree: `@@CODE@@`. It repairs F2 and F7 of [review.md](../review.md).
Earlier rounds' results stand for everything else and were not run again.

| Command | Result |
|---|---|
| `mise run dev:test -- bifrost-oracle 'test(boundary::) + test(follower::) + test(dispatcher::) + test(oracle::tests::part1::)'` | 34 passed |
| `mise run dev:test -- wyrd-server-bifrost 'test(peer_authority::) + test(peer_service::)'` | 7 passed |
| `mise run dev:test -- bifrost-ingest 'test(tail_rpc::)'` | 11 passed |
| `cargo nextest run --locked -p wyrd-testing --test oracle -P journey --test-threads 1 --run-ignored=all` through `mise exec` and `with-test-postgres.sh`, with `leaf_predicates_round_trip_and_execute`, `an_uncached_table_costs_a_fragment_one_catalog_statement` and `peer_context_refusals` of `peer_network::security` | 3 passed |
| The same with `--test server_transport` and the two `scribe_tail_` tests of `pg_grpc_ingest_smoke` | 2 passed |
| `mise run fmt:check`, `mise run lints`, `mise run check:tenant-isolation`, `mise run check:deps`, `mise run lint:bifrost:file-lines`, `mise exec -- git diff --check` | passed |
| `mise run codegen:check` | passed, with the repository's pinned pnpm 11.4.0 first on `PATH`; the machine's own pnpm 9 cannot install the workspace |

`peer_context_refusals`, the `server_transport` tests and `codegen:check` ran
before the last edit, which only gave the follower's schema resolution a span.

- **F2, SYSTEM.** The boundary states whether its reader is the SYSTEM
  principal, taken from the principal's kind. Only that reader opens
  `executions` and `execution_history` as stored. A user without a revision is
  refused, although its digest is taken anew.
- **F2, retained authority.** A listing carries the query's permission digest.
  Scribe refuses an empty one and keeps it with the capture. Before it reads
  the catalog, decodes the plan or resolves a provider, the peer requires every
  assignment's capture to be retained for that query and table under exactly
  the fragment's digest. A valid but wider boundary therefore no longer opens
  a capture taken for a restricted reader.
- **F7.** The peer judges the boundary, then the captures, from its own memory,
  and only then the catalog. `BifrostCatalog::assignment_table` returns the
  table's identity and schema together. The follower reads by that schema and
  reloads it only when the leader signed another version.

  With nothing cached, over the real peer listener:

  | Fragment | PostgreSQL statements |
  |---|---|
  | An incomplete boundary | 0 |
  | A boundary its capture was not taken under | 0 |
  | A valid one | 1 |

Each check was seen to fail its test under a temporary production fault, since
reverted:

| Fault | Failure |
|---|---|
| SYSTEM is inferred from a missing revision | a user without a revision opens stored executions |
| The capture's digest is not checked | a restricted query's capture opens under a tenant-wide scope |
| The catalog is read before the local checks | an incomplete boundary costs one statement |
| The follower resolves its schema again | a valid fragment costs two statements |

The network journey opens stored executions as SYSTEM through a boundary that
states it. That the boundary states it for `PrincipalKind::System` alone is
proved by the unit test, from the principal to the peer's decision.

#### Serving-only uses left for 008

Each reads or writes `execution_inputs`, `execution_events`,
`execution_outputs` or `results`, and only on an ordinary installation.

| Owner | What remains |
|---|---|
| `bifrost-storage` | the four table definitions and their expiry and layout tests |
| `bifrost-oracle` | Gate's reservations of the four older names and `is_replaced`; codec, planner, Gate and Verify plan fixtures. Gate reserves `executions` and `execution_history` on every installation now, and 008 keeps those two |
| `wyrd-server-outbox` | `records.rs`, and the `Results`, `ExecutionInputs`, `ExecutionOutputs` and `ExecutionEvents` lanes and writes in `scribe_outbox.rs` |
| `wyrd-server-analytics` | the four private names, the checkpoint branches and the recorded side of `execution_inputs`, `execution_outputs` and `execution_results` in `query/executions.rs`; a `floor.rs` fixture |
| `wyrd-server-verification` | the `lifecycles` switches in `control/{sql,search,reviews}.rs`; `RECORD_TABLES` and the recorded branches of `control/service.rs` and `service/{direct,inspection}.rs`; `inputs.rs`, `state.rs`, `submissions.rs`, the older rows of `results.rs`, `select_recorded` in `groups.rs`, the claim reader in `runner.rs`, and the event rows of `github_delivery.rs` |
| `wyrd-server`, `wyrd-server-mcp`, `wyrd-spec` | the capture peer's table list, the MCP guide, the setup prompt and doc comments |
| SPA | `lib/plan-bounds.ts` with its test and generated contract text |
| `wyrd-capacity`, `benchmarks` | the UI workload and the recorded UI queries |
| `wyrd-testing`, `wyrd-mcp`, `wyrd-client` tests | `dev_seed`, ordinary fixtures and journeys |
| `docs`, `examples`, SDK tests | public pages, diagrams and example queries |

008 also switches `selects_progress` and `publishes_sources` on for ordinary
servers. No open F2 work passes to it.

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

   **Evidence.** `open_in_query_reads_what_verify_shows` runs the returned SQL
   and binds through the public query route with the same token. Every row is
   compared with the published ID, status, verdict and result: running work
   whose history does not exist, waiting, passed and cancelled work, and a pull
   request filter. The server has no CSV export. It returns that run's
   rows as Arrow, which this test compares, and the browser writes the file from
   them in `spa/lib/csv.ts`. No test here reads the file; 008's browser proof
   owns it. Page two
   moves Verify on, returns an identical statement and binds, and Query shows
   the first slice. Completion, then versions 2 and 1 of the running execution,
   leave both running lists empty and one judgment. A cancelled execution is
   never judged. An unactivated one, and another Service's, appear in neither
   although the pull request names them. Home's
   `home_counts_a_published_execution_on_the_day_it_finished` now also holds a
   cancellation it must not count.

   `discovery_opens_only_the_days_its_window_needs` plans the opened statement
   beside the page's: one scan of the lifecycle, none of the history, for an
   administrator and a scoped reader. The counts of item 2 are unchanged. Every
   statement runs as the caller, since no other authority remains.

   Dropping the page's own limit from the opened statement fails the test.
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

   **Evidence.**

   | Check | Where |
   |---|---|
   | Identities fixed, distinct and per tenant, derived without a catalog | `an_execution_grant_keeps_its_identity` pins their values |
   | Direct input and outcome before summary; queued input after activation, terminal progress, winning output; contradictions and unactivated work hidden | `each_source_follows_the_published_selection` |
   | The same against a running server as versions are withheld and restored | `inspection_follows_the_queue_and_sql_the_publication` |
   | `SELECT * FROM bifrost.verification.execution_history`, with no predicate at all, returns an output reader its one output and a full reader every kind; naming another kind returns none, and the summary is refused with `WYRD_VALA_403_QUERY_FORBIDDEN` alone or joined | the same journey |
   | The permission digest differs by parent scope, revision, ceilings, kinds, tenant and tables, one at a time | `every_part_of_the_boundary_moves_the_digest` |
   | A peer admits a table only under the boundary its digest stands for | `a_peer_admits_only_the_boundary_its_digest_stands_for`, and `leaf_predicates_round_trip_and_execute` over the peer network |
   | A peer refuses an incomplete boundary, or one for another table identity, under its own digest | `a_peer_refuses_an_incomplete_boundary_under_its_own_digest`, and the same network journey |
   | A peer reads published executions only under their grants | `a_peer_reads_executions_only_under_their_grants` |
   | A peer opens executions as stored for the SYSTEM principal alone | the same test, and `leaf_predicates_round_trip_and_execute` over the peer network |
   | A peer opens a capture only under the permission digest it was taken for | `a_capture_authorizes_only_the_permission_digest_it_was_taken_for`, and the same network journey |
   | A hidden execution explains and profiles like an absent one | `a_hidden_execution_explains_like_an_absent_one` |
   | Gate refuses writes to both names before Scribe, wildcard administrators and SYSTEM included | `public_result_table_writes_are_refused_for_every_principal` |
   | A summary reader is refused the history, alone or joined | `open_in_query_reads_what_verify_shows` |
   | A plan another reader cached gives nothing to one without the grant | the same journey |
   | Revocation refuses the next page, the statement and the reopened profile | the same journey |
   | Revocation stops a stream between batches | `s10_revalidated_bypasses_settled_single_batch_and_enforces_pending_revoked_and_multibatch` |

   Giving an output reader progress fails the visibility journey (two rows, not
   one). Leaving the grants out of a recorded profile lets it reopen after
   revocation, and the Verify journey fails.
5. **F2 · REQ-003, REQ-012.** Inspect the isolated catalog and consumer
   inventory. Fail on an obsolete execution SQL name, fallback, duplicate
   writer or bypass in the new path. Reuse focused consumer assertions
   for winner selection and F1 pruning wherever still valid. Record only
   activation-dependent removals for 008. No open F2 work passes to 008.

   **Evidence.** On an isolated store each of the four older names is refused to a
   tenant-wide reader with `WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND` (`inspection_follows_the_queue_and_sql_the_publication`),
   and after queued work ends Scribe has published no row to any of them
   (`exactly_the_committed_lifecycle_is_published`,
   `a_refused_target_settles_without_an_input`). F1's pruning and its six
   predecessors in order hold for readers of one and of two Services
   (`discovery_opens_only_the_days_its_window_needs`). Drift shows no losing
   score (`windows_hold_each_execution_once_across_midnight`), and Home counts
   winners alone. The remaining uses are inventoried by owner
   [above](#serving-only-uses-left-for-008).
