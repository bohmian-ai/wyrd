# Independent R9/R10 findings validation

Validation disposition: **FIX_REQUIRED**. All three selected reports have been
read and independently reconciled. Retain **FIND-TASK-004-29** for the reproduced
UTF-8/capacity refusal-order defect. Reject the separate REE evidence proposal.
This is the validator's report; the orchestrator owns the task verdict and R11.

## Immutable subject and authority

- Wyrd candidate `ff137838838bdc2a80622c41654a5f32ae859d48`, R10 base
  `d4c763475`, R9 base `520357872`.
- Arrow candidate `ba5f9c27d4dccaf7e8fbcf88f023d06077ce3d9a`, R10 base
  `95cf6fc8b5008433fc973e120b235d70b3466fa3`, R9 base
  `53ec40ef76b8f674732363ae0c6455c36d2cf3ce`.
- Production pin `2cbf7f09cd9702dc5261420d5aa67e202d4031f5`. Independent
  direct diff confirms that only the comparator and corpus differ from the
  Arrow candidate; production kernels are identical. Arrow HEAD matches the
  supplied candidate and its working tree is clean.
- Approved working spec revision 15, independently hashed as Git blob
  `fb62d3ee64fe40572bd29cb33fcd73fc5cd09389`; REQ-006/009 govern this
  remediation. The working authority is intentionally distinct from the
  committed implementation. No approval gap is inferred.
- Arrow C++/PyArrow 24 reference, C++
  `31b4b6c0a0a7e7c117312d285541a21446675ec6` in the supplied checkout.

Read the task-review skill, root instructions, applicable Python/TS owner
instructions, workflow, maintainer/Rust/errors guides, TESTING, Experiment
architecture and Bifrost registered-schema/tracking authority. CodeGraph was
consulted before Wyrd navigation. Arrow has no index. Original TASK-004,
R9's retained finding ledger/remediation and R10 audit/remediation supply
scenario and closure context; their older spec wording cannot override the
approved revision-15 exceptions.

This pass checks R9/R10 closure and affected callers, not a new whole-operation
audit. Wyrd's latest direct diff is three coherent dependency manifests and
18 shared test lines. Shared `experiments/table.rs:225–242` still owns one
SAFE conversion and stable invalid-input mapping. Python/Node IPC consumers,
blocking preparation, publication accounting and lifecycle owners remain
shared and unchanged. No SDK cast or new durable owner was added.

## Proposal dispositions and stable IDs

The behavior and scalar reports propose no findings; their scoped conclusions
are supported. The recursive report proposes REC-R10-UTF8-CAPACITY and
REC-R10-REE-PROOF. Both received independent source/authority/proof validation
below. The former is CONFIRMED as FIND-TASK-004-29; the latter is REJECTED.
No finding originated in this validator, so no additional focused reviewer
is required to validate a validator-origin proposal.

R10 audit identifiers are recorded below as `AUDIT-A1` through `AUDIT-A13`,
corresponding to the audit's A1–A13. They are source IDs, not silently renumbered
stable findings. Existing FIND-TASK-004-20 closes under the approved exception
and Invalid mapping, rather than under its superseded C++-success expectation.

## Reconciled coverage matrix

Paths for fork owners are relative to Arrow `arrow-cast/src/cast/`; registry
assertions are in `arrow-pyarrow-testing/tests/cast_reference/corpus.py`.
Execution evidence is [execution-evidence.md](execution-evidence.md).
PASS means bounded credible implementation and proof, not exhaustive input
coverage. The selected recursive report is reconciled; no selected boundary
or report remains missing.

