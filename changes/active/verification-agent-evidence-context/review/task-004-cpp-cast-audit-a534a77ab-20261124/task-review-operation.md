# Operation, binary/string and boolean discovery audit

Result: **FIX_REQUIRED proposed from source; independent validation pending.**
Two source-local defect proposals remain, OP-PARSE and OP-CAPACITY. They are
not assigned stable FIND numbers here. Root has now confirmed both proposals through serialized differential execution
on the clean pinned snapshot; independent findings validation remains pending. This is one
specialist boundary report, not an integrated acceptance verdict.

## Subject, authority and limits

- Wyrd `a534a77abac73fe75a49a718c2229d86a0d07971`; latest range
  `e6c0d31e7..a534a77ab`.
- Arrow fork `a5c1d8aba0c74e5a316ed62646443afb374f5eb9`; latest range
  `081c0f8..a5c1d8a`; cumulative port begins
  `ede787d7bf407ab4083e656e2859e3154c9bcf1c`.
- Arrow C++ 24.0.0 `31b4b6c0a0a7e7c117312d285541a21446675ec6`;
  PyArrow 24.0.0 confirmed in the supplied environment.
- Working spec revision 13 REQ-006, blob
  `f24867b62bab17da9432c74e2ea6dd2d3b42b389`; finalized
  `design/schema-cast-root-cause.md`, blob
  `c8ec74c7c295d06a037968738f3fc3d5fda8cf31`. Both hashes rechecked.
- Read root instructions, task-review skill, spec-driven workflow, TESTING,
  agent-doc index, Rust and maintainer-style guidance, architecture authority
  map and Experiment owner, original TASK-004 and R7 remediation handoff.
  No fork/C++ AGENTS.md was present in the inspected owner trees.
- Wyrd navigation used CodeGraph first. The traced consumer is
  `log_table_ipc -> table::cast_batch -> cast_with_conversion_options(SAFE)`;
  `table.rs:225-242` maps fork failures to the existing invalid-input error.
  These proposals do not add Bifrost storage types, SDK arguments or another
  conversion owner.
- Scope: registration and operation/API evaluation; binary/string/view/fixed
  binary and boolean kernels; parsing/formatting; relevant options, error
  categories and comparator claims. Numeric/decimal/temporal conversion
  mathematics and nested/extension child behavior belong to other reviewers.
  Known FIND-14 is not reissued here.

The root's baseline result is recorded in `execution-evidence.md` (fresh PASS,
1.84 seconds as communicated). This reviewer ran no Cargo, benchmark, commit or
push and changed no reviewed source/tests/authority. Temporary Python support
is outside the repositories at `/tmp/wyrd-cpp-operation-audit`.

During inspection the fork acquired uncommitted changes, first in corpus.py,
then production `cast/list.rs`, `cast/map.rs`, `cast/mod.rs`. HEAD remained the
specified SHA. The source findings below concern the immutable candidate;
critical mod.rs positions were re-read with `git show a5c1d8a:<path>` after
that change. Root was told to hold runtime execution against the dirty source.
A later probe run must establish its source identity before it can be credited
to this candidate. Do not treat a dirty-checkout run as pinned proof. If the
review subject is changed to those edits, this immutable review is BLOCKED
until the caller supplies a new subject.

## Coverage matrix

Paths prefixed `cast/` below are under `arrow-cast/src/` in the fork;
C++ kernel paths are under `cpp/src/arrow/compute/kernels/`.

