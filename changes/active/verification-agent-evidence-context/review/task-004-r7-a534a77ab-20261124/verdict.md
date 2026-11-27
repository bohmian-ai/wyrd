# TASK-004-R7 review

**Verdict: FIX_REQUIRED.** FIND-TASK-004-12, FIND-TASK-004-13 and
FIND-TASK-004-15 are closed. FIND-TASK-004-14 remains open for two validated
extension-dispatch paths: incompatible nested child identities bypass the
extension check, and registered empty extension casts can be refused by
premature storage registration. The four previously missing extension groups
are now covered; that closes their omission without proving the remaining paths.

Use [TASK-004-R8-preserve-extension-cast-context.md](TASK-004-R8-preserve-extension-cast-context.md)
for the bounded correction. Spec revision 13 settles the behavior, including
the approved invalid-UTF8 exception. No further specification approval is
required and no production implementation is launched by this review.

**Behavioral acceptance: not passed. TDD: VIOLATED (partial), preserved.**
Passing journeys, gates and the executed comparison corpus remain valid evidence;
they do not exercise the two retained extension inputs.

## Immutable subject and authority

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping`.
- Wyrd base: `e6c0d31e73f35c611245bc58f75b0597164d8344`;
  candidate: `a534a77abac73fe75a49a718c2229d86a0d07971`.
- Arrow base: `081c0f82326848579ea4fdc3a94013fbd7352323`;
  candidate: `a5c1d8aba0c74e5a316ed62646443afb374f5eb9`, checkout
  `/home/thorrester/Documents/GitHub/arrow-rs-cast-policy`.
  Published `bohmian/wyrd-production` tip independently matches that SHA.
- Both bases are ancestors. Reviewers read the direct prior-candidate to
  candidate diffs; no rebase correspondence is needed. Earlier cumulative
  context remains available from Wyrd `cebcf868973965e9d22880b7dfc973dd32711fcb`
  and the prior review records.
- Arrow C++ / PyArrow reference: 24.0.0; C++ source
  `31b4b6c0a0a7e7c117312d285541a21446675ec6`.
- Approved working spec revision 13, REQ-006/009, blob
  `f24867b62bab17da9432c74e2ea6dd2d3b42b389`.
- [R7 task/evidence](../task-004-r6-e6c0d31e7-20261124/TASK-004-R7-close-cpp-cast-findings.md),
  blob `3fdc956a04b545ea24b812e4cf659b0bb7b41d51`;
  finalized cast design blob `c8ec74c7c295d06a037968738f3fc3d5fda8cf31`.
- Original TASK-004, predecessor R6 and its validated findings, applicable
  AGENTS, task-review skill, spec-driven workflow, testing and maintainer/Rust/
  error guides, architecture authority map, Experiment publication and Bifrost
  output/completion authority govern this review.

Working authority is identified by hash; it is not claimed as committed source.
Unrelated dirty files remain untouched. The five changed Wyrd source/build
files match the candidate, and the Arrow checkout is clean. The candidate
commits and authority hashes remained stable through review.

## Independent assignments and navigation

The root orchestrated execution and assembled the verdict. It did not discover
findings or independently validate its own conclusions.

- Fresh **ponytail-rev**, Mill (`01a2109d-ed2a-7023-b66e-3a421980648b`):
  remediation closure, numeric/formatting corrections, shared and SDK delivery,
  dependency coherence, unchanged prior closures and affected repository rules;
  independently validated both specialist proposals and reconciled coverage in
  [findings-validation.md](findings-validation.md).
- Fresh **domain-rev**, Russell (`01a2109d-ed49-7042-a9b9-bd444440b37e`):
  materially new extension-field representation/recursive dispatch boundary
  and revised UTF8 comparator; [task-review-arrow.md](task-review-arrow.md).
  Discovery received no other reviewer's conclusions or intended verdict.

The Arrow specialist is necessary for the new field-aware boundary. Separate
SQL, tenancy, authorization, runtime/lifecycle, deployment and platform
specialists are omitted because those owners do not change; the primary covers
affected publication and failure seams. Validation confirms no missing selected
report or necessary expertise. Both retained manifestations originated in
specialist discovery and received separate source validation; there is no
unvalidated validator-origin blocker.

Navigation: framework IPC → shared `ExperimentRun::log_table_ipc` →
`table::cast_batch` → existing blocking preparation → Bifrost publication and
`TableCall` completion fence. Wyrd keeps its one SAFE DataType entry; the new
field-aware fork entry supplies extension context to the same cast machinery.
CodeGraph preceded Wyrd source tracing; the fork and C++ have no index.

## Reconciled coverage and disposition

The canonical requirement/scenario matrix, prior closure records, independent
proposal dispositions and complete retained finding are in
[findings-validation.md](findings-validation.md). They are incorporated as this
verdict's coverage record rather than repeated as another obligations ledger.

- FIND-12: CLOSED, numeric range checking prevents saturated Int64/UInt64
  acceptance; permanent reference and supported Int64 journey assertions pass.
- FIND-13: CLOSED, non-string targets bypass irrelevant timezone formatting;
  reference controls and shared/public numeric readback pass.
- FIND-14: OPEN, revised from missing groups to incorrect extension dispatch.
  Both manifestations share premature loss of extension context. The validator
  confirms the full-operation/recursive-evaluation authority independently of
  the four test groups; the unapproved nested limitation cannot narrow it.
- FIND-15: CLOSED under explicitly approved spec revision 13. Invalid binary
  refuses soundly as Invalid; the comparison reports only the approved
  success-versus-Invalid differences separately and fails other discrepancies.

The retained nested case uses List `[[0,1,3]]` with tinyint/Int8 children and
smallint/Int16 target children. C++ refuses TypeError; the Rust child path drops
the Fields, widens storage and constructs a smallint-labeled output. The empty
case casts `Struct<x:Int8>` to smallint: C++ returns a typed empty extension;
Rust checks unsupported Struct→Int16 registration first and refuses. Ordinary
empty Struct→plain Int16 must still refuse. These concern the general fork
operation, not a claim of Wyrd extension storage support or failed SDK journeys.

The validator executed PyArrow 24 on both exact inputs and controls. Rust
outcomes are deterministic, independently traced source results, not claimed
executed Rust reproductions. The passing corpus omits those exact inputs.
Permanent comparison regressions belong in the correction at the field and
recursive conversion owners; no second dispatcher or output walker is required.

Other original TASK-004 closures retain their documented dispositions and
authority limits, including dictionary selection, cancellation, accepted-prefix
failure fences, recording, snapshot helpers and portable sampling. No new FIND
number or unrelated remediation is introduced.

## Verification and limits

[execution-evidence.md](execution-evidence.md) records exact commands/results:

- Shared SAFE cast and Rust, Python and TypeScript focused publication journeys:
  PASS, one selected test each, real repository Postgres for journeys.
- Comparison: PASS over 51,095 executions, **50,999 agreements and 96 approved
  differences**, zero mismatches; 165 extension executions, 24 exception labels.
- Fork suite: PASS 427 unit and 15 doc tests; exact extension test PASS 1/1.
- Pinned C++ suite: PASS 106/106.
- Wyrd workspace and shipped-server Clippy; fork arrow-cast Clippy; Wyrd/fork
  formatting; Python formatting/lints/types; deps and workspace-hack: PASS.
- Both range diff checks, source identity/ancestry and published fork tip: PASS.

Implementation's final-pin native rebuild and remaining affected harness/
package gate records remain candidate-bound submitted evidence. Review used
existing Python/Node natives for focused journeys and did not independently
rebuild/hash-bind them. Actual runtime coverage is Linux x86_64. No other-platform
execution, benchmark or full aggregate gate is claimed. Initial helper/mise
invocation failures and successful corrected checks are disclosed in evidence.

The Wyrd diff adds no IO wait, validation copy, post-cast traversal, SDK cast,
runtime or lifecycle change. Existing blocking preparation remains the owner.

TDD remains **VIOLATED (partial)**. R7's timezone shared/Python assertions had
their RED masked by the earlier saturation failure; the extension unit test
was written after its production entry. Earlier disclosed TDD violations
remain history. Do not churn correct production code to manufacture past RED.

Convergence: R7 closes two concrete SAFE bugs, executes the omitted extension
groups, and settles UTF8 behavior under approved revision 13. Remaining work
is an incomplete extension-boundary correction exposed by two paths in the
new owner. R8 addresses that shared cause without reopening verified Wyrd
publication or asking to reapprove the full-operation scope.
