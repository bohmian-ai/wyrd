# Phase 1–2 final-packet coverage validation

Scope: requirements and verification closure for the final remediation packet.
This is not another acceptance audit of all production source. Read the
structural plan, original fourteen-item remediation, Codex re-audit, previous
validated findings and three source-backed boundary reports, draft R2, owning
mise tasks, benchmark AGENTS/README and the relevant real harness seams.
CodeGraph preceded source queries; uncovered harness/test details were read
narrowly. No production files changed; no build, test or benchmark ran.

The user's latest instruction accepts the snapshot direction and requires
all Phase 1–2 gaps closed in this packet. The old review-time gate-execution
deferral is not permission to omit final Phase 1–2 gate evidence.

## Complete correction and proof coverage

| Original item / retained finding | What the final packet must carry | Existing owner / minimum credible proof |
|---|---|---|
| 1 / FIND-R12-10 | Preserve implemented V2 front-code decode. Exact projections, equality, LIKE and actual ORDER BY parity on current-edition front-coded values through V1, V2 and the real SDK. `>=` is not ORDER BY. | Vortex dict reader/lowering; existing edition real-file parity plus focused client→server/Postgres→client journey. Evidence extension, not mandatory production rewrite. |
| 2 / 01,09 | Full allocation-lifetime charges through aliases, Direct/merge outputs, Vortex enqueue and layout retention; preallocation admission for transforms, stamps, partition/key/concat/sort/output/decode. True decoded bounds for skewed variable strings. | Existing ReservedBatch/bulk/cursor/Vortex retention owners. Pause real downstream consumers and inspect retained peaks, refused allocation not entered, error/in-flight cancellation and final zero. |
| 3 / carried structural closure | Preserve cancellation/join of every merge/streaming worker before cleanup/permit release on errors/panics/early return. | Existing MergeWorkerGuard and BulkIngest cleanup ordering; execute focused assertions after fixture repairs. No new worker framework. |
| 4 / 02,03 | Production V1/V2/follower read bindings consume post-wrapper Layer-1 segments, actual FlatDict values and actual prepared indexes; stable tenant/object/segment plus field/slice identity; reservations pin actual bytes across eviction. Pco/Zstd and compressed dictionaries cannot be bypassed by old tree-hash logic. | Shared flat-segment open/decode and dictionary/preparation owners. Real repeated scans count actual unwrap/construction; byte-cache hit/population alone cannot pass. |
| 5 / 04 | Retain already implemented atomic resident+in-flight namespace accounting and actual-size reconciliation; propagate true attempt cancellation through all production wait paths. Cache refusal runs correctly uncached without uncharged memory. | ImmutableFileCache shared owner tests for ceiling/concurrent distinct-key admission/size reconciliation, once; separate caller-wiring tests pause leader and cancel follower while another follower succeeds. |
| 6 / 01 | Preserve lazy frontier cursor activation/release; budget every concurrently open cursor payload, converted key, pending backing alias and output workspace under the same shared pool. No forced fan-in that cannot fit. | Existing sort planner/cursor owners. Depth-one disjoint and overlapping/concurrent merge functional cases, skewed decode bound, refusal-before-allocation, terminal zero. |
| 7 / 02,06 | Keep real pooled Zstd-3 disk wrapper, separate >=20% wrapper and >=10% logical-numeric gates across affected candidates; wrap serialized Layer-1 and front-coded dictionary values; hot cache retains post-unwrap data once. | Compression and flat writer/read owners; real file inspect encoding and exact reads. Reuse adequate existing pooled-context/wrapper boundary proof; add only missing/affected assertions. Numeric predicate-only tests do not prove live candidate selection. |
| 8 / 10 | Whole ~1M-row slice admission at exact NDV/rows <=0.65, beneficial unique prefix retained, clean disk-wrapped flat fallback when rejected. | Existing exact finalizer already implemented; add real file layout/value assertions at below/exact/above threshold and prefix case. |
| 9 / 10 | Uniform 65,536-parent-row segments / 8,192-row granules across numeric/time/dict and nested columns. N List parents have N+1 offsets; compare parent boundaries, not child element counts. | Writer strategy plus corrected edition geometry fixture; evidence correction unless producer drift is exposed. |
| 10 / 07 | Persist and prepare exact i128 file AND granule sums with is_overflow/exact; real min/max, non_null/null_count/nan_count, dictionary code bounds and stable field ID/row-range mapping. Preserve ancestor-validity meaning and old-edition unavailable/inexact fallback. | Vortex zoned/file writers and production prepared-index builder. Real file→opened layout→cached prepared consumer; >64-bit within-i128 sums, null/all-null/NaN/partial-final zones and schema reorder/projection. No Phase 4 SQL metadata SUM/AVG implementation. |
| 11 / 05 plus snapshot agreement | Replace universal empty-proof/token/flag with fresh guarded local source snapshots and existing remote frozen captures/revision checks. Include writable first-small-append, empty revision preservation, local TLS+identity/fence routing, per-table publication and deadline/retry cleanup. Remove obsolete negative-cache state/tests, retain unrelated cut generation/listener validity. | Snapshot specialist owns exact current symbols/ordering. Real local SDK first-append/stale-cut/reselection proof and TLS multi-node production journey; fresh owner snapshot is not MVCC equivalence across every remote process. |
| 12 / carried closure,09 | Preserve equal-key groups across batches and rolled sibling files; physical row order, stamped SortOrder and strict disjoint sibling ranges for Direct AND general unsorted paths. | Existing bulk physical journey `pg_bifrost_bulk_load_journeys::bulk_load_physical_sort_order_and_strict_file_disjointness`; fix setup, execute actual assertions. |
| 13 / 10 | Disabled profile allocation/timer/fold avoidance; enabled recorder still emits terminal profile. Actual single-batch/metadata analytical lane bypass and settled authority wrapper bypass preserve permission, cancellation, frames and terminal safety; pending/multibatch paths keep required checks. | Existing profile/Oracle dispatch/server query-service owners; focused branch-wiring assertions, no query-specific branch or elapsed-time unit threshold. |
| 14 / 11 | Meaningful required rustdoc on all newly/changed items, including private/test helpers and fallible items. No unrelated doc rewrite. | Source inspection + owning fmt/lint check; no generated rustdoc-only test suite. |
| Phase 2 codes / 08 | Current-edition sorted string dictionaries preserve logical U32 codes and actual FastLanes bitpacking even at small NDV; lexicographic values/is_sorted, every-32 front-code format preserved. High-NDV integer dict exclusion and Scribe strategy remain. | Real current-edition file physical child dtype/encoding and decoded values; do not globally rewrite unrelated/frozen Vortex dictionary strategies. |
| Phase 2 preservation / 10 | Full Struct/List/Map/WyrdVariant values; existing WyrdBloom functional no-false-negative proof; old edition, field-ID adaptation and tenant seals remain. Explicit custom time column must travel through bulk policy/partitioning and persisted/query values. | Extend owning edition/SDK bulk seams; layout IDs and primitive URL/id checks alone insufficient. Reuse existing sufficient seal/Bloom/legacy tests rather than re-prove dependencies. |
| Phase 2 recovery | Literal process interruption before bulk commit, no published partial rows, safe cleanup/orphan recovery, and preservation of landed/indeterminate objects pending reconciliation. | Existing server/harness lifecycle and actual bulk commit/cleanup boundary; distinguish client disconnect from process crash, and uncommitted cleanup from committed object protection. |

