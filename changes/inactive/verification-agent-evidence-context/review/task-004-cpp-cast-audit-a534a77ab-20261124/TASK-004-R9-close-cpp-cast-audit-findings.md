---
id: TASK-004-R9
kind: remediation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 13
requirements: [REQ-006, REQ-009]
depends_on: [TASK-004-R7]
parent_task: TASK-004
remediates: [FIND-TASK-004-14, FIND-TASK-004-16, FIND-TASK-004-17, FIND-TASK-004-18, FIND-TASK-004-19, FIND-TASK-004-20, FIND-TASK-004-21, FIND-TASK-004-22, FIND-TASK-004-23, FIND-TASK-004-24, FIND-TASK-004-25, FIND-TASK-004-26, FIND-TASK-004-27, FIND-TASK-004-28]
---

# Close the operation-wide C++ cast audit findings

A scientist supplying an explicit table schema must receive the pinned C++
conversion result or refusal. The current port can still produce different
decimal values, lose zero-width list rows, evaluate the wrong container values,
and accept or refuse other conversions differently. Complete these diagnosed
branches in the existing Arrow owners and preserve the verified shared Wyrd
publication path.

The operation-wide audit confirms thirteen additional causes beyond FIND-14.
Its passing baseline omitted the necessary parameter and physical-input shapes.
This task consolidates those causes and the extension-only R8 handoff into one
correction packet under approved revision 13. Reuse any ongoing R8 corrections
after establishing their correspondence and verifying their closure; do not
implement those fixes twice or require a separate sequential R8 round.
No renewed specification approval is required.

## Subject, authority and validated evidence

- Audited Wyrd: `a534a77abac73fe75a49a718c2229d86a0d07971`.
- Audited Arrow: `a5c1d8aba0c74e5a316ed62646443afb374f5eb9`.
  Source of record: detached clean `/tmp/wyrd-cpp-cast-audit-a5c1d8a`.
- Managed implementation checkout:
  `/home/thorrester/Documents/GitHub/arrow-rs-cast-policy`,
  branch `bohmian/wyrd-production`. It advanced during audit to `53ec40e`;
  that newer implementation is not reviewed by this packet. Establish the
  actual implementation base and patch correspondence before carrying fixes.
- Reference: Apache Arrow C++ / PyArrow 24.0.0; C++ commit
  `31b4b6c0a0a7e7c117312d285541a21446675ec6`.
- Approved spec revision 13 working blob:
  `f24867b62bab17da9432c74e2ea6dd2d3b42b389`, REQ-006/009.
  Finalized [cast design](../../design/schema-cast-root-cause.md), blob
  `c8ec74c7c295d06a037968738f3fc3d5fda8cf31`.
- Original [TASK-004](../../tasks/TASK-004-experiment-recording-sdks.md),
  [R7](../task-004-r6-e6c0d31e7-20261124/TASK-004-R7-close-cpp-cast-findings.md),
  prior [R8 handoff](../task-004-r7-a534a77ab-20261124/TASK-004-R8-preserve-extension-cast-context.md).
- Canonical diagnoses, source locations, authority, reference outputs and
  independent dispositions: [findings-validation.md](findings-validation.md).
  Executed proof: [execution-evidence.md](execution-evidence.md).
  Family/source mapping is retained in the three discovery reports.

The pinned baseline passes 51,095 executions with 96 approved UTF8 differences.
Ten new diagnostic groups execute 733 comparisons with 271 mismatches, including
two known14 failures. These counts are executions, not independent causes.
Moving-checkout runs were invalidated and replaced by detached-candidate runs.

## Correction boundary and invariants

Fix each diagnosed branch at its existing conversion/context/kernel or result
representation owner. Reuse matching native Rust behavior and existing source
encoding, precision, formatting and array construction facilities. Address the
reference algorithm and affected sibling handoffs, rather than special-casing
the supplied literal inputs. Helpers, private signatures and fixtures remain
implementation-owned. No new product guarantee is introduced by this packet.

