# R5 closure review: Wyrd integration and supported-input preservation

## Immutable subject and assignment

- Wyrd base `f8dc335e953bb3cd23cda1d1f98d913d92d32f1c`;
  candidate `0b29b08c82ceecfaa0573329fafae9ab5dc6cac9`.
- Arrow base `cc90137cae3ce946a77eff045df4440a800e02ae`;
  candidate `ede787d7bf407ab4083e656e2859e3154c9bcf1c`.
- The reviewed fork source is the clean production worktree
  `/home/thorrester/Documents/GitHub/arrow-rs-cast-policy`. The main Arrow
  checkout still points to the old pin and was not treated as candidate source.
- Scope: Wyrd integration/pins/native consumers, FIND-10 closure and its actual
  public input cases, legitimate-cast preservation, evidence, repository rules
  and unchanged closure boundaries. The separate specialist owns detailed Arrow
  numeric/decimal/recursive kernel correctness.
- Authority read: root and Python/TS AGENTS, task-review skill, approved spec
  revision 11 REQ-006/009, original TASK-004, prior R4 FIND-10 and verdict,
  finalized schema-cast-root-cause design, R5 task including implementation
  evidence, implementation execution/equivalent verification and applicable
  client/Experiment/schema guidance. CodeGraph preceded Wyrd source tracing.

This is independent discovery/closure review. The separate validator reconciles
findings. Root executes runtime checks. This reviewer ran no tests/builds and
made no production/test edits; only the report and an outside-repository public
probe were authored. Source identities remained pinned during inspection.

## Closure and coverage assessment

| Existing requirement/item | Discovery assessment |
|---|---|
| R5 primitive/recursive kernel policy | Delegated to the Arrow specialist; Wyrd selects the new strict entry as required. No retained claim here duplicates that full kernel audit. |
| R5 item 3; FIND-10 public conversion preservation | The represented scalar/List/Struct/Decimal/used-Dictionary refusal, exact/null/-0.0 and partial-prefix cases are covered by meaningful shared and public assertions. However an ordinary valid Dictionary input is newly refused because of an unused dictionary value; retain FIND-10 as incomplete preservation. |
| R5 item 4; source integration and deletion | PASS structurally. One coherent fork revision, existing Arrow re-export, one shared cast call and deletion of the Wyrd post-cast traversal. |
| REQ-009 accepted-prefix fencing | Existing Python publication assertions exercise scalar/List/Dictionary later refusal and exact prefix readback, refused end and Running. Lifecycle code is unchanged, so carry forward prior validated cancellation/partial-call evidence. |
| Prior unrelated original/FIND-8/9/11 closures | Carry forward. The Wyrd diff changes pins, generated workspace-hack, casts and Python tests, not queue budget/frame/runtime, download/hardware/plot/Mapping/end owners. No restarted full audit is justified. |

## Integration trace and mandatory deletion

`wyrd-client/src/experiments/table.rs:223–244::cast_batch` retains the identical
schema clone fast path, ordered name check, shared Arrow error mapping and
RecordBatch nullability construction. It now calls the existing Arrow re-export's
cast_without_fractional_truncation with safe:false. The post-cast cast_column,
truncates, cast-back/subtraction/comparison arrays, copied Struct matching and
source/output child-shape walk are removed along with their imports. Neither
SDK gains its own conversion validation.

`ExperimentRun::log_table_ipc` still takes ownership of the source IPC and selects
an explicit target before mapping decoded batches through cast_batch. It feeds
one shared table operation, so failures retain the existing accepted-prefix
fence. Python table_stream preserves Arrow Dictionary input through IPC; a plain
explicit target is selected before table registration. Dictionary source support
therefore does not require a Dictionary wire column.

A direct manifest/lock parse found all 20 bohmian-ai/arrow-rs patch entries at
ede787d7bf407ab4083e656e2859e3154c9bcf1c and one matching lock source. The old
cc90137 source is gone. Cargo.lock's remaining additions correspond to the
regenerated workspace-hack dependency list (miniz_oxide/sysinfo/windows), not a
new conversion dependency family. The workspace-hack change is generated,
reported as such, and its owning check is recorded green. No public SDK schema
option or declaration shape changed. Native consumers still enter shared Rust.

The Python publication test compares successful values/types with the ordinary
PyArrow safe cast and checks that fractional scalar/List/Struct/Decimal/used
Dictionary sources are refused by both implementations. The equality compares
unordered Bifrost results appropriately because those queries do not specify
row ordering. It also exercises a later Dictionary chunk refusal after an exact
accepted prefix. These are real consumer assertions, not a disconnected fake
fixture. Their passing results do not cover the unused dictionary entry below.

## Retain FIND-TASK-004-10: unused source dictionary values cause over-refusal

**Classification:** INCORRECT / supported-use REGRESSION; same existing cast
preservation finding, not a new Dictionary destination feature or full PyArrow
parity requirement.

**Authority:** REQ-006 and R5's legitimate exact-value preservation and numeric
reference comparison. R5 explicitly asks to test unused dictionary values under
the same reference semantics. Its explanatory premise that Arrow/PyArrow both
evaluate all values was false; it cannot override the preservation requirement.

**Exact cause/location:** Arrow
`arrow-cast/src/cast/dictionary.rs:310–316::unpack_dictionary` casts
array.values() under strict policy at line 315 before take selects the keys at
316. A fractional dictionary slot unused by every source row fails the whole
operation. Wyrd reaches it through `table.rs:239–241`, with the explicit ordinary
Int64 target selected in `log_table_ipc` before registration.

