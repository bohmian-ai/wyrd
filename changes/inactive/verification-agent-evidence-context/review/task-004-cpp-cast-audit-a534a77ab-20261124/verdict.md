# Complete Arrow C++ cast operation audit

**Verdict: FIX_REQUIRED for the pinned a5c1d8a subject.** Independent validation
retains **FIND-TASK-004-14 and FIND-TASK-004-16–28**: the known extension cause
and thirteen additional causes. All have source validation and actual
candidate-bound differential reproduction. This audit is not acceptance or
rejection of the concurrently developed newer fork commit.

Use [TASK-004-R9-close-cpp-cast-audit-findings.md](TASK-004-R9-close-cpp-cast-audit-findings.md)
as the consolidated correction handoff. It includes the previous extension
work and permits reuse of ongoing R8 fixes after verification, without duplicate
implementation or another sequential prerequisite. Revision 13 settles the
behavior; no further specification approval is required.

**Behavioral acceptance: not passed. Historical TDD: VIOLATED (partial),
preserved.** The existing corpus's PASS does not establish a complete port.

## Subject and approved scope

The maintainer explicitly requested an operation-wide audit after the R7
review found extension gaps beyond its passing corpus. This expands inspection
under the existing approved contract; it adds no product requirement or
specification approval gate.

- Wyrd candidate: `a534a77abac73fe75a49a718c2229d86a0d07971`, latest range
  `e6c0d31e73f35c611245bc58f75b0597164d8344..a534a77ab`.
- Arrow candidate: `a5c1d8aba0c74e5a316ed62646443afb374f5eb9`, latest range
  `081c0f82326848579ea4fdc3a94013fbd7352323..a5c1d8a`; cumulative port
  `ede787d7bf407ab4083e656e2859e3154c9bcf1c..a5c1d8a`.
- Pinned Apache Arrow C++ / PyArrow: 24.0.0; C++ source commit
  `31b4b6c0a0a7e7c117312d285541a21446675ec6`.
- Approved working spec revision 13 REQ-006/009, blob
  `f24867b62bab17da9432c74e2ea6dd2d3b42b389`; finalized cast design blob
  `c8ec74c7c295d06a037968738f3fc3d5fda8cf31`.
- Original TASK-004, R6/R7 and their validated findings, R8 handoff,
  applicable AGENTS, task-review skill, spec-driven workflow, testing and
  maintainer/Rust/error guides, Experiment publication and Bifrost native
  output/completion authority remain the governing references.

The contract explicitly includes all registered cast families, options,
evaluation/selection, validity, recursion, precision, overflow, parsing and
temporal behavior at the general fork boundary. It preserves legacy Arrow
entry behavior and Wyrd's existing supported types. The only approved
conformance exception is refusal of invalid non-null UTF8 for string output,
reported separately from agreement.

## Source movement and evidence binding

The live fork was initially clean at a5c1d8a, then acquired concurrent
implementation changes and advanced to `53ec40ef76b8f674732363ae0c6455c36d2cf3ce`.
Root invalidated diagnostic runs against the moving source, preserved those
changes, and isolated the originally selected commit in detached clean
`/tmp/wyrd-cpp-cast-audit-a5c1d8a`. All retained runtime probe results were
rerun from that snapshot, whose HEAD/clean status were checked throughout.
Discovery source was rebound through that snapshot or exact Git objects.

The immutable audit target remains a5c1d8a; it was not silently advanced to
the newer live commit. No verdict or closure is claimed for that newer work.
Wyrd candidate commit and supplied working authority hashes remained unchanged.
At final handoff, its live Cargo.toml/lock/workspace-hack were also being
repinned to 53ec40e by the concurrent implementation. Those working changes
are preserved and excluded from this audit; the recorded Wyrd subject is the
original committed a534a77ab, whose prior evidence remains available.

## Independent assignments and coverage

Root orchestrated execution and assembled this record; it did not discover
or independently validate its own findings.

- Fresh recursive/encoded **domain-rev**, Dewey
  (`01a210cb-195d-7491-9b2c-dff855e44344`): list variants, struct, map,
  dictionary, union/run-end and extension boundaries;
  [task-review-recursive.md](task-review-recursive.md).
- Fresh scalar **domain-rev**, Dalton
  (`01a210cb-1977-7262-ba0e-50067ec5e59e`): numeric, decimal and temporal
  registrations/kernels/options, parsing and formatting;
  [task-review-scalar.md](task-review-scalar.md). One focused follow-up filled
  the numeric/decimal formatting seam left implicit between assignments.
- Fresh operation **behavior-rev**, Ampere
  (`01a210cb-1990-7891-bca4-fd839883cbc6`): registration/API evaluation,
  binary/string/view/fixed-binary/boolean behavior, legacy routing and
  comparator/exclusion claims; [task-review-operation.md](task-review-operation.md).
