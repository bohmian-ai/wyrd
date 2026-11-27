---
id: TASK-004-R8
kind: remediation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 13
requirements: [REQ-006, REQ-009]
depends_on: [TASK-004-R7]
parent_task: TASK-004
remediates: [FIND-TASK-004-14]
---

# Preserve extension identity and empty-cast evaluation

An Arrow caller casting extension values must get the reference result even
when those values are children of a list or the input is empty. The new field
entry handles the four translated extension groups, but loses extension context
when it delegates recursive children and empty inputs to storage conversion.
Finish that boundary in the existing Arrow owners, preserving Wyrd's verified
SAFE publication path and revision 13's approved invalid-UTF8 exception.

This is a correction within approved REQ-006, not a new specification decision.
No renewed approval is required. The four translated groups and FIND-12/13/15
are closed; do not restart those changes or unrelated TASK-004 discovery.

## Subject and validated diagnosis

- Wyrd starting candidate: `a534a77abac73fe75a49a718c2229d86a0d07971`.
- Arrow starting candidate: `a5c1d8aba0c74e5a316ed62646443afb374f5eb9`,
  `/home/thorrester/Documents/GitHub/arrow-rs-cast-policy`, published on
  `bohmian/wyrd-production`.
- Reference: Arrow C++ / PyArrow 24.0.0; C++ source commit
  `31b4b6c0a0a7e7c117312d285541a21446675ec6`.
- Approved spec revision 13 working blob:
  `f24867b62bab17da9432c74e2ea6dd2d3b42b389`.
- Original [TASK-004](../../tasks/TASK-004-experiment-recording-sdks.md),
  predecessor [R7](../task-004-r6-e6c0d31e7-20261124/TASK-004-R7-close-cpp-cast-findings.md),
  finalized [cast design](../../design/schema-cast-root-cause.md).
