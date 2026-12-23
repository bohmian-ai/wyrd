# R5 independent coverage and finding validation

## Immutable subject and independence

- Wyrd base `f8dc335e953bb3cd23cda1d1f98d913d92d32f1c`; candidate
  `0b29b08c82ceecfaa0573329fafae9ab5dc6cac9`.
- Arrow base `cc90137cae3ce946a77eff045df4440a800e02ae`; candidate
  `ede787d7bf407ab4083e656e2859e3154c9bcf1c`.
- Actual reviewed Arrow production worktree:
  `/home/thorrester/Documents/GitHub/arrow-rs-cast-policy`. The primary Arrow
  checkout remains at the old pin and was not treated as candidate source.
- Approved working spec revision 11 REQ-006/009, blob
  `c32116cb83a0008711dc545a780f0b9f182dbfdb`.
- R5 task/evidence blob `edebd74e50c8563e830d8e7e404c84e5b42f3180`.
- Finalized root-cause design blob `fa98afc7a3120f2e5a13f5f97fbbdf4650644ec6`.

The fresh validator independently read requirements, prior FIND-10 context,
R5 expected behavior/evidence and source before reconciling the reports. Wyrd
CodeGraph preceded source lookup; the fork has no index and its actual candidate
files were read directly. Source/authority identities were rechecked unchanged.
This validator ran no builds or runtime tests and edited no production/test
source. Root executes checks; independent discovery reports are
[Arrow kernels](task-review-arrow.md) and [closure/consumers](task-review-closure.md).

The selected kernel specialist covers the newly changed dependency dispatch,
primitive arithmetic and forwarding. The primary covers Wyrd integration,
consumers, public behavior, proof and residual rules. No separate SQL/security,
server-topology, queue-state or platform specialist is needed for these changes;
no corresponding owner is changed. The validator independently checks their
coverage and proposed finding, including when much of the correction succeeds.
The public probe was authored by the primary and executed by root, so no
validator-origin question is retained solely by self-validation.

## Reconciled acceptance matrix

| Existing obligation/item | Result | Source and proof |
|---|---|---|
| R5 item 1; primitive numeric policy/default compatibility | PASS | Strict and legacy entry points share cast_with_context; CastOptions remains unchanged. Float integrality is checked in integral_numeric_cast and decimal remainder before positive-scale division. Existing range/null/error conversion is retained. Root freshly passes the three exact strict cast tests with the fork's pinned toolchain; submitted complete crate proof covers legacy cases. |
| R5 item 2; one policy through recursive dispatch | PASS structurally and for represented strict cases | Existing List/Map/Struct/Dictionary/run/Union paths pass CastContext to the same dispatcher, without resetting to public legacy defaults. Mutation evidence exercises dropped forwarding. Numeric width/null/zero/scale cases and source inspection support the policy. The valid-input consequence of evaluate-before-select remains FAIL under FIND-10 below. |
| R5 item 3; Wyrd policy selection, used-value refusal and partial call | PASS for represented cases; FAIL for unused dictionary input | table.rs:223–244 selects strict Arrow cast with safe:false and existing invalid-input mapping. Shared/Python assertions cover scalar/nested/decimal/used-dictionary refusal, exact/null/zero values and accepted-prefix fencing. Public unused-dictionary reproduction establishes a previously valid exact input is refused. |
| R5 item 4; deletion and connected compatibility | PASS structurally | Wyrd cast_column/truncates, round trips, subtraction/comparison arrays and copied container matching are deleted. Twenty patch entries, Cargo.lock and generated workspace-hack use one ede787d family; legacy CastOptions literals/API remain source-compatible. Existing shared operation and thin SDK wrappers are preserved. |
| Prior FIND-8/9/11 and unrelated original task closures | Carry forward narrowly | The changed cast/dependency/test paths do not alter the prior queue budget/frame/runtime, cancellation, download/hardware/plot/Mapping/end owners. No new concrete defect justifies reopening them. |

Root's final [execution evidence](execution-evidence.md) records exact fresh
commands and results. Passing reported examples is credible but does not negate
the independently reproduced preservation failure. No numeric throughput or
process-memory guarantee is inferred from the structural allocation deletion.

## Retained finding

### FIND-TASK-004-10 — REGRESSION — unused dictionary slots reject an exact logical conversion

**Validation: CONFIRMED, narrowed to the remaining supported public dictionary
input.** The former used-value truncation bypass is corrected. This remaining
case is a fix-induced valid-input refusal within the same cast preservation
finding and owning operation, not a new type feature or full PyArrow-parity
requirement.

**Authority:** approved spec REQ-006 requires existing Arrow conversion and
supported typed values to be retained with explicit-schema validation. R5
explicitly preserves exact values/nulls/negative zero and compares the agreed
float/decimal-to-integer cases with a pinned PyArrow safe cast. Its item 2
specifically includes unused dictionary values under the same reference
semantics. The task's explanatory assumption that PyArrow evaluates unused
values first is false; that premise cannot authorize refusal of an existing
valid input. The implementor disclosed the divergence rather than proving it
was approved.

**Location:** managed Arrow
`arrow-cast/src/cast/dictionary.rs:310–316::unpack_dictionary`, especially the
strict cast of array.values() at 315 before key selection at 316. Wyrd selects
it from `wyrd-client/src/experiments/table.rs:239–241`, with the explicit plain
target chosen in ExperimentRun::log_table_ipc before registration.

**Starting state/trigger:** the public Python caller supplies an Arrow
DictionaryArray with Int8 keys [1] over Float64 dictionary [1.5, 2.0]. The only
logical row is exact 2.0. It requests an explicit ordinary Int64 schema.
Dictionary wire-column registration is not involved.

