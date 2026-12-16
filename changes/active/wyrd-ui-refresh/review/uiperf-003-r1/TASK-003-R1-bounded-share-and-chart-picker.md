---
id: TASK-003-UIPERF-R1
spec: SPEC-wyrd-ui-refresh
spec_revision: 5
original_task: TASK-003-saved-analytics.md
base: c76e32a839ecbeb143a008643963148abf5ad9a8
candidate: e48371ceaa8858a92e0a176fc5a40c9b9048480b
remediates: [FIND-TASK-003-17, FIND-TASK-003-18]
---

# Bound Share and make every picker page reachable

An engineer must be able to open Share without fetching every grant and add an authorized chart even when it is older than the first 100 results. Finish pagination through the existing SQL, contracts, BFF and controls. Preserve the request batching and statement reductions already achieved.

## Diagnosed gaps and correction boundaries

FIND-TASK-003-17 maps to UIPERF-003-3 and the maintainer's bounded/index-backed query rule. LIST_SCOPE_BINDINGS_SQL filters/indexes scope but has no LIMIT or cursor; list_scope_bindings fetches all results, and Analytics::grants/access_of return them to the Share drawer. Large own-scope grant sets therefore remain unbounded despite constant statement counts. Complete cursor-bounded access-list pages through the existing role-binding SQL and Analytics owner, owned wyrd-spec contracts and shipped projections, BFF and drawer. Use a tenant-leading index appropriate to the actual page predicate/order. Keep dependency authorization complete through a recipient-filtered batched lookup; a UI page must never stand in for the recipient's complete access state. Preserve grant/revoke authorization and the mutation response's ability to update the drawer without an extra GET or page execution.

FIND-TASK-003-18 maps to REQ-011 and UIPERF-003-4/5. The Analytics listing already returns next_cursor, but the picker BFF accepts no cursor and the dashboard component keeps only assets. With 101 readable charts, the oldest cannot be selected. Forward the existing cursor and expose user-driven bounded picker navigation. Keep each page a single listing request and retain selected pinned charts across page navigation. Do not eagerly download every page. The implementation note accepting the first page alone does not authorize dropping the supported add-chart journey.

Reuse current Analytics/listing owners and existing keyset conventions. No caches, materialized views, generic paging framework, new durable workflow or unrelated UI redesign. Preserve tenant isolation, permission/audit behavior, archived/pinned revision semantics, optimistic edits, Service family atomicity, one-request dashboard open and one mutation plus execution on save.

## Observable closure

| Finding / authority | Scenario and required observation | Narrow proof boundary |
|---|---|---|
| 17; UIPERF-003-3 | Populate more direct grants than a page can hold, plus many unrelated tenant bindings. Open Share, progress every page, and observe all authorized grants exactly once with an explicit bounded fetched/returned page. Tenant-role EXPLAIN uses the migrated index for scope and ordering. | Existing real-Postgres SQL plan and pg_analytics integration owners; assert actual SQL/page bounds as well as statement counts. |
| 17; REQ-009 | Grant a recipient whose dependency permission is beyond the first displayed grant page, then revoke a root grant. Existing access is recognized; no duplicate or omitted dependency grant; scope/source/role refusals remain exact. Mutation updates displayed access with one HTTP operation, no follow-up list GET or dashboard execute. | Existing pg_analytics handler integration plus UI action assertions; focused Share journey where necessary to prove paging/mutation consumption. |
| 18; REQ-011, UIPERF-003-4/5 | With at least 101 readable active charts, open dashboard view (zero picker reads), enter Edit, navigate to an older chart, add it, save and reopen. The exact pinned chart persists and renders. Each requested picker page makes one bounded backend listing request. | Existing ui-pages loader tests plus the real dashboard browser journey; include cursor forwarding and retention assertions. |

Use mise runners already owned by the repository. For affected SQL/handler tests: mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-server --test integration -E 'test(/pg_analytics::/)'; select the exact added SQL plan test with the same wrapper and -p wyrd-sql --lib -E 'test(=queries::auth::role_bindings::pg_tests::<test_name>)', replacing the placeholder with its actual full name in execution evidence. For UI units: mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.test.ts. For the affected real dashboard journey: mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'a dashboard reads every panel'. Record exact selectors for new scenarios; do not claim proof from zero selected tests.

Run affected format/lint/UI checks and codegen:check when changing wire projections; maintain required rustdoc including Errors and WyrdError contracts. Update the task's closure/count table honestly with bounded-page semantics and actual execution evidence. No benchmark harness or timing threshold is required by this remediation; preserve the existing measurement provenance and disclose any new measurements accurately. Return for focused immutable review; do not merge, commit or push as part of review.