| Existing obligation | Implementation and assertion/evidence | Status |
|---|---|---|
| REQ-006, R9 FIND-TASK-004-14; R9 §1 | `mod.rs:1003–1061` recursive field context; R8 extension cases retained; R10 entry guard precedes empty/storage lowering | PASS |
| REQ-006, R9 FIND-TASK-004-16; R9 §2 | `list.rs` CppList/select/conversion_list; ListSelection 17 executions; distinguishes sliced-list selection from whole-child variable→fixed evaluation | PASS |
| REQ-006, R9 FIND-TASK-004-17; R9 §3 | conversion byte→dictionary arm encodes source before dictionary_cast; DictionaryEncoding 38, including narrow-index overflow and Boolean/date controls | PASS |
| REQ-006, R9 FIND-TASK-004-18/19/21/22; R9 §§4/5/7/8 | conversion_list requested sorted metadata; explicit-length FSL; padded list-view offsets; cpp_equal/relabel identity before registration; NestedTypes 25 | PASS |
| REQ-006, R9 FIND-TASK-004-20; R9 §6; R10 §7 / AUDIT-A13 | `mod.rs:934` invalid_result maps constructor InvalidArgumentError only at opt-in entries; NestedTypes + ApprovedExceptions require Invalid for impossible non-nullable results; approved revision 14 | PASS |
| REQ-006, R9 FIND-TASK-004-23; R9 §9 | string.rs parse_cpp_float complete-consumption NaN payload grammar; FloatParsing 1,152; shared test + Python journey positive/negative and null assertions | PASS |
| REQ-006, R9 FIND-TASK-004-24; R9 §10 | conversion_byte_capacity absolute-endpoint and distinct error mapping; ByteCapacity 9 sparse-buffer cases | PASS |
| REQ-006, R9 FIND-TASK-004-25/26/27/28; R9 §§11–14 | decimal.rs target-native real arithmetic and width-specific precision; temporal.rs cpp_offset; string.rs decimal scale sentinel. DecimalToReal 1,017, DecimalPrecision 124, ZoneOffsets 550, DecimalFormatting 96; source reconciled with scalar specialist | PASS |
| REQ-006, AUDIT-A1/A2; R10 §1 | decimal.rs:1005–1058,1149–1175 avoids zero divisors, widens delta and wraps scale explicitly; DecimalParsing 224, extreme-scales exact selector, shared long-zero/error assertion table.rs:695 | PASS |
| REQ-006, AUDIT-A3; R10 §2 | decimal.rs:1236–1253 narrowed C++ bounds; DecimalToWideInteger 272 SAFE/overflow/all-null/unchanged-width cases | PASS |
| REQ-006, AUDIT-A4/A5/A6/A7; R10 §7 | approved exact correctly-rounded Decimal64 results, Invalid for unrepresentable local date/time, bundled zones/localtime. temporal.rs:187–329; strict ApprovedExceptions comparator | PASS |
| REQ-006, AUDIT-A8; R10 §3 | string.rs:811–890 checks local formattable year and propagates Invalid; ZonedFormatting 15, three string targets; far wrapped-year cases explicitly excepted under revision 15 | PASS |
| REQ-006, AUDIT-A9; R10 §4 | mod.rs:1024 registered-null predicate before empty handling; ExtensionStorage 7, supported-int controls; Union/REE/Null import limits assessed separately | PASS |
| REQ-006, AUDIT-A10; R10 §5 | revision-15 selected-child exception; four leading/trailing bad-child FSL cases require exact approved [[1]] when C++ refuses, rather than counting agreement | PASS |
| REQ-006, AUDIT-A11/A12; R10 §6 | dictionary.rs compatibility precedes view refusal; mod.rs:3057 Null-typed struct field counts logical nulls; ErrorCategories cases, including masked parents | PASS |
| REQ-006, R10 §6 source-only binary capacity | conversion_fixed_size_binary_capacity opt-in absolute-address bounds; ErrorCategories sparse mmap full/sliced FSB cases, Invalid versus CapacityError; additional mixed-invalid probe fails | FAIL — FIND-TASK-004-29 |
| REQ-006, R10 §6 empty zone | temporal.rs:258 filters empty string to None; exact empty-zone selector passes with string and date assertions | PASS |
| REQ-006/009, R9 §15 / R10 §8 shared delivery | one SAFE call and stable Wyrd code; exact shared selector; Python PyArrow-derived decimal/NaN readback; Rust six-row/multiplicity and accepted-prefix checks; TS complete/empty/six-row totals; all three real SDK journeys PASS | PASS |
| REQ-006, R9 §16 / R10 limits | logical equality, hidden physical layout, scalar/zero-chunk and import boundaries explicitly delimited; no invented API or Bifrost storage expansion | PASS accounting; disclosed limits retained |
| Original TASK-004 §§1–5 and unaffected REQ-009 history/lifecycle | prior source-backed R1–R7 closures carried forward: mapping, downloader, plot, TableData, queue/sampler, partial failure/cancellation and stable completion owners unchanged; focused publication journeys refresh affected seam | PASS, carried forward |

Prior FIND-1–7 and FIND-9–13/15 retain established closures; FIND-8 retains
its prior authority-qualified disposition. Those owners are unchanged by R9/R10;
no new unconditional approval of FIND-8 or fresh run of all original tests is
claimed. Source-backed prior coverage is in R7 findings-validation and the
operation-audit findings-validation; affected assertions remain in the shared
test and native-language journeys. R9 base already contains R8 extension work;
its correspondence is reuse, not a missing R9 patch.

