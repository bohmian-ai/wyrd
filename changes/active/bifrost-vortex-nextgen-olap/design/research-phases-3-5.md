# Research: remaining Bifrost Vortex phases

Research date: 2026-12-08. Source inspection only; no new test, benchmark,
profile, or remediation verdict is claimed.

Follow-up: [competitor-grounded conflicts](competitor-grounded-conflicts.md)
adds direct reference columnar engine/ClickHouse source inspection. Its exactness-gated AVG
recommendation supersedes this initial note's blanket AVG scan recommendation;
its reference columnar engine cache/two-pass evidence supplies concrete baselines where this note
initially identified missing proofs. The maintainer subsequently accepted those
follow-up recommendations for the design; this initial research table is not
another specification or an implementation authorization.

## What was inspected

- [Structural plan](../structural-plan.md), all four companion documents in
  [specs/](../specs/), and the current
  [R2 closure proposal](../review/phase1-2-root-cause-remediation/phase1-2-R2-production-closure.md).
- [Bifrost authority](../../../../architecture/bifrost-design.md): persisted-format
  experiment authorization, immutable planning/source authority, distributed
  execution, admission/memory, resource/failure invariants.
- [Experimental rules](../../../../agent_docs/experimental-design-implementation.md),
  [benchmark rules](../../../../benchmarks/AGENTS.md), owning tasks in
  [mise.toml](../../../../mise.toml), and [TESTING.md](../../../../TESTING.md).
- Current Wyrd owners: `storage/file_cache.rs`, `vortex/evidence.rs`,
  `oracle/vortex_engine/planner.rs`, `oracle/vortex_engine/mod.rs`, the fusion
  callers, cached leaf collection/rebinding in `oracle/mod.rs`, and the
  ClickBench runner/reader. Wyrd paths below are relative to
  `crates/vala/vala-bifrost-redux/src/` unless qualified.
- Sibling Vortex's FastLanes chunk unpacker, zoned writer, and `SumV2`;
  sibling DataFusion's `Avg` return type, coercion and accumulator.

Wyrd HEAD during inspection: `57448e8f80db17c5e0c61e89e9fab1d5166e1595`;
Vortex HEAD: `06d8267928d3e5f179d555926ede2752cb470acd`;
DataFusion checkout HEAD: `ab03f683543db304bf350e79f8a765caa564847b`.
Wyrd pins DataFusion `95ef4d64504438dd8544b81df2b266b5d9ed9825`, not
that checkout HEAD. Wyrd and sibling working trees contain changes; these
identities are context, not reproducible experimental candidates. Planning
must verify inspected fork behavior against the resolved pin/path patches.
The AVG Float64 return/coercion/accumulator observation was additionally
confirmed directly in the pinned DataFusion commit's `average.rs`.

## Findings that change the proposal

