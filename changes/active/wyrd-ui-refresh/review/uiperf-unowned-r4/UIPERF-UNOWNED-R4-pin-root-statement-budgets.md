---
id: UIPERF-UNOWNED-R4
spec: SPEC-wyrd-ui-refresh
spec_revision: 6
original_task: changes/active/wyrd-ui-refresh/tasks/UIPERF-UNOWNED.md
status: proposed
---

# Pin the existing Card root statement budget

Reviewed base: b6cbc5f3cbd6f17716c85a9dae07aa028c4f7afd.
Reviewed candidate: d10625b2efdbe8027558796d76889fe3414a72b5.
Prior candidate: bc8c0d1a99cc544b947b904b0ab1e3d7c706d629.
Approved spec revision 6; blob ed0578a551feacaa589fa0e16c027f5473281699.
Stable finding: FIND-UIPERF-UNOWNED-1, residual EVIDENCE_GAP only.

## Diagnosed gap

The existing server integration test
pg_card_declaration_route::card_read_statements_do_not_grow_with_referencing_cards
captures both exact-read routes at 1 and 1001 referencing Cards, then compares
the combined statement vectors and excludes the old inbound SELECT. It never
asserts a numeric statement count, and it drops the route labels before comparison.
Adding the same extra SQL read to each route, or losing capture entirely, need
not fail. The task's derived five-SELECT root budget is therefore not pinned.

Authority: AGENTS.md Testing read-budget rule, implementation-plan.md hard rule 2,
and the r3 remediation requirement for captured root budgets at two sizes with
explicit numeric assertions. This is missing proof, not a claim that production
currently executes excess statements.

## Smallest correction boundary

Extend that existing StatementCapture test at the HTTP/server integration owner.
Assert the explicit expected captured budget separately for by-reference and
by-UID reads at both cardinalities. Keep capture accounting consistent with the
task's distinction between Card data SELECTs and transaction/session overhead;
make the numeric assertion reflect the actual capture convention. Retain the
response/identity, equality and forbidden-inbound-query assertions.

No production change, new harness or new test binary is required by this finding.
Preserve outbound-only get, complete paged Data baselines, keyset related reads,
live reference resolution, attribution, tenancy, permission/audit behavior and
all prior closed findings. UNOWNED-5/-11 remain excluded. Do not add a cache,
materialized view, framework, benchmark or broader performance requirement.

## Observable closure

| Finding and existing requirement | Closure observation | Verification |
|---|---|---|
| FIND-1 mandatory root budget | Each route at 1 and 1001 inbound sources independently matches its explicit numeric budget; empty capture or an extra fixed read fails. No inbound SELECT returns. | Existing real HTTP/server test with repository Postgres and StatementCapture. |
| FIND-1 evidence consistency | Task records exact passing selector and capture accounting; its stated root budget agrees with assertions. Existing latency table remains valid unless production behavior changes. | Update original task evidence only as needed. |

Run through the existing repository Postgres wrapper and mise:
mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all -E 'test(=pg_card_declaration_route::card_read_statements_do_not_grow_with_referencing_cards)'.
Run applicable format
and focused compile/lint checks for the test edit, plus git diff --check. Reuse
the accepted production, EXPLAIN, journey and latency evidence where unchanged.

Return the immutable candidate and focused execution evidence to the maintainer.
This record does not authorize implementation in the review checkout or Git actions.
