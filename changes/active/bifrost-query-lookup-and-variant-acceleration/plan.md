---
id: PLAN-bifrost-query-lookup-and-variant-acceleration
status: future-draft
depends_on: olap-clickbench-sub-4.5s
authorities:
  - architecture/bifrost-design.md
  - architecture/wyrd-security-posture.md
  - changes/spec-driven-development.md
---

# Bifrost Query Lookup and Variant Acceleration Plan

> **Lifecycle status:** Future change plan queued after the current OLAP `< 4.5 s` ClickBench work. Before implementation starts, this plan enters the standard `$wyrd-design` → `$wyrd-spec` (human approval) → `$wyrd-plan` workflow under `changes/spec-driven-development.md`, including explicit authority updates to `architecture/bifrost-design.md` where noted below.

## 1. Problem and Motivation

While the current OLAP effort drives analytical scan and aggregation throughput, Wyrd's day-to-day verification, UI, and agent workloads are dominated by **low-latency point lookups, narrow trace/run fetches, and sparse custom-attribute Variant queries**:

- **Repeated parameterized SQL (`point-c1`, `point-c64`, `span-trace-c64`, `ui-sql-c8`):** Hot UI pages, Verifier checks, and MCP agents issue the same SQL shapes repeatedly with different `$trace_id`, `$run_id`, or `$verifier_id` parameters. Today, `Oracle::query_sql` (`crates/vala/vala-bifrost-redux/src/oracle/mod.rs`) re-parses SQL via `OraclePlanner::parse_query` (`oracle/planner.rs`) and rebuilds the full DataFusion logical and physical plan on every request, even when the pinned table snapshot has not changed.
- **Internal Wyrd server reads:** Internal verification and UI paths (for example, `crates/wyrd/wyrd-server/src/verification/hosted/traces.rs` querying `bifrost.traces.spans`, plus run observation and verifier result lookups) pay full SQL parsing and DataFusion planning overhead for fixed, primary-key-scoped lookups.
- **Long-tail Variant reads (`span-long-tail-c1`):** Scribe and Forge shred Variant keys that appear in `>= 8%` (Scribe) / `>= 10%` (Forge) of rows. Sparse custom keys (`variant_get(attributes, 'custom.*')`) stay in the unshredded Variant remainder (`value` + `metadata`). Today, `VariantReader` and `WyrdVariantPlanVTable` (`crates/vala/vala-bifrost-redux/src/vortex/variant/`) cannot tell whether a file's remainder contains a requested key without opening and decoding remainder blobs across every file in the time window (~`111 ms` on `span-long-tail-c1`).
- **Frequently queried but low-frequency Variant keys:** A custom attribute present in only `0.5%–5%` of spans may be queried constantly by a tenant's Verifier or dashboard, yet write-side frequency sampling (`>= 10%` in `forge/managed/variant_combine.rs`) will never promote it to a shredded `typed_value` column.

## 2. Why Not JIT for Point Lookups

Just-in-time (JIT) expression/pipeline compilation is deliberately **excluded** from this plan:

- **Compile latency exceeds lookup latency:** JIT compilation (Cranelift/LLVM) incurs `~1–3 ms` per compiled shape, which is comparable to or slower than the entire `1.72 ms` `point-c1` p99 target.
- **Wrong bottleneck:** Profiling and architecture inspection show that point-lookup and long-tail Variant latency is dominated by:
  1. repeated SQL parsing and DataFusion logical/physical optimization per request,
  2. DataFusion operator and stream scaffolding for fixed internal key lookups, and
  3. file-level I/O and decoding of unshredded Variant remainder blobs for keys absent from most files.
- **High complexity, poor ROI:** Eliminating planning overhead (Workstreams 1–2) and avoiding unnecessary Variant remainder decoding (Workstreams 3–4) directly removes the dominant work with zero JIT toolchain, platform-portability, or codegen security surface.

---

## 3. Four Complementary Workstreams

### Workstream 1: Parameterized / Prepared Physical Plan Caching

**Goal:** Eliminate repeated SQL parsing and DataFusion logical/physical optimization for hot parameterized queries (`point-c1`, `point-c64`, `span-trace-c64`, `ui-sql-c8`) without weakening tenant isolation, snapshot consistency, or governed memory bounds.