Preserve legacy `cast`, `cast_with_options`, `CastOptions` layout/defaults and
other consumers. Keep Wyrd's one SAFE call, stable
`WYRD_EXPERIMENT_422_INVALID_INPUT`, equal-schema sharing, blocking preparation,
dictionary selection and existing publication/failure/cancellation fences.
Keep FIND-12/13/15 and earlier TASK-004 closures intact.

Preserve sound Rust strings and arrays. In particular, solve child-nullability
representation coherently; do not bypass constructor invariants with unchecked
construction or globally weaken nullability validation. Preserve distinct
capacity refusal semantics through suitable existing error representation and
test mapping without requiring a breaking public ArrowError variant. Neither
case permits a new inferred conformance exception.

No second dispatcher, production C++ bridge, SDK cast, whole-output validation
or metadata walker, whole-table copy, new Bifrost type/SDK argument, queue,
allocator, runtime or lifecycle redesign. No benchmark or unrelated compute
engine API. Preserve reference evaluation quirks and physical selection, even
where a different rule would appear more intuitive.

## Ordered closure scenarios and implementation evidence

All entries map to REQ-006; integration also preserves REQ-009. Add permanent
identical-input cases to the existing cast-reference owner before production
fixes. Use independently observable cases so an earlier failing assertion cannot
mask another scenario's RED. Under each entry, record assertion locations,
exact commands, expected failing behavior, GREEN, final source identity and
remaining limits. Audit diagnostics are current evidence, not historical RED;
preserve all recorded prior TDD violations.

1. **FIND-14 — Recursive extension identity and empty evaluation.** SAFE List
   `[[0,1,3]]` with tinyint/Int8 children to smallint/Int16 children refuses
   TypeError. Empty Struct<x:Int8> to smallint succeeds with target identity.
   Preserve same-extension/storage success and ordinary empty Struct→Int16
   refusal. Retain field context through existing recursive handoffs and apply
   extension registration/evaluation before storage lowering. Verify any R8
   work already implementing this instead of duplicating it.

   Evidence: PASS. Reused R8 fork `53ec40e` after confirming it is the base of this work: the R8 cases at `arrow-pyarrow-testing/tests/cast_reference/corpus.py`:1775-1792 (list/large/fixed list of tinyint→smallint, struct and map variants, empty containers to an extension) agree in GREEN. No second implementation. The `cast::tests::extension_casts_reuse_storage` selector passes. RED for this entry is the R8 record; it is not re-manufactured here.

2. **FIND-16 — List selection and conversion order.** Offsets `[0,1,2]`,
   children `["bad","2"]`, parent slice `(1,1)` to List<Int32> returns
   `[[2]]`. Offsets `[0,1]`, children `["2","bad"]` to FixedSizeList<Int32,1>
   refuses Invalid. Cover List/LargeList and affected existing offset-width
   handoffs at the same owner. Preserve physical prefix/tail values, each
   registered path's C++ ordering, and the reference's literal slicing rule.

   Evidence: PASS. `ListSelection` registry, `arrow-pyarrow-testing/tests/cast_reference/corpus.py`:1836 and its generator. RED = `/tmp/wyrd-r9-red.txt` (fork `51696d5` corpus over `53ec40e` code, 636 mismatches); GREEN = `/tmp/wyrd-r9-cast-reference.txt` (fork `95cf6fc`): 13/17 RED → 0/17 GREEN. Fix at `arrow-cast/src/cast/list.rs` (`CppList::select`, `conversion_list`, `conversion_list_to_fixed_size_list`), C++ `CastList::HandleOffsets` / `CastVarToFixedList`. Covers List/LargeList/ListView/LargeListView/Map sources to List, LargeList and FixedSizeList. Limit: Rust has no C++-style "sliced" flag; a nonzero offsets-buffer `ptr_offset()` stands in for it. Buffers that are sliced views of a larger allocation (such as IPC bodies) count as sliced. Results differ only when the child holds values outside the referenced range.

