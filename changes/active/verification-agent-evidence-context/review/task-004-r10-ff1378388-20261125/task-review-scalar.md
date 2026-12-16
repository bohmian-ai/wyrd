# Scalar and temporal specialist review

Result: **PASS within the assigned boundary; no proposed blocking findings.**
This is specialist evidence for the caller’s independent validation, not the
whole-task verdict. No production edits or Cargo executions were performed.

## Immutable subject and authority

- Wyrd candidate `ff137838838bdc2a80622c41654a5f32ae859d48`;
  R10 base `d4c763475`, cumulative R9 base `520357872`.
- Arrow candidate `ba5f9c27d4dccaf7e8fbcf88f023d06077ce3d9a`;
  R10 base `95cf6fc8b5008433fc973e120b235d70b3466fa3`,
  R9 base `53ec40ef76b8f674732363ae0c6455c36d2cf3ce`.
- Wyrd production Arrow pin `2cbf7f09cd9702dc5261420d5aa67e202d4031f5`.
  Direct diff from that pin to the Arrow candidate changes only
  `arrow-pyarrow-testing/tests/cast_reference.rs` and its corpus, not kernels.
- Approved working spec revision 15, REQ-006/009. `git hash-object spec.md`
  equals the supplied `fb62d3ee64fe40572bd29cb33fcd73fc5cd09389`.
  The working authority is intentional; it is not mistaken for the older
  committed spec. Both candidate HEADs remained unchanged; Arrow was clean.
- Local C++ reference: Arrow 24, `31b4b6c0a0a7e7c117312d285541a21446675ec6`.

Read the original TASK-004, R9 and R10 task/evidence records, the preceding
R9 full-cast audit, root AGENTS, spec-driven-development workflow,
maintainer-style, agent_docs index/Rust/errors, TESTING and architecture map.
The relevant architecture boundary is bifrost-design’s “Declared types and
the registered schema”: fork-wide casting does not enlarge Bifrost’s supported
storage types. No nested AGENTS was found in the Arrow checkout. CodeGraph
was consulted before tracing Wyrd source; Arrow has no index.

Scope is closure and affected paths in `cast/{decimal,string,temporal,mod}.rs`,
including R9 arithmetic/parser changes and the Wyrd SAFE consumer. Nested
containers, extension dispatch, binary capacity, cross-language packaging and
complete journey validation remain with the other assigned reviewers.
No operation-wide audit was restarted.

## Source assessment and closure

| Existing obligation/scenario | Source and executable evidence | Assessment |
| --- | --- | --- |
| R10 A1/A2: decimal text must not panic; preserve conversion/refusal | `decimal.rs:1005–1058,1149–1175`; DecimalParsing corpus; extreme-scales unit test; Wyrd added assertions at table.rs:695 onward | PASS |
| R10 A3: C++ Decimal32/64 widened integer bounds | `decimal.rs:1236–1253`; DecimalToWideInteger corpus SAFE/overflow/null controls | PASS |
| R10 A8: zoned local-year formatting; naive behavior retained | `string.rs:811–890,911–913`; ZonedFormatting corpus, all three string targets | PASS |
| R9 FIND-23/25/26/27/28: NaN grammar, decimal-to-real arithmetic, precision minimum, offset grammar, decimal scale sentinel | Changed R9 symbols in decimal/string/temporal; existing permanent FloatParsing, DecimalToReal, DecimalPrecision, ZoneOffsets and DecimalFormatting registries retained in candidate comparator | PASS, carried-forward closure with affected source inspected |
| R10 empty zone and approved temporal/numeric exceptions | `temporal.rs:187–246,258–329`, `string.rs:817–841`; empty-zone unit assertions, ApprovedExceptions corpus and strict comparator | PASS |
| Legacy API and shared SAFE integration | `mod.rs:1317–1346` conversion guard; numeric/string conversion-only arms; Wyrd `cast_batch` table.rs:225–242 and R9/R10 diff | PASS |

### Decimal safety and bounds

The old remainder/division-by-zero path used a wrapped power of ten as a
divisor. `truncating_rescale` now returns zero for a downscale beyond the
working width, and `checked_rescale` admits only zero there before reaching
remainder/division. For ordinary divisors the maximum powers 9/18/38/76 fit
and are nonzero. Positive truncating rescale uses wrapping multiplication,
not division. The new checks therefore address the common crash owner for
text parsing and decimal-to-decimal rescaling, including null-bearing input.

The exponent fix computes parsed scale with explicit `wrapping_sub`, refuses
negative scales beyond the decimal width before negating them, and computes
the subsequent delta in i64 before clamping to i32. In particular,
`1e-2147483648` produces the negative wrapped scale and is refused before
unary negation; `1.5e-2147483647` follows the same protection. There is no
remaining debug-only subtraction or `-i32::MIN` on those paths.

**Release proof sufficiency:** release execution was not recorded. This does
not leave a blocking evidence gap: the relevant arithmetic is explicitly
wrapping/widened, independently of debug overflow checks, and the debug
functional corpus covers the actual inputs. The historical no-release-run
statement must remain accurate. No retrospective RED or new production
change is requested to strengthen that history.

The A3 `bounds_wrap` predicate matches C++ `DecimalToIntegerMixin::ToInteger`
(scalar_cast_numeric.cc:341–352) plus the narrowing constructor
(basic_decimal.h:185–192): a wider signed target narrows its min/max to 0/-1;
an unsigned target of equal or greater width does likewise. This correctly
refuses all non-null Decimal32→UInt32/Int64/UInt64 and Decimal64→UInt64 under
SAFE. It does not apply to Decimal64→Int64/UInt32 or Decimal128/256. The
refusal runs in `try_unary`, so all-null arrays succeed. `allow_int_overflow`
retains low-bit conversion and does not bypass decimal-truncation policy.