**Existing owners:**
- `crates/vala/vala-bifrost-redux/src/oracle/mod.rs` (`Oracle`, `PlannedSqlCut`, `Oracle::parse_query`, `Oracle::query_parsed_with_deadline`, `prepare_query_attempt`)
- `crates/vala/vala-bifrost-redux/src/oracle/planner.rs` (`OraclePlanner`, `ParsedQuery`)
- `crates/vala/vala-bifrost-redux/src/oracle/bindings.rs` (`OracleExecutionBindings`, `OracleExecutionGrant`, `OnceLock<OracleExecutionBindings>`)
- `crates/vala/vala-bifrost-redux/src/oracle/session.rs` (DataFusion `SessionContext` construction)
- `crates/vala/vala-bifrost-redux/src/resources.rs` (`OracleMetadataResources` / governed cache accounting)

**Design:**
- **Cache key:** `(DataTenantId, SnapshotFingerprint, NormalizedSql)` where:
  - `DataTenantId` is the verified request tenant from `AuthorizedQueryContext` (never caller-supplied text).
  - `SnapshotFingerprint` hashes the pinned table versions, Iceberg snapshot IDs, and staged/live cut topology from `PlannedSqlCut` so any catalog advance or schema edit invalidates the entry immediately.
  - `NormalizedSql` is the canonicalized SQL template carrying explicit parameter placeholders (`$trace_id`, `$run_id`, `$verifier_id`, or positional `$1..$N`).
- **Cached value:** An immutable, unbound DataFusion physical plan template (Interactive class only; `DistributedExec` Analytical plans continue to plan per attempt so worker rosters and stage cuts stay fresh) plus its parameter schema and derived `QueryClass`.
- **Runtime binding:** On cache hit, clone/rebind the template with:
  1. the request's concrete parameter values (validated against the template's expected Arrow types), and
  2. a fresh per-execution `OnceLock<OracleExecutionBindings>` carrying the new `OracleExecutionGrant` (`query_class`, `CancellationToken`, `deadline`), `LiveDispatch`, and `DegradedSourceAccumulator`.
- **Memory & eviction:** Bounded LRU/clock cache owned by `Oracle`, with entry byte sizes charged to the existing `OracleMetadataResources` governed budget. Eviction or cold miss transparently falls back to normal planning.
- **Invariants:**
  - Cache entries never cross `DataTenantId` boundaries.
  - Authorization, read-audit staging on the Scribe outbox, admission, and deadline enforcement remain per-request and identical to uncached queries.
  - `EXPLAIN` / `EXPLAIN ANALYZE` and non-parameterizable statements bypass or report accurately without leaking cross-tenant metadata.

---

### Workstream 2: Direct 3-Tier Storage-Layer Point Lookups for Wyrd Internal Paths

**Goal:** Give trusted internal Wyrd server read paths (`get_trace`, `get_run_observations`, `get_verifier_results`) a direct storage-layer lookup over Bifrost's 3-tier layout, bypassing SQL parsing and DataFusion planning while preserving full 3-tier snapshot consistency, tenant isolation, and Scribe read-audit.

**Existing owners:**
- `crates/vala/vala-bifrost-redux/src/oracle/mod.rs` (`Oracle`, `AuthorizedQueryContext`, `CutAuditInput`, read-audit staging)
- `crates/vala/vala-bifrost-redux/src/oracle/exec.rs` (`HotObjects`, published + staged + live cut assembly)
- `crates/vala/vala-bifrost-redux/src/oracle/memtable_source.rs` & `oracle/live.rs` (in-memory Scribe memtable capture)
- `crates/vala/vala-bifrost-redux/src/oracle/vortex_scan.rs` (`VortexSource`, `StaleMarkingReads`, `wyrd.bloom.v2`/`v1` probing, Vortex `take()`)
- `crates/wyrd/wyrd-server/src/verification/hosted/traces.rs` (existing internal `bifrost.traces.spans` reader)

**Target internal lookups (non-public; public SQL/MCP surfaces remain unchanged):**
1. `get_trace(tenant, trace_id, time_window)` → `bifrost.traces.spans`
2. `get_run_observations(tenant, run_id, time_window)` → `bifrost.drift.observations`
3. `get_verifier_results(tenant, verifier_id | result_id, time_window)` → `bifrost.verification.results`

**Design:**
- **Unified 3-tier execution:** Pin the exact same immutable cut (`PlannedSqlCut` table cut + live Scribe routes) that SQL Oracle uses, then execute a direct typed union across all three tiers:
  1. **Memtable (live Scribe tail):** In-memory predicate filter / key lookup over captured memtable batches, projecting by Iceberg field ID onto the current table schema.
  2. **Staged (hot Vortex objects):** Prune via `wyrd.bloom.v2` / zone maps, evaluate the key predicate to row indices, and materialize only projected columns via Vortex `take()`.
  3. **Published (Iceberg manifests + Vortex/Parquet files):** Manifest partition/min-max prune → per-file Bloom/zone prune → Vortex `take()` (or Parquet row-group fallback for legacy files), applying the exact same publication-overlap suppression (`file_list` vs pinned snapshot) so promoted objects are never duplicated.