- Canonical diagnosis, exact paths, authority and independent confirmation:
  [FIND-TASK-004-14](findings-validation.md#find-task-004-14--incorrect--extension-context-is-lowered-before-recursive-dispatch-and-empty-evaluation).
  [Specialist report](task-review-arrow.md) and
  [execution evidence](execution-evidence.md) distinguish executed C++ outcomes
  from independently traced Rust results.

The common cause is lowering the field-aware operation to storage before
extension dispatch/evaluation is complete. At `cast/mod.rs:949–983`, the wrapper
checks only outer extension identity. List conversion at `cast/list.rs:279–291`
then forwards child DataType without the source/target extension Fields.
For empty Struct input and an extension target, the same wrapper reaches
ordinary storage registration at `cast/mod.rs:1128–1142`, which can refuse
before the extension operation's registered empty result is produced.

## Correction boundary and preserved behavior

Reuse the existing field-aware cast boundary, recursive conversion/context
owners, dispatcher and kernels. Preserve necessary field identity through the
demonstrated List child seam; inspect equivalent existing recursive handoffs
for the same loss and correct the common cause at its owner. Preserve extension
registration and empty evaluation before lowering to storage. Private helpers,
signatures and fixtures remain implementation choices.

Keep legacy `cast`, `cast_with_options`, `CastOptions` and their defaults
compatible. Ordinary unsupported empty DataType casts must remain refused.
Keep valid identical-extension/storage conversions and buffer sharing, the
four now-executed extension groups, numeric/time corrections and the truthful
96-exception UTF8 accounting. Counts may increase when new cases are added;
report actual agreements and approved differences separately.

Wyrd retains its one SAFE call, stable InvalidInput mapping, dictionary
selection, blocking preparation and existing publication/failure/cancellation
fences. No second dispatcher, post-cast metadata walker, whole-table copy,
production C++ bridge, SDK cast, new Bifrost type or SDK argument, runtime,
allocator, lifecycle redesign, benchmark or broader corpus search is required.

## Ordered closure scenarios and evidence

Add assertions, exact commands and observed RED/GREEN under these entries.
Run the new regressions before fixing their production owner. Preserve earlier
TDD violations; review source traces and later probes are not historical RED.

1. **Preserve recursive extension identity — FIND-14 / REQ-006.** Use the
   existing corpus tinyint (Int8) and smallint (Int16) identities. SAFE-cast a
   non-null ordinary List `[[0,1,3]]` with tinyint children to a List with
   smallint children through the field-aware entry. C++ refuses TypeError;
   current Rust bypasses the child identity check, widens storage and succeeds.
   Retain extension context at recursive dispatch so refusal matches C++.
   In the same comparison owner, cover identical-extension and extension-to-
   storage success with exact values/identity, plus the reference's empty-input
   outcome. Use the existing corpus/harness; test affected sibling recursion
   only where the shared correction reaches it. Do not expose new Wyrd types.

   Evidence (PASS):
   - Regressions: `ExtensionContext` registry in
     `arrow-pyarrow-testing/tests/cast_reference/corpus.py` (fork `7f75d5c`),
     compared by the existing harness on category, `ArrayData` and extension
     identity. Cases #0–#4: List/LargeList/FixedSizeList `[[0,1,3]]` of tinyint
     to smallint items, plus the empty variants; #6 identical extension; #7
     extension to storage; #8 widening; #9 int8 items to extension; #10
     FixedSizeList→List; #11/#12 struct field mismatch and identity; #13/#14 map
     values and map→list of struct. Sibling handoffs reached by the shared fix
     are covered: list↔large list, list/list view→fixed size list, fixed size
     list↔fixed size list, struct fields, map entries and map→list.
   - RED (before production change, same command as Focused verification,
     line 1): 68 MISMATCH, all `ExtensionContext`. #0/#2/#4/#10/#11/#13/#14:
     "reference refused with TypeError: Casting from
     'extension<tinyint<_Extension>>' to different extension type
     'extension<smallint<_Extension>>' not permitted", Rust succeeded.
   - Fix (fork `53ec40e`): `cast_field_with_context` in `cast/mod.rs` now
     holds the extension rule; the public `cast_field_with_conversion_options`
     and the recursive handoffs in `cast/list.rs` (`cast_list_values`,
     `cast_list`, `cast_list_to_fixed_size_list`,
     `cast_list_view_to_fixed_size_list`, `cast_list_view_to_list`),
     `cast/map.rs` (`cast_map_values`, `conversion_map_to_list`), the
     FixedSizeList arm and `conversion_struct_to_struct` pass source and
     target fields through it. Under `conversion: None` it is
     `cast_with_context` to the target type, so legacy `cast` is unchanged.
     List-view targets are not reached: Arrow C++ registers no cast to them.
   - GREEN: 0 MISMATCH, "96 of 51396 executions differ from Arrow C++ by an
     approved exception"; 51,300 agree. #0/#2/#4 `[array]`: reference
     TypeError, rust TypeError; `[slice[0:0]]` and empty #1/#3/#5: reference ok,
     rust ok; #6/#7/#12: reference ok, rust ok, with matching data and identity.

2. **Honor extension registration for empty inputs — FIND-14 / REQ-006.**
   SAFE-cast an empty `Struct<x:Int8>` array to smallint (Int16 storage).
   C++ succeeds with an empty smallint result; current Rust refuses
   NotYetImplemented because Struct→Int16 storage conversion is unregistered.
   Preserve the registered extension operation's evaluation order at the
   existing field boundary. Compare the empty result and identity, and retain
   negative controls: nonempty Struct→smallint and empty Struct→plain Int16
   must refuse NotImplemented as the reference does. Do not globally skip
   registration merely because an array is empty.

   Evidence (PASS):
   - Regressions (fork `7f75d5c`, `ExtensionContext`): #91 empty
     `struct<a: int8>` to smallint; #15 `[[1]]` Struct<x:Int8> to smallint;
     #16 and #92 Struct to plain Int16; plus every `REGISTRATION_TYPES`
     type and tinyint, empty, to smallint and to Int16, and empty and
     non-empty smallint to every `REGISTRATION_TYPES` type.
   - RED: #91 and 17 sibling empty-to-extension cases (date, time, timestamp,
     duration, interval, lists, list views, map, struct, unions, REE, fixed
     size binary): reference ok, Rust NotImplemented. Empty smallint to
     binary, temporal, interval, list, large list, fixed size list, map,
     struct and dictionary: reference ok, Rust NotImplemented.
   - Fix (fork `53ec40e`, `cast_field_with_context`): under the conversion
     policy an empty input returns an empty array of the target storage when
     the target field carries an extension type (C++ `CastToExtension` is
     registered for every input type) or when the source carries one and
     `cpp_registered(Null, to)` holds (C++ `AddCommonCasts` registers the
     null and extension inputs together). Otherwise the storage registration
     check runs, so empty input is not globally exempt.
   - GREEN, same run as entry 1: #91 reference ok, rust ok (empty smallint);
     #15 `[array]`/`[scalar[0]]` reference NotImplemented, rust
     NotImplemented; #16 and #92 reference NotImplemented, rust
     NotImplemented; empty smallint to null, list view, large list view,
     unions and REE: reference NotImplemented, rust NotImplemented.
   - `cargo test -p arrow-cast --all-features` (Focused verification, line 2):
     427 unit and 15 doctests pass. `cast::tests::extension_casts_reuse_storage`
     (line 3): PASS. Fork `cargo fmt --all -- --check`, `clippy -p arrow-cast
     --all-features --all-targets -D warnings` and the comparison harness
     `clippy --tests -D warnings`: clean.

