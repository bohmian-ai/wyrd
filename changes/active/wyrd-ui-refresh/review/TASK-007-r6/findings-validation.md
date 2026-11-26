# TASK-007 r6 focused remediation validation

Recommendation: PASS. FIND-TASK-007-7, FIND-TASK-007-8 and FIND-TASK-007-9 are closed. No new blocking finding is proposed or retained.

## Subject and boundary

Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-007-r6. Prior candidate: 3ff8fdfd16a5b5b92e9cf87f7bf710621558f5c3. Candidate: 2ba4c951de74f2d7978470d0fd524076ab32f0dc. The prior candidate is an ancestor; remediation was inspected directly with git diff 3ff8fdfd1 2ba4c951d. The merged r5 records introduce no further production changes. HEAD remained the candidate.

The governing contract is SPEC-wyrd-ui-refresh revision 4, changes/active/wyrd-ui-refresh/spec.md. The original task is changes/active/wyrd-ui-refresh/tasks/TASK-007-query.md, including S03b and its r5 remediation verification. Its historical revision-2 header does not displace the explicitly supplied approved revision 4. Closure uses the r5 verdict, findings-validation.md and TASK-007-R3-range-binding-roundtrip.md. Findings 1–6 and unaffected r5 acceptance remain carried forward; discovery was not restarted.

Read authority: the maintainer-designated revised wyrd-task-review/SKILL.md in the wyrd-ui-refresh checkout; root AGENTS.md; changes/spec-driven-development.md; agent_docs/index.md and maintainer-style.md; TESTING.md; spec REQ-006–010; implementation-plan.md mandatory query audit/concurrency and conventional UI proportionality rules; architecture/wyrd-design.md Saved analytics; architecture/wyrd-security-posture.md Saved analytics access. No nested AGENTS.md governs the changed UI files. CodeGraph preceded code tracing; direct reads covered route/test source that its results did not surface.

The affected flow is Workbench SQL/bind edits, Run/Save and URL synchronization → query-host read/write/definition mappings → Query load/save → the existing session-authorized Analytics API and executor. The unchanged server still owns persistence, immutable revisions, current authority and Service population checks. The reconciled coverage matrix is in verdict.md.

## Prior finding closure

### FIND-TASK-007-7 — CLOSED

REQ-006/007 and S03b require range bindings to remain declarations through reopen and ordinary URL reload/resave. query-host.ts:179–195 distinguishes following range mode from manual parameter values; :211–214 writes ranged=1 alongside authored SQL and serialized parameters. On reload, rangeBinds resolves the selected range again and preserves later scalar variables. The handed-off absolute-range inference applies only to manual parameters, so old resolved timestamps cannot silently freeze a following range.

The Query route:42–51 retains URL-authored SQL rather than replacing an edited draft with the saved definition. Workbench.svelte:77–86 uses the shared writer for synchronization and view addresses; :119–127 still disables range following on deliberate bind edits; :184 resolves relative-range Run parameters; its Save form submits the same ranged flag to the unchanged queryDefinition owner.

ui-pages.test.ts:1842–1854 composes writeQuery → readQuery → queryDefinition with edited authored SQL, all three roles and a fourth scalar variable. It asserts preserved role declarations, a changed relative range and bucket, unchanged later variable, and exact manual values when following is disabled. Existing typed handoff and bind-edit assertions remain. ui-pages.integration.test.ts:5147–5170 extends the real browser/server/Postgres save journey: save range-bound authored SQL, reread declarations through Analytics.get, reopen by asset alone, Run to synchronize the URL, reload that address, save revision 2, then reread range_start/range_end declarations. This exercises the previously missing composition. The bucket uses the same shared mapping and is explicitly asserted in the focused unit proof; an extra browser fixture is unnecessary.

### FIND-TASK-007-8 — CLOSED

