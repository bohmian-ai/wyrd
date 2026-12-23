# Arrow cast specialist review

The existing dictionary finding is corrected, and the reference mode uses the
existing dispatcher and recursive context. The complete-port acceptance claim
is not established: four extension tests are excluded and twelve executions
intentionally disagree with C++. Two additional concrete safe-mode paths have
source defects corroborated by root's focused runtime probes.
These are specialist proposals for independent validation, not the integrated
task verdict or final retained finding IDs.

## Subject and authority

- Wyrd: `0b29b08c82ceecfaa0573329fafae9ab5dc6cac9` →
  `e6c0d31e73f35c611245bc58f75b0597164d8344`.
- Arrow fork: `ede787d7bf407ab4083e656e2859e3154c9bcf1c` →
  `081c0f82326848579ea4fdc3a94013fbd7352323`, actual clean checkout
  `/home/thorrester/Documents/GitHub/arrow-rs-cast-policy`.
- Approved working spec revision 12, blob
  `d47206d38f48fb5c5eb7e0c95ef9607646a22e98`, REQ-006's complete C++
  operation and legacy-compatibility promise; REQ-009 remains unchanged.
- R6 task blob `319133b92d1ea5f2135525155d2b1bdada861822`, especially
  “A missing Rust representation/kernel for a supported C++ case is unfinished
  port work” and completion's requirement to report supported cases left
  unimplemented as incomplete. Finalized design:
  `design/schema-cast-root-cause.md`. Original TASK-004 and R5 verdict/FIND-10
  were read for closure and historical scope.
- Root AGENTS, task-review skill, workflow/TDD instructions, TESTING,
  agent-doc index/Rust/maintainer guidance, architecture authority map and
  Experiment's shared-client/publication ownership were consulted. No nested
  AGENTS exists within the twelve fork paths or this report directory.
- Reference checkout `/home/thorrester/Documents/GitHub/arrow-cpp-ref` is at
  `31b4b6c0a0a7e7c117312d285541a21446675ec6`. Existing Release binary:
  `build/release/arrow-compute-scalar-cast-test`.

Both immutable ranges were read directly with `git diff`. All twelve fork
files were inspected, including unchanged recursive consumers at the list,
dictionary, run-array and union owners. CodeGraph preceded Wyrd code tracing;
the fork has no `.codegraph` directory. Source and authority hashes were
rechecked unchanged. No production edits, commits, Cargo commands or runtime
probes were performed by this specialist. Root owns serialized execution.

## Boundary coverage

| R6 promise | Source and assertion assessment |
|---|---|
| Shared dispatcher, opt-in options, recursion | Structurally PASS. `cast_with_options` creates `conversion: None`; the new entry creates `Some(ConversionOptions)` and invokes the same `cast_with_context`. The support table gates reference mode rather than duplicating conversion orchestration. Existing nested/dictionary/run-array calls retain the context. Union's public legacy helper explicitly retains `None`. |
| Prior FIND-TASK-004-10 | Corrected at owner: `dictionary.rs:333` takes referenced values before recursive conversion. `mod.rs:13582` asserts keys `[1]`, dictionary `[1.5, 2.0]` → `[2]`. Wyrd's changed shared test asserts the same outcome, and root reports its exact focused run and all three publication journeys passing. No Wyrd guard was restored. |
| Legacy API and defaults | `CastOptions` layout and legacy entry signatures remain intact. Reference branches are conditional; the list-to-FSL slice correction is shared. Root reports fresh full suite PASS, 426 unit + 15 doc tests. No concrete legacy regression found. The obsolete fractional-only path is replaced. |
| Full type and option support | Incomplete: ARROW-R6-EXTENSION and ARROW-R6-UTF8 below. The six flags are carried, but `allow_invalid_utf8` has no production use beyond its declaration/constants. Source issues ARROW-R6-RANGE and ARROW-R6-ZONE affect safe mode independently of these declared limitations. |
| Reference corpus and harness | Substantial credible differential proof for ordinary executed cases, not full-port completion. The corpus enumerates C++ test groups; the registration sweep adds all-null pairs over PyArrow-representable type IDs. It compares actual C++ success/refusal and results, rather than only a hand-maintained expected table. Exceptions and omissions below prevent treating the green test as complete agreement. |
| Wyrd integration/copy boundary | `cast_batch` calls the new SAFE entry per column and maps failures through its existing invalid-input owner; identical-schema batches share buffers. No whole-table validation pass or cast-back walk appears. Necessary dictionary `take` precedes cast. Publication, blocking preparation, package gates and SDK assertion coverage are primarily the behavior reviewer's assignment. |

## Proposed findings

### ARROW-R6-RANGE — INCORRECT: safe float-to-integer can saturate silently

Location: fork `arrow-cast/src/cast/mod.rs:3057–3067`, applied at
`3093–3094` (the `conversion_numeric_cast` checked path).

