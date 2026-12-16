# TASK-002 first remediation review — FIX_REQUIRED

## Immutable subject and authority

- Candidate: `571d0e4c242d90896fa9c7c475152a149627cd34`.
- Remediation baseline: `a7338de8c08ca55fe88c287f2ec573bb2e74a620`;
  implementation starts at `57cb468b7f1771a56414c935938673d11f394f5d` inclusive.
- Prior reviewed candidate: `5f1b600a656332403d2a8639998e25a6105d8c71`;
  original task base `12c424aeb439ed209a5df845d7bf772ad8410486`.
- Contract: supplied approved spec revision 9, REQ-010/013, original TASK-002,
  prior validated findings and the supplied R1 task/evidence.

Reviewed actual remediation and prior-candidate affected-path diffs; the
intervening TASK-003 merge remains an established baseline, not a new review
subject. See [subject](subject.md) for paths, navigation and fingerprints.
Production and supplied authority/evidence stayed unchanged during review.
Current maintainer instruction explicitly waives benchmark work and withdraws
FIND-TASK-002-9; no older instruction reinstates it.

## Independent scope and reconciliation

One **fresh ponytail-rev** independently checked findings 1–8 closure, all changed
owners/consumers/assertions, SDK public surfaces and affected repository rules,
and validity of carried-forward proof. One **fresh session specialist** checked
the materially changed public SessionTurn/SessionExchange grouping, adapters,
failure/cancellation and native replay. Their [session report](task-review-session.md)
and [independent validation](findings-validation.md) establish complementary
coverage. The validator independently source-checked the specialist's new
failure-status proposal; the specialist independently source-checked the
validator's new documentation proposal. Neither validated its own new finding.

No additional domain/repo/system discovery was needed: prior validated exact
identity/security/shared-owner coverage is carried forward where unchanged;
the fresh validator checked the small UID gate and actual hosted, language and
retry/recovery assertions. The only material new public state/lifecycle boundary
received separate session expertise. The coordinator did not act as a reviewer,
implement fixes, alter tasks/spec/architecture, commit or push.

## Reconciled closure matrix

| Existing obligation / finding | Source and assertion evidence | Result |
|---|---|---|
| REQ-013 mixed content / FIND-1 | Shared remote_output, distinct text/cells/media unit and hosted outgoing-request assertions | CLOSED / PASS |
| REQ-010 exact union / FIND-2 | Existing selection owner, pure union test and exact registered hosted union journey | CLOSED / PASS |
| REQ-013 originating call/group / FIND-3 | Single SessionExchange append, actual continued Chat request, ordered complete results and native media | CLOSED original defect; affected error status FAIL at FIND-10 |
| REQ-010/013 exact identity / FIND-4 | Tenant registration UID equality before connection; real replacement refusal/provenance/grant journey | CLOSED / PASS |
| REQ-010/013 public contracts and languages / FIND-5/6 | Public Rust/TS names and type use; real Python/TS declaration/execution/details/refusal assertions | CLOSED / PASS |
| Mandatory original item docs / FIND-7 | Three ToolId methods documented | CLOSED / PASS; newly changed helper docs FAIL at FIND-11 |
| REQ-010 retry/recovery / FIND-8 | Same-execution retry and stopped-worker/replica registered-source journey | CLOSED / PASS |
| Benchmark / FIND-9 | Explicit current maintainer waiver | WAIVED; no benchmark claimed |
| Unchanged REQ-010/013 dispatch/security/limits | Prior valid source/assertion evidence carried forward with its recorded limits | PASS bounded inherited coverage |

Exact source locations, scenarios, independently validated defects and minimal
corrections are retained once in [findings-validation](findings-validation.md).

## Retained findings and next task

**FIND-TASK-002-10** and **FIND-TASK-002-11** block acceptance. Original findings
1–8 are closed and finding 9 is waived; these two new issues were introduced in
the remediation. The behavioral issue changes a stored failed tool result into
a successful one when continued, including Anthropic's native error flag. The
other issue is narrowly required documentation on changed session proof helpers.

Follow-up: [TASK-002-R2-session-result-status.md](TASK-002-R2-session-result-status.md).
It preserves the completed R1 corrections and requires one focused session-status
repair/proof plus bounded documentation. No broad redesign or new product
requirement is needed. This is the first remediation review; no two-round
convergence escalation applies. Subsequent review should check these findings
and affected paths, carrying forward the valid original/R1 evidence.

## Verification and process

Behavioral verification: **FAIL** for the retained session-status defect.
TDD compliance: **VIOLATED (partial)**, preserving original history and R1's
exchange-field addition before RED. No historical RED reconstruction or code
churn is required to repair a process history that cannot be changed.

Fresh execution: **9 focused capability tests passed**, plus repository Postgres
migration setup. These comprise three media/session tests, two selection tests,
and four real MCP journeys; [verification](verification.md) records exact
commands and run IDs. Supplied C_REMOTE/Rust/public SDK journey and affected gate
results were independently assessed with their candidate/commit correspondence,
not represented as fresh reruns. No runtime counterexample for the new status
defect was added; its complete producer/storage/replay/native-provider path
establishes the failure through independent source inspection.

No benchmarks, full journey suite or broad rediscovery were run. The source and
supplied-document guard remained intact; final formatting checks are recorded
with the handoff. No implementation, merge, commit or push is part of this verdict.

The root-authored R2 task received a bounded independent comprehension pass by
the session specialist. Outcome, existing owners, preserved invariants, closure
proof and next action were understandable; no unsupported obligation or benchmark
requirement was found. Final `git diff --check` passed; HEAD and production tree
still match the fixed candidate, and supplied document fingerprints are unchanged.