## Recovery evidence that must not be substituted

The existing server suite has these real scenarios:

- `bulk_load_client_disconnect_commits_nothing_and_cleans_uncommitted_files`
- `bulk_load_forge_compaction_and_orphan_gc_boundary`
- `bulk_load_fault_injected_landed_unacked_and_indeterminate_commit_journeys`
- `bulk_load_atomic_sql_fence_rejects_definition_only_alter_at_commit_boundary`
- `bulk_load_physical_sort_order_and_strict_file_disjointness`

The Forge test at line 1417 proves committed `/data/bulk/` objects survive
Forge orphan GC and compaction retains rows. It does not prove a crash before
bulk commit. The disconnect test is a distinct cancellation path. If no
adequate prior process-interruption assertion exists, add the missing
precommit interruption/recovery scenario through the existing process fixture;
do not claim those adjacent tests alone satisfy the structural Phase 2 gate.
No additional product recovery semantics are invented by this requirement.

## Verified runner ownership and gate sequence

`mise.toml` owns all commands. New test names/selectors are recorded after
implementation; no fictitious exact selector can be supplied now. Inline
credential-free tests use `mise exec -- cargo nextest run --locked -p
vala-bifrost-redux --lib -E 'test(=<actual fully qualified name>)'`. Existing
named tests require their actual exact selector and positive selection.
PG-dependent filters keep the owning task's setup/migration wrapper and
features/profile; do not replace them with a bare PG nextest invocation.

1. **Functional owner closure:** focused regression assertions, then affected
   owner lanes `test:bifrost:integration:redux`,
   `test:bifrost:integration:server`, `test:bifrost:journey:sdk`, and
   `test:bifrost:journey:oracle` as mapped above. The server lane owns
   `wyrd-server --features test-support --test integration`; the Oracle lane
   owns `wyrd-testing --test oracle -P journey --run-ignored=all`. Keep generated
   and boundary checks only where affected. Fork checks follow that fork's
   rules and the explicit verification scope; Wyrd real-file seams can prove
   the cross-repository behavior without inventing a new upstream-wide gate.
2. **Existing Gate 1:** `mise run fmt && mise run lints`, `mise run test:vala`,
   all actually named focused tests and required tenant/memory/cancellation
   cases. Builds/setup errors are not behavioral TDD RED. No claim of missing
   historical RED requires churn of correct source.
