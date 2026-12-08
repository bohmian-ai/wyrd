# Remaining conflicts: pgrust and ClickHouse evidence

Status: recommendations accepted by the maintainer for the design; not an
approved implementation specification. No code,
benchmarks or tests changed or ran in this research pass.

The maintainer's direction is to reuse the leaders' logic unless a different
implementation is demonstrably better. Apply that to algorithms and their
eligibility/proof conditions together. Preserve Wyrd's existing public SQL,
tenant, durability and resource contracts. A faster result with different
semantics is not a better implementation of the same contract.

Source identities inspected on 2026-12-08:

- pgrust `df8a9bb44e98dc01f54e383affe3980aaaef0d49`.
- ClickHouse `98ffb890bb83778215e2825f7d71dbe45e07321b`.

These source identities are not established as the builds behind any specific
leaderboard row. This pass establishes design/implementation precedent, not
that any isolated technique caused a published performance result. pgrust
algorithms remain clean-room inputs under the structural plan; no AGPL source
is copied into Wyrd. The next task packets should pin the relevant references.

## 1. AVG: metadata arithmetic versus DataFusion semantics

**Conflict.** The phase-4 matrix permits integer-input AVG from integer sums,
while pinned DataFusion coerces ordinary numeric AVG input to Float64 and
accumulates floats. Q02 averages ResolutionWidth; Q03 averages UserID. The
proposed blanket AVG scan fallback was safe but unnecessarily broad.

