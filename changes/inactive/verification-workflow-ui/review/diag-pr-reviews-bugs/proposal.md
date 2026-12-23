The implementation is incomplete. Oracle’s limitation is shared by existing reads, but “LIMIT reads every row” is not universally true. No files were edited; this is source-based diagnosis. I did not execute tests or `EXPLAIN ANALYZE`.

Paths below abbreviate `crates/vala/vala-bifrost-redux/src` as **Bifrost**, and `crates/wyrd/wyrd-server/wyrd-ui` as **UI**.

1. **Sorted LIMIT — bug in shared Oracle integration; the reported mechanism is partly incorrect.**

   **Root cause:** [oracle/exec.rs:1842](crates/vala/vala-bifrost-redux/src/oracle/exec.rs:1842) ignores the provider’s limit hint. [hot_parquet_scan:1209](crates/vala/vala-bifrost-redux/src/oracle/exec.rs:1209) splits files without time ordering, and its configuration declares neither fetch nor output ordering at line 1223.

   Today, across Oracle-backed Bifrost tables:

   - **Plain `LIMIT n`:** DataFusion’s streaming limit can stop polling once enough qualifying rows arrive and cancel unfinished streams. Physical limit pushdown can also supply Parquet fetch. Ignoring `_limit` therefore does **not** imply scanning every row. Planning still enumerates candidate files and loads candidate footers: [exec.rs:1635](crates/vala/vala-bifrost-redux/src/oracle/exec.rs:1635).
   - **`ORDER BY time DESC LIMIT n`:** DataFusion retains TopK unless ordering is proved. Parquet receives its dynamic threshold because [resources.rs:4346](crates/vala/vala-bifrost-redux/src/resources.rs:4346) enables filter pushdown. Available statistics can exclude files, row groups and rows. Reading every matching row is possible, but not inevitable.
   - **Persisted-only scans:** DataFusion 55 can additionally reorder Parquet files and row groups through native sort pushdown, even without declared exact ordering.
   - **Persisted plus live scans:** Oracle introduces a `UnionExec` at [exec.rs:1876](crates/vala/vala-bifrost-redux/src/oracle/exec.rs:1876). DataFusion 55.1’s union does not implement `try_pushdown_sort`, obstructing that native reordering path.
   - **Live Scribe:** [live.rs:635](crates/vala/vala-bifrost-redux/src/oracle/live.rs:635) accepts dynamic predicates, but [live.rs:448](crates/vala/vala-bifrost-redux/src/oracle/live.rs:448) snapshots them once per partition. Later TopK improvements do not reach already opened remote scans.
   - **Memtables:** [memtable_source.rs:587](crates/vala/vala-bifrost-redux/src/oracle/memtable_source.rs:587) declines ownership of dynamic filters; its pruning is performed when rebuilding the source, not continuously while batches are pulled. Unsorted surviving live batches must still be examined.

   DataFusion’s conventional distinction is exact ordered early termination versus inexact scan reordering with dynamic pruning. [Apache DataFusion documentation](https://datafusion.apache.org/blog/2026/07/20/sort-pushdown/)

   **Fix:** Complete the shared Oracle integration with native sort/fetch pushdown through its source composition. Preserve usable file statistics, propagate requested ordering to Parquet, and advertise exact ordering only where each file and concatenated file group actually prove it. Retain TopK for overlapping files and unsorted live data. Re-evaluate the current threshold before opening subsequent live routes. Never push an arbitrary `n`-row cap below sorting or unresolved filtering.

   Published files also discard their time bounds at [exec.rs:1298](crates/vala/vala-bifrost-redux/src/oracle/exec.rs:1298); preserve validated manifest bounds rather than expecting file-level TopK pruning from unknown statistics.

   Existing reads such as [execution.ts:113](crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/execution.ts:113), `results ORDER BY ended_at DESC LIMIT 30`, share these limitations.

   **Proof:** Exercise plain LIMIT and sorted LIMIT against published, hot, live and mixed sources; include overlapping ranges, equal timestamps and unknown statistics. On large multi-day data, record planning/footer work separately from files opened, row groups decoded and bytes read. Require older data to be skipped after establishing the threshold, while preserving correct answers for unsorted live rows.

2. **PR title and GitHub link — missing implementation.**

   **Root cause:** The mock requires the selected set’s title, repository full name and GitHub link: [PullPage.svelte:18](changes/active/verification-workflow-ui/design/mock/src/PullPage.svelte:18). The implementation renders only `#number` and no external link: [ReviewSets.svelte:52](crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/components/ReviewSets.svelte:52).

   Admission previously decoded title/full name; this diff removes them from both provider decoding and observation. The remaining [PullRequestBody:124](crates/wyrd/wyrd-server/src/components/github/app.rs:124) ignores them.

   **Fix:** Freeze `title` and base `repository_full_name` in admission metadata and typed columns on `pull_request_reviews`. Decode GitHub’s PR URL as well, or construct the web link from validated host, frozen full name and number. Keep display facts out of execution inputs.

   The Repository Card supplies stable host/repository identity through [RepositorySpec:36](crates/wyrd-spec/src/card/repository.rs:36). Its full name is connection-dependent status, [RepositoryStatus:503](crates/wyrd-spec/src/envelope.rs:503), so reading the current Card cannot replace the admission snapshot.

   **Proof:** Admit a pending review, then rename the provider repository, edit/delete Cards and disconnect GitHub. Latest and pinned pages must retain their recorded title and link without provider or Card reads.

3. **Verification time bounds — bug.**

   **Root cause:** [observe.ts:1744](crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts:1744) derives every lower bound from a scalar subquery and supplies no upper bound.

   The unresolved scalar prevents **static** admission-day pruning and accurate scan sizing from that predicate. It does not disable every pruning mechanism: live routes can narrow after scalar resolution, and Parquet can apply execution-time filters.

   One hour is not a documented correctness boundary. It is also unnecessary for PR inputs currently stamped with the frozen observation time: [pull_requests.rs:810](crates/wyrd/wyrd-server/src/components/github/pull_requests.rs:810), [results.rs:443](crates/wyrd/wyrd-server/src/verification/results.rs:443). Because this is only a lower bound, it does **not** itself exclude execution completion days later.

   **Fix:** Follow proposal-r2: bind explicit retained-history lower bounds and a query-time upper bound directly on every scan:

   - inputs: `recorded_at`
   - status/checkpoint events: `occurred_at`
   - results and outputs: `ended_at`

   Restrict each verification branch to frozen execution IDs. Join results through the latest checkpoint’s selected result ID, then outputs through that result. Pin-day bounds apply only to the generation row. This remains **one SQL statement**.

   **Proof:** Pin a generation whose execution completes several days later; include older orphan results and unrelated executions. `EXPLAIN ANALYZE` must show static partition exclusions plus selective member-ID pruning, with no tenant-wide event aggregation.

4. **Four sort keys — real limit, incorrect resolution.**

   **Root cause:** [catalog/layout.rs:58](crates/vala/vala-bifrost-redux/src/catalog/layout.rs:58) sets `MAX_SORT_KEYS = 4`; [line 1349](crates/vala/vala-bifrost-redux/src/catalog/layout.rs:1349) enforces it. The stated rationale bounds write-side sorting cost. Nothing establishes that four is an Iceberg, Arrow or DataFusion limit.

   Dropping `generation` at [pull_request_reviews.rs:274](crates/vala/vala-bifrost-redux/src/tables/github/pull_request_reviews.rs:274) preserves correct SQL answers because the query still sorts ties. It violates the approved physical layout and cannot support claiming that layout provides the complete requested ordering.

   **Fix:** Raise the shared bounded limit to five, update its API documentation/error text and boundary tests, and declare the approved fifth key, `generation DESC NULLS LAST`. No table-specific bypass.

   **Proof:** Five scalar keys succeed; six, duplicate and nested keys fail. Write equal-observation generations across multiple files and verify deterministic selection.

5. **Card-name filtering — bug in identity and access-path selection.**

   **Root cause:** [observe.ts:1723](crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts:1723) identifies a PR by `subject_name` and number, omitting the table’s actual identity: host, stable repository ID and number.

   A provider rename alone need not break an existing Card family. Nevertheless, Card names are policy/navigation identity, not provider identity; they cannot safely distinguish retained history after identity reuse or host changes. The query also fails to constrain the declared sort prefix. Shared attribution Blooms may help, but they do not replace the intended host/repository/PR predicates.

   **Fix:** Carry typed host and repository ID through canonical PR links and loader input; retain Card name for navigation and authorization. Filter the generation table by all three provider identity fields. Do not resolve members through live Cards.

   **Proof:** Seed identical PR numbers and repository IDs on different hosts, unrelated repositories, a provider rename and reused Card names. Verify exact isolation and Bloom exclusions with both small and large histories.

6. **History beyond 50 — missing pagination.**

   **Root cause:** [observe.ts:1721](crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts:1721) fixes history at 50. [ReviewSets.svelte:78](crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/components/ReviewSets.svelte:78) tells users to supply an earlier link instead of letting them browse. The mock renders every available set: [PullPage.svelte:29](changes/active/verification-workflow-ui/design/mock/src/PullPage.svelte:29).

   **Fix:** Keep bounded pages and add a server-applied keyset cursor over `(observed_at DESC, generation DESC)`. Store continuation in URL state. Keep “current” independent of the history page being browsed; do not fetch all pages automatically.

   **Proof:** Browse beyond 50 with tied timestamps and a concurrent new admission. Every retained generation remains reachable without duplicates or omissions, with a fixed statement budget per navigation.

7. **Generation-only pins — bug in lookup behavior; timestamped links themselves follow r2.**

   **Root cause:** [observe.ts:1823](crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts:1823) issues no pin query without `observed_at`; line 1834 then treats that unattempted lookup as absence. The schema accepts this combination: [schemas.ts:154](crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/schemas.ts:154).

   Proposal-r2 explicitly adds observation time to new links for day pruning. The mock uses generation-only links, [store.svelte.js:144](changes/active/verification-workflow-ui/design/mock/src/store.svelte.js:144). Neither justifies reporting a retained generation as “not retained” without querying it.

   **Fix:** Resolve generation-only pins by exact generation within explicit retained-history bounds. Use a supplied timestamp to narrow to its day. This is one canonical lookup with an optional bound, not a compatibility layer or UUID-time inference. Reject timestamp-only input.

   **Proof:** Open a generation-only pin outside the first history page, reload and share it, then admit another push. It stays exact. Only an executed, empty lookup reports absence.

8. **Other contradictions — missing recovery and incomplete read projection.**

   **Recovery:** [pull_requests.rs:483](crates/wyrd/wyrd-server/src/components/github/pull_requests.rs:483) and [line 535](crates/wyrd/wyrd-server/src/components/github/pull_requests.rs:535) add Scribe waits inside the admission transaction to preserve the previous row. They do not finish its missing member inputs. Recovery still selects only newest, non-deactivated generations: [queue:110](crates/wyrd/wyrd-sql/src/queries/verifier_executions/pull_requests.rs:110), [delivery.rs:235](crates/wyrd/wyrd-server/src/components/github/delivery.rs:235). The new test explicitly retries the old key: [pg_github_pull_requests.rs:3233](crates/wyrd/wyrd-server/tests/integration/pg_github_pull_requests.rs:3233).

   **Fix:** Implement r2’s recovery at the existing admission owner: after coordination commits, recover unfinished older generations, ensure their generation ACK, and retain missing inputs and cancelled/refused outcomes without reactivation. Remove the compensating pre-commit Scribe waits. Prove recovery after restart, supersession and access loss **without replaying an old key**.

   **Projection:** [observe.ts:1751](crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts:1751) flattens members into repeated generation rows; [line 1768](crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts:1768) reconstructs them with deduplication and a Map. This contradicts r2’s assembled result and the prohibition on UI grouping.

   The projection also loses distinctions between missing checkpoint, selected result and output. It decodes refusal information but does not display it. [ReviewSets.svelte:34](crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/components/ReviewSets.svelte:34) invents “opened” from the oldest retained row, which may simply be the oldest surviving admission.

   **Fix:** Return assembled, typed generation/member data from SQL. Preserve explicit presence indicators and display admission refusals. Freeze the admission cause needed for mock labels rather than inferring it from neighboring rows.

   **Verification evidence:** Current page tests count wire calls at [ui-library.integration.test.ts:2530](crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-library.integration.test.ts:2530); that does not prove PostgreSQL statement counts or scan efficiency. For the exact production SQL, capture statements at **10 and 10,000 generations**, varying member count: zero verification-history/member/Card PostgreSQL reads, fixed permission/metadata counts, one Bifrost statement for latest and at most two with an older pin. Run `EXPLAIN` and `EXPLAIN ANALYZE` on large multi-day sealed data plus live rows, recording partition, file, row-group, Bloom and dynamic-filter exclusions, rows and bytes.

Ordered fixes:

1. Complete shared Oracle sort/fetch integration and prove its scan behavior.
2. Freeze missing display facts and admission cause; restore all five sort keys.
3. Carry provider identity and replace scalar time bounds with explicit bounded joins.
4. Return assembled SQL results with honest missing-data/refusal states.
5. Add cursor pagination and exact generation-only lookup.
6. Complete post-commit recovery of interrupted older generations.
7. Run the real journey, statement-count and large-table pruning checks.