# UIPERF-UNOWNED remediation review r5

PASS

## Immutable subject and scope

Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-unowned-r5.
Base: 570314d3b4eb919b5bdd912ede61884d68154e86.
Candidate: 85ece7fff8235d450e0a887f61f2ec6aafa64418, detached.
Remediation delta base: 068ddfc33b3969c4bcf6f8f6c329c5339d1a4569.
Prior reviewed candidate: d10625b2efdbe8027558796d76889fe3414a72b5.
Approved contract: SPEC-wyrd-ui-refresh revision 6, approved; spec.md blob
ed0578a551feacaa589fa0e16c027f5473281699, unchanged from r4.

Original task: changes/active/wyrd-ui-refresh/tasks/UIPERF-UNOWNED.md.
Original finding: review/ui-performance-audit/UNOWNED.md.
Closure requirement: review/uiperf-unowned-r4/verdict.md,
findings-validation.md and UIPERF-UNOWNED-R4-pin-root-statement-budgets.md.
Relative review paths are under changes/active/wyrd-ui-refresh.

Reviewed git diff 068ddfc33 85ece7fff, with git diff 570314d3b 85ece7fff
available as cumulative context. The delta base merges the prior reviewed
candidate with the integrated branch at 570314d3b. The latest delta changes only
the existing root capture test and its task evidence. Previously accepted
production paths are unchanged across that merge and the r5 delta; ancestry
and path correspondence support carrying forward r4 evidence.

This review addresses only the residual EVIDENCE_GAP on
FIND-UIPERF-UNOWNED-1. Implementation criteria (a)-(e) passed r4 and remain
closed. FIND-3 through FIND-7 remain closed; UNOWNED-5 and UNOWNED-11 remain
outside the assigned scope. No production redesign or performance dispute is
proposed.

Authority: current maintainer instructions; the revised wyrd-task-review skill
at /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/.agents/skills/wyrd-task-review/SKILL.md;
applicable AGENTS.md read-budget rules; changes/spec-driven-development.md;
agent_docs/index.md, rust.md and maintainer-style.md; TESTING.md;
implementation-plan.md hard rule 2; applicable Card envelope and Related Cards
architecture authority; approved spec revision 6; and the r4 remediation.

## Independent coverage and navigation

A fresh remediation validator independently checked prior finding closure,
assertion strength, capture boundaries, fixtures, task measurements and
execution evidence, and wrote findings-validation.md. The calling role
established immutable identities and reconciled that report into this verdict.
No new blocking finding required separate validation.

Separate domain, lifecycle, recovery, repository and abstraction specialists
were omitted because the two-file delta adds no production behavior, SQL,
contract, shared state or framework. The validator retained affected-boundary
coverage and verified that prior source-backed evidence remains applicable.

Navigation: pg_card_declaration_route.rs root-read test and authenticated HTTP
requests; StatementCapture in wyrd-testing/src/statements.rs; existing Card
route/service and SQL owners; task UI performance evidence; prior r4 SQL,
migration, consumer and journey records. Capture drains after each route's
response preserve separate by-reference and by-UID observations.

## Reconciled acceptance matrix

| Existing requirement | Implementation and proof | Result |
|---|---|---|
| R4 mandatory root budget per route at two sizes | pg_card_declaration_route.rs:6051-6052 defines separate (6 total, 5 data SELECT) budgets. Lines 6106-6141 retain separate route captures and count them; lines 6179-6184 assert both budgets at 1 and 1001 referencing Agents. Empty captures and additional captured reads fail. Supplied exact selector passed 1/1 at this candidate using repository Postgres. | PASS |
| Preserve equality, no-inbound and Card semantics | Lines 6185-6198 retain statement equality across sizes, no inbound relationship SELECT, Card equality, exact UID and absence of inbound/inbound_refs. The existing real HTTP/server fixture is preserved. | PASS |
| R4 evidence consistency and required before/after table | Task lines 404-415 and closure row at 433 agree with the assertions: 6 captured statements comprise 5 Card-data SELECTs plus COMMIT; BEGIN is not captured. Historical HTTP/SQL/Bifrost/waves/median measurements and provenance remain applicable because production behavior did not change. | PASS |
| Accepted implementation criteria (a)-(e), bounded/index-backed reads and journeys | Carried forward from r4: outbound-only roots, complete paged Data baselines, keyset related reads, live by-reference resolution and intake attribution. Existing request/statement pins and EXPLAIN evidence remain unchanged; no new SQL. Supporting migrations: 20260601000018_card_relationships.sql, 20261024000000_flat_card_identity.sql and 20261126070000_card_relationship_source_identity.sql. | PASS |
| Correctness, tenancy, audit, durability, contracts and proportionality | Prior accepted boundaries remain unchanged. Test rustdoc describes intent, invariant and panics; the test is not fallible, so Errors documentation is inapplicable. No public contract, generated projection, error type, cache, materialized view or framework is added. | PASS |

FIND-UIPERF-UNOWNED-1 is closed as validated in findings-validation.md. No
blocking finding remains and no remediation file is required.

## Verification, limits and convergence

The maintainer supplied candidate-bound orchestrator execution: the exact
selector pg_card_declaration_route::card_read_statements_do_not_grow_with_referencing_cards
passed 1/1 at 85ece7fff through scripts/postgres/with-test-postgres.sh using
repository Postgres. This is supplied execution evidence, not a review-time
rerun. The supplied review-uiperf-unowned-r5-checks.log ends exit 0 and records
workspace all-feature/all-target Clippy, server Clippy, TypeScript/native/package
checks, UI checks with zero errors/warnings and 194 passing tests, and codegen
synchronization. The focused Postgres result is separate from that log.

Review-time git diff --check passed for both 068ddfc33..85ece7fff and
570314d3b..85ece7fff; mise run fmt:check also passed exit 0. Broader SQL, SDK,
MCP and Python execution and latency
measurements are carried-forward records, not new runs. No benchmark, synthetic
load or new runtime suite was run. These limits leave no required proof gap
for the test-and-record-only correction.

R4 left one incomplete mandatory assertion rather than a production defect.
R5 makes that bounded correction and aligns its accounting record. No
fix-induced regression, missed implementation defect or expanding expectation
was established. The immutable candidate is accepted for this task review.
Source and tests were preserved; only the requested r5 review records were
written. No commit, push or configuration change was made.
