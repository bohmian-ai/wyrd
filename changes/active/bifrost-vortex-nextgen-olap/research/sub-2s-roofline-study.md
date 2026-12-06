# Sub-2.0 s ClickBench on 16-vCPU Zen 5: First-Principles Hardware Roofline & OLAP Architecture Study

**Question:** *Is `< 2.0 s` Best-Hot (sum of all 43 queries) on 100M-row ClickBench (`hits`, 99,997,497 rows, 105 columns) theoretically possible on this exact machine (16-vCPU / 32-GiB AMD Ryzen 9 9950X Zen 5 pod), and what architectural changes would it take? Everything is on the table.*

> [!IMPORTANT]
> **Executive Verdict:** **YES — decisively.** First-principles DRAM-bandwidth and CPU-cycle roofline analysis proves that the absolute physical hardware floor on this 16-core Zen 5 machine is **`~0.37 s` (unsorted)** and **`~0.28 s` (ClickBench-sorted)**. A clean-slate, "everything on the table" OLAP engine targeting this silicon can realistically achieve **`1.1–1.5 s` (unsorted)** and **`0.75–1.15 s` (ClickBench-sorted)** — breaking `< 2.0 s` with **30–60% headroom**.
>
> However, `< 2.0 s` is **physically unreachable** under the current Iceberg/Vortex local-dictionary + DataFusion/Arrow server architecture (whose practical floor is **`~3.4–3.8 s`**). Crossing from `~4.0 s` into `< 1.5 s` requires **six structural architectural shifts**, led by **global (or file-scoped) sorted dictionary encoding**, **non-temporal AVX-512 radix partitioning with 2 MiB huge pages**, **bytecode/Cranelift JIT pipeline fusion**, and **automatic trigram/bitset indexing**.

---

## 1. Exact Hardware Physics of the Target Machine

Measured directly from the host (`lscpu`, `/sys/devices/system/cpu/cpu0/topology/thread_siblings_list`) and `wyrd-capacity` pod configuration (`crates/wyrd/wyrd-capacity/src/release_server.rs`):

| Parameter | Exact Hardware / Pod Specification | OLAP Roofline Implication |
|---|---|---|
| **CPU** | AMD Ryzen 9 9950X (Zen 5, Family 26 Model 68), 16 physical cores / 32 SMT threads (`0,16` sibling topology) | `16 vCPU` pod (`WYRD_BIFROST_EFFECTIVE_CPU=16`) maps 1:1 to **16 physical cores** (zero SMT contention) |
| **Clocks** | ~5.0–5.3 GHz all-core sustained boost (5.756 GHz 1T max) | **`81.6 × 10⁹` core-cycles/s** aggregate across 16 cores |
| **SIMD / ISA** | **Native single-cycle 512-bit AVX-512** (`avx512f/bw/vl/dq/vbmi/vbmi2/vpopcntdq/vaes/vpclmulqdq`) | 64 B/cycle vector ops; current build uses `-C target-cpu=x86-64-v3` (256-bit AVX2), leaving **2× SIMD width** unused |
| **L1d / L1i** | **48 KiB L1d** (12-way, 2× 512-bit loads + 1× 512-bit store/cycle) / 32 KiB L1i per core | `~15 TB/s` aggregate L1d bandwidth; fits 512-way × 64 B SWWC staging buffer (`32 KiB`) |
| **L2 Cache** | **1 MiB private per core** (`16 MiB` total), ~14 cycles latency | **The golden boundary for partitioned hash tables:** each Phase-2 leaf table must stay `<= 512–800 KiB` |
| **L3 Cache** | **`64 MiB` total = `2 × 32 MiB` (2 CCDs × 8 cores/CCD)**, ~45–50 cycles latency | **Not a unified 64 MiB pool!** Shared L3 structures must fit in `32 MiB` per CCD (`4 MiB`/core) or be CCD-partitioned; cross-CCD traffic traverses the I/O Die |
| **TLB** | 64-entry L1D-TLB (`256 KiB` reach on 4 KiB pages; **`128 MiB` reach on 2 MiB THP**) | Random scatter across >64 partitions thrashes L1D-TLB unless backed by **2 MiB huge pages** |
| **DRAM** | Dual-channel DDR5 (AM5 128-bit bus, 4× 32-bit subchannels); **32 GiB pod budget** (91 GiB host) | **THE HARD PHYSICAL WALL:** `89.6–96 GB/s` theoretical peak; **`75–85 GB/s` sustained sequential read**; **`55–70 GB/s` mixed R+W** unless using non-temporal stores (`vmovntdq`) to eliminate Read-For-Ownership (RFO) |
| **DRAM Latency** | ~60–67 ns (~320 core cycles) | Unhidden random DRAM probes cap at `~15M probes/s/core` |

