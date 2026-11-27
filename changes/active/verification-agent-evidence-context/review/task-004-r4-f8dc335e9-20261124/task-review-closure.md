# TASK-004-R4 independent closure review

## Immutable subject and scope

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping`.
- Base: `9c2a71e48c69a2d10221e52e6ebbef097101e95d`.
- Candidate: `f8dc335e953bb3cd23cda1d1f98d913d92d32f1c`.
- Reviewed `git diff 9c2a71e48 f8dc335e9`: shared experiment `table.rs` and
  Python publication journey only. HEAD remained the candidate.
- Authority: approved spec revision 11 REQ-006/009, original TASK-004, previous
  FIND-TASK-004-10 validation, R4 task/evidence, root/Python AGENTS,
  spec-driven workflow, maintainer guidance, TESTING, and the existing
  Experiment/client/Bifrost table flow. CodeGraph preceded code lookup.
- Assignment: fresh remediation discovery across FIND-10 closure and changed
  callers/consumers, supported conversion preservation, proof and scope.
  Root orchestrates executions; a separate validator must reconcile findings.

No production code or test was edited. Only this report and an external temporary
reproduction script were written. No concurrent build or test was run here.

## Closure matrix

| Existing obligation | Discovery assessment |
|---|---|
| R4 item 1; List/Struct fractional refusal | PASS for stated List/Struct examples. Shared recursion reaches numeric leaves and existing cases check invalid-input refusal and exact/null readback. |
| R4 item 2; signed-zero preservation | PASS: numerical subtraction produces zero for the cast-back value versus -0.0, avoiding the previous totalOrder distinction. The shared test and Python readback cover scalar/list zero. |
| REQ-009 and later nested refusal | PASS: existing Python journey retains scalar partial failure and adds an accepted list batch followed by a refused fractional list batch; reads prefix exactly once, refuses end and reads Running. Shared lifecycle code is unchanged. |
| Existing explicit-schema preservation; reported dictionary caveat | FAIL: encoded Float64 source under an explicit plain Int64 target is already accepted by the public adaptation/cast flow, bypasses the new check, publishes integer 1 and finishes. See remaining FIND-10 below. |
| Shared owner and deletion | PASS: one `cast_batch`/`cast_column`/`truncates` chain in wyrd-client; old scalar-only distinct check removed, no SDK validator or new Arrow fork/kernel added. |
| Other prior closures | Carry source-backed R3 queue/blocking/cancellation and original task closures forward. No changed allocation, runtime, transport, lifecycle or schema/wire definition warrants reopening them. |

## Shared implementation and preservation checks

`table.rs:223–270` keeps Arrow's cast kernel as the actual conversion owner and
maps refusal to the existing experiment invalid-input error. `truncates` at
283–329 inspects converted arrays without adding language-specific policy.

The List/Map single-child recursion reaches the same children that the pinned
fork casts. For ordinary List-to-List casts, the fork's
`arrow-cast/src/cast/list.rs:286–300` casts the values array and retains offsets
and nulls. Struct pairing at `table.rs:303–320` mirrors the fork's
`cast_struct_to_struct` (`arrow-cast/src/cast/mod.rs:2321–2400`): target fields
match by name if all exist, otherwise positional fallback. The same-order fast
path is equivalent to by-name matching. No concrete supported-use mismatch was
found in this pairing. Arrow remains responsible for supported conversions,
nullability and layout validity.

Numeric-leaf subtraction/zero comparison at `table.rs:297–301` fixes the prior
-0.0 over-refusal without a universal bitwise round-trip promise. Fallible cast,
subtraction and comparison errors map through the existing error boundary.
Changed Rust helpers have purpose/errors documentation; no dependency, public
signature, export or generated input changes.

## Proposed retained finding: FIND-TASK-004-10 remains incomplete

**Classification:** INCORRECT, incomplete closure of the existing conversion
preservation finding. This is the same shared cast owner and same fractional
refusal requirement, not a new dictionary storage capability.

**Authority:** REQ-006 requires explicit schemas to be validated and incompatible
conversions to fail without silent alteration. R4 requires preserving existing
explicit-schema conversion/refusal behavior at the shared owner, rather than
fixing only hard-coded outer examples. Existing Python Arrow Table adaptation
accepts the source format; the destination is the existing supported Int64 type.

**Exact locations:** `wyrd-client/src/experiments/table.rs:288–301` checks a scalar
floating/decimal source only; `322–328` recurses only if both source and cast
have one child. A Dictionary<Float64> source is not a scalar floating type and
has a child values array, whereas the cast Int64 output has no child. The check
therefore returns false. Actual consumer path:

1. Python `experiment.rs:1322–1355::table_stream` preserves a supplied Arrow
   Table and serializes its schema/data to IPC; no dictionary exclusion occurs.
2. `experiment.rs:1657` passes that stream and explicit target to the shared
   `ExperimentRun::log_table_ipc`.
3. `experiments/mod.rs:941–963` selects the explicit target before registering
   the output; `cast_schema` compares column names, and each decoded batch is
   cast to that target. It does not require the source type itself to have a
   durable wire form.
4. The pinned Arrow fork (`cc90137cae3ce946a77eff045df4440a800e02ae`)
   `cast/mod.rs:842–853` selects `dictionary_cast`, then
   `cast/dictionary.rs:310–317::unpack_dictionary` converts dictionary values
   with ordinary truncating cast options and gathers the result by keys.
5. Wyrd's new checker skips that differing representation, so integer 1 is sent
   to the ordinary Int64 destination and the Run can finish.

The fact that Dictionary has no registered Bifrost wire form is not an exclusion
for this path: registration consumes the explicit plain target. This is why the
implementor's reported risk cannot be dismissed solely as an out-of-scope source
type. No new categorical/dictionary destination or SDK option is requested.

**Concrete starting input:**

```python
source = pa.table({
    'value': pa.DictionaryArray.from_arrays(
        pa.array([0], pa.int8()), pa.array([1.5], pa.float64())
    )
})
target = pa.schema([('value', pa.int64())])
```

Expected: invalid input before publishing altered values, consistent with the
previous Python `source.cast(target)` refusal. Candidate: successful
`run.log_table(source, name='values', schema=target)`, Bifrost readback
`[{'value': 1}]`, finished Run. This changes the scientist's value while reporting
success; it is not just missing test coverage.

**Executable proof:** this reviewer authored
`/tmp/wyrd-r4-dictionary-cast-review.py`. Root executed it through the repository
lifecycle, comparing baseline PyArrow refusal against actual public SDK
publication/readback/status. Root reported exit 0 with:

```text
BASELINE_PYARROW_REFUSED Float value 1.500000 was truncated converting to int64
CANDIDATE_ROWS [{'value': 1}]
CANDIDATE_STATUS finished
```

Command:

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python /tmp/wyrd-r4-dictionary-cast-review.py'
```

