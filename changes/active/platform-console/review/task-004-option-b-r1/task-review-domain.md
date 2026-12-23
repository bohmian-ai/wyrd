## Verdict — FIX_REQUIRED

Static review of the requested Wyrd working tree and DataFusion commit `0d3876567c3ae78f39f4f5ae4e6e22c2cf7f838b`. No builds, tests, benchmarks, or EXPLAIN executions performed.

## Audited files and invariant checks passed

| Files | Static checks passed |
|---|---|
| `functions-variant/src/length.rs` | Nullable `Int64`, checked cardinality conversion, SQL null, Variant null, non-array values, empty arrays, scalar preservation and shredded layouts. |
| `vortex/evidence.rs`, `hot_files.rs` | Field-name and field-ID matching, Binary lowering with fixed-width validation, empty/all-null/NaN guards, absent-bound preservation and cached-footer-only access. Group statistics explicitly downgraded to `Inexact`. |
| `query/{sql,executions,floor,collect}.rs` | Nanosecond binds, shared execution selection, AST-validated predicates, caller-scoped execution and cancellation. |
| `control/{sql,search}.rs` | Native Variant cardinality, bounded ordinal generation, exact execution/result joins and strict drift predecessor ordering. |
| `observe/{sql,service}.rs` | Native binary identity predicates, whole-trace context, deterministic pagination and typed grouping. |
| `short_links/{service,routes}.rs` | Authenticated caller, tenant-scoped connections and target reauthorization. |
| `pg_verify_search.rs`, `pg_observe.rs` | Production SQL builders, live plan mutations, real trace searches and independently observable file-count controls. |

No recursive product SQL, serialized-input membership, or `strpos` membership found. `strpos` remains an explicitly admitted predicate function. No additional synchronous PostgreSQL, Scribe, Vault or object-storage wait identified in the reviewed pruning changes.

## Findings

### MAJOR — F1. Invalid Verify page limits silently accepted

**`control/sql.rs:90–98`**

`VerifyPage::new` applies `.clamp(1, VERIFY_PAGE_MAX)`. A request for zero or an excessive page size becomes a successful query.

**Invariant:** Audit §5.1 requires validation before execution.

**Fix:** Make page construction fallible, reject invalid supplied limits and retain defaults for omitted limits. Assert HTTP refusal and zero Oracle submissions for both boundaries.

### MAJOR — F2. Histogram discovery still executes scalar aggregation

**`observe/service.rs:1012–1039`, `observe/sql.rs:1558–1597`**

An ungrouped name-only histogram first executes `metric_scalars`, including a partitioned `lag` and bucket aggregation. The service discards those plotted values when it discovers the histogram and submits another query.

**Invariant:** Audit §12.6 explicitly removes scalar aggregation from histogram fallback.

**Fix:** Separate compatible identity discovery from histogram processing while preserving the one-statement numeric and two-statement histogram budgets. Add production-plan coverage proving histogram discovery avoids scalar window computation.

### MAJOR — F3. EXPLAIN ordering checks accept incorrect ordering tuples

**`pg_verify_search.rs:553–578, 636–673`**

The physical aliases correctly distinguish filtered failure counts from total counts. However, `orders_by` searches ordered substrings. An additional leading sort key still passes. `SUBJECT_THEN_NEWEST` also accepts `subject_name DESC`, because it checks only the column name.

The six live mutations at lines 1922–1987 do not exercise either failure.

**Invariant:** Audit §16.2 requires the actual ordering tuple in both plan layers.

**Fix:** Compare normalized complete ordering expressions, including direction and null placement. Add live mutations for an extra leading key, reversed grouping direction and altered aggregate ordering.

### MAJOR — F4. Continuation and drift plan evidence is incomplete

**`pg_verify_search.rs:1807–1822, 1827–1888, 2026–2052`**

- Continuation detection checks SQL string length. A redundant `AND TRUE` would satisfy it.
- Filtered facet plans reuse a position obtained from an unfiltered request.
- Review-dependent plans check table presence without continuation or bounded ordering.
- Drift has behavioral coverage but no production EXPLAIN coverage in the requested matrix.

**Invariant:** Audit §16.2 requires real continuation predicates, applicable binds, scan restrictions and bounded ordering.

**Fix:** Obtain each continuation from its corresponding HTTP selection. Assert its actual comparison tuple and binds. Extend the plan matrix to review-dependent continuations and both drift statements.

### MINOR — F5. Unrequested review columns remain fabricated

**`control/sql.rs:229–239`**

The non-review branch still projects five `NULL AS ...` expressions, retaining the implementation explicitly identified in audit §5.1.

**Fix:** Omit unused review projections and let the typed response assembly represent absent enrichment.

### MINOR — F6. Keyed collection retains redundant JSON serialization

**`query/collect.rs:628–647`**

Each non-null cell is encoded, parsed into `JsonValue`, then serialized into a newly allocated vector solely to measure its length.

**Invariant:** The audit identifies repeated JSON reconstruction as a collection performance defect.

**Fix:** Reuse the encoded representation where byte-equivalent, or use a counting writer for canonical JSON measurement. Preserve exact byte-ceiling behavior.

## Trace-pruning assessment

**`pg_observe.rs:1900–1986` — No finding.**

Four independently flushed files, verified publication count, exact matching and context rows, and the `[1, 2, 4]` counter assertions provide meaningful falsifiability. Opening unrelated files increases the measured count. Losing the context file fails the root and span-count assertions. The four-day control detects an insensitive counter.

The test establishes file-count behavior through returned identities. It does not independently identify the physical pruning mechanism.

**Verification limit:** Runtime plan formatting, merged scan statistics, tenant enforcement outside the listed files and measured hot-path behavior remain unverified under the requested read-only scope.