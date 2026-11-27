# Full Arrow C++ cast audit after R9

Subject: fork `95cf6fc` (clean), Wyrd `d4c763475`; reference Arrow C++ /
PyArrow 24.0.0, C++ `31b4b6c0a`. Platform: Linux x86_64. The scope is the conversion path only
(`cast_options.conversion.is_some()`).

Method: four read-only source audits (numeric/decimal, string/binary,
temporal, nested/dispatch) read the C++ kernel against the Rust conversion
path and checked against PyArrow. Every reproducible candidate was then
run through the real comparator. Runner: `/tmp/wyrd-r9-audit-probes/run.sh`,
with `sitecustomize.py` overriding `corpus.cases`. Command:
`AUDIT_GROUPS=<groups> [AUDIT_ONLY=<n>] CAST_REFERENCE_REPORT=<file> mise exec -- /tmp/wyrd-r9-audit-probes/run.sh`.
Reports are `report.txt` (numeric, temporal, zoned, nested: 30 mismatches) and
`s1..s3.txt` (strings). The probes are diagnostics, not permanent corpus cases.

## Confirmed divergences

| Id | Input → target | C++ | Rust | Kind |
|---|---|---|---|---|
| A1 | `"0."+"0"*130` → Decimal128(10,2); `"0e-66"` → Decimal64; `"1e-300"` truncate | `0.00` / data-loss Invalid | **panics**: remainder/divide by zero (`decimal.rs` `pow_wrapping` multiplier wraps to 0) | crash on user text |
| A2 | `"1e-2147483648"` → any decimal | Invalid | **panics** in debug (`decimal.rs:1128` subtract overflow); release wraps and returns `0.00` | crash / silent wrong value |
| A3 | Decimal32→UInt32/UInt64/Int64, Decimal64→UInt64, SAFE | Invalid for every non-null value (C++ narrows the target max to -1, `basic_decimal.h:191`) | converts | deterministic C++ quirk |
| A4 | tiny float → Decimal64 (`0.0001`→(18,0) etc.) | garbage (`1844674407370955`) from shift ≥ 64 (`decimal.cc:339`, UB) | correct `0` | C++ undefined behaviour |
| A5 | Timestamp(s/ms) with \|local day\| ≥ 2^31 → date/time | day wraps through int32 `date::days` | i64 day | deterministic, ±5.9M years |
| A6 | zoned Timestamp beyond chrono's ±262143 years → date/time | applies offset | offset 0 (`temporal.rs:279`) | range |
| A7 | IANA zone after 2037 or after tzdata 2025b (NY 2038 DST, Edmonton 2026) | host tzdata | bundled chrono-tz | host-dependent |
| A8 | zoned Timestamp → string, local year ≥ 32768 or UTC outside ±32767 | Invalid (iostream error) / formats | `<value out of range>` or formats `32768-…` (`string.rs:798`) | range check on wrong instant |
| A9 | Extension over ListView/LargeListView/Union/REE → storage (also empty) | NotImplemented | converts | dispatch |
| A10 | FixedSizeList with bad values outside the slice or past `len*size` → FSL / List | Invalid (whole child converted) | converts | selection |
| A11 | Dictionary<string_view> → date32 | Invalid (compatibility before take) | NotImplemented (`dictionary.rs:342` order) | error category |
| A12 | Struct<a: null> → Struct<a: non-null int32> | Invalid CastError | InvalidArgumentError (`NullArray::null_count()` is 0) | error category |
| A13 | Map value nullable → non-nullable, with a null value | converts | InvalidArgumentError (`cpp_equal` ignores value nullability) | FIND-20 class |

Source-only, not run:

- **FixedSizeBinary → view types:** above the C++ capacity limit, C++ refuses with CapacityError (`scalar_cast_string.cc:494`); Rust has no check. Not run, because a probe needs a 2 GiB populated buffer.
- **Oversized FixedSizeBinary → Binary:** Rust returns ComputeError where C++ returns Invalid.
- **Empty zone `""`:** C++ treats it as no zone; Rust refuses. Only Rust-built types can carry it.

These differ only in physical layout, which the comparator's logical equality does not catch:

- C++ fills the child under a null wrong-length list with value 0 when casting to FixedSizeList; Rust fills nulls. The comparator ran this case without a mismatch.
- C++ keeps the full FixedSizeList child at offset 0.
- A dictionary of renamed list items keeps the source name in C++.

Known: an out-of-range float → int under `allow_float_truncate` is C++ UB and already documented at `mod.rs:3300`.

Equivalent families checked: integer/float/boolean/null numeric kernels,
f16 rounding, int→decimal, decimal↔decimal, float→Decimal32/128/256, all
offset widths of binary↔binary, integer/boolean/float/decimal/date/timestamp
parsing, float/decimal/temporal formatting in range, timestamp/duration/time/
date unit conversion and overflow bounds, zone lookup in range, the
registration matrix across 41 types, struct field matching, map entries,
dictionary↔dictionary and unpack, extensions.

## Classification

- **Fix (crash safety):** A1, A2. One user cell crashes the SDK process through
  Wyrd's SAFE `cast_batch`. C++ refuses these inputs or converts them cleanly.
- **Fix (deterministic port gaps):** A3, A8, A9, A10, A11, A12, plus the
  FixedSizeBinary capacity and error-category items.
- **Decision needed:** A4 (porting C++ UB), A5/A6 (C++ wrap at extreme
  ranges), A7 (host tzdata, not fixable in code), A13 with FIND-20 (Rust
  arrays cannot hold nulls under a non-nullable child).
