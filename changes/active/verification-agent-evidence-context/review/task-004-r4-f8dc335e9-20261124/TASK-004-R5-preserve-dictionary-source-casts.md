---
id: TASK-004-R5
kind: remediation
status: ready
spec: SPEC-verification-agent-evidence-context
spec_revision: 11
requirements: [REQ-006, REQ-009]
depends_on: [TASK-004-R4]
parent_task: TASK-004
remediates: [FIND-TASK-004-10]
---

# Enforce numeric cast policy at the Arrow kernel owner

A scientist must get an invalid-input error when an explicit integer schema
would discard a fractional measurement, whether the source is scalar, nested
or dictionary encoded. Exact values, nulls and negative zero must continue to
work. Remove Wyrd's independent post-cast conversion traversal and enforce the
policy in the managed Arrow Rust fork's existing conversion operation.

This revision supersedes this task's earlier instruction to extend the Wyrd
checker with another dictionary case. The maintainer rejected symptom guards,
approved the root-cause direction and asked for this packet revision on
2026-11-24. Implementation and ordinary non-force pushes of the Arrow fork's
wyrd-production branch are authorized; no repeated push approval is required.
This planning turn does not implement or push.

## Authority, subject and existing owners

- Approved spec revision 11 REQ-006 supported explicit-schema conversion/refusal
  preservation; REQ-009 preserves accepted-prefix completion fencing. No new
  conversion family or universal lossless/PyArrow-parity promise is introduced.
- Original [TASK-004](../../tasks/TASK-004-experiment-recording-sdks.md),
  [reviewed R4](../task-004-r3-9c2a71e48-20261124/TASK-004-R4-preserve-nested-schema-casts.md),
  and [validated FIND-TASK-004-10](findings-validation.md).
- Latest rejected Wyrd candidate:
  `f8dc335e953bb3cd23cda1d1f98d913d92d32f1c`.
- Finalized [root-cause diagnosis and agreed design](../../design/schema-cast-root-cause.md).
- Currently pinned Arrow revision:
  `cc90137cae3ce946a77eff045df4440a800e02ae`.
- Fork checkout `/home/thorrester/Documents/GitHub/arrow-rs`, managed remote
  `bohmian` = `https://github.com/bohmian-ai/arrow-rs.git`, branch
  `wyrd-production`. Inspect its current contribution guidance and any local
  AGENTS before work. Do not modify Apache's `origin` branch or another worktree.

Root cause: former Python table.cast(schema) refused fractional conversion.
Rust CastOptions.safe controls error versus null on failed conversion, but its
ordinary numeric kernel considers truncation successful. Wyrd's subsequent
cast_column/truncates tree duplicates Arrow dispatch and permits unmatched
shapes to pass. Numeric policy therefore belongs inside Arrow's existing
conversion, before information is discarded. The missing dictionary branch is
one manifestation, not the correction boundary.

## Implementation flow

### 1. Work on the authorized production fork branch

Refresh the bohmian remote and use a clean checkout/worktree of its
wyrd-production branch. At planning, local production
`d0c75b582fd4d4478b7bac2988b585ada4a3efd8` is three commits behind the
remote-tracking production/current Wyrd pin `cc90137cae3ce946a77eff045df4440a800e02ae`.
Fast-forward before editing; do not start the release revision from that stale
local tip. Revalidate refs and preserve all existing pinned IPC/compression and
Parquet work. Record the fork base SHA and ancestry of the selected revision.

Commit the verified fork correction with the configured local identity and push
normally to `bohmian/wyrd-production` (`git push bohmian HEAD:wyrd-production`
from its checkout). No force push, reset of others' work, upstream publication or
unrelated branch update. A concurrent remote advance is resolved by preserving
that work and rechecking affected results. Keep Wyrd integration on its current
change branch/worktree; the production-branch instruction concerns Arrow. No
Wyrd repository push is implied by the fork-specific instruction.

### 2. Extend one existing Arrow cast implementation compatibly