R9 decimal-to-real uses target-width arithmetic, the reciprocal power,
whole/fraction split, signed handling and Decimal256 limb accumulation of
C++ decimal.cc’s DecimalRealConversion owners. The signed-minimum precision
change remains specific to i32/i64; the larger-width wrapping behavior was
not silently changed. Decimal sentinel formatting uses unsigned scale
magnitude, including -128, without a signed-abs panic.

### Temporal, string and allocation behavior

Zoned formatting obtains the offset at the UTC instant and checks the local
value against the C++ date bounds [-12687428,11248738) days. Thus the local
boundary, including a UTC instant just outside it, controls formatting.
Naive formatting retains the out-of-range sentinel; nanosecond values stay
within the representable formatting range. Null slots skip formatting.
Errors are `CastError`/Invalid, rather than a success string containing an
out-of-range marker. C++ sources checked: formatting.h:390–409 and
scalar_cast_string.cc:195–220.

The rewritten formatter has one reusable String and appends its borrowed
contents into the selected builder; no per-row buffer clone or Vec<String>
was introduced. Builders own their output bytes. Existing float `format!`
temporaries remain; this is not a claim of allocation-free formatting.

`cpp_offset` reproduces temporal_internal.cc:22–59, including its six-byte
HH:MM attempt and HHMM fallback, with component limits. Empty zone strings
are filtered to None at the conversion-only zone owner. Numeric timestamp
casts do not acquire a zone lookup. R9 NaN payload parsing requires ASCII
alphanumeric/underscore content and complete closing-delimiter consumption;
UTF-8 slicing uses checked boundaries. The changed helper call paths are
behind conversion policy; legacy `cast`/public `CastOptions` were not altered.

## Exact approved exceptions

The production and test decisions stay within revision 15 REQ-006:

- Tiny float→Decimal64 undefined-shift cases retain the correctly rounded
  result. The corpus supplies an exact approved output; a different successful
  output or an arbitrary refusal cannot pass the exception predicate.
- Local days outside i32 and zoned instants outside chrono’s calendar range
  refuse Invalid. In-range offset lookup still uses bundled chrono-tz;
  `localtime` refuses. This does not authorize arbitrary parser differences.
- Far zoned timestamps for which C++ prints a wrapped year refuse Invalid,
  exactly the newly approved wrapped-year exception. Ordinary zoned boundary
  failures agree with C++ and are not counted as exceptions.
- Invalid UTF-8, non-nullable child nulls and FixedSizeList unselected values
  are explicit exceptions, not numeric/temporal regressions. Their container
  implementation is outside this specialist boundary.

`excepted` (cast_reference.rs:176–186) requires either the exact approved
ArrayData or, without an approved output, C++ success and Rust Invalid.
It does not generally excuse mismatches. ApprovedExceptions marks the
specific inputs and outcomes rather than changing the normal comparator.

## Evidence and historical TDD

Inspected actual files under
`/tmp/claude-1000/-home-thorrester-Documents-GitHub-wyrd-worktrees-verdict-response-mapping/ccaca3a8-a015-4514-96e9-3649e658ff74/scratchpad/r10/`:
`red-DecimalParsing.log` has the actual remainder-by-zero panic;
`red-DecimalToWideInteger.log` and `red-ZonedFormatting.log` show the expected
conversion/refusal mismatches, not compilation failures;
`red-ApprovedExceptions.log` shows the old extreme temporal values.
`g2-DecimalParsing.txt`, `g-DecimalToWideInteger.txt`, `g-ZonedFormatting.txt`
and `full15.txt` contain the concrete resulting comparisons.
`full15.log` records the passing comparator. The report has 55,007 execution
rows and 137 approved-exception rows. The caller also independently reports
429+15 fork tests and the candidate comparator passing. No test result in
this report is represented as a Cargo execution by this specialist.

R10 corpus commit `7ea3343` precedes production fixes `c636c3d`, `9d7ddf4`,
`779a367` and subsequent temporal fixes. Together with the actual RED logs,
this supports the scoped R10 TDD claim. The first decimal corpus crash masks
later exponent cases in that individual run; it is not separate historical
RED proof for every later cell. R9’s acknowledged identity-equivalence
production-before-rerun violation remains **VIOLATED** historically; its
behavioral closure does not erase it. No new TDD violation was established
for the scalar/temporal changes reviewed here.

## Repro requests and limits

No additional executable repro is required for a proposed defect: none was
found. No exhaustive audit, benchmark, release build, broad journey rerun or
production correction is requested. If the orchestrator elects to record an
additional release smoke, the exact existing selector is below; this is
optional corroboration, not an acceptance blocker, and must run sequentially
under the orchestrator’s Cargo ownership:

```sh
mise exec -- cargo +1.98.1 nextest run --manifest-path /home/thorrester/Documents/GitHub/arrow-rs-cast-policy/Cargo.toml --locked --release -p arrow-cast --all-features --lib -E 'test(=cast::tests::test_conversion_cast_decimal_extreme_scales)'
```

Platform evidence remains Linux x86_64. Full task acceptance, independent
finding validation, SDK journeys and the physical-layout limitations recorded
in R9/R10 remain caller-owned. This report adds no new requirements.