| Assigned source family | Comparison and result | Remaining limit |
|---|---|---|
| Operation registrations/API | C++ `compute/cast.cc` InitCastTable, CastMetaFunction, DispatchExact, CanCast; `scalar_cast_internal.cc:282-310`; `scalar_cast_boolean.cc:56-83`; `scalar_cast_string.cc:697-837` compared with `cast/mod.rs:1011-1147` and relevant dispatch arms. Primitive identity precedes registration in both execution entries. Binary/string seven-type registrations and boolean source classes agree in inspected paths. | RegistrationTable sweeps all-null nonidentity type-id pairs, not every parameter/value. Other family kernel correctness delegated. |
| Empty and null evaluation | Rust identity -> registration -> empty return, then null-source construction; C++ matching dispatch/empty-loop behavior and AddCommonCasts. `conversion_parse`, byte conversion and UTF8 fallback skip logical null values. | Extension wrapper ordering is FIND-14 / separate reviewer. Zero-chunk container shape is not exercised directly by Rust array API. |
| Boolean conversions | C++ IsNonZero and ParseBooleanString match reference-mode numeric nonzero and exact ASCII `0/1/true/false` parsing; bool formatting emits `true/false`. Rust legacy permissive parsing stays behind legacy entry. | Numeric arithmetic outside this boundary; baseline corpus covers ordinary cases. No new defect proposed. |
| String/binary integer and float parsing | C++ `util/value_parsing.h` integer decimal/hex handling vs `string.rs:609-638`; no concrete integer discrepancy identified. Float special grammar differs: **FAIL OP-PARSE**. | No unbounded numeric fuzzing; parsing grammar only, not numeric conversion mathematics. |
| Ordinary binary/string/view conversion | C++ BinaryToBinaryCastExec overloads vs Rust byte-container/view helpers; ordinary offsets, slices and validity are covered by translated cases. **FAIL OP-CAPACITY** for endpoint overflow boundaries. | No massive populated buffers; sparse metadata-only diagnostic covers a valid large-offset input. Other physical capacity cases not exhaustively enumerated. |
| Fixed binary | C++ fixed-to-fixed, fixed-to-offset/view and bytes-to-fixed vs Rust fixed helpers and `conversion_to_fixed_size_binary`; width refusal, empty shortcut and non-null-only width checks agree on inspected paths. | Very large fixed-binary capacity paths share legacy helpers and are not runtime-qualified here; no additional defect inferred merely from missing runs. |
| UTF8 policy/all flags | Six fields, SAFE/UNSAFE construction and reference context reviewed. Binary/string code has the sole relevant flag; explicit invalid-nonnull-UTF8 refusal exception is preserved, null bytes are rebuilt soundly when needed. | Other five flags' numeric/temporal/decimal interactions delegated. No assertion that all 64 combinations were executed here. |
| Formatting | Boolean/text formatting and binary reinterpretation inspected; numeric/temporal formatting owner reached through string-only guard. C++ `Scalar::CastTo` distinction checked below. | Numeric/decimal/temporal formatting algorithms are outside this assigned correctness audit. |
| Legacy boundary/consumer | Opt-in context; old public options and defaults retained, legacy branches remain separate. Wyrd opts in once at `table::cast_batch`; no new local dispatcher. | Prior full legacy suite and SDK journeys are carried as root evidence, not rerun by this reviewer. |
| Comparator trust | `harness.py` preserves physical array inputs through C Data export, expands scalar and slice comparisons; Rust compares type/value/validity and refusal categories. Approved exceptions separately counted. Identified precise omission limits below. | Baseline PASS is not exhaustive operation proof; new diagnostics and scalar/chunk accounting remain bounded as described. |

## OP-PARSE — valid C++ NaN payload strings are refused

Classification: **INCORRECT**, REQ-006 complete parsing and option semantics.

Concrete input: Utf8 `["nan(payload)"]`, target Float64, SAFE. C++ returns
`[NaN]`; candidate Rust returns `ArrowError::CastError` / Invalid. This is valid
UTF8 and is unrelated to the approved invalid-UTF8 exception. Float32 and
binary/view input routes use the same parser. SAFE and UNSAFE both reach it.
This is material at the approved general-fork boundary and at explicit-schema
string-to-floating conversion; no new Wyrd type is needed for that path.

Source chain:

- C++ `scalar_cast_numeric.cc` registers binary parsing; boolean/binary source
  dispatch in Rust `cast/mod.rs:1152-1156` selects `conversion_parse`.
- C++ `util/value_parsing.cc:33-68` uses fast_float and requires complete
  consumption; `vendored/fast_float/parse_number.h:25-57` explicitly consumes
  optional `nan(...)` payloads of ASCII letters/digits/underscore, including
  empty payload and case/sign variants.
- Fork `cast/string.rs:492-515,569-592,646-648` uses Rust `FromStr` directly;
  failure is converted into CastError. `FromStr` does not implement this
  payload grammar. Existing corpus `StringToFloating` at `corpus.py:1002-1010`
  tests ordinary values and `"z"`, not this valid special spelling.