Owners are arrow-cast's cast/mod.rs numeric conversion and cast/decimal.rs
integer conversion, plus their existing recursive callers. Reuse the current
array kernels, checked numeric/range conversion, validity handling and error
types. Do not port C++, create a conversion library or implement another dtype
or container dispatcher.

The policy is specifically **allow versus reject fractional truncation when a
floating or decimal value is converted to integer**. It is not bitwise identity,
complete precision preservation, a new time-cast policy or a new wire type.

Preserve the public CastOptions struct's existing fields and existing cast entry
signatures. Adding a public field would break exhaustive literals such as
DataFusion's DEFAULT_CAST_OPTIONS. Provide a narrow source-compatible strict
entry point that delegates to the **same** internal dispatcher and kernels;
legacy entry points select today's permissive policy. Thread the strict policy
through the existing recursive cast operation rather than allowing a child call
to reset it by re-entering the legacy public entry. The exact entry name and
internal context/signatures are private implementation decisions. One policy
entry does not justify a trait hierarchy, plugin mechanism or second match tree.

For floating→integer, determine integrality before discarding the fraction;
negative zero is integral. Retain existing finite/range checks and supported
numeric widths, without converting wide integers through float as validation.
For decimal→integer, detect a nonzero remainder before positive-scale division;
retain checked scaling/range behavior for zero/negative scales. Use exact
integer/decimal arithmetic, not a float round trip. Reuse the conversion loop
so no whole-column cast-back, subtraction or comparison arrays are required.

Keep `safe` orthogonal: it retains the existing null-versus-error choice for a
conversion now deemed invalid. Legacy callers retain current semantics; Wyrd
selects strict fractional refusal with `safe: false` to return errors. Preserve
null propagation and existing container/field-matching behavior. List, Struct,
Map and Dictionary casts forward the same policy to the primitive values they
actually convert. Check relevant wrappers and recursive call sites; do not
match source/output child counts in a separate validation walk. Do not add
support for otherwise unsupported source/target conversions.

### 3. Publish and integrate one coherent dependency revision

After fork-focused tests and checks pass, publish the immutable fork commit on
the authorized branch and record its SHA. Update Wyrd's existing Cargo.toml
Arrow/Parquet/Variant patch revision group consistently and regenerate Cargo.lock
using the repository's mise-managed tooling. Do not change dependency families,
versions or unrelated fork pins, or leave different revisions of the Arrow
family in the graph. Use the published git revision for final integration proof,
not an undocumented path override.

Shared `wyrd-client/src/experiments/table.rs::cast_batch` calls the new strict
Arrow entry through the existing Arrow re-export, retains schema/name/nullability
validation and same-schema buffer sharing, and maps Arrow failures to the
existing experiment invalid-input error. No new direct dependency below the
existing tier's re-export is needed. All SDKs continue using the shared operation.

Delete Wyrd's `truncates` function, cast-back/subtraction/comparison material,
Struct pairing and generic child-shape checks, now-unused imports/helpers, and
obsolete production calls. Retain useful behavioral tests; rewrite tests bound
to removed private helpers around the real shared operation. Do not leave a
fallback guard, Python cast, SDK copy or renamed validation walker.

Rebuild native consumers through existing py:setup and TS build/testing tasks
before final journeys, and verify they link the new revision. If a published
fork revision needs correction during consumer verification, fix forward, push
the new verified revision normally and repin/recheck before claiming completion.

## Ordered acceptance and implementation evidence

Use these entries as the evidence record. Extend existing Arrow cast cases and
Wyrd cast/publication cases; do not create a parallel conformance harness. Record
real assertion locations, exact focused selectors, expected RED, GREEN and
limits in place. API scaffolding/compilation errors are not behavioral RED;
observe an incorrect conversion/refusal before writing the policy correction.