**Smallest correction boundary:** complete the same shared numeric conversion
refusal for an existing encoded source converted to a plain supported target.
Reuse the installed Arrow dictionary decode/cast operations and the existing
shared check, rather than a Python-only validator or new conversion engine.
Preserve exact dictionary-to-integer conversions and nulls. Extend the existing
cast test and publication journey with fractional refusal and exact/null success;
retain the newly green nested, zero and partial-failure cases. The implementer
owns private kernel choices. Do not broaden this into arbitrary lossless casting
or a new supported durable dictionary type.

A separate validator independently traced the same public path and pinned
kernel; it owns final retention, not this discovery report.

## Evidence and process disposition

Root reported fresh candidate executions:

- Shared cast test PASS, nextest `772b39aa-04f9-44a4-994a-c6b2291495b2`.
- Python publication journey PASS in 11.82s.
- Rust publication journey PASS, nextest `f341f979-d691-4f74-a628-ec1fc7b8872f`.
- Python format/lint/type checks PASS.
- Public dictionary reproduction above confirms the remaining defect.

Submitted R4 evidence also records experiments unit tests 22/22 and Rust
format/lint/clippy checks. Passing cases establish their assertions; they do not
cover the encoded-source bypass. Root owns final execution/provenance details.

Current R4 TDD evidence supports representative scalar-zero and nested-list RED
before the common production correction. The Python old-wheel RED reaches the
nested-list refusal after correcting the test's unrelated output-name/schema
collision. That earlier mismatch is accurately disclosed as setup/test error,
not credited as RED. Later struct and Python-zero assertions did not each fail
independently; this is a disclosed limit, not a reason to demand artificial
history or more production churn for a common fix. Preserve prior rounds' TDD
violations separately; do not relabel them as erased by R4.

Recommendation: **FIX_REQUIRED**, retaining only stable FIND-TASK-004-10 for the
remaining encoded-source cast route. No further allocation design, broad audit,
new language implementation or benchmark is justified by this diff.