Requirement: REQ-006 safe C++ conversion semantics; R6 entries 1–3, including
refusing precision/range loss rather than publishing altered values.

Start with `Float64 [9223372036854775808.0]`, target `Int64`, all six flags
false. `value.as_()` saturates to `i64::MAX`. Widening that maximum back to
f64 rounds it to `9223372036854775808.0`, so the equality test succeeds and
returns a changed integer. `Float64 [18446744073709551616.0]` → `UInt64`
has the analogous round-up of `u64::MAX`. This is not restricted to the
documented *unsafe* saturation limitation: this branch is selected precisely
when `allow_float_truncate` is false.

The pinned C++ owner is `scalar_cast_numeric.cc:149–198`:
`CastFloatingToInteger` runs the reference conversion and
`CheckFloatToIntTruncation` under safe options. The Rust port's substituted
saturating result changes the predicate at the 64-bit upper boundary.
The translated `FloatingToInt` group uses only small values/fractions;
`test_conversion_cast_float_to_integer` checks out-of-range values against
UInt8, so neither proves this boundary. Wyrd's shared owner directly exposes
the same SAFE entry to explicit-schema tables; an Int64 target is an existing
supported storage type.

Consequence: safe conversion can accept and publish an altered integer where
the reference refuses. Smallest correction: enforce the reference safe
float/integer range and truncation semantics at the numeric owner, with
identical-input regression comparisons at the two 64-bit boundaries and their
valid neighbors. Keep the legacy API untouched. Root ran these two exact inputs
through the existing differential harness: both disagree, with Rust returning
the saturated integer maximum and C++ refusing as Invalid. The selected probe
reported 2/2 mismatches and exit 101 after the wrapper's execution-header guard
was corrected. See `execution-evidence.md` and
`/tmp/wyrd-r6-arrow-probes/range-report.txt`.

### ARROW-R6-EXTENSION — MISSING: registered extension casts are omitted

Location: fork `arrow-pyarrow-testing/tests/cast_reference/corpus.py:103–114`
and `1696–1702`; production `cast/mod.rs:894–920` takes only `&dyn Array`
and `&DataType`, with no extension field/type context.

Requirement: REQ-006's complete reference type dispatch, and R6 entry 1's
explicit statement that a missing representation is unfinished work rather
than permission to omit a supported case.

The four C++ tests `ExtensionTypeToIntDowncast`, `PrimitiveToExtension`,
`ExtensionDictToExtension` and `IntToExtensionTypeDowncast` are placed in
`LIMITATIONS`; `unmapped_tests()` subtracts that dictionary and therefore
returns green without translating/executing them. In pinned C++
`scalar_cast_test.cc:4385–4488`, these are real supported safe/overflow,
dictionary/extension and extension-identity cases. For example, uint8 values
`[0, 1, 3]` cast to `smallint` must return the extension, and tinyint-to-smallint
with different storage types must be refused. Treating both as their storage
type cannot preserve both outcomes and output type identity. C++ registers
the extension target for all type IDs in `scalar_cast_extension.cc` and
routes source extension storage through `CastFromExtension` in
`scalar_cast_internal.cc:221`.

Consequence: complete registered cast support and its mandatory corpus are
absent even though entry 1 says PASS. This is disclosed, not a hidden omission,
but disclosure does not fulfill the approved promise. Smallest correction
boundary: complete extension-aware behavior and its four reference groups in
the Arrow owner/test boundary, using an appropriate existing representation;
do not pretend storage-only casts prove extension identity. If this cannot
fit the settled contract, root must obtain an explicit approved contract
revision rather than waive it in the implementation evidence. This report
does not authorize an SDK extension API or changes to Bifrost storage types.

### ARROW-R6-UTF8 — INCORRECT: the conformance test passes expected disagreements

Location: fork `arrow-pyarrow-testing/tests/cast_reference.rs:131–152` and
`191–196`; `corpus.py:1084` and `1093`; `ConversionOptions` flag at
`cast/mod.rs:866`, with binary-to-string routing at `1832–1862`.

Requirement: REQ-006's complete reference options; R6 entry 2 requires all
mapped cases to agree and completion forbids calling unimplemented supported
reference cases PASS.

With invalid binary bytes and `allow_invalid_utf8=true`, the pinned C++
operation accepts. The Rust operation refuses as Invalid. `diverged()`
explicitly returns no difference for that disagreement; the test would fail
if Rust started converting successfully. The fresh root report
`/tmp/wyrd-r6-review-cast-reference.txt` contains **twelve** lines with
`reference ok, rust Invalid`, all twelve named `BinaryToString#… diverges`.
They contribute to the 50,540 executions but never to `MISMATCH`.