3. **Integrate and preserve verified behavior — FIND-14 / REQ-006/009.**
   Retain ordinary published fork ancestry; the existing R6 entry-5 ordinary
   push authorization carries forward to `bohmian/wyrd-production`. Repin all
   existing Arrow/Parquet/Variant patches, Cargo.lock and generated
   workspace-hack together. Rebuild Python and Node natives before running
   the existing focused publication journeys. Record the final fork/Wyrd
   identities, resolved one-family checks, actual platform and truthful
   comparison totals. Preserve all previous closures and spec 13's exception.

   Evidence (PASS):
   - Fork: `a5c1d8a..53ec40e` (`7f75d5c`, `53ec40e`), ordinary push to
     `bohmian/wyrd-production` (`a5c1d8a..53ec40e`).
   - Wyrd: `520357872` repins `Cargo.toml` (20), `Cargo.lock` (20) and
     `crates/shared/workspace-hack/Cargo.toml` (10) from `a5c1d8a…` to
     `53ec40ef76b8f674732363ae0c6455c36d2cf3ce`. `cargo metadata --locked`:
     ok. All 17 Arrow/Parquet/Variant lock entries resolve to that one
     revision. `mise run check:workspace-hack`: "workspace-hack works
     correctly"; `mise run check:deps`: exit 0. `mise run fmt && mise run
     lints`: exit 0. No Python or TypeScript source changed.
   - Natives rebuilt: `mise run py:setup`, `ts:build`, `ts:build:testing`:
     exit 0.
   - Focused verification lines 4–7: shared
     `a_cast_follows_the_arrow_cpp_safe_cast` PASS; Python journey 1 passed;
     Rust journey PASS; TypeScript journey 1 passed.
   - Comparison totals: 51,396 executions, 51,300 agree, 96 approved
     invalid-UTF-8 exceptions (unchanged from R7), 0 disagreements.
     Platform: Linux x86_64.

## Focused verification

Use the existing C++ comparison tier for both new scenarios and controls:

```sh
CAST_REFERENCE_REPORT=/tmp/wyrd-r8-cast-reference.txt mise exec -- /home/thorrester/.cache/arrow-cast-reference/run.sh
mise exec -- cargo +1.98.1 test --manifest-path /home/thorrester/Documents/GitHub/arrow-rs-cast-policy/Cargo.toml --locked -p arrow-cast --all-features
mise exec -- cargo +1.98.1 nextest run --manifest-path /home/thorrester/Documents/GitHub/arrow-rs-cast-policy/Cargo.toml --locked -p arrow-cast --all-features --lib -E 'test(=cast::tests::extension_casts_reuse_storage)'
mise exec -- cargo nextest run --locked -p wyrd-client --features internal --lib -E 'test(=experiments::table::tests::a_cast_follows_the_arrow_cpp_safe_cast)'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_experiment_tracking.py::test_a_trial_publishes_outputs_and_links_cards'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=experiment_tracking::a_trial_publishes_outputs_and_links_cards)'"
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/experiment-tracking.test.ts -t "^a trial publishes outputs and links Cards$"'
```

Keep Cargo operations sequential. Reuse `py:setup`, `ts:build` and
`ts:build:testing` for native integration. Run the existing fork fmt/clippy
and affected comparison-harness lint checks; Wyrd fmt/lints,
`check:deps`, `check:workspace-hack`, and affected Python/TS checks from R7.
No full journey suite or aggregate gate. If additional kernel tests are added,
confirm and record their exact nextest selectors before their RED runs.

Completion requires both extension paths and their controls to agree with
the reference, with coherent integration and no reopened prior finding.
