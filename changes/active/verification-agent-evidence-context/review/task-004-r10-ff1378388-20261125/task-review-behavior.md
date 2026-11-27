# TASK-004 R10 primary behavior review

## Review Findings

### Critical

None in the assigned behavior boundary.

### Important

None in the assigned behavior boundary. No new implementation finding or blocking evidence gap is proposed by this reviewer. This is a scoped discovery report, not the integrated task verdict: scalar/temporal kernels and recursive/comparator semantics require their separately assigned specialist reports and independent validation.

### Suggestions

None. No unrelated refactor, new requirement, benchmark, production edit, commit or push is requested.

## Open Questions

None for the behavior boundary. Specialist dispositions and independent validation remain inputs to the integrated verdict, rather than questions for the maintainer.

## Verification Notes

### Immutable subject, authority and boundaries

- Wyrd candidate `ff137838838bdc2a80622c41654a5f32ae859d48`; R10 base `d4c763475`; R9 base `520357872`.
- Arrow candidate `ba5f9c27d4dccaf7e8fbcf88f023d06077ce3d9a`; production pin `2cbf7f09cd9702dc5261420d5aa67e202d4031f5`; R10 base `95cf6fc8b5008433fc973e120b235d70b3466fa3`; R9 base `53ec40ef76b8f674732363ae0c6455c36d2cf3ce`.
- C++ / PyArrow 24.0.0 reference, local C++ checkout `31b4b6c0a0a7e7c117312d285541a21446675ec6`.
- Approved working spec revision 15, blob `fb62d3ee64fe40572bd29cb33fcd73fc5cd09389`, REQ-006 and REQ-009. The supplied working spec hashes to this blob; it is not treated as committed candidate source.
- Read root and Python/TS AGENTS, task-review skill, spec-driven workflow, maintainer/Rust/error guides, TESTING named-test and sequential-Cargo rules, original TASK-004, R9/R10 packets, prior validation/execution records, and the owning Experiment and Bifrost tracking/schema sections (`architecture/wyrd-design.md:518`, `architecture/bifrost-design.md:660` and `:2326`).
- CodeGraph preceded Wyrd source tracing. Arrow source was read directly because that repository has no index. Source reads/diffs were bound to the supplied candidates; Wyrd reviewed build/test files match HEAD and Arrow is clean. Unrelated dirty authority/task files were preserved.
- Reviewed R10 direct diffs and R9 cumulative affected seams; did not restart the completed operation-wide audit. Scalar/temporal production algorithms and recursive/comparator semantics are delegated boundaries. This reviewer owns requirement/exception mapping, proof strength, Wyrd consumers, pin coherence, three SDK assertions, unaffected publication fences, and repository rules outside those specialist boundaries.

### Navigation and integration findings

Wyrd's R10 diff changes only three pin manifests/lockfiles and adds 18 test lines in `crates/shared/wyrd-client/src/experiments/table.rs:695`. R9 additionally adds shared and Python decimal/NaN assertions. No lifecycle, SQL, storage, authentication, tenancy, SDK API, generated contract or platform implementation changes occur in these ranges.

`table.rs:225` keeps the equal-schema Arc-sharing fast path. Otherwise its one call at `:238` uses `cast_with_conversion_options(..., ConversionOptions::SAFE)` and maps refusal through `invalid` to `WYRD_EXPERIMENT_422_INVALID_INPUT`; RecordBatch construction checks target nullability. No SDK-specific conversion was added.

Python `sdks/wyrd-sdk-python/src/experiment.rs:1625` extracts a schema and serializes framework input to IPC, then delegates to shared `log_table_ipc`. TypeScript `sdks/wyrd-sdk-ts/native/src/experiments.rs:632` delegates IPC to the same owner. Shared `experiments/mod.rs:941` constructs the lazy decode/cast iterator; `:1077` pulls it in `spawn_blocking`, one batch at a time. Registration, identity stamping, bounded frame delivery, durable acknowledgement and accepted-row reporting remain in `log_table_batches`. Its existing `TableCall` retains refusal-before-acceptance versus partial/unknown-delivery/cancellation handling. The repin introduces no alternate durable owner, whole-output validation/copy, asynchronous CPU loop, unsafe construction, new ArrowError variant, or cross-tenant path.

All Arrow/Parquet/Variant patches in candidate Cargo.toml, all arrow-rs sources in Cargo.lock, and both workspace-hack dependency sections resolve to `2cbf7f0`. Parsing the candidate lockfile found one arrow-rs source identity. `git diff 2cbf7f0 ba5f9c2 --name-only` contains only `arrow-pyarrow-testing/tests/cast_reference.rs` and its Python corpus: the reviewed comparator exercises exactly the production kernels Wyrd pins. Legacy CastOptions/defaults remain unchanged; conversion-specific new error mapping stays on the two opt-in entry points. Existing fork tests provide regression coverage for other callers. Kernel-specific side effects remain for specialist validation.

### Coverage matrix

PASS here means credible assertion/execution coverage and consumer mapping within this reviewer's boundary; it does not preempt the assigned specialist's production-semantics conclusion. Corpus paths below are under Arrow `arrow-pyarrow-testing/tests/cast_reference/`. Counts are executions, not independent behaviors or exhaustive input-space certification.

| Existing requirement/scenario | Implementation/assertions and evidence | Behavior-review status |
|---|---|---|
| REQ-006; R9 FIND-14 | R8 changes are already in Arrow R9 base `53ec40e`; context-preserving recursive dispatch and empty handling are retained, with R10 tightening unregistered extension storage. Existing extension corpus and the complete candidate comparison remain green. Reused work rather than a second implementation. | PASS coverage; recursive specialist owns closure semantics. |
| REQ-006; R9 FIND-16 | `corpus.py:1839` ListSelection: 17 candidate executions, zero differences; current list selection owner retained. | PASS coverage; physical selection limits below. |
| REQ-006; R9 FIND-17 | `corpus.py:1869` DictionaryEncoding: 38 executions, including source encoding/index overflow before value conversion, Boolean/date targets and dictionary-selection controls. | PASS coverage; recursive specialist owns ordering. |
| REQ-006; R9 FIND-18/19/21/22 | `corpus.py:1889` NestedTypes: 25 executions for map sorted metadata, explicit zero-width FSL length, padded list-view evaluation and identity renames. Only two differences are approved child-null exceptions. | PASS coverage; recursive specialist owns semantics. |
| REQ-006; R9 FIND-20 and R10 A13 | NestedTypes list/large-list null children and `corpus.py:2140` map/dictionary-backed struct cases now require Invalid under the revision-14 exception. Constructor refusal is mapped to CastError at opt-in entry points; no unchecked construction. | PASS coverage, closed by approved exception plus refusal-category correction, not C++ agreement. |
| REQ-006; R9 FIND-23 | `corpus.py:1928` FloatParsing: 1,152 executions; six byte/string representations, Float32/64, valid NaN payloads, malformed/trailing inputs, SAFE/UNSAFE and nulls. Shared `table.rs:674` and Python journey `:503,545` retain positive and negative assertions. | PASS. |
| REQ-006; R9 FIND-24 | `corpus.py:1942` ByteCapacity: 9 executions; sparse mapped absolute endpoints including null input, preserving Invalid versus CapacityError. | PASS coverage; capacity/evaluation ordering delegated. |
| REQ-006; R9 FIND-25/26/27/28 | `corpus.py:1969,1992,2006,2018`: DecimalToReal 1,017, DecimalPrecision 124, ZoneOffsets 550, DecimalFormatting 96, all without differences. Shared `table.rs:642` asserts exact decimal Float64 outputs and nulls; Python `:536,560` reads them back against PyArrow. | PASS coverage; scalar specialist owns algorithms. |
| REQ-006; R10 A1/A2 | `corpus.py:2048` DecimalParsing: 224 executions with extreme zero/scales/exponents, widths and truncate controls; `table.rs:695` checks long zero succeeds and `1e-2147483648` returns the stable Wyrd refusal. Independent exact shared selector PASS. | PASS; crash regression proved at shared boundary, parser arithmetic delegated. |
| REQ-006; R10 A3 | `corpus.py:2062` DecimalToWideInteger: 272 executions including non-null SAFE refusal, all-null success, allow_int_overflow and unchanged-width controls. | PASS coverage; scalar specialist owns bounds behavior. |
| REQ-006; R10 A4/A5/A6/A7 | `corpus.py:2140` ApprovedExceptions requires the specified correctly rounded Decimal64 result, Invalid for unrepresentable local time, and bundled-zone/localtime behavior. It does not turn every mismatch into an exception. | PASS mapping; detailed exception comparator and temporal logic delegated. |
| REQ-006; R10 A8 | `corpus.py:2075` ZonedFormatting: 15 executions across three string targets and local/UTC range boundaries. Revision-15 wrapped-zoned-year cases are separately marked in ApprovedExceptions. | PASS coverage; scalar specialist owns formatter. |
| REQ-006; R10 A9 | `corpus.py:2086` ExtensionStorage: 7 executions, list-view widths, empty controls, dictionary-to-Null and supported integer storage control. `cast/mod.rs:1024` uses the shared registration predicate before empty/lowering logic. | PASS coverage; Union/REE storage evidence limit below; recursive specialist owns dispatch. |
| REQ-006; R10 A10 | Revision 15 explicitly approves selected-child-only FSL conversion. `corpus.py:2140` has four leading/trailing invalid-child cases, expecting the exact approved `[[1]]` against C++ Invalid. | PASS mapping; closure is an exception, not an implemented whole-child conversion. |
| REQ-006; R10 A11/A12 and source-only items | `corpus.py:2109` ErrorCategories: 16 executions cover dictionary view compatibility precedence, Null-typed Struct child refusal, and sparse fixed-binary capacity/category cases. Empty-zone Rust test covers the Rust-only type spelling. | PASS coverage; kernel/recursive specialists own implementation. |
| REQ-006/009; R9 scenario 15 and R10 scenario 8 | Shared SAFE selector; Python real SDK→test server/Postgres→Bifrost readback; unchanged Rust/TS publication journeys with empty, multi-batch, partial-failure and terminal-output assertions. All three focused journeys pass independently. | PASS integration. |
| REQ-006; R9 scenario 16 and R10 completion limits | R9/R10 explicitly account for logical equality, direct Scalar::CastTo and zero-chunk-container limitations. No new scalar/container API or storage-type promise inferred. | PASS accounting; remaining physical-layout limits preserved. |

REQ-009's broader search/history behavior and original unrelated TASK-004 scenarios retain prior review evidence; these cast fixes do not modify their owners. The affected completion seam is freshly covered by the focused publication journeys. Prior FIND-12/13/15 behavior is retained: shared saturation/refusal tests and no-localization unknown-zone numeric success remain asserted, while original path/schema/sharing/cancellation rules are unchanged.

### Exact approved exceptions

Revision 15 permits seven categories: invalid UTF8 remains Invalid even with the unsafe flag; impossible non-nullable-child results refuse Invalid; undefined Decimal64 shifts return the correct rounding; unrepresentable local dates/times refuse Invalid; named zones use bundled rules and localtime refuses; FSL converts selected children only; far zoned years that C++ prints with wrapping refuse Invalid. These do not expand Bifrost-supported types or public SDK options. Candidate evidence reports 137 exceptions separately: 96 invalid-UTF8, two NestedTypes child-null cases, and 39 ApprovedExceptions executions. No unapproved mismatch is reported. Empty/null controls may agree normally even inside an excepted case.

### Execution evidence inspected

Read raw `/tmp/wyrd-r10-review-reference.log` and `.txt`, shared, arrow-tests, python, rust and ts `.log` files, plus this review's `execution-evidence.md`. Independent orchestrator runs show 55,007 reference executions, 137 separately reported exceptions, zero unapproved differences; fork 429 unit + 15 doc tests; one exact shared test; and one publication journey per SDK. Python passed in 14.07 s, Rust in 7.190 s, TS selected journey in 7.926 s. Tests were selected, not accidentally filtered to zero. This reviewer launched no Cargo execution.