## Independent proof reconciliation

Read raw review comparator, fork-suite, shared, SDK journey, dependency and
exact-selector logs. The totals agree with the evidence record: 55,007
reference executions, 137 approved differences, no unapproved mismatch;
429 unit + 15 doc tests; one shared test, one journey per SDK, and each of
the two named fork selectors runs one passing test. The selectors resolve
the primary report's exact-command accounting request. The orchestrator also
records workspace-hack PASS/no operations.

The comparator first checks type and logical values/error category. Its
`excepted` predicate (`cast_reference.rs:176–186`) permits only Invalid against
C++ success when no approved value is supplied, or the exact approved array
when one is supplied. An arbitrary result, refusal category or successful
wrong value cannot pass. This is deliberate per-case exception marking, not
permission to ignore all differences in a family. No additional exception is
inferred from a limitation note.

Independent PyArrow 24 probes corroborate C++ long-zero conversion, tiny/extreme
exponent Invalid refusals, all three trailing-unselected FSL Invalid outcomes,
and wrapped string results at 2^50/±2^62 seconds. These are reference-only
checks; candidate Rust outcomes are established by the independently executed
comparator and source, not by claiming these Python probes ran Rust.

Source inspection independently checked decimal divisor guards/scale arithmetic,
narrow-width bounds and their C++ owner, zoned local-year handling, opt-in
error mapping, extension guard ordering, strict exception predicates and
shared SAFE consumer assertions. The additional recursive capacity proposal reproduces one defect, recorded below.
No Cargo command was launched by this validator.

## FIND-TASK-004-29 — INCORRECT — CONFIRMED

Source proposal: **REC-R10-UTF8-CAPACITY**. Severity: important; blocks
behavioral acceptance. Authority: approved revision-15 REQ-006 explicitly
requires the full opt-in operation's evaluation and refusal semantics;
R10 scenario 6 owns this capacity/category correction. No approved exception
permits replacing Invalid with CapacityError on this SAFE invalid-byte input.

**Location:** Arrow `arrow-cast/src/cast/mod.rs:2159–2173,3648–3684`;
reference `cpp/src/arrow/compute/kernels/scalar_cast_string.cc:496–540`.
The permanent all-zero fixtures at `corpus.py:2125–2137` omit the combined
condition. These kernels are identical in production pin and candidate.

**Starting state and trigger:** A valid FixedSizeBinary array of width
1,048,576 and length 2,049, with no nulls and first byte 0xff. Its sparse
backing file has the required length; only one byte is populated. Cast SAFE
to Utf8View, with BinaryView as a control. Independent reference probe also
called `validate(full=True)` successfully: invalid UTF-8 is valid binary input.

**Expected/actual:** C++ validates UTF-8 before its view-offset bound and
returns Invalid. Rust's string arm first recursively converts to BinaryView;
the capacity helper returns OffsetOverflowError(2147483648) before string
validation is reached. The comparator maps this to ArrowCapacityError. Both
implementations return CapacityError for the BinaryView control. This is a
concrete wrong public refusal category, not missing evidence or bad-data
publication. Wyrd maps both to its own invalid-input code, but the approved
general fork operation is explicitly broader than Wyrd's stored types.

**Independent validation/evidence:** Read and traced both owners and the
comparator error mapping. Repeated the reference-only sparse probe, obtaining
BinaryView ArrowCapacityError and Utf8View ArrowInvalid. Read the orchestrator's
candidate-bound differential `/tmp/wyrd-r10-recursive-capacity.txt` and
`/tmp/wyrd-r10-review-capacity-probe.log`: exactly two executions, one mismatch;
the Utf8View result is Rust ArrowCapacityError versus reference Invalid. Exact
probe is preserved in `/tmp/wyrd-r10-review-capacity-probe.sh` and the recursive
report. No Cargo execution was launched by this validator. Candidate identities
remain unchanged.

**Smallest testable correction:** Preserve reference UTF-8 validation before
view capacity at the existing conversion-only FixedSizeBinary→string owner;
keep legacy behavior and Rust string soundness. Add the identical sparse
invalid-first-byte case beside ErrorCategories and retain the BinaryView
capacity control. Require Invalid for Utf8View and CapacityError for BinaryView.
Do not waive error categories, add another exception, populate 2 GiB, add a
dispatcher, or change unrelated owners. The recorded ordering limitation is
not authority to waive this explicit behavior. No further operation audit or
benchmark is required.