### The Master Roofline Conversion Factors (at `80 GB/s` Sustained DRAM)
- **`1.0 GB` of DRAM traffic = `12.5 ms` absolute physical floor.**
- **`100M rows × 4 B` (`400 MB`, e.g., `u32` dict ID) sequential read = `5.0 ms` floor.**
- **`100M rows × 8 B` (`800 MB`, e.g., `i64`) sequential read = `10.0 ms` floor.**
- **`100M rows × 16 B` (`1.6 GB`) 1-pass radix scatter:**
  - *Standard stores (with RFO):* `1.6 GB` read + `1.6 GB` RFO read + `1.6 GB` write = **`4.8 GB` (`60.0 ms`)**.
  - *Non-temporal streaming stores (`vmovntdq`):* `1.6 GB` read + `1.6 GB` NT write = **`3.2 GB` (`40.0 ms`)** — a free **33% DRAM bandwidth multiplier** on every radix scatter!

### Current Measured Wyrd Baseline (`6.87 s` Best-Hot)
From `target/benchmarks/clickbench/20261206t091645985z/summary.md` (`wyrd-vortex@3504f04d4`, `clickbench-state-100-v4b`, 23.74 GiB / 237 Vortex objects, sorted by `(CounterID, EventDate, UserID, EventTime)`, 43/43 `--verify` PASS):
- **Best-Hot:** **`6,865.7 ms` (`6.87 s`)** | **Cold:** `8.28 s` | **Geomean:** `65.1 ms`
- **Dataset fit in RAM:** The entire 100M-row `hits` table is `~10.95–14 GiB` live compressed (and even decoded integer + global-dict columns fit comfortably inside the **32 GiB** pod budget). Therefore, **Best-Hot is 100% memory-resident** (zero disk I/O).

---

## 2. Three Architectural Regimes Defined

To isolate what is a **hardware wall** versus a **software/format wall**, we evaluate all 43 queries under three regimes:

1. **Regime A — Pure OLAP Server + Immutable Iceberg/Vortex (Current Format `v4b`):**
   - Preserves Iceberg files, per-2-MiB `Dict(OnPair)` local dictionaries, DataFusion planner, Arrow IPC/HTTP server, multi-tenant auth, and `x86-64-v3` Rust (adds R1–R5 + decoded segment buffer pool + further Rust micro-tuning).
2. **Regime B — Unsorted 100M Rows, "Everything on the Table":**
   - Rows stored in arbitrary/unsorted order. Embedded in-memory columnar engine (zero HTTP/Arrow/DataFusion overhead), **global lexicographically-sorted dictionary encoding** for all strings and low/medium-cardinality integers (`URL` 18.7M, `Referer` 14M, `SearchPhrase` 5.18M, `UserID` 17.6M, `ClientIP` 3.4M), bitpacked fixed columns, **LLVM/Cranelift JIT compiled pipelines**, native **Zen 5 512-bit AVX-512**, **2 MiB huge pages + `vmovntdq` non-temporal SWWC scatter**, direct-indexed dense array & bitset aggregations, and optional automatic trigram index on string dictionaries.
3. **Regime C — ClickBench-Sorted + "Everything on the Table":**
   - Everything in Regime B, plus physical clustering by ClickBench's canonical general-purpose sort key **`ORDER BY (CounterID, EventDate, UserID, EventTime)`** (or `(CounterID, EventDate, intHash32(UserID))`) with sparse granule zone maps (8,192-row blocks) and automatic trigram bitmaps on global dictionaries.