Also inspected implementation scratchpad `ccaca3a8-a015-4514-96e9-3649e658ff74/scratchpad/r10/`: actual RED logs for DecimalParsing, DecimalToWideInteger, ZonedFormatting, ExtensionStorage, ErrorCategories, NestedTypes and ApprovedExceptions, their per-registry GREEN reports, and full15.log/full15.txt. RED failures are behavior failures, not setup failures. Full15 agrees with the independent candidate run. Parent scratchpad pysetup.log and ts.log record successful native builds; implementation fmt/lints, dependency/workspace-hack and Python lint logs were inspected. The review journeys reuse those existing natives and do not independently reproduce native builds. Independent shared tests, the pin/lock coherence check and publication readback strengthen delivery proof; no fresh-native-build claim is made.

No additional behavioral probe is requested. For mandatory named-test accounting, the orchestrator should supply the two exact selectors below if their historical focused results are unavailable; package-wide success establishes execution but does not satisfy TESTING.md's exact-command rule. The orchestrator owns all Cargo execution and remaining mandatory gate reconciliation.

```sh
mise exec -- cargo +1.98.1 nextest run --manifest-path /home/thorrester/Documents/GitHub/arrow-rs-cast-policy/Cargo.toml --locked -p arrow-cast --all-features --lib -E 'test(=cast::tests::test_conversion_cast_decimal_extreme_scales)'
mise exec -- cargo +1.98.1 nextest run --manifest-path /home/thorrester/Documents/GitHub/arrow-rs-cast-policy/Cargo.toml --locked -p arrow-cast --all-features --lib -E 'test(=cast::tests::test_conversion_cast_empty_zone_is_no_zone)'
``` No production files or other reports were written here.

### TDD assessment: VIOLATED (partial historical), preserved

Original Python/TS scenarios were implemented together after an initial wrapper RED; earlier R3/R5/R6 disclosures and R7's masked shared/Python timezone RED and post-production extension reuse test remain history. R9 explicitly records identity code written before the identity corpus rerun. Its shared decimal RED masked NaN assertions, and Python publication was not run RED. Current GREEN does not repair these facts.

R10's corpus commit `7ea3343` precedes production correction commits. Actual per-registry RED logs and subsequent GREEN reports corroborate test-first regression work for the grouped scenarios. The available DecimalParsing RED log specifically shows remainder-by-zero; it does not independently establish a separate historical overflow RED for A2 after that first panic. The packet claims that additional RED, which is not independently corroborated by this file. This is a limit on historical proof, not a new production defect or demand to recreate RED. R10 revision-15 FSL exception is verification-only with no production correction. No release-mode execution is claimed; explicit wrapping arithmetic is source evidence, not an executed release test. Aggregate TASK-004 TDD remains VIOLATED regardless of current behavioral acceptance.

### Residual verification limits and convergence

Linux x86_64 only; no inferred macOS/arm64 execution. Comparator evidence is compute Cast on arrays and generated scalar/slice/chunk executions, not a new direct Scalar::CastTo API or a native zero-chunk container comparison. Dictionary equality and hidden/null/unselected physical child layout are not exhaustively compared. Existing R9 ptr_offset approximation and list-view padded-offset limits remain explicitly disclosed, not silently converted into approval of a new semantic exception. Specialists must assess any concrete affected violation they find there; none was newly established by this reviewer.

Union, run-end and Null extension-storage shapes excluded by the PyArrow/Rust import boundary have generic dispatch/source evidence, not direct reference executions. The two named Rust-only tests are present and included in the full suite; this report does not claim their required exact selectors ran independently (the shared selector did). Original R9 closure and approved R10 exceptions have credible bounded evidence; a passing finite corpus is not universal conformance proof. No full-audit restart or new platform requirement is justified by these limits alone.

Convergence: R9 closes the identified operation gaps except the constructor-nullability conflict. R10 resolves that conflict under approved revision 14, fixes the follow-up diagnosed branches, and accounts for the revision-15 FSL/year exceptions. In this behavior boundary, remaining work is independent specialist/validator reconciliation and exact-gate evidence accounting, not another implementation round.