Executed reference-only check through the supplied PyArrow 24 interpreter:
`nan(payload)`, `-nan(foo)`, `+nan()`, `NAN(123)` all produce NaN;
`nan(a-b)` raises ArrowInvalid. `1e9999`, `+1.5`, `infinity` controls also
succeed. The Rust refusal was initially source-predicted and is now root-observed in
the pinned differential run described below.

Smallest correction owner: reference-mode parsing at
`arrow-cast/src/cast/string.rs::parse_cpp_float`; preserve legacy parsing and
whole-string rejection. Add permanent identical-input cases for the valid
payload spellings, invalid characters/trailing bytes, nulls and applicable
string/binary/view types. Do not relax the comparison gate or UTF8 exception.

Diagnostic prepared: `/tmp/wyrd-cpp-operation-audit/sitecustomize.py` replaces
only `corpus.cases`, preserving the reviewed comparator. It covers six input
containers, Float32/Float64, four valid payload forms plus invalid and plain-NaN
controls, SAFE/UNSAFE, and existing scalar/slice/chunk variants. All cases use
`expect=None`, so this diagnoses engine agreement without asserting unrelated
C++ Scalar::CastTo behavior.

Root invocation, **only on candidate-bound source** from Wyrd cwd:

```sh
mise exec -- env CAST_AUDIT_SNAPSHOT=/tmp/wyrd-cpp-cast-audit-a5c1d8a CAST_REFERENCE_REPORT=/tmp/wyrd-cpp-operation-audit/parse-report.txt /tmp/wyrd-cpp-operation-audit/run.sh -- --nocapture
```

## OP-CAPACITY — large byte offsets escape C++ refusal semantics

Classification: **INCORRECT**, REQ-006 full dispatch/evaluation and refusal
categories. Two observable results share the missing reference-mode capacity
policy at the binary conversion owner.

Concrete starting input: one null LargeBinary value with i64 offsets
`[2147483648, 2147483648]`, valid null bitmap, data buffer length 2147483648.
This represents `[null]` with an empty value range at a large physical offset;
it passes PyArrow `validate(full=True)`. Source buffers can be sparse mapped
storage; no populated 2 GiB value or benchmark is required.

1. SAFE target Binary: C++ refuses **Invalid**, not a value-conversion success.
   `scalar_cast_string.cc:270-295` checks the last visible absolute offset
   against INT32_MAX even for this null slot. Rust `cast/mod.rs:1914` calls
   `cast_byte_container`; `:3452-3471` produces **ComputeError**, which the
   existing Rust category comparator reports as an unmapped error, not Invalid.
2. SAFE target BinaryView: C++ refuses **CapacityError**.
   `scalar_cast_string.cc:414-430` checks the last visible offset against
   INT32_MAX before making views, including inline/all-null cases. Rust
   `cast/mod.rs:1918` delegates directly to `BinaryViewArray::from`;
   `arrow-array/src/array/byte_view_array.rs:1037-1070` permits buffer reuse up
   to u32::MAX and appends null for this input. It therefore returns `[null]`
   instead of the reference refusal. This is an acceptance mismatch, not
   merely a disagreement over error text or allocation strategy.

Both C++ results were executed using PyArrow 24 on the exact sparse input:

```text
binary ArrowInvalid Failed casting from large_binary to binary: input array too large
binary_view ArrowCapacityError Failed casting from large_binary to binary_view: input array too large for efficient conversion.
```

Both Rust results were initially source-predicted and are now root-observed
in the pinned differential run described below. The current
`harness.py::outcome` reports the latter category as `ArrowCapacityError`
through its generic ArrowException branch; `cast_reference.rs:66-73` has no
capacity-category mapping. The correction must preserve a distinguishable
reference refusal category through an existing suitable error representation
and explicit comparator mapping; treating every error as Invalid would conceal
this gap. No existing ArrowError CapacityError variant was found.

Smallest correction owner: the reference-mode binary conversion paths in
`arrow-cast/src/cast/mod.rs` and existing byte helpers. Apply C++ endpoint
checks only in the opt-in context, including null-only and sliced inputs,
preserve old APIs/default behavior, and faithfully map the Invalid/Capacity
refusals in test support. No SDK walker, new Wyrd type, or production C++ bridge.
Permanent regression input should preserve absolute offsets, not normalize
`[null]` to offsets `[0,0]`.

