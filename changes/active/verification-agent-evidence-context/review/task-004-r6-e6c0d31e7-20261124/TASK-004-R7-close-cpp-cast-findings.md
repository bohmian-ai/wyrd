---
id: TASK-004-R7
kind: remediation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 13
requirements: [REQ-006, REQ-009]
depends_on: [TASK-004-R6]
parent_task: TASK-004
remediates: [FIND-TASK-004-12, FIND-TASK-004-13, FIND-TASK-004-14, FIND-TASK-004-15]
---

# Close the remaining C++ cast defects and conformance gaps

A scientist supplying an explicit log_table schema must get the pinned C++
safe-cast result or its refusal, without storing a saturated integer or losing
a valid numeric conversion to unrelated timezone parsing. Complete the missing
reference behavior and make the comparison gate distinguish agreement from
known divergence.

This task executes the already approved revision 12 REQ-006 and preserves
REQ-009. The maintainer rejected withholding remediation pending renewed
approval. The full-port requirement remains approved; that instruction does
not waive findings or approve a smaller operation. Proceed with settled fixes
and necessary work at the existing Arrow owners. Do not make another spec
approval a prerequisite for the numeric, formatting or evidence corrections.
The validation report's earlier spec-revision recommendation remains historical;
the corrected verdict and this maintainer-directed handoff govern next work.

## Subject and existing evidence

- Wyrd starting candidate: `e6c0d31e73f35c611245bc58f75b0597164d8344`.
- Managed Arrow starting candidate: `081c0f82326848579ea4fdc3a94013fbd7352323`,
  `/home/thorrester/Documents/GitHub/arrow-rs-cast-policy`,
  `bohmian/wyrd-production`.
- Reference: Arrow C++ 24.0.0, commit
  `31b4b6c0a0a7e7c117312d285541a21446675ec6`, and PyArrow 24.0.0.
- Approved spec working blob at review:
  `d47206d38f48fb5c5eb7e0c95ef9607646a22e98`.
- Original task: [TASK-004](../../tasks/TASK-004-experiment-recording-sdks.md).
  Predecessor: [R6](../task-004-r5-0b29b08c8-20261124/TASK-004-R6-port-complete-cpp-cast.md).
- Diagnoses, exact source locations and validated findings:
  [findings-validation.md](findings-validation.md).
  Actual executions: [execution-evidence.md](execution-evidence.md).
  Approved approach: [finalized cast design](../../design/schema-cast-root-cause.md).

Review reproduced two numeric mismatches and one timezone mismatch through the
unchanged differential harness. The original full comparison executes 50,540
cases but accepts 12 actual disagreements through its divergence exception;
four extension test groups are recorded without equivalent execution. Existing
SDK journeys and legacy cast tests pass. These results locate the remaining
work; they do not require restarting discovery across TASK-004.

## Correction boundary and preserved behavior

Extend the existing Arrow conversion dispatcher/context/kernels and reference
test owners. Numeric range checking belongs to
`arrow-cast/src/cast/mod.rs::conversion_numeric_cast`; applicability of string
formatting belongs to the existing `cast/string.rs` formatting owner.
Extension identity and invalid-UTF8 handling belong at the Arrow representation
and conversion boundary, with tests in the existing reference corpus/harness.
Reuse existing extension metadata/representation facilities where they can
carry the required identity; storage-type equality alone is insufficient.
Private signatures and sound representation choices remain implementation-owned.

Keep `cast`, `cast_with_options`, `CastOptions`, legacy defaults and callers
compatible. Keep Wyrd's one SAFE call in `table::cast_batch`, its stable
`WYRD_EXPERIMENT_422_INVALID_INPUT` mapping, identical-schema sharing, blocking
preparation, selected-dictionary ordering and existing publication/failure fence.
Do not add a second dispatcher, production C++ bridge, SDK-local cast,
post-cast walker, whole-table validation copy, new Bifrost storage type, SDK
argument, allocator/runtime change or lifecycle redesign. Preserve Rust's
valid-string invariants; unchecked invalid strings are prohibited.

## Ordered closure scenarios and implementation evidence

Add actual assertion locations, exact commands, RED/GREEN results and remaining
limits under these entries. Run newly added regressions before their production
fixes. Preserve earlier TDD violations; review probes are not historical RED.

