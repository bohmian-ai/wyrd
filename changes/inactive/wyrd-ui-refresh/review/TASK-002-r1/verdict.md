# TASK-002 r1 verdict

FIX_REQUIRED

## Immutable subject

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-002-r1`.
- Base: `7a875f1fb6175e4e5a22abfa48f640a7895b157f`.
- Candidate: `59e35a34bc2f88e560a353f49bd48d4a43dc16e4`, detached HEAD.
- Reviewed cumulative comparison: `git diff 7a875f1fb 59e35a34b`, including the integrated predecessor dependencies; not a merge-base comparison.
- Original task: `changes/active/wyrd-ui-refresh/tasks/TASK-002-observe.md`.
- Governing contract: `changes/active/wyrd-ui-refresh/spec.md`, approved revision 4. Its removal of Change Requests applies despite older task metadata.
- First review, full cumulative scope. No prior finding closure or remediation convergence assessment applies.

## Authority and independent coverage

Applied current user instructions, root and applicable SQL/Python/TypeScript AGENTS.md, owning architecture sections, the approved spec, the original task and evidence, maintainer-style guidance, and `.agents/skills/wyrd-ui/SKILL.md`.

The revised task-review skill, TESTING.md, changes/implementation-execution.md, changes/spec-driven-development.md and current changes/active/wyrd-ui-refresh/implementation-plan.md were read from `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/`, as instructed. External authority hashes are recorded in `verification-execution.md`. Behavioral proof controls; no finding requires historical RED, per-scenario execution order, benchmarks or additional durable machinery.

The supplied current plan did not contain the invocation's mentioned 2026-11-26 TASK-002 no-mock decision. The explicit mock criteria in the current request and the plan's standing maintainer rulings were applied. This absence does not make their stated requirements ambiguous or prevent review.

| Independent assignment | Boundary | Report |
| --- | --- | --- |
| behavior-rev | Assigned requirements and scenarios, consumer paths, navigation/context, section isolation, connected saved copy, general repository rules and maintainability | task-review-behavior.md |
| domain-rev, queries/contracts | Actual page and interaction query counts, SQL/aggregate correctness, pruning/tenancy, source authority, CardSummary projections and role-name write boundary | task-review-query.md |
| domain-rev, UI/mock | Approved mock wording/composition/controls/drawing conventions, responsive and mode proof, shared Chart impact | task-review-mock.md |
| ponytail-rev | Fresh independent requirement/proof coverage audit and source validation of every proposed finding | findings-validation.md |

The calling role coordinated and consolidated reports; it did not discover or validate its own findings. Separate invariant/system reviewers were unnecessary: the candidate introduces no coordination protocol, recovery owner or complex shared lifecycle. Separate repo/maintainer reviewers were unnecessary: existing loader, Chart, analytics, registry and typed role-writer extensions are bounded, with those rules covered by the primary and assigned specialists. No selected boundary or report is missing.

## Reconciled acceptance matrix

PASS rows describe the scoped claim only. FAIL rows identify the independently validated exceptions that prevent task acceptance.

| Requirement / existing scenarios | Implementation and consumer | Assertions and execution evidence | Result |
| --- | --- | --- | --- |
| REQ-001 / S04a: tenant entry and GenAI removal, retained signal routes | Shell.svelte; tenant and Observe layouts; Overview page | ui-pages.integration.test.ts navigation and existing signal journeys; task S02a/S04a execution records | PASS |
| REQ-001, REQ-005 / S04a: mock composition, modes, narrow widths and recovery controls | Overview page; shared Chart trend mode | ui-pages.test.ts trend assertions; browser mode/width assertions at ui-pages.integration.test.ts:906–919; task screenshot execution record. Source comparison establishes unapproved substitutions and missing Try again | FAIL: FIND-TASK-002-4, FIND-TASK-002-5 |
| REQ-005 / S01a: unique observed roots, child selection, aligned error counts and sampling | observe.ts Binds.roots, rootsOf, overviewQueries and loadObserveOverview | Real OTLP/WyrdTestServer loader seam in ui-library.integration.test.ts:680 onward; browser counts/population and foreign-tenant assertions; recorded focused passes | PASS |
| REQ-005 / S01b: exact pooled latency across totals, buckets, Service rows and portable queries | observe.ts ROOT_P and Service p95; overviewDashboard saved SQL | Real seam asserts mostly constant p50 and permissive numeric p95; actual SQL uses approximate aggregate despite exact-aggregate rule | FAIL: FIND-TASK-002-1 |
| REQ-005 / S02a: one range and URL selection, Back/reload, contextual investigations | observe-host.ts URL helpers; Overview page; existing signal and Query consumers | Unit round trips and browser preset/brush/filter/reload/Back, trace/log/metric/Service links and Open in Query execution assertions; recorded focused pass | PASS |
| REQ-005 / S02b: independent denied/unavailable/missing sources | loadObserveOverview; nodeExecutor; Overview sections | Unit denied/failed/empty/all-denied branches and real traces-only-key browser journey; stable error-code assertions and recorded passes | PASS |
| REQ-005 / S01b, S02b: selected activity and coverage under ordinary multi-key telemetry | observe.ts perService/grouped; Overview coverage and Services consumers | SQL orders unselected keys before output cap; current fixtures omit the beyond-cap selected-key case | FAIL: FIND-TASK-002-2 |
| REQ-005 / S03a: persisted editable copy through real predecessor owners | Overview save action; overviewDashboard; shared Analytics and dashboard viewer/editor | Browser creates copy, TS SDK reads revision 1, viewer executes three panels and Requests=9, browser edits revision 2, built-in remains 10 and one dashboard exists; recorded focused pass | PASS, subject to latency correction FIND-TASK-002-1 |
| REQ-030 / S04a: Service description contract and first-class projections | CardSummary; summary_from_row; Rust re-export; Python getter/stub; generated TS wire type | Real Rust/Python/TS list journeys and UI description assertion; recorded execution and codegen checks | PASS at contract boundary |
| REQ-001, REQ-005 / S04a: visible Service description with available data beyond registry page | loadObserveOverview cards.list and description lookup | First 200 oldest Service versions only; ignored continuation loses current available description. Current UI fixture does not cover this | FAIL: FIND-TASK-002-3 |
| REQ-030: legal role-name creation and sign-in precondition | RoleRef-typed insert_role and validated production/fixture callers | principal-roles.test.ts refusal scenario; existing legal-role coverage; source tracing of tenant transaction and unchanged authority | PASS |
| Maintainer query hard rule / S01a audit | Load functions, support BFF, nodeExecutor, Analytics and Oracle handlers | Independent route/interaction count table in task-review-query.md; unit one-batch/six-request/five-Bifrost guard; real portable-SQL seam | FAIL only for FIND-TASK-002-1 and FIND-TASK-002-2; no additional N+1, pruning or count-test defect |
| Applicable permanent-code/test rule | Six newly named tests and added scenario comments in UI unit, seam and browser files | Source names/comments cite transient task/scenario IDs contrary to explicit AGENTS/TESTING/agent_docs rules | FAIL: FIND-TASK-002-6 |

## Query and proportionality conclusion

Overview performs five concurrent Bifrost executions and one registry page per load or selection change. Its trends and totals share one grouped query; no Service or Chart issues a per-row read. Save itself performs zero Bifrost executions and one analytics creation request; the saved dashboard executes three distinct panels through one bounded Analytics request. Open in Query does not run SQL until Run. The specialist report enumerates the touched existing Traces/Logs/Metrics routes, support/detail interactions and exact scan exceptions.

Time predicates are bound on the new scan branches. Tenant enforcement remains with authenticated clients, TenantConn/RLS and Oracle's tenant-bound source providers; no manual tenant SQL filter is required. No additional serial independent reads, missing count regression, or unjustified framework was retained. Findings require corrections at current owners, without generic query rewriting, a full registry sweep or new persistent state.

## Validated findings and remediation

Retained findings are recorded once, with complete source evidence and corrections, in `findings-validation.md`: FIND-TASK-002-1 through FIND-TASK-002-6. Every discovery proposal received independent source validation. No validator-origin blocker needed another discovery pass.

One cohesive remediation task: `TASK-002-R1-observe-correctness-and-fidelity.md`.

## Verification and limits

Supplied candidate-bound lint log ends `exit 0`. `git diff --check 7a875f1fb 59e35a34b` passed. Independent review inspected actual assertions and producer-to-consumer paths; execution evidence remains applicable because final candidate changes after the recorded tested tree affected task evidence only, as checked during validation.

Local focused Vitest execution could not begin: mise initially could not write its trust state outside the sandbox; temporary state resolved that, but pnpm then failed opening its store database before running assertions. No product failure or new pass is claimed from these attempts. Supplied focused execution records and source inspection were used as expressly permitted. Screenshot files were unavailable in this checkout; source comparison and recorded browser captures were assessed honestly. The known development-environment lifecycle timeout and successful isolated rerun remain with integrated closeout, not TASK-002 remediation.

Candidate HEAD and tracked files remained unchanged. Review writes are confined to this directory. No source/test edit, commit or push occurred.