3. **FIND-17 — Dictionary encode before converting.** The 129 distinct strings
   formed by zero-prefixing `"1"` refuse Invalid on Dictionary<Int8,Int32>
   because encoded source index 128 does not fit. Strings `true/null/false`
   convert to dictionary Boolean; `2024-01-01` converts to dictionary Date32.
   Encode source values, convert indices, then dictionary values through
   existing owners/context. Preserve selected-only primitive conversion and
   all-dictionary-value evaluation controls. Do not add target-specific packers.

   Evidence: PASS. `DictionaryEncoding`, `arrow-pyarrow-testing/tests/cast_reference/corpus.py`:1856. 12/38 RED → 0 GREEN, including 129 distinct strings to Dictionary<Int8,Int32> (Invalid), Boolean and Date32 values, and the selected-only primitive controls. Fix: `cast/mod.rs` byte→Dictionary arm under conversion: `pack_byte_to_dictionary::<Int32Type>`, then the existing `dictionary_cast` for indices and values. There is no target-specific packer. Limit: the comparison is logical, so physical dictionary encoding equality is not proven (entry 16).

4. **FIND-18 — Map sorted metadata.** Map<Utf8,Int32,unsorted> `[[('a',1)]]`
   converts to the same map with keys_sorted=true, preserving entries and the
   requested type. Correct the reference-mode map dispatch/constructor guard.
   This changes target metadata; it does not introduce a sorting operation.

   Evidence: PASS. `NestedTypes`#0-1, `arrow-pyarrow-testing/tests/cast_reference/corpus.py`:1895. RED → GREEN for unsorted→sorted and sorted→unsorted map. Fix: Map→Map routes through `conversion_list` with the requested target type.

5. **FIND-19 — Zero-width fixed-list row count.** FixedSizeList<Int32,0>
   `[[],[]]`, no validity bitmap, to FixedSizeList<Int64,0> retains two rows.
   Use existing explicit-length construction at the fixed-list owner, retaining
   nulls and ordinary nonzero-size behavior. Assert length as well as children.

   Evidence: PASS. `NestedTypes`#2-3: zero-width FixedSizeList (also from empty lists) RED → GREEN, with length asserted by the comparator. Fix: `FixedSizeListArray::try_new_with_length` in the FSL→FSL arm and in `conversion_list_to_fixed_size_list`, under conversion only.

6. **FIND-20 — List child-nullability representation.** List<nullable Int32>
   `[[null]]` to List<nonnullable Int64> returns `[[null]]` and the requested
   descriptor, as the reference does; LargeList agrees. Implement and prove a
   sound compatible result representation at the existing Arrow boundary.
   Preserve C++ Struct's distinct nullability refusal. No unchecked bypass,
   global validation weakening or new exception.

   Evidence: **FAIL — needs a maintainer decision.** `NestedTypes`#4-5 (List and LargeList `[[null]]` to a non-nullable item) are the only 2 GREEN mismatches. Rust refuses with `InvalidArgumentError("Non-nullable field of ListArray \"item\" cannot contain nulls")`. Every validated constructor refuses this layout: `ListArray::try_new` (`arrow-array/src/array/list_array.rs:237`) and `ArrayData::validate_nulls` (`arrow-data/src/data.rs:1564`). Producing the C++ result needs unchecked construction or weakened nullability validation, and this packet forbids both. Struct's distinct refusal (#6) still agrees. On 2026-11-25 the maintainer approved it as a revision 14 exception (refused `Invalid`). The marking and category mapping move to [TASK-004-R10](../task-004-r9-full-cast-audit-95cf6fc-20261125/TASK-004-R10-close-full-cast-audit-findings.md) scenario 7.

7. **FIND-21 — Listview reference evaluation.** Padded offsets backing
   `[0,2,3]`, sizes `[1,1,1]`, Int32 children `[10,20,30,40]`, parent slice
   `(0,2)` to List<Int64> returns `[[10,20],[30]]`. Cover the corresponding
   LargeListView→LargeList path. Match the registered reference offset
   evaluation at the existing owner; preserve legacy view behavior. The probe
   keeps every reference offset read in bounds; do not rely on undefined reads.

   Evidence: PASS. `NestedTypes`#7-12 (sliced and padded adjacent ListView/LargeListView to List/LargeList) RED → GREEN via `CppList::new`, which reads view offsets as list offsets. Limit: C++ reads an unseen `offsets[len]`, which Rust approximates as last offset + last size. Rust refuses decreasing offsets with a CastError rather than reading out of bounds. The corpus corrections pad the backing (`from_arrays([0,1,2,3],[1,1,1,1])`) so that every C++ read stays in bounds.

