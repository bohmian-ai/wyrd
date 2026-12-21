# Wyrd Bifrost + Vortex Next-Gen Search — Authoritative Plan (`S0`–`S5`)

> **Status:** Proposed Authoritative Plan (1 single self-contained plan file; companion exploratory notes in [notes.md](notes.md)).
>
> **Design Philosophy:** SearchBench and TextBench are measurement outputs — never the design target. We are building a **general-purpose, multi-tenant, Iceberg-immutable log & full-text search engine** unified with Bifrost's columnar OLAP engine. Enforce invariants structurally where practical; retain validation at trust boundaries and runtime checks for conditions that types cannot guarantee (no benchmark-specific hacks or sidecar sync bugs).
>
> **Authority Gate (`architecture/bifrost-design.md`):** Sorted `BulkIngest` (`:209–217`, removing `422`) and `WYRD_2026_12_0` Vortex promotion are owned by [../bifrost-vortex-nextgen-olap/structural-plan.md](../bifrost-vortex-nextgen-olap/structural-plan.md) Phase 2. This packet extends `architecture/bifrost-design.md` with durable `wyrd.text.v1` text-indexing policy (`WYRD_2026_13_0`) in `S1`.
>
> **Governing Experimental Standard:** Every stage follows [agent_docs/experimental-design-implementation.md](../../../agent_docs/experimental-design-implementation.md) (one-variable controlled ablation ladder `S0`→`S5`, 9 Mandatory Rules, 6-Gate Protocol, pre-registered hypotheses in `experiment-log.md`, and machine-readable ledger in `results/ledger.jsonl`).
>
> **Companion OLAP Packet (Parallel Execution):** [../bifrost-vortex-nextgen-olap/structural-plan.md](../bifrost-vortex-nextgen-olap/structural-plan.md) — ~70% of Search (`S0`, `vortex/text/*` core + policy, `oracle/search/udf.rs`) runs in parallel with OLAP Phases 1–3, syncing at 3 thin seams (`ImmutableFileCache`, sorted `BulkIngest`, and `oracle/fused/`).

---

## 1. Targets & Competitive Landscape (1B OTel Logs)

