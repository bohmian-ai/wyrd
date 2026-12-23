---
id: TASK-007-R3
kind: remediation
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 4
requirements: [REQ-006, REQ-007]
parent_task: TASK-007
remediates: [FIND-TASK-007-7, FIND-TASK-007-8, FIND-TASK-007-9]
---

# Preserve saved range bindings and bound reopen reads

Original task: changes/active/wyrd-ui-refresh/tasks/TASK-007-query.md, S03b. Reviewed base: 7a875f1fb6175e4e5a22abfa48f640a7895b157f. Reviewed candidate: 3ff8fdfd16a5b5b92e9cf87f7bf710621558f5c3. Complete validated diagnoses and source locations are in findings-validation.md beside this task.

## Outcome and correction boundary

A reader can reopen range-bound work, run or switch views, reload the generated address and save another revision without changing its range declarations into fixed defaults. Asset reopening starts independent workbench metadata reads concurrently and has a focused guard for its actual call counts.

Use the existing Query URL/mapping owners in src/lib/query-host.ts, the load action in src/routes/t/[tenantKey]/query/+page.server.ts, and their Workbench consumer. Extend the existing ui-pages.test.ts route recorder and ui-pages.integration.test.ts save journey. Preserve TASK-003's asset API and server-owned persistence, revisions, authorization and population behavior.

## Gaps to close

- FIND-TASK-007-7, REQ-006/007: reopening a range-bound asset restores its roles, but sync emits concrete params without range mode; reload treats them as manual variables and a subsequent save persists that change. Preserve the mode through the existing URL/read/write/load flow, including edited SQL. Deliberately editing binds must still turn range following off. No new durable state is needed.
- FIND-TASK-007-8, implementation-plan.md:392–398: new save/asset-reopen branches have no mandatory count assertion or evidence-table rows. Add focused assertions using the existing route recorder and document the actual calls. This evidence gap alone requires no production change. Distinguish zero authored SQL execution from metadata RPCs and the existing associated-asset planning-only EXPLAIN.
- FIND-TASK-007-9, implementation-plan.md:392–398: load awaits the asset GET chain before starting independent list_tables and optional URL-selected profile reads. Overlap those existing operations while retaining describe after final SQL and the pinned query GET after its chart response. Ordinary promises/executor calls suffice; preserve bounded counts and refusal behavior.

Non-goals: no backend redesign, new API, migration, cache, scheduler, generic test framework, benchmark, full-suite requirement, or reopening findings 1–6. Keep chart settings, explicit manual typed binds, stale-draft retention, service_uid propagation, scoped cancellation and previous Query behavior intact.

## Observable closure

| Scenario | Findings / authority | Required observation and proof tier |
|---|---|---|
| Range-bound query or inline chart → ordinary sync → current-address reload → next revision save | 7; REQ-006/007 | Focused URL roundtrip assertions preserve range roles and edited SQL. Extend the real browser save journey to reread the saved revision through Analytics and verify range_start/range_end/bucket remain context declarations. Changing range still updates their resolved values. Deliberate manual-bind edits remain fixed variables. |
| Save and reopen route call accounting | 8; mandatory query audit | Existing route recorder asserts one POST/PUT on save, no unintended authored query execution, one GET for query/inline chart reopen, and exactly the dependent revision GET for a pinned-query chart. Assert one table list, conditional one describe and optional one profile, without duplicate reads. Update original task's page-to-queries table, including the associated-asset EXPLAIN exception. Keep existing real-server save/conflict proof. |
| Asset response remains unresolved while independent metadata starts | 9; mandatory concurrency rule | A controlled response-order unit assertion proves list/profile begin before asset completion, while describe uses the restored SQL and pinned revision fetch waits for the chart response. Assert unchanged counts and structured refusal handling. No timing threshold or performance harness is needed. |
| Existing stale-save and Service flow | 7–9; preserved REQ-006/008/010 behavior | Existing focused browser assertions still retain stale drafts/server revision, service_uid and exact population; scoped Cancel settles the real request, keeps no result and permits the next Run. |

## Focused verification

Use the existing test owners and managed setup. Confirm any added test names from source and record their exact focused selections; do not fabricate names or execution results.

```
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.test.ts -t 'Query'
mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'saves its work|Service Charts'
mise run ui:check
```

Run applicable format checks and diff checks for the touched files. Regenerate contracts only if a generator-owned input actually changes; this correction requires none. No Rust production change is prescribed. Record sandbox setup failures honestly and keep them distinct from assertion failures. Supplied execution evidence may close an execution limit, but the new assertions must cover the actual composed consumer paths.
