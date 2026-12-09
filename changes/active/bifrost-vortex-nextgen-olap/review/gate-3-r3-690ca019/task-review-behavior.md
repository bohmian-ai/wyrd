# Gate 3 R3 primary behavior review

Reviewed Wyrd `804ce12016f14cd72c8cf2c4f80ae8c2bea9e368..690ca019586fb6e4ac777773912f9c3ac6484b77` (last integrated production/test change `ba189662858c2f6d3e7bdd5ceed3e4777a879bd0`), Vortex `3c00e313d5899f68481240d7953f823089529244..09f0b8eb668fba655523934f09e025731103577a`, and the affected compaction boundary at `f06b5efd0c9ba6e066eee134db5a2c1eb9b4e196..be6db90f44f0f9488c7f987815cf40ee560a4686`. Pre-existing design and later-phase working-tree edits were outside this candidate. Source locations below are from the pinned Wyrd commit unless a fork is named.

The [R3 packet](../gate-3-r2-804ce120/phase1-2-R3-close-gate-3.md) and [prior validation](../gate-3-r2-804ce120/findings-validation.md) assign closure under the [Phase 1–2 remediation spec](../../specs/phase1-2-remediation.md), the pinned structural plan, and the Bifrost authority for immutable planning and source selection. This report focuses on S6/S7, S8, S10, and repository conformance for the changed Oracle paths. Dedicated review covers bulk memory, file layout and preparation, Forge recovery, extracted rewrite, and gate artifacts.

## Source and scenario checks

| Scope | Behavior traced | Proof disposition |
| --- | --- | --- |
| S6/S7 · FIND-R12-05 | `oracle/mod.rs:2833–2858,2870–2892` recomputes template eligibility after stale discovery can refreeze the roster. `:2993–3005,3048–3066` carries valid discovery into the fresh plan, then binds planner workers and checks insertion against the final roster. `distributed.rs:3107–3256` proves a single-Oracle template was restored before restarting two peers, forces the live discovery refreeze on the stale view, checks zero restores, Analytical class and actual lease increments on both new peers, then compares a separately planned cold SQL with equal results and the same peers. | The refrozen-roster behavior is fixed and the focused journey passed. |
| S6/S7 · FIND-R12-05 | `pg_bifrost_e2e.rs:316–377` starts from a real bulk-only table, observes template restoration and requires both initial and repeated SDK results after the first durable small-write ACK. `published.rs:2733–2829` uses one combined and one ingest-only node under TLS. It warms a bulk-only template, appends on both nodes and checks exact IDs, direct local capture and the peer's fragment footer. `:2831–2879` forces publication after cut pinning and requires exact IDs, one cut reread and no lingering captures. `tail_discovery.rs:194–239,680–736` proves the actual local discovery path under TLS checks the fence before an empty return, and the matching empty control retains nothing. | Local/remote wiring is active in the tested TLS path. The prior source proof for a matching empty capture and stale empty-fence rejection remains applicable. |
| S6/S7 · FIND-R12-05 | `published.rs:2535–2691` checks publication during/after capture, exact rows across writable and staged/sealed transitions, two Scribes sharing a table, partial publication and no queried-cut eviction from unrelated-table publication. `distributed.rs:2848–2925` adds a two-Scribe baseline, a paused success attempt, and failed attempts with release checks. | Transition journey passed. Same-attempt sibling-capture evidence remains open (BEH-R3-01). |
| S8 · FIND-R12-10 | `pg_bifrost_bulk_load_journeys.rs:2044–2122,2337–2394,2435–2487` requires at least two objects in both sorted and unsorted cases. It decodes every object, checks nondecreasing file order, checks each equal key stayed in one file and requires strictly disjoint neighboring ranges. `:2129–2207` reads actual committed Iceberg default SortOrder and manifest file sort-order IDs using the same object names. `:2577–2655` checks exact custom-time day partitions, exact SDK timestamps and the exact filtered subset. | The prior one-file and result-count shortcuts are removed for these S8 cases. |
| S2/S8 · FIND-R12-10 | `pg_bifrost_bulk_load_journeys.rs:2672–2903` uses real SDK bulk write and SQL to compare projection, nullable values, equality, LIKE and top-K ordering with source values. The asserted file precondition only looks for an arbitrary Dict debug string. | Exact SDK value assertions are substantive. Physical activation proof remains open (BEH-R3-03). |
| S10 · FIND-R12-10 | `oracle/mod.rs:2343–2349,5276–5316` runs the retained root through actual Analytical graph lease/participant publication/dispatch. `:5373–5408` checks the single-partition root and follows the actual DistributedExec output plan to retain the existing classifier. The pinned `datafusion-distributed` child is the base output plan (`src/coordinator/distributed.rs:169–175`), and `execute` streams the prepared head's output. `oracle/mod.rs:6293–6343` exercises that shared dispatch with a real DistributedExec and scalar result, showing the one exact batch and EOS while all lanes are held. `:6384–6475` includes EXPLAIN ANALYZE, correctly mapped tenant refusal and pending cancellation ownership controls. | The missing Analytical bypass is fixed at the dispatch owner. The assigned test and profile test passed. The alleged multibatch control uses a coalescing fixture and remains open (BEH-R3-02). |
| S10 · FIND-R12-10 | `oracle/profile.rs:528+` verifies disabled profile reuse and enabled single emission after a descendant reference drops. `query/service.rs:237–321,620–825` checks a ready settled stream, a revoked caller before polling, exact error, a real four-frame multibatch result that revalidates, pending/drop and pending/revoked behavior at the authority boundary. No new query-service implementation in R3. | Profile reran green. This authority test remains applicable and does not substitute for multi-output-batch execution at the Oracle lane boundary. |
| S11 · FIND-R12-09 / FIND-R12-11 | Earlier repaired fixture identities and removal of obsolete persisted-only proof stay in the code. The invalid link in `oracle/mod.rs:5460–5461` now resolves to the retained-root method. Added `Oracle` helpers and the profile test recorder have actionable docs; several new items in related Oracle read/cache code still lack required docs. | Preserve closure of FIND-R12-09. FIND-R12-11 remains open at changed items (BEH-R3-04). |

