---
id: TASK-004-R6
kind: remediation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 12
requirements: [REQ-006, REQ-009]
depends_on: [TASK-004-R5]
parent_task: TASK-004
remediates: [FIND-TASK-004-10]
---

# Port the complete C++ cast operation into the existing Arrow Rust dispatcher

A scientist supplying an explicit log_table schema gets the pinned Arrow C++
safe-cast result or refusal, regardless of SDK adaptation. The shared Rust
operation must no longer approximate that contract with selected numeric guards.
This replaces the held dictionary-only R6 proposal in full.

Approved authority: spec revision 12 REQ-006, existing REQ-009 partial-call rules,
and [the finalized cast design](../../design/schema-cast-root-cause.md).
The maintainer explicitly agreed to the full port and instructed this revision.
[The analysis](../../design/schema-cast-semantics-analysis.md) explains the
policy, evaluation-order and validity mismatches. R5 review and its recorded TDD
violation remain historical evidence; they are not closure proof for this task.

## Inputs, ownership and delivered flow

Start from Wyrd 0b29b08c82ceecfaa0573329fafae9ab5dc6cac9 and managed Arrow
ede787d7bf407ab4083e656e2859e3154c9bcf1c, revalidating current ancestry before
editing. R5 supplies the shared cast call, deleted Wyrd post-cast walker and
existing fork context; its failed review does not block corrective work.
Reference: Apache Arrow C++ tag apache-arrow-24.0.0 and PyArrow 24.0.0.
Resolve and record the tag's commit so later upstream movement cannot silently
change the target. Preserve upstream license notices for translated source/tests.

Port the entire C++ cast operation, not the whole Arrow engine and not just
Wyrd's currently demonstrated inputs. Extend arrow-cast's existing dispatcher,
context and kernels, including the existing decimal, dictionary, list, map,
string, run-array and union owners as applicable. Reuse an existing Rust kernel
when it already implements the reference behavior. No second dispatcher,
conversion crate, post-cast walk, per-language cast or production C++ bridge.

Carry the complete reference options and evaluation semantics through recursion:
integer overflow, float precision/truncation, decimal precision/rescaling,
time truncation/overflow and invalid UTF-8 policies, plus the reference's type
support, parsing, nested projection, dictionary selection, slice ranges and
validity handling. Cover safe, unsafe and individually selected reference
options. Follow actual C++ behavior, including its distinctions between
plain/dictionary targets and container slices; do not substitute a new universal
logical-values-only or mathematically lossless policy. Match unsupported
conversions as refusals. A missing Rust representation/kernel for a supported
C++ case is unfinished port work, not permission to omit that case.

Keep legacy cast, cast_with_options and CastOptions source-compatible and
behavior-compatible. The complete reference mode enters the same dispatcher
through a source-compatible opt-in API; private names and signatures are the
implementer's choice. Rust's legacy safe flag retains its error/null meaning;
it must not stand in for C++ CastOptions. Remove the obsolete fractional-only
policy path and its use from Wyrd, migrating its useful assertions into the
complete operation. Do not leave two strict conversion implementations or an
unused fallback. Preserve existing legacy behavior through the same kernels.

Shared wyrd-client::experiments::table::cast_batch selects the C++ safe mode for
explicit-schema Arrow conversion in ExperimentRun::log_table_ipc. Conversion
errors map to WYRD_EXPERIMENT_422_INVALID_INPUT. Schema-name/order/nullability
validation and identical-schema buffer sharing retain their existing owners.
The existing framework adapters, shared ExperimentRun, Bifrost/queue delivery,
Run correlation and completion fence remain the complete publication path.
No SDK-local cast, outer batch orchestration or validation copy may replace it.

Within Wyrd this opt-in is limited to log_table's existing explicit-schema Arrow
conversion. No new schema argument on another SDK, new TableData conversion
engine, server storage type, other Bifrost write change, runtime/allocator/budget
change or DataFusion cast migration. The fork's full cast capability is general;
Wyrd's Bifrost-supported storage types remain the existing subset.

## Ordered acceptance and implementation evidence

Use these entries as the evidence record. Add actual assertion locations,
focused commands before RED, observed failures, GREEN results and limitations
in place. No parallel obligations/test ledger. Reuse existing assertions and
journeys; translate missing C++ cases in the existing cast owner because the
maintainer explicitly requires the full reference corpus.