**Expected:** log integer 2 and allow ordinary successful completion, matching
prior PyArrow safe conversion. If a key actually selects fractional 1.5, return
the existing invalid-input error. Retain legacy Arrow behavior, null/key handling,
negative-zero behavior and the existing accepted-prefix fence.

**Actual:** PyArrow 24.0.0 returns [2]. The candidate returns
WYRD_EXPERIMENT_422_INVALID_INPUT on unreferenced value 1.5 before publishing the
exact row. Candidate strict policy is invoked correctly, but over too broad a
physical dictionary values array. R4's former checker skipped the dictionary
shape and therefore did not refuse this exact logical input; the new rejection
is introduced by the kernel-policy correction.

**Independent causal trace:** Dictionary input survives the Python IPC bridge.
The shared explicit target is supported Int64, so absence of a Dictionary target
wire form does not exclude the input. Existing unpack_dictionary casts the
entire value array before take applies the keys. The new primitive strict
kernel rejects the unused fraction before selection can remove it. Both discovery
reviewers and this validator independently traced that path; it is not a missing
assertion inferred to be a defect.

**Executable consequence:** the primary authored
`/tmp/wyrd-r5-visible-cast-review.py`, and root executed it through the repository
lifecycle and public SDK. Root's observed output:

```text
PYARROW unused-dictionary [{'value': 2}]
WYRD_REFUSED unused-dictionary WYRD_EXPERIMENT_422_INVALID_INPUT …1.5…
```

This is the existing supported numeric conversion/refusal class, not time/string
behavior. No actual logical row requires information to be discarded. A
“conservative” refusal still changes which scientist inputs work and does not
satisfy valid-conversion preservation automatically. If the maintainer chooses
that changed behavior instead, it needs an explicit contract decision rather
than acceptance inferred from implementation.

**Smallest correction:** keep the root-cause fix and primitive policy in Arrow.
At the existing dictionary conversion owner, apply strict numeric policy to
values participating in the logical conversion to the supported plain target,
without rejecting the result because of unreferenced slots. Preserve the legacy
entry path and used-fraction refusal. Reuse existing Arrow selection/mask/cast
owners; DictionaryArray::occupancy already supplies a referenced-value bitmap
honoring null keys, so a new keys/validation framework is not justified. Exact
selection and allocation mechanics remain implementation-owned. Do not restore
Wyrd guards, add an SDK conversion copy, or prescribe a whole-input expansion
without assessing smaller existing-owner reuse.

**Closure proof:** extend the existing Arrow dictionary/nested test and Wyrd
shared/public conversion case with unused fraction→exact referenced row success;
keep used fraction refusal, exact/null/negative-zero conversions and later
refusal after accepted-prefix assertions. Reference actual selected logical
results against the existing pinned PyArrow oracle. No parallel suite, new
conversion engine or broad List/time rewrite is needed.

## Reported differences rejected as separate blocking findings

### Raw hidden List values

The strict fork kernel casts List.values() including retained hidden values,
which explains the submitted raw-Arrow refusal. However root's actual public
Python probe supplies [[1.5], [2.0]].slice(1), and both PyArrow and Wyrd produce
[[2]]. IPC encoding normalizes the exposed child range before the shared cast.
No material failure on the shipped public path was established. This observation
cannot support a separate Wyrd blocker or mandatory general List re-layout
under this bounded review. The raw fork behavior remains disclosed, without a
claim of full PyArrow parity.

### Float to Timestamp

Source confirms numeric→Timestamp uses an intermediate contextual Int64 cast,
so strict policy may refuse a fraction at that intermediate step. The new strict
entry documents propagation wherever such a conversion is reached, while legacy
Arrow entry behavior is unchanged. Root's baseline comparison shows PyArrow
Float64→Timestamp(us) is unsupported and refuses it; Wyrd also refuses it. No
approved original PyArrow success path is lost in that public comparison. An
intermediate rejected Rust implementation accepting it is not independently an
approved temporal-support promise. No separate new supported-use regression or
time-cast correction is retained.

### Toolchain recipe difference

The fork's checked-in rust-toolchain.toml pins 1.98.1, and its Cargo checks use
that owner toolchain. The task's illustrative Wyrd mise invocation incidentally
selected Wyrd Rust 1.99, which exposes the reported arrow-data lint. Explicit
mise-exec plus the fork-pinned toolchain is a legitimate equivalent invocation
for the fork owner, not a waived assertion or added lint allow. Wyrd's own
consumer build/lint evidence remains bound to its 1.99 toolchain separately.
Do not claim a 1.99 fork-Clippy pass; record the exact adaptation and limitation.
No independent cast blocker is retained merely from this version-dependent lint.

## Process, limits and verdict recommendation

Current R5 TDD: VIOLATED for recursive forwarding, as disclosed. The later
reverted mutation checks establish assertion strength, not test-first history.
Float/decimal and Wyrd/Python expected RED evidence remains credited for its
actual scope. Structural deletion does not need manufactured RED. Historical
earlier-round violations remain recorded.

Review/verification is Linux x86_64 only. No peak-memory measurement, benchmark,
non-Linux run or universal conversion-parity guarantee is established. The
validator made no production edits and ran no builds or runtime checks. Final
fresh execution results belong to root's execution record; submitted broader
checks must not be mislabeled as independently rerun.

**Reconciled recommendation: FIX_REQUIRED**, retaining only stable
FIND-TASK-004-10 for the unused-dictionary exact-conversion refusal. The earlier
wrong-owner root cause is now corrected: further work remains at the real Arrow
conversion owner. Do not restart Wyrd-side guards or the unrelated memory design.
