# TASK-004-R5 review

**Verdict: FIX_REQUIRED.** The kernel-based root-cause correction is implemented:
strict and legacy casts share Arrow's dispatcher, numeric policy lives in its
kernels, and Wyrd's post-cast traversal is deleted. Retain only
**FIND-TASK-004-10**, narrowed to a valid dictionary input rejected because of an
unused fractional slot.

A public row whose value is 2.0, under Int64, is refused because its dictionary
also contains unreferenced 1.5. PyArrow accepts it as 2. Correct logical-value
selection at the existing Arrow dictionary owner; do not restore Wyrd guards or
restart the conversion/memory design.

**TDD: VIOLATED (partial)** for nested policy forwarding written before its
assertions. The recorded mutations establish assertion strength, not test-first
history. Primitive and Wyrd/public cases have their stated RED/GREEN evidence;
historical violations remain recorded. No historical RED repair is required.

## Immutable subjects and authority

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping`.
- Wyrd base: `f8dc335e953bb3cd23cda1d1f98d913d92d32f1c`.
- Wyrd candidate: `0b29b08c82ceecfaa0573329fafae9ab5dc6cac9`.
- Arrow base: `cc90137cae3ce946a77eff045df4440a800e02ae`.
- Arrow candidate: `ede787d7bf407ab4083e656e2859e3154c9bcf1c`.
- Actual Arrow candidate checkout:
  `/home/thorrester/Documents/GitHub/arrow-rs-cast-policy`, wyrd-production.
  The primary Arrow checkout still has the old source and was not reviewed as
  the candidate. Both refs/sources remained unchanged during review.
- Diffs: Wyrd `git diff f8dc335e9 0b29b08c8` (5 files, +145/-167);
  Arrow `git diff cc90137 ede787d` (8 files, +574/-108). Both base revisions
  are ancestors; no patch correspondence/rebase mapping is needed.
- Original cumulative Wyrd base: `cebcf868973965e9d22880b7dfc973dd32711fcb`.
- Approved working spec revision 11 REQ-006/009, blob
  `c32116cb83a0008711dc545a780f0b9f182dbfdb`.
- Reviewed R5 task/evidence blob `edebd74e50c8563e830d8e7e404c84e5b42f3180`:
  [TASK-004-R5](../task-004-r4-f8dc335e9-20261124/TASK-004-R5-preserve-dictionary-source-casts.md).
- Finalized root-cause design blob `fa98afc7a3120f2e5a13f5f97fbbdf4650644ec6`.
- Context: original TASK-004, prior R4 verdict/validated FIND-10, current direct
  maintainer alignment, root/SDK AGENTS, workflow/testing/maintainer guidance,
  applicable Experiment/client/Bifrost authorities and fork contribution/CI.

User-dirty architecture/packet files were preserved. Reviewed uncommitted
artifacts are identified by content hash rather than represented as committed
source. Review changed reports and one remediation task only.

## Independent assignments

Root orchestrated execution and report/task assembly, without acting as a
reviewer or validating its own findings.

- Fresh `r5_arrow_kernel_review`: dependency dispatcher, numeric arithmetic,
  policy propagation, legacy compatibility, relevant selection and temporal
  claims; [Arrow report](task-review-arrow.md).
- Fresh `r5_closure_review`: Wyrd integration/pins/hakari, actual SDK consumer
  paths, deletion, requirement/proof coverage and public preservation;
  [closure report](task-review-closure.md).
- Fresh `r5_validator`: independent authority/coverage/finding reconciliation;
  [findings-validation.md](findings-validation.md).

The primary authored the public probe; root executed it. Selection-related
questions and existing occupancy reuse received separate source confirmation;
no validator-origin issue is retained solely through its own discovery.
A kernel specialist is justified by the substantial external fork change;
additional SQL/security/queue-state/server-topology/platform specialists are
omitted because those owners are unchanged. Existing affected boundaries are
covered by the primary and selected specialist. Wyrd CodeGraph preceded source
tracing; the unindexed fork was inspected at its actual candidate worktree.

## Reconciled acceptance and reported differences

The validator's matrix/finding record is canonical. This summary does not add
requirements or substitute task wording for the approved behavior.

| Existing item | Result |
|---|---|
| R5 item 1: primitive strict policy and legacy compatibility | PASS. Float integrality and decimal remainder checks occur within Arrow conversion, with existing range/null/error behavior. Strict and legacy entries use one dispatcher; CastOptions/public signatures remain compatible. |
| R5 item 2: policy forwarding and recursive behavior | PASS structurally and for tested used-value cases. The consequence of validating unused physical dictionary values remains FAIL under FIND-10. |
| R5 item 3: actual Wyrd selection and publication | PASS for scalar/nested/decimal/used-dictionary rejection and exact/null/zero success, including accepted-prefix fencing. FAIL for a valid exact logical row whose dictionary contains an unused fraction. |
| R5 item 4: deletion/dependency/consumer integration | PASS structurally. Wyrd checker/temporary validation arrays are deleted; twenty patch entries, lock and generated workspace-hack resolve one new family; existing SDKs use the shared operation. |
| Original and R3/R4 unaffected closures | Carry forward. No changed queue, budget, runtime, cancellation, downloader, mapping, hardware or plot owner justifies reopening those areas. |

The task's statement that Arrow/PyArrow both cast unused dictionary values first
was an incorrect explanatory premise. Existing legitimate-conversion behavior
and the numeric reference comparison remain authoritative. Labeling the new
refusal conservative does not approve a supported-use restriction. R6 corrects
that bounded premise/implementation without adding general PyArrow parity.

Other reported differences were checked separately:

- A raw Arrow sliced List can include hidden fractional values, but the actual
  public Python path normalizes the selected range during IPC export. Fresh
  Python log_table reads back [[2]], matching PyArrow. No separate public
  regression is retained from the raw-kernel observation.
- The float-to-timestamp probe is unsupported by prior PyArrow safe cast.
  Candidate strict policy reaches an internal Int64 conversion and refuses it;
  the legacy Arrow entry is unchanged. No previously supported public temporal
  regression or new time-cast obligation was established. The behavior is
  disclosed, not represented as complete cross-library parity.
- Arrow pins Rust 1.98.1. Explicit mise-managed cargo +1.98.1 is an equivalent
  invocation of that fork's owner gate; Wyrd uses 1.99 for its own consumers.
  The reported 1.99 fork lint failure is recorded, not called a successful run.
  No allow/ignore/deleted gate or lowered owner check was introduced. Source
  compatibility/consumer checks remain separately required and provided.

## Executed verification and limits

[Exact fresh commands and observations](execution-evidence.md):

- Arrow strict cases PASS 3/3; full arrow-cast PASS 425 unit + 15 doc tests,
  using the candidate worktree and fork's pinned toolchain.
- Shared Wyrd cast PASS 1/1, nextest
  `b382023d-aa76-45bf-acc3-a47a03caac38`.
- Python publication PASS 1, 11.45 s; Rust publication PASS 1, nextest
  `379c1628-de94-42d9-b38d-25c80bcca2bc`; TS publication PASS 1, 7.31 s.
- Python format/lint/stub/type checks and TS format/lint/type checks PASS.
  TS typecheck runs its native build dependencies before the fresh TS journey.
- Both repository range diff checks and the working-tree diff check PASS.
- Public probe confirms unused-dictionary refusal, Python list-slice success,
  and unsupported PyArrow temporal baseline.

Other submitted Rust/fork lint, dependency/hakari and package/wheel results are
recorded task evidence rather than relabeled as independently rerun. Python
used the existing implementation-built native wheel; review did not rebuild it.
No broad aggregate, benchmark, peak-memory/throughput experiment or non-Linux
execution. No production source changes, commits or pushes occurred in review.

## Convergence and handoff

The earlier wrong-owner conversion design is corrected: one real Arrow cast
operation now enforces the policy and Wyrd no longer reconstructs conversion
semantics afterward. The remaining issue is a fix-induced logical-selection
regression at the dictionary adapter, exposed by the existing numeric reference
contract. It does not justify another Wyrd guard or a broad cast audit.

Return [TASK-004-R6-port-complete-cpp-cast.md](TASK-004-R6-port-complete-cpp-cast.md)
for that correction. Existing DictionaryArray::occupancy supplies referenced
values/null-key handling; exact mask/selection details remain implementation-owned.
Independent comprehension of R6: PASS. Preserve primitive/default/forwarding,
parent integration and prior source-backed closures. Review does not implement,
merge, deploy, push or launch another review.

Handoff update, 2026-11-24: the maintainer superseded the dictionary-only R6
with the complete C++ cast port under spec revision 12. The review and
comprehension statements above describe the earlier packet; they do not review
or validate the replacement implementation. Follow the revised R6 task.