## REC-R10-REE-PROOF — REJECTED

This proposal correctly distinguishes missing direct execution from a code
defect, but does not establish an acceptance-blocking evidence gap.

R10 scenario 7 says a struct field with a dictionary **or** run-end-encoded
null. It does not mandate separate executions of both alternatives. The
dictionary-backed struct case is permanently exercised in ApprovedExceptions
and passes the independent candidate comparator with the required Invalid.
That case specifically bypasses physical `null_count()` and reaches the
constructor's logical-null check, so this is meaningful equivalent-family
proof rather than a generic unrelated green test.

Independent source trace: `conversion_struct_to_struct` at `mod.rs:3054–3092`
hands same-type encoded child arrays through the existing identity conversion,
then calls `StructArray::try_new_with_length`. Its check at
`arrow-array/src/array/struct_array.rs:169–178` uses the child's dynamically
dispatched `logical_nulls()`, checks valid parent slots, and refuses
InvalidArgumentError; the opt-in entry's `invalid_result` maps that to Invalid.
`RunArray::logical_nulls()` at `run_array.rs:507–538` expands run-value nulls;
ends [1,2] and values [1,null] yield the expected [valid,null] bitmap. Its
unchanged upstream `test_logical_nulls` at :1323 also asserts expansion and
slice behavior (source inspected, not claimed freshly executed). There is no
changed REE-specific branch or contrary output establishing that the existing
runtime witness is inadequate for this shared-owner correction.

The independent reference-only REE probe confirms C++ accepts the proposed
result, consistently with the approved nullability exception. Direct candidate
REE execution is not claimed. Grouped runtime proof plus the concrete unchanged
dependency trace is credible here; requiring a new case solely because another
encoding exists would enlarge the scenario rather than identify a material
missing proof. No stable FIND ID, production change, temporary native probe or
committed test is required for this rejected proposal. If contrary REE behavior
is later reproduced it would require its own concrete assessment.

## Historical TDD assessment

**VIOLATED (partial historical), preserved independently of behavioral verdict.**
Original Python/TS batched implementation and prior R3/R5/R6/R7 disclosures
remain; R9 identity-equivalence code preceded its failing rerun. Its shared
decimal RED masked later NaN assertions and Python publication was not run RED.
GREEN and present differential coverage do not repair those histories.

R10 corpus commit 7ea3343 precedes production correction commits. Actual
scratchpad `r10/red-*.log` files show expected behavioral failures: decimal
remainder-by-zero, 30/272 integer mismatches, 12/15 zoned mismatches, 6/7
extension mismatches, 14/16 error-category mismatches, 2/25 nested mismatches,
13/33 approved-exception mismatches. These corroborate grouped test-first work.
The decimal crash masks subsequent exponent cases in that run; it does not
independently substantiate a separate historical subtraction-overflow RED.
Preserve that historical proof limit without demanding retrospective RED or
production churn. Revision-15 FSL exception work is verification-only.

## Specialist boundaries and limits

Selected primary: requirement/consumer/journey/gate coverage. Scalar specialist:
numeric/decimal/parser/temporal/formatter owners. Recursive specialist:
nested selection, extension/identity, dictionary, binary capacity and comparator
semantics. Validation independently reconciles those reports and proof. No
separate SQL/security/deployment specialist is needed: these fixes add no
tenant, auth, persistent coordination or process-lifecycle boundary. Existing
publication fences and failure consumers remain primary-owned.

No release execution, fresh independent Python/Node rebuild, non-Linux run,
physical-layout universal equivalence, direct Scalar::CastTo API or zero-chunk
native-container conformance is claimed. Explicit wrapping arithmetic plus
debug functional proof is sufficient for these arithmetic corrections; release
execution is not invented. General fork type conformance does not expand the
registered Bifrost type set. Prior physical-layout limitations require a
concrete supported discrepancy before reopening the operation audit.

Convergence: R9 addressed the retained operation findings; R10 fixes diagnosed
follow-up owners and implements approved exception handling. One newly validated R10 refusal-order defect remains at the existing owner;
R11 should correct that branch and add its sparse paired regression. This is
a fix-induced/incomplete evaluation-order correction, not an invitation to
restart the operation audit. The REE proof proposal creates no remediation
work. No new requirements, benchmark, production edit, commit or push is proposed.
