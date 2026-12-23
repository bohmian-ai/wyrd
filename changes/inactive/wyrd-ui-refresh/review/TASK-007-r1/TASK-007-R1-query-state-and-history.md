---
id: TASK-007-R1
kind: remediation
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 4
parent_task: TASK-007
requirements: [REQ-006, REQ-026]
remediates: [FIND-TASK-007-1, FIND-TASK-007-2, FIND-TASK-007-3, FIND-TASK-007-4, FIND-TASK-007-5]
---

# Preserve authored investigations and complete history authorization

Original task: `changes/active/wyrd-ui-refresh/tasks/TASK-007-query.md`. Reviewed base: `64c0668ab3d5f215ec086f8eb940bf74267aafa6`. Reviewed candidate: `1e377e7a122854d28e9b36ad6c892b3c89adaeb8`. Diagnosis and exact evidence are in findings-validation.md; the final scope/coverage record is verdict.md in this directory.

## Outcome and correction boundary

An engineer can author typed query parameters, reload/share edited SQL and binds, inspect Results/Details without losing chart settings, and cancel a real executing query with credible journey proof. Retained profiles never become accessible after any original source right is revoked, including when source authority exceeds the current document cutoff.

Use the current owners: Workbench's bind/query state, query-host readQuery/writeQuery and typed run form, ChartBuilder/shared Chart definition, production browser/server fixture and query lifecycle controls, Oracle QueryProfile's bounded snapshot/recorder and server retained-profile authorization. No new query engine, state store, transport, generic framework, or product source-count limit is needed. Keep fixes at these owners and route existing consumers through them.

The implementation gaps are:

- FIND-TASK-007-1: Workbench editBind preserves existing numeric/boolean types but turns every nonempty new bind into a string. Support unambiguous string/number/boolean/null authoring through the existing typed form, including changing a value's type without editing a URL or rewriting SQL with casts.
- FIND-TASK-007-2: SQL/bind edits do not reach the existing URL serializer until another control or successful run calls sync. Synchronize edited investigation state so reload/share restores it and editing causes no data reads.
- FIND-TASK-007-3: ChartBuilder owns ephemeral settings and is destroyed when switching views. Keep the current result's chart configuration across view transitions; initialize appropriately for a genuinely new result/example. Preserve the approved mock's lifecycle without introducing durable save behavior.
- FIND-TASK-007-4: recorded cancel proof holds the POST before the BFF receives it. Supply focused proof through a real accepted/running query and production browser/BFF/SDK/server lifecycle. This gap alone requires evidence, not production churn; change code only if that proof reveals a defect.
- FIND-TASK-007-5: QueryProfile::document truncates source permissions at 64, while reopen checks only that truncated set. Never retain reopenable history with incomplete source authority. Preserve complete source authorization or fail closed for history when bounded representation is unavailable, leaving original query success intact. Preserve bounded immediate/retained handling and visible recording-loss semantics; do not remove bounds blindly or add a new query/table-count restriction.

Affected consumers are Query workbench users, shared typed query form/protocol consumers, and HTTP/MCP/SDK retained-profile readers. Preserve ordinary creator or explicit history authority AND all current table/Card/payload rights, key ceilings, tenant separation, redaction, same-execution capture, successful results under recording loss, and no SQL reexecution on reopen. Shared RecordTable's accepted authored-SQL treatment and TASK-004 semantic assertions remain intact.

Non-goals: TASK-003 shared save/Service-population integration, TASK-009 physical expiry, a new profiler design, changing approved examples or approximate-p95 ruling, expanded SQL semantics, benchmarks and broad refactors.

## Observable closure scenarios

1. REQ-006 / original S03a / FIND-TASK-007-1: author SQL with a newly introduced placeholder in production Query; supply numeric, boolean, null and ordinary string values through the editor, including a type change. The submitted typed values and real query results agree, and strings that look numeric/boolean remain authorable as strings. Use the existing real browser → BFF → SDK → server journey, supplemented by focused component assertions for type editing.
2. REQ-006 and wyrd-ui URL rule / original S03a / FIND-TASK-007-2: edit only SQL and typed binds, without running or touching tabs/range/limit. The URL captures the edits; reload/shared address restores them exactly and causes no authored SQL execution. Assert query counts as well as restored fields through the existing browser runner.
3. REQ-006 and approved mock / original S03a / FIND-TASK-007-3: run once, configure the chart's type, axes, unit and title, visit Results and Details, then return to Chart. Settings remain those chosen for the same bounded result and no additional query runs. Verify new result/example initialization separately at the narrow component tier where it adds coverage. This is local chart configuration, not saving an analytics definition.
4. REQ-006 / original S03a/S05b / FIND-TASK-007-4: start a controlled real query through the production UI, establish server acceptance/running state, then click Cancel. Assert actual lifecycle settlement, no late result applied, and successful subsequent Run. Reuse existing lifecycle/status and server fixture controls rather than delaying the POST before admission or adding sleeps. Keep the early-abort case if useful.
5. REQ-026 / original S02f / FIND-TASK-007-5: execute a compact profiled query whose distinct required source permissions exceed 64; use source-scoped rights and preserve an unrelated admission right. Prove the chosen bounded history behavior cannot authorize an incomplete set. For a retained document, revoke a source beyond the former cutoff and assert the exact forbidden code with unchanged creator/history authority; if safe retention is unavailable, assert it never becomes reopenable and query success/results remain intact. Cover before/at/beyond the bound at the narrow logic tier. Retain real-server ordinary creator/history/revocation/payload/key-ceiling proof, adding scope variants only if the correction treats them differently.

## Verification

Use existing owners and focused tests; do not run full journey suites or gate for this bounded remediation. Record actual new test names and exact selected commands after implementation. Required proof concerns behavior, not historical RED/GREEN ordering.

- UI owner: `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.test.ts` for focused component/query-count assertions; `src/lib/ui-pages.integration.test.ts` for the production browser/server scenarios. Existing focused runners are `mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.test.ts -t Query` and `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'Query|authenticated traces and spans'`. Replace broad matching with exact new selectors when recording named closure tests. Run `mise run ui:check` as the required UI owner check after fixes.
- History owner: `crates/wyrd/wyrd-testing/tests/bifrost/oracle/profile.rs` real-server journey plus inline QueryProfile logic coverage. Existing affected authority proof uses `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test oracle -P journey --run-ignored=all -E 'test(=profile::profile_history_requires_reader_authority_and_current_source_rights)'"`. Add the exact new overflow test selector after implementation; use the wrapper and needed minimal feature set. Keep Cargo invocations sequential with `CARGO_BUILD_JOBS=8`.
- Apply narrow changed-owner format/lint checks and `git diff --check`. Run type/codegen/boundary checks only where changed inputs require them; generated/public contract changes require their established checks and consumed projections. No contract expansion is requested by this remediation.
- The supplied warm target is `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh-TASK-007/target` where writable in the implementation environment. This review could not rerun runtime proof because Docker was denied and pnpm failed before assertions; obtain valid execution evidence in an environment supporting the existing runners. Do not weaken assertions or treat setup failure as behavioral proof.

After correction, return updated evidence and immutable candidate for focused review of these findings and affected paths. Do not implement dependency-owned work to close this task's review findings.
