---
id: TASK-004-R4
kind: remediation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 11
requirements: [REQ-006, REQ-009]
depends_on: [TASK-004-R3]
parent_task: TASK-004
remediates: [FIND-TASK-004-10]
---

# Preserve supported explicit-schema casts at nested numeric leaves

A scientist must not receive a finished Run after an explicit schema silently
changes a nested measurement from 1.5 to 1. A legitimate integer conversion,
including -0.0 to zero, must remain usable. Complete the existing shared Rust
cast correction; do not reopen queue preparation or introduce an SDK validator.

## Subject, diagnosis and authority

- Approved spec revision 11 REQ-006 supported native table values and explicit
  schema behavior; REQ-009 preserves accepted-prefix completion fencing.
- Original [TASK-004](../../tasks/TASK-004-experiment-recording-sdks.md).
- Reviewed [R3](../task-004-r2-67861a593-20261124/TASK-004-R3-complete-shared-table-preparation.md),
  closure item 3, explicitly requires refusing fractional truncation while
  retaining legitimate conversions. Its other corrections carry forward.
- Review base `67861a593376a481ff10e64ac16a2ce9000ebdee`; candidate
  `9c2a71e48c69a2d10221e52e6ebbef097101e95d`.
- Validated stable finding [FIND-TASK-004-10](findings-validation.md), supported
  by public Python Run→Bifrost readback and the pinned fork's cast source.

`wyrd-client/src/experiments/table.rs::cast_column` checks only top-level scalar
float/decimal→integer types. Supported List/Struct casts delegate their leaves
to the ordinary Arrow cast kernel and bypass that check. List [1.5] is stored
as [1], and Struct {x: 1.5} as {x: 1}; both Runs finish. Baseline PyArrow refuses
both. The added scalar round-trip comparison uses floating totalOrder, so -0.0
and returned +0.0 compare different and the candidate refuses a baseline-valid
conversion to integer zero. These are one incomplete correction boundary.

## Required correction at the existing owner

Finish conversion/refusal handling in shared `cast_batch`/`cast_column`, using
the installed Arrow operations and existing supported schema structure. Apply
the existing fractional-truncation refusal to numeric leaves of supported
nested inputs rather than only outer scalar columns. Retain legitimate numeric
conversions, including signed-zero equivalence for conversion to integer.
Preserve nulls, field names/order, valid exact conversions and existing error
mapping. Do not replace that bounded behavior with a new universal round-trip
identity or bitwise-equality promise.

Rust, Python and TypeScript continue consuming the same shared operation. No
Python-side cast, SDK-local dtype tree, language delivery loop, new schema
option, Arrow fork edit or separate conversion engine. Reuse the existing
conversion owner; helper signatures and kernel selection are implementation
choices. Keep accepted-prefix fencing if a later source batch is refused.

## Observable closure and existing proof owners

Extend existing cases/fixtures, not another suite. Record RED/GREEN and final
commands/results under these two entries.

1. **Nested fractional truncation is refused** — FIND-TASK-004-10, REQ-006;
   preserve REQ-009. Extend the existing shared cast test and Python publication
   journey with List [1.5]→List<Int64> and Struct {x: 1.5}→Struct<x: Int64>.
   Both return the existing experiment invalid-input error and publish no
   altered value. Include an exact nested conversion/null result to ensure
   validation does not simply refuse all nested casts. Reuse the existing
   partial-cast journey to demonstrate that a later nested refusal after an
   accepted prefix leaves that prefix exactly once and cannot finish the Run.
   These cases should expose the current top-level-only check before the fix.

   **Evidence (PASS).** Fix: `table.rs::truncates`, called by `cast_column`,
   walks struct children (paired the way the fork's `cast_struct_to_struct`
   pairs them: by name when every target name exists, else in order) and
   single-child nested data (List/LargeList/FixedSizeList/Map). It applies the
   existing cast-back check at each floating/decimal→integer leaf. The old
   top-level-only `distinct` check is removed. No SDK copy exists (`rg`
   over `crates/shared/wyrd-client` and `sdks` finds `cast_with_options`
   and the truncation refusal only in `table.rs`).
   - Shared cast test `a_cast_refuses_fractional_truncation`: List [1.5] and
     Struct {x: 1.5} are refused with `WYRD_EXPERIMENT_422_INVALID_INPUT`.
     Exact List [[2.0], null, [-0.0]] converts to [[2], null, [0]], and Struct
     {x: 4.0 | null, label} converts to {x: 4 | null} with field order kept.
     RED (with the zero case removed so the nested case ran first): panicked at
     `table.rs:500`, "a listed fraction is refused", because the cast returned a
     `List<Int64>` batch. The struct refusal comes after the list refusal, so
     it was not observed RED on its own. GREEN: 1/1 with the shared cast selector.
   - Python publication journey, cast section: List and Struct 1.5 refusals
     return `INVALID`. Exact list/struct conversions with nulls read back from
     Bifrost. The partial-cast loop now also runs a nested case: [[3.0]] then
     [[3.5]] leaves exactly [[3]], `end` is refused with `INVALID`, and the Run
     stays `running`. RED (wheel built from the pre-fix `table.rs`):
     `test_experiment_tracking.py:490` "DID NOT RAISE" for List [1.5]. An
     earlier RED attempt reused output name `values` for a list schema and got
     `WYRD_VALA_409_BIFROST_FINGERPRINT_MISMATCH`. That was a test defect; each
     schema now has its own output name. GREEN after `mise run py:setup`:
     1 passed.
   - Rust publication journey: retained, 1/1 passed.
