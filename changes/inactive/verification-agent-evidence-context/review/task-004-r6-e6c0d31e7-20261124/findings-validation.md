# R6 independent findings and coverage validation

Recommendation: **SPEC_REVISION_REQUIRED** for the complete-fork contract's
representation conflict. Independently, **FIX_REQUIRED** behavior is established
for two SAFE conversion paths. Neither issue permits acceptance of this candidate.
FIND-TASK-004-10 is closed; its dictionary regression must not be reopened to
describe these different failures.

## Subject and independence

- Wyrd base `0b29b08c82ceecfaa0573329fafae9ab5dc6cac9`, candidate
  `e6c0d31e73f35c611245bc58f75b0597164d8344`.
- Arrow fork base `ede787d7bf407ab4083e656e2859e3154c9bcf1c`, candidate
  `081c0f82326848579ea4fdc3a94013fbd7352323`, actual checkout
  `/home/thorrester/Documents/GitHub/arrow-rs-cast-policy`.
- Approved working spec revision 12, blob
  `d47206d38f48fb5c5eb7e0c95ef9607646a22e98`; R6 task/evidence blob
  `319133b92d1ea5f2135525155d2b1bdada861822`. Dirty documents are the supplied
  authority, not represented as committed candidate source.
- C++ reference `apache-arrow-24.0.0`, commit
  `31b4b6c0a0a7e7c117312d285541a21446675ec6`, present in
  `/home/thorrester/Documents/GitHub/arrow-cpp-ref`; PyArrow 24.0.0.

This fresh validator read the skill, root/SDK instructions, workflow, testing,
maintainer/Rust/error guides, original task, prior R5 verdict/validation, revised
R6, finalized cast design, and applicable Experiment/Bifrost/security authority.
The direct Wyrd diff and relevant fork diffs/source were inspected independently.
CodeGraph preceded Wyrd source tracing; the fork has no index. The validator
checked the proposed defects against their Rust owners, shared/public callers,
pinned C++ source and root's actual diagnostic reports. No Cargo command,
production/test edit, commit or push was performed. Source HEADs, changed Wyrd
files and the clean fork were rechecked unchanged at completion.

Selected reports: [primary behavior](task-review-behavior.md) and
[Arrow specialist](task-review-arrow.md). The specialist is necessary for the
large external numeric/temporal/encoded-kernel and reference-proof boundary.
The primary covers shared delivery, SDK assertions, dependencies and residual
repository rules. Separate SQL, authorization, tenant, queue-state, allocator,
deployment and platform specialists are unnecessary: those owners do not change,
and affected publication/failure seams are covered by the primary. No selected
report is missing. All retained proposals originated in discovery and received
this independent source validation; there is no validator-origin blocker.

ID reconciliation: the highest prior ID is **FIND-TASK-004-11**, allocated in R2
to cancellation proof and closed in R3. New IDs therefore begin at **12**;
reusing 11 would corrupt existing closure history.

## Reconciled requirement/scenario matrix

This matrix reconciles existing obligations; it adds no product requirements.
Execution details and provenance are in [execution-evidence.md](execution-evidence.md).

