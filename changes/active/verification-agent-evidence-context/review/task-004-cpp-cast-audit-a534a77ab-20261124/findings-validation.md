# Independent full-operation findings validation

## Review Findings

### Critical

None established.

### Important

**Retain FIND-TASK-004-14 and thirteen new findings, FIND-TASK-004-16 through FIND-TASK-004-28.** All fourteen causes have independently checked source paths and candidate-bound differential reproductions. These are violations of the already approved general fork cast contract, not requests for additional Wyrd storage types. No production proposal is rejected. Revisions to proof scope and correction boundaries are recorded below. The orchestrator owns the integrated verdict and consolidated remediation task.

Every retained finding below is **INCORRECT**, governed by approved spec revision 13 **REQ-006**, especially spec.md:231–244, and finalized design/schema-cast-root-cause.md's complete-operation, recursive-context and physical-evaluation requirements. The only approved difference is invalid nonnull UTF-8 refusal; none of these inputs invokes that exception. All concrete examples use SAFE unless stated otherwise. Locations refer to the immutable original candidate, not the newer live fork.

### FIND-TASK-004-14 — extension identity and empty registration: CONFIRMED

**Location:** fork `arrow-cast/src/cast/mod.rs:949–983,1133–1141`; `cast/list.rs:279–291`. C++ `scalar_cast_extension.cc:29–63`, `scalar_cast_nested.cc:108–129`.

**Input / expected / actual:** List<tinyint over Int8> `[[0,1,3]]` to List<smallint over Int16> must refuse TypeError; Rust succeeds and relabels the widened child. Empty Struct<x:Int8> to smallint must succeed with an empty extension result; Rust refuses NotImplemented. The field wrapper checks only outer extension identity before lowering to DataType; recursive list conversion drops the child field identity. Storage registration also runs before the extension operation's empty-input behavior. Same-extension, extension-to-storage, empty nested, nonempty Struct and ordinary empty Struct→Int16 controls agree.

**Evidence / materiality / correction:** pinned recursive core cases 0 and 4 reproduce both failures. This retains the existing ID and diagnosis; the misleading earlier agreement came from concurrent corrected source. Correct the existing field-aware recursive context and extension registration/evaluation ordering, retaining ordinary unsupported-empty refusals. Do not add an SDK cast or output metadata walker. General fork extension semantics are an explicit obligation; Bifrost extension storage is not introduced.

### FIND-TASK-004-16 — list selection and conversion order: CONFIRMED

**Location:** fork `cast/list.rs:133–217,279–343`; C++ `scalar_cast_nested.cc:72–130,253–292`.

**Input / expected / actual:** build List offsets `[0,1,2]`, children `["bad","2"]`, slice parent `(1,1)`, target List<Int32>. C++ selects before conversion and returns `[[2]]`; Rust converts all backing children and refuses Invalid. Conversely List offsets `[0,1]`, children `["2","bad"]` to FixedSizeList<Int32,1> must refuse Invalid because C++ converts the full child first; Rust selects the first child and succeeds `[[2]]`. LargeList shows both discrepancies.

**Evidence / materiality / correction:** pinned recursive core cases 7–10 reproduce all four differences on valid physical containers. Fix conversion-mode selection and order in the existing list owners, preserving each reference path's distinct rules and applicable shared map selection. Do not impose a uniform logical-values-only policy. Keep the reference's literal slicing semantics and legacy entry behavior. These change acceptance/refusal, not just allocation or physical equality.

### FIND-TASK-004-17 — dictionary encoding uses the wrong operation order: REVISED, retained

**Location:** fork `cast/mod.rs:1248–1259`; `cast/dictionary.rs:380–524,567–590`; C++ `scalar_cast_dictionary.cc:51–87,102–109`.

**Input / expected / actual:** strings `["0"*i+"1" for i in range(129)]` to Dictionary<Int8,Int32> must refuse Invalid when encoded source index 128 cannot fit Int8; Rust parses first, collapses every value to 1 and succeeds. `["true",null,"false"]` to Dictionary<Int8,Boolean> must succeed; Rust refuses unsupported packing. `["2024-01-01"]` to Dictionary<Int8,Date32> must succeed; Rust incorrectly parses the source as Int32 and refuses.