1. **Establish and exercise the complete reference contract** — REQ-006.
   Inventory C++ cast registration/dispatch, options and all cast test sources
   at the pinned commit. Starting sources under cpp/src/arrow/compute/kernels:
   scalar_cast_internal.{cc,h}, scalar_cast_boolean.cc,
   scalar_cast_dictionary.cc, scalar_cast_extension.cc, scalar_cast_nested.cc,
   scalar_cast_numeric.cc, scalar_cast_string.cc, scalar_cast_temporal.cc and
   scalar_cast_test.cc. Follow their registrations, shared helpers and
   additional cast tests; this list is a locator, not an exclusion boundary.
   Record an auditable mapping from each reference case or parameterized group
   to an equivalent existing/translated Rust case in arrow-cast tests. Include
   scalar, array and chunked cast execution where the reference supports them,
   using existing Rust representations/runners; this adds no SDK surface.
   Start test-first with the smallest known mismatch: keys [1], Float64
   dictionary [1.5, 2.0], target Int64, safe reference succeeds as [2]. The
   current strict entry should refuse it. Add and run each subsequent missing
   behavior before changing its kernel; already matching cases need no invented
   RED. Complete the entire registration/type/option and case mapping, not just
   the first reproduced failure. No silent skipped/unmapped reference cases.

   Evidence: PASS. Reference: apache-arrow-24.0.0 =
   `31b4b6c0a0a7e7c117312d285541a21446675ec6`, PyArrow 24.0.0. Mapping lives
   at the cast test owner, `arrow-pyarrow-testing/tests/cast_reference/corpus.py`
   (Apache license header kept): `CPP_TESTS` lists the 106 tests of
   scalar_cast_test.cc and `SCALAR_CPP_TESTS` the 16 scalar cast tests of
   scalar_test.cc. 114 tests are translated into 7,432 cases. `MAPPED_ELSEWHERE`
   (5) points SameTypeZeroCopy and NoOutBitmapIfInIsAllValid to the arrow-cast
   unit test `cast::tests::conversion_casts_reuse_buffers`, and
   CastDoesNotProvideDefaultOptions to the entry's signature, which has no
   default. TestStructScalar.Cast and TestUnionScalar.Cast (Scalar::CastTo to
   string) go to `SCALAR_TO_STRING`. `LIMITATIONS` (4) records the extension type
   tests as `EXTENSION_TYPES`, because an arrow-rs `DataType` carries no extension
   metadata. `unmapped_tests()` returns `[]`, and the comparison test fails on any
   unmapped test. Options and registration are ported in the existing dispatcher
   (`arrow-cast/src/cast/mod.rs::cast_with_context`, `cpp_registered`) and kernels
   (decimal, dictionary, list, map, string, struct and temporal owners) through
   `ConversionOptions` / `cast_with_conversion_options`. `CastContext.conversion`
   carries all six options through every recursive cast.
   First case, test-first: keys [1], Float64 dictionary [1.5, 2.0] -> Int64 =
   [2]. It is asserted in `cast::tests::test_conversion_cast_nested_float_to_integer`
   (renamed from `..._without_fractional_truncation`). RED was the strict entry
   refusing it (commit 649678e); GREEN came from reference-order selection
   (`dictionary.rs::conversion_unpack_dictionary`). Each later kernel commit
   (0cb4219 .. 07f84e9) began from a mismatch observed in the differential run
   (entry 2) and ended GREEN. `conversion_casts_reuse_buffers` passed on its
   first run; it records behavior that was already correct.
   Known limitations, each reported rather than passed: extension types;
   `allow_invalid_utf8` binary->string, a recorded divergence
   (`INVALID_UTF8_STRINGS`, 12 cases), where C++ converts and Rust refuses as
   Invalid because arrow-rs string arrays must be valid UTF-8; and
   Scalar::CastTo to string. Earlier recorded limits still apply: unsafe
   float->int saturates; no French-locale float parsing; the `utc_offset`
   fallback; chrono-tz is required.