## Proposed retained issues

### BEH-R3-01 · FIND-R12-05 · EVIDENCE_GAP

The approved source selection retains every captured route until success, failure or cancellation, and R3 requires the failure journey to see a captured sibling on the failing attempt. In `distributed.rs:2885–2901`, the test opens a distinct paused query, sums retained counts and drops that stream. A later pair of invocations at `:2903–2925` arm global fragment faults and check rejection plus eventual zero. The paused observation belongs to another query. Also, `observe_query` can normalize a pre-stream Vala HTTP rejection to `Failed` (`:2627–2635`), which passes `expect_failed` (`:2693–2701`). A failing attempt that captures no sibling can therefore satisfy these assertions. This is a test gap, with no new demonstrated source omission.

Extend the existing two-Scribe scenario by pausing the failed attempt with its sibling captured, observing the capture for that request, then triggering the designated peer's fault. Assert the opened SDK stream's actual `Failed` terminal and both capture lists returning to zero. Use the existing serialized Oracle journey runner and keep the successful baseline and the present single-peer fault cases.

### BEH-R3-02 · FIND-R12-10 · EVIDENCE_GAP

The R3 Analytical dispatch test claims a multibatch control. `oracle/mod.rs:6345–6379` sends two one-row inputs through `FilterExec::try_new(lit(true), probe2)` and asserts only flattened values. Pinned DataFusion `95ef4d64504438dd8544b81df2b266b5d9ed9825`, `datafusion/physical-plan/src/filter.rs:68,104–111,713–736,1726–1747`, defaults to 8,192 rows and drains a single coalesced result for the two one-row inputs. This proves an unclassified filter remains laned but leaves actual multiple output batches untested. The server authority control at `query/service.rs:744–766` exercises a separate boundary.

Retain the same retained-root test and use a controlled DistributedExec child with guaranteed distinct output batches. Synchronize on first batch readiness before holding the lanes, so proceeding does not require the producer to finish while the capacity-one channel is still full. Require the first poll to wait with lanes held, then assert both distinct batches and EOS after release. No production change follows from this gap alone.

### BEH-R3-03 · FIND-R12-10 · EVIDENCE_GAP

The real front-coded SDK scenario requires its SQL to consume a file with the actual front-coded dictionary on the queried field. `pg_bifrost_bulk_load_journeys.rs:2747–2763` sets `saw_front_coded` whenever the debug output of any layout contains `Dict`. A plain dictionary, or a dictionary only on the other Utf8 field, satisfies that condition and could leave a front-coded SDK regression undetected. The SDK still executes actual production SQL and the exact result comparisons should remain.