8. **FIND-22 — Reference identity equivalence.** ListView<source_name:Int32>
   `[[7]]` to ListView<target_name:Int32> succeeds with the target descriptor;
   LargeListView also succeeds. Apply C++ type-equivalence/identity semantics
   at the existing reference dispatcher before registration. Trace sibling
   uses affected by that same equivalence decision; retain genuinely unsupported
   nonidentity operations and extension identity restrictions.

   Evidence: PASS. `NestedTypes`#13-16 (ListView/LargeListView renames, list of list views, list renames) RED → GREEN. Fix: `cpp_equal` + `relabel` in `cast_with_context` before registration. Equality ignores list, list-view and map item names and metadata; it keeps nullability, extension identity, struct/union names, keys_sorted, dictionary and run-end types. The ListView rename cases compare arrays only (`exact()`), because the C++ scalar path has no list-view cast. TDD: the identity code was written before its corpus re-run (violation, recorded).

9. **FIND-23 — Floating NaN payload grammar.** String/binary representations
   containing `nan(payload)`, `-nan(foo)`, `+nan()` or `NAN(123)` convert to
   Float32/64 NaN with nulls preserved. Invalid `nan(a-b)` and trailing bytes
   refuse. Extend only reference-mode parsing with complete-consumption C++
   grammar, covering the existing six source representations, SAFE/UNSAFE
   and applicable variants. Keep legacy parsing and the UTF8 exception intact.

   Evidence: PASS. `FloatParsing`, `arrow-pyarrow-testing/tests/cast_reference/corpus.py`:1909. 240/1152 RED → 0 GREEN across the six string/binary sources, Float32/64, SAFE/UNSAFE, nulls, and the invalid `nan(a-b)` / trailing-byte refusals. Fix: `parse_cpp_float` in `cast/string.rs` (sign + `nan(` [A-Za-z0-9_]* `)`), on the conversion path only.

10. **FIND-24 — Byte endpoint capacity/refusals.** Valid one-null LargeBinary
    with absolute offsets `[2**31,2**31]` and that buffer endpoint refuses
    Invalid for Binary and CapacityError for BinaryView, matching C++.
    Preserve absolute offsets, null-slot and sliced-input policy. Use sparse
    mapped support rather than a populated large value. Correct opt-in byte
    conversion and faithfully distinguish error categories in test support;
    do not collapse every refusal to Invalid or force a breaking error enum.

    Evidence: PASS. `ByteCapacity`, `arrow-pyarrow-testing/tests/cast_reference/corpus.py`:1936. 9/9 RED → 0 GREEN. Sparse mapped offsets with endpoint 2**31: Binary/Utf8 targets refuse Invalid (CastError) and view targets refuse CapacityError. Fix: `conversion_byte_capacity` in `cast/mod.rs`. The view refusal reuses the existing `ArrowError::OffsetOverflowError`, which the test comparator (`cast_reference.rs` `category()`) maps to `ArrowCapacityError`. No new variant. Limit: for LargeBinary→views, the order between UTF8 validation and the capacity check is not compared, because that needs a populated 2 GiB value.

11. **FIND-25 — Decimal-to-real arithmetic.** Decimal128(18,1)
    `9007199254740993.1` converts to Float64 `9007199254740992.0`, not
    `9007199254740994.0`. Scale-1 `0.3` uses the reference's exact
    `0.30000000000000004` result. Implement C++ target-width arithmetic,
    reciprocal and whole/fraction behavior at the existing decimal owner.
    Cover all four widths, signs/nulls, Float32/64 and independent options;
    preserve legacy arithmetic and exact comparisons.

    Evidence: PASS. `DecimalToReal`, `arrow-pyarrow-testing/tests/cast_reference/corpus.py`:1959. 176/1017 RED → 0 GREEN across all four widths, signs, nulls, Float32/64 and option variants. Fix: `CppToReal` / `conversion_decimal_to_real` in `cast/decimal.rs` (C++ `DecimalRealConversion::ToReal`), with the Float arms of `cast_from_decimal` under conversion. Shared proof: entry 15.