**Evidence / materiality / correction:** pinned core case 13 and dictionary cases 0–1 reproduce the three acceptance differences. Core case 12 (`["1","01"]`) does **not** mismatch under the current logical array comparator; its different dictionary encoding is supporting source evidence, not a separately proved defect. One cause covers all cases: source rows enter target-specific legacy packers instead of source encoding followed by index conversion and dictionary-value conversion. Correct that workflow in the existing dictionary owner, reusing its dictionary conversion path with full context. Preserve index-before-value error order, whole-value evaluation for dictionary targets and selected-value evaluation for primitive targets; dictionary controls 2–3 agree. No separate Boolean/date workaround findings are retained.

### FIND-TASK-004-18 — map sorted metadata changes are refused: CONFIRMED

**Location:** fork `cast/mod.rs:1375–1377`, `cast/map.rs:21–53`; C++ `scalar_cast_nested.cc:414–466,505–510`.

**Input / expected / actual:** unsorted Map<Utf8,Int32> `[[('a',1)]]` to the same map with keys_sorted=true must succeed with target type and the same entry. Rust registers Map→Map but requires equal flags in its only dispatch arm, then refuses Invalid.

**Evidence / materiality / correction:** pinned core case 11 reproduces the refusal. The entry is already sorted; this does not ask the cast to sort data. Honor reference target metadata in conversion-mode dispatch and the existing map constructor, preserving legacy behavior. This is a distinct dispatch guard, not a consequence of list selection or extension context.

### FIND-TASK-004-19 — zero-width fixed lists lose rows: CONFIRMED

**Location:** fork `cast/mod.rs:1264–1283`; `arrow-array/src/array/fixed_size_list_array.rs:187–202`; C++ `scalar_cast_nested.cc:298–325`.

**Input / expected / actual:** nonempty FixedSizeList<Int32,0> `[[],[]]`, with no validity bitmap, to FixedSizeList<Int64,0> must retain length 2. Rust converts its empty child and calls the constructor that infers length 0 when width=0 and nulls=None, returning no rows.

**Evidence / materiality / correction:** pinned extra case 2 compares the actual lengths and reproduces silent row loss. Use the existing explicit-length construction at the fixed-list conversion owner; retain parent length, nulls and ordinary nonzero-size behavior. This parent is nonempty and has no extension, so FIND-14 does not cover it.

### FIND-TASK-004-20 — list child nullability blocks a reference result: REVISED, retained

**Location:** fork `cast/list.rs:279–292`; `arrow-array/src/array/list_array.rs:235–240`; C++ `scalar_cast_nested.cc:108–131`.

**Input / expected / actual:** List<nullable Int32> `[[null]]` to List<nonnullable Int64> succeeds in C++ with the requested child descriptor and `[[null]]`; its result also passes PyArrow ValidateFull. Rust converts the child then refuses InvalidArgumentError at the nonnullable-field constructor. LargeList behaves identically.

**Evidence / materiality / correction:** pinned extra cases 0–1 reproduce both refusals. This valid source and explicit general Arrow result contract make the representation gap material even without Wyrd support for the target. The correction belongs to the fork's conversion/result representation boundary. **Preserve sound Rust array invariants:** do not bypass constructor checks with unchecked construction, globally weaken nullability validation, widen Wyrd registration, or invent another exception. Representation mechanics remain implementation-owned; if a compatible result needs a representation change, implement and prove that boundary coherently. C++ Struct's explicit nullable→nonnullable rejection is a different rule and must remain. The finding does not prescribe that a local constructor bypass can soundly solve it.

### FIND-TASK-004-21 — listview evaluation differs from the pinned operation: CONFIRMED

**Location:** fork `cast/list.rs:346–403`; C++ `scalar_cast_nested.cc:72–130,489–501`.

**Input / expected / actual:** ListView offsets backing `[0,2,3]`, sizes `[1,1,1]`, children Int32 `[10,20,30,40]`, sliced parent `(0,2)`, to List<Int64>. C++ uses adjacent offsets and returns `[[10,20],[30]]`; Rust gathers by sizes and returns `[[10],[30]]`. LargeListView→LargeList also differs.