1. **Refuse saturated SAFE numeric results — FIND-TASK-004-12 / REQ-006.**
   With all six conversion flags false, Float64 `[9223372036854775808.0]`
   to Int64 and `[18446744073709551616.0]` to UInt64 must refuse as Invalid,
   matching the reference. Candidate Rust instead returns each saturated
   maximum because widening that maximum rounds back to the source float.
   Correct acceptance at the numeric owner. Add permanent identical-input
   comparisons for both failures and representable valid neighbors, retaining
   null handling and independently selected option behavior. Extend the existing
   shared cast assertions and Python publication journey for the supported
   Int64 target: refusal publishes no altered value, and an exact valid control
   reads back correctly. Preserve recoverable first refusal and accepted-prefix
   fencing; do not introduce UInt64 as a new Wyrd storage type.

   Evidence: PASS (behavior), TDD PASS. Fork fix `arrow-cast/src/cast/mod.rs`
   `conversion_numeric_cast`: the float→integer check now requires
   `num_cast` to succeed (in range) before comparing the value, so a saturated
   maximum is refused. Reference comparison: `SafeBoundaries` registry in
   `corpus.py` (2^63→int64 for float32/float64, with `allow_int_overflow`,
   after a null, behind a null, -2^63, 2^64→uint64, -1→uint64, 2^31→int32,
   largest float64 below 2^63/2^64 with nulls). RED before the fix: reference
   run failed with 16 executions across cases #0,#1,#2,#5,#8,#9,#10,#13
   (`converted to [9223372036854775807]/[18446744073709551615], reference
   refused with Invalid`); GREEN after. Shared: `table.rs`
   `a_cast_follows_the_arrow_cpp_safe_cast` asserts 2^63 refuses with
   `WYRD_EXPERIMENT_422_INVALID_INPUT` and 9223372036854774784.0/null reads
   back exactly; RED at fork 081c0f8 (`table.rs:446` "2^63 is not an int64"),
   GREEN at a3bb148. Python journey: `("values", [2.0**63])` refused by PyArrow
   and by `log_table` before rows (same recoverable handle), `"bounds"`
   output reads back `[9223372036854774784, None]` from Bifrost; RED at 081c0f8
   (`test_experiment_tracking.py:506 DID NOT RAISE`), GREEN at a3bb148.
   Accepted-prefix/fence assertions unchanged and passing. No UInt64 Wyrd type.