- **Security & governance parity:**
  - Requires a verified `AuthorizedQueryContext` from the caller's permission check; stages the exact same `BifrostQueryReadDecision` on the process Scribe outbox (`bifrost.system.audit_log`) at the permission boundary.
  - Enforces `VortexSeal` tenant verification, Oracle's row-level tenant tripwire (fail the entire lookup on mismatch; never filter and return partial rows), `OracleAdmission` interactive slot/memory accounting, and `OracleExecutionGrant` cancellation/deadline checks.
- **Output parity:** Returns the exact same Arrow `RecordBatch` schema and logical Variant reconstruction as the equivalent SQL query.

---

### Workstream 3: Per-File Variant Key-Presence Bloom Filter

**Goal:** Prune files whose unshredded Variant remainder does not contain a queried key **before** reading or decoding any Variant remainder (`value`/`metadata`) segments, targeting `span-long-tail-c1` `111 ms → < 15 ms`.

**Existing owners:**
- `crates/vala/vala-bifrost-redux/src/vortex/mod.rs` (`CORE_EDITION = CORE_2026_08_3`, `BifrostVortexWriter`)
- `crates/vala/vala-bifrost-redux/src/vortex/variant/mod.rs` (`WyrdVariant`, `VariantData`, `VariantLayoutMetadata`)
- `crates/vala/vala-bifrost-redux/src/vortex/variant/writer.rs` (`WyrdVariantStrategy`)
- `crates/vala/vala-bifrost-redux/src/vortex/variant/reader.rs` (`VariantReader`)
- `crates/vala/vala-bifrost-redux/src/vortex/variant/plan.rs` (`WyrdVariantPlanVTable`, `WyrdVariantPlanData`)
- `crates/vala/vala-bifrost-redux/src/vortex/bloom/` (`WyrdBloom`, split-block Bloom primitives)

**Design:**
- **Write path (`WyrdVariantStrategy` in Scribe flush and Forge compaction):**
  - While streaming chunks into `wyrd.variant.v1`, inspect only keys that remain **unshredded** in the residual `value` column (shredded keys are already known from `typed_value_dtype` in the footer).
  - Insert each observed unshredded key path (normalized dot/path segments, e.g., `custom.tenant_tag` or top-level + nested object keys matching `VariantGetPath`) into a compact split-block Bloom filter sized to `~2–4 KiB` per Variant column per file (capped so high-cardinality/adversarial key sets saturate cleanly without bloating footers).
  - Store the filter bytes (with hash/version tag and saturation flag) as an optional protobuf field on `VariantLayoutMetadata` (or an optional auxiliary footer-resident buffer on `wyrd.variant.v1`) so reading the file footer already has the filter with **zero extra object-store range requests**.
- **Backward compatibility (`CORE_2026_08_3`):**
  - Adding an optional protobuf field to `VariantLayoutMetadata` preserves full wire compatibility with existing `CORE_2026_08_3` files.
  - Files written before this change omit the field; readers treat `None` (or a saturated filter) as "may contain any key" and fall back gracefully to the existing remainder scan.
- **Read path (`VariantReader` & `WyrdVariantPlanVTable`):**
  - When a query evaluates `variant_get` / `variant_get_text` on a literal path not present in `typed_value_dtype`:
    - Probe the file's key-presence Bloom filter.
    - On a **definite miss**, prune the file's Variant remainder read completely (skip `value` and `metadata` segment fetches; evaluate `variant_get` as constant `NULL`, allowing enclosing equality/`IS NOT NULL` filters to prune the entire file before touching any data segment).
    - On a **possible hit**, execute the existing remainder decode path unchanged.

---

### Workstream 4: Adaptive Query-Heat Variant Shredding on Compaction

**Goal:** Promote sparse but frequently queried unshredded Variant keys into shredded `typed_value` columns during Forge compaction, complementing (never replacing) existing write-side frequency sampling (`>= 10%`) while maintaining strict per-tenant isolation and zero overhead when cold.