1. **Primitive policy and compatibility** — FIND-10, REQ-006 and the approved
   default-preservation decision. In Arrow's existing numeric/decimal cast test
   owners, strict float/decimal→integer refuses fractions while exact integral
   values and -0.0 succeed. Cover currently supported float/integer widths,
   signed/unsigned boundaries, decimal positive/zero/negative scale, nulls,
   NaN/infinity and existing overflow behavior. The strict policy plus safe:false
   errors; safe:true retains null-on-invalid behavior. Existing permissive
   entry/default cases remain unchanged. First drive strict 1.5 refusal against
   the pre-policy behavior, then relevant decimal and validity/error variants.
   No new rounding/conversion mode beyond this policy.

   **Evidence (PASS).** Fork base `cc90137` (local `wyrd-production`
   fast-forwarded from `d0c75b5` in new worktree
   `/home/thorrester/Documents/GitHub/arrow-rs-cast-policy`). The new public
   `arrow_cast::cast_without_fractional_truncation` and the unchanged
   `cast_with_options` both call the one dispatcher `cast_with_context`, which
   carries a crate-private `CastContext` (the caller's `&CastOptions` plus
   `refuse_fractions`; it derefs to `CastOptions`, so leaf helpers are
   unchanged). `CastOptions`, `cast` and `cast_with_options` keep their
   signatures and permissive behavior. Float→integer goes through
   `cast_numeric_arrays` → `integral_numeric_cast` (finite with nonzero
   `fract()` after exact widening to f64 fails; -0.0, NaN, infinities and
   range use `num_cast` as before). Decimal→integer checks
   `mod_wrapping(div) != 0` before division at positive scale
   (`cast/decimal.rs::cast_decimal_to_integer`). `safe` still selects NULL
   or error.
   - `cast::tests::test_cast_float_to_integer_without_fractional_truncation`
     covers: strict 1.5 errors while legacy gives [1]; safe:true gives
     [null, 2, null]; -0.0/3/null/-4 are exact; F16/F32/F64 × all eight
     integer widths refuse 2.5 and match legacy on 2.0; Int8 -128/127 and
     UInt8 0/255 bounds; 256, -1, NaN and ±inf error and give nulls as legacy
     does. RED: `mod.rs:7917` "unwrap_err() on an Ok value:
     PrimitiveArray<Int64> [1]". Before that, the entry point was wired with
     the policy unapplied, which was scaffolding only. GREEN 1/1.
   - `cast::tests::test_cast_decimal_to_integer_without_fractional_truncation`
     covers: 1.50 errors while legacy gives [1]; safe nulls -1.50 and keeps
     -2.00, 0 and null; scale 0 and scale -1 are exact; out-of-range 256.00 to
     UInt8 errors and gives null; Decimal32/64/128/256 2.50 is refused for
     Int32/UInt64. RED (after the float fix): `mod.rs:8085` "Ok value …
     [1]". GREEN 1/1.
   - Selectors: `cargo +1.98.1 test --locked -p arrow-cast --all-features
     --lib -- --exact <name>` from the fork worktree. The crate lane passes
     425 + 15 tests, so the existing default-policy assertions are unchanged.
