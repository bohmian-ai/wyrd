---
id: TASK-004-R11
kind: remediation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 15
requirements: [REQ-006, REQ-009]
depends_on: [TASK-004-R10]
parent_task: TASK-004
remediates: [FIND-TASK-004-29]
---

# Preserve UTF-8 validation before view capacity refusal

An explicit-schema table conversion must refuse invalid input through the shared
SAFE cast. The fork also promises the C++ cast's refusal categories. For an
oversized FixedSizeBinary value containing invalid UTF-8, C++ returns Invalid
before considering string-view capacity; the current fork returns CapacityError.
Both refuse the input, so no altered table value lands, but the fork's public
conversion result differs from the approved contract.

## Subject and authority

- Approved spec revision 15, REQ-006's evaluation/refusal semantics. REQ-009's
  publication ownership and completion behavior remain unchanged.
- Wyrd candidate `ff137838838bdc2a80622c41654a5f32ae859d48`, production Arrow pin
  `2cbf7f09cd9702dc5261420d5aa67e202d4031f5`.
- Reviewed fork `ba5f9c27d4dccaf7e8fbcf88f023d06077ce3d9a`; its only changes
  after the production pin are comparison tests.
- Reference Arrow C++ / PyArrow 24.0.0, C++
  `31b4b6c0a0a7e7c117312d285541a21446675ec6`.