**Evidence / materiality / correction:** pinned extra cases 3–4 reproduce different values. The backing third offset makes the reference read in bounds; no behavior is inferred for unpadded reference layouts. The approved contract explicitly preserves reference evaluation quirks. Correct the existing registered conversion-mode listview-source kernels while retaining legacy behavior. This is a different input representation and algorithm from ordinary sliced-list conversion order.

### FIND-TASK-004-22 — listview field-name identity misses the identity path: CONFIRMED

**Location:** fork `cast/mod.rs:1115–1141`; `arrow-schema/src/datatype.rs:94–95`, `field.rs:107–113`; C++ `compute/cast.cc:101–119`, `compare.cc:791–804`.

**Input / expected / actual:** ListView<source_name:Int32> `[[7]]` to ListView<target_name:Int32> must succeed as a renamed view. C++ type equality ignores child names for this comparison and takes the pre-registration identity path. Rust equality includes the name and then refuses NotImplemented because no nonidentity ListView-target kernel is registered. LargeListView also fails.

**Evidence / materiality / correction:** both pinned identity cases reproduce the refusal. Apply reference type-equivalence/identity behavior at the existing conversion dispatcher while retaining requested field descriptors and genuinely unsupported conversions. No numeric conversion, extension identity, or empty-input behavior is involved.

### FIND-TASK-004-23 — NaN payload strings are refused: CONFIRMED

**Location:** fork `cast/mod.rs:1152–1156`; `cast/string.rs:492–515,569–592,646–648`; C++ `util/value_parsing.cc:33–68`, `vendored/fast_float/parse_number.h:25–57`.

**Input / expected / actual:** Utf8 `["nan(payload)",null]` to Float64 must return `[NaN,null]`; Rust FromStr rejects the payload grammar and returns Invalid. `-nan(foo)`, `+nan()`, `NAN(123)` also differ. Invalid `nan(a-b)` remains refused and plain NaN remains supported.

**Evidence / materiality / correction:** operation parsing report has 576 executions and 192 mismatches across six byte/string representations, Float32/64, SAFE/UNSAFE and applicable variants. All mismatches are valid payload forms; controls agree. Correct reference-mode `parse_cpp_float` to match complete-consumption fast_float grammar, retaining legacy parser behavior. This reaches existing Wyrd string→Float64 explicit conversion without adding a storage type.

### FIND-TASK-004-24 — byte endpoint capacity/refusal semantics differ: REVISED, retained

**Location:** fork `cast/mod.rs:1914–1918,3446–3471`; `arrow-array/src/array/byte_view_array.rs:1037–1069`; C++ `scalar_cast_string.cc:270–295,414–430`.

**Input / expected / actual:** valid one-null LargeBinary with i64 offsets `[2147483648,2147483648]` and a data buffer of that logical length. To Binary, C++ refuses **Invalid**, while Rust returns **ComputeError**, unmapped by the comparison's error contract. To BinaryView, C++ refuses **CapacityError**, while Rust succeeds `[null]` because its view constructor permits the buffer endpoint up to u32::MAX and appends the null.

**Evidence / materiality / correction:** both pinned capacity cases reproduce these results; the sparse mapped source passes full validation. No populated 2 GiB value or payload scan is involved. Apply the reference absolute-endpoint policy in opt-in byte conversion, including null slots, and preserve distinct refusal semantics in existing suitable error representation and comparator mapping. **Do not require a new or breaking public ArrowError variant**, or equate all refusals with Invalid. Representation and mapping mechanics remain implementation-owned. The BinaryView acceptance mismatch independently establishes a production defect; this is not only missing test error mapping.

### FIND-TASK-004-25 — decimal-to-float retains different arithmetic: CONFIRMED

**Location:** fork `cast/mod.rs:88–94,2905–2910`; C++ `scalar_cast_numeric.cc:745–764`, `util/decimal.cc:303–321,370–389,460–492,1386–1424`.