- Fresh independent **ponytail-rev**, Hubble
  (`01a210ce-92f6-7483-8e1b-30c95464d008`): source validation of every
  proposal, authority/materiality, common causes, proof and combined coverage.

Specialists partition the material Arrow boundaries; no reviewer validates
its own discovery. Separate SQL, authorization, tenancy, runtime, deployment
and platform reviewers are omitted because these owners are unchanged.
Existing Wyrd shared/SDK failure and completion evidence is carried forward
from the identical candidate, not reopened as unrelated discovery.

Navigation: SDK Arrow input → shared `ExperimentRun::log_table_ipc` →
`table::cast_batch` SAFE entry → existing blocking preparation → Bifrost
publication and `TableCall` completion/failure fence. Fork API/context →
registration and field-aware dispatch → existing conversion kernel owners.
CodeGraph preceded Wyrd tracing; fork/C++ have no index.

## Executed evidence

[execution-evidence.md](execution-evidence.md) records exact commands, source
identity, selected counts, invalidated runs and corrected setup failures.

- Pinned baseline: PASS 51,095 executions, 50,999 agreements plus 96 approved
  UTF8 differences, zero mismatch markers; 119 executed group labels.
- Ten targeted probe groups: **733 executions, 271 mismatches** including two
  known14 failures, with positive/negative controls. These are execution
  counts, not counts of independent findings. No approved exception applies
  to these discrepancies.
- Root rebuilt the actual comparator against the detached candidate. Probes
  preserve physical source representations and run the unchanged Rust cast
  and real pinned C++ engine. Sparse mapped storage tests byte-offset capacity
  without populating or scanning a 2 GiB payload.
- Earlier same-Wyrd-candidate shared/three-SDK journeys, fork unit/doc tests,
  C++ suite and mandatory gates remain recorded in the
  [R7 execution evidence](../task-004-r7-a534a77ab-20261124/execution-evidence.md).
  They are not claimed newly rerun for this source-only audit.

Actual runtime platform: Linux x86_64. No benchmark, synthetic host load,
other-platform execution, production change, commit, push or deployment was
performed. Discovery diagnostics are current-candidate proof, never historical
TDD RED. Previously disclosed TDD violations remain unchanged.

The source-family audit and new diagnostics strengthen coverage beyond the
translated tests. They do not establish exhaustive agreement for every value,
physical layout or option combination.

## Reconciled findings, coverage and next work

The canonical coverage matrix, complete finding records, source-local
dispositions, proof limits and common-cause reconciliation are in
[findings-validation.md](findings-validation.md), incorporated as this verdict's
coverage record. No selected report or required boundary remains missing.

- FIND-14 remains the extension context/empty-evaluation cause.
- FIND-16–22 cover ordinary list selection, dictionary workflow, map sorted
  metadata, zero-width fixed-list length, child-nullability representation,
  listview evaluation and reference identity dispatch.
- FIND-23–24 cover valid NaN payload parsing and byte endpoint capacity/refusal.
- FIND-25–28 cover decimal-to-real arithmetic, SAFE Decimal32 precision,
  timezone offset grammar and decimal formatting scale sentinels.

All are INCORRECT under the existing REQ-006 general-fork promise. None asks
for new Wyrd types or an unrelated compute API. Every proposal originated in
discovery and received fresh independent validation. The validator revised
three boundaries: dictionary physical encoding is supporting evidence rather
than a separately reproduced acceptance defect; child-nullability correction
must preserve sound representation; capacity mapping must not force a breaking
public error variant. No production proposal was rejected or converted to
optional work; no finding originated in validation.

FIND-12/13/15 remain closed, including revision 13's expressly approved UTF8
exception. Other original TASK-004 closures retain the prior review's recorded
dispositions and authority limits. The new findings concern different branches;
they do not reopen Wyrd lifecycle, authorization, storage ownership or SDK
surface design.

Evidence limitations are distinct from these production defects: direct C++
Scalar::CastTo formatting is outside compute Cast; scalar-only translated
expectations and zero-chunk/container claims need accurate accounting; logical
dictionary comparison does not prove physical encoding equality. R9 includes
bounded completion-evidence corrections without requiring new public scalar/
chunked APIs or production edits solely to repair a proof claim.

Convergence: the wider inspection was explicitly requested by the maintainer.
It identifies missed original port branches, not thirteen new product promises
or thirteen fix-induced regressions. The passing corpus exercised too few
parameter/physical shapes to establish the earlier completion claim. R9
consolidates the diagnosed owner-level corrections and permanent regression
proof into one packet, preserves the concurrent R8 work, and requires a
coherent final pin and focused shared/SDK verification. This audit launches
no implementation, merge, push, deployment or further acceptance review.

The workflow's single bounded independent comprehension pass, Mencius
(`01a210e0-dd8e-7bf2-a3d2-85385bd4fcde`), read the approved requirements and
new R9 packet without implementation or audit findings and reported no concrete
comprehension gap. It adds no approval decision or separate readiness gate.
