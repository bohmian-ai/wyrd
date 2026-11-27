---
id: TASK-004-R10
kind: remediation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 15
requirements: [REQ-006, REQ-009]
depends_on: [TASK-004-R9]
parent_task: TASK-004
remediates: [AUDIT-A1, AUDIT-A2, AUDIT-A3, AUDIT-A4, AUDIT-A5, AUDIT-A6, AUDIT-A7, AUDIT-A8, AUDIT-A9, AUDIT-A10, AUDIT-A11, AUDIT-A12, AUDIT-A13, FIND-TASK-004-20]
---

# Close the full cast audit findings

A scientist logging a table with an explicit schema must never crash their
process with one cell of decimal text. They must also get the pinned C++
result, or one of the spec's approved exceptions. The full audit after R9 found
two panics, eight deterministic port gaps and five differences the maintainer
approved as exceptions in revision 14.

## Subject and authority

- Fork `95cf6fc` (`bohmian/wyrd-production`), Wyrd `d4c763475`.
- Reference: Arrow C++ / PyArrow 24.0.0, C++ `31b4b6c0a`.
- Spec revision 14 REQ-006 (approved 2026-11-25, with four new exceptions).
- Findings, inputs and C++/Rust source locations: [audit.md](audit.md).
  Reproducing probes: `/tmp/wyrd-r9-audit-probes/` (diagnostics, not RED).

## Boundary

The rules are R9's:
- Fix each finding at its existing owner, gated on `cast_options.conversion`.
- Leave legacy `cast` and `CastOptions` unchanged.
- Use no unchecked construction and add no new `ArrowError` variant.
- Add no second dispatcher and no benchmark.

Add permanent identical-input cases to `cast_reference/corpus.py` first and
record their RED. An approved exception is marked the way the UTF8 exception
is (`INVALID_UTF8_STRINGS`): the comparator reports it apart from agreement,
and any other difference still fails.

## Ordered scenarios and evidence