**Input / expected / actual:** Decimal128(18,1) `[9007199254740993.1]` to Float64 produces `9007199254740992.0` in C++; Rust converts the unscaled integer to f64 and divides by ten, producing `9007199254740994.0`. Scale-1 `0.3` across all four widths also differs: C++ `0.30000000000000004`, Rust `0.3`.

**Evidence / materiality / correction:** pinned decimal-real report: 51 cases, 27 value mismatches, with signs/nulls and independent float/decimal flags. Reference target-native reciprocal arithmetic and whole/fraction splitting are absent from the legacy helper. Correct the opt-in decimal→real owner, preserving legacy arithmetic and exact comparisons. Float32 controls in this diagnostic agree; the source audit of its target-width arithmetic belongs to the same owner, not a claim that every Float32 input fails. Decimal→Float64 reaches the existing Wyrd output type and can silently change published values.

### FIND-TASK-004-26 — Decimal32 minimum bypasses SAFE precision: CONFIRMED

**Location:** fork `cast/decimal.rs:893,957–978,1015–1025`; C++ `scalar_cast_numeric.cc:488–491,573–592`, `util/basic_decimal.cc:264–271`.

**Input / expected / actual:** Decimal64(10,0) `[2147483648,null]` to Decimal32(9,0) must refuse Invalid. Rust correctly follows C++ narrowing to the working i32 width, but wrapping negation of i32::MIN remains negative and passes the positive precision bound; result is `[-2147483648,null]` outside precision 9. Negative input and Decimal128/256 source widths reproduce it too.

**Evidence / materiality / correction:** pinned precision report: 30 cases, six mismatches, all the positive/negative minimum-bit-pattern SAFE cases. Adjacent, truncate-enabled and wrap-to-zero controls agree. Reproduce the reference minimum handling in its existing working-width precision owner. Preserve narrowing order and option bypass; do not reject every signed minimum across all widths, since C++ Decimal128/256 use different FitsInPrecision implementations. General fork SAFE precision is explicit authority; Wyrd Decimal32 storage is not requested.

### FIND-TASK-004-27 — localization accepts malformed timezone offsets: CONFIRMED

**Location:** fork `cast/temporal.rs:187,235–241`, `arrow-array/src/timezone.rs:25–46`; C++ `compute/kernels/temporal_internal.cc:22–46`, `util/value_parsing.h:480–522`.

**Input / expected / actual:** timestamp(s, tz=`+01`) `[0,null,1]` to Time32(s) must refuse Invalid; Rust accepts hour-only metadata and returns `[3600,null,3601]`. `+0060` and `+00:60` are likewise refused by C++ but accepted by Rust. Actual localization/formatting targets invoke this parser.

**Evidence / materiality / correction:** pinned temporal report: 25 cases, 15 mismatches across three malformed offsets and five targets; ten valid `+0100`/`+01:00` controls agree. Enforce reference offset grammar and component bounds at the opt-in zone owner before reusing Tz. Preserve IANA zones, legacy timezone parsing, and conversions that do not need zone lookup. This is distinct from closed FIND-13's erroneous lookup for an integer target; no auth/security claim is made.

### FIND-TASK-004-28 — decimal string formatting omits the scale sentinel: CONFIRMED

**Location:** fork `cast/string.rs:680–687,722–725`; C++ `util/formatting.h:90–128`, `util/decimal.cc:739–765,1219–1225`.

**Input / expected / actual:** valid Decimal32(1,-10) `[0,null]` to Utf8 must return `["<scale out of range, cannot format Decimal32 value>",null]`; Rust returns `["0E+10",null]`. Corresponding Decimal64/128/256 scales -19/-39/-77 have width-specific sentinels and the same missing guard. Rust's decimal type validator (`arrow-array/src/types.rs:1442–1472`) permits these negative scales; all four PyArrow source arrays pass full validation.

**Evidence / materiality / correction:** the focused scalar-formatting follow-up is specialist-origin and independently checked here, not a validator-origin finding. Root's pinned formatting report has 24 executions and 12 mismatches. Add reference per-width scale handling in the existing opt-in decimal string formatter, preserving nulls, in-range formatting and legacy defaults. This silently changes output text in the general fork contract and is separate from decimal→real arithmetic.