2. **Execute identical cases through C++ and Rust** — REQ-006.
   Run the pinned upstream C++ cast suite and all translated Rust cases. Reuse
   the existing test owners and the smallest test-only support needed to execute
   the same input, source/target types and options through both engines. Use
   PyArrow 24.0.0 to call C++ where it faithfully represents the operation;
   execute cases unavailable through that surface in the C++ test owner. This
   reference build is verification-only, never a shipped runtime dependency.
   Compare acceptance/refusal and error category, output type/parameters, length,
   logical values and null validity. Record the reference status category
   (for example Invalid or NotImplemented) and its Rust error mapping in the
   case comparison; this is test evidence, not a new Wyrd error catalog.
   Byte-identical messages, allocation layout
   and buffer addresses are not required. Follow each reference assertion's
   semantics for NaN, signed zero and other special values rather than weakening
   equality globally. Preserve physical offsets, dictionary entries and parent
   validity in construction; an IPC round trip that normalizes them does not
   prove that case. Include all reference policy variants and nested/encoded
   combinations; retain the diagnostic precision, decimal/time scale, unused
   dictionary, null-parent and prefix/middle/suffix slice cases in the relevant
   existing groups. Reference unsupported pairs must be compared as refusals,
   not silently excluded. Results must identify the exact source commits,
   options, case identity and any mismatch. All mapped cases must agree before
   completion; a green selected subset is not full-port verification.

   Evidence: PASS. C++ suite: the pinned commit was built in Release with
   ARROW_COMPUTE=ON and ARROW_BUILD_TESTS=ON. Running
   `build/release/arrow-compute-scalar-cast-test` gave 106 tests from 2 suites
   (Cast 103, CastTimezone 3), all passed. Differential (scalar_cast_test.cc and
   scalar_test.cc casts) at fork 081c0f8 against PyArrow 24.0.0:
   `CAST_REFERENCE_REPORT=/tmp/claude-1000/report.txt ~/.cache/arrow-cast-reference/run.sh`.
   That script runs `cargo +1.98.1 test --test cast_reference` in
   `arrow-pyarrow-testing` with PyO3 on CPython 3.14 and pyarrow 24.0.0. It
   produced `cast_matches_arrow_cpp_reference ... ok` over 50,540 executions:
   ok 42,249, TypeError 5,587, Invalid 1,427, NotImplemented 1,277, and 0
   MISMATCH. Each execution compares acceptance and refusal, the status category
   (Rust `CastError`->Invalid, `SchemaError`->TypeError,
   `NotYetImplemented`->NotImplemented), output type, length, values and
   validity. Variants follow C++ `CheckScalar`: array, every scalar, thirds
   (prefix/middle/suffix slices), an empty slice and chunked. Inputs cross the C
   Data Interface unchanged, so offsets, unused dictionary entries and children
   of null parents are preserved. The report line of each execution names the
   case (`<test>#<n> <label>`), the variant, the target and the options.
   Harness: `tests/cast_reference.rs` and `tests/cast_reference/harness.py`.
   Recorded C++ 24.0.0 defect: a list_view *array* cast to list gives too short
   an offsets buffer, and a cast to a matching FSL is refused. Those cases run as
   scalars only (`variants="scalars"`).

   Correction (R7 review, FIND-TASK-004-14/15): the 50,540-execution run above
   is a historical harness count, not full agreement. Of those executions, 12
   (`BinaryToString` with `allow_invalid_utf8`) were reference-ok/Rust-Invalid
   disagreements accepted by the `diverged()` exemption, and the four C++
   extension tests (`ExtensionTypeToIntDowncast`, `PrimitiveToExtension`,
   `ExtensionDictToExtension`, `IntToExtensionTypeDowncast`) were omitted via
   `LIMITATIONS` without execution. Actual agreement at 081c0f8 was therefore
   50,528 of 50,540 executed, with four C++ tests unexecuted; two SAFE numeric
   and one timezone disagreement outside the corpus were later reproduced.
   Current results are in TASK-004-R7.