Diagnostic: `/tmp/wyrd-cpp-operation-audit/capacity_cases.py`. It creates a
sparse temporary file, maps it read-only, constructs the exact array, and
selects only the two whole-array conversions. It writes no payload and creates
no scalar/slice/chunk rebuilding variants. Sparse file is removed on exit.

Root invocation, **only on candidate-bound source** from Wyrd cwd:

```sh
mise exec -- env CAST_AUDIT_SNAPSHOT=/tmp/wyrd-cpp-cast-audit-a5c1d8a OPERATION_PROBE=capacity CAST_REFERENCE_REPORT=/tmp/wyrd-cpp-operation-audit/capacity-report.txt /tmp/wyrd-cpp-operation-audit/run.sh -- --nocapture
```

## Evidence accounting and rejected interpretation

- `corpus.py:88-108` maps TestStructScalar.Cast and TestUnionScalar.Cast to
  SCALAR_TO_STRING. These are genuine omissions from direct Scalar::CastTo
  testing, but **not missing compute cast behavior**. C++
  `scalar.cc:1278-1291,1320-1348,1430-1435` implements direct scalar formatting
  outside the compute cast table. `scalar_test.cc:1549-1557` explicitly uses
  Scalar::CastTo because compute Cast does not provide that conversion.
  `compute/cast.cc` and the string registrations do not add struct/union-to-
  string kernels. No implementation finding is proposed for refusing them.
- The corpus's scalar-only expectations are not independently checked against
  their translated expected arrays: `harness.py:156-161` calls
  `translation_error` only for the `array` variant; `variants="scalars"`
  produces no such variant. Engine-to-engine scalar outcomes are still compared.
  This is an **EVIDENCE_GAP in the translation-completeness claim**, not proof
  that a cast is wrong. Any closure should distinguish compute Cast from direct
  Scalar::CastTo first; blindly enabling those expectations may test a different
  API. No production change is justified by this observation alone.
- `ZeroChunks` (`corpus.py:318-322`) substitutes an empty Int32 array for the
  C++ no-chunk ChunkedArray test (`scalar_cast_test.cc:255-261`), so it does not
  assert CHUNKED_ARRAY output kind or zero chunk count. `harness.py:119-132`
  combines the reference chunked result and executes Rust per input chunk;
  when the whole reference refuses, it compares separate chunk calls instead.
  This proves per-array conversion, not a native Rust chunked-operation API or
  whole-container refusal/shape. Do not describe it as exact container API proof
  or infer that the array entry must grow an unrelated compute-engine API.
- Registration sweep uses all-null inputs and excludes equal types. It can
  expose missing registrations but cannot establish value grammar or physical
  capacity behavior. OP-PARSE/OP-CAPACITY demonstrate why passing it is not a
  complete-operation acceptance argument.
- TDD history was not audited anew. Temporary diagnostics are discovery proof,
  never historical RED. No production modification or remediation packet was
  authored by this specialist. Root/validator should reconcile source-local
  proposals, execute on the immutable subject, and assign stable IDs.

## Runtime handoff update

Root's canonical immutable snapshot is now
`/tmp/wyrd-cpp-cast-audit-a5c1d8a`. This reviewer verified its HEAD as
`a5c1d8aba0c74e5a316ed62646443afb374f5eb9` and empty `git status --short`.
Use ONLY that snapshot for further source inspection and runtime evidence.
Every fork source-line reference above denotes the original candidate blob,
not the moving working tree. Critical mod.rs references were already checked
with `git show a5c1d8a:<path>`; they remain valid.

**Evidence correction:** root reports that the initial differential probes
executed MOVING WORKING SOURCE. Those runs are excluded from candidate evidence,
regardless of pass/fail or unchanged HEAD. Root is rerunning diagnostics on the
canonical snapshot. In particular apparent agreement on known FIND-14 can
reflect the uncommitted correction and cannot establish closure or justify
rejection of that finding. This specialist proposed no FIND-14 rejection.
OP-PARSE and OP-CAPACITY were original-candidate source proposals at handoff;
root has since reproduced both on the canonical snapshot, as recorded below.

`run.sh` now REQUIRES `CAST_AUDIT_SNAPSHOT`, checks the exact expected HEAD and
tracked-source cleanliness, changes directory into that snapshot, and passes
the same snapshot to its Python startup hook. There is no hardcoded live-source
fallback. It still reuses the fork target directory as a build cache only;
root must serialize Cargo. Commands above include the canonical snapshot.
No Cargo was launched by this reviewer and no other actor's changes were
modified or reverted. The earlier detached checkout created by this reviewer
at `/tmp/wyrd-cpp-operation-candidate` is superseded and unused.

