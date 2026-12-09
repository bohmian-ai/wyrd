---
id: TASK-009-R1
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 4
original_task: TASK-009
findings: [UIPERF-009-1, UIPERF-009-2, UIPERF-009-3]
---

# Complete the expiration performance regression proof

Review subject: base ea8f60ea19f586a800f8f8a9b4e098ac030947d3; candidate 8dcddef24edceffcd3caffe0650d626573310dae. Original task: changes/active/wyrd-ui-refresh/tasks/TASK-009-expiration.md. Contract: approved revision 4 REQ-031 and implementation-plan.md hard rule 2, with the maintainer's explicit performance ruling. Detailed evidence and validation are in findings-validation.md in this directory.

## Outcome and correction boundary

An administrator lists a bounded page and changes one table's expiration policy with the required minimal work, and the tests catch a return of the original redundant read/reload behavior. The conventional implementation is already present. These findings require stronger proof at existing owners; they do not establish a production defect or authorize a redesign.

- UIPERF-009-1: table_expiration.rs list_expirable_page uses a tenant/cursor predicate, eligibility filter, active-row index and LIMIT. The task evidence substitutes returned-row and statement counts for the audit's requested plan inspection. Supply representative EXPLAIN evidence for the actual production query and its migration indexes. Include active eligible rows, retained/inactive rows and another tenant, with a continuation cursor. Establish cursor seek, active-row pruning and the work needed to return a page. A tiny-fixture sequential scan or returned-row limit alone does not answer this. No permanent assertion of an exact optimizer tree is required. If inspection reveals a real eligibility/scan defect, correct it conventionally at the existing SQL owner using indexable FQN ranges/exact names while preserving ordering and eligibility.
- UIPERF-009-2: ui-pages.integration.test.ts pins enhanced success/refused set and clear, but omits browser-invalid zero-request assertions and successful native set/clear fallback. Extend the existing real browser/server journey: attempt an empty or zero horizon through the actual Set control, assert zero backend calls and unchanged row/policy; then exercise successful forms with JavaScript disabled, assert authoritative displayed results and durable policy state for set and clear. Native fallback may perform its bounded listing reload. Preserve current enhanced request counts, refusal presentation, cursor state and row updates.
- UIPERF-009-3: pg_table_expiration.rs counts statements around leaf put/clear calls. A preliminary get_registered added back to the HTTP handler would leave these tests green. Pin counts around real authenticated HTTP calls at the existing server journey boundary for set, overwrite, clear and repeated clear. Each must perform exactly one expiration-domain statement. Distinguish unchanged authentication, tenant binding/transaction control and asynchronous audit costs. Keep the useful SQL leaf/concurrency tests; do not replace them with a disconnected mock or string check.

## Closure scenarios and verification

| Finding | Observable closure | Narrowest credible proof |
| --- | --- | --- |
| UIPERF-009-1 | Actual list query seeks from a cursor and prunes inactive registrations with bounded eligible-page work; no count query or page-draining loop | Representative repository-Postgres EXPLAIN inspection, plus existing SQL/HTTP pagination tests |
| UIPERF-009-2 | Invalid enhanced input makes zero backend requests; successful non-JavaScript set/clear preserve durable state and render correct results; enhanced edits still make one mutation and no reload | Existing real browser/server expiration journey |
| UIPERF-009-3 | Real HTTP set/overwrite/clear/repeated-clear each execute one expiration-domain SQL statement; inserting a preliminary handler read would fail the assertion | Existing wyrd-testing server expiration journey with SQL observation at the handler boundary |

Use the existing runners from TASK-009: `mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p vala-sql --test integration -E 'test(/pg_table_expiration::/)'`; the corresponding wyrd-testing `--test server -P journey --run-ignored=all -E 'test(/expiration::/)'` with repository migrations; and the existing WYRD_UI_INTEGRATION=1 UI page test filtered to the expiration journey. Run only the affected focused tests and applicable format/lint/type checks; regenerate/check contracts only if changed. Record actual execution results and any external limit honestly.

Update the original task's performance evidence with the plan results and assertion locations. Keep the before/after table's measurement scope and exclusions explicit; do not replace honest route medians with unmeasured browser claims. Preserve authorization, audit staging, tenant isolation, not-found precedence, registration locking, commit durability, deployment policies and Forge behavior. No cache, materialized view, framework, endpoint, benchmark lane, broader journey suite or new product requirement is part of this remediation.
