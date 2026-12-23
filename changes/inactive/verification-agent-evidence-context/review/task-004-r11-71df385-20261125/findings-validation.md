# Independent R11 findings validation

Recommendation: **PASS**. **FIND-TASK-004-29 is CLOSED**. No new finding,
remaining required probe, or material coverage gap was identified. This is the
fresh bounded remediation validator's assessment; the caller owns `verdict.md`.

## Immutable subject and authority

- Wyrd base/HEAD: `ff137838838bdc2a80622c41654a5f32ae859d48`, unchanged.
  The explicitly submitted candidate is HEAD plus only these overlay blobs:

  | File | Blob |
  |---|---|
  | `Cargo.toml` | `736a03eee563ce463da4f4903a0ff8595013244a` |
  | `Cargo.lock` | `34a685872f03f4fd5fc82ab2607071873d62fdc8` |
  | `crates/shared/workspace-hack/Cargo.toml` | `a2f2fb452576c608b07032e7f8e8bd54e2a86826` |

- Arrow base `ba5f9c27d4dccaf7e8fbcf88f023d06077ce3d9a`, candidate
  `71df385e7ca6d85230e8992d5c16c1496796823d`, clean checkout. Read the direct
  latest diff: three files, 27 additions and two deletions. The prior Wyrd pin
  `2cbf7f09cd9702dc5261420d5aa67e202d4031f5` differs from the Arrow base only
  in comparison code, as established in the prior validation; R11 adds the
  production correction and permanent cases to that lineage.
- Approved working spec revision 15: blob
  `fb62d3ee64fe40572bd29cb33fcd73fc5cd09389`, REQ-006/009. Working authority
  and the uncommitted overlay were explicitly submitted; no approval gap exists.
- R11 task with evidence: blob `736ef89dcad32645a7688c06e5ee2f0aacd4ee3e`,
  [TASK-004-R11](../task-004-r10-ff1378388-20261125/TASK-004-R11-preserve-utf8-capacity-refusal-order.md).
- C++ reference HEAD: `31b4b6c0a0a7e7c117312d285541a21446675ec6`,
  Arrow C++/PyArrow 24.0.0.

Read the task-review, ponytail/review and Rust/Python skills; root and applicable
SDK AGENTS; workflow; maintainer, Rust and error guides; TESTING; architecture
authority map; Experiment publication and Bifrost declared-schema sections;
approved requirements; original task; and prior R10 finding/verdict and affected
review evidence. CodeGraph preceded Wyrd navigation. Neither Arrow checkout has
a CodeGraph index. Unrelated dirty work is excluded and preserved.

## Closure of FIND-TASK-004-29

**Disposition: CLOSED, source and executed regression corroborate closure.**
REQ-006 requires the complete opt-in cast's evaluation/refusal semantics.
There is no new exception or category waiver.

At `arrow-cast/src/cast/mod.rs:2159–2185`, the conversion-only
FixedSizeBinary→Utf8View branch checks the existing capacity owner. If capacity
would fail and `allow_invalid_utf8` is false, it first calls the existing
`refuse_invalid_utf8(fixed.iter())`. Invalid non-null bytes therefore return
CastError/Invalid; valid bytes return the original OffsetOverflowError/
CapacityError. BinaryView and unsafe conversion retain the capacity refusal.
This matches the reference validation-before-capacity order in
`cpp/src/arrow/compute/kernels/scalar_cast_string.cc:496–540`.

`string.rs:374–394` retains the same validator implementation, now crate-visible;
its two existing binary/string callers remain. It skips null slots and stops
at the first invalid selected value. `FixedSizeBinaryArray::slice` slices both
the value buffer and null bitmap; its iterator reads that selected array.
The capacity helper still accounts for the buffer's absolute offset. No new
ownership, concurrency, unsafe-construction or persistent-state boundary exists.

The normal successful path adds only a constant-time capacity check. It does
not run the new validation call, build a second output, or copy the whole
buffer; it follows the existing binary/string conversion. On a capacity
failure, validation traverses non-null selected bytes only when required by
reference precedence. Legacy `cast_with_options` supplies `conversion: None`
and cannot enter this branch; Utf8/LargeUtf8 retain their prior path.