### Suggestions

None retained. Missing input shapes are not independently classified as production defects without the concrete source/runtime violations above.

## Open Questions

None affecting scope or the retained diagnoses. Sound list-child representation and nonbreaking capacity-error representation are implementation decisions within settled behavior, not requests for new spec approval. No additional source-family discovery or runtime sweep is needed for this audit.

## Verification Notes

### Subject, authority, boundaries and prior closure

- Wyrd candidate `a534a77abac73fe75a49a718c2229d86a0d07971`; latest base `e6c0d31e7`.
- Fork candidate `a5c1d8aba0c74e5a316ed62646443afb374f5eb9`; latest base `081c0f8`; cumulative port base `ede787d7bf407ab4083e656e2859e3154c9bcf1c`.
- Fork source of record: clean detached `/tmp/wyrd-cpp-cast-audit-a5c1d8a`, independently checked. Earlier source reads used exact `git show a5c1d8a:<path>` once live edits appeared. Fork paths above are relative to this snapshot; C++ kernel shorthand is under `cpp/src/arrow/compute/kernels/`.
- C++ reference `/home/thorrester/Documents/GitHub/arrow-cpp-ref`, `31b4b6c0a0a7e7c117312d285541a21446675ec6`, Arrow/PyArrow 24.0.0.
- Approved working spec revision 13 blob `f24867b62bab17da9432c74e2ea6dd2d3b42b389`; finalized design blob `c8ec74c7c295d06a037968738f3fc3d5fda8cf31`. Both independently verified. These supplied working authorities are distinct from immutable committed implementation.

Read the invoked task-review skill, ponytail/review guidance, root instructions, applicable workflow/testing/maintainer/Rust/error guides, architecture Experiment and Bifrost table owners, original requirement and R7 remediation/validation. CodeGraph preceded Wyrd code navigation. Fork/C++ have no index or applicable nested owner instructions in the reviewed cast trees. Selected independent reports are [recursive](task-review-recursive.md), [scalar](task-review-scalar.md), and [operation](task-review-operation.md); all arrived and were checked. The formatting follow-up closes a specific assigned-family seam; it is not a new broad discovery pass. No finding originated in this validator.

The latest Wyrd diff repins the fork family and adds shared/Python assertions; shared production conversion remains `crates/shared/wyrd-client/src/experiments/table.rs:225–242`, with one SAFE call and stable invalid-input mapping. Existing log_table blocking preparation, delivery and close owners remain unchanged. General fork behavior is explicitly in scope even when Wyrd cannot store its source/target type; no Bifrost type, SDK argument or unrelated compute operation is added. Scalar-only reference helpers outside compute Cast are not silently promoted into the product contract.

Prior FIND-12 numeric saturation, FIND-13 irrelevant timezone parsing, and FIND-15 approved UTF8 disposition remain closed. Their R7 source/evidence is carried forward; the new scalar findings concern different arithmetic/precision/localization owners. Original TASK-004 delivery, lifecycle, authorization and SDK closures remain outside this explicitly requested full-cast audit, with unchanged candidate R7 evidence available. This is maintainer-authorized broad discovery after the incomplete complete-port claim, not an automatic remediation reopening loop.

### Consolidated coverage matrix

Rows describe bounded source comparison, not exhaustive value-space certification. Family detail and source ranges remain in the three selected reports; this matrix reconciles ownership and limits without creating new requirements.