| Finding | Evidence and consequence | Proposed correction |
|---|---|---|
| Phase 3 is an engine rewrite plus several independent experiments. | Its companion document bundles decoding, scheduling, aggregation, distinct, string transforms, candidate admission and Top-K behind one `43/43` gate. That cannot attribute a measured gain to one change. | Keep one phase plan but deliver connected outcomes sequentially, recording an ablation for each principal variable. |
| The existing seam has more consumers than the roadmap names. | `oracle/mod.rs` collects fused leaves and restores cached physical plans through concrete aggregate/Top-K types; `oracle/exec.rs` recognizes them; `oracle/follower.rs` applies fusion. | Each replacement updates planning, cached rebinding, execution recognition and follower use together. A new operator existing in a module is insufficient. |
| `AVG(integer)` is not an integer sum divided by count in the inspected DataFusion implementation. | `datafusion/functions-aggregate/src/average.rs::Avg` returns Float64 for ordinary numeric inputs; coercion supplies Float64 and `AvgAccumulator` sums f64. Q02 includes `AVG(ResolutionWidth)`; Q03 is `AVG(UserID)`. | Initially keep AVG on the scan path. Treat any metadata AVG proposal as a separate semantic proof; do not promise Q02/Q03 metadata latency from integer sums. |
| Persisted wide sums and `SumV2` are distinct evidence. | Vortex `SumV2::partial_from_sum` accepts widened i64/u64/f64. The inspected zoned writer separately registers `SumI128` when allowed. | Trace the actual persisted aggregate ID, edition and exactness into prepared evidence. Never relabel a widened `SumV2` scalar as an exact i128 total. |
| “First K dictionary codes” does not prove SQL Top-K. | Q25 selects rows, not distinct strings. A low code may occur many times, be filtered out, or occur under null ancestors. | Codes order values; selections and occurrence counts supply eligible rows. Preserve duplicates, null ordering, OFFSET and the complete ORDER BY key. |
| Scalar candidate admission needs global, filtered counts and a tie argument. | Keeping K singleton scalar keys can lose required secondary-order winners; repeated scalar values can split into singleton composite groups. HAVING and rider aggregates also constrain safe elimination. | Require an exact candidate-superset derivation for the supported typed plan. Keep ordinary aggregation when proof or profitability is absent. |
| Physical clustering is not sorting by every grouping key. | The declared order starts with CounterID/EventDate; Q04/Q08/Q09 group or distinct on UserID/RegionID. They do not match that prefix. | Consecutive equal runs can be collapsed locally wherever valid, but only verified order proves range search or global group completion. No promised query win follows from a query-number annotation. |
| ZoneWalk needs bounds, not correlation. | Phase 3 says `sort_or_correlated_col`. A correlation does not bound unseen rows; equal first keys can still lose on a secondary ORDER BY key. | Only exact conservative bounds for the full SQL ordering justify termination. Unknown bounds require continued scanning. |
| Metadata answers must compose with scans. | Phase 4 specifies per-granule integer overflow fallback but not how metadata contributions and scanned contributions merge, including cross-granule overflow and distributed partials. | One typed aggregate state combines both, preserving DataFusion wrapping/null/partial semantics. Eligibility is per aggregate and contribution, not a file-wide guess. |
| File identity alone does not identify an expression's meaning. | Proposed cache keys name expression hashes and a visibility epoch. Field-ID/schema adaptation, bound parameters, expression options, and changed visibility can change the selected rows. | Resolve semantic identity once at the owning planner/cache boundary. Equal cache keys must imply equal evaluation over the exact immutable rows. Hash alone cannot establish semantic equality. |
| Population cannot publish a partial scan as a complete selection. | LIMIT, cancellation, failure, Bloom pruning and late materialization can leave different granules unevaluated. `None` and “not evaluated” have different meanings. | Publish only proven coverage; retain unknown as unknown. A Bloom negative proves absence only for its sound predicate implication. |
| The retirement table is already incomplete. | Current `vortex_engine/` includes `memory.rs`, `morsel.rs`, `output.rs`, `ingest/locked.rs` beyond the companion table. The table also counts tests in its LOC total. | Inventory live responsibilities/callers at each replacement. Directory removal is the criterion; historical file counts and net LOC estimates are not acceptance proofs. |

The current remediation report independently documents similar producer/consumer
gaps in phases 1–2. This supports treating connected ownership as a planning
problem. It does not prove that plan wording alone caused agent shortcuts.
Its remote live-source coherence item remains `SPEC_REVISION_REQUIRED`; the
assumption “remediation lands” includes resolving it, not ignoring it here.

## Measurement findings

The local runner's `QueryTiming` retains verified output for every measured run,
and its verifier handles known ordering/LIMIT ties. Reuse this machinery. It
is a workload oracle, not coverage of arbitrary SQL, tenancy or distributed
execution. Production eligibility must remain based on typed expressions.