12. **FIND-26 — SAFE working-width precision.** Decimal64/128/256 with
    `2147483648` or `-2147483648` to Decimal32(9,0) refuses Invalid under SAFE.
    Correct the i32 minimum precision check at its existing owner, preserving
    reference narrowing order, adjacent refusals, truncate-enabled behavior
    and wrap-to-zero controls. Do not impose the Decimal32 minimum rule on
    widths whose C++ precision algorithm differs.

    Evidence: PASS. `DecimalPrecision`, `arrow-pyarrow-testing/tests/cast_reference/corpus.py`:1973. 12/124 RED → 0 GREEN. Fix: `WrappingDecimal::fits` in `cast/decimal.rs`. i32/i64 refuse the minimum, i128/i256 keep C++ wrapping. Adjacent, truncate-enabled and wrap controls agree.

13. **FIND-27 — Timezone offset grammar.** Timestamp(s) `[0,null,1]` with
    `+01`, `+0060` or `+00:60` refuses Invalid for actual date/time/string
    localization. Valid `+0100` and `+01:00` still succeed with exact values.
    Validate reference syntax/component limits at the opt-in zone owner before
    reusing timezone facilities. Preserve IANA/legacy behavior and conversions
    that need no zone lookup, including closed FIND-13's numeric case.

    Evidence: PASS. `ZoneOffsets`, `arrow-pyarrow-testing/tests/cast_reference/corpus.py`:1985. 135/550 RED → 0 GREEN. Fix: `cpp_offset` in `cast/temporal.rs` (C++ `LocateZone` grammar, hours < 24, minutes < 60), on the conversion-only zone path. `+0100` / `+01:00` controls and the numeric unknown-zone case (FIND-13) still pass.

14. **FIND-28 — Decimal formatting scale sentinel.** Valid Decimal32(1,-10)
    zero/null converts to the reference text
    `<scale out of range, cannot format Decimal32 value>`/null. Cover the
    corresponding Decimal64/128/256 scales -19/-39/-77, all three string
    targets, and in-range controls. Add the per-width scale behavior at the
    existing reference formatter, preserving nulls and legacy formatting.

    Evidence: PASS. `DecimalFormatting`, `arrow-pyarrow-testing/tests/cast_reference/corpus.py`:1999. 24/96 RED → 0 GREEN for Decimal32/64/128/256 at the scales -10/-19/-39/-77 and the in-range controls, across Utf8/LargeUtf8/Utf8View. Fix: the scale sentinel in `decimal::<T>` in `cast/string.rs`.

15. **Integrate and prove delivery — all findings / REQ-006/009.** Preserve
    published fork ancestry and the existing R6 entry-5 ordinary non-force
    push authorization. Repin the complete Arrow/Parquet/Variant family,
    lockfile and generated workspace-hack together. Rebuild Python and Node
    natives before focused journeys. Extend the existing shared SAFE test
    and Python publication journey for supported explicit Float64 conversion
    (decimal exact-value readback and valid NaN-payload acceptance), with nulls
    and failure controls; keep general unsupported Bifrost types in fork tests.
    Run the existing Rust/Python/TS journeys and retain all prior closures.
    Record final Wyrd/fork commits and actual platform coverage.

    Evidence: PASS except FIND-20. Fork `53ec40e..95cf6fc` (`51696d5` corpus, `cecd9a0`, `95cf6fc`) was pushed to `bohmian/wyrd-production` with an ordinary push. Wyrd `d4c763475` repins Arrow/Parquet/Variant, `Cargo.lock` and workspace-hack together. It extends `crates/shared/wyrd-client/src/experiments/table.rs` `a_cast_follows_the_arrow_cpp_safe_cast`: Decimal128(17,1) `[0.3, null, 9007199254740993.1]` → `[0.30000000000000004, null, 9007199254740992.0]`, `nan(123)` / `-nan(abc_9)` / null / `1.5`, and `nan(1-2)` refused. It also extends `test_experiment_tracking.py::test_a_trial_publishes_outputs_and_links_cards` with the same cases, plus PyArrow agreement and Bifrost readback.
   RED: the wyrd-client selector against the old pin `53ec40e` failed at `table.rs:658` with `[Some(0.3), None, Some(9007199254740994.0)]`, so the decimal case failed. The NaN assertions were masked by that earlier failure; their RED is the fork FloatParsing record. The Python journey was not run RED, because that would need a native rebuild on the old pin.
   GREEN: the wyrd-client selector, `py:setup`, the Python journey (1 passed), the Rust journey (1 passed), `ts:build`, `ts:build:testing`, and the TS journey (1 passed). Other checks green: `check:workspace-hack`, `check:deps`, `fmt`, `lints`, `py:lints`, `git diff --check`; fork `cargo test -p arrow-cast --all-features` (427 + 15 passed), and fork fmt and clippy `-D warnings`. The cast-reference run fails only on the 2 FIND-20 executions; it has 96 approved UTF8 differences. Platform: Linux x86_64 only.