Use the existing layout-level observation used in `vortex/edition/tests.rs:225–245` and assert `DictLayout::is_front_coded()` on the queried `category` field of the committed file before the SDK assertions. Keep the exact projection, null, equality, LIKE and ordering results.

### BEH-R3-04 · FIND-R12-11 · VIOLATION

The required changed-item rustdoc includes private and test items and applicable error and panic sections. Examples in the reviewed diff include `oracle/vortex_scan.rs:133–140,853–856` (new session and fallback buffer trait methods), `oracle/vortex_engine/german_str.rs:1161–1165,1227–1244,1540–1544,1709–1713` (new flight gate state, lifecycle and private enum variants) and `oracle/mod.rs:6128–6144` (new test helper with a lane-ownership assertion and no panics section). The changed `TenantWarehouseReads` type also links to the test-only `vortex_source` at `oracle/exec.rs:1100` (`oracle/vortex_scan.rs:2141–2147`) and describes a Parquet reader although its production binder explicitly rejects it at `oracle/exec.rs:1188–1193`. This remains an S11 repository invariant after the other intradoc link fixes. Add meaningful owner-local docs covering lifetime, state and applicable panic/error behavior, then recheck documentation. The run's cargo-doc warning claim does not establish that these private items were documented.

## Independent execution

Executed these bounded selections from the pinned Wyrd worktree and resolved source dependencies.

```bash
mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib \
  -E 'test(=oracle::tests::r3_analytical_retained_root_selects_bypass) | test(=oracle::profile::tests::s10_disabled_profile_avoids_allocation_and_enabled_emits_once_after_settlement)'

mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc \
  "mise run db:migrate:inner && mise exec -- cargo nextest run --locked -p wyrd-testing --test oracle -P journey --run-ignored=all --test-threads 1 -E 'test(=distributed::r3_refrozen_roster_controls_warm_template) | test(=distributed::live_query_terminal_failure_matrix) | test(=published::tls_node_selects_local_sources_per_statement) | test(=published::source_transitions_preserve_exact_rows)'"
```

- Nextest `d1275d0e-af36-490c-845a-d17671478b0a` selected both named Redux tests and passed 2/2.
- Nextest `92f2d12e-9c3d-4a3b-900a-6ddb3395d805` applied fresh repository PostgreSQL migration and passed 1/1.
- Nextest `4e9463c7-33ae-4228-92f7-039cc23bd8b6` selected all four named Oracle journeys under the journey profile and passed 4/4.

An optional follow-on managed-Postgres lane applied the `db:migrate:all:inner` prerequisite and began a cold build for the exact SDK non-TLS warm selector below. It was stopped while compiling the server dependency, before nextest selected or ran that SDK test. The subsequent server S8, front-coded projection, local-fence and authority selectors in the same sequence did not start. Their scope above is source/assertion inspection plus the implementer's reported integrated evidence.

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc   "mise run db:migrate:all:inner &&
   mise exec -- cargo nextest run --locked -p wyrd-client --test integration -P journey --run-ignored=all -E 'test(=pg_bifrost_e2e::pg_tests::warm_template_reads_the_first_acknowledged_small_write)' &&
   mise exec -- cargo nextest run --locked -p wyrd-server --features test-support --test integration -P journey --run-ignored=all --test-threads 1 -E 'test(=pg_bifrost_bulk_load_journeys::bulk_load_physical_sort_order_and_strict_file_disjointness) | test(=pg_bifrost_bulk_load_journeys::bulk_load_custom_time_column_controls_partitions_and_query_values) | test(=pg_bifrost_bulk_load_journeys::r3_front_coded_sdk_projection_predicates_and_order)' &&
   mise exec -- cargo nextest run --locked -p wyrd-server --features test-support --lib -E 'test(=query::service::tests::s10_revalidated_bypasses_settled_single_batch_and_enforces_pending_revoked_and_multibatch) | test(=oracle::tail_discovery::tests::the_local_participant_is_routed_by_identity_and_fence)'"
```

## Test-first process

The pinned history introduces the named Oracle tests at `acea1be87` before the subsequent roster/classifier correction at `ae1ef4188`. For Analytical dispatch, the preceding commit also extracts the equivalent production dispatch to an owner callable by the real-root test. Commit ordering and successful present assertions do not give observed baseline RED assertion output. The handoff does not attach candidate-bound, selected RED logs for these scenarios. Behavioral results above remain separate from this evidence limit and from the historical S6/S7 TDD violations recorded in the prior verdict.