**Existing owners:**
- `crates/vala/vala-bifrost-redux/src/forge/managed/variant_combine.rs` (`CombinedVariantLayout::combine_vortex_sources`)
- `crates/vala/vala-bifrost-redux/src/forge/managed/vortex_rewrite.rs` & `executor.rs` (`ForgeManagedRewrite`, `ForgeTablePolicy`)
- `crates/vala/vala-bifrost-redux/src/oracle/vortex_scan.rs` & `vortex/variant/plan.rs` (unshredded `variant_get` path observation)

**Design:**
- **Per-`(DataTenantId, table_id)` query-heat sketch:**
  - Maintain a tiny, bounded, in-memory top-K sketch (e.g., Space-Saving / HeavyKeeper, bounded to a fixed max K keys per `(DataTenantId, table_id)` and a global governed byte cap) with exponential TTL decay.
  - Whenever Oracle plans or executes a literal `variant_get` / `variant_get_text` path that is **not** currently shredded in the scanned file(s), record one heat tick for `(tenant_id, table_id, variant_column, key_path)`—completely off the critical path (lock-free or sharded try-record; drop on contention so queries never block).
  - Sketches are strictly process-local and advisory, mirroring Scribe's learned-layout cache in `architecture/bifrost-design.md`: no key name ever crosses `DataTenantId` or `table_id` boundaries, and no cross-tenant state is persisted.
- **Compaction integration (`CombinedVariantLayout`):**
  - During Forge compaction for a `(tenant_id, table_id)`, compute:
    $$\text{shredded\_schema} = \text{write\_sampled\_keys} \cup \text{hot\_queried\_keys}$$
    capped by the existing `policy.max_emitted_children` (and max depth) budget, with write-sampled keys taking priority or sharing a reserved hot-key slot budget so write-frequent keys are never starved.
  - Because `hot_queried_keys` are not yet in source `typed_value` footers, Forge resolves each promoted key's winning `ScalarFamily` from a bounded single-pass sample (or first-batch type observation) of the rewrite's inputs, falling back to leaving the key unshredded if absent or type-ambiguous.
  - **Zero-query identity:** When no queries have recorded heat for `(tenant_id, table_id)` (or all hot keys have decayed below threshold), `hot_queried_keys = ∅` and Forge's output layout is **100% identical** to today's `>= 10%` write-side sampling with zero extra work.
- **Strict tenant isolation:**
  - Sketch lookup, update, decay, and eviction are keyed by `(DataTenantId, TableId)`.
  - Tenant A's queries and custom attribute names cannot influence Tenant B's shredded columns, cannot appear in Tenant B's footers, and cannot evict Tenant B's heat entries beyond bounded per-tenant fair-share caps.

---

## 4. Task Sequencing and Dependencies

Workstreams 1–2 (Oracle query/lookup path) and Workstreams 3–4 (Vortex Variant format + Forge compaction) are largely orthogonal and can advance in two parallel tracks after spec approval, converging on integrated verification:

```text
Spec Approval & architecture/bifrost-design.md updates
  ├── Track A (Oracle Read Path)
  │     ├── T1: Parameterized Physical Plan Cache (Workstream 1)
  │     │       └── Depends on: OraclePlanner, OracleExecutionBindings, OracleMetadataResources
  │     └── T2: Direct 3-Tier Internal Point Lookups (Workstream 2)
  │             └── Depends on: PlannedSqlCut, memtable_source, vortex_scan, read-audit outbox
  └── Track B (Vortex Variant & Forge Compaction)
        ├── T3: Per-File Variant Key-Presence Bloom Filter (Workstream 3)
        │       └── Depends on: wyrd.variant.v1 (VariantLayoutMetadata), WyrdVariantStrategy, WyrdVariantPlanVTable
        └── T4: Adaptive Query-Heat Variant Shredding on Compaction (Workstream 4)
                └── Depends on: T3 (shared unshredded-path observation), CombinedVariantLayout, ForgeManagedRewrite
```

**Recommended execution order (single-engineer / sequential):**
1. **T3 (Variant Key-Presence Bloom Filter)** — Highest standalone speedup on `span-long-tail-c1` (`111 ms → < 15 ms`), self-contained in `vortex/variant/`, immediately backward-compatible with `CORE_2026_08_3`.
2. **T1 (Parameterized Physical Plan Cache)** — Broadest win across all hot SQL workloads (`point-c1`, `point-c64`, `span-trace-c64`, `ui-sql-c8`) with no public API changes.
3. **T2 (Direct 3-Tier Internal Point Lookups)** — Eliminates remaining DataFusion overhead for internal Wyrd verification/UI callers (`get_trace`, `get_run_observations`, `get_verifier_results`).
4. **T4 (Adaptive Query-Heat Variant Shredding)** — Builds on T3's unshredded-path hooks to promote persistently queried sparse keys during Forge compaction.