16. **Correct completion evidence — REQ-006.** Account for the actual comparison
    boundary and omitted parameter/physical branches in the packet's completion
    claims. Distinguish compute Cast from direct Scalar::CastTo formatting,
    per-array/chunk comparisons from native zero-chunk container shape, and
    logical dictionary equality from physical encoding. Scalar-only expected
    translations need an applicable assertion or explicit accurate accounting.
    Preserve historical runs and revision 13's sole exception; no new unrelated
    scalar/chunked API or production edit is justified by a proof gap alone.

    Evidence: PASS (accounting). The comparator runs compute Cast over arrays, `scalar[i]` and `slice` variants. It does not run direct `Scalar::CastTo` formatting, so scalar-only C++ expectations are compared only through the array path. Zero-chunk ChunkedArray container shape is not compared. Dictionary results are compared logically, not by physical encoding. ListView rename scalar variants are excluded because C++ has no list-view scalar cast (NotImplemented). The faithfulness limits from entries 2, 7 and 10 apply. Historical runs and revision 13's sole UTF8 exception are preserved. FIND-20 is reported as open, not as an exception.

## Verification

The existing reference corpus/harness is the integration tier for identical
inputs, options, physical layouts, output type/values/nulls/identity and refusal
categories. Add the permanent cases there; `/tmp` diagnostics are reproducible
audit evidence, not permanent regression coverage. Keep exact comparisons.

```sh
CAST_REFERENCE_REPORT=/tmp/wyrd-r9-cast-reference.txt mise exec -- /home/thorrester/.cache/arrow-cast-reference/run.sh
mise exec -- cargo +1.98.1 test --manifest-path /home/thorrester/Documents/GitHub/arrow-rs-cast-policy/Cargo.toml --locked -p arrow-cast --all-features
mise exec -- cargo +1.98.1 nextest run --manifest-path /home/thorrester/Documents/GitHub/arrow-rs-cast-policy/Cargo.toml --locked -p arrow-cast --all-features --lib -E 'test(=cast::tests::extension_casts_reuse_storage)'
mise exec -- cargo nextest run --locked -p wyrd-client --features internal --lib -E 'test(=experiments::table::tests::a_cast_follows_the_arrow_cpp_safe_cast)'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_experiment_tracking.py::test_a_trial_publishes_outputs_and_links_cards'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=experiment_tracking::a_trial_publishes_outputs_and_links_cards)'"
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/experiment-tracking.test.ts -t "^a trial publishes outputs and links Cards$"'
```

Use `py:setup`, `ts:build` and `ts:build:testing` for native integration. Keep
Cargo operations sequential within a shared target. Run existing fork fmt/clippy
and affected harness checks; Wyrd fmt/lints, `check:deps`,
`check:workspace-hack`, and affected Python/TS format/lint/type/package checks
from R7. Confirm exact selectors for any additional kernel tests before RED.
No full journey suite, aggregate gate or benchmark is required here.

Completion requires observable closure of the fourteen retained causes, coherent
final-pin integration and honest conformance accounting. Do not require approval
of the already approved scope or treat passing the old corpus as closure.
