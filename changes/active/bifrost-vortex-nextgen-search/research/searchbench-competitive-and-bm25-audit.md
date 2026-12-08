# SearchBench, TextBench, Datadog Cold-S3 & BM25 Architecture Audit

> **Date:** 2026-12-07 | **Provenance:** Synthesized from primary-source research (`serenedb/searchbench`, `ClickHouse/TextBench`, `ClickHouse/JSONBench`, Datadog Cold-S3 engineering blog, Lucene 10, Tantivy/Quickwit, SereneDB/IResearch, Qdrant BMP).

## 1. Benchmark Suites
- **`serenedb/searchbench`:** 92 queries (`Q01–Q92`) on 1B synthetic OTel logs (`41 GB` Parquet / `285 GB` uncompressed, 15 columns). Extends `ClickHouse/TextBench` (`Q01–Q83`) with BM25 `top_k` and `Q84–Q92` `trace_id` joins. 3 tries `[cold, hot, hot]` with restart + `drop_caches`, 60 s timeout, GCP `n2-standard-32`.
- **`ClickHouse/TextBench`:** Upstream 1B/10B/50B OTel logs suite (`(ServiceName, Timestamp)` sort + ClickHouse GA 26.2+ boolean `text` index).
- **Datadog Cold-S3 Track:** 57 shared queries on the same 1B logs in S3, 16-core Graviton4, caches cleared (Datadog BYOC `~2.6×` faster than ClickHouse OSS S3+text-index, `~12×` faster than OpenSearch, `~15×` faster than DuckDB).
- **`ClickHouse/JSONBench`:** 1B Bluesky JSON docs (synergy with `WyrdVariant` sparse subcolumns).
- **OpenObserve 1 Billion Log Records Benchmark (DataFusion + Vortex + Tantivy vs. ClickHouse):** 1B Kubernetes logs (`~2.2 TB` raw NDJSON, 19 observability queries on local NVMe). OpenObserve on Vortex + Tantivy beat ClickHouse (older Bloom-filter `MergeTree`) by **`3.4×` geomean** (`4.6×` total time, 15/19 queries won) using **~1/3 less disk space**; Vortex beat Parquet by **`2.6×` on row fetches** (validating random-access `Selection::IncludeByIndex` row hydration without a duplicate doc store). Raising compacted target file size from `2 GB → 10 GB` gave a **`2.1–2.3×` geomean boost** from opening fewer index footers — worth measuring file-size sensitivity at 1B scale in `S4`.

## 2. BM25 & Posting-Format Math (1B OTel Logs ≈ 20B Occurrences / 16B Postings)
- **Standard Okapi BM25:** `k1 = 1.2`, `b = 0.75`, smoothed RSJ IDF `ln(1 + (N - df + 0.5) / (df + 0.5))` (mandatory `+ 1` so common log tokens stay non-negative), 1-byte `SmallFloat` (`intToByte4`) doc-length norms (`~0.6–1.0 GB` compressed vs `4.0 GB` raw `u32`, 256-entry L1 `f32` LUT).
- **128-doc SIMD bitpacked `(doc_delta, tf - 1)` vs. Roaring:** Roaring stores `doc_id` only (no `tf`) and costs `~21–31 GB` with a parallel TF stream. 128-doc bitpacked `(doc_delta, tf - 1)` + 8 B skip/BMW header (`last_doc_id`, `block_len`, upward-safe `SmallFloatCeilU8` `max_tf_upper`, `min_norm_byte`) costs `~15–22 GB` total because >90% of log postings have `tf = 1` (`bit_width(tf - 1) == 0` → 0 bytes).
- **Positions (`.pos`) excluded by default:** 20B occurrences × 1.2–2.0 B = `24–40 GB` + `~80–120 s` ingest. Position-free `match_phrase` (posting `AND` + residual phrase check) keeps total 1B disk at **`~60–72 GB`**.
- **Dictionary layout for Cold-S3:** A monolithic FST over 2M unique terms/file is `15–30 MiB` (1–2 GB of S3 downloads across 50–100 files). 16–32 KiB front-coded `.dct` blocks + bounded Hotcache Footer (BM25 stats + Split-Block Term Bloom + bounded sparse `.idx`) fetch only 1–2 tiny blocks (`16–64 KiB`) per term lookup.
- **Why BMW over Qdrant BMP:** Qdrant BMP (SIGIR 2024) targets 30–100+ term neural sparse vectors (SPLADE) with a forward superblock store; Block-Max WAND (BMW) is the fastest exact Top-K algorithm for 1–5 term lexical BM25 on logs.
