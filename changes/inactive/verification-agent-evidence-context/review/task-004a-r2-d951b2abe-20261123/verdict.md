# TASK-004 / TASK-004A-R2 — FIX_REQUIRED

The Python Mapping, native limitation-read proof and socket-cleanup findings are
closed. One independently discovered and validated original shared-client defect
remains: bounded queue pressure can permanently discard hardware enabled or
limitation metadata. A scientist can subsequently read disabled hardware state
while actual hardware samples exist. No SDK redesign is needed.

## Immutable subject and authority

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping`.
- Cumulative base: `cebcf868973965e9d22880b7dfc973dd32711fcb`.
- Candidate: `d951b2abe590bd1cb81a956d6ac4d2b21c669fe3`.
- Remediation base: `19995d10769fa08b1fda4aa027dfb5156f5877e0`.
- Original TASK-004 evidence candidate: `10d1d8e3a8d27650892d54aec05251efc1f4dac0`.
- Actual range: **13 commits**, 50 files, +9147/-155. The supplied 15-commit count
  differs from Git; identities and file totals are unambiguous.

[Subject](subject.md) records navigation, authority fingerprints and preserved
working-tree edits. Approved revision 11 leaves revision 10's TASK-004/004A
REQ-001–009 unchanged; its additional TASK-008 scenario is unrelated. Existing
approved alignment edits in changes/ and architecture/ were frozen as authority,
excluded from the implementation range and left untouched. Original task,
correction task and prior review/remediation references are in the subject.
Root/SDK/docs rules, spec-driven development, maintainer style, testing guidance,
and the owning Client model/Experiment and Bifrost tracking sections apply.

## Independent assignments and reconciliation

Fresh `task004ar2_validation` owns remediation closure, requirement/proof
applicability, prior language evidence, coverage sufficiency and independent
validation in [findings-validation](findings-validation.md).
It identified missing independent source coverage of the original shared
publisher/sampler, which the prior correction-only reviews treated as unchanged.
Fresh `task004_shared_boundary` therefore reviewed that concrete boundary across
the full supplied range, including failure/retry, queue, stop/drain, publication
reservation and existing owner reuse, in [task-review-shared](task-review-shared.md).
The validator independently traced its proposed finding through the writer,
sampler finalization and server read consumer before retaining it. No reviewer
validated its own new finding; the orchestrator did not act as a reviewer.

Prior primary/Python/TypeScript independent reports carry for unchanged native
records/context/errors, numeric/optional/schema parity, exports and consumers.
R1 input normalization and R2 fixture changes receive focused closure. No new
SQL/security/domain reviewer is needed: production SQL, authorization, tenancy
and durable storage owners are unchanged. Shared lifecycle/failure coverage is
assigned to the shared specialist; another reviewer would duplicate that scope.

The reconciled requirement-to-source/assertion/execution matrix is maintained
once in findings-validation.md. Its results are:

- Native Python reads/handle/input corrections and TypeScript values/conventions:
  PASS for their language boundaries, using applicable prior independent proof.
- Publication, exact associations, native table reuse, shared recording lifecycle,
  read/storage ownership and consumers/exports: PASS within reviewed scope.
- Hardware enabled/limitation metadata under queue pressure: FAIL, REQ-008.

## Finding and next bounded task

**FIND-TASK-004A-4 — INCORRECT** is the sole retained blocker. Diagnosis, exact
locations, supported trigger, consequence and independent validation are recorded
once in findings-validation.md. Initial or changed hardware metadata is discarded
when writer admission refuses it; unchanged later/final samples do not resend it.
The server correctly projects recorded metadata and cannot infer the missing state
from measurement rows. This affects all SDKs through their shared client owner.

[TASK-004A-R3: preserve hardware state](TASK-004A-R3-preserve-hardware-state.md)
bounds the correction to the existing sampler/writer admission seam. Retain
pending metadata until local acceptance, preserve bounded/nonfatal sampling and
explicit tracking failures, and prove recovery without host load. No new product
requirement, schema, endpoint or language-specific controller is introduced.

Prior findings **FIND-TASK-004A-1, -2 and -3 are CLOSED**. No error-code remap is
required: unsafe JavaScript JSON numbers retain the established shared snapshot
validation error. Previously reviewed Python keyword/value refusal differences
are unchanged and create no new blocker.

## Verification, TDD and convergence

Fresh strict focused native limitation-read execution passed **1/1**, treating
ResourceWarning and pytest unraisables as errors. Direct normal/exceptional
fixture unwinding checks confirmed a closed socket, stopped serving thread and
preserved original exception. Exact command and installed-extension provenance
limits are in [verification](verification.md). Cumulative/latest Git whitespace
checks passed; implementation paths and HEAD remained at the pinned candidate.

Recorded seven Python and seven TypeScript real-server/Postgres journeys,
original shared/Rust journeys and owning format/lint/type/codegen/package checks
are carried evidence, not fresh reruns. The new sampler defect is established by
independent source traces; no failing execution reproduction is claimed for it.
Only Linux x86_64 runtime evidence exists. Populated limitation read projection
uses a bounded native HTTP fixture; no real host produced that limitation.

Behavioral verification: **FIX_REQUIRED**. TDD compliance separately remains
**VIOLATED / partially evidenced**: original combined-scenario implementation and
post-fix TS assertions are preserved history. R1's proof over correct code needed
no fabricated RED; R2's warning-clean teardown RED/GREEN does not erase history.

Convergence: original Python fixes and the fixture correction are complete. The
new finding is a missed original defect exposed by filling cumulative review
coverage, not an incomplete R2 correction, fix-induced regression or expanded
expectation. Next work is one shared-owner metadata-retention correction and
focused proof. Broad suites/builds, providers, benchmarks, synthetic load and
other-platform runs were skipped. Review wrote reports/remediation only; no
implementation, authority, commit, push or deployment was performed.