2. **Avoid unrelated timezone formatting — FIND-TASK-004-13 / REQ-006.**
   Timestamp seconds with timezone metadata `not-a-timezone`, physical values
   `[0, null, 1]`, to Int64 under SAFE must return `[0, null, 1]`, as C++ does.
   Candidate Rust parses the zone before establishing that the target needs
   formatting and refuses it. Restrict work at the formatting owner to the
   applicable targets. Retain invalid-zone refusals for conversions that
   actually require localization. Add the exact reference comparison and
   shared/public Int64 assertions; read accepted values and nulls from Bifrost
   through the existing Python journey. No new timezone or storage policy.

   Evidence: PASS (behavior), TDD PASS for the reference comparison; shared
   and Python RED masked. Fork fix `arrow-cast/src/cast/string.rs`
   `formatted`: returns `None` unless the target is Utf8/LargeUtf8/Utf8View,
   before any zone is parsed. Reference: `SafeBoundaries` "timestamp with an
   unknown zone" to int64 (RED: 9 executions refused with `Cannot locate or
   parse timezone`, GREEN after), plus agreeing controls to
   timestamp(ms, same zone), utf8 and date32 that keep the reference's
   invalid-zone outcomes. Shared `table.rs` asserts `[0, null, 1]` → Int64;
   Python `"zoned"` output reads `[0, None, 1]` from Bifrost. Both GREEN at
   a3bb148; their RED was masked by the earlier 2^63 assertion failing first
   at 081c0f8, so only the reference comparison has observed RED.

3. **Execute extension conversion and identity — FIND-TASK-004-14 / REQ-006.**
   Implement and compare the four pinned groups `ExtensionTypeToIntDowncast`,
   `PrimitiveToExtension`, `ExtensionDictToExtension` and
   `IntToExtensionTypeDowncast`, including their safe/overflow variants,
   dictionary conversion and identity restrictions. For example uint8
   `[0, 1, 3]` to `smallint` returns the extension identity; incompatible
   extension/storage identities are refused as the reference specifies.
   Carry the necessary identity through the existing Arrow owners using sound
   representations. Compare output identity as well as storage values and
   refusal category. Replace limitation-only accounting with executable proof;
   neither deleting an inventory entry nor treating its storage cast as full
   extension behavior closes the finding. This extends the approved general
   fork capability, not Wyrd's supported Bifrost types.

   Evidence: PASS (behavior), TDD PASS for the refusal; identity/storage
   agreement had no RED (already agreed on storage). Representation: Arrow
   extension identity is the existing field metadata
   (`Field::extension_type_name`/`extension_type_metadata`), which `DataType`
   cannot carry. New public `cast_field_with_conversion_options(array, from,
   to, options)` in `arrow-cast/src/cast/mod.rs` follows C++
   `CastToExtension`/`CastFromExtension`: extension input converts as storage,
   extension target converts to its storage and the result is of `to`,
   identical extension is identity, different extensions are refused as
   `SchemaError` (C++ TypeError) except on empty input, where C++ runs no
   kernel. It delegates to the existing dispatcher; no second dispatcher.
   Corpus: `LIMITATIONS`/`EXTENSION_TYPES` deleted; the four tests translated
   with PyArrow `smallint`/`tinyint` extension types (all CheckCast/Fails
   cases, overflow/underflow safe and `allow_int_overflow`, dictionary of
   extension to extension, tinyint→smallint refusal), 165 executions with all
   variants. Harness passes input/target/result fields and
   `identity_mismatch` compares the target's extension name and metadata with
   the reference result's. RED with the DataType entry: 9 executions of
   "different storage" converted where C++ refused; after the entry, one empty
   slice mismatch, fixed; GREEN. Kernel test
   `cast::tests::extension_casts_reuse_storage` (written after the entry, not
   RED) proves the C++ `CheckCastZeroCopy` extension→storage buffer reuse and
   refusal of a `from` field not describing the array. Limit: nested
   extension children (e.g. list<tinyint>→list<smallint>) are outside the four
   C++ tests and are not checked by the field entry. Wyrd `cast_batch` and
   Bifrost types unchanged.

4. **Make option conformance truthful and complete — FIND-TASK-004-15 / REQ-006.**
   Retain all twelve invalid-binary/string option cases and pinned C++ outcomes.
   The current `diverged()` exception accepts Rust Invalid against C++ success
   and would reject a successful conversion. Stop counting those disagreements
   as equivalent outcomes. Exercise SAFE, unsafe and individual UTF-8-option
   behavior at the Arrow boundary without creating invalid Rust strings,
   replacing bytes or silently returning a different logical output type.
   Complete the required behavior through a sound representation. A diagnostic
   report may enumerate unresolved differences, but the full-conformance gate
   must fail while an assigned difference remains.
   Update R6's completion evidence to distinguish historical execution counts,
   actual agreement, divergences and omissions; preserve the historical runs.
   If a representation constraint prevents completion, record the exact
   reference case, invariant, attempted existing-owner solution and concrete
   remaining work here. Do not label the port complete, erase the case, infer
   approval to narrow it, or withhold the other corrections and evidence.

   Evidence: PASS under the maintainer-approved exception (spec revision 13,
   2026-11-24: invalid UTF-8 binary stays refused for string targets whatever
   `allow_invalid_utf8` is). Fork a5c1d8a marks the 24 cases with
   `excepted(..., INVALID_UTF8_STRINGS)` in `corpus.py`; `cast_reference.rs`
   `excepted()` permits only reference ok against Rust `Invalid`, prints each
   as `APPROVED EXCEPTION` in the report and in a separate count, and any
   other difference in those cases still fails. Final reference run at
   a5c1d8a: PASS, 0 MISMATCH, "96 of 51095 executions differ from Arrow C++ by
   an approved exception", all 96 in the 24 `BinaryToString` cases. The
   history below records the pre-approval state.

   Earlier evidence: FAIL (representation constraint), gate truthful. `diverged()`,
   `diverges()`, `INVALID_UTF8_STRINGS` and the divergence field are deleted
   from `cast_reference.rs`, `harness.py` and `corpus.py`; the twelve cases are
   ordinary `attempt` comparisons with `allow_invalid_utf8=True`, plus twelve
   `**UNSAFE` cases; SAFE remains the existing `fails` cases (agree). Final
   reference run at a3bb148: FAIL, `96 of 51095 executions disagree`, every
   one a `BinaryToString` "allow invalid utf8" or "unsafe" case (24 cases ×
   array, invalid scalar, slice and chunk); zero disagreements elsewhere.
   Exact reference case: `scalar_cast_test.cc:3263–3310`, which asserts
   `Cast(invalid_utf8, string_type, allow_invalid_utf8)` succeeds and the
   result fails `ValidateFull`. Invariant: arrow-rs
   `GenericStringArray`/`StringViewArray` must hold valid UTF-8
   (`StringArray::value` uses it unchecked); any successful string result with
   those bytes is unsound, and Binary output or byte replacement changes the
   logical result. Attempted existing-owner solution: the binary→string
   kernels and the new field entry; neither offers a sound string
   representation of invalid bytes. `ConversionOptions::allow_invalid_utf8`
   rustdoc now states the flag cannot produce invalid strings. Remaining work:
   a maintainer decision either to accept refusal of these 24 cases as a
   documented exception to REQ-006 conformance, or to define a new sound
   representation in arrow-rs for unvalidated strings. The port is not
   complete while this gate fails. R6 entry 2 annotated in place with
   historical counts (50,540 executed, 12 exempted, 4 tests unexecuted).

5. **Integrate one verified fork revision — all findings / REQ-006/009.**
   Preserve published ancestry; use the existing authorized ordinary push to
   `bohmian/wyrd-production` (R6 acceptance entry 5 explicitly authorizes this
   branch and non-force publication). Repin the complete existing Arrow/Parquet/Variant
   family and lockfile together; regenerate workspace-hack at its owner.
   Rebuild Python and Node natives before the focused journeys. Record the
   published fork SHA, Wyrd candidate, one-family check and actual platform
   coverage. Preserve prior closed findings, especially dictionary selection,
   cancellation and partial-call completion. No force push or broad redesign.

   Evidence: PASS. Fork commits e4d70aa, 7d6b89e, a3bb148, a5c1d8a on
   081c0f8, pushed non-force (`081c0f8..a3bb148`, then `a3bb148..a5c1d8a`);
   `git ls-remote bohmian refs/heads/wyrd-production` =
   `a5c1d8aba0c74e5a316ed62646443afb374f5eb9`. a5c1d8a changes only test
   files over a3bb148; Wyrd is repinned to a5c1d8a and the checks below were
   rerun there. Wyrd repin in `Cargo.toml`,
   `Cargo.lock` and `crates/shared/workspace-hack/Cargo.toml` (all 081c0f8
   references replaced); `mise run check:workspace-hack` "no operations to
   perform", `mise run check:deps` exit 0, `cargo tree --locked --duplicates`
   shows no arrow/parquet duplicate, `arrow-cast v60.0.0 (...#a3bb1489)`.
   Natives rebuilt: `mise run py:setup`, `mise run ts:build`,
   `mise run ts:build:testing`. Focused commands (listed below): shared cast
   PASS 1/1; Python, Rust and TypeScript publication journeys PASS 1/1 each;
   arrow-cast 427 unit + 15 doc PASS; reference run FAIL only as in entry 4.
   Gates: fork `cargo +1.98.1 fmt --all -- --check` and
   `cargo +1.98.1 clippy --locked -p arrow-cast --all-features --all-targets -- -D warnings`
   plus arrow-pyarrow-testing clippy clean; Wyrd `mise run fmt`,
   `mise run lints`, `mise run py:format`, `mise run py:lints`,
   `mise run py:typecheck` exit 0; `git diff --check` clean. Wyrd candidate
   a534a77ab (range e6c0d31e7..a534a77ab; repin to a5c1d8a rechecked with
   natives rebuilt and all three journeys passing). Dictionary selection, cancellation and partial-call assertions
   unchanged and passing. Platform: Linux x86_64 only.

## Focused verification

Use the existing `arrow-pyarrow-testing` cast-reference test and corpus as the
integration tier for identical-input C++/Rust comparisons. Record exact
selectors for added kernel tests after confirming their real names; temporary
review probes are diagnostics, not permanent regression coverage.

```sh
CAST_REFERENCE_REPORT=/tmp/wyrd-r7-cast-reference.txt mise exec -- /home/thorrester/.cache/arrow-cast-reference/run.sh
mise exec -- cargo +1.98.1 test --manifest-path /home/thorrester/Documents/GitHub/arrow-rs-cast-policy/Cargo.toml --locked -p arrow-cast --all-features
mise exec -- cargo nextest run --locked -p wyrd-client --features internal --lib -E 'test(=experiments::table::tests::a_cast_follows_the_arrow_cpp_safe_cast)'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_experiment_tracking.py::test_a_trial_publishes_outputs_and_links_cards'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=experiment_tracking::a_trial_publishes_outputs_and_links_cards)'"
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/experiment-tracking.test.ts -t "^a trial publishes outputs and links Cards$"'
```

Keep Cargo operations sequential. Reuse `py:setup`, `ts:build` and
`ts:build:testing` for native integration. Run the existing fork fmt/clippy,
Wyrd fmt/lints, dependency/workspace-hack checks and affected Python/TS
format/lint/type and native/package/wheel gates listed in R6. Run no broad
journey suite, aggregate gate or benchmark. No generated wire inputs change
merely because cast behavior or pins change.

Completion means all four findings have observable closure and the recorded
conformance result honestly accounts for every assigned case. Return concrete
remaining gaps if any persist; do not replace this remediation handoff with
another request to approve the already approved implementation scope.