| Existing requirement/scenario | Result | Independently checked implementation/assertions and proof |
|---|---|---|
| REQ-006; R6 entry 1, complete reference registrations/types/options | FAIL | `cpp_registered` and recursive `CastContext` implement substantial reference dispatch, but the four extension groups are explicitly excluded and invalid-UTF8 output is refused. FIND-14/15. A name in the inventory does not prove each upstream assertion executed. |
| REQ-006; R6 entry 2, equivalent-input corpus proof | FAIL | Ordinary cases compare actual C++ outcomes, type and ArrayData equality, including validity/values. C Data Interface transfer preserves offsets/encoding. However, `diverged()` accepts 12 unequal outcomes, and `unmapped_tests()` discounts four unexecuted extension groups. The 50,540 executions/zero MISMATCH markers are accurate harness counts, not complete agreement. FIND-14/15. |
| REQ-006; R6 entries 1–3, SAFE numeric range semantics | FAIL | `conversion_numeric_cast` uses saturating conversion followed by a rounded float comparison. Root's unchanged harness reports two identical-input mismatches at 2^63→Int64 and 2^64→UInt64. Int64 is a supported Wyrd output type; UInt64 is evidence for the general fork contract, not a new Bifrost type. FIND-12. |
| REQ-006; R6 entries 1–3, reference temporal dispatch | FAIL | `conversion_format` can parse a timestamp zone before testing its target. Root's timestamp(s, unknown zone)→Int64 comparison succeeds in C++ and fails in Rust. FIND-13. No timezone localization is required for the numeric output. |
| FIND-10; R6 entries 1/3, unused dictionary selection | PASS / CLOSED | `dictionary.rs:333–355` selects referenced values using `take` before conversion. Shared `table.rs:568–583` asserts keys [1], dictionary [1.5,2.0]→[2]. Python publication lines 514–538 independently compares that input with PyArrow and exact Run-scoped Bifrost readback. Fresh shared and Python executions pass. |
| REQ-006; R6 entry 3, existing supported public conversion cases | PASS for asserted cases | Python lines 491–538 refuses eight lossy inputs against PyArrow, then checks nine exact output types and values, including precision, scale, temporal, nested, null and dictionary controls. Value sorting retains multiplicity and makes no storage-order claim. These examples do not prove the full reference operation. |
| REQ-006/009; R6 entry 3, recoverable first refusal and accepted-prefix fence | PASS | Python lines 493–530 refuses before rows then successfully records on the same handle. Lines 540–560 assert each accepted prefix exactly once, refused end with the catalog code, and running status. `TableCall::stop:1433` fences accepted/possibly sent rows. Fresh publication passes. Metadata registration before refusal is not forbidden by the row-publication contract. |
| REQ-006/009; unchanged Rust/TS publication and completion | PASS for preservation | Rust SDK `sdks/wyrd-sdk-rust/tests/integration/experiment_tracking.rs:3711`, especially 3974–3992, checks recording completeness, exact six-row totals/readback and partial/cancel paths. TS journey lines 233–245 checks finished/complete and totals. Both fresh focused journeys pass. The primary's shortened Rust filename refers to this SDK test, not the similarly named server test. |
| R6 entry 4, shared owner/deletion/blocking work/copies | PASS structurally | `table::cast_batch:225` invokes the new SAFE operation per column; equal schema returns a sharing clone. `log_table_ipc:959–963` supplies lazy conversion consumed by `spawn_blocking` in `log_table_batches:1077`. Python forwards IPC at `experiment.rs:1657`; portable rows keep their existing owner. No SDK policy, post-cast walk or replacement lifecycle is introduced. Dictionary selection is necessary reference-order work. |
| R6 entry 4, legacy compatibility | PASS for available preservation evidence | Legacy `cast_with_options` enters the same dispatcher with `conversion: None`; `CastOptions` layout/defaults remain intact. Obsolete fractional-only entry/context is removed as explicitly required. Fresh arrow-cast 426 unit/15 doc tests pass. No concrete legacy regression was established. |
| R6 entry 5, coherent integration and gates | PASS within recorded provenance | Pins/lock/hakari select one fork family. Root verifies published SHA, fresh deps/hakari gates, shared test and all three SDK publication journeys. Other formatting/lint/package/native-build gates are submitted task evidence, not fresh validator executions. No changed wire generator input requires invented codegen work. |
| Original TASK-004 and prior unaffected closures | Carry forward | Earlier recording, plot/artifact, hardware, queue/budget and cancellation evidence is not reopened without a changed dependency path or concrete defect. FIND-10 closes as above; prior FIND-11 remains closed. |

## Proposal dispositions and retained findings

| Discovery proposal | Disposition | Reconciliation |
|---|---|---|
| ARROW-R6-RANGE | CONFIRMED → FIND-TASK-004-12 | Actual SAFE mismatches corroborate the source defect; separate from unsafe C++ overflow portability. |
| ARROW-R6-ZONE | CONFIRMED → FIND-TASK-004-13 | Actual mismatch corroborates premature formatter work; numeric casts do not require a valid zone. |
| ARROW-R6-EXTENSION | CONFIRMED → FIND-TASK-004-14 | Real reference cases and output identity are missing. This is not an authorized Bifrost extension feature. |
| ARROW-R6-UTF8 | REVISED → FIND-TASK-004-15 | Both behavior divergence and permissive proof are real, but requiring successful invalid Rust strings is not a valid correction. The current full promise conflicts with existing output invariants and needs a contract decision. |
| PROPOSED-BEHAVIOR-01 | REVISED; consolidated into FIND-14/15 | Correctly challenges complete conformance. Separate absent extension behavior from the UTF-8 representation conflict; do not duplicate the same observations as another general evidence finding. |