| Assigned source family / owner | Comparison result | Evidence and remaining limits |
|---|---|---|
| Operation/API, registration, identity, empty/null evaluation — operation + recursive | C++ seven registered groups compared with opt-in dispatcher. FIND-14 extension ordering; FIND-22 reference identity. Ordinary primitive identity/registration reviewed. | Baseline all-null sweep proves registration shapes only; targeted positive/negative controls exercise defects. No native chunked-container API claim. |
| Boolean and generic integer parsing — operation | No additional concrete defect. Nonzero conversion and exact Boolean tokens inspected; integer decimal/hex grammar compared. | Baseline and source; no unbounded parsing fuzzing. |
| Float string/binary parsing — operation | FIND-23. | Six representations, Float32/64 and SAFE/UNSAFE tested; no Float16 payload runtime claim beyond shared parser source. |
| Binary/string/view/fixed binary and UTF8 — operation | FIND-24 capacity; ordinary widths, null validity, reinterpretation and sole UTF8 exception inspected. | Sparse endpoint diagnostic preserves physical offsets. Very large fixed-binary shapes not exhaustively executed; no extra defect inferred. |
| Primitive numeric and half casts — scalar | No new defect; range, precision, special values, signedness and option gates compared. FIND-12 remains closed. | Existing corpus/legacy evidence plus source; no exhaustive floating bit-pattern or undefined unsafe out-of-range portability claim. |
| Integer↔decimal, real→decimal, decimal parsing/rescaling — scalar | FIND-26 in SAFE working-width precision; no additional concrete defect in other inspected paths. | Precision controls exercise reference narrowing and bypass. Other rounding/scaling algorithms source-compared, not universally runtime qualified. |
| Decimal→real — scalar | FIND-25. | Exact 51-case comparisons, signs/nulls/independent flags; no tolerance used. |
| Numeric/decimal→string — focused scalar follow-up | Integer/float formatting source-covered; FIND-28 decimal sentinel. | Four-width sentinel and in-range controls, three string outputs. No exhaustive shortest-float formatting sweep. |
| Temporal unit conversion/parsing — scalar | Factors, overflow/truncation options, calendar/time grammar and negative values compared; no further concrete defect. | Source and baseline; rejected minimum-nanosecond suspicion is not retained because reference also checks the same intermediate. |
| Temporal localization/formatting — scalar | FIND-27; FIND-13 remains closed for nonlocalizing integer targets. | Three malformed/two valid offsets across five targets; no exhaustive IANA/history/platform database comparison. |
| List/LargeList, variable↔fixed, fixed↔fixed — recursive | FIND-16 selection, FIND-19 length, FIND-20 result nullability; FIND-14 recursive fields. | Physical-prefix/tail probes; cross-width and map selection variants source-traced, not separately executed for every shape. Preserve exact reference ordering. |
| ListView/LargeListView — recursive | FIND-21 evaluation, FIND-22 identity. | Padded offsets keep reference reads in bounds. No claim about insufficient backing/reference out-of-bounds layouts. |
| Map and Struct — recursive | FIND-18 map flag; list-selection and field-context seams apply where shared. Struct field matching, missing fields, null refusal and slicing compared. | No additional Struct defect; not every unusual nested logical-null representation was exercised. |
| Dictionary — recursive | FIND-17 plain-source workflow. Existing dictionary→primitive selection and dictionary→dictionary whole-value evaluation controls agree. | Physical dictionary equality is not fully observed by current comparator; acceptance/refusal defects stand independently. |
| Extension; union/run-end — recursive | FIND-14 retained. Union/run-end nonidentity operations have no reference registered cast family and are refused before legacy helpers; identities source-reviewed. | No new Wyrd type or unsupported-family implementation mandate. |
| Legacy entry and Wyrd consumer — all | Existing CastOptions/public defaults and one opt-in shared SAFE consumer retained. No new source-backed security/concurrency/performance finding. | R7 legacy suite, three-SDK journeys and gates carried forward. This audit ran no new Cargo/SDK gates or benchmarks; no non-Linux execution claimed. |

### Evidence strength and dispositions

Root's [execution-evidence.md](execution-evidence.md) records exact commands, source identity, all ten selected diagnostics, setup failures and fresh pinned baseline. The snapshot baseline passes with 51,095 executions: **50,999 agreements plus 96 approved differences**, zero mismatches. Targeted runs total **733 executions, 271 mismatches**, including two known FIND-14 failures; counts are executions, not finding counts. All targeted groups exit 101 because comparison assertions fail, after successful setup. This validator read the actual reports and independently checked the corresponding owners/callers. Candidate outcomes above are executed results, not only predictions. Permanent identical-input regression coverage remains correction work.