1. **A1/A2 — decimal parse panics (do first).** These inputs must not panic:
   - `"0."+"0"*130` to Decimal128(10,2), `"0e-66"` to Decimal64(10,2) and
     `"0."+"0"*40` to Decimal32(5,2) must give `0.00`;
   - `"1e-300"` to Decimal128(10,2) must refuse Invalid, or give `0.00` under
     truncate;
   - `"1e-2147483648"` and `"1.5e-2147483647"` must refuse Invalid in debug
     and release.

   Fix the rescale multiplier in `decimal.rs` (the `pow_wrapping` wrap to 0)
   and the scale subtraction at `decimal.rs:1128`. Add the shared Wyrd SAFE
   test case proving `cast_batch` refuses rather than panics.

   Evidence: PASS. Fork `c636c3d` (`decimal.rs`):
   - The string parser computes the scale in wrapping 32 bits, as C++ does.
   - Every rescale by more digits than the width holds goes through
     `truncating_rescale` / `checked_rescale` (`WrappingDecimal::MAX_DIGITS`):
     zero stays zero, any other value refuses data loss, and truncation gives 0.

   RED:
   - `DecimalParsing` (corpus `7ea3343`) panicked with divide by zero, and
     with subtract overflow at `decimal.rs:1128`.
   - `cast::tests::test_conversion_cast_decimal_extreme_scales` panicked with
     "attempt to calculate the remainder with a divisor of zero".
   - The Wyrd selector, extended at `table.rs` ("Decimal text with a scale past
     every width"), panicked the same way on pin `95cf6fc`.

   GREEN: `DecimalParsing` 0 of 224 executions disagree, the unit test passes,
   and the Wyrd selector passes on `2cbf7f0`. The case `1e-2147483648` refuses
   Invalid in debug. Release was not run; the wrap is explicit
   `wrapping_sub`, not overflow-checked arithmetic.

2. **A3 — Decimal32/64 to wide integers.** Under SAFE, every non-null value
   is refused Invalid for Decimal32 to UInt32/UInt64/Int64 and for Decimal64
   to UInt64. All-null input succeeds, and `allow_int_overflow` converts.
   Decimal64 to Int64/UInt32 and the 128/256-bit widths are unchanged.

   Evidence: PASS. Fork `9d7ddf4`: `conversion_decimal_to_integer` refuses
   every value when C++ wraps the target bounds of a 32/64-bit decimal to an
   empty range, unless `allow_int_overflow` is set.

   `DecimalToWideInteger` covers SAFE, overflow, all-null and the unchanged
   widths. RED: 30 of 272 executions disagree. GREEN: 0 of 272.

3. **A8 — zoned timestamp formatting range.** Apply the C++ check to the
   local time: a local year at or past ±32768 refuses Invalid, and a UTC value
   outside ±32767 whose local time is in range formats as C++ does. The naive
   formatter is unchanged.

   Evidence: PASS. Fork `779a367` (`string.rs` `formatted`):
   - A zoned timestamp checks the local instant and refuses `CastError` when
     the local year is out of range.
   - The naive path keeps the `<value out of range: …>` text.
   - The formatter is now fallible and writes rows into the target builder
     from one reused buffer, with no per-row `String` clone.

   `ZonedFormatting` RED: 12 of 15 executions disagree. GREEN: 0 of 15.

4. **A9 — extension to an unregistered storage target.** An extension over
   ListView, LargeListView, Union or RunEndEncoded storage, cast to that
   storage, refuses NotImplemented, including when the input is empty. An
   extension over Dictionary to Null refuses too. Same-extension and other
   storage casts are unchanged.

   Evidence: PASS for ListView, LargeListView and Dictionary→Null; Union and
   RunEndEncoded proven by source only. Fork `2bb7b0a`
   (`cast_field_with_context`): an extension cast to a non-extension type that
   `cpp_registered(Null, to)` rejects refuses `NotYetImplemented`, empty input
   included. The exception is null storage to Null, which C++ registers
   explicitly (`scalar_cast_numeric.cc:1090`).

   `ExtensionStorage` RED: 6 of 7 executions disagree. GREEN: 0 of 7, and
   every extension registry together has 0 disagreements.

   Limit: Rust FFI cannot import PyArrow's Union, RunEndEncoded or Null-typed
   extension storage. Those cases were removed from the corpus, and the rule
   covers them by the same branch.

5. **A10 — FixedSizeList whole-child conversion.** For FixedSizeList to
   FixedSizeList, convert the unsliced child as C++ does. For FixedSizeList to
   List/LargeList at offset 0, include the trailing child values. A bad value
   outside the selection then refuses Invalid. Children that are all valid
   still agree.

   Evidence: PASS as an approved exception (spec revision 15, approved
   2026-11-25). arrow-rs `FixedSizeListArray::from(ArrayData)`
   (`arrow-array/src/array/fixed_size_list_array.rs:488`) slices the child to
   `offset*size .. len*size`, so the values outside the selection, which C++
   converts, are not reachable. The maintainer approved converting only the
   selected values.

   Fork `ba5f9c2` adds the `UNSELECTED_LIST_VALUES` cases to
   `ApprovedExceptions`:
   - a trailing `'x'` to FSL, List and LargeList;
   - a leading `'x'` to FSL.

   C++ refuses Invalid and Rust returns exactly the approved `[[1]]`. The
   comparator's `excepted` now lets an approved result stand against a C++
   refusal; any other Rust result still fails. Reported as 4 approved
   executions.

6. **A11/A12 and the source-only items — error categories and capacity.**
   - Dictionary<string_view/binary_view> to an incompatible target refuses
     Invalid: the compatibility check comes before the view check.
   - A null-typed struct field to a non-nullable field refuses as CastError
     (Invalid), using its logical null count.
   - FixedSizeBinary to BinaryView/Utf8View refuses CapacityError past the C++
     limit, `(offset + length - 1) * width`.
   - An oversized FixedSizeBinary to Binary refuses as CastError.
   - An empty zone string `""` is treated as no zone.

   Prove the capacity item without a populated 2 GiB value, or record why
   that is not possible.

   Evidence: PASS.
   - Fork `c9d63f2` moves the dictionary compatibility check before the view
     refusal, and counts a Null-typed struct field's length as its nulls.
   - Fork `e4688d5` adds `conversion_fixed_size_binary_capacity`. It refuses
     `CastError` past `width*len` for Binary (the Utf8 route included), and
     `OffsetOverflowError` (CapacityError) past `(offset+len-1)*width` for
     views, with the offset read from the value buffer.
   - Fork `0373789` makes `zone(Some(""))` no zone.

   `ErrorCategories` RED: 14 of 16 executions disagree. GREEN: 0 of 16. The
   capacity cases use a sparse mmap FSB `binary(1<<20)` of length 2049, so no
   populated 2 GiB buffer is needed.

   `cast::tests::test_conversion_cast_empty_zone_is_no_zone` RED: "Cannot
   locate or parse timezone ''". GREEN: passes.

   Limits:
   - C++ casts the sliced FSB→Binary/Utf8 case to an invalid wrapped-offset
     array, so only views compare.
   - For Utf8View, Rust checks capacity before UTF-8, while C++ validates
     UTF-8 first. This differs only when both fail.

7. **Approved exceptions (revision 14).** Mark and prove each exception
   category; any other difference must still fail the comparison.
   - FIND-20 / A13: List/LargeList `[[null]]` to a non-nullable item, a map
     with a null value to a non-nullable value field, and a struct field with a
     dictionary or run-end-encoded null. Each refuses `Invalid` (CastError),
     not an unmapped `InvalidArgumentError`.
   - A4: float to Decimal64 with C++'s ≥64-bit shift returns the correctly
     rounded value.
   - A5/A6: a local day outside int32, or an instant outside chrono's range,
     to a date/time refuses Invalid.
   - A7: zone rules come from bundled chrono-tz. Corpus cases avoid
     host-dependent instants; `localtime` refuses.

   Evidence: PASS. Fork `7221120`:
   - The entry points map a constructor's `InvalidArgumentError` to
     `CastError` (`invalid_result`). This covers list, map, FSL, struct,
     dictionary and run-end-encoded results at one site. `cpp_equal` was
     unchanged, because the map case already refuses through the constructor.
   - `localized_timestamp` refuses a local day outside i32, and an instant
     `utc_offset` (now `Option`) cannot place.

   Corpus marks: `excepted(...)` with `NON_NULLABLE_NULLS`,
   `UNDEFINED_DECIMAL64_SHIFT` (with approved `result`),
   `UNREPRESENTABLE_LOCAL_TIME` and `BUNDLED_ZONES`. The comparator still
   fails any other difference.

   RED: `ApprovedExceptions` had 13 of 33 executions disagree (10 already
   approved), and `NestedTypes` had 2 of 25. GREEN: 0 of 58 disagree.

8. **Integrate.** Push the fork with an ordinary push. Repin Arrow, the
   lockfile and workspace-hack together. Run the R9 verification commands:
   the cast reference, fork `cargo test -p arrow-cast --all-features`, the
   wyrd-client selector, the three journeys after `py:setup`, `ts:build` and
   `ts:build:testing`, fmt/lints, `check:deps` and `check:workspace-hack`.
   The cast reference must pass with only approved exceptions. Record the
   commits.

   Evidence: PASS.
   - Fork `95cf6fc..2cbf7f0`, pushed with an ordinary push to
     `bohmian/wyrd-production`.
   - Wyrd `ff1378388` repins `Cargo.toml`, `Cargo.lock` and workspace-hack.

   Results:
   - Full cast reference: 0 of 54,991 executions disagree, and 127 differ only
     by approved exceptions.
   - Fork `cargo test -p arrow-cast --all-features`: 429 + 15 passed. Fork fmt
     and clippy `-D warnings` are clean.
   - The wyrd-client selector passes.
   - After `py:setup`, `ts:build` and `ts:build:testing`, the Python, Rust and
     TS journeys `a_trial_publishes_outputs_and_links_cards` each passed 1.
   - `check:workspace-hack`, `check:deps`, `fmt`, `lints`, `py:lints` and
     `git diff --check` are green.

   Platform: Linux x86_64 only. Commands are R9's, plus the per-registry
   runner `R10_REGISTRIES=<name> CAST_REFERENCE_REPORT=<file>` over the same
   comparator.

   Revision 15 also approves zoned timestamps whose year C++ wraps back into
   range and prints as wrapped text: 2^50, 2^62 and -2^62 s in +05:30 to
   string. Rust refuses them, marked `WRAPPED_ZONED_YEARS` in fork `ba5f9c2`.

   After `ba5f9c2`, the full cast reference has 0 of 55,007 executions
   disagreeing, with 137 approved. The comparator crate passes fmt and clippy
   `-D warnings`.

   Wyrd stays pinned at `2cbf7f0`. `ba5f9c2` changes only the fork's comparator
   crate, which Wyrd does not build.

   TDD: PASS for scenarios 1–4, 6 and 7; scenario 5 is an exception with no production change. Each corpus case or unit test ran RED
   before its fix.

## Limits to keep in the completion claim

The comparator checks logical values. It does not catch these physical-layout
differences:
- the child values under a null wrong-length list;
- the full FixedSizeList child kept at offset 0;
- the source item name of a dictionary of lists.

Fix them only where scenario 5 already changes that owner; otherwise record
them as unproven layout differences.