2. **One policy survives real recursive dispatch** — FIND-10, REQ-006. Reuse
   Arrow's existing List/Struct/Map/Dictionary cases for fractional refusal and
   exact/null/zero success under strict policy; preserve legacy outcomes. Include
   sliced input and reordered Struct fields so forwarding follows the actual
   existing conversion paths. Dictionary tests exercise values and indices via
   the real dictionary cast, not a hand-built post-cast comparison. Test relevant
   dictionary-value cases against the same reference semantics, including unused
   values where Arrow/PyArrow evaluate the dictionary before selecting keys.
   Source review verifies no strict context is dropped on recursive re-entry.

   **Evidence (PASS; TDD violated for forwarding).** Every recursive call in
   `cast/mod.rs`, `list.rs`, `dictionary.rs`, `map.rs`, `run_array.rs`
   and `union.rs` now calls `cast_with_context` with the same context.
   Public `union_extract_by_type` wraps the context-taking
   `union_extract_with_context`. A sweep of non-test `arrow-cast/src/cast`
   finds no `cast_with_options(`, `cast(` or new `CastOptions` built inside
   the dispatcher; the only remaining uses are the public entry points.
   - `cast::tests::test_cast_nested_float_to_integer_without_fractional_truncation`
     covers:
     - List, LargeList and FixedSizeList 1.5 refused, with legacy List giving
       [[1]].
     - A sliced list `[[2.0,-0.0], null, [null]]` converts with nulls kept.
     - A slice hiding 2.5 is still refused, as legacy checks hidden values.
     - A reordered struct (`{x: f64, name}` → `{name, x: i64}`, by name)
       refuses 1.5, and `[4.0, null]` gives `[4, null]` in target order.
     - Map value 1.5 refused and -0.0 → 0.
     - Dictionary → Int64 and → Dictionary<Int8, Int64> refuse a used 1.5,
       with legacy giving [1, 2].
     - Dictionary keys `[1, null, 0]` over `[-0.0, 2.0]` give
       `[2, null, 0]`.
     - An unused 1.5 dictionary value is refused, because Arrow's existing
       `unpack_dictionary` casts values before `take`.

     The test passed on its first run, because forwarding was threaded in the
     scaffolding before this test existed. That is a **TDD process
     violation** for this entry.
   - Assertion strength (mutation, not TDD): forwarding was dropped one site
     at a time, each mutation reverted afterward. The list mutation failed at
     `mod.rs:12888`, the struct-by-name mutation at `:12946`, the map
     mutation at `:12973` and the dictionary-unpack mutation at `:12984`.
   - **Reference divergence, decision needed.** PyArrow 24.0.0 accepts a
     dictionary whose only fractional value is unused
     (`indices [1]` over `[1.5, 2.0]` → `[2]`). It also accepts a sliced
     list whose hidden values are fractional. Arrow Rust strict refuses both,
     following its existing evaluate-then-select dispatch. This task's premise
     "where Arrow/PyArrow evaluate the dictionary before selecting keys" holds
     for Arrow Rust but not for PyArrow. Kept as a conservative refusal: no
     value is silently altered. Matching PyArrow would need
     take-then-cast/slice-then-cast under the strict policy. That is a
     maintainer choice, not made here.
3. **Actual Wyrd selection and public results** — FIND-10, REQ-006/009. Extend
   the existing shared cast test and Python publication/partial-cast journey.
   Compare the agreed float/decimal→integer cases with a pinned, recorded
   PyArrow safe-cast version: same source/target, same values/nulls on success,
   refusal on invalid input; error text need not match. Include scalar, nested
   and dictionary sources under a supported plain target, exact/null/-0.0 cases,
   and accepted first batch followed by fractional refusal. Refused values must
   not land; the prefix remains exactly once, end is refused and status remains
   running. The published fork revision must actually be selected by the client.
   Existing Rust and TS publication journeys retain prior behavior. No new TS
   explicit-schema option or language-specific policy is introduced.

   **Evidence (PASS).** `cast_batch` calls
   `arrow::compute::cast_without_fractional_truncation` through the existing
   `arrow` re-export, with `safe: false`. It maps errors to
   `WYRD_EXPERIMENT_422_INVALID_INPUT`, naming the column. Same-schema
   buffer sharing, `cast_schema` name checks and `RecordBatch::try_new`
   nullability checks are unchanged.
   - Shared cast test `a_cast_refuses_fractional_truncation` adds a Decimal128
     1.50 refusal, Decimal 2.00/null → [2, null], a dictionary-encoded 1.5
     refusal, and dictionary keys `[1, null, 0]` over `[-0.0, 2.0]` →
     `[2, null, 0]`. RED (R4 code, old pin): `table.rs:638` "an encoded 1.5
     is refused: … PrimitiveArray<Int64> [1]". GREEN 1/1; experiments lane
     22/22.
   - Python journey, reference PyArrow **24.0.0**:
     - Each refusal case first asserts `table.cast(schema)` raises
       `pa.ArrowInvalid`, then that `log_table` returns `INVALID`. The
       cases are scalar, list, struct, decimal 1.50 and dictionary 1.5.
     - Each exact case reads back from Bifrost with the target type, equal to
       `table.cast(schema)`. The cases are scalar `[2.0, None, -0.0]`,
       list, struct, decimal `[2.00, None]` and dictionary
       `[2.0, None, -0.0]`.
     - The partial loop adds a dictionary case: an accepted `[3.0]` chunk
       and a refused `[3.5]` chunk leave exactly `[3]`, `end` is
       `INVALID`, and status stays `running`.
     - RED with the R4 wheel: `test_experiment_tracking.py:495` "DID NOT
       RAISE" for `name = 'encoded'`.
     - GREEN after `mise run py:setup` against the new lock: 1 passed. A
       typecheck fix renamed the dict to `cast_outputs`, and the journey was
       rerun: 1 passed.
   - Rust journey 1/1. TS journey after `mise run ts:build:testing`: 1 passed
     (9 skipped by `-t`). No TS option was added.