### Primary Benchmarks
1. **[`serenedb/searchbench`](https://github.com/serenedb/searchbench):** 92 queries (`Q01–Q92`) over **1B synthetic OpenTelemetry logs** (`41 GB` Parquet / `285 GB` uncompressed, 15 columns: `Timestamp`, `TraceId`, `SpanId`, `TraceFlags`, `SeverityText`, `SeverityNumber`, `ServiceName`, `Body`, `Resource*`/`Scope*`, 3 attribute `Map`s). Covers single-term, boolean `AND`/`OR`, minimum-match, phrase/proximity, fuzzy, prefix/wildcard/regex, hybrid time+structured filters, `count`, `group_by` faceting, `recent` (`ORDER BY Timestamp DESC LIMIT N`), **BM25 `top_k`**, and **`Q84–Q92` `trace_id` joins**. 3 tries `[cold, hot, hot]` with engine restart + `drop_caches`, 60 s timeout, scored by geomean relative to fastest (`1.00×`).
2. **[`ClickHouse/TextBench`](https://github.com/ClickHouse/TextBench):** Upstream 1B/10B/50B OTel logs suite (`Q01–Q83` subset without BM25/joins).
3. **Datadog Cold-S3 Track:** 57-query subset on the same 1B OTel logs in S3 with caches cleared (Datadog BYOC ran `~2.6×` faster than ClickHouse OSS S3+text-index, `~12×` faster than OpenSearch, `~15×` faster than DuckDB).
4. **Bonus Synergy — [`ClickHouse/JSONBench`](https://benchmark.clickhouse.com/json/):** 1B Bluesky JSON docs, directly accelerated by `WyrdVariant` sparse subcolumn tuning in `S4b`.

### Competitive Baseline (1B OTel Logs, `serenedb/searchbench`)

| Engine | Geomean *(lower = better)* | Load Time | On-Disk Size | Architecture Note |
|---|---:|---:|---:|---|
| **SereneDB (#1)** | `1.11×` | `310 s` | `112 GB` | IResearch inverted index + Meta Velox columnar |
| **ClickHouse-sorted (#2)** | `2.24×` | `401 s` | `167 GB` | `(ServiceName, Timestamp)` sort (**4.3×** vs unsorted `9.60×`) + `.idx`/`.dct`/`.pst` FST+Roaring `text` index |
| **Quickwit (#3)** | `2.65×` | `6,735 s` | `128 GB` | Immutable Tantivy splits + single S3 `Range GET` hotcache footer |
| **Elasticsearch** | `3.45×` | `11,911 s` | `153 GB` | Slow load, large footprint |
| **VictoriaLogs** | `26.51×` | `5,565 s` | `50.2 GB` | Bloom filters only — smallest disk, but loses **20×+** on high-freq terms, boolean/phrase, BM25, and joins |

### Hypothesis Targets (Unverified Until Measured at Gate 4/5)
- **SearchBench Geomean (92q, local SSD):** **`<= 1.00×`** *(beat SereneDB `1.11×` and ClickHouse-sorted `2.24×`)*
- **Cold-S3 Track (57q, caches cleared):** **Beat ClickHouse OSS by `>= 3×` and match/beat Datadog BYOC**
- **Load + Index Time (1B rows):** **`<= 250 s`** *(beat SereneDB `310 s` and ClickHouse `401 s`)*
- **Total On-Disk Size (data + text index):** **`<= 90 GB`** *(projected `~60–72 GB`; beat SereneDB `112 GB`, Quickwit `128 GB`, ClickHouse `167 GB`)*
- **Zero Regressions:** `mise run verify:bifrost` PASS, ClickBench (`bifrost-vortex-nextgen-olap`) zero regression, `benchmark:l1:bifrost-writes` (50-tenant / skewed OTLP) and `benchmark:l1:bifrost-reads` (7/7 over Parquet) PASS, including cancellation/OOM cleanup and healthy sibling-tenant progress.

---

## 2. Non-Negotiable Engineering Rules & Explicit Exclusions

### Engineering Rules
- Zero `unsafe` in `wyrd-vortex` (`unsafe_code = "deny"`), zero `cfg(target_os)` gating, zero `#[allow]`/`#[expect]`, complete rustdoc (`# Errors`, `# Panics`, including on tests), no plan/stage comments in production code.
- **One code path** across self-hosted, multi-tenant SaaS, and enterprise cloud; strict tenant isolation via `VortexSeal` and `Caller.data_tenant_id`; zero cross-tenant sharing of indexes, caches, or buffers.
- Every builder/reader allocation is charged to Bifrost's shared `MemoryPool` before allocation, with bounded streaming RAM and zero unevictable duplicate caches.
- **Build & benchmark discipline:** **NEVER set `CARGO_TARGET_DIR`**, and **only run benchmarks through repository `mise` commands** (never invoke benchmark scripts or ad hoc `cargo build` commands directly).
### Mandatory Implementation & Review Rules (Verbatim from `experimental-design-implementation.md`)
1. **No monoliths:** Focused, well-structured modules (~300–600 LOC soft cap per implementation file) inside the narrowest owning crate.
2. **Reusable zero-cost abstractions:** Extend existing owners (`BifrostVortexWriter`, Scribe's bounded sorter, Vortex's coalesced I/O driver, dynamic-filter plumbing) via generic composition — never duplicate logic across engines or shapes.
3. **Research when in doubt:** Spawn a read-only Gemini Neon researcher before guessing on architectural trade-offs or lingering bottlenecks.
4. **Structural invariants over fragile hacks:** Enforce invariants structurally where practical; retain validation at trust boundaries and runtime checks for conditions that types cannot guarantee (zero benchmark-specific hacks or query allowlists).
5. **Mandatory Codex review (fed Gate 2b `samply` profile) before `dist` runs:** Every stage must pass Gate 1 + Gate 2 (`debug` 1M `--verify` + `--profile cpu`) and an independent **Codex review** fed the Gate 2b profile evidence before local commit or `dist` benchmarking.
6. **Log every hypothesis & result:** Pre-register hypotheses and record every measured result, root cause, and falsified attempt in [experiment-log.md](experiment-log.md) and [results/ledger.jsonl](results/ledger.jsonl).
7. **Consult predecessor DBs for inspiration:** Reference SereneDB/IResearch, ClickHouse, Lucene, Tantivy/Quickwit, DuckDB, and CedarDB when designing or diagnosing hot paths.
8. **Gemini Neon diagnosis before discarding a tested implementation:** Before reverting or discarding an underperforming stage, have a Gemini Neon diagnostician inspect the implementation + `samply` profile so wiring bugs are never mistaken for falsified ideas.

### Explicit Exclusions (Not Building in This Packet)
- **No embedded Tantivy sidecar** (Quickwit's `6,735 s` 1B load time proves document-oriented `IndexWriter` + separate doc-store/fast-fields is the wrong fit for columnar Bifrost).
- **No separate search engine / sidecar service** (breaks single-engine Iceberg immutability and doubles disk footprint).
- **No dictionary-attached trigram indexes on unique log messages** (falsified in `bifrost-vortex-nextgen-olap/revision-plan.md`).
- **No premature optional position lists (`.pos`) or shredded-Variant-leaf text indexing** in `S1` (revisit only if measurements prove they are needed).
- **No agent-run cloud benchmarks** (`S5` AWS/GCP cloud replication is **manual-only by the user**).

---

## 3. Architecture & Existing Owners (Subsystem Reference — See Section 5 for Execution Order)

### A. Dependency on OLAP `structural-plan.md` (Zero Duplicate Work)
- **OLAP Phase 1 (`storage/file_cache.rs` — `ImmutableFileCache` + Warm Dispatch Floor):** Owns the single `(DataTenantId, ObjectIdentity)`-keyed, `MemoryPool::try_grow`-bounded immutable-file cache and eliminates the warm dispatch floor (`<= 0.6 ms` on `Q00`/`Q06`). Search plugs `wyrd.text.v1` Hotcache Footer & `.dct` caching into `ImmutableFileCache` (no separate `RangeCache` glue).
- **OLAP Phase 2 (`bulk/cluster_sort.rs` + `WYRD_2026_12_0` + `bifrost-design.md:209–217`):** Owns sorted `BulkIngest` (globally disjoint sorted files with stamped Iceberg `SortOrder`, removing the `422`), two-layer disk-only `Zstd-3`, and `8,192`-row granules. Search does **not** rebuild sorted `BulkIngest`.
- **OLAP Phase 3 (`oracle/fused/`):** Replaces legacy `oracle/vortex_engine/` (which OLAP Phase 5 deletes to `0 LOC`). Search builds `Bm25TopKScanExec` and `recent` integration on `oracle/fused/`, never on `oracle/vortex_engine/`.

### B. Native Vortex Inverted Index (`wyrd.text.v1`, `S1`)
- **Existing owner:** `crates/vala/vala-bifrost-redux/src/vortex/` (`edition.rs`, `mod.rs`, mirroring `bloom/`).
- **Authority & Durable Policy Chain:** Extend `architecture/bifrost-design.md` with durable `wyrd.text.v1` text-index policy. Extend the full durable table-policy chain — `wyrd-spec` (`PhysicalLayoutWire`, `PhysicalLayoutEdit`), `catalog/layout.rs`, `catalog/alteration.rs`, retained Iceberg definitions, promotion evidence, field IDs (preserving rename/type-change safety), tokenizer configuration, and SDK projections. A deployment default must never silently mutate an existing `table_version`.
- **Edition boundary:** `WYRD_2026_11_0` is `immutable: true` (`edition.rs:48-69`), and `WYRD_2026_12_0` is claimed by OLAP Phase 2. Register `wyrd.text.v1` in **`WYRD_2026_13_0`** (stacking cleanly on top of `WYRD_2026_12_0`); tables without text-indexed columns stay on `CORE_2026_08_3` + `WYRD_2026_11_0`/`12_0`.
- **Single-file Iceberg unity:** `wyrd_table_strategy` wraps each `text_index_columns` UTF-8 column in `WyrdTextIndexStrategy`, flowing identically through **Scribe**, **`BulkIngest`**, and **Forge compaction** via `BifrostVortexWriter`.
- **100% Exact Completeness Invariant (No Overflow-Bloom, No Silent Token Drops):**
  - Charge index accumulation to Bifrost's shared `MemoryPool` before allocation.
  - **Enforce completeness by rolling/closing the output file before losing completeness** when the per-file index memory budget is reached (never drop tokens and never leave a partially indexed dictionary).
  - **Single-oversize-document rule:** If a single document alone exceeds the per-file index memory budget, write that file with explicit `index_state = Unindexed` metadata so readers fall back to exact residual scan for that file (zero false negatives, zero OOM).
  - Select accumulator internals (arena/radix vs. compact hash) via measurements inside this fixed correctness contract.
- **On-Disk 3-Part Segment Layout (`WTX1`):**
  1. **Hotcache Footer Segment (explicitly bounded, cached & charged through `ImmutableFileCache` in `storage/file_cache.rs`):**
     - Per-column BM25 stats (`doc_count: u64`, `non_null_doc_count: u64`, `total_tokens: u64`, `tokenizer_version: u16`, `index_state`).
     - File-level Split-Block Term Bloom filter (bounded size) for fast negative file pruning.
     - **Bounded sparse `.idx`:** Every `K`-th sorted term (capped max key prefix length + bounded total `.idx` bytes, dynamically widening stride `K` if needed so footer bytes stay strictly bounded even with long tokens). Reader caching holds a charged `ImmutableFileCache` `MetadataReservation` (never an unevictable duplicate `OnceCell`).
  2. **Block-Partitioned Front-Coded Sorted Dictionary (`.dct`, 16–32 KiB blocks):** Point lookups and prefix scans fetch only the matching `.dct` blocks via Vortex's existing coalesced I/O driver (`vortex-io/src/segments/file.rs:291` — no second I/O scheduler).
  3. **Unified 128-Doc SIMD Bitpacked `(doc_delta, tf - 1)` Postings + Upward-Safe BMW Block Header + 1-Byte `SmallFloat` Norms:**
     - Tiny lists (`<= 8` postings): inline `(doc_delta, tf)` VarInt directly in `.dct`.
     - Larger lists: 128-doc SIMD bitpacked `(doc_delta, tf - 1)` blocks (when `tf == 1`, `bit_width == 0` → 0 bytes) with a skip/BMW block header `(last_doc_id: u32, block_len: u16, max_tf_upper: SmallFloatCeilU8, min_norm_byte: u8)` — **`max_tf_upper` uses ceiling `SmallFloat` encoding covering the full `u32` TF range (`0..=2^31`, with explicit upward-safe overflow ceiling to `u32::MAX` beyond representable range)** so block/file BM25 bounds never underestimate even for `tf >= 65,536`.
     - **1-byte `SmallFloat` (`intToByte4`) doc-length norms** per row (with `0` for null/empty documents) — declared as the canonical BM25 length representation so indexed and exhaustive reference evaluations match bit-for-bit.
     - **Position-free phrase matching:** `match_phrase` evaluates exact posting `AND` intersection + exact residual phrase check on surviving `body_text` rows.

### C. Sound SQL Search Surface & `vortex-scan` V2 Posting Pushdown (`S2`)
- **Existing owners:** `crates/vala/vala-bifrost-redux/src/oracle/{session.rs,vortex_scan.rs}`, `crates/vala/vala-bifrost-redux/src/vortex/text/`.
- **Session coverage:** Register all search UDFs on **every** Oracle session builder (both `OracleSessionTemplate` AND analytical leader sessions noted at `oracle/session.rs:1`) and wire distributed expression/plan serialization.
- **Explicit Search UDFs & Reference Semantics:**
  - `has_token(col, term)`, `has_all_tokens(col, terms)`, `has_any_tokens(col, terms)`, `match_phrase(col, phrase)` — plus any additional operators required by the pinned 92-query SearchBench mapping completed in `S0` (minimum-match, proximity, fuzzy, token-level wildcard `ts_like`).
  - **Every UDF has an exact unindexed CPU reference implementation** (handling SQL 3-valued logic / `NULL`, negation `NOT`, empty token arrays, Unicode, and `tokenizer_version`) so legacy/unindexed files, live Scribe rows, and `--verify` parity tests all evaluate identically.
- **Sound Standard-SQL Pushdown Rules (Zero False Negatives):**
  - Strictly separate whole-token UDFs from substring SQL (`LIKE`, `ILIKE`, `regexp_like`).
  - **Necessary-condition invariant:** Push down an index pre-filter ONLY when mathematically guaranteed to be a superset of matching rows (e.g., `.dct` prefix expansion for `LIKE 'conn%'`, never naive exact-token lookup for `ILIKE '%timeout%'` or `regexp_like(..., 'conn[0-9]+ timeout')` where `'timeout123'` or `'conn123'` would be missed!). Unprovable patterns stay on residual scan.
  - Handle escaped wildcards (`\%`, `\_`), `NOT LIKE`, and `NULL` under strict SQL 3VL.
- **`WyrdTextPlanVTable` (`vortex-scan` V2):** Hooks `reduce_parent` to evaluate lazy leapfrog intersections over 128-doc bitpacked postings and intersect the resulting `Mask` with `Zoned` time-range pruning before reading `body_text`.

### D. Complete-Corpus BM25 (`S3`), General `Recent` Top-K & Dynamic-Filter Join Pushdown
- **Existing owners:** `crates/vala/vala-bifrost-redux/src/oracle/search/`, `crates/vala/vala-bifrost-redux/src/oracle/fused/` (OLAP Phase 3 replacement for legacy `oracle/vortex_engine/`), `vortex-datafusion/src/persistent/opener.rs` & `v2/dynamic_filters.rs`.
- **Canonical BM25 Contract (Per-Column, Complete Snapshot-Bound Corpus):**
  - Standard Okapi BM25: `k1 = 1.2`, `b = 0.75`, smoothed RSJ IDF `ln(1 + (N - df + 0.5) / (df + 0.5))`, `SmallFloat` quantized doc length (`256`-entry `f32` LUT).
  - **Per-column corpus:** `N`, `avgdl`, and `df(t)` are computed per scored column over the **complete snapshot-bound Oracle cut** — including **published Iceberg files, hot Scribe objects, live Scribe memtable rows, AND legacy/unindexed files** (`oracle/exec.rs:2972`). Structured `WHERE` filters restrict eligible output rows (`allowed_mask`) without distorting global corpus IDF (matching Lucene/SereneDB/SearchBench). Null/empty documents have `tf = 0` and score `0.0`.
  - **Non-Top-K & General SQL Forms:** `bm25(col, query)` works in `SELECT bm25(...)` without `LIMIT`, ascending `ORDER BY`, `OFFSET`, aliases, and multiple scored columns — executing Phase-1 global stats + per-row scoring (without BMW pruning) when the query shape is not a descending Top-K.
  - **Distributed Oracle Protocol (Query-Wide Stats in Oracle, Never Single-Process-Only):**
    1. **Phase-1 Stats Barrier:** Coordinator collects per-partition `(N_p, total_tokens_p, df_p(t), max_tf_p(t), min_norm_p(t))` from all peer workers (exact from `wyrd.text.v1` footers/`.dct` for indexed files; computed via fast column scan for any live/unindexed tail), sums exact global `(N, avgdl, df(t))`, and broadcasts the immutable `GlobalBm25Stats` payload to all workers.
    2. **Phase-2 BMW Execution:** Workers sort assigned files by `file_max_score_i` descending and run Block-Max WAND with `allowed_mask`. A competitive score threshold may be published **only after `K` eligible rows have passed ALL residual/mask predicates**, and **equal-score candidates (`score == threshold`) are never pruned** when secondary ordering/tie-breakers apply. Local worker heaps merge deterministically at the coordinator with consistent secondary tie-breaking.
- **`Recent` (`ORDER BY Timestamp DESC LIMIT N`):** Keep general Top-K in `oracle/fused/` (monotonic `ZoneWalk` early-stop only when remaining-source timestamp bounds prove no unseen row can win across services, overlapping files, hot objects, and live rows).
- **`trace_id` Join Pushdown (`Q84–Q92`):** Extend Vortex's **existing** dynamic-filter plumbing (`persistent/opener.rs` & `v2/dynamic_filters.rs`) rather than building a standalone `semi_join_bloom.rs`. Publish a dynamic filter only after complete build-side materialization across all build partitions; retain exact hash-join evaluation; bypass pruning safely if missing, incomplete, incompatible, null-sensitive, or oversized.

### E. Standalone Zero-Setup UX — Auto-Managed Embedded Postgres (`S0`)
- **Existing owner:** `crates/wyrd/wyrd-server/src/boot/embedded_postgres.rs` (~200 LOC, **0 new Cargo dependencies** — reuses `reqwest`, `sha2`, `tar`/`flate2`, `tokio::process::Command`, `sqlx`).
- **Behavior:** Completely bypassed whenever `DATABASE_URL` is set (production/SaaS 100% unchanged); fails fast if multi-replica/cluster mode is configured without `DATABASE_URL`. When `DATABASE_URL` is unset in standalone mode, resolves pinned PG binaries (sibling `postgres/` → `~/.cache/wyrd/postgres/` → `PATH` → one-time SHA-256-verified tarball download for `linux-x86_64`, `linux-arm64`, `darwin-arm64`), runs `initdb -D <data-dir>/pgdata -U postgres --auth=trust --encoding=UTF8`, bootstraps a **non-superuser** `wyrd` application role + creates the `wyrd` database (satisfying `architecture/wyrd-security-posture.md:37`), starts `postgres` bound strictly to `127.0.0.1:<free-port>`, and stops cleanly via `pg_ctl -m fast stop` on shutdown (rejecting UID 0 `root`). Makes `wyrd-server`, `benchmarks/searchbench/`, and `benchmarks/clickbench/` **100% Docker-free and single-command**.

---

## 4. Module & Crate Ownership Map (Zero Monoliths — Soft Cap ~300–600 LOC/File)

| Crate / Path | Owner Role & Modules | Stage |
|---|---|---|
| **`architecture/bifrost-design.md`** | Authority update: `wyrd.text.v1` text-index policy (`WYRD_2026_13_0`); sorted `BulkIngest` (`:209–217`) & `WYRD_2026_12_0` are owned by OLAP Phase 2. | `S1` |
| **`crates/wyrd-spec/`** + **`crates/vala/vala-bifrost-redux/src/catalog/{layout,alteration}.rs`** | Durable `text_index_columns` policy across `PhysicalLayoutWire`, `PhysicalLayoutEdit`, retained Iceberg definitions, field IDs, tokenizer config, and SDK projections. | `S1` *(parallel)* |
| **`crates/vala/vala-bifrost-redux/src/vortex/text/`** *(mirrors `vortex/bloom/`)* | `mod.rs` (`WTX1` header/metadata), `tokenize.rs` (tokenizer + `SmallFloat`), `postings.rs` (128-doc SIMD `(doc_delta, tf-1)` + upward-safe BMW skip + leapfrog), `dict.rs` (16–32 KiB `.dct` + bounded Hotcache Footer), `writer.rs` (`WyrdTextIndexStrategy`, `MemoryPool` completeness roll), `reader.rs` (`TextIndexReader` over `ImmutableFileCache` & Vortex I/O driver), `plan.rs` (`WyrdTextPlanVTable`), `bm25.rs` (canonical BM25 math & BMW kernel), `tests.rs`. | `S1`–`S3` *(core parallel; cache syncs w/ OLAP P1)* |
| **`crates/vala/vala-bifrost-redux/src/vortex/{edition.rs,mod.rs}`** | Register `WYRD_2026_13_0` (`wyrd.text.v1`), add `text_index_columns` to `VortexWriterOptions`, wire `WyrdTextIndexStrategy` in `wyrd_table_strategy`. | `S1` |
| **`crates/vala/vala-bifrost-redux/src/tables/logs/records.rs`** | Enable `body_text` in default `bifrost.logs.records` `text_index_columns` (only for new tables/versions, never mutating existing versions). | `S1` |
| **`crates/vala/vala-bifrost-redux/src/oracle/search/`** | `mod.rs` & `udf.rs` (all search UDFs + unindexed CPU fallbacks + sound `SearchExprConverter`, registered on all Oracle sessions incl. analytical leaders), `bm25_plan.rs` (distributed Phase-1 global-IDF barrier + `Bm25TopKScanExec` built on `oracle/fused/`, syncing w/ OLAP Phase 3). | `S2` *(UDFs parallel)*, `S3` *(syncs w/ OLAP P3)* |
| **`vortex` fork** *(only generic hooks)* | Extend existing dynamic-filter plumbing (`persistent/opener.rs`, `v2/dynamic_filters.rs`) and any generic `PlanVTable` / `ScalarUdfConverter` hooks — zero Wyrd policy in `vortex`. | `S2`–`S3` |
| **`crates/wyrd/wyrd-server/src/boot/embedded_postgres.rs`** | Auto-managed standalone embedded Postgres lifecycle (~200 LOC, `0` new Cargo deps, non-superuser `wyrd` role + `wyrd` DB, Docker-free local & benchmark UX). | `S0` |
| **`benchmarks/searchbench/`** + **`crates/wyrd/wyrd-capacity/src/bin/capacity/searchbench.rs`** | Self-contained Docker-free SearchBench runner (using standalone `wyrd-server` embedded PG, pinned upstream revision, all 92 queries mapped, `1M` / `100M` / `1B` tiers). | `S0` |

---

## 5. Implementation Order — Controlled Ablation Ladder (`S0`–`S5`) & Parallel Sync Points

> **This table defines the exact step-by-step implementation order (one variable per ablation stage).**
> - **Parallel execution with OLAP (`structural-plan.md`):** `S0`, `S1` core (`vortex/text/*` + `wyrd-spec`/`catalog`), and `S2` UDFs (`oracle/search/udf.rs`) have zero file overlap and run in parallel immediately.
> - **3 OLAP Sync Points:** (1) `S1` reader caching snaps onto **OLAP Phase 1** (`ImmutableFileCache`), (2) `S1` full sorted+indexed load snaps onto **OLAP Phase 2** (sorted `BulkIngest` + `WYRD_2026_12_0`; `S1a` is dropped), (3) `S3` `Bm25TopKScanExec` snaps onto **OLAP Phase 3** (`oracle/fused/`, avoiding legacy `vortex_engine/`).
> - Agent work ends after `S4b` passes all local targets. **`S5` (AWS/GCP cloud replication) is manual-only by the user — agents must never run cloud benchmarks.**

| Stage | Scope & Deliverables (1 Variable Per Stage) | OLAP Sync | Hypothesis Target | Verification Gate |
|---|---|---|---|---|
| **`S0` — Auto-Managed Embedded PG, SearchBench Harness & Control Baseline** *(START HERE — PARALLEL)* | Land `wyrd-server/src/boot/embedded_postgres.rs` (~200 LOC, `0` new Cargo deps, non-superuser `wyrd` role + `wyrd` DB per `wyrd-security-posture.md:37`) so `wyrd-server` and benchmarks are 100% Docker-free; pin exact `serenedb/searchbench` commit; map all 92 queries to exact Wyrd SQL semantics + unindexed reference verification; build self-contained `benchmarks/searchbench/` adapter wired into `mise.toml` (`1M` / `100M` / `1B` tiers, cold `drop_caches` + hot). Record `S0` baseline in `results/ledger.jsonl` & `experiment-log.md`. | None *(fully parallel)* | Docker-free standalone `wyrd-server` + reproducible `S0` control + pinned 92-query contract | Gates 1–3 (`shellcheck`, embedded-PG boot/restart/non-superuser tests, Codex review) + `S0` baseline recorded |
| **`S1` — `wyrd.text.v1` Immutable Vortex Inverted Index (`WYRD_2026_13_0`)** | Update `architecture/bifrost-design.md` (text-index policy); extend durable policy chain (`wyrd-spec`, `catalog/{layout,alteration}.rs`, retained definitions); add `WYRD_2026_13_0` + `vortex/text/` (`WTX1` 128-doc bitpacked `(doc_delta, tf-1)`, upward-safe `SmallFloatCeilU8` `max_tf_upper`, `SmallFloat` norms, 16–32 KiB `.dct`, bounded Hotcache Footer cached in `ImmutableFileCache`, completeness roll / `Unindexed` oversize fallback); wire Scribe, `BulkIngest`, Forge, and `bifrost.logs.records`. | Core parallel; cache → **OLAP P1**; 1B sorted load → **OLAP P2** | 1B load **`<= 250 s`**; disk **`~60–72 GB`** (`<= 90 GB`) | Gates 1–4 (`verify:bifrost`, 1M/100M load+size via `mise`) + **L1 Checkpoint #1: 1× `mise run benchmark:l1:bifrost-writes`** (proves zero 50-tenant / skewed write regression, OOM cleanup, sibling progress) |
| **`S2` — `vortex-scan` V2 Posting Pushdown & Sound SQL Search Surface** | Implement `WyrdTextPlanVTable` (`vortex-scan` V2 `reduce_parent`, lazy leapfrog intersection + `Zoned` time-range pruning); register all mapped SearchBench UDFs + unindexed CPU fallbacks on **all** Oracle sessions (incl. analytical leaders) + sound necessary-condition `LIKE`/`ILIKE`/`regexp_like` pushdown. | UDFs parallel; scan wiring after `S1` | `Q01–Q83` filter, `count`, `group_by`, `recent` drop from scan-bound to **sub-50 ms** | Gates 1–4 (1M/100M/1B SearchBench `--verify` via `mise`, `verify:bifrost`; no L1 sweep) |
| **`S3` — Distributed Global-IDF BM25 BMW & Dynamic-Filter Join Pushdown** | Implement distributed Phase-1 complete-corpus stats barrier (published + hot + live + legacy) + Phase-2 `Bm25TopKScanExec` built on `oracle/fused/` (upward-safe BMW, `allowed_mask`, threshold after `K` eligible rows, tie-safe secondary order, non-Top-K fallback); timestamp-bound-safe `recent` Top-K; extend Vortex's existing dynamic-filter plumbing (`persistent/opener.rs`, `v2/dynamic_filters.rs`) for `Q84–Q92` `trace_id` joins. | Top-K host → **OLAP P3** (`oracle/fused/`) | Full 92-query SearchBench geomean **`<= 1.00×`** (beating SereneDB `1.11×` & ClickHouse `2.24×`) | Gates 1–4 (92/92 parity + 100M/1B SearchBench via `mise`, distributed parity, `verify:bifrost`, `capacity profile`; no L1 sweep) |
| **`S4a` — Log Compression & Cold-I/O Roofline** | Tune log-body Vortex compression (on top of OLAP Phase 2's two-layer Zstd-3) and submit text segment reads through Vortex's existing coalesced I/O driver (`vortex-io/src/segments/file.rs:291`). Measure cold `Range GET` count & bytes read and file-size sensitivity (`~2 GiB` vs larger). | Stacks on **OLAP P2** | Disk **`<= 90 GB`**; Cold-S3 `Range GET` profile beats ClickHouse OSS `>= 3×` | Gates 1–4 (100M/1B cold-cache verification via `mise`, `verify:bifrost`) |
| **`S4b` — `WyrdVariant` Sparse Subcolumn Tuning & Final Local Closeout** | Tune `WyrdVariant` sparse subcolumn access on `LogAttributes`/`ResourceAttributes`/`ScopeAttributes` (also accelerates `JSONBench`); final quiet-host 1B local confirmation. | Stacks on **OLAP P3–P5** | All local targets met with zero regressions | Full Gates 1–5 via `mise`: 1B SearchBench (92q) + `verify:bifrost` + ClickBench check + **L1 Checkpoint #2: 1× `benchmark:l1:bifrost-reads` (7/7) + 1× `benchmark:l1:bifrost-writes`** |
| **`S5` — External Cloud Replication (`n2-standard-32` / Graviton4 S3)** *(MANUAL — USER ONLY, OUT OF AGENT SCOPE)* | **Manual step executed by the user** (never run by an agent): run `benchmarks/searchbench/` on GCP `n2-standard-32` and AWS Graviton4 + S3 for official publication. | None *(manual)* | Official SearchBench & TextBench submission | User-run official results + paper replication |

---

## 6. Ordered User-Journey Scenarios (Test-First Order)

Every stage proves its behavior end-to-end (real SDK/HTTP → `WyrdTestServer` + repository Postgres → Oracle/Vortex → SDK) before relying on unit tests:

1. **Journey 1 — Sorted Bulk Ingest & Exact Single-Term / Boolean Search (`S1` + `S2`):**
   - *Flow:* Tenant loads OTLP logs via both `write_batch` and sorted `BulkIngest`, then queries `has_token`, `has_all_tokens`, `has_any_tokens` with a `time_unix_nano` window.
   - *Cases:* Case-insensitivity, SQL 3VL (`NULL`, `NOT`), empty token arrays, zero-match pruning, multi-tenant isolation, `MemoryPool` completeness file-roll + single-oversize-doc `Unindexed` fallback (`pool.reserved() == 0` on OOM, healthy sibling-tenant progress), Forge compaction preserving `wyrd.text.v1`, durable `PhysicalLayoutEdit` alter/rename/type-change preserving historical definitions.
2. **Journey 2 — Phrase, Prefix, Wildcard & Sound Substring SQL (`S2`):**
   - *Flow:* Tenant runs `match_phrase(body_text, 'connection refused')`, `body_text LIKE 'conn%'`, `body_text ILIKE '%timeout%'`, and `regexp_like(body_text, 'conn[0-9]+ timeout')` (plus mapped min-match/proximity/fuzzy/wildcard operators from `S0`).
   - *Cases:* Zero false negatives (`'timeout123'` matches `ILIKE '%timeout%'`; `'conn123 timeout'` matches `regexp_like`), escaped wildcards, non-adjacent words rejected by phrase residual check, Unicode boundaries.
3. **Journey 3 — Faceted `GROUP BY` & Timestamp-Safe `Recent` Top-K (`S2` + `S3`):**
   - *Flow:* Tenant runs faceted `GROUP BY service_name, severity_text` and `ORDER BY time_unix_nano DESC LIMIT 100` across multiple `(ServiceName, Timestamp)`-sorted files + live Scribe rows.
   - *Cases:* Overlapping timestamps across services/files/live tail (proving no premature termination drops newer rows), ties, `LIMIT 0`, distributed `Partial` parity.
4. **Journey 4 — Complete-Corpus Distributed BM25 Top-K & General SQL Forms (`S3`):**
   - *Flow:* Tenant runs `SELECT trace_id, body_text, bm25(body_text, 'database timeout') AS score FROM ... WHERE ... ORDER BY score DESC, trace_id ASC LIMIT 20` across published + hot + live Scribe rows + legacy unindexed files (single-node AND distributed Oracle).
   - *Cases:* Exact parity against canonical `SmallFloat` exhaustive reference; `tf = 65,536` upward-safe bound; repeated query terms; null/empty docs; selective residual filters (threshold raised only after `K` eligible rows); equal-score tie preservation; non-`LIMIT` `SELECT bm25(...)`, ascending order, `OFFSET`, multiple columns, analytical leader session.
5. **Journey 5 — Partitioned `trace_id` Join with Dynamic-Filter Pushdown (`S3`):**
   - *Flow:* Tenant joins filtered error logs against full logs/spans on `trace_id` (`Q84–Q92`).
   - *Cases:* Partitioned build side, delayed build completion, empty build side, null join keys, oversized build side safely bypassing pruning with exact join parity.
6. **Journey 6 — Cold Object-Store & Mixed-Edition Table (`S1` + `S4a` + `S4b`):**
   - *Flow:* Restart server with empty `ImmutableFileCache` over object store; query a table containing `WYRD_2026_13_0` indexed files alongside legacy `WYRD_2026_11_0`/`12_0` unindexed files + `WyrdVariant` attributes.
   - *Cases:* Bounded Hotcache + `.dct` reads through Vortex's coalesced I/O driver, zero duplicate unevictable caches, clean residual fallback on legacy files.

---

## 7. Mandatory 6-Gate Experimentation & Verification Protocol

1. **Gate 1 — Unit, Parity, Distributed `Partial`, OOM & Clippy:**
   `mise run fmt`, `cargo clippy --locked -p vala-bifrost-redux --tests -- -D warnings`, focused `cargo nextest` for `vortex::text`, `oracle::search`, `vortex_engine`, `bulk`, and `catalog` (plus owning tests in `vortex`/`datafusion` when touched). Assert `pool.reserved() == 0` on OOM.
2. **Gate 2a & 2b — Fast `debug` 1M-Row SearchBench Mini-Run (`--verify` + `--profile cpu`):**
   Verify 92/92 parity and confirm new `wyrd.text.v1` / `WyrdTextPlanVTable` / BMW symbols appear in top `samply` frames **before** spending ~11 min on a `dist` LTO build.
3. **Gate 3 — Independent Codex Code Review & Remediation (Fed Gate 2b Profile):**
   Mandatory independent **Codex review** using the owning repo's review skill (`.agents/skills/wyrd-task-review/SKILL.md` for `wyrd-vortex`, `vortex/.agents/skills/vortex-review/SKILL.md` for `vortex`, `datafusion/.agents/skills/datafusion-review/SKILL.md` for `datafusion`), **explicitly fed the Gate 2b `samply` CPU profile summary and top frames alongside the diff**, auditing correctness, multi-tenant isolation, memory accounting, **overengineering, invented complexity, and added bottlenecks**. Fix all findings and re-review to **PASS**.
4. **Gate 4 — Quiet-Host `dist` SearchBench Measurement (100M dev / 1B milestone) + `samply`:**
   Commit locally first, verify quiet host, run SearchBench (cold `drop_caches` + hot), slice `samply` profiles, and record results + verdicts in `results/ledger.jsonl` and `experiment-log.md`.
5. **Gate 5 — Selective L1 Sweeps (2 Checkpoints Only) & Full Parity:**
   - `mise run verify:bifrost` runs at every stage.
   - **L1 Checkpoint #1 (after `S1`):** `1× mise run benchmark:l1:bifrost-writes` (proves zero 50-tenant / skewed OTLP write regression).
   - **L1 Checkpoint #2 (final closeout after `S4b`):** `1× mise run benchmark:l1:bifrost-reads` (7/7 over Parquet) + `1× mise run benchmark:l1:bifrost-writes` + ClickBench regression check.
6. **Rule #8 (Before Any Revert):** If a stage underperforms at Gate 4, spawn a Gemini Neon diagnostician to inspect implementation + `samply` profile before discarding or reverting.

---

## 8. Paper Provenance & Change Packet Index

| File | Role |
|---|---|
| [plan.md](plan.md) | **Authoritative single source of truth** (this document): `S0`–`S5` ablation ladder, module map, user-journey scenarios, 8 Mandatory Rules, 6-Gate Protocol. |
| [experiment-log.md](experiment-log.md) | Chronological Pre-Register → Measure → Verdict experiment log with commit SHAs, `samply` diagnoses, and falsified hypotheses. |
| [results/ledger.jsonl](results/ledger.jsonl) | Machine-readable JSONL ledger (1 row per measured run across `S0`–`S5`, seeded with competitive baselines). |
| [research/searchbench-competitive-and-bm25-audit.md](research/searchbench-competitive-and-bm25-audit.md) | Primary-source SearchBench/TextBench/Datadog leaderboard & BM25/posting-format byte-math audit. |
| [research/bifrost-telemetry-search-inventory.md](research/bifrost-telemetry-search-inventory.md) | Source-verified inventory of Bifrost OTLP logs/spans schemas, `WyrdBloomLayout`, `WyrdVariant`, and DataFusion pushdown. |
| [notes.md](notes.md) | Exploratory design notes (auto-managed embedded Postgres rationale & context). |
