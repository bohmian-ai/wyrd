# R7 Arrow boundary review

Recommendation: **FIX_REQUIRED, subject to independent validation of the two
source-local proposals below.** The four previously omitted extension groups
now execute faithfully, and FIND-TASK-004-15 is closed under approved spec 13.
The new field entry nevertheless loses extension semantics at recursive and
empty-input dispatch boundaries. These are concrete residual REQ-006 paths,
not requests to extend Bifrost's types or rediscover the corpus.

## Subject, authority and independence

- Wyrd: `e6c0d31e73f35c611245bc58f75b0597164d8344` →
  `a534a77abac73fe75a49a718c2229d86a0d07971`.
- Arrow: `081c0f82326848579ea4fdc3a94013fbd7352323` →
  `a5c1d8aba0c74e5a316ed62646443afb374f5eb9`, checkout
  `/home/thorrester/Documents/GitHub/arrow-rs-cast-policy`.
- Pinned C++ source: `/home/thorrester/Documents/GitHub/arrow-cpp-ref`, HEAD
  `31b4b6c0a0a7e7c117312d285541a21446675ec6` (Arrow 24.0.0).
- Approved working spec revision 13 hash, independently checked:
  `f24867b62bab17da9432c74e2ea6dd2d3b42b389`. R7 task/evidence hash:
  `3fdc956a04b545ea24b812e4cf659b0bb7b41d51`.
- Read task-review skill, root/Python AGENTS, workflow, maintainer/Rust guides,
  TESTING, architecture authority map, Experiment publication authority and
  Bifrost native output/completion authority; approved REQ-006/009, original
  TASK-004, R7 remediation and prior R6 validation/verdict/execution evidence.
  No concurrent review conclusions were read.

Both immutable diffs were read directly. Changed Wyrd source/build files match
the candidate; Arrow HEAD matches the candidate and its working tree is clean.
CodeGraph preceded Wyrd tracing. Arrow and pinned C++ have no `.codegraph/`.
Only this report was written. No builds, tests, benchmarks, commits or source
edits were performed by this specialist. A proposed Python-only reference probe
through mise failed before Python started with `orca-linux.AppImage is not a
valid shim`; it supplies no behavioral evidence. The proposals below therefore
identify exact source-derived results and request focused independent checking,
without claiming a fresh diagnostic reproduction.

## Boundary coverage

