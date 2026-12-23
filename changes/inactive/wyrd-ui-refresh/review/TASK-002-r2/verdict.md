# TASK-002 r2 verdict

FIX_REQUIRED

## Immutable subject and scope

Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-002-r2`.
Original base: `7a875f1fb6175e4e5a22abfa48f640a7895b157f`.
Prior candidate: `59e35a34bc2f88e560a353f49bd48d4a43dc16e4`.
Candidate: `c7cdcc3b736893402069b4e5d5ef276c9de4fc17`, detached HEAD.
Approved contract: SPEC-wyrd-ui-refresh revision 4.
Original task: `changes/active/wyrd-ui-refresh/tasks/TASK-002-observe.md`.
Prior records and remediation: `review/TASK-002-r1/` within the change packet.

Reviewed `git diff 59e35a34b c7cdcc3b7`, limited to TASK-002 remediation hunks and their affected consumers. Merged TASK-007 work and other tasks' records are excluded. The original cumulative comparison remains available as `git diff 7a875f1fb c7cdcc3b7`. This review checks closure of the six validated findings and fix-induced regressions; it does not restart task-wide discovery. Unchanged acceptance evidence is carried forward only where source, authority and dependencies remain applicable.

## Authority and independent assignments

The maintainer-designated revised task-review skill and current implementation-plan.md from `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/` supersede older local workflow wording. Applied current user instructions, root and applicable directory AGENTS.md, spec-driven development, TESTING.md, maintainer style, wyrd-ui conventions, the approved revision 4 requirements and mock, and the owning architecture sections for Card summaries, tenant authority and Bifrost. The current plan's exact-aggregate, mock, Service-description and proportionality rulings govern. No exception for the remaining description or fifth-series limits is recorded. Historical RED ordering is not an acceptance gate.

One fresh ponytail-rev independently checked all six prior findings, the remediation SQL and presentation, affected callers and tests, unchanged dependencies, and proof strength; its report is `findings-validation.md`. The calling role coordinated execution attempts and consolidated that report into this verdict and the remediation task. No new finding was proposed, so no separate new-finding validator was necessary. Additional discovery and domain/invariant/system/repo/maintainer specialists were omitted because the fixes remain bounded extensions of existing loader, registry-filter, chart, formatter and invalidation owners. They introduce no material new persistent-data boundary, coordination protocol, recovery owner or broad tier change. The fresh reviewer covered the actual SQL, tenancy, shared Chart consumers and proportionality; no selected report or material expertise is missing.

Navigation map: `overviewQueries` produces all Overview SQL and the portable/saved definitions; `loadObserveOverview` executes it and resolves descriptions; Overview's server load and page consume the results. Shared Chart supplies trend presentation and existing non-trend Query/Service/dashboard rendering. The three existing UI unit, library integration and page integration test files own the affected proof. CodeGraph was consulted before source tracing.

## Reconciled acceptance matrix

PASS is scoped to the claim in its row. Full source evidence and each retained diagnosis appear once in `findings-validation.md`.

| Requirement / existing scenarios | Implementation and consumers | Assertions / execution evidence | Result |
| --- | --- | --- | --- |
| REQ-001 / S04a: tenant navigation and GenAI removal | Shell, Observe layouts, Overview entry | Unchanged r1 navigation evidence; focused Observe browser reruns recorded in task | PASS |
| REQ-001/005 / S04a: mock presentation, modes and widths | Overview formatting; shared Chart trend mode | New compact-count, duration, age, date and first-two-style assertions in ui-pages.test.ts; recorded production/mock captures and width checks; fifth style still differs | FAIL: FIND-TASK-002-4 |
| REQ-005 / S01a: unique roots, matching children, aligned errors and sampling | Binds.roots, rootsOf, overviewQueries, loader | Prior real root/deduplication and tenant proof remains valid; updated seam and browser runs recorded | PASS |
| REQ-005 / S01b: exact pooled latency, buckets, Services and portable copy | observe.ts exact percentile SQL; observe-host saved definition | ui-library.integration.test.ts:741–841 independently checks unequal whole/bucket/Service values, portable execution and saved SQL; two focused seams recorded passing | PASS; FIND-TASK-002-1 closed |
| REQ-005 / S01b/S02b: selected log/metric activity and bounded coverage | selected-first grouped reads, grouped shaping and truncation notice | Real-source regression with 202 unrelated keys and late selected key asserts counts/latest; unselected truncation checked | PASS; FIND-TASK-002-2 closed |
| REQ-005 / S02a: range/selection URL, Back/reload and drill-downs | observe-host helpers, Overview and signal consumers | Unchanged connected context assertions; recorded focused browser reruns including Query handoff | PASS |
| REQ-005 / S02b: independent denied/unavailable/missing sources | Loader, nodeExecutor, section consumers | Prior independent-state and authorized traces-only browser proof; affected focused component/seam runs | PASS |
| REQ-001/005 / S04a: retry after store recovery | Store-failure Try again → invalidateAll | ui-pages.test.ts:1823 activates the rendered button, restores source, reloads same context and checks results/selection | PASS; FIND-TASK-002-5 closed |
| REQ-005 / S03a: editable persisted copy with real predecessor | overviewDashboard, save action, Analytics viewer/editor | Shared exact SQL verified by new seam; prior connected creation/read/edit proof retained; recorded Overview browser rerun | PASS |
| REQ-030 / S04a: description wire/SDK projection | CardSummary, summary_from_row, Rust/Python/TS projections | Unchanged r1 actual SDK list journeys, type assertions and codegen evidence | PASS at contract boundary |
| REQ-001/005 / S04a: description for visible exact Service | Name-filtered dependent Card-list read and version-line consumer | New seam proves unrelated-name history exclusion, but not version history within listed names; combined 200-version page can still omit visible versions | FAIL: FIND-TASK-002-3 |
| REQ-030: role-name creation and sign-in | Validated RoleRef writer and callers | Unchanged r1 shared-writer source and SDK refusal/sign-in evidence | PASS |
| Query hard rule / S01a audit: counts, exactness, concurrency, pruning | Five Bifrost plans, node executor, bounded dependent Card list, portable SQL | ui-pages.test.ts:1823 asserts [5,1], exact operations/filter/range and empty [5]; real-source seam checks count; source checks time predicates/concurrency | PASS for Bifrost audit; description lookup correctness remains FIND-TASK-002-3 |
| Permanent-code/test rules | Six Overview titles and added comments | Diff verifies removed task/scenario identifiers and retained assertions; updated focused selectors/runs recorded | PASS; FIND-TASK-002-6 closed |

## Read and interaction audit

Each populated Overview load runs five Bifrost reads concurrently in one executor batch: pooled roots/trends/totals, Services, logs, metrics and failures. A dependent authorized Card-list read follows for listed names; an empty load skips it. Range presets, brush and Service/environment changes repeat those five reads. Charts reuse their loaded results and issue no separate queries. Time bounds remain bound on every relevant scan, including matching-child/root selection and the joined Service/root producers. Selection remains parameterized and tenant enforcement stays with authenticated clients, tenant-bound registry access and Oracle providers.

Save performs zero Bifrost reads and one analytics creation call. Its three saved panels execute three distinct queries through the existing dashboard executor. Open in Query carries SQL/binds and runs only when Run is activated. Existing signal/detail/support interactions retain their r1 audited counts because their owners are unchanged by TASK-002 remediation. No duplicate query, N+1, serial independent read, new hot-path wait or extra durable machinery was retained as a defect. No benchmark gate applies to this UI task.

## Closure, limits and next scope

FIND-TASK-002-1, FIND-TASK-002-2, FIND-TASK-002-5 and FIND-TASK-002-6 are closed. FIND-TASK-002-3 and FIND-TASK-002-4 remain partially corrected under their existing IDs. Their full validated evidence and smallest corrections are in `findings-validation.md`; the next bounded task is `TASK-002-R2-visible-descriptions-and-trend-identity.md`.

The three declared limits are resolved explicitly:

- More than 200 registered versions of a listed Service is not an accepted exception: an already visible exact version can still lose its available description. Combined histories of multiple visible names can cause the same loss.
- Reusing the fifth marker is not an accepted exception: the entire circle/solid pair repeats, removing the mock's distinct cross/`1 3` pair. One additional style and marker branch is conventional UI work.
- Component-level retry proof is acceptable for the standard invalidation control, together with the existing connected page journey. A new real-store fault/recovery harness is unnecessary.

These are incomplete prior fixes, not newly discovered original defects, fix-induced regressions or expanded expectations. This is the first remediation attempt; the two-unsuccessful-round convergence condition does not apply. No spec revision is required.

## Verification and immutability

The task records five focused unit tests, two real-source seam tests, focused browser captures/runs, all 166 unit tests, ui:check, codegen:check, 23 Observe journeys and seven targeted Observe browser journeys passing. The reviewer inspected their actual assertions and source paths; passing low-cardinality tests do not close the two remaining supported cases. Unchanged native/projection evidence remains applicable because this remediation changes no Rust or SDK code. The supplied candidate lint log ends `exit 0`. `git diff --check 59e35a34b c7cdcc3b7` passed.

Local focused execution did not reach assertions. Mise initially could not write trust state outside writable roots. With temporary state, `MISE_STATE_DIR=/tmp/wyrd-task002-r2-mise mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.test.ts -t Overview` stopped in pnpm with `ERR_SQLITE_ERROR: unable to open database file`. No independent runtime pass or product failure is claimed. Screenshot files were unavailable in this checkout; source/assertion review and recorded captures were used, without claiming an independent visual capture comparison.

External input SHA-256 identities: revised skill `5f795b410fd4e33c46baa3ea975e53173e0ded3d9bd35bdbd5d3e7425d8b3961`; current implementation plan `a0dcf8953979c748f17fd6fcfdfcd23db6f0f3e386337b701f2330ef8aa1b5e0`; lint log `55da85a25a5a64bb3b1c8ee120eb5c684b41d31149dd7acadd6e813b007be658`.

HEAD and tracked source remained unchanged. Writes are confined to this r2 review directory. No source/test edits, commits, pushes or Git configuration changes occurred.