4. **Deletion and connected compatibility** — FIND-10, shared-owner authority.
   Sweep final source, diff, callers and imports: one Arrow conversion dispatcher,
   no Wyrd post-cast traversal or full-array round trips, no SDK fallback. Existing
   CastOptions literals/API and legacy cast semantics still compile and pass in
   consumers, including existing DataFusion use. Cargo manifests/lock resolve one
   verified fork revision. Retain prior queue, blocking and cancellation proof;
   do not reopen their mechanisms. Record applicable platform execution and any
   unavailable lanes honestly, without claiming portability testing from source
   inspection alone.

   **Evidence (PASS).** Deleted from `table.rs`: `cast_column`,
   `truncates`, the cast-back/`sub`/`neq` arrays, the struct pairing and
   the child-shape walk, along with the `Int8Array`, `Scalar`,
   `make_array`, `neq`, `sub`, `ArrowError` and `cast_with_options`
   imports. `rg "cast_with_options|truncat"` over
   `crates/shared/wyrd-client` and `sdks` finds no cast validation outside
   `cast_batch` and no SDK fallback.
   - Pins: all 20 `bohmian-ai/arrow-rs` patch entries in `Cargo.toml` →
     `ede787d7bf407ab4083e656e2859e3154c9bcf1c`. The first `cargo update`
     left the old rev alive through the hakari `workspace-hack`, which
     produced two Arrow families. `cargo hakari generate` regenerated it
     (a generated file), and `Cargo.lock` now holds 0 references to
     `cc90137`. `mise run check:workspace-hack` passes.
   - The legacy API compiles in consumers: `mise run lints` (workspace
     clippy, including the DataFusion/Iceberg forks over the patched Arrow)
     passes, and `mise run fmt` makes no change. `check:deps` exits 0,
     along with `ts:napi:check`, `ts:pack:check` and
     `check:py-wheel-no-testing`.
   - Fork checks: `cargo +1.98.1 clippy --locked -p arrow-cast --all-targets
     --all-features -- -D warnings` and `cargo +1.98.1 fmt --all -- --check`
     both pass. These deviate from the task's `mise exec` commands: `mise
     exec` selects Wyrd's rustc 1.99.0, whose clippy fails on pre-existing
     `arrow-data/src/data.rs:1223` (match_same_arms). The fork pins 1.98.1 in
     `rust-toolchain.toml`. fmt also flagged pre-existing drift in
     `parquet/src/compression.rs` from the base commit, now fixed by a
     separate formatting commit.
   - Platform: run on Linux x86_64 only. macOS arm64 and Linux arm64 were not
     executed. The change is portable Rust without `cfg` gating.
   - Queue, blocking, cancellation, budget and frame code are untouched.

**Source identities.**
- Fork `bohmian/wyrd-production` was fast-forwarded `cc90137..ede787d` by
  ordinary push. The commits are `c7c6e7e` (policy) and `ede787d` (format).
- Wyrd `change/verdict-response-mapping`: `ad70fc3e3` (pin, strict
  selection, deletion, shared test) and `0b29b08c8` (Python journey).

**TDD:** VIOLATED for entry 2's recursive forwarding (implemented before its
test, as recorded above). Entries 1 and 3 followed observed RED. Entry 4 is
structural and proven by source/diff inspection.

The reference comparison is limited to the numeric refusal behavior agreed
here; it is not a promise to reproduce every PyArrow time/string/precision cast.
Source inspection demonstrates removal of extra full-array validation passes;
no throughput improvement is claimed without measurement. No benchmark is
required or authorized by this task.

## Existing runners and affected checks

The Arrow checkout has Cargo contribution/CI commands rather than mise tasks.
Run through the Wyrd-managed toolchain, targeting the selected production
worktree's manifest. Substitute its real absolute path if using an isolated
worktree. Existing Arrow CI's focused crate lane is:

```sh
mise exec -- cargo test --manifest-path /home/thorrester/Documents/GitHub/arrow-rs/Cargo.toml --locked -p arrow-cast --all-features
mise exec -- cargo clippy --manifest-path /home/thorrester/Documents/GitHub/arrow-rs/Cargo.toml --locked -p arrow-cast --all-targets --all-features -- -D warnings
mise exec -- cargo fmt --manifest-path /home/thorrester/Documents/GitHub/arrow-rs/Cargo.toml --all -- --check
```

Choose/extend actual existing test cases before implementation and record their
exact focused Cargo selectors before RED; the crate lane does not substitute
for focused execution of named cases. Do not invent future test names here.
Preserve existing tests rather than replacing their default-policy assertions.

Existing Wyrd cast selector and experiment owner lane:

```sh
mise exec -- cargo nextest run --locked -p wyrd-client --features internal --lib -E 'test(=experiments::table::tests::a_cast_refuses_fractional_truncation)'
mise exec -- cargo nextest run --locked -p wyrd-client --features internal --lib -E 'test(/^experiments::/)'
```

Existing publication journeys:

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_experiment_tracking.py::test_a_trial_publishes_outputs_and_links_cards'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=experiment_tracking::a_trial_publishes_outputs_and_links_cards)'"
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/experiment-tracking.test.ts -t "^a trial publishes outputs and links Cards$"'
```