---

## 5. Acceptance and Verification Plan

### Proof Matrix

| Rule | Failure prevented | Verification and expected result |
|---|---|---|
| Prepared plan cache is keyed by `(DataTenantId, SnapshotFingerprint, NormalizedSql)` and binds fresh `OracleExecutionBindings` per execution. | Cross-tenant plan/data leakage, stale reads after snapshot advance, or shared cancellation/deadline state across requests. | Run the same parameterized SQL for Tenant A and Tenant B, and across a catalog publish/compaction; assert zero cross-tenant cache hits, immediate miss/replan on snapshot change, independent cancellation/deadlines, and identical rows to uncached execution. |
| Direct 3-tier internal lookups return the exact union of Memtable ∪ Staged ∪ Published with no duplicates across promotion boundaries. | Missing recent writes, duplicate rows during Scribe→Iceberg promotion, or divergent results vs SQL Oracle. | Populate rows across all three tiers (including an in-flight promoted object), run `get_trace`, `get_run_observations`, and `get_verifier_results`, and assert row-for-row parity with the equivalent SQL query, plus Scribe read-audit emission and tenant row-tripwire failure on injected mismatch. |
| Per-file Variant key-presence Bloom filter prunes absent unshredded keys without reading remainder segments and stays compatible with legacy `CORE_2026_08_3` files. | False-negative missing rows, decoding remainder segments on definite misses, or breaking reads of pre-existing Vortex files. | Write files with and without the filter; query present and absent unshredded keys via `variant_get`; assert zero false negatives, zero remainder segment reads on definite misses (via `CountingSegmentSource`), and exact results on legacy files without the filter. |
| Adaptive query-heat shredding is strictly per-`(DataTenantId, table_id)`, decays when cold, and never exceeds the shredded-column budget. | Cross-tenant schema/key leakage, unbounded memory growth, or regression of default write-side sampling when cold. | Record hot unshredded queries for Tenant A only, run Forge compaction for Tenant A and Tenant B; assert Tenant A's output footer shreds the hot key within budget while Tenant B's footer is unchanged, and after TTL decay Tenant A reverts to identical `>= 10%` write-side layout. |
| Performance targets on L1 Bifrost reads. | Optimizations fail to move real end-to-end p99 latency or regress concurrency scaling. | Run `mise run benchmark:l1:bifrost-reads`; confirm `span-long-tail-c1` drops from `~111 ms` to `< 15 ms`, and `point-c1`, `point-c64`, `span-trace-c64`, and `ui-sql-c8` show measurable p99 latency and CPU/query reductions with all cases `VALID`. |

### Verification Commands

- **Unit & format tests (fast, credential-free):**
  ```bash
  mise run test:bifrost:unit:rust:inner
  ```
- **Oracle & Forge user-journey lanes (real Postgres + server + 3-tier storage):**
  ```bash
  mise run test:bifrost:journey:oracle
  mise run test:bifrost:journey:forge
  ```
- **Security & static gates:**
  ```bash
  mise run check:tenant-isolation
  mise run fmt && mise run lints
  ```
- **L1 Bifrost read benchmark sweep (opt-in performance proof):**
  ```bash
  mise run benchmark:l1:bifrost-reads
  # Targeted iteration during development:
  mise run benchmark:l1:bifrost-reads -- --cases point-c1,point-c64,span-trace-c64,span-long-tail-c1,ui-sql-c8
  ```

---

## 6. Required Architecture Authority Updates (Before Spec Approval)

Per `changes/spec-driven-development.md`, the following narrow updates to `architecture/bifrost-design.md` must be agreed during `$wyrd-design` and settled before `$wyrd-spec` approval:

1. **Oracle planning (`architecture/bifrost-design.md#immutable-planning-and-source-authority`):** Document Interactive prepared-plan template caching keyed by `(tenant, snapshot, normalized SQL)` with per-execution binding, and scoped internal 3-tier point-lookup entrypoints that preserve identical snapshot, tenant, admission, and read-audit invariants.
2. **Variant shredding (`architecture/bifrost-design.md#variant-shredding`):**
   - Document the optional per-file unshredded-key Bloom filter in `wyrd.variant.v1` and its graceful fallback for legacy files.
   - Update the Forge bullet ("Forge samples nothing... Forge only keeps or drops keys") to permit bounded, strictly per-`(tenant, table)` advisory query-heat promotion (`write_sampled_keys ∪ hot_queried_keys`) capped by `max_emitted_children`, preserving identical behavior when cold.