**Competitor evidence.** ClickHouse's
[AVG factory](https://github.com/ClickHouse/ClickHouse/blob/98ffb890bb83778215e2825f7d71dbe45e07321b/src/AggregateFunctions/AggregateFunctionAvg.cpp)
selects a typed accumulator; its
[AVG state](https://github.com/ClickHouse/ClickHouse/blob/98ffb890bb83778215e2825f7d71dbe45e07321b/src/AggregateFunctions/AggregateFunctionAvg.h)
keeps a numerator/count, merges them and provides `setSumAndCount`. Integer
accumulation can overflow, so this is not identical to DataFusion's Float64
accumulation. pgrust's
[numeric metadata answer](https://github.com/malisper/pgrust/blob/df8a9bb44e98dc01f54e383affe3980aaaef0d49/crates/gravity/lowerv4/src/ops/agg/trans/strategies/answer_num.rs)
accepts exact packed numeric sums at the matching scale, with non-null count;
special values without computed sums do not take that answer path.

**Recommendation.** Adopt typed sum/count contribution handling, with eligibility
that proves equivalence to Wyrd's actual accumulator. Do not reject every AVG,
and do not replace every AVG with exact integer arithmetic.

A proposed sufficient condition for integral AVG is exact integer statistics,
correct visible counts, and a checked whole-aggregate bound
`sum(contributing_rows * max(abs(min), abs(max))) <= 2^53`, with representable
count and the same final division. This bounds every possible intermediate
integer sum, making Float64 conversion/addition exact. It must cover all
contributions/partitions, not each granule independently. This is our proposed
equivalence argument, not a ClickHouse rule or experimentally verified Wyrd
implementation. Prove it at the typed owner, with numerical differential tests.

Small width values can qualify; large UserID values generally cannot be
assumed to qualify. For them preserve the Float64 scan. No claim is made that
Q03 can meet 0.7 ms this way. Keep the final program targets, but resolve the
per-query AVG allocation explicitly rather than changing SQL to meet it.

## 2. Condition caching: conservative granules versus exact row reuse

**Conflict.** Our plan promises None/All/Mixed masks and whole-file filtered
counts. ClickHouse's original condition cache alone cannot establish all of
those facts; an incompletely evaluated file cannot establish a total either.

**Competitor evidence.** ClickHouse's
[cache contract](https://github.com/ClickHouse/ClickHouse/blob/98ffb890bb83778215e2825f7d71dbe45e07321b/src/Interpreters/Cache/QueryConditionCache.h)
distinguishes definitely-no-match marks from potentially matching marks; it
explicitly cannot infer that every row matches. Its
[implementation](https://github.com/ClickHouse/ClickHouse/blob/98ffb890bb83778215e2825f7d71dbe45e07321b/src/Interpreters/Cache/QueryConditionCache.cpp)
initializes marks as potentially matching and changes only established
negative ranges. Its identity also accounts for settings and field mapping.

pgrust's
[condition cache](https://github.com/malisper/pgrust/blob/df8a9bb44e98dc01f54e383affe3980aaaef0d49/crates/gravity/hosts/src/ops/scan/pgrc/cond_cache.rs)
has Unknown/None/All/Mixed, row masks, sparse lists and survivor counts. Its
`part_total()` returns a value only after every granule is known. It binds
entries to their original live part owner and accounts bytes through the last
borrower. Its
[scan integration](https://github.com/malisper/pgrust/blob/df8a9bb44e98dc01f54e383affe3980aaaef0d49/crates/gravity/lowerv4/src/ops/scan/pgrc/verdict_cond.rs)
publishes only fully consumed windows, restricts reuse to immutable expressions,
and applies visibility/delete vectors after lookup.

**Recommendation.** Adopt the richer pgrust model for the promised phase-4
capability; use ClickHouse's conservative negative-only reasoning wherever
only negative evidence exists. Keep physical immutable-row predicate masks
separate from query visibility where the existing source owner supports that
separation. Apply delete/visibility masks before emitting rows or deriving a
visible count. A pre-delete part total is usable directly only when visibility
does not remove rows. Otherwise intersect masks and count survivors.

This is an existing leader design, not a novel cache experiment to invent.
Benchmark eligibility still follows official ClickBench's intermediate-cache
rules: reusable masks are the representation, final SELECT results remain
uncached. Presence in pgrust source is evidence of precedent, not proof of
which cache mode an official submission enabled or of external acceptance.

## 3. Two-pass candidate admission: abbreviated rule versus actual proof

**Conflict.** “Repeated scalar keys plus K singleton keys” omits restrictions
on tie ordering, NULLs, filters and error behavior. Arbitrary singleton choices
can lose secondary-order winners.

**Competitor evidence.** pgrust's
[scalar two-pass rule](https://github.com/malisper/pgrust/blob/df8a9bb44e98dc01f54e383affe3980aaaef0d49/crates/gravity/lowerv4/src/ops/sort/topn/strategies/twopass.rs)
retains repeated scalar keys plus enough singleton keys in the applicable tie
order, for count-descending plans whose optional secondary ordering matches
that scalar key. Its
[bare first pass](https://github.com/malisper/pgrust/blob/df8a9bb44e98dc01f54e383affe3980aaaef0d49/crates/gravity/lowerv4/src/ops/sort/topn/strategies/twopass_bare.rs)
collapses runs, admits NULL conservatively, and otherwise retains the ordinary
aggregate. A separate
[full-group count rule](https://github.com/malisper/pgrust/blob/df8a9bb44e98dc01f54e383affe3980aaaef0d49/crates/gravity/lowerv4/src/ops/sort/topn/strategies/twopass_count.rs)
keeps all groups tied at the Nth cutoff, handles OFFSET through the bound,
checks error/HAVING eligibility, and costs the second read.

**Recommendation.** Adopt the narrow proven scalar rule for matching plans,
including selected-row/global aggregation and conservative ties/NULLs. Use
ordinary exact aggregation outside it. Consider the full-group count-first
rule only where expensive rider work justifies the second pass; it is a
different optimization, not an automatic substitute for the cheap scalar pass.
Do not ask implementation to invent a universal candidate algorithm.

## 4. Sorting and Top-K: physical facts versus optimistic labels

**Conflict.** CounterID-first storage is not globally sorted by UserID or
RegionID. “Correlated column” is not a bound proving an unseen row cannot win.
First K dictionary values are not K result rows when duplicates exist.

**Competitor evidence.** ClickHouse's
[ordered aggregation](https://clickhouse.com/blog/clickhouse-release-26-07)
uses the matching sorting-key prefix; its unordered grouped LIMIT still scans
input while retaining selected groups. Its
[Top-K filtering](https://clickhouse.com/blog/clickhouse-release-26-10)
uses the current cutoff and minmax/primary-index evidence. Its
[lazy materialization](https://clickhouse.com/blog/clickhouse-gets-lazier-and-faster-introducing-lazy-materialization)
defers payload reads until rows survive filtering/sorting/limiting. pgrust's
[code MIN/MAX](https://github.com/malisper/pgrust/blob/df8a9bb44e98dc01f54e383affe3980aaaef0d49/crates/gravity/lowerv4/src/dict/minmax_code.rs)
uses code order only within its part and only under compatible collation,
then compares materialized values across parts.

**Recommendation.** Adopt those distinctions directly: prefix-proven range
search/ordered aggregation, conservative minmax Top-K pruning, occurrence-aware
dictionary row selection and late payload gathering. Local adjacent-run
folding can reduce updates without global ordering; it cannot prove a group
is complete. Keep complete ORDER BY/tie/OFFSET semantics. No novel ZoneWalk
claim based on correlation is needed.

## 5. Dictionary compute and fallibility: retain the leader's semantic boundary

**Conflict.** The speedup depends on processing codes before strings, but
eager dictionary evaluation could raise an error for a value filtered out by
the ordinary row path. Reusing only the leaf algorithm misses this boundary.

**Competitor evidence.** pgrust's
[front-light aggregation](https://github.com/malisper/pgrust/blob/df8a9bb44e98dc01f54e383affe3980aaaef0d49/crates/gravity/kernels/src/dict/strategies/front_light.rs)
counts local codes and folds touched entries with governed worker scratch;
refused admission stays on the hashed path. Its
[countwalk](https://github.com/malisper/pgrust/blob/df8a9bb44e98dc01f54e383affe3980aaaef0d49/crates/gravity/kernels/src/dict/strategies/countwalk.rs)
walks live counts and uses row evaluation when dictionary faults or unsupported
window semantics would change behavior.

**Recommendation.** Keep these algorithms as the phase-3 baseline, including
the cost/admission and error-preserving paths. Wyrd's FlatDict/Vortex reader
provides the representation; it is not justification for a different grouping
or expression engine. Exact value comparison still protects group/hash
collisions. A different algorithm needs a controlled comparison before being
called better.

## 6. “No runtime guards” versus the leaders' eligibility checks

**Conflict.** A literal ban on guards would prohibit the correctness conditions
the proposed fast paths need. This is a wording/design-ownership conflict, not
a reason to discard the optimizations.

**Competitor evidence.** The pgrust two-pass/countwalk sources above explicitly
decline unsupported shapes. Its
[metadata verdict owner](https://github.com/malisper/pgrust/blob/df8a9bb44e98dc01f54e383affe3980aaaef0d49/crates/backend/access/pgrcolumnar/pgrc_meta/src/verdict.rs)
separates exact/coarse keys by type and refuses aggregate answers without
computed-stat witnesses. ClickHouse's
[minmax rewrite](https://github.com/ClickHouse/ClickHouse/blob/98ffb890bb83778215e2825f7d71dbe45e07321b/src/Processors/QueryPlan/Optimizations/optimizeMinMaxFromStatistics.cpp)
checks the actual plan, aggregates and row-preserving projection before
enabling metadata execution.

**Recommendation.** Centralize semantic eligibility at the typed owner;
construct validated fast-path state once. Keep boundary checks for unknown
external data. Prohibit scattered symptom patches and benchmark allowlists,
not necessary eligibility checks. That follows the leaders rather than
inventing a weaker interpretation of “clean architecture.”

## 7. Execution and performance claims still need our evidence

The structural plan requires safe Rust without Cranelift JIT. pgrust's
[Gravity description](https://github.com/malisper/pgrust/blob/df8a9bb44e98dc01f54e383affe3980aaaef0d49/README.md)
includes JIT compilation, while the author describes the benefits of batching,
fusion and SIMD in an
[engine walkthrough](https://malisper.me/how-we-made-postgres-hundreds-of-times-faster-the-query-engine/).
There is no evidence here that our safe-Rust implementation is strictly faster
than that complete engine.

Recommend retaining the selected DataFusion/Vortex/safe-Rust boundaries and
adopting the demonstrated algorithms inside them, measuring dispatch,
allocations, bytes processed and full query latency. This is a constraint
adaptation, not a claim of superiority. If the target is missed, distinguish
an incomplete implementation from an execution-model limit before proposing
a different architecture. Do not silently introduce JIT or change targets.

The final program thresholds remain fixed. Q32's 604.3→125 ms and Q34's
718.6→150 ms do not equal 5×. Recommend retaining their explicit time
allocations as hypotheses and removing contradictory rounded speedup gates
when the maintainer settles the spec. Competitor source cannot prove those
predictions on our host. Likewise a ClickHouse-derived hardware multiplier
cannot establish Wyrd's AWS rank.

## Repository decisions, not competitor algorithm conflicts

- Official score/hot-run selection is settled: follow ClickBench in a future
  reader task; no fix now. Global local targets stay fixed.
- Total storage remains ≤7 GiB including metadata under the measured root;
  zero dead data compares live versus total data-object bytes. Official
  [submission rules](https://github.com/ClickHouse/ClickBench#how-to-add-a-new-result)
  also require indexes and transaction logs where applicable; the later
  submission must account for costs outside our present storage-root metric.
- Use the existing mise-owned dist small-run/profiling path; no ad hoc debug
  runner. Do not commit without instruction. These are owner-rule resolutions.
- Preserve the paper record under a lasting research location before active
  packet completion; existing L1 history keeps its own custody. No competitor
  implementation can decide our repository's retention location.
- Scope the experimental authority and retire actual callers, not a stale
  file/LOC inventory. These are Wyrd integration obligations.
- Distributed persisted-only coherence remains required phase 1–2 work under
  its separate design. These single-engine/cache sources do not prove a safe
  protocol for omitting remote live sources. It cannot be bypassed here.

The maintainer accepted these recommendations for the design. Carry them into
the eventual specification and phase tasks; do not treat that acceptance as
authorization to implement fixes now. Proof conditions still need executable
evidence during implementation. See the design notes for the clarified fusion
and phase-ownership boundaries.