The mandatory interaction-count guard is now the existing route-level recorder in ui-pages.test.ts:1857–1913. It invokes the actual Query load/save functions with a recording executor and session API responses. Exact call lists bound one query asset GET, one table list, the optional profile, and one describe of the restored SQL. The pinned chart case requires the chart GET followed by the exact referenced revision GET and the same bounded metadata. The refused reopen retains a structured 404 and exactly the fallback list/describe. New and revision saves assert one POST and one PUT with exact definition/base-revision bodies and no executor reads. Exact executor call lists exclude authored Bifrost execution; the existing Query reads test continues to cover ordinary load, bounded Run and local view changes.

The task's Page → queries table now records save, revision/stale save, ordinary and pinned reopen, refusal, and the existing associated-asset planning-only EXPLAIN exception. That exception remains server-owned and unchanged: no new UI save association or analytical row scan is added. The real save/conflict/chart journey is retained and rerun in supplied execution evidence. These focused adapter counts plus the real durable journey satisfy the conventional UI proof boundary; no additional runtime instrumentation is required.

### FIND-TASK-007-9 — CLOSED

Query route:43–50 starts reopening without awaiting it, derives a restored-state promise only when saved SQL is needed, and passes that promise into the existing loadWorkbench owner. query-host.ts:319–333 starts the table/profile batch immediately, chains only the describe onto restored SQL, and joins both through Promise.all. nodeExecutor in packages/ui/src/lib/node.ts:133–145 already runs each batch's independent reads concurrently. For URL-authored SQL there is no restore wait; refused reopening resolves to the page's own state. The chart's referenced-query GET still follows its producing chart response at Query route:20–29.

The new route test holds the asset GET unresolved and asserts list_tables and query_profile have already started, with no describe. After releasing it, the exact list requires one describe for the restored table. The pinned and refusal assertions guard the adjacent branches and unchanged counts. This deterministic order assertion proves the explicit concurrency rule without a timing threshold or benchmark.

## Regression and proportionality assessment

The changed existing Query authoring assertion at ui-pages.test.ts:1987–1991 is justified. Before this remediation, opening ?sql=SELECT+1 without params already produced ranged=true; editing SQL did not disable that mode, and the Run form already resolved its range parameters through runParams. The old writer lost the mode in its generated address, making readQuery of that address return null manual binds. The revised expectation checks that the URL preserves the actual existing mode: its first three roles resolve as strings and the fourth missing variable stays null. Subsequent assertions still require a deliberate bind edit to produce ranged=false, exact typed values and the exact Run form parameters. No assertion guarding manual authoring was removed or weakened.

Unchanged stale-save refusal/draft retention, chart configuration, exact typed variables, Service UID propagation and scoped cancellation retain their prior source-backed acceptance. The supplied focused browser run includes their existing assertions. The production diff adds a URL mode flag and ordinary promise composition inside existing owners. It adds no dependency, durable state, cache, scheduler, protocol, generic framework or second persistence/authentication owner. Accepted mock difference 14 is unchanged. No new sensitive persistence, security, recovery or broad cross-tier boundary requires specialist rediscovery; the focused remediation scope and carried-forward boundary evidence are sufficient.

## Execution evidence and limits

The candidate task's r5 remediation verification records 48 passing ui-pages tests; ui:check with zero Svelte errors and 161 tests across 14 files; and the focused real Query/Service Charts browser command with 6 passed and 36 skipped. The assertions and real dependency boundary were independently inspected. Its recorded REDs identify the roundtrip role assertion and unresolved-asset order assertion, but acceptance rests on current behavior and proof rather than historical test ordering. No generator input changed.

The supplied /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-007-r6-lints.log contains both workspace and shipped-server Clippy completion and ends exit 0. The orchestration diff check is clean.

Independent execution of mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.test.ts -t 'Query' stopped before assertions, exit 1: mise could not create its trusted-config symlink under the read-only /home/thorrester/.local/state/mise directory. No independent runtime pass is claimed. As explicitly authorized, supplied execution evidence plus source/assertion inspection closes this environment limit; configs and source were not modified.

The r5 gaps are closed within the bounded existing-owner remediation. No fix-induced supported-use regression, incomplete correction or expanding acceptance expectation remains. No further remediation task is needed.