| Temporary candidate report | Executions / mismatches | Retained findings |
|---|---:|---|
| `/tmp/wyrd-pinned-recursive-audit/report.txt` | 14 / 8 | 14,16,17,18 |
| `/tmp/wyrd-pinned-recursive-audit-extra/report.txt` | 5 / 5 | 19,20,21 |
| `/tmp/wyrd-pinned-recursive-dictionary/report.txt` | 4 / 2 | 17; two selection controls agree |
| `/tmp/wyrd-pinned-recursive-identity/report.txt` | 2 / 2 | 22 |
| `/tmp/wyrd-cpp-operation-audit/parse-report.txt` | 576 / 192 | 23; plain/invalid/null/empty controls agree |
| `/tmp/wyrd-cpp-operation-audit/capacity-report.txt` | 2 / 2 | 24; exact refusal distinctions retained |
| `/tmp/wyrd-scalar-audit-probes/report.txt` | 51 / 27 | 25 |
| `/tmp/wyrd-scalar-precision-probes/report.txt` | 30 / 6 | 26; adjacent/flag controls agree |
| `/tmp/wyrd-scalar-temporal-probes/report.txt` | 25 / 15 | 27; valid offsets agree |
| `/tmp/wyrd-scalar-formatting-probes/report.txt` | 24 / 12 | 28; in-range controls agree |

**Source-local reconciliation:** REC-LIST-EVAL→16; REC-DICT-ENCODE→17 (REVISED proof scope); REC-MAP-SORTED→18; REC-FSL-ZERO→19; REC-CHILD-NULLABILITY→20 (REVISED sound correction boundary); REC-LISTVIEW-EVAL→21; REC-IDENTITY-DISPATCH→22; OP-PARSE→23; OP-CAPACITY→24 (REVISED nonbreaking representation boundary); SCALAR-REAL→25; SCALAR-PRECISION→26; SCALAR-ZONE→27; SCALAR-DECIMAL-FORMAT→28. All others CONFIRMED. Known14 keeps its ID; no duplicate Boolean/date/offset/extension subfindings are created.

**Evidence gaps, separate from code defects:** inventory labels and the passing baseline omit important parameter/physical shapes. Scalar-only corpus expectations are not independently checked against translated expected arrays when there is no array variant. Direct C++ Scalar::CastTo struct/union formatting is outside compute Cast; its lack of compute conversion is not a production defect. ZeroChunks substitutes an empty array and the harness compares per-array chunk results, so it does not prove zero-chunk output shape or whole-container refusal. Logical dictionary equality can hide physical encoding differences. These are limits on translation/completion claims, not additional confirmed production findings. Closure should account honestly for the reference cases and applicable execution boundary, without requiring a new unrelated chunked/scalar compute API.

**Source movement:** the live fork acquired edits and advanced to `53ec40ef76b8f674732363ae0c6455c36d2cf3ce` during review. Initial live-checkout probes are excluded entirely as candidate evidence; their agreement cannot close FIND-14. Root created and reran against the original detached clean snapshot. Source conclusions from exact original Git objects remain valid. No other actor's changes were touched. Temporary startup banners polluted PyO3 configuration and one invocation lacked Cargo's argument separator; those are setup failures, not cast outcomes. Corrected snapshot-bound runs provide the evidence above. The newer fork implementation is not reviewed here.

This validator executed read-only PyArrow 24 reference probes through Wyrd mise for recursive controls, NaN payloads, sparse endpoint capacity, decimal arithmetic/precision, timezone grammar and all four formatting sentinels. They confirm the reference side independently; root alone ran candidate Cargo diagnostics serially. No production/source/test/authority edits, commits, pushes or benchmarks were performed by this validator; only this report is written. Existing historical TDD violations remain in prior records; audit diagnostics do not establish historical RED.

Validation is complete for the selected bounded audit. Root is choosing one consolidated correction handoff within the audit authorization, covering original FIND-14 plus FIND-16–28 and allowing reuse of ongoing R8 fixes after verification without sequential duplicate work; concurrent live commit 53ec40e appears to contain R8 work and was not reviewed here. Preserve the shared Arrow owners, legacy APIs, sound representations, Wyrd's stable errors and existing supported storage types. No additional product approval or sequential R8 prerequisite is warranted.