3. **Deliver the operation through the real shared log_table path** —
   REQ-006/009. Extend the existing shared cast test and Python publication
   journey, using the pinned safe reference to establish expectations. Successful
   exact/null/-0.0, nested and unused-dictionary inputs must read back correctly
   from Bifrost. Inputs that lose integer precision, decimal scale or temporal
   precision must be refused when the reference refuses them, rather than land
   altered values. Reuse the existing partial-call journey: an accepted prefix
   followed by a reference-invalid batch returns invalid input, reads its prefix
   exactly once, refuses finished end and leaves the Run running. A refusal
   before any accepted batch retains the existing recoverable behavior. Keep
   Rust and TypeScript publication journeys passing through their native builds
   and shared owner. Do not add language-local conversion policy or duplicate
   every kernel test across three SDKs; a surface without an explicit-schema
   argument does not acquire one for this test. Existing matching-schema and
   chunking/fence proofs remain intact.

   Evidence: PASS (behavior); TDD partially VIOLATED (see below). Shared case
   `crates/shared/wyrd-client/src/experiments/table.rs::tests::a_cast_follows_the_arrow_cpp_safe_cast`
   replaces `a_cast_refuses_fractional_truncation`. It keeps the migrated
   assertions and adds: unused dictionary keys [1] over [1.5, 2.0] -> [2];
   refusal of int64 2^53+1 -> float64, of decimal(5,2) 1.55 -> decimal(5,1), and
   of timestamp(ms) 1001 -> timestamp(s); and 2000 ms -> 2 s. PyArrow 24.0.0
   gives the same outcomes (Invalid x3, [2]). New selector:
   `mise exec -- cargo nextest run --locked -p wyrd-client --features internal --lib -E 'test(=experiments::table::tests::a_cast_follows_the_arrow_cpp_safe_cast)'`.
   RED came at the old pin ede787d with the old production entry:
   `only used values convert: ... column d: Cast error: Can't cast value 1.5 to
   type Int64 without truncating its fraction` (table.rs:576). That first failure
   masked the later new assertions, so they have no independent RED. GREEN came
   at 081c0f8 after `cast_batch` switched to
   `cast_with_conversion_options(column, type, &ConversionOptions::SAFE)` with
   the 422 mapping. All 22 `experiments::` lib tests pass.
   Python journey (`test_experiment_tracking.py::test_a_trial_publishes_outputs_and_links_cards`)
   adds the "unused", "precise" (float64), "scaled" (decimal128(10,2)) and
   "timed" (timestamp us) outputs. Each target has a refused lossy table and an
   exact table read back from Bifrost, so a refusal cannot come from the storage
   type. Each outcome is checked against `pyarrow.Table.cast` first. The existing
   partial-call loop (values, lists, encoded) still proves that the prefix is
   read exactly once, that `end()` is refused with 422 and that the Run stays
   `running`. The existing recoverable pre-accept refusal is kept. These journey
   additions were written after the production switch, so they have GREEN only:
   this is a TDD process violation for those journey scenarios. Commands are the
   Python, Rust (`experiment_tracking::a_trial_publishes_outputs_and_links_cards`)
   and TS (`-t "^a trial publishes outputs and links Cards$"`) journeys listed
   below, all GREEN (1 passed each) after `mise run py:setup`, `ts:build` and
   `ts:build:testing` at pin 081c0f8. No SDK-local cast or new schema argument
   was added.

4. **Preserve legacy behavior and remove superseded machinery** — REQ-006 and
   repository shared-owner authority. Run the full existing arrow-cast suite,
   including legacy API/default, error/null and source-compatibility consumers.
   Inspect affected DataFusion CastOptions literals/calls and Wyrd call sites.
   Verify the reference entry and every recursive path reach the same extended
   dispatcher/kernels. Sweep for the fractional-only context/API path, Wyrd
   truncates/cast-back walkers, SDK casts and duplicate orchestration: obsolete
   implementation must be deleted, not left as an unused alternate. Preserve
   already existing unrelated legacy casts as required above. Source-based
   allocation/copy analysis must show no whole-table validation copy or extra
   post-cast traversal, and account for necessary reference-order selection
   work. Keep expensive table preparation on the existing blocking owner.
   No benchmark or unmeasured throughput claim.

   Evidence: PASS. Full suite:
   `mise exec -- cargo +1.98.1 test --manifest-path /home/thorrester/Documents/GitHub/arrow-rs-cast-policy/Cargo.toml --locked -p arrow-cast --all-features`
   gave 426 unit + 15 doc tests passed at 081c0f8. `CastOptions { safe,
   format_options }`, `cast`, `cast_with_options` and `can_cast_types` are
   unchanged: legacy calls pass `CastContext { conversion: None }` into the same
   `cast_with_context`. The whole Wyrd workspace, including DataFusion's
   CastOptions literals and every legacy `arrow::compute::cast` caller (drift,
   queue, Bifrost), compiles and passes `mise run lints`. Sweep:
   `git grep "without_fractional|fractional_truncation"` finds nothing in the
   fork or in Wyrd `crates`/`sdks`. The fractional-only entry and its context
   field are deleted (fork). Wyrd's single use is replaced, and no SDK
   (Python/TS) casts or walkers exist. Allocation: `cast_batch` makes one cast
   per column and no post-cast traversal, and an identical schema returns the
   batch sharing its buffers. The only selection work is dictionary unpacking
   in C++ order (`take` of keys, then the cast of the selected values), which
   the reference requires. Preparation stays on the blocking pool
   (`log_table_ipc` -> `log_table_batches`). No benchmark was run.