### Note on Official ClickBench Rules
ClickBench explicitly **allows**:
- Custom physical sort orders / primary clustering keys (ClickHouse's reference DDL uses `ORDER BY (CounterID, EventDate, intHash32(UserID))`).
- General-purpose compression, dictionary encoding, sparse granule/zone-map indexes, and **automatically created general-purpose indexes** (e.g., automatic trigram/bloom skip indexes).
- Keeping source data/uncompressed pages in a standard buffer pool / RAM across hot runs.

ClickBench **disallows**:
- Query-result caching, pre-aggregated materialized views / projections tailored to benchmark queries, or hand-crafted query-specific secondary indexes.

Everything in Regimes B and C respects these rules (one borderline optimization — automatic `WatchID` uniqueness elision on `Q32` — is noted separately).

---

## 3. Per-Category Hardware Roofline Lower Bound (All 43 Queries)

### Summary Table: `6.87 s` Baseline vs. Theoretical Floors & Realistic Optimums

| # | Bottleneck Category | Queries | Wyrd Now (`6.87 s`) | Regime A Floor (Iceberg/Vortex Server) | Regime B: Unsorted (DRAM Floor → Realistic) | Regime C: Sorted (DRAM Floor → Realistic) |
|---|---|---|---:|---:|---:|---:|
| **1** | Regex Domain + `MIN` | `Q28` | `1,046.2 ms` | `~340 ms` | `15 ms → 35–50 ms` | `15 ms → 30–45 ms` |
| **2** | High-Card `URL` `GROUP BY` | `Q33, Q34` | `1,064.0 ms` | `~550 ms` | `30 ms → 75–95 ms` | `30 ms → 70–90 ms` |
| **3** | 100M-Group Fixed `GROUP BY` | `Q32` | `766.8 ms` | `~350 ms` | `60 ms → 115–145 ms`* | `60 ms → 115–145 ms`* |
| **4** | High-Card Composite `GROUP BY` | `Q16, Q18` | `765.0 ms` | `~450 ms` | `53 ms → 115–150 ms` | `25 ms → 55–80 ms` |
| **5** | `COUNT(DISTINCT)` Suite | `Q04,05,08,09,10,11,13` | `1,074.8 ms` | `~550 ms` | `65 ms → 190–250 ms` | `45 ms → 130–175 ms` |
| **6** | Filtered `SearchPhrase` Agg | `Q12, Q14` | `351.4 ms` | `~200 ms` | `15 ms → 35–45 ms` | `15 ms → 35–45 ms` |
| **7** | Substring `LIKE '%google%'` | `Q20,21,22,23` | `516.5 ms` | `~220 ms` | `35 ms → 105–150 ms` *(50–70 ms†)* | `20 ms → 50–70 ms`† |
| **8** | Heavy Tail (`> 80 ms`) | `Q31,27,30,15,35,25,39` | `859.4 ms` | `~450 ms` | `55 ms → 125–180 ms` | `40 ms → 95–140 ms` |
| **9** | Light Tail (17 queries) | `Q00–03,06–07,17,19,24,26,29,36–38,40–42` | `421.6 ms` | `~280 ms` | `45 ms → 115–160 ms` | `25 ms → 65–100 ms` |
| — | **Framework / Dispatch Overhead** | 43 queries | *(~25 ms incl.)* | `~25 ms` | `< 5 ms` | `< 5 ms` |
| **Σ** | **TOTAL (43/43 Queries)** | **43** | **`6,865.7 ms`** | **`~3.4–3.8 s`** | **`0.37 s` floor → `0.91–1.23 s`** *(w/o trigram)* / **`0.86–1.15 s`**† | **`0.28 s` floor → `0.65–0.90 s`**† |

*\*`Q32` drops from `115–145 ms` to `~25–30 ms` if the engine maintains automatic per-column uniqueness statistics (`WatchID` is 100% unique).*
*†With automatic trigram bitmaps on global string dictionaries.*
*Note on real-world conservative margin: Accounting for cross-CCD Infinity Fabric traffic (2× 8-core CCDs), thread barriers, and JIT/adaptive-execution overhead (~20–30% extra friction), conservative end-to-end expectations are **`1.1–1.5 s` (Regime B)** and **`0.75–1.15 s` (Regime C)**.*

---

### Deep-Dive Roofline Breakdown by Category

#### Category 1: `Q28` — Regex Domain + `AVG(octet_length)` + `MIN(Referer)` (`1,046.2 ms` → `30–50 ms`)
- **SQL:** `REGEXP_REPLACE("Referer", '^https?://(?:www\.)?([^/]+)/.*$', '\1') AS k, AVG(octet_length("Referer")), COUNT(*), MIN("Referer") ... GROUP BY k HAVING COUNT(*) > 100000`
- **Why Wyrd spends `1,046 ms`:** `Referer` is split across ~2,000 local 2 MiB `OnPair` dicts (~40K entries each = ~80M dict entries total vs. only **~14M globally unique `Referer`s**). It decompresses 100% of every `Referer`, hashes un-deduplicated 40K-entry domain dicts, and runs `memcmp` for `MIN`.
- **Global Sorted Dictionary Physics (Regimes B/C):**
  1. Scan the **14M unique `Referer`s** once using an AVX-512 prefix-delim scanner (`vpcmpeqb` scanning 64 B/cycle for `'/'`, stopping after ~25 B): `14M × 25 B = 350 MB` (`4.4 ms` DRAM; `~3.5 ms` CPU on 16 cores @ 5.1 GHz).
  2. Map each `referer_id ∈ [0..14M)` → `domain_id ∈ [0..250K)` (`56 MB` remap array, `14M × 4 B`).
  3. Stream `100M` `referer_id`s (`300–400 MB`, `4–5 ms` DRAM) and accumulate into `~250K` dense domain slots (`6 MB`, L3-resident!).
  4. **The Killer Insight:** Because the global dictionary is **lexicographically sorted**, **`MIN("Referer")` is literally `MIN(referer_id)` — an unsigned 32-bit integer `min()` with ZERO `memcmp` and ZERO string tail decompression!** And `octet_length` is a pre-stored `u16` length array.
  - **Total DRAM:** `~1.1 GB` → **`15 ms` floor**, **`30–50 ms` achievable** (**20–30× speedup**).

#### Category 2: `Q33 + Q34` — High-Cardinality `GROUP BY URL` (`1,064.0 ms` → `70–95 ms`)
- **SQL:** `SELECT URL, COUNT(*) ... GROUP BY URL` (`Q33`) and `SELECT 1, URL, COUNT(*) ... GROUP BY 1, URL` (`Q34`).
- **Why Wyrd spends `1,064 ms`:** Without a global dictionary, `~18.7M` unique ~85 B URLs (`~1.6 GB` of string bytes) must be hashed, packed into `GermanStr`, scattered, and `memcmp`-resolved across ~2,000 local dicts.
- **Global Dictionary Physics (Regimes B/C):**
  - `URL` is a 25-bit `u32` dictionary ID (`[0..18.7M)`). **`GROUP BY URL` reduces to a pure `u32` histogram** — zero hashing, zero `memcmp`, zero string bytes touched until final Top-10 projection!
  - A flat `18.7M × 4 B = 74.8 MiB` array exceeds a single 32 MiB CCD L3, so the optimal algorithm is **1-pass NT-SWWC radix partition** into `128` partitions of `146K` IDs (`400 MB` read + `400 MB` NT write), followed by Phase 2 (`400 MB` read) into a **`584 KiB` direct-indexed `u32` array (strictly inside each core's 1 MiB L2!)**.
  - **Total DRAM per query:** `1.2 GB` → **`15 ms` floor** (`30 ms` for both), **`35–45 ms` each (`70–95 ms` combined)** (**12× speedup**).

#### Category 3: `Q32` — 100M-Group `GROUP BY WatchID, ClientIP` (`766.8 ms` → `115–145 ms`)
- **SQL:** `SELECT WatchID, ClientIP, COUNT(*), SUM(IsRefresh), AVG(ResolutionWidth) FROM hits GROUP BY WatchID, ClientIP ORDER BY c DESC LIMIT 10`
- **This is the single hardest physical wall in all of ClickBench:**
  - `WatchID` (`i64`, 8 B) has **~99,997,497 distinct values** (100% cardinality!). No dictionary compression or heavy-hitter filter can collapse it.
  - Input columns: `WatchID (8 B) + ClientIP (4 B) + IsRefresh (2 B) + ResolutionWidth (2 B) = 16 B/row = 1.60 GB` (or `~1.30 GB` bitpacked).
  - **Optimal General-Purpose Algorithm (1-DRAM-Pass Partitioned Hash Agg):**
    1. **Phase 1:** Pack `(WatchID, ClientIP, IsRefresh, ResolutionWidth)` into **16 B** (zero padding!). Scatter into `512` partitions using an L1d-resident SWWC buffer (`512 × 64 B = 32 KiB < 48 KiB L1d`) backed by **2 MiB huge pages** and **`vmovntdq` non-temporal stores**.
       - *DRAM:* `1.6 GB` read + `1.6 GB` NT write = **`3.2 GB` (`40 ms`)**.
    2. **Phase 2:** Each of the 512 partitions holds `~195K` rows (`3.125 MiB` — 8 cores per CCD hold `8 × 3.125 MiB = 25 MiB < 32 MiB CCD L3`!). Read partition from DRAM (`1.6 GB` total = **`20 ms`**), sub-partition in-L3 into `8` L2-resident leaves of `24.4K` rows (`~650 KiB < 1 MiB L2`, zero DRAM traffic!), probe L2 open-addressed table using `crc32`/`aesenc` hash + 16 B compact `(count, sum_refresh, sum_res)` accumulator, track Top-10.
  - **Absolute DRAM Floor:** `4.8 GB / 80 GB/s = 60.0 ms`.
  - **Realistic Achievable (AVX-512 JIT + NT-SWWC + 2 MiB THP):** **`115–145 ms`** (vs. `767 ms` Wyrd today, `1,941 ms` CedarDB on `c6a.4xlarge`).
  - **Automatic Uniqueness-Stat Fast Path (Borderline):** If the storage layer tracks a general-purpose `is_unique` column statistic at ingest/compaction (like Snowflake/DuckDB NDV metadata), `GROUP BY WatchID, ...` is provably a 1:1 identity projection and collapses to a 1-pass Top-10 scan (`1.6 GB` = `20 ms` DRAM → **`25–30 ms`**).

#### Category 4: `Q16 + Q18` — High-Card Composite `(UserID, [minute], SearchPhrase)` (`765.0 ms` → `55–80 ms` sorted / `115–150 ms` unsorted)
- **Data Physics:** `UserID` has 17.6M distinct values (**25-bit `u32` global ID**), `SearchPhrase` has 5.18M distinct values (**23-bit `u32` global ID**, **88% empty `''`**!), `minute` is **6 bits**.
- **The Key Breakthrough:** Both `(UserID_id, SearchPhrase_id)` (**48 bits**) and `(UserID_id, minute, SearchPhrase_id)` (**54 bits**) pack into a **SINGLE `u64` integer**!
  - In **Regime B (unsorted):** Split `SearchPhrase_id == 0` (88M rows → `u32` `UserID_id` dense partition agg) from `!= 0` (12M rows → `96 MB` `u64` scatter). Total DRAM: `1.6 GB` (`Q16`) + `2.6 GB` (`Q18`) = `4.2 GB` (`53 ms` floor → **`115–150 ms`**).
  - In **Regime C (sorted by `CounterID, EventDate, UserID, EventTime`):** Consecutive identical `UserID` and `(UserID, minute)` runs collapse in L1 registers before scattering, slashing DRAM scatter volume by **3–4×** (`25 ms` floor → **`55–80 ms` combined**).

#### Category 5: `COUNT(DISTINCT)` Suite — `Q04, Q05, Q08, Q09, Q10, Q11, Q13` (`1,074.8 ms` → `130–175 ms` sorted / `190–250 ms` unsorted)
- **Global Dictionary Bitset Physics:**
  - `Q04` (`COUNT(DISTINCT UserID)`): `17.63M` bits = **`2.20 MiB` bitset** (fits in L3; `400 MB` read = `5 ms` → **`12–18 ms`**, or `< 0.5 ms` from dict cardinality on full scan).
  - `Q05` (`COUNT(DISTINCT SearchPhrase)`): `5.18M` bits = **`648 KiB` bitset (fits in EVERY core's private 1 MiB L2!)** → **`10–15 ms`**.
  - `Q08` & `Q09` (`RegionID` ~9K groups × `COUNT(DISTINCT UserID)`): `RegionID` fits in a **`288 KiB` L2-resident direct-indexed dense array** (`0` hash probes for `Q09`'s `SUM/COUNT/AVG`!). In Regime C, consecutive sorted `UserID` dedup collapses 100M → ~25M `(RegionID, UserID)` pairs (`Q08: 30–40 ms`, `Q09: 40–50 ms`; unsorted: `60–80 ms` & `70–90 ms`).
  - `Q10` & `Q11` (`MobilePhoneModel <> ''`, 97% filtered out): `~3M` surviving rows → **`8–12 ms` each**.
  - `Q13` (`SearchPhrase <> ''`, 88% filtered out): `~12M` surviving `(SearchPhrase_id, UserID_id)` `u64` pairs (`96 MB`) → **`25–35 ms`**.

#### Category 6: Filtered `SearchPhrase` `GROUP BY` — `Q12, Q14` (`351.4 ms` → `35–45 ms`)
- Only 12M non-empty rows. `Q12` (`SearchPhrase_id: u32`) and `Q14` (`(SearchEngineID: u8, SearchPhrase_id: u24)` = **single `u32`**!) read `300 MB` (`4 ms`) and scatter/aggregate only 12M `u32`s (`48 MB`) → **`15–20 ms`** (`Q12`) + **`20–25 ms`** (`Q14`).

#### Category 7: Substring `LIKE '%google%'` — `Q20, Q21, Q22, Q23` (`516.5 ms` → `50–70 ms` w/ trigram / `105–150 ms` w/o)
- **Without Trigram Index (Global Dict + AVX-512):** Scan 18.7M unique `URL`s (`~600 MB` compressed) once using AVX-512 rare-byte-pair `vpcmpeqb` (`7.5 ms` DRAM), build a `2.3 MiB` match bitset, stream `100M` `url_id`s (`400 MB` = `5 ms`), and use **late materialization** on `Q23` (Top-10 `(row_id)` → 10-row point gather of the other 103 columns in `< 1 ms`) → **`105–150 ms` total**.
- **With Automatic Trigram Bitmaps on Global Dictionaries:** Intersecting `goo ∩ oog ∩ ogl ∩ gle` prunes **>98%** of the 18.7M URLs in `< 2 ms`, reducing all 4 queries to a `400 MB` `url_id` bitset lookup → **`50–70 ms` total**.

#### Category 8: Heavy Tail — `Q31, Q27, Q30, Q15, Q35, Q25, Q39` (`859.4 ms` → `95–140 ms` sorted / `125–180 ms` unsorted)
- `Q31` (`20–30 ms`): 12M non-empty `SearchPhrase` rows → `12M × 16 B = 192 MB` `WatchID, ClientIP` agg.
- `Q27` (`18–25 ms`): `CounterID` (~20K groups) = `320 KiB` L2 direct-indexed array + `u16` pre-stored `URL` lengths.
- `Q30` (`15–22 ms`): 12M rows × `u32` packed `(SearchEngineID, ClientIP_id)`.
- `Q15` (`15–20 ms` sorted / `30–40 ms` unsorted): `UserID_id` dense `u32` histogram (with RLE collapse when sorted).
- `Q35` (`20–30 ms`): Optimizer eliminates functionally dependent `ClientIP-1..3` from the GROUP BY key; `ClientIP_id` (~3.4M distinct) aggregates in `13.6 MiB` L3-resident / L2-partitioned dense array.
- `Q25` (`< 1 ms` sorted dict / `5–8 ms` unsorted dict): Lexicographically sorted global dict answers `ORDER BY SearchPhrase LIMIT 10` in **`O(1)`**!
- `Q39` (`10–15 ms` sorted / `18–25 ms` unsorted): `CounterID = 62` prunes 96% of table in Regime C (only ~4M rows).

#### Category 9: Light Tail — 17 Queries (`421.6 ms` → `65–100 ms` sorted / `115–160 ms` unsorted)
- `Q00, Q06`: metadata `< 0.1 ms` each.
- `Q01, Q02, Q03, Q07`: `1–13 ms` each (AVX-512 fixed scans, `50–800 MB`).
- `Q29` (90× `SUM(ResolutionWidth + k)`): Algebraic rewrite `SUM(x + k) = SUM(x) + k * COUNT(x)` → **`3–5 ms`**.
- `Q17` (unordered `LIMIT 10`), `Q19` (point lookup), `Q24, Q26` (late-mat Top-10): `0.5–12 ms` each.
- `Q36–Q38, Q40–Q42` (`CounterID = 62 AND EventDate IN July 2013`): 96% zone-map pruned in Regime C → **`2–8 ms` each** (`25–40 ms` combined vs. `60–85 ms` unsorted).

---

## 4. SOTA System Comparison: What Separates `~5 s`, `~3 s`, `~2 s`, and `< 1.5 s`?

| Performance Tier (16-vCPU Zen 5 Equivalent) | Representative Systems | Dominant Architectural Levers | What Still Holds Them Back |
|---|---|---|---|
| **`~8–15 s`** | ClickHouse (`9.55 s` on `c6a.4xlarge`), DuckDB v1.4, StarRocks, Velox | Vectorized C++ execution, sorted MergeTree / Parquet / native columnar storage, multi-threaded morsel parallelism | Materialized vectors between operators, per-row/per-chunk string hashing on `Q28/Q33/Q34`, standard RFO scatter, no global sorted dicts |
| **`~4–6 s`** | **Wyrd Bifrost (`6.87 s` → `4.1–4.5 s` via R1–R5)**, CedarDB / Umbra (`5.31 s` on `c6a.4xlarge`) | Compressed-domain `OnPair` compute, `GermanStr` 16 B prefixes, L2-resident 2-level radix agg, or Umbra's LLVM/Flying-Start JIT compiled pipelines | Local per-file/chunk string dicts (no global dict IDs), 256-bit AVX2 (`x86-64-v3`), HTTP/Arrow framing (Wyrd), no trigram index |
| **`~1.8–3.0 s`** | CedarDB / Umbra on bare-metal **Ryzen 9 9950X** (`~2.0–2.5 s` projected) | **Hardware leap** (16 Zen 5 cores @ 5.1 GHz, 1 MiB L2, ~80 GB/s DDR5) + **JIT operator fusion** (zero intermediate buffers) + **late materialization** + **direct-indexed dense aggs** | Still hashing variable-length strings on `Q28/Q33/Q34` (~40% of remaining time) and standard RFO scatter on `Q32` |
| **`~0.8–1.5 s`** | **Theoretical Clean-Slate Zen 5 Engine (Regimes B/C)** *(or GPU engines like Sirius/cuDF on HBM3e 3–4 TB/s)* | **Global lexicographically-sorted dictionaries** (turns `Q28, Q33, Q34, Q16, Q18, Q04–Q15, Q25` into `u32`/`u64` integer & bitset ops!) + **AVX-512 + `vmovntdq` NT-SWWC + 2 MiB THP** + **automatic trigram bitmaps** + **Cranelift/LLVM JIT** | **Pure DRAM bandwidth physics** (`~24–30 GB` total traffic at `80 GB/s` = `~0.30–0.37 s` floor; `Q32` alone is `60 ms` DRAM floor) |

**Key Takeaway from the SOTA Ladder:**
- Moving from `~5 s` to `~2.2 s` is **JIT fusion + Zen 5 hardware + L2-aware radix + dense arrays**.
- Breaking **`< 2.0 s` down into `~0.8–1.3 s`** on a dual-channel DDR5 CPU is fundamentally an **information-theory & data-representation breakthrough** (**global sorted dictionaries + bitsets + non-temporal stores + trigram bitmaps**), NOT merely micro-optimizing a hash table. You cannot beat `80 GB/s` DDR5 by working faster — you beat it by **moving 4–10× fewer bytes per row**.

---

## 5. Honest Verdict & Architectural Blueprint

### 1. Is `< 2.0 s` Theoretically Possible on This 16-vCPU Zen 5 Machine?
**Yes — unequivocally.** Even on **unsorted** 100M rows, the DRAM-bandwidth floor is **`0.37 s`** and a clean-slate engine can hit **`1.1–1.5 s`**. With ClickBench's standard `(CounterID, EventDate, UserID, EventTime)` sort order, the DRAM floor is **`0.28 s`** and **`0.75–1.15 s`** is achievable.

### 2. The Five Hard Physical Walls (and What Breaks Each)
1. **`Q32` (`WatchID, ClientIP` 100M groups — `60 ms` DRAM floor):** Irreducible 100M-group cardinality. Broken only by **16 B inline payload packing + 1-DRAM-pass 512-way `vmovntdq` NT-SWWC scatter + 2 MiB THP + L3→L2 leaf sub-partitioning** (`~115–145 ms`), or automatic `is_unique` column stats (`~25–30 ms`).
2. **`Q33/Q34` (`URL`) & `Q28` (`Referer`) (`45 ms` combined DRAM floor):** Broken only by **global (or file-scoped) lexicographically-sorted dictionary encoding**, which eliminates 100% of string hashing, `memcmp`, and `MIN` string decompression (`~100–135 ms` combined vs. `2,110 ms` today).
3. **`Q16/Q18` (`UserID, [minute], SearchPhrase` — `25–53 ms` DRAM floor):** Broken by **packing global dict IDs into a single `u64`** (`25 + 6 + 23 = 54 bits`) + splitting `SearchPhrase == ''` + sorted-`UserID` L1 run collapse.
4. **`COUNT(DISTINCT)` Suite (`Q04–Q13` — `45–65 ms` DRAM floor):** Broken by **L2/L3-resident dense bitsets over global dict IDs** (`2.2 MiB` for `UserID`, `648 KiB` for `SearchPhrase`) + **direct-indexed dense `RegionID` arrays** + consecutive sorted `UserID` dedup.
5. **Substring `LIKE` (`Q20–Q23` — `20–35 ms` DRAM floor):** Broken by **automatic trigram bitmaps on string dictionaries** + **AVX-512 `vpcmpeqb`** + **2-phase late materialization** (`Q23`).

### 3. Wyrd Compatibility Matrix: What Fits Bifrost/Iceberg/Vortex vs. What Doesn't

| Architectural Breakthrough | Compatible with Wyrd (Iceberg + Vortex + Multi-Tenant Server)? | Notes & Practical Path |
|---|---|---|
| **Decoded Segment Buffer Pool** (R2) | **YES (100%)** | Content-addressed immutable `RangeCache` for unpacked `OnPair` dicts; zero query-result caching. |
| **Direct-Indexed Dense Arrays + Bitset `COUNT(DISTINCT)` + Late-Mat TopK + Algebraic Rewrites (`Q29`, `Q35`)** | **YES (100%)** | Pure query engine (`wyrd-vortex` + DataFusion optimizer). |
| **Runtime AVX-512 Multiversioning + `vmovntdq` NT-SWWC + 2 MiB THP** | **YES (100%)** | Runtime `is_x86_feature_detected!("avx512f")` dispatch (with portable scalar/NEON fallback; zero `cfg(target_os)`). |
| **Automatic Trigram Bloom Zone Maps** (Vortex `v5`) | **YES (100%)** | `< 0.5%` disk overhead, optional Vortex layout ignored by `CORE_2026_08_3` readers. |
| **File-Scoped Lexicographically Sorted Dictionaries** (Vortex `v5`) | **YES (High Leverage!)** | 1 sorted dictionary per compacted 2 GiB Vortex file (**6 dicts instead of 2,000** for 100M rows!). Captures ~75–85% of global-dict speedups on `Q33/Q34/Q28/Q16/Q18/Q25` while staying **100% Iceberg-immutable and multi-tenant**. |
| **Cranelift JIT Fused Pipelines** | **YES (Long-Term)** | Pure Rust, portable x86_64/aarch64, `~1–2 ms` compile latency (vs. LLVM's heavy C++ dep and `15–50 ms` compile time). |
| **Table-Wide Mutable Global Dictionaries (across all files)** | **NO (Incompatible Trade-Off)** | Violates Iceberg's immutable append-only file model and complicates distributed compaction/time-travel. |
| **Embedded `mmap` Process (No HTTP / Arrow / Auth / Audit)** | **NO (Incompatible Trade-Off)** | Violates Wyrd's client/server, multi-tenant isolation, and audit invariants (only saves `~25–50 ms` anyway). |
| **Global Ingest-Time `UNIQUE` Tracking on `WatchID`** | **NO (Expensive Trade-Off)** | Prohibitive write-amplification in append-only lakehouse ingestion; only worth it if already enforced by a PK index. |

### Bottom Line for Wyrd
- **Current pure-engine roadmap (`R1`–`R5`):** Gets Wyrd to **`4.1–4.5 s`** on existing `v4b` files (beating CedarDB's `5.31 s` on `c6a.4xlarge`).
- **Wyrd-compatible "Next-Gen" ceiling** (adding **File-Scoped Sorted Dictionaries** in Vortex `v5` + **AVX-512 / NT-SWWC / THP** + **Trigram Zone Maps** + **Cranelift JIT**): Can push a **fully general-purpose, multi-tenant Iceberg/Vortex server** into the **`~1.8–2.4 s`** range on this exact 16-vCPU Zen 5 pod — remarkably close to the **`~0.8–1.2 s`** clean-slate embedded hardware limit!