Run Wyrd fmt/lints and check:deps because the dependency pin changes, affected
Python/TS formatting/lints/typechecks, ts:napi:check, ts:pack:check and
check:py-wheel-no-testing. Native setup/build is through the existing owning
tasks. Check/rebuild affected Arrow public re-exports and DataFusion consumers
through Wyrd's existing compile/lint lanes; do not waive compatibility by
editing dependency boundary checks. Run codegen only if its owning input changes
or an applicable required gate demands it. No new wire/schema is planned.
Cargo-backed operations are sequential; use repository-managed journey services.

## Completion and preserved boundaries

Return the fork base/branch, published SHA/push result, Wyrd integration SHA or
working diff identity, coherent dependency resolution, actual native rebuilds,
focused RED/GREEN and final checks, reference PyArrow version, deletion sweep,
platform limits and separate TDD/behavioral results. Preserve historical TDD
violations; later evidence does not rewrite earlier rounds. No review is started
automatically, and no unrelated merge/release/upstream PR is authorized.

This is the next bounded root-cause correction for existing FIND-10. It does not
add a C++ runtime/FFI bridge, conversion engine, dependency family, allocator,
frame/budget change, Bifrost protocol, SDK schema option or whole-call atomicity.

Independent comprehension pass: PASS. The agreed kernel policy, source/default
compatibility, recursive forwarding, deletion, published dependency integration,
existing proof owners and production-branch push authority are complete. This
was a read-only packet check, not production verification.