No proposed blocking finding is rejected. Suggestions concerning French locale,
unsafe out-of-range C++ results, or C++ Scalar::CastTo-only formatting are not
retained: no additional violated compute-cast promise is established. Scalar and
chunk variants credibly exercise array kernels, not new Rust public scalar/chunk
APIs. The documented C++ list-view invalid-buffer defect does not authorize
constructing invalid Rust output. No benchmark or exhaustive new search is needed.

### FIND-TASK-004-12 — INCORRECT — SAFE numeric cast accepts saturated integers

**Location:** fork `arrow-cast/src/cast/mod.rs:3057–3067,3093–3094`.
**Authority:** revision 12 REQ-006, R6 entries 1–3.

Under all-false conversion flags, Float64 [9223372036854775808.0]→Int64 should
refuse, as the pinned reference does. Rust instead returns [9223372036854775807].
Float64 [18446744073709551616.0]→UInt64 likewise returns its saturated maximum
where C++ refuses. `value.as_()` saturates; widening the maximum rounds back to
the input float, so the equality check incorrectly succeeds. Null handling does
not prevent the failure for these valid non-null inputs.

The shared SAFE caller at `table.rs:238` exposes the Int64 case through
explicit-schema log_table; it can therefore publish an altered scientific value.
The fork-wide UInt64 case is independently in scope despite Bifrost's narrower
supported types. The unchanged diagnostic harness fails **2/2**, confirmed in
`/tmp/wyrd-r6-arrow-probes/range-report.txt` and execution-evidence. This is
behavioral reproduction, not historical TDD RED.

**Smallest correction:** correct range/truncation checking inside the existing
numeric kernel before accepting the converted result. Add these bounds and valid
neighbors to the existing differential tests; extend the existing shared/Python
publication assertions for the supported Int64 failure. Keep legacy mode and
the existing recoverable-first-refusal/accepted-prefix rules. No cast-back walker.

### FIND-TASK-004-13 — INCORRECT — irrelevant formatting rejects a numeric cast

**Location:** fork `cast/mod.rs:1084–1089`, `cast/string.rs:757–758,797–809`.
**Authority:** revision 12 REQ-006; R6 reference dispatch/evaluation promise.

Timestamp seconds with zone metadata `not-a-timezone` and values [0,null,1],
cast SAFE to Int64, must return [0,null,1]. C++'s registered zero-copy numeric
path (`scalar_cast_numeric.cc:1110`) does so. Rust's temporal helper returns
None, then `conversion_format` tries parsing the zone before checking the
non-string target and returns Invalid. Root's unchanged harness fails **1/1**;
`/tmp/wyrd-r6-arrow-probes/zone-report.txt` records the exact comparison.

This rejects a supported numeric representation for an unrelated formatting
condition. Shared `cast_batch` reaches the same SAFE operation; the target is
Int64, so no new stored timestamp unit or timezone support is requested.

**Smallest correction:** restrict formatting work to its applicable targets at
the existing formatting owner. Preserve invalid-zone errors for operations that
need localization. Add this identical-input comparison and a public supported
Int64 control to the existing assertions, without another dispatcher or SDK cast.

### FIND-TASK-004-14 — MISSING — extension casts and identity are absent

**Location:** fork `tests/cast_reference/corpus.py:103–114,1696–1702` and
`arrow-cast/src/cast/mod.rs:894–920`.
**Authority:** revision 12 REQ-006 full type dispatch; R6 entry 1 explicitly
states that missing Rust representations are unfinished port work.

The four extension groups are removed from the unmapped check through
`LIMITATIONS`, without equivalent execution. Pinned C++
`scalar_cast_test.cc:4385–4488` asserts storage conversion, overflow policy,
dictionary-to-extension and extension identity. For example uint8 [0,1,3] to
smallint returns the extension; a tinyint extension with differing storage is
refused. Storage-only conversion cannot establish both behaviors or output type.
The candidate's `&dyn Array`/`&DataType` boundary has no extension identity context.

**Consequence:** the approved general fork operation and mandatory corpus remain
incomplete despite recorded PASS. This is not a demonstrated Wyrd SAFE extension
regression, and does not require expanding Bifrost types.

