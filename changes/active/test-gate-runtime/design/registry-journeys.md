# Registry journeys that can share setup

All paths are under `crates/wyrd/wyrd-testing/tests/server_registry/`. These counts follow successful source paths, including helpers called multiple times. They are neither wall-clock estimates nor measured starts. They exclude the router and SQL retirements.

## Recommendation

Give each row below one nextest case, its own server, database, runtime and named phases. Keep the original request clients, principal roles and assertions. Share a server only inside that case. No process-wide pool, database reset, cross-test ordering, or conditional skip. A setup error fails the case. Stop on an unexpected mutation, shut down the fixture, and retry the whole case from fresh state. Keep phase names in failures. Fewer independently selectable cases and less parallelism are the tradeoffs.

| File | Today, including helpers | Proposed | Starts avoided |
|---|---:|---:|---:|
| `pg_card_declaration_route.rs` | 49 direct + 8 via helpers | 41 | 16 |
| `pg_analytics.rs` | 4 direct + 19 via `start` + 1 replica | 22 | 2 |
| `pg_experiment_tracking.rs` | 8 via `authenticated` | 7 | 1 |
| `pg_observe.rs` | 2 direct + 9 via `Observed::start` | 9 | 2 |
| **Four files** | **100** | **79** | **21** |

The affected scenarios alone go from 32 starts to 11. Start with Cards, then Analytics. The last two rows depend on proving fault recovery and capture sensitivity under shared setup. Keeping those rows separate still avoids 18 starts. Four files are counted here, not every module in the registry binary.

## Card declaration matrix

The 55 tests include 49 direct starts, five bound starts through `declare_artifact_prompt` (6372) and three in-process starts through `register_valid_policy` (8924). All 24 starts targeted below are in process. The 18 bound starts are unchanged. Each row goes to one start.

| Cases by function line | Starts now | Phase boundaries and proof |
|---|---:|---|
| Policy schema and inclusive limits, 8740 and 8912 | 4 | Move startup out of `register_valid_policy`. Use the same editor for invalid policies, then the guarded expression, exact 65,536-byte source and depth 64. Preserve each invalid field, refusal, and zero writes. The three positive names and operation keys differ. Even without combining the two tests, this one helper change saves two starts. |
| Replay, conflict and race, 712, 897, 2741 | 3 | Retain three writer identities and disjoint keys. Require the original UID on replay and two recorded decisions for that writer. Check changed content conflicts. Keep both same-key requests concurrent via `tokio::join!` and count exactly one matching operation and Prompt. No other phase uses the race key or Prompt. |
| Persisted references, 760 and 825 | 2 | Use the distinct `resolved-*` and `loader-*` families. Keep the real loader workspace, exact child UID readback and persisted sibling binding. Commit the first read transaction before the next submission. |
| Missing, inactive, cross-tenant and binding targets, 935, 978, 1109 | 3 | Keep `missing-prompt` absent, seed blocked states by name, and create each other tenant independently. Preserve the actor without grants. Check each refusal and operation key immediately. Retain the name-scoped Card, relationship, account and binding probes in `assert_no_declaration_writes` (2592). No shared active target may satisfy a missing lookup. |
| Queue-only derivation, 1856 and 2142 | 2 | Keep `qo-*` dependencies apart from `deferred-subject` and deferred-input names. Verify persisted derived values, including false claims and ordinary controls, and preserve direct execution success or refusal before any step. |
| Admission errors, 2644, 2694, 3553, 3599 | 4 | One editor can submit the heavy composite, repeated and nested paths, cycle, invalid component and unbound peer using existing unique keys. Keep each exact HTTP status and problem code. Where a test promises no writes but currently checks only the response, check each submitted name and key with the existing helper before continuing. |
| Composite receipt and reordered replay, 2794 and 3685 | 2 | Both submit the identical three-card graph. Use **one initial submission**. Check leaf-first outcomes, active statuses, root, exact persisted edges and one audit decision before replay. Send the permutation under that same key and writer, require the identical root and three idempotent outcomes. Starting a second independent submission under another key would change the original preconditions. |
| Inline Prompt lifecycle and invalid authoring, 5328, 5553, 5657, 5816 | 4 | Keep separate `inline-*`, `pin-*`, `select-*` operation keys and `pa-*` invalid names. Preserve the viewer refusal. Keep each multi-Card submission atomic, including the later deliberate collision with the earlier twin Prompt. Check deduplication, changed content, exact pins, relationship counts, drift and rollback by UID, key and name. |

Do not fold every editor case together. For example, 1109, 1700 and 8953 each seed `binding-prompt`. Keep the 33-second TTL case (4799), statement-count proof (6193), storage mutation, reconciliation, restart-sensitive and concurrent lock scenarios independent. A clean database is part of their control condition.

## Other registry suites

* **Analytics** · `pg_analytics.rs:386,562,711` currently call `start` (152) three times, each provisioning the traces table. Use separate `sh-*`, `ap-*`, `ar-*` principals and asset IDs. Give repeated titles distinct prefixes. Run private dependency sharing and archived placement edits before deactivating the archive scenario's creator. Preserve denial, hiding, exact pinned revisions, rejected duplicate placement, and transfer without data access. These checks address individual assets. Keep list paging, submission counts, read budgets, fault injection and the explicit replica at 293 separate.
* **Experiment visibility** · `pg_experiment_tracking.rs:269,404` both reach `authenticated` (66) and complete one Run with weights. Share one bound server, token, client and completed Run. Exercise schema and batch failures, then unpublished tail loss. Clear the fault, flush once, exercise published tail loss, recover the exact Run and single search result, then inject table-specific faults for metrics and artifacts. Clear the table hook (432) and verify full recovery again. Preserve the single HTTP request that avoids client retries. A failed phase must never continue into another with an armed fault. Keep the coordination-row deletion at 190 and the constrained Scribe at 473 separate.
* **Metrics** · `pg_observe.rs:2179,2316,2496` each install the same capture before `Observed::start` (1171). Install once, keep one time origin, and run the identity, histogram and grouped-series phases sequentially with their own ingests and flushes. The name search targets DUAL and all series use distinct metric names. Put the 20,500-point flood last. Keep each existing `measured` and `refused` window intact, including zero submissions on invalid aggregations, exact 64-bit values, incompatible histogram bounds, reset behavior and all 20,500 points. Reject consolidation if warm state changes any required count or hides traffic.
* **Keep isolated** · `pg_github_pull_request_extraction.rs:942,964,980` deliberately start from the same reviewed head with different comparison histories. Reusing a deployment changes the baseline. The failed-source cases at 2086 and 2119 also reuse the same head and event. `storage_e2e.rs:269–425` asserts the complete inventory of three paths. `pg_rum_admission.rs:105,205` changes budgets or captures writes. `pg_code_review_cache.rs:226` boots a Postgres fixture, so reducing server starts does not apply to it.

For the proposed groups, retain real ingress and teardown, map every old assertion to a named phase, and check that an incorrect response, extra write, missing audit or excess submission fails that phase. Confirm selection through both the family and focused lanes. If a group lengthens the critical path or loses isolation, split only that group and recalculate the count.
