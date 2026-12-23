# R3 independent finding and coverage validation

## Subject and independent scope

- Base: `67861a593376a481ff10e64ac16a2ce9000ebdee`.
- Candidate: `9c2a71e48c69a2d10221e52e6ebbef097101e95d`.
- Approved working spec revision 11 REQ-006/009, blob
  `c32116cb83a0008711dc545a780f0b9f182dbfdb`.
- Reviewed R3 task/evidence blob: `18d25a8921bfc17ae8d90da64a016a11d8d85281`.
- Log-table design blob: `fc25f53e3ace0ac6422f95af6c01e731bad0d6de`.
- Shared preparation research/proposal blob:
  `fd2ae5f4a48bc8f6adb78c8b6133bf068c0121b2`.

The fresh validator read assigned requirements independently of the scenarios,
traced changed source through CodeGraph and the actual managed Arrow fork,
checked assertions and independently reconciled discovery evidence. Root ran
focused executions; this validator ran no builds or runtime tests and changed no
production source. Source and the identified authority artifacts remained at
the pinned identities during validation.

Discovery boundaries are [queue preparation](task-review-queue.md) and
[closure/lifecycle/SDKs](task-review-closure.md). Queue state, accounting and
four callers justify a focused specialist. The primary covers shared Run state,
blocking dispatch, cast semantics, SDK boundaries and remaining repository rules.
No SQL/security/server-topology/platform change warrants an additional specialist.
Missing broader specialists do not leave an assigned acceptance seam uncovered.

The validator raised focused cast questions; the separate primary independently
traced them, and root executed the primary's public SDK reproductions. Therefore
no validator-origin issue is retained solely on this validator's own discovery.

## Reconciled requirement and closure matrix

| Existing requirement/scenario | Result | Independent evidence |
|---|---|---|
| FIND-8; R3 item 1; REQ-006 canonical delivery | Technical PASS against the explicitly proposed retained/scratch boundary | `queue.rs:725–749::prepare_frame` acquires the existing frame charge before its sizing/build/encode closures; four caller paths converge. `body_bytes:302–365` selects nested child ranges and generated validity. Output capacity is charged through settlement. Existing overlap/split/retry/headroom assertions and fresh focused 4/4 execution support closure. |
| FIND-8; saturation/restoration and deletion | PASS within reviewed scope | Buffered pressure restores unsent rows; the saturated-admission test still drains. Sender no longer charges only after encoding; obsolete frame_leading/build_frame/fit are deleted. Owned queued-Arrow pressure loss is unchanged from the baseline and is not a demonstrated new recovery regression. |
| FIND-9; R3 item 2; shared table preparation | PASS for the assigned table flow | `experiments/mod.rs:1074–1099` pulls the iterator, decodes/casts through its mapping and stamps within spawn_blocking. Sender preparation at `sealed_sender.rs:144–169` measures/encodes on that pool. Reporting/ACK state stays in the shared operation. The IPC ownership change reaches both native wrappers. Fresh SDK journeys remain green. |
| FIND-10; R3 item 3; REQ-006 explicit schema preservation | FAIL | Scalar 1.5 refusal is fixed, but nested List/Struct casts bypass it and still publish altered values. The fix also refuses valid -0.0 to integer conversion. See the single retained finding below. |
| FIND-11; R3 item 4; REQ-006/009 partial-call fencing | PASS | Existing Rust publication journey now drops a call after the first batch is accepted, reads that prefix exactly once, refuses end(Finished), and reads Running status. The controllable iterator waits on a blocking worker; drop fences through TableCall. Fresh Rust journey passes and recorded fence-disabled mutation fails. |
| Original FIND-3 and six other original closures; unchanged task surfaces | Carry forward | Changed table/IPC paths were rechecked. Current three-SDK publication/portable journeys preserve explicit partial failure and equivalent input behavior. No changed downloader, plot, hardware, Mapping or repeated-end behavior justifies reopening unrelated prior closures. |

### Limits reconciled without new findings

The producer's background buffered-row/queued-Arrow sealing remains synchronous
on its async producer task. The original FIND-9 and R3 item 2 target the Rust and
IPC experiment-table flow and sender encoding. Those changed request paths now
use blocking dispatch. The background placement predates this correction, and no
separate newly violated scheduling contract or supported-use regression has
been established. It is disclosed, not silently claimed fixed, and is not added
as another blocking obligation through review.

Owned queued Arrow still settles a refused frame charge as loss. The baseline
also settled its sealing growth refusal as loss. A common pure preparation owner
does not by itself establish a new restoration promise for that distinct
existing owner. The assigned staged-row restoration scenario is covered.

The task and design explicitly still call the retained/scratch accounting
boundary proposed. The implementor reports a maintainer `/wyrd-implement`
invocation as approval; the visible review packet does not resolve that wording.
This review can establish technical conformity to that stated boundary, but does
not independently grant or silently record its approval. The final acceptance
record must identify the maintainer's disposition before claiming unconditional
FIND-8 acceptance. This does not restore the invalid Arrow-58/4× reasoning or
justify a new allocator, budget multiplier or reduced frame contract.

## Retained finding