| Assigned boundary | Assessment and source evidence |
|---|---|
| Four extension groups, FIND-14 | The translated cases at `arrow-pyarrow-testing/tests/cast_reference/corpus.py:1522–1554` cover every conversion/assertion in pinned `scalar_cast_test.cc:4385–4488`: zero-copy storage, overflow/underflow under SAFE and `allow_int_overflow`, primitive input, invalid text, dictionary input and incompatible extension identity. Fresh orchestrator evidence records 165 executions. No remaining omission within those four test bodies was found. Complete extension dispatch still has the two concrete paths below. |
| Field API representation and ownership | `cast/mod.rs:949–984` uses existing Field extension name/serialized metadata, validates source storage against the array, preserves identical-extension storage buffers and delegates conversion to the existing dispatcher. Returning storage ArrayRef is consistent with this API's documented representation: callers retain the target Field. No new unsafe string construction or duplicate numeric dispatcher is introduced. |
| Identity and empty semantics | Top-level incompatible tinyint/smallint refuses as SchemaError/TypeError; equal identity and storage share buffers. The harness's empty slices correctly execute the differing integer-extension case. Recursive child Fields and extension registration before empty evaluation are not covered by those examples; see proposals. |
| Comparator, FIND-15 | `cast_reference.rs:89–160,180–229` compares actual status, output DataType and ArrayData (values/validity), and target Field extension metadata against the C++ result Field. `harness.py:152–175` obtains input, target and result Fields through PyArrow/C Data Interface. ArrayRef itself carries storage, so the top-level identity comparison establishes the output's declared Field context, rather than independently measuring metadata on a bare array. This is coherent with the API contract. |
| Exact spec 13 exception | Only `BinaryToString` invalid-byte cases receive `exception` in `corpus.py:1069–1083`: the 12 source/target combinations under the UTF-8 flag and again under UNSAFE. `excepted()` accepts only reference success versus Rust CastError/Invalid. Ordinary agreement is still accepted; successful wrong type/value/validity, Rust success versus reference refusal, wrong refusal category, and translation errors still fail. Empty and valid scalar/slice variants remain ordinary comparisons. No false agreement caused by the revised gate was found. |
| Rust string soundness | `cast/string.rs:347–413` first attempts validated string construction, refuses invalid non-null bytes in conversion mode, and rebuilds only when invalid bytes are confined to null ranges. Spec 13 explicitly authorizes refusal irrespective of the UTF-8 flag. No unchecked invalid Rust string, byte replacement for a non-null invalid value, or substituted binary output was added. |
| Numeric/time findings 12/13 | `conversion_numeric_cast` now requires `num_cast` range success before float round-trip equality; nulls remain outside the check. `formatted` returns before parsing zones for non-string targets. Permanent SafeBoundaries comparisons, shared Int64 assertions and Python readback exercise the actual failure and exact valid/null controls. These source corrections close the prior diagnosed causes; orchestrator owns executions. |
| Legacy/shared consumers | Legacy `cast`/`cast_with_options` still use `CastContext { conversion: None }`; the changes to numeric checking and formatting affect conversion policy only. Wyrd `table::cast_batch:225–242` retains its single SAFE DataType route and stable InvalidInput mapping, equal-schema sharing and RecordBatch validation. `log_table_ipc:959–963` retains lazy batch conversion consumed by existing blocking preparation. There is no new wait, runtime, SDK-local cast or post-cast walker. The field API is used by the reference harness, not newly imposed on Wyrd/Bifrost. |

Fresh orchestrator evidence in `execution-evidence.md` records comparator PASS:
51,095 executions = **50,999 agreements + 96 approved differences**, across 24
exception labels, with zero MISMATCH and 165 extension executions. I independently
counted 96 exception markers and zero MISMATCH in
`/tmp/wyrd-r7-review-cast-reference.txt`. Shared cast and focused Python journey
also pass in that evidence. These counts establish the executed corpus, not
coverage of the two inputs below. Remaining native/journey/dependency/fork runs
are orchestrator-owned; this report does not preempt their outcome.

## Source-local proposal ARROW-R7-01 — recursive extension identity is bypassed

**Classification:** INCORRECT; residual FIND-TASK-004-14 / REQ-006.

**Authority:** REQ-006 explicitly includes the full reference operation's type
dispatch, options and evaluation semantics. R7 entry 3 requires extension
identity restrictions; the approved exception concerns only invalid UTF-8.

**Location:** new `arrow-cast/src/cast/mod.rs:968–983`, affected existing
`cast/list.rs:279–291` (particularly 285). The same recursion shape appears in
other list conversion helpers; the bounded demonstration needs only ordinary
List, not a new representation or storage type.

**Starting state/trigger:** SAFE field cast of one ordinary non-null list
`[[0,1,3]]`, whose child Field carries tinyint over Int8, to a list whose child
Field carries smallint over Int16. Use the same extension identities as the
four translated groups. Both outer Fields have no extension metadata.

**Expected:** pinned C++ refuses TypeError. Its list kernel
`scalar_cast_nested.cc:108–129` invokes Cast on the child with the actual
extension target. `scalar_cast_extension.cc:40–45` refuses the incompatible
extension source, exactly as the translated top-level tinyint→smallint test.