The runner's summary computes hot geomean from measured seconds with a 1 μs
log-domain floor. `benchmarks/clickbench/leaderboard.py::geomean_ms` instead
floors at 1 ms and its ratio divides floored times. The current official
[ClickBench scoring definition](https://github.com/ClickHouse/ClickBench#results-usage-and-scoreboards)
and [website implementation](https://github.com/ClickHouse/ClickBench/blob/main/index.html)
add 10 ms to numerator and denominator for each query ratio. These are
different metrics. Local hot sum/geomean thresholds stay fixed; a future
reader correction must distinguish raw geomean and official selected-cohort
score. Preserve old reader/version information with historical comparisons.

The plan's ClickHouse-derived host multipliers are projections, not an exact
transfer function for Wyrd: different instruction, memory and IO costs need
not scale alike. Do not refresh local acceptance thresholds from live rank.
The maintainer explicitly chose local acceptance first, manual AWS rank later.

The phase budget table and prose also disagree: `604.3 / 125` and
`718.6 / 150` are below the stated 5× improvements for Q32/Q34. Phase 4's
Q20–Q23 range varies between documents. Proposed disposition: preserve the
global thresholds, retain the table as an allocation hypothesis, and state
one exact pre-registered falsifier per experiment before execution. The user
must settle any replacement of an existing hard phase threshold.

Storage wording also needs precision: the current runner's
`measure_published_storage` sums all files under `storage_dir` into
`total_disk_bytes`, while live bytes count snapshot data objects. Metadata
therefore prevents literal byte equality even with no dead data. Preserve
the ≤7-GiB total-root cap and separately compare total/live data-object bytes
for the zero-dead claim; do not narrow the cap to Vortex payloads alone.

The [official caching rules](https://github.com/ClickHouse/ClickBench#caching)
permit source/intermediate caches but exclude result caches and warn about
intermediates near the end of execution. A predicate-selection cache consumed
by scans has a plausible general purpose; a cached whole-file filtered count
answered directly is close enough to the final result to require explicit
submission-methodology scrutiny. Calling it a selection cache alone does not
settle eligibility. Recommend retaining full reusable masks and deriving
counts from them, documenting cache-enabled/disabled ablations, and settling
official acceptability before the AWS submission claim. Do not represent this
research as approval by ClickBench maintainers.

## External grounding

- [Vortex layouts](https://docs.vortex.dev/concepts/layouts) are hierarchical
  out-of-memory structures with lazy segments. Its
  [IO subsystem](https://docs.vortex.dev/developer-guide/internals/io) already
  owns reading, scheduling and segment caching. This supports preparing
  descriptors over that path rather than adding Wyrd IO orchestration.
- [DataFusion ExecutionPlan](https://docs.rs/datafusion/latest/datafusion/physical_plan/trait.ExecutionPlan.html)
  includes properties, distribution, execution and reset behavior. It is a
  boundary to preserve, not merely an execute method to replace. Current
  upstream docs guide the model; the resolved fork remains API authority.
- [Kersten et al., PVLDB 2018](https://www.vldb.org/pvldb/vol11/p2209-kersten.pdf)
  compare vectorized and compiled execution under shared algorithms and data
  structures. Their different cache/instruction strengths support controlled
  experiments; the paper does not establish our 1,024-tile speedup or budgets.
- [ClickBench methodology](https://github.com/ClickHouse/ClickBench#caching)
  defines three runs, cold/hot distinctions and caching constraints. Local
  first-run numbers after one server restart must be labeled process-cold;
  they do not prove per-query OS-cache-cold behavior.

No leader's implementation was copied or re-audited in this pass. The
structural plan's leader measurements remain historical packet claims, not
newly verified current rankings.

## Conflicts to resolve at their owners

1. The structural plan remains the selected roadmap. A new versioned spec
   must replace remaining-phase behavioral authority explicitly, rather than
   leave four “mandatory specs” competing with it. Preserve old documents as
   historical experimental evidence.
2. Architecture's experiment exception names the earlier comparison and fresh
   storage, while the roadmap extends the maintained engine and caches. Scope
   the nextgen authorization explicitly; do not silently authorize production
   format adoption or change Parquet behavior outside the experiment.
3. Architecture requires first-access stale-object detection; “zero opens”
   metadata answers must not bypass it. The latency floor must be measured
   with that contract intact, or a changed boundary needs an explicit decision.
4. Experimental guidance says debug mini-runs precede dist builds, but the
   owning ClickBench task depends on `bench:build` and uses dist binaries.
   Recommend the existing task for small diagnostic runs and clarify the
   protocol wording. Do not invent a debug runner to bypass its owner.
5. Experimental guidance prescribes local commits and its own profile slicing;
   current user/root rules prohibit unrequested commits, and benchmark rules
   require `capacity profile`. User/root and the narrow benchmark owner win.
6. “Zero runtime guards” cannot prohibit semantic eligibility checks or input
   validation. Put proof in construction where practical; unknown encodings,
   metadata and external inputs still require correct checks/fallbacks.
7. Benchmark history and completion currently have different retention rules:
   L1 records live on `benchmark-records`, while experiment notes/snapshots
   live in this active packet, which normal completion deletes. Preserve
   durable paper evidence outside the active packet before completion; choose
   one location instead of relying on deleted links.

These are proposed owner corrections, not authority edits made by this research.
