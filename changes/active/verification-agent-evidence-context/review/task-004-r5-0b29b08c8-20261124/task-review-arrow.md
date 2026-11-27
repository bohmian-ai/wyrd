# R5 Arrow kernel specialist discovery

## Immutable subject and scope

- Wyrd base `f8dc335e953bb3cd23cda1d1f98d913d92d32f1c`, candidate
  `0b29b08c82ceecfaa0573329fafae9ab5dc6cac9`.
- Arrow base `cc90137cae3ce946a77eff045df4440a800e02ae`, candidate
  `ede787d7bf407ab4083e656e2859e3154c9bcf1c`.
- Actual candidate worktree `/home/thorrester/Documents/GitHub/arrow-rs-cast-policy`
  on wyrd-production. The primary arrow-rs checkout remains at the old revision
  and was not used as candidate source. Candidate worktree was clean.
- Authority: approved spec revision 11 REQ-006/009, R5 task and evidence,
  finalized schema-cast-root-cause design, root AGENTS and task-review skill.
  Fork has no CodeGraph index, so its source was read directly. The review is
  discovery only: the fresh validator owns independent finding reconciliation.

Assigned boundary: strict primitive policy, preserved defaults/API, recursive
forwarding and reuse, arithmetic/null/range behavior, source-based allocation
cost, and the reported logical-selection and temporal differences. No source
edits, builds or runtime checks were performed by this specialist.

## Kernel and owner assessment

The root-cause correction is materially implemented:

- `cast/mod.rs:790–852` leaves CastOptions and legacy public signatures intact.
  Legacy cast_with_options constructs a false policy; the new strict entry
  constructs a true policy. Both call the same cast_with_context dispatcher.
  A stack-held crate-private CastContext carries the caller options and policy;
  its Deref preserves existing option access. No second type dispatcher exists.
- `cast_numeric_arrays:2611–2641` selects strict behavior only for floating
  source and integer target. `integral_numeric_cast:2647–2684` checks each value
  inside unary_opt/try_unary. Widening Float16/Float32 to Float64 is exact;
  Float64 stays itself. Finite nonintegral values are refused, negative zero is
  integral, and NaN/infinity/range conversion still use the same NumCast path.
  Safe true selects null replacement and safe false selects ArrowError.
- `cast/decimal.rs:718–830` keeps checked scaling/range behavior, adds an exact
  remainder check before positive-scale integer division, and preserves null
  handling. Scale zero has divisor one; negative scale remains the previous
  checked multiplication path. There is no decimal→float validation round trip.
- List, Map, Struct, Dictionary, run-array and Union forwarding all call the
  same contextual dispatcher. The public union_extract_by_type remains a
  legacy wrapper; strict dispatcher uses union_extract_with_context. No
  production recursive call resetting to cast/cast_with_options was found.
- The default option structure and public entry behavior remain source-compatible
  with existing exhaustive literals. Submitted crate tests retain default
  cases while the new strict cases exercise finite fractions, exact values,
  widths, range edges, nulls, decimal scales and forwarding. Parent executions
  are needed to substantiate runtime results; these source checks are not a
  claim that this specialist executed the tests.
- The strict loops allocate output normally, without Wyrd's cast-back array,
  subtraction array, comparison mask or a second Wyrd shape traversal. The
  extra policy check occurs in the existing conversion owner. No benchmark or
  numeric throughput gain is claimed.

No independent arithmetic, dropped-policy, legacy-default or duplicate-owner
blocker was found within this boundary.

## Remaining FIND-10 candidate: valid logical rows can be refused

**Classification proposed:** INCORRECT / supported-use REGRESSION at the same
existing FIND-TASK-004-10 boundary for unused dictionary values only, subject to
independent validator reconciliation. This is not a request for universal PyArrow parity.

**Authority:** REQ-006 and R5's supported explicit-schema preservation, exact
values/nulls remaining usable, and entry 3's differential comparison for the
agreed float/decimal→integer cases. The task's statement about Arrow/PyArrow
both evaluating unused dictionary values before selection is a factual premise,
not authorization to change prior valid input behavior when that premise fails.
The implementor explicitly records that PyArrow 24 accepts the cases below.

**Locations and causal path:**

- `arrow-cast/src/cast/dictionary.rs:310–316::unpack_dictionary` first casts
  the entire dictionary values array at 315, then selects keys with take at
  316. Under strict policy, an unreferenced dictionary value 1.5 causes the
  whole cast to fail even when the sole logical row selects exact 2.0.