The reference-only checks were consolidated and executed again with:

```sh
mise exec -- env CAST_AUDIT_SNAPSHOT=/tmp/wyrd-cpp-cast-audit-a5c1d8a PYTHONDONTWRITEBYTECODE=1 /home/thorrester/.cache/arrow-cast-reference/.venv/bin/python /tmp/wyrd-cpp-operation-audit/reference_check.py
```

It confirmed all reference outcomes listed above and that compute casting an
ordinary struct scalar to Utf8 raises ArrowNotImplementedError. This supports
the distinction from C++ direct Scalar::CastTo. The script and temporary
worktree remain available for root/validator; they are not committed artifacts.

## Exact invocation correction and expected diagnostic counts

The earlier `run.sh --nocapture` invocation passed a test-harness option to
Cargo itself and exited during setup. That is not a cast failure or candidate
execution evidence. Corrected commands above use `run.sh -- --nocapture`,
which passes `--nocapture` to the test binary. Root owns execution.

Expected selected inputs: parse **144 cases / 576 executions** (144 arrays,
288 scalar conversions, 144 empty slices; the two-row inputs produce no
third-slice or chunk variants). Capacity **2 cases / 2 executions**, whole
arrays only. Counts were calculated using the snapshot corpus and existing
`harness.variants`, with no Cargo invocation. These are diagnostic selection
counts, not full-corpus coverage or measured Rust outcome counts. Four valid
NaN-payload spellings account for 96 cases and predict 192 mismatches (array
and valid scalar plus null/empty controls that agree); actual mismatch counts
must come from root's snapshot-bound report.

## Root-observed pinned differential results

Root executed both diagnostics against ONLY
`CAST_AUDIT_SNAPSHOT=/tmp/wyrd-cpp-cast-audit-a5c1d8a`, original candidate
`a5c1d8aba0c74e5a316ed62646443afb374f5eb9`, using the live fork's target
directory strictly as `CARGO_TARGET_DIR` build cache. Snapshot HEAD and clean
`git status --short` were independently rechecked after receipt of these results.
No production sources changed in that snapshot. These executions supersede
the source-predicted status of the Rust outcomes above; contaminated earlier
runs remain excluded. Root reports expected test-failure exit **101**, not
a setup failure. This reviewer inspected both canonical per-execution reports
and test output files.

Exact corrected invocations from Wyrd cwd:

```sh
mise exec -- env CAST_AUDIT_SNAPSHOT=/tmp/wyrd-cpp-cast-audit-a5c1d8a CAST_REFERENCE_REPORT=/tmp/wyrd-cpp-operation-audit/parse-report.txt /tmp/wyrd-cpp-operation-audit/run.sh -- --nocapture
mise exec -- env CAST_AUDIT_SNAPSHOT=/tmp/wyrd-cpp-cast-audit-a5c1d8a OPERATION_PROBE=capacity CAST_REFERENCE_REPORT=/tmp/wyrd-cpp-operation-audit/capacity-report.txt /tmp/wyrd-cpp-operation-audit/run.sh -- --nocapture
```

- **OP-PARSE: 576 executions, 192 mismatches.** Valid NaN-payload spellings
  produce reference success against Rust Invalid in whole arrays and the valid
  scalar variant. Null and empty variants and the two spelling controls agree.
  Canonical artifacts: `/tmp/wyrd-cpp-operation-audit/parse-report.txt` and
  `/tmp/wyrd-cpp-operation-audit/parse-output.txt`.
- **OP-CAPACITY: 2 executions, 2 mismatches.** Binary refuses as Rust
  ComputeError versus reference Invalid. BinaryView succeeds with `[null]`
  versus reference ArrowCapacityError. Canonical artifacts:
  `/tmp/wyrd-cpp-operation-audit/capacity-report.txt` and
  `/tmp/wyrd-cpp-operation-audit/capacity-output.txt`.

These are current-candidate reproductions, not historical TDD RED or independent
validation verdicts. Both source diagnoses remain proposed for the validator's
stable-ID reconciliation. Root also reports reproducing known FIND-14 on the
original snapshot; no contaminated apparent agreement is used to close it.