**Source-derived actual:** the new wrapper sees no extension on either outer
Field and delegates to the DataType dispatcher. Ordinary List casting calls
`cast_list_values`, which passes `list.values()` and **only**
`to.data_type()` to `cast_with_context`. The child source is Int8 storage;
the target is Int16 storage. Numeric widening succeeds and the returned List
is constructed with the smallint target Field. Neither child extension
identity reaches the only extension refusal check. Rust therefore succeeds
where the reference refuses.

**Consequence/materiality:** the advertised field-aware operation can silently
relabel incompatible extension data in a supported nonempty nested cast.
This is a concrete extension-identity failure of the approved general fork
operation, not a claim that Wyrd stores these extensions. R7's implementation
note excluding nested extensions is a disclosed limitation, not an approved
REQ-006 exception.

**Smallest testable correction:** preserve field identity through the existing
recursive conversion owner and apply the extension rule when its child is
converted. Reuse the dispatcher/context; do not add a second dispatcher or a
whole-output validation walker. Add this identical-input refusal to the existing
reference corpus, with same-extension/extension-to-storage and empty controls.
Validator should independently trace this single list path and its authority
before retaining the proposal; no corpus-wide rediscovery is requested.

## Source-local proposal ARROW-R7-02 — empty extension casts use storage registration

**Classification:** INCORRECT; residual FIND-TASK-004-14 / REQ-006.

**Location:** new `cast/mod.rs:967–983`, then existing
`cast_with_context:1133–1142` / `cpp_registered` Int16 branch.

**Starting state/trigger:** SAFE field cast of a valid **zero-length**
`Struct<x:Int8>` array to smallint over Int16. Source Field describes that
array; target uses the same smallint identity as the translated groups.

**Expected:** pinned C++ returns a zero-length smallint array. Its extension
function registers a kernel for **every input type** at
`scalar_cast_extension.cc:57–63`, including Struct. Once registered,
`ScalarExecutor::Execute`, `compute/exec.cc:781–793`, emits an empty array of
the requested extension output without invoking `CastToExtension` or its
storage cast. Thus nonempty Struct→Int16 support is not a prerequisite.

**Source-derived actual:** because there are not two top-level extensions,
the new wrapper delegates to a Struct→Int16 storage cast. `cpp_registered`
does not register that pair; `cast_with_context` returns NotYetImplemented
**before** reaching its empty-array success branch. It never evaluates the
registered C++ extension operation. The ordinary empty integer-extension
slices in the four translated groups cannot expose this difference because
their storage casts are already registered.

**Consequence/materiality:** valid empty inputs to a registered extension cast
are refused. This directly concerns the new public entry's empty evaluation
semantics, uses the existing smallint target and requires no additional
Bifrost type. Authority is REQ-006's explicit type-dispatch/evaluation promise
and R7 entry 3's extension conversion behavior.

**Smallest testable correction:** preserve the extension operation's
registration/evaluation order at the existing field conversion boundary,
before lowering to storage. Add this empty case and its nonempty refusal
control to the existing reference comparison. Do not move the global empty
shortcut ahead of all registration checks: ordinary unsupported DataType
casts must retain their reference refusal. Validator should check this exact
registered-extension/empty-executor sequence independently.

## Closure and process disposition

FIND-15 is **CLOSED under spec 13**, rather than waived by a test-only
divergence. FIND-14's four-group omission is repaired, but full closure should
await independent disposition of ARROW-R7-01/02. Findings 12/13 have the
appropriate source fixes and permanent comparisons. Carry forward justified
dictionary selection, cancellation, accepted-prefix/completion and unchanged
SDK closure evidence; no changed source here invalidates those prior results.

TDD remains **VIOLATED (partial)** as recorded in prior verdicts. R7 records
numeric/reference RED, extension-refusal RED, and masked timezone shared/Python
RED; the zero-copy unit test was added after the field entry. GREEN or later
diagnostic checks cannot rewrite that history. No retroactive RED or production
churn is requested.

This specialist report proposes findings for the fresh validator; it does not
allocate new canonical FIND numbers or issue the integrated task verdict.