### FIND-TASK-004-10 — INCORRECT / REGRESSION — schema-cast preservation remains incomplete

**Validation: CONFIRMED, with the original finding narrowed to the remaining
shared-owner cases.** Scalar fractional truncation is fixed. This is one bounded
cast-owner correction, not a new language-specific feature or blanket guarantee
that every Arrow conversion is lossless.

**Authority:** approved spec revision 11 REQ-006 requires explicit schemas to be
validated and supported typed values preserved without silent alteration. R3
item 3 requires preserving existing explicit-schema conversion/refusal behavior,
including legitimate conversions. List and Struct are supported by the shared
schema mapper (`wyrd-types/src/schema.rs:514–522`); these are not hypothetical
unsupported Arrow types.

**Locations:** `wyrd-client/src/experiments/table.rs:221–281::cast_batch/cast_column`,
particularly the outer scalar-type condition at 262–271 and totalOrder comparison
at 274–278. Python reaches it through `ExperimentRun::log_table_ipc:959–963`.

**Starting state and trigger:** a scientist logs a supported Arrow table through
Python with an explicit target schema:

1. A List<Float64> value `[1.5]` under List<Int64>, or Struct field `x: 1.5`
   under a Struct whose `x` is Int64. PyArrow's prior ordinary safe table cast
   refuses the lossy conversion. Candidate cast_column delegates the whole
   nested array to Arrow, then skips its fractional check because the outer
   type is List/Struct. Pinned Arrow cast/list.rs:286–300 recurses into child
   values through the same truncating kernel; Struct casting likewise recurses.
   Actual public readback is `[1]` / `{x: 1}` and the Run finishes successfully.
2. A scalar Float64 `-0.0` under Int64. The prior safe conversion succeeds as
   integer 0. The candidate round trip produces `+0.0`, and `distinct` compares
   float totalOrder, which distinguishes negative and positive zero. The
   candidate therefore returns experiment invalid input claiming a fractional
   value would truncate even though this conversion is legitimate.

**Expected:** refuse changed fractional nested values before publishing them,
while preserving valid exact conversions such as negative zero to integer zero.
If a later batch is refused after an accepted prefix, retain the existing shared
partial-call/end fence. No Python-only check or duplicate cast owner.

**Consequence:** scientific nested values can still be silently changed and
reported successfully; existing valid inputs can also fail after this fix.

**Proof:** the primary independently inspected both source paths and authored
public reproductions. Root executed them against the candidate's actual Python
SDK and real test server. Nested reproduction compared ordinary PyArrow .cast
refusals with successful candidate calls, Bifrost readback and finished statuses.
Signed-zero reproduction compared successful PyArrow conversion with the
candidate's `WYRD_EXPERIMENT_422_INVALID_INPUT` fractional-value refusal.
Exact commands and observations are recorded in
[the closure report](task-review-closure.md) and
[execution evidence](execution-evidence.md). These are not inferred solely from
unchanged passing scalar unit tests.

**Smallest correction boundary:** finish the existing shared Rust cast owner so
its validation reaches supported nested child conversions and checks numeric
conversion semantics rather than treating signed-zero representation differences
as fractional loss. Reuse Arrow conversion and existing schemas/offset/null
structure. Extend the existing cast test and Python publication journey with the
observed cases; no new SDK implementation or parallel suite. Preserve scalar
refusal, valid casts, nulls, row/field order and partial-failure behavior.

## Verification and process

Fresh root executions bound to this candidate:

- Existing focused queue selector: 4/4,
  `825031ab-6f54-447c-80c7-3dfa6f4c69ae`.
- Exact shared writer and scalar fractional-cast selectors: 2/2,
  `49ee9080-d25a-45eb-b57f-c537abc5e6b5`.
- Existing Rust publication/portable journeys: 2/2,
  `fa933e43-a529-4c27-abfe-333ccebfa984`.
- Existing Python publication/portable journeys: 2 passed, 15.31 seconds.
- Existing TS publication/portable journeys: 2 passed, 8 unselected, 9.82 seconds.
- Public nested and signed-zero reproductions independently expose the retained
  defect despite those green regressions. Additional format/lint/type checks
  and exact commands are in execution-evidence.md.
- Base-to-candidate diff whitespace check passed.

Behavioral acceptance remains **FIX_REQUIRED** because FIND-10 is incomplete.
FIND-8 is technically closed under its disclosed proposed accounting boundary;
this review does not settle that approval record. FIND-9 and FIND-11 close for
the assigned table flow. No new numbered finding is required.

**TDD: VIOLATED (partial).** Preserve the reported after-code FIND-8 body sizing,
ordering and restoration tests, separately from passing behavior. The earlier
headroom case was RED, FIND-10 scalar test was RED, FIND-9 dispatch is structural,
and FIND-11 needed proof rather than a new production fix. Later mutation proof
does not manufacture historical test-first compliance.

Convergence: the shared preparation and cancellation corrections now have
credible closure. The remaining bounded work is finishing schema conversion
preservation at its existing owner, not restarting table ingestion or expanding
the review into unrelated background queue redesign. No benchmark, measured RSS
bound, numeric throughput gain or cross-platform execution is claimed.
