# R4 independent finding and coverage validation

## Immutable subject and independent scope

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping`.
- Base: `9c2a71e48c69a2d10221e52e6ebbef097101e95d`.
- Candidate: `f8dc335e953bb3cd23cda1d1f98d913d92d32f1c`.
- Approved working spec revision 11 REQ-006/009, blob
  `c32116cb83a0008711dc545a780f0b9f182dbfdb`.
- Reviewed R4 task/evidence blob
  `5be70360b5ef5141af60f742eb1adbcfaa3b0a89`.

The fresh validator independently read the assigned requirements, R3 validated
FIND-10 and R4 scenarios, then traced the changed shared cast owner, actual
Python consumer and pinned Arrow fork. CodeGraph preceded code lookup. The
validator read [the independent closure report](task-review-closure.md) and
[root execution evidence](execution-evidence.md) before reconciliation.

Root orchestrates tests; this validator ran no build or runtime tests and made
no production/test edits. Source and identified authority artifacts remained
at the pinned identities. The cast-only change does not require another SQL,
security, queue or server-topology specialist. The primary and fresh validator
cover the changed conversion/SDK seam and proof; prior source-backed closures
carry forward without restarting the full TASK-004 audit.

## Reconciled requirement and closure matrix

| Existing requirement/scenario | Result | Independent evidence |
|---|---|---|
| R4 item 1; FIND-10; nested List/Struct fractional refusal | PASS for the required examples | table.rs::truncates now reaches numeric leaves; List/Struct 1.5 produce invalid input. Shared cast assertions and freshly rerun public publication journey cover refusal and valid exact/null readback. |
| R4 item 2; valid signed zero | PASS | Numerical difference compared with zero replaces floating totalOrder identity. The shared test accepts -0.0→0; public readback covers scalar and listed zero. |
| REQ-009; later nested refusal | PASS | Existing Python publication journey adds an accepted List batch followed by fractional List refusal; exact prefix readback, refused end and Running status remain asserted. Lifecycle code is unchanged; fresh Python/Rust publication journeys pass. |
| Existing explicit-schema conversion/refusal preservation; dictionary caveat | FAIL | The public input path accepts a Dictionary<Float64> source with a supported plain Int64 explicit target, but the checker skips it. Public persisted readback confirms 1.5 becomes 1 and the Run finishes. Same existing FIND-10 remains below. |
| Shared behavior and stale-logic deletion | PASS | One cast_batch/cast_column/truncates chain remains in wyrd-client; the outer scalar-only distinct check is removed. SDK wrappers, runtimes and transport remain unchanged; no duplicate language conversion policy or fork change. |
| Prior FIND-8/9/11 and unrelated original closures | Carry forward | Two changed files affect casts and Python assertions, not memory budgeting, shared preparation, scheduling, download/hardware/plot/Mapping/end semantics. No new concrete defect justifies reopening those owners here. This review does not revise prior authority/approval records. |

The listed scenarios and their current executions are credible but do not cover
the encoded-source path. The requirement is not exhausted by checking the two
previously reproduced top-level nested shapes.

## Retained finding

### FIND-TASK-004-10 — INCORRECT — encoded-source conversion still bypasses fractional refusal

**Validation: CONFIRMED.** This is incomplete closure at the same shared cast
owner and existing explicit-schema preservation requirement. No new finding ID,
new dictionary destination feature or universal lossless-cast guarantee is added.

**Authority:** spec revision 11 REQ-006 requires an explicit schema to be
validated and incompatible conversions to fail without silent alteration. R3/R4
carry preservation of existing supported conversion/refusal behavior and valid
exact conversions. Python's existing Arrow Table adaptation accepts this input;
the registered target in the reproduction is ordinary Int64.

**Locations:** `crates/shared/wyrd-client/src/experiments/table.rs:283–329`,
especially scalar classification at 288–301 and the matching one-child branch at
322–328. Public consumer: Python `experiment.rs:1322–1355,1626–1657` and shared
`experiments/mod.rs:941–963`.

**Starting state and trigger:** supply an Arrow Table whose value column is a
DictionaryArray with key type Int8, key 0 and Float64 dictionary value 1.5.
Call public Run.log_table with an explicit plain Int64 schema for value.
The former safe PyArrow table cast refuses the fractional conversion. Expected
Wyrd behavior is invalid input with no altered value published. Candidate
behavior is successful append of integer 1 and normal finished completion.

**Independent source validation:**

1. Python table_stream recognizes an Arrow Table and writes its original
   schema/data to IPC, preserving the encoded source. The explicit schema is
   passed separately; there is no dictionary exclusion at this boundary.
2. log_table_ipc selects the explicit target before registration, compares only
   column names through cast_schema, and maps decoded batches through cast_batch.
   Therefore an unrepresentable Dictionary *destination* does not make this
   supported plain-target conversion unreachable.
3. The pinned fork `cc90137cae3ce946a77eff045df4440a800e02ae` dispatches source
   Dictionary via `arrow-cast/src/cast/mod.rs:842–853` to dictionary_cast.
   `cast/dictionary.rs:310–317::unpack_dictionary` casts the dictionary values
   through the ordinary numeric kernel, then takes them by key. Wyrd uses
   cast options that permit fractional-to-integer truncation in that kernel.
4. truncates sees a Dictionary outer source, so its scalar floating/decimal
   predicate does not run. Source ArrayData has one child, while plain Int64
   output has none; the paired-child fallback also skips it. No later shared
   table/Run stage restores the original fractional value.

The primary independently traced the same chain and authored the public
reproduction; root executed it against the actual SDK/test server. Root's
[execution record](execution-evidence.md) reports:

```text
BASELINE_PYARROW_REFUSED Float value 1.500000 was truncated converting to int64
CANDIDATE_ROWS [{'value': 1}]
CANDIDATE_STATUS finished
```

The reproduction exits 0 because it asserts the defect; that is not a passing
acceptance result. This is concrete silent alteration of scientific input, not
an evidence gap or speculative unsupported type.

**Scope challenge resolved:** the implementor disclosed the dictionary route as
out of scope. Disclosure does not remove existing explicit-schema refusal
semantics. The source type need not be a durable Bifrost wire type when the
existing public conversion maps it to a supported target before registration.
Correction can reuse Arrow's existing decode/cast operations in the current
shared owner; it does not require enabling Dictionary storage or a new SDK API.

**Smallest correction:** complete the existing shared fractional-refusal path
for encoded numeric input converted to a plain supported integer target. Reuse
installed Arrow operations, preserve exact encoded conversions and nulls, and
keep current nested, signed-zero and accepted-prefix fencing green. Extend the
existing shared cast test and Python publication journey, rather than adding a
parallel suite or language-local validator. Private kernel choices remain with
implementation; no blanket bitwise or every-cast losslessness promise is implied.

## Proof and TDD disposition

Root's fresh candidate executions establish the existing assertions:

- Shared cast selector PASS 1/1, nextest
  `772b39aa-04f9-44a4-994a-c6b2291495b2`.
- Python publication journey PASS 1 in 11.82 s.
- Rust publication journey PASS 1, nextest
  `f341f979-d691-4f74-a628-ec1fc7b8872f`.
- Python formatting/lint/type checks and range diff --check PASS.
- Public encoded-source reproduction confirms the retained finding above.

Submitted experiments unit 22/22 and Rust fmt/lints/clippy evidence remain
submitted evidence, not newly executed by this validator. Python journeys used
the implementation's already rebuilt native wheel; its new nested/zero cases
pass. No broad gate, benchmark, peak-RSS or non-Linux result is claimed.

Current-round TDD evidence supports **PASS at the recorded scenario level**:
scalar signed-zero and nested List failures were observed before their common
production correction; the old-wheel public journey then failed at the intended
List refusal. The earlier output-name/schema mismatch was a test defect and is
not credited as RED. Struct and Python zero assertions were not each reached as
independent RED failures, as disclosed. Requiring every later assertion to fail
separately would add a new execution rule; it is not necessary to establish
those shared scenarios were test-first. Historical earlier-round TDD violations
remain unchanged and are not erased by this R4 assessment.

## Reconciled recommendation

**FIX_REQUIRED.** Retain only stable **FIND-TASK-004-10**, narrowed to the
encoded-source bypass. Required List/Struct and signed-zero examples now pass;
finish the same shared cast correction without reopening memory, runtime or
transport design. No optional hardening or unrelated cleanup is retained.