- Original [TASK-004](../../tasks/TASK-004-experiment-recording-sdks.md),
  [R10](../task-004-r9-full-cast-audit-95cf6fc-20261125/TASK-004-R10-close-full-cast-audit-findings.md),
  [validated finding](findings-validation.md), and
  [executed diagnostic](execution-evidence.md#focused-refusal-order-diagnostic).

## Diagnosed gap and correction boundary

FIND-TASK-004-29: `arrow-cast/src/cast/mod.rs:2159–2173` routes
FixedSizeBinary→Utf8View through BinaryView. Its capacity refusal occurs before
the UTF-8 validation that C++ performs first. The existing conversion-only string
and capacity owners (`mod.rs:3648–3684`) must preserve that reference order.

Correct the shared owner, keeping the existing dispatcher and sound string
construction. Preserve legacy `cast`/`CastOptions`, conversion flags, null and
slice semantics, existing BinaryView capacity behavior, all seven approved
exception categories, and Wyrd's single SAFE call and stable invalid-input code.
Do not add an exception, new public error variant, second dispatcher, SDK cast,
Bifrost type, unsafe constructor bypass, benchmark, or whole-output copy.
Leave helper signatures and control flow to implementation.

## Closure scenarios and evidence

1. **Combined failure preserves reference precedence.** Before production edits,
   add permanent identical-input cases beside the existing ErrorCategories
   capacity fixtures. Use valid FixedSizeBinary array structure, width `1<<20`,
   length 2049, no nulls, and first byte `0xff`; obtain the remaining buffer from
   a sparse read-only mapping without populating 2 GiB. SAFE→Utf8View must refuse
   Invalid, matching C++; the same input→BinaryView must retain CapacityError.
   The existing all-zero capacity case must continue to refuse CapacityError.
   Preserve normal-size invalid-byte/null controls and the existing option
   behavior. Record the behavioral RED and GREEN; do not classify this case as
   an approved exception.

   Evidence: **PASS**, test-first.
   - Cases: `arrow-pyarrow-testing/tests/cast_reference/corpus.py`,
     `error_categories`, after the all-zero capacity fixtures. They are
     ErrorCategories#16 (BinaryView), #17 (Utf8View, SAFE) and #18 (Utf8View,
     UNSAFE control: C++ skips validation, so both refuse CapacityError). The
     input is a sparse 2 GiB read-only mapping whose only written byte is the
     leading `0xff`. None are approved exceptions.
   - RED: the comparator, run before the production edit, failed with
     `1 of 55009 executions disagree`. The disagreeing case was #17 →
     Utf8View, "refused as ArrowCapacityError (Offset overflow error:
     2147483648), reference as Invalid: Invalid UTF8 payload". #16 agreed on
     CapacityError.
   - Fix: `arrow-cast/src/cast/mod.rs`, the conversion-only
     `(FixedSizeBinary, Utf8 | LargeUtf8 | Utf8View)` arm. When
     `conversion_fixed_size_binary_capacity` refuses a view, and invalid UTF-8
     is not allowed, the existing `refuse_invalid_utf8` (`string.rs`, now
     `pub(crate)`) runs first. It runs only on that refusal path, so a
     normal-size cast still validates once, with no copy and no unsafe code.
     The dispatcher, the BinaryView path, legacy `cast` and the Utf8/LargeUtf8
     targets are unchanged. Utf8 already refuses Invalid in both orders.
   - GREEN: 55,010 executions with 0 disagreeing; #16 and #18 are
     CapacityError on both sides, and #17 is Invalid on both. 137 differences
     are approved, unchanged. The existing all-zero capacity cases (#10–#15)
     are still CapacityError, and the normal-size invalid-byte and null
     controls still agree.
   - Fork `arrow-cast --all-features`: 429 unit and 15 doc tests pass;
     clippy `-D warnings` is clean, and `fmt --check` and `git diff --check`
     are clean.

2. **Integrate without reopening closed findings.** Publish the corrected fork
   through the existing ordinary-push workflow. Repin Wyrd's Arrow family,
   Cargo.lock and workspace-hack together, retaining one family. Run the full
   reference comparator with agreements and approved differences counted
   separately, the fork's arrow-cast suite, the exact shared SAFE test, and the
   three focused publication journeys after rebuilding affected natives. Run
   affected format/lint and dependency/workspace-hack checks. Record exact
   commits, selectors, counts and platform limits. Carry forward historical TDD
   disclosures; do not recreate historical RED or rerun unrelated full suites.

   Evidence: **PASS**.
   - Fork commit `71df385e7ca6d85230e8992d5c16c1496796823d` was pushed to
     `bohmian/wyrd-production` with an ordinary push (`ba5f9c2..71df385`).
   - Wyrd's 20 Arrow-family pins in `Cargo.toml`, `Cargo.lock` and
     `crates/shared/workspace-hack/Cargo.toml` all moved from `2cbf7f0` to
     `71df385`, so the family stays single; `cargo metadata --locked`
     resolves.
   - The exact SAFE selector passes (1 passed), and so do `check:deps`,
     `check:workspace-hack` ("no operations to perform"), `cargo fmt --check`
     and `mise run lints`.
   - After `py:setup`, `ts:build` and `ts:build:testing`, all three focused
     publication journeys pass (1 passed each) on Python, Rust and TypeScript.
   - Historical TDD disclosures from R9 and R10 carry forward unchanged.
   - Linux x86_64 only.

## Runners

Use the existing ErrorCategories registry and comparator; the diagnostic's exact
reproduction is in [the recursive report](task-review-recursive.md#exact-diagnostic-commands).
The permanent regression stays in the existing corpus, with no separate harness.

```sh
CAST_REFERENCE_REPORT=/tmp/wyrd-r11-cast-reference.txt mise exec -- /home/thorrester/.cache/arrow-cast-reference/run.sh
mise exec -- bash -c 'cd /home/thorrester/Documents/GitHub/arrow-rs-cast-policy && cargo +1.98.1 test -p arrow-cast --all-features'
mise exec -- cargo nextest run --locked -p wyrd-client --lib -E 'test(=experiments::table::tests::a_cast_follows_the_arrow_cpp_safe_cast)'
mise run check:deps
mise run check:workspace-hack
```

Rebuild Python/Node natives through `py:setup`, `ts:build`, and
`ts:build:testing`. Run these existing publication journeys through repository
Postgres. Python asserts decimal/NaN conversion and Bifrost readback; Rust and
TypeScript retain complete/empty/multi-batch output and completion/failure
assertions. A refused cast must not become a successful complete publication.
These refresh the shared conversion's delivery seam; they do not duplicate the
fork-only oversized Utf8View representation in a Bifrost schema.

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_experiment_tracking.py::test_a_trial_publishes_outputs_and_links_cards'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=experiment_tracking::a_trial_publishes_outputs_and_links_cards)'"
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/experiment-tracking.test.ts -t "^a trial publishes outputs and links Cards$"'
```

Run Cargo-backed commands sequentially. No broad aggregate gate or benchmark is
part of this remediation. Review this bounded correction against the immutable
candidate; do not restart the operation-wide audit absent a concrete affected gap.
