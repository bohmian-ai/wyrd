# Bifrost Telemetry & Vortex Search Architecture Inventory

> **Date:** 2026-12-07 | **Provenance:** Source-verified codebase audit of `crates/vala/vala-bifrost-redux/src/{tables,vortex,oracle,bulk,storage}` and `vortex` fork.

## 1. Existing Telemetry Schemas
- **`bifrost.logs.records` (`tables/logs/records.rs:38-116`):** 39 columns; string bodies stored once in `body_text: Utf8?` (`body: Variant?` for non-string OTLP values); `attributes`, `resource_attributes`, `scope_attributes` are `CanonicalType::Variant`; hourly partition on `time_unix_nano`; declared `sort_keys = (deployment_environment, service_name, service_version, time_unix_nano DESC)`; default `bloom_columns` include `service_name` and `trace_id`.
- **`bifrost.traces.spans` (`tables/traces/spans.rs:70-168`):** 58 columns; same hourly attributed layout + `trace_id` Bloom + Variant attributes.

## 2. Vortex Custom Layout & Edition Seams
- **`WYRD_2026_11_0` (`vortex/edition.rs:48-69`):** Marked `immutable: true`; adding `wyrd.text.v1` requires a new edition (`WYRD_2026_12_0`).
- **Wrapper-layout pattern (`vortex/bloom/`):** `wyrd_table_strategy` wraps target columns in `WyrdBloomStrategy` inside `BifrostVortexWriter`, shared by Scribe, `BulkIngest`, and Forge compaction. `wyrd.text.v1` mirrors this pattern cleanly.
- **Reusable owners:**
  - Bounded sort-key gather: `scribe/parquet_writer.rs:791` (reusable in `BulkIngest` for `S1a`).
  - Coalesced parallel I/O driver: `vortex-io/src/segments/file.rs:291` (no second scheduler in `RangeCache`).
  - Dynamic-filter join pushdown: `vortex-datafusion/src/persistent/opener.rs` & `v2/dynamic_filters.rs`.
  - `RangeCache::MAX_CACHED_RANGE_BYTES = 32 MiB` (`storage/range_cache.rs:45`).

## 3. Oracle Session & Corpus Seams
- **All sessions (`oracle/session.rs:1`):** Analytical leader sessions bypass `OracleSessionTemplate`; search UDFs must register on every session builder and distributed serialization path.
- **Complete corpus (`oracle/exec.rs:2972`):** Oracle queries the disjoint union of published Iceberg files, hot Scribe objects, and live Scribe memtable rows — global BM25 IDF must cover all of them (plus legacy unindexed files) across distributed workers.