3. **Gate 2a:** `mise run benchmark:bifrost:clickbench -- --files 1 --runs 2
   --verify --allow-dirty`, all 43 queries, default `tuned = no`.
4. **Gate 2b matching-state preparation:** `mise run
   benchmark:bifrost:clickbench -- --files 5 --load-only --keep-state
   <fresh-five-file-state> --allow-dirty`; then `mise run
   benchmark:bifrost:clickbench -- --files 5 --reuse-state
   <fresh-five-file-state> --runs 1 --profile cpu --allow-dirty`, all 43.
   The one-file Gate 2a state cannot be passed as the five-file profile state.
   Bind reused files/edition/fork identities to the candidate, never stale
   pre-remediation storage. Inspect real profile output with the existing
   `capacity profile <capture>` reader, through `mise exec --` as required;
   no ad hoc profile parsing.
5. **Gate 3:** maintainer-initiated independent task review with Gate 1, 2a,
   2b evidence. Do not let implementation self-launch acceptance review.
   Correct in-scope findings and rerun affected proof before a full milestone.
6. **Gate 4 / Phase 1–2 hard gates:** a fresh 100-file durable load through
   `mise run benchmark:bifrost:clickbench -- --runs 3 --verify --allow-dirty`
   on the declared quiet 16-vCPU/32-GiB host. It owns `bench:build`; explicitly
   invoking `mise run bench:build` first is redundant but preserves the plan's
   stated task. The load result MUST come from a fresh load, not `--reuse-state`.
   Require 43/43 parity, unprofiled warm Q00/Q06 <=0.6ms full SDK, load <=75s,
   measured total storage <=7GiB and zero dead data, plus the functional type/
   backward/sort/custom-time/recovery requirements. Profiled readings diagnose
   cost but do not establish the unprofiled latency threshold. Compare every
   100M result using `mise exec -- python3 benchmarks/clickbench/leaderboard.py
   --top 3 --compare <result.json> --local-baseline <local-ch.json>` and retain
   the declared experimental record. No public leaderboard rank follows merely
   from extrapolating the local result.
7. **Integrated final scope remains assigned:** structural Gate 5 places
   `verify:bifrost` plus full L1 reads/writes at Phase 5. Preserve that scheduled
   final closure; do not move all Phase 3–5 or L1 work into this remediation.
   Full final <=1.39s sum / <=8.7ms geomean / legacy retirement remain whole-plan
   gates, not invented Phase 1–2 execution requirements. Phase 3 cannot start
   while any actual Phase 1–2 requirement/gate is missing.

## Necessary wording corrections and measurement limits

- `benchmark:bifrost:clickbench` depends on `bench:build` and always uses
  `target/profiling/dist`. There is no current task-owned debug mini-run.
  A rule banning *any dist build* before Gate 3 contradicts the required
  Gate 2 runner. Write Gate 3 as preceding the **full-scale milestone run**;
  keep task-owned small-run builds and all mini-run/profile evidence.
- The task's current description still says ordinary load uses write_batch
  and publishes through Scribe, while `ClickBenchRunner::load_dataset` lines
  838 onward select query_only/BulkIngest for untuned mode. `run` restarts the
  same LocalServer after load before timed queries. Follow actual default
  `tuned = no` BulkIngest path and keep one logical local server, not the stale
  description or a new benchmark-only source mode.
- `bench_client` uses `server_url()`; current `release_server.rs:38,57` names
  `http://127.0.0.1:<port>`. The published <=0.6ms benchmark contract is the
  declared local topology, not an unbounded remote-network SLA. TLS local
  mechanism parity and remote result correctness must still be proved; do
  not assert any universal RTT lower bound (AGY's >=0.6ms assertion is not a
  source-proven fact).
- `bench:build` currently compiles `--features bench`; normal untuned,
  non-heap-profile `clickbench_server_env` is empty and launch removes the
  inherited snapshot toggle. Do not describe the actual task as a no-bench-
  feature binary, override its features, or silently substitute an ad hoc
  build. State actual build/env identity with evidence; production behavior
  is a required invariant separate from diagnostic feature inclusion.
- `measure_published_storage` sums every file under the measured storage root
  into total bytes, including metadata. It separately computes live data-object
  totals. State <=7GiB on total measured storage and zero dead **data-object**
  bytes. Metadata bytes cannot be labeled dead data or require impossible
  equality between live data bytes and all storage bytes. Preserve accounting
  for the full declared measurement and report limits of any outside-root
  transaction-log cost; no 7GiB target relaxation.
- Complete prepared statistics explicitly name `non_null`, `null_count`,
  `nan_count`, min/max, exact/overflow and dictionary code bounds. A vague
  'counts and flags' or populated file-level sum does not close the per-zone
  reader contract.

This coverage pass found no need to add new product features, JIT, a new
coherence protocol, a second query engine, or Phase 3/4 runtime behavior.
The final packet needs every row above either corrected at its owner or backed
by valid carried execution evidence; original structural PASS rows do not
need implementation rewrites merely to produce another RED.