**Smallest correction/decision:** account for and execute the four reference
groups at an extension-aware Arrow owner if the complete contract is retained.
Do not prescribe a speculative new public API here. If only storage-type casts
are intended at this array-only boundary, explicitly revise REQ-006/design/task
to exclude extension identity and dispatch; a limitation note cannot approve it.

### FIND-TASK-004-15 — VIOLATION / EVIDENCE_GAP — invalid-UTF8 promise cannot be waived by the harness

**Location:** fork `cast/mod.rs:866,1832–1862`,
`tests/cast_reference.rs:131–152,191–196`, `corpus.py:1084,1093`.
**Authority:** revision 12 REQ-006 complete options and R6 entry 2's requirement
that all mapped cases agree; completion forbids calling unfinished cases PASS.

With invalid binary bytes and `allow_invalid_utf8=true`, C++ succeeds and Rust
refuses. The flag has no production use beyond its declaration/constants.
`diverged()` explicitly accepts Rust Invalid against reference success and would
reject a successful conversion. The fresh full report contains **12** such
unequal executions. Therefore the reported green differential does not prove
the missing behavior, even though the implementation openly discloses it.

**Material boundary:** existing Rust `GenericStringArray` stores `str`, and
`try_from_binary` requires valid UTF-8 (`arrow-array/src/array/string_array.rs`).
Satisfying the C++ result by unchecked invalid strings would violate that
invariant. Returning Binary, replacing bytes, or refusing is observably different
from the promised successful string output. Wyrd SAFE does not enable this
option, but the separate approved general-fork promise includes it.

**Exact contract decision required:** either approve an explicit exception that
invalid non-null bytes remain refused for Utf8/LargeUtf8/Utf8View even when
`allow_invalid_utf8` is requested, with those cases labeled divergences outside
conformance; or retain full C++ output compatibility and reopen the material
representation boundary beyond the current dispatcher/kernel-only correction.
Do not silently select either outcome in code or review. The former is the
smallest contract change; it still needs human approval at REQ-006 and the
owning finalized design/task. Extension exclusions in FIND-14 need their own
explicit disposition in that same revision.

Until then, the complete-conformance acceptance result must remain incomplete.
A diagnostic suite may report known divergences, but its PASS cannot be the
full-conformance gate. Preserve Rust string safety; no production C++ bridge,
invalid strings, deleted cases or substituted reference expectations are a fix.

## Convergence, execution limits and handoff

The wrong-owner/post-cast-walker design and unused-dictionary regression are
corrected. FIND-12/13 are missed defects in the newly expanded R6 reference mode,
not a reason to reopen unrelated SDK/lifecycle work. Their smallest cohesive
implementation scope is the fork numeric/formatting owners, existing differential
assertions and existing Wyrd shared/Python publication assertions, followed by
coherent repinning/native integration. Other SDK journeys remain preservation
checks; do not duplicate kernel suites across SDKs. The full-fork representation
decision must be recorded before claiming R6 complete. No source correction is
authorized by this validation report itself.

Fresh root evidence includes shared cast 1/1, Python/Rust/TS publication 1/1 each,
arrow-cast 426+15, pinned C++ suite 106/106, deps/hakari PASS, and the failing
focused probes above. The range wrapper's initial multiline-count setup error
was corrected; its rerun verifies exactly two executions and expected harness
exit 101. Zone verifies one execution/exit 101. No candidate file was modified
by the probes; only the temporary corpus selection changes at runtime.

Native Python/Node and C++ binaries were implementation-built, not freshly
rebuilt by review. Submitted setup/build and remaining gate evidence supply
their provenance; no independent artifact hash linkage or non-Linux execution
is claimed. Actual execution platform is Linux x86_64. Passing suites cannot
override the three concrete diagnostic mismatches or the two representation
gaps. No additional command is needed to establish these findings.

**TDD compliance: VIOLATED (partial), preserved separately.** The initial
dictionary RED does not establish independent RED for assertions it masked;
the new Python assertions followed the production switch. R5 history also
persists. Fresh probes establish behavior/assertion gaps, not retroactive
test-first history. No historical RED repair, benchmark or production churn is
required.

Return the contract decision for FIND-14/15 and retain actionable FIND-12/13
regardless of that decision. Recommended overall disposition is
SPEC_REVISION_REQUIRED; under an approved representable-subset revision, the
candidate still requires the two bounded SAFE corrections before PASS.