2. **Valid zero conversion remains accepted** — FIND-TASK-004-10, REQ-006 and
   R3's legitimate-conversion preservation. Extend the same cast/publication
   cases with float -0.0 under integer schema. The call succeeds and reads back
   integer zero. Keep scalar fractional refusal, exact [2.0, null] conversion
   and nested null/order assertions green. This case should expose the current
   totalOrder-based false refusal before the fix.

   **Evidence (PASS).** At each leaf the cast-back value is subtracted from the
   input (`numeric::sub`), and `neq` against zero counts only non-null
   differences. `+0.0 - (-0.0) = +0.0`, so -0.0 is exact. This keeps the
   bounded truncation rule; there is no identity or bitwise promise.
   - Shared cast test: -0.0 under Int64 converts to [0]. RED: panicked at
     `table.rs:474`, "-0.0 converts: ExperimentInvalidInput … would truncate".
     GREEN: 1/1.
   - Python journey: `[2.0, None, -0.0]` reads back `[None, 0, 2]`, and a
     listed -0.0 reads back 0. Scalar 1.5 refusal, the exact [2.0, null]
     values and the scalar partial case stay green.
     The Python RED run stopped at the earlier nested assertion, so -0.0 was
     not observed RED through Python; the shared test above shows it.

**Commands and results (candidate `f8dc335e9`; fix `9ba598038`).** The
shared cast selector, Python journey and Rust journey commands above, run as
written. Also run, all pass: `mise exec -- cargo nextest run --locked -p
wyrd-client --features internal --lib -E 'test(/^experiments::/)'` (22/22),
`mise run fmt`, `mise run lints`, `cargo clippy -p wyrd-client --features
internal --all-targets -- -D warnings`, `mise run py:format`, `mise run
py:lints`, `mise run py:typecheck` and `git diff --check`. No manifest or
generated input changed, so `check:deps` and codegen were not run. TypeScript
has no explicit-schema option and is unchanged. Queue, budget, frame, runtime
and cancellation code is untouched, and R3's evidence is not edited.
**TDD:** PASS. Each production change followed its observed RED. The only
exceptions are the struct and Python -0.0 sub-cases noted above, which were
not observed RED on their own.

Use the existing shared cast selector:

```sh
mise exec -- cargo nextest run --locked -p wyrd-client --features internal --lib -E 'test(=experiments::table::tests::a_cast_refuses_fractional_truncation)'
```

Reuse the existing Python publication journey through its real consumer:

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_experiment_tracking.py::test_a_trial_publishes_outputs_and_links_cards'
```

Retain the existing Rust publication journey for affected shared behavior:

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=experiment_tracking::a_trial_publishes_outputs_and_links_cards)'"
```

Rebuild affected native consumers through the existing setup/build tasks before
journey execution. If implementation splits an existing case, record its real
focused selector before RED; no new test architecture is required. TypeScript
has no explicit-schema option; do not invent one to reproduce Python's API.
Run affected format/lint/type and boundary gates per AGENTS; codegen only if an
owning generated input actually changes. No benchmark or broad aggregate.

Repeat the source sweep narrowly around casts and consumers: one shared
conversion policy, no SDK copy of validation, no dead superseded check. Preserve
R3's source-backed queue/blocking/cancellation closure; this task is not another
review of unrelated original findings or a new memory design.

## Limits and handoff

No storage, wire-schema, allocator, frame ceiling, budget, runtime, cancellation
API or whole-call atomicity change. The accounting-boundary approval note in R3
is separate and must not be silently rewritten by this cast correction.
Historical TDD violations remain recorded; do not manufacture historical RED.
Return focused proof and source identities for maintainer-initiated review.
No commit, merge, push or implementation is authorized by this review artifact.