Permanent `corpus.py:2138–2151` cases use width `1<<20`, length 2049, a
read-only sparse mapping and a single written leading `0xff`. Ordinary
ErrorCategories #16/#17/#18 require respectively CapacityError, Invalid and
CapacityError for BinaryView, SAFE Utf8View and UNSAFE Utf8View. None is an
approved exception. The existing all-zero/full/sliced capacity cases remain.

The comparator at `cast_reference.rs:68–77,108–149,176–186,234–264` maps
CastError to Invalid and OffsetOverflowError to ArrowCapacityError, rejects a
different category or unexpected success, and compares successful types and
logical values. Exception handling requires an individually marked case and
either exact approved output or C++ success with Rust Invalid. An arbitrary
refusal cannot satisfy it. These assertions directly detect the original bug.

## Reconciled requirement/scenario matrix

This is the single R11 reconciliation. Unchanged historical rows retain their
source-backed dispositions in the [prior validation](../task-004-r10-ff1378388-20261125/findings-validation.md#reconciled-coverage-matrix),
without creating another full operation-audit matrix.

| Existing requirement/scenario | Implementation, assertions and actual evidence | Status |
|---|---|---|
| REQ-006; R11 §1; FIND29 mixed-failure precedence | Dispatcher and validator above; ErrorCategories #17 returns Invalid on both sides in implementation GREEN and fresh review comparator; behavioral RED reports the original wrong category | PASS — CLOSED |
| REQ-006; R11 §1 BinaryView, unsafe and valid-capacity controls | #16/#18 both CapacityError; existing #10/#11 Binary/Utf8 Invalid and #12–#15 full/sliced view CapacityError retain reference agreement; all 19 ErrorCategories executions agree, no exceptions | PASS |
| REQ-006; R11 §1 legacy, null, slice and normal allocation behavior | Conversion guard and existing selected/null-aware iterator; BinaryToString 600 executions including precise invalid-UTF8 exceptions; FixedSizeBinaryToBinaryOrString 84 and WithSlice 120 agree; fresh fork suite 429 unit + 15 doc tests passes; no new normal-path scan/copy by source | PASS |
| REQ-006; R11 §2 one coherent dependency family | Direct three-file overlay diff changes revisions only; parsed all 20 Arrow-family patch entries and all 20 lock entries at `71df385`; workspace-hack matches; fresh check:deps and workspace-hack pass | PASS |
| REQ-006; R11 §2 shared SAFE/stable error consumer | `wyrd-client` table.rs:225–247 still has one SAFE call and maps refusal to `WYRD_EXPERIMENT_422_INVALID_INPUT`; mod.rs:941–963 passes IPC batches through it; exact shared selector passes freshly, including typed success/nulls and exact stable-code refusals | PASS |
| REQ-006/009; R11 §2 delivery and completion | Unchanged Python/TS bindings consume shared conversion. Implementation native rebuild logs and three selected real SDK publication journeys pass. Python asserts PyArrow-derived decimal/NaN results and refused casts/readback; Rust/TS assert empty and multi-batch totals, multiplicity and accepted-prefix failure semantics | PASS — implementation executions independently inspected |
| REQ-006; R9/R10 closed operation findings and approved exceptions | Carry forward FIND14 and FIND16–28, R10 A1–A13 dispositions, rejected REE proposal and existing import/layout limits from prior validation. Only R11's affected branch/helper visibility changed; fresh full comparator has 55,010 rows, 137 precise approved differences and zero mismatch | PASS — prior closure plus affected regression proof |
| Original TASK-004 §§1–5; unaffected REQ-001–009 and prior closures | Carry forward original recording, mapping, downloader, plots, TableData, queue/sampler, cleanup and lifecycle evidence; FIND1–7/9–13/15 remain closed, FIND8 retains its authority-qualified disposition. Those owners are unchanged; publication journeys refresh the dependency seam | PASS — carried forward, no claim of fresh full-suite execution |

## Actual proof and limits

Read raw implementation outputs under `/tmp/claude-1000/r11/`: `red.log`,
`red-report.txt`, `green.log`, `green-report.txt`, `arrow-cast.log`,
`clippy.log`, `safe.log`, all three `j-*.log`, `py-setup.log`, `ts-build.log`,
`ts-build-testing.log`, `deps.log`, `hack.log` and `lints.log`. Checked actual
selected-test results, compilation/rebuild records and category report rows,
not only the task's PASS labels.

Independently inspected the main agent's fresh review outputs:

- `/tmp/wyrd-r11-review-reference.log` and `.txt`: 55,010 executions,
  **54,873 agreements**, **137 approved differences**, **zero mismatches**.
- `/tmp/wyrd-r11-review-arrow.log`: **429 unit + 15 doc tests passed**.
- `/tmp/wyrd-r11-review-shared.log`: **one exact SAFE test passed**.
- `/tmp/wyrd-r11-review-deps.log` and `-hakari.log`: dependency check passed;
  workspace-hack reports no operations and works correctly.

Exact commands and implementation-log provenance are in
[execution-evidence.md](execution-evidence.md). Native rebuilds and journeys
are implementation evidence, not new independent review executions. Each SDK
journey selects one passing test; Python 13.94 seconds, Rust 7.158 seconds,
TypeScript 6.951 seconds. Source assertions were checked against those selectors.
Workspace/fork lint success is recorded in the raw logs. Format and diff-check
success is recorded by the execution/task records; no separate format log was
supplied, and no independent format execution is claimed here.

No Cargo command was launched by this validator. Linux x86_64 is the executed
platform. No fresh native rebuild or journey execution by review, release build,
benchmark, broad gate, direct Scalar::CastTo comparison, universal physical-layout
equality or native zero-chunk-container conformance is claimed. Prior extension
import and layout limits remain, with no concrete newly affected discrepancy.
The fork-only oversized view representation is not added to Bifrost's supported
storage types. These disclosed limits do not leave a required R11 probe pending.

## TDD, independent coverage and convergence

**R11 scoped TDD: supported by available actual evidence.** The RED report has
55,009 rows and exactly the expected SAFE mismatch (#17); #16 already agrees.
`red.log` records a behavioral assertion failure, not a setup/build failure.
The earlier RED file timestamp and old dispatcher outcome precede GREEN's
recompilation of arrow-cast and passing run. The implementation record states
that production edits followed RED. These artifacts corroborate that sequence;
this validator did not observe the edit live or replay a historical source
snapshot. GREEN adds the unsafe #18 control, hence 55,010 rows. No test-first
RED is claimed for that subsequently added control.

**Aggregate historical TDD: VIOLATED (partial historical), unchanged.** Preserve
original Python/TS batched implementation and R3/R5/R6/R7 disclosures; R9's
identity-equivalence production-before-rerun, masked later NaN assertions and
missing Python publication RED; and R10's decimal-crash masking of later
exponent cases. Current GREEN does not repair these histories. No retrospective
RED or production churn is requested.

Selection: one fresh ponytail validator is sufficient for this remediation.
The affected recursive cast, shared validator and comparator are the exact
previously validated FIND29 boundary. Prior scalar/recursive/behavior coverage
is carried forward. There is no new material SQL, authorization, tenancy,
deployment, lifecycle or language-interface boundary requiring a specialist.
No new finding was proposed, so no additional focused finding validator is
required. The orchestrator supplied executions; this independent review assessed
their proof and closure.

Convergence: R11 completes the incomplete refusal-order correction diagnosed
in R10, at the existing owner, without expanding requirements. No operation-wide
audit restart is warranted. Final identity checks retain the submitted Wyrd
HEAD, three overlay hashes, approved spec/task hashes, Arrow candidate/clean
tree and C++ reference HEAD. Only this new validation report was written by
this reviewer; no production edits, prior-report edits, commits or pushes.