Consequently “0 MISMATCH” is accurately the test's count but is not zero
reference disagreements, and it cannot prove the required option behavior.
The implementation's reason is real: Rust string arrays must preserve valid
UTF-8 and must not manufacture invalid `&str`. That safety constraint should
be preserved; it does not silently narrow the approved full-port promise.

Smallest correction: resolve this option's supported representation/behavior
at the Arrow boundary, or obtain an explicit contract revision if preserving
the Rust array invariant makes the requested operation impossible. Until then,
report the port as incomplete and make the conformance acceptance gate fail
for these unresolved disagreements. Do not fix this by unchecked invalid Rust
strings, replacing the C++ expected result with a refusal, or merely removing
the cases. This affects the general fork promise; Wyrd only selecting SAFE
does not exempt it.

### ARROW-R6-ZONE — INCORRECT: an unrelated formatter rejects timestamp-to-int

Location: fork `arrow-cast/src/cast/mod.rs:1084–1089` and
`arrow-cast/src/cast/string.rs:757–758,797–809`.

Requirement: REQ-006 complete reference dispatch/evaluation; R6 entry 1 and
preservation of supported casts as results or matching refusals.

Input: timestamp seconds with timezone metadata `not-a-timezone`, physical
values `[0, null, 1]`, target Int64, SAFE. The new support gate permits this
pair and temporal conversion returns None. The dispatcher then invokes
`conversion_format`; `formatted` parses the timestamp's zone before checking
whether the target is a string. Zone parsing fails, so the ordinary integer
reinterpretation is never reached. Pinned C++'s temporal/int64 zero-copy path
does not need timezone localization; its numeric values are `[0, null, 1]`.
Unknown-zone refusals belong to operations that actually localize/format the
timestamp, not to its integer representation.

Consequence: a registered reference cast is refused because an unrelated
formatter runs first. Smallest correction: restrict formatting work to the
string targets at its existing owner; preserve actual invalid-zone errors
for conversions needing a zone. Add this exact reference comparison. Root ran
this exact input through the existing differential harness and confirmed the
disagreement: C++ converts, while Rust refuses. The selected probe reported
1/1 mismatch and exit 101. See `execution-evidence.md` and
`/tmp/wyrd-r6-arrow-probes/zone-report.txt`.

## Proof strength and limits

The harness is useful: its C Data Interface input transfer preserves offsets,
dictionary entries and physical children; ordinary comparisons verify output
type/parameters and Arrow ArrayData equality (length, validity, values). It
compares refusal categories through explicit Rust→C++ mappings. ArrayData's
primitive equality compares valid value bytes, so it does not globally erase
signed zero or NaN differences. Buffer-pointer assertions have a separate Rust
test rather than claiming the differential observes allocation identity.

The scalar and chunk variants have specific limits: scalars are executed in
Rust as their one-element array representation, and chunked outputs are
compared per chunk. On a refused C++ chunked call, the harness retries chunks
individually rather than assigning the whole call's error to each one. This
is a sensible array-kernel comparison, not proof of a separately shipped Rust
scalar/chunked public API. The list-view cases use scalar-only execution as
the upstream scalar tests do; documented defective C++ array behavior is not
an additional demand to produce an invalid offsets buffer. Struct/union
Scalar::CastTo formatting is explicitly outside the compute cast operation in
upstream comments, so its exclusion is not retained as a finding.

`unmapped_tests()` checks names from manually maintained inventories, not
every upstream assertion or parameter. A registered name alone cannot certify
the body is translated completely. In particular it deliberately discounts
the four extension groups. The all-null registration sweep is credible
type-support evidence for represented types, but cannot test value-sensitive
range, validity or nested selection behavior and cannot cover an absent
extension representation. This explains how a large green report can coexist
with the numeric path above; no exhaustive optional input search is requested.

The recorded absence of a French-locale run is not a requirement to parse
comma decimals: upstream tests assert locale *independence*, and Rust's parser
does not use the process locale. Unsafe float overflow is C++ undefined
behavior and is not used here as a separate portable-output finding. The
recorded `utc_offset` fallback and chrono-tz dependence remain disclosed limits;
this report does not claim they were exhaustively exercised or independently
establish another concrete mismatch from them.

Root supplied fresh differential PASS 1/1 (1.62 s), legacy suite PASS 426+15,
shared cast PASS 1/1, and all three focused publication journeys PASS. See
`execution-evidence.md` for exact commands and native-build limits. These
results are acknowledged, not represented as independently run by this
specialist. Remote candidate identity is root-verified. The twelve disagreement
lines were independently inspected in the fresh report. No additional Cargo
run is requested for those or the source-established extension omission.

TDD remains **VIOLATED (partial)** as recorded in R5 and R6: the first shared
failure masked later assertions and new journey assertions followed production.
The observed kernel mismatch/RED history is useful evidence but does not
retroactively supply those missing per-scenario RED runs. This process history
is separate from the behavioral findings; no historical RED repair or
production churn is requested.
