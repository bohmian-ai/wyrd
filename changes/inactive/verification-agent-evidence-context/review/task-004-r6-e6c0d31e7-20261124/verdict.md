# TASK-004-R6 review

**Verdict: FIX_REQUIRED.** The maintainer rejected the initial
SPEC_REVISION_REQUIRED handoff and directed creation of remediation under the
already approved scope. Four validated findings remain; none is waived.
The independent reports retain their original recommendations as review history.
Use [TASK-004-R7-close-cpp-cast-findings.md](TASK-004-R7-close-cpp-cast-findings.md)
for the correction and executable closure scenarios. Passing journeys and the
green differential suite do not close the reproduced defects or conformance gaps.

**Behavioral acceptance: not passed. TDD: VIOLATED (partial), preserved.**
FIND-TASK-004-10's unused-dictionary regression is closed. No historical RED
repair, production churn, benchmark or unrelated lifecycle redesign is requested.

## Immutable subject and authority

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping`.
- Wyrd base: `0b29b08c82ceecfaa0573329fafae9ab5dc6cac9`.
- Wyrd candidate: `e6c0d31e73f35c611245bc58f75b0597164d8344`.
- Arrow base: `ede787d7bf407ab4083e656e2859e3154c9bcf1c`.
- Arrow candidate: `081c0f82326848579ea4fdc3a94013fbd7352323`, actual checkout
  `/home/thorrester/Documents/GitHub/arrow-rs-cast-policy`. Independently
  confirmed as the published `bohmian/wyrd-production` branch tip.
- Pinned C++ reference: `apache-arrow-24.0.0`, commit
  `31b4b6c0a0a7e7c117312d285541a21446675ec6`; PyArrow 24.0.0.
- Both bases are ancestors. Reviewers read the two actual base-to-candidate
  diffs directly; no rebase correspondence is needed. Original cumulative Wyrd
  base remains `cebcf868973965e9d22880b7dfc973dd32711fcb`.
- Approved working spec revision 12, REQ-006/009, blob
  `d47206d38f48fb5c5eb7e0c95ef9607646a22e98`.
- [R6 task/evidence](../task-004-r5-0b29b08c8-20261124/TASK-004-R6-port-complete-cpp-cast.md),
  blob `319133b92d1ea5f2135525155d2b1bdada861822`;
  original `tasks/TASK-004-experiment-recording-sdks.md` and
  [R5 verdict](../task-004-r5-0b29b08c8-20261124/verdict.md) supply prior context.
- Finalized `design/schema-cast-root-cause.md`, blob
  `3e57554dce5615b9456b34a497a0ae6e5ec058cd`, and diagnostic supplement
  `design/schema-cast-semantics-analysis.md`, blob
  `02485fb7f77597861c1ef0c3e37d827c0d5f70e7`.
- Governing references: root and SDK AGENTS, task-review skill,
  `changes/spec-driven-development.md`, `TESTING.md`, maintainer/Rust/error
  guides, architecture authority map, Experiment section of
  `architecture/wyrd-design.md`, applicable Bifrost type and security boundaries.

Authority/packet documents are supplied working-tree versions identified by
hash, not claimed as committed candidate source. The five changed Wyrd
production/test/pin files match the candidate; the fork is clean. Both HEADs,
the reviewed files and spec/task hashes remained unchanged through review.
The prior uncommitted-subject BLOCKED report is superseded by this actual
acceptance review; the split intermediate commit is not the reviewed subject.

## Independent coverage and assignments

Root orchestrated execution and assembled this verdict; it did not act as a
discovery reviewer or validate its own findings.

- Fresh **behavior-rev**, Hypatia: Wyrd shared conversion, dependency pins,
  SDK publication/assertions, partial-call failure/completion and remaining
  repository rules; [task-review-behavior.md](task-review-behavior.md).
- Fresh **domain-rev**, Popper: substantial Arrow dispatcher/kernel port,
  numeric/temporal/encoded behavior, legacy compatibility and C++ corpus/harness;
  [task-review-arrow.md](task-review-arrow.md).
- Fresh **ponytail-rev**, Herschel: independent requirement/coverage and proposal
  validation against source, callers, C++ and actual probe output;
  [findings-validation.md](findings-validation.md).

The Arrow specialist is required by the substantial external kernel boundary.
Separate SQL, authorization, tenancy, queue-state, allocator, deployment and
platform specialists are omitted because those owners do not change. The
primary covers affected publication and failure seams; the validator confirms
these assignments leave no missing required specialist. No report is missing.
All retained findings originated in discovery and received fresh independent
validation; no validator-origin blocker needs an additional discovery pass.

Navigation: framework IPC adaptation → `ExperimentRun::log_table_ipc` →
`table::cast_batch` → existing blocking batch preparation → Bifrost publication
and `TableCall` completion fence. The new SAFE entry reaches the existing fork
dispatcher/context/kernels; legacy consumers retain their existing entry.
CodeGraph preceded Wyrd source tracing; the fork has no index.

## Reconciled coverage and findings

The single canonical requirement/scenario matrix and complete finding records
are in [findings-validation.md](findings-validation.md). They are incorporated
here without duplicating the task scenarios or creating another obligations
ledger. The validator confirms the following retained IDs:

- **FIND-TASK-004-12 — INCORRECT:** SAFE Float64→Int64/UInt64 conversion can
  accept saturated maxima where C++ refuses. The supported Int64 path can
  publish an altered value through explicit-schema log_table.
- **FIND-TASK-004-13 — INCORRECT:** timestamp→Int64 conversion parses irrelevant
  timezone metadata through the formatting path and refuses a C++-supported
  numeric conversion.
- **FIND-TASK-004-14 — MISSING:** four extension reference groups and their
  identity/dispatch behavior are absent; recording them as limitations does
  not satisfy the approved complete-operation promise.
- **FIND-TASK-004-15 — VIOLATION / EVIDENCE_GAP:** twelve invalid-UTF8 option
  cases disagree with C++ and are accepted by the harness's divergence rule.
  Zero `MISMATCH` markers therefore does not mean zero reference disagreements.
  Producing invalid Rust strings is not an acceptable correction.

Prior FIND-10 is CLOSED by owner-level selection-before-conversion assertions
and fresh shared/Python execution. Prior FIND-11 remains closed; it was already
allocated to cancellation proof, so new IDs begin at 12. Other unaffected
TASK-004 closures carry forward. No finding asks for new Bifrost types or SDK
schema arguments. No rejected proposal creates optional remediation work.

## Executed proof and limits

[execution-evidence.md](execution-evidence.md) records exact commands and results:

- Shared safe-cast test and focused Python, Rust and TypeScript publication
  journeys: PASS, one selected test each, using real repository Postgres for
  journeys.
- Differential: PASS for its acceptance rules, 50,540 executions; twelve
  actual `reference ok, rust Invalid` outcomes are deliberately exempted.
- Full arrow-cast: PASS 426 unit tests and 15 doctests.
- Pinned C++ cast suite: PASS 106/106.
- Dependency and workspace-hack checks, both range diff checks, ancestry and
  published fork identity: PASS.
- Focused numeric probe: FAIL 2/2 comparisons. Float64 2^63→Int64 returns
  `9223372036854775807`; Float64 2^64→UInt64 returns `18446744073709551615`.
  Pinned C++ refuses both as Invalid.
- Focused timezone probe: FAIL 1/1 comparison. Timestamp seconds with timezone
  `not-a-timezone`, values `[0, null, 1]`, converts to Int64 in C++ and is
  refused in the candidate.

The probes use the unchanged real comparison harness with temporary input
selection outside the repositories. Their failures establish candidate behavior,
not retrospective TDD RED. Other required format/lint/package/native-build
gates remain submitted implementation evidence. Python/Node natives and the
C++ binary were implementation-built; review did not rebuild them or establish
independent artifact hash linkage. Runtime coverage is Linux x86_64 only.
No benchmark, broad aggregate or other-platform execution is claimed.

No added/moved PostgreSQL, Scribe, object-storage or Vault wait appears in the
Wyrd diff. Existing blocking preparation and necessary dictionary selection
retain their owners; no whole-table validation copy or post-cast walk is added.

TDD remains **VIOLATED (partial)**: the initial dictionary failure masked later
shared precision/scale/time assertions, and new Python journey assertions
followed the production switch. Prior R5 history also remains. Passing tests
and review probes cannot rewrite that history.

## Contract decision and bounded next work

For FIND-15, either explicitly approve refusal of invalid non-null UTF-8 bytes
for string outputs despite `allow_invalid_utf8`, with those outcomes outside
the conformance claim, or retain full C++ output compatibility and reopen the
material representation boundary. Returning binary, replacing bytes or creating
invalid Rust strings cannot silently satisfy the current string-output promise.
For FIND-14, explicitly retain extension-aware identity/dispatch work or revise
the contract to the intended storage-type/array-only boundary. Record the chosen
behavior in REQ-006, finalized design and task through renewed approval. Review
does not select either changed contract.

Independently of that decision, FIND-12/13 require bounded fixes at the existing
numeric and formatting owners, permanent identical-input comparisons, shared
and Python publication assertions for supported Int64 outputs, then coherent
repinning and native integration. Preserve legacy behavior, Rust string safety,
the fixed dictionary selection and existing recovery/completion fences. Do not
restore guards, add a dispatcher, duplicate SDK casts or redesign lifecycle.

Convergence: earlier wrong-owner machinery and the dictionary regression are
resolved. The two SAFE defects were missed in the newly expanded R6 port;
extension/options issues expose an unresolved representation contract. This is
not a reason to restart unrelated task discovery or treat an earlier blocked
subject check as another failed remediation round.

## Maintainer correction and remediation handoff

The contract-decision discussion above records the initial review recommendation;
it is not a prerequisite for the remediation handoff. The maintainer explicitly
rejected withholding that task or asking to reapprove the implemented scope.
[TASK-004-R7](TASK-004-R7-close-cpp-cast-findings.md) covers FIND-12 through
FIND-15 under revision 12, preserves Rust string safety and the full approved
operation, and requires concrete evidence for any remaining representation gap.
It does not infer approval to discard findings or silently narrow conformance.
This correction changes review documents only; it does not implement, commit,
merge, push, deploy or launch another implementation review.