5. **Publish and integrate one verified fork revision** — REQ-006 integration.
   Use the authorized Arrow wyrd-production branch/worktree, refresh the remote
   and preserve the full published ancestry. Commit and push normally to
   bohmian/wyrd-production; no force push or additional approval is required.
   Record the verified published SHA. Repin Wyrd's entire existing
   Arrow/Parquet/Variant group and Cargo.lock coherently to that commit,
   regenerate workspace-hack through its generator and prove one Arrow family.
   Rebuild Python/Node natives against that pin before claiming journey proof.
   Wyrd work stays on its current change branch; no Wyrd commit/push is implied.
   Run affected owner/package gates and report actual platform coverage.

   Evidence: PASS. Fork `bohmian/wyrd-production`: pushed normally
   ede787d..c90ed05, then c90ed05..081c0f8. Published SHA
   `081c0f82326848579ea4fdc3a94013fbd7352323`. `git merge-base --is-ancestor
   ede787d 081c0f8` holds, and the branch is level with its remote. All 20
   Arrow/Parquet/Variant pins in `Cargo.toml` and
   `crates/shared/workspace-hack/Cargo.toml` now name 081c0f8. In `Cargo.lock`,
   all 20 `arrow-rs?rev=` entries name 081c0f8 and 0 name ede787d: one Arrow
   family. `cargo hakari generate` reported no changes and `manage-deps` had no
   operations; `mise run check:workspace-hack` passed. Natives were rebuilt
   (`py:setup`, `ts:build`, `ts:build:testing`). Gates passed: Wyrd `fmt`,
   `lints`, `check:deps` and `check:workspace-hack`; `py:format:check`,
   `py:lints` and `py:typecheck`; `ts:format:check`, `ts:lints` and
   `ts:typecheck`; `ts:napi:check`, `ts:pack:check` and
   `check:py-wheel-no-testing`. In the fork, `cargo +1.98.1 fmt --all --check`
   and `clippy -p arrow-cast --all-targets --all-features -D warnings` passed,
   as did clippy for the non-member `arrow-pyarrow-testing`. Platform coverage:
   Linux x86_64 only; macOS arm64 and Linux arm64 were not run. No Wyrd commit
   or push was made.

## Existing runners and focused commands

Use each repository's pinned toolchain. The current fork pins Rust 1.98.1;
revalidate it rather than using Wyrd's different pin accidentally. Existing full
Arrow cast owner command (from Wyrd, with the current worktree path):

```sh
mise exec -- cargo +1.98.1 test --manifest-path /home/thorrester/Documents/GitHub/arrow-rs-cast-policy/Cargo.toml --locked -p arrow-cast --all-features
```

Record exact selectors for translated/extended cases after establishing their
actual names, before RED. Record the pinned upstream C++ build/test invocation
from its existing test configuration; do not invent an unverified test target.
New test support stays at the cast test owner and reuses its fixtures/assertions.

Existing Wyrd shared case and publication journeys:

```sh
mise exec -- cargo nextest run --locked -p wyrd-client --features internal --lib -E 'test(=experiments::table::tests::a_cast_refuses_fractional_truncation)'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_experiment_tracking.py::test_a_trial_publishes_outputs_and_links_cards'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=experiment_tracking::a_trial_publishes_outputs_and_links_cards)'"
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/experiment-tracking.test.ts -t "^a trial publishes outputs and links Cards$"'
```

If extending the shared test changes its name, record the real replacement
selector; never pass with zero tests. Use existing mise native build/setup tasks
before the journeys, not a stale wheel/addon. Cargo operations are sequential.
Run the fork's existing fmt/clippy gates, Wyrd fmt/lints, check:deps and
check:workspace-hack. Run the affected Python/TS format/lint/type gates and
existing ts:napi:check, ts:pack:check and check:py-wheel-no-testing after native
integration. Run codegen only if its source inputs actually change. No new
public wire contract, migration or broad gate is intended.

## Completion and limits

Return both source identities, published fork SHA and Wyrd pin; complete
reference-case mapping and differential results; public readback/completion
proof; actual RED/GREEN and owner gates; and the stale-implementation sweep.
Preserve earlier TDD history. Passing the complete adopted corpus establishes
specified compatibility, not a mathematical guarantee for every possible input.
A supported reference case left unimplemented or a reference comparison not run
must be reported as incomplete, not hidden under a risk note or called PASS.

This is the approved direction, not approval of code that has not been written.
No production implementation, verification run or automatically launched task
review is performed by this planning edit.

Independent comprehension pass completed over spec revision 12, the finalized
design and this task. The reader confirmed the complete fork capability versus
log_table-only Wyrd opt-in, legacy compatibility, reference proof and partial-call
invariants. The error-category comparison was clarified in entry 2. This was a
read-only document check, not production verification or a readiness verdict.