- `arrow-cast/src/cast/list.rs:286–298::cast_list_values` casts list.values()
  at 292, then keeps the selected offsets at 295. Slicing a List may retain
  hidden values outside its logical rows; a hidden fraction makes the selected
  exact List fail. The same policy affects other container variants according
  to their existing forwarding/selection paths.
- The new nested test deliberately asserts these refusals (`mod.rs:12928`
  onward and `:13010–13012`), matching the recorded conservative choice rather
  than proving preservation against the reference for these inputs.

**Concrete scenarios:** dictionary keys [1] over values [1.5, 2.0], explicitly
cast to plain Int64, should retain the existing successful logical result [2].
A sliced List exposing only an exact row should retain that row's successful
conversion even when the shared backing child array also contains a hidden
fraction. PyArrow's prior safe conversion accepts both, as recorded by the
implementor; the candidate instead raises invalid input. Root's primary-authored public reproduction now confirms: PyArrow accepts the
unused-dictionary input as [2], while Wyrd returns experiment invalid input on
the unreferenced 1.5. This supplies the concrete shipped consumer consequence.

The raw sliced-List difference is **not retained as a separate blocker**:
root's same public probe sees PyArrow [[2]] and Wyrd [[2]], because IPC encoding
normalizes the exposed list range before shared Rust casts it. No separate
material shipped consumer path for the raw hidden-list refusal has been shown.
The raw strict Arrow API difference remains disclosed; it does not by itself
justify requiring a broader List rewrite or full PyArrow parity.

**Consequence:** valid scientist dictionary input is rejected according to
unused backing values, so two encodings of the same logical rows can behave
differently. Refusing extra valid inputs is a behavior change even when it cannot
silently publish an altered value.

**Smallest boundary:** preserve the demonstrated logical-input behavior in
Arrow's existing `unpack_dictionary` owner under strict policy. Enforce
fractional refusal on dictionary values actually selected by the logical input,
not unrelated entries, while preserving legacy entry behavior. Existing Arrow
selection/casting operations already define the needed value/key semantics;
no separate Wyrd post-validation is appropriate. Do not extend this finding into
an unsupported Dictionary destination feature or an unproven List regression. Use existing Arrow selection
operations/owners and the shared kernel policy, not a Wyrd-side fallback guard
or a second conversion framework. Existing reuse matters for the allocation trade-off: DictionaryArray::occupancy
at arrow-array/src/array/dictionary_array.rs:569–591 already produces a
referenced-values bitmap and respects null keys. The correction can inspect
that owner before adding a keys scan or expanding dictionary values to one
source value per row. Existing Arrow selection and validity operations remain
the right reuse boundary. Exact mask/selection mechanics stay implementation-
owned; do not require full row expansion when existing owners avoid it.
If the maintainer chooses the new conservative refusal instead, that is an
explicit contract decision and cannot be inferred from the implementation.

## Temporal forwarding: source-proven effect, no independent blocker retained

`cast/mod.rs:1932–1938` implements numeric→Timestamp by calling the contextual
Int64 cast first; Duration does likewise. A strict finite fractional float is
therefore refused while the final requested type is temporal. Legacy public
casts still use the false policy and are unchanged.

The task says this is not a new time-cast policy, but also requires the strict
policy to survive recursive conversion; the strict public entry documents that
it applies wherever conversion reaches a float/decimal→integer step. The
mechanism alone does not establish a supported prior-use regression. In
particular, actual baseline PyArrow support for Float64→Timestamp must be
checked rather than assumed. Root/primary are asked for that comparison.
Root's public comparison establishes that PyArrow itself refuses Float64→
Timestamp as unsupported and Wyrd also refuses it. Thus no existing PyArrow
success path is lost in that supported-consumer comparison. This specialist
rejects a separate temporal blocker and does not prescribe a policy-reset
exception. Document the new strict Arrow entry's intermediate-conversion effect
rather than claiming new time-cast parity.

## Verification and reporting limits

This specialist ran no tests/builds/benchmarks and made no production changes.
Submitted fork clippy uses its pinned Rust 1.98.1; the task's Wyrd-managed
Rust 1.99 command encounters a reported existing arrow-data lint. Root/primary
must reconcile owner toolchain and required checks explicitly; this report
neither silently waives a gate nor treats a different compiler run as identical.
TDD forwarding violation remains disclosed; mutation checks are assertion
strength, not historical RED. Only Linux x86_64 evidence is submitted.

The separate validator must independently check the proposed remaining FIND-10,
root's requested public evidence, coverage and specialist applicability. No
review verdict or task acceptance text was edited by this specialist.