**Starting state and trigger:** a source DictionaryArray uses Int8 key [1] and
Float64 values [1.5, 2.0]. Its single logical row is 2.0. The caller asks public
Run.log_table for an explicit plain Int64 column.

**Expected:** exact row 2 converts and can be read back, matching the prior safe
PyArrow cast. A referenced fractional value must still fail. Legacy cast entry
behavior and shared error/null policy remain unchanged.

**Actual:** PyArrow 24 accepts the source and produces [2]; current Wyrd rejects
it as WYRD_EXPERIMENT_422_INVALID_INPUT because the unused slot contains 1.5.
No actual row requires fractional truncation. The conservative refusal changes
which existing input succeeds, even though it does not silently alter data.

**Public proof:** this reviewer authored
`/tmp/wyrd-r5-visible-cast-review.py`; root executed it through the repository's
service lifecycle and public Python SDK. The dictionary source is constructed
with DictionaryArray.from_arrays(Int8 [1], Float64 [1.5, 2.0]); the target is a
plain Int64 schema. Root reported:

```text
PYARROW unused-dictionary [{'value': 2}]
WYRD_REFUSED unused-dictionary WYRD_EXPERIMENT_422_INVALID_INPUT …1.5…
```

The probe also checks actual Run outcomes/readback for the sibling cases below.
It supplies observable results, not an assertion that the candidate passes.

**Consequence:** ordinary dictionary-encoded input that previously converted
exactly can no longer be logged under its explicit integer schema. It violates
existing numeric preservation without needing a new storage/type feature.

**Smallest correction boundary:** the strict dictionary conversion path inside
Arrow's existing cast owner must enforce fractional refusal on the values that
participate in the logical conversion, without letting unreferenced dictionary
slots reject a plain-target result. Preserve legacy entry behavior, used-value
refusal, null/key handling, exact/negative-zero conversion and option forwarding.
Do not restore a Wyrd post-cast guard or add language-specific conversion.
Re-use the existing Arrow nested/dictionary case and Wyrd shared/public cast
cases. A new allocator/framework or broad conversion rewrite is not requested.

## Reported differences not independently retained as blockers

### Hidden List values

The raw Arrow strict List path at list.rs:286–298 casts list.values() before
constructing the result, so the reported hidden-value refusal is source-backed.
However public Python serialization normalizes the selected list child range
before the shared cast. The probe's source [[1.5], [2.0]].slice(1) under List<Int64>
produces [[2]] in both ordinary PyArrow casting and actual Wyrd readback. No
public regression was demonstrated on the shipped input path. Do not require a
new List re-layout algorithm or broad PyArrow parity solely from that raw fork
observation under this bounded closure review. Disclose it as a limitation.

### Float to Timestamp

The fork's numeric→Timestamp path at cast/mod.rs:1932–1940 casts through Int64,
so strict forwarding also refuses a fractional Float64 there. Timestamp is a
supported destination in the Wyrd schema mapper. But the ordinary pre-migration
PyArrow safe cast of Float64 1.5 to Timestamp(us) is not implemented and refuses
it too; the public probe reports refusal from both. The legacy Arrow entry
remains unchanged. An intermediate rejected R4 Rust implementation accepting it
is not by itself evidence of approved original support or a required new temporal
conversion promise. No separate blocking supported-use regression was established.
Record the scope limit; do not expand R5 into a time-cast redesign.

### Fork Clippy toolchain

The fork checks used its checked-in Rust 1.98.1 toolchain, while the task's
Wyrd-managed recipe selects 1.99 and exposes an existing arrow-data lint.
The fork owner explicitly pins 1.98.1 and its contribution guidance runs its
Cargo Clippy checks there; current Wyrd compile/lint consumer proof still uses
the Wyrd toolchain. This is a disclosed recipe/toolchain difference, not evidence
that cast behavior, consumers or assertions were skipped. No lint allow/ignore or
boundary widening was added. Root/validator must retain the exact command and
limits rather than claim the 1.99 fork-Clippy command passed. This report does
not propose a cast code blocker merely from the different owner toolchain.

## Process and executable proof

R5 TDD is VIOLATED for recursive forwarding: implementation preceded its test.
The four reverted forwarding mutations demonstrate assertion strength, not
historical test-first execution. Float/decimal and Wyrd/Python expected REDs are
credible for their recorded scope. Preserve prior historical violations too.
The structural deletion/integration item does not need fabricated RED.

Root reports fresh Arrow full-crate PASS (425 unit + 15 doctests), strict
three-test selection PASS 3, Wyrd shared cast selector PASS 1 (nextest
b382023d-aa76-45bf-acc3-a47a03caac38), and Python publication PASS in 11.45s.
Python formatting/lint/typecheck and TS formatting/lint are green. Root owns
remaining Rust/TS journey/typecheck results and final command reconciliation.
This reviewer did not run builds/tests in parallel. No benchmark, peak-memory
measurement or non-Linux runtime proof was established. The remaining mandatory
SDK checks should be bound to real candidate evidence or executed through the
existing tasks; this reviewer did not waive them based on source alone.

Assigned-scope recommendation: FIX_REQUIRED, retaining only FIND-TASK-004-10
for the unused dictionary-source exact-conversion refusal. Source architecture
now addresses the earlier wrong-owner root cause; remaining correction stays
inside the real Arrow conversion owner rather than another Wyrd guard.
