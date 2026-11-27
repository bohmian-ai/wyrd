# TASK-002 focused UI performance remediation review

FIX_REQUIRED

## Immutable subject and scope

- Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-002-r1
- Base: ca8ea8fcf395a95bdfe253867fec4cbf179c5b93
- Candidate: 15aa522e8666615c9fd6ea88b269574940a3487a
- Candidate parents: bf04f2c1d0508ae3e713b9d8b7c66761673ee8fd and ca8ea8fcf395a95bdfe253867fec4cbf179c5b93.
- Reviewed remediation range: git diff ca8ea8fcf 15aa522e8. The base is an ancestor of the candidate; the second parent supplies the integrated UIPERF-UNOWNED work, including cards.lookup.
- Original task: changes/active/wyrd-ui-refresh/tasks/TASK-002-observe.md. Prior findings: changes/active/wyrd-ui-refresh/review/ui-performance-audit/TASK-002.md, UIPERF-002-1 through UIPERF-002-6.
- Authority: approved SPEC-wyrd-ui-refresh revision 6, applicable REQ-001/005/030; the task's historical revision 2 does not supersede subsequent approved rulings. This review is limited to performance remediation and its affected paths, rather than reopening unrelated task acceptance.

The candidate remains immutable. Only this review directory receives records. No source or tests were edited, and no commit, push, or identity configuration was performed.

## Authority and independent coverage

Applied the maintainer-designated revised skill at /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/.agents/skills/wyrd-task-review/SKILL.md; current review instructions; root and SQL AGENTS.md; changes/spec-driven-development.md; TESTING.md; agent_docs/maintainer-style.md, rust.md and errors.md; the UI skill; and the applicable Card, Oracle, storage-layout and tenant-binding architecture sections. Implementation-plan hard rule 2 and the proportionality ruling govern optimization and measured disputes. CodeGraph was consulted before source tracing.

One fresh remediation reviewer owned closure of all six audit findings, implementation and assertion inspection, SQL/contract invariants, merge seams, and evidence credibility. A separate fresh focused validator independently checked the new missing-export, population and measurement findings and the disputed/count/gate evidence. The calling role orchestrated and consolidated their source-backed results. No reviewer validated its own new blocking finding.

Separate domain, invariant, system, repository and maintainer discovery specialists were omitted: the changed reads reuse tenant-bound SQL and existing Oracle/registry owners, without new persistent state, coordination, permission models or recovery protocols. Both independent roles examined the affected SQL/tenant and contract seams; no selected boundary or report is missing. The focused second validation covered the material merge and semantic conflicts rather than restarting task-wide discovery.

Navigation map: Overview page load and scoped retry dependency → loadObserveOverview / overviewQueries → concurrent telemetry executor operations → Oracle tenant context; listed exact Service identities → cards.lookup → existing registry/SQL lookup owner → description projection. Save as dashboard → overviewDashboard → existing analytics execution deduplication. Proof owners are ui-pages.test.ts, ui-library.integration.test.ts, ui-pages.integration.test.ts and the shared Card list/lookup PostgreSQL tests.

## Reconciled coverage matrix

All UI paths below are relative to crates/wyrd/wyrd-server/wyrd-ui. SQL paths are relative to crates/wyrd/wyrd-sql. Detailed retained findings occur once in findings-validation.md.

| Existing obligation | Implementation and actual proof | Result |
|---|---|---|
| UIPERF-002-1; REQ-005; S01a/S01b/S02b: selected statistics without unrelated expensive root joins | packages/ui/src/lib/observe.ts changes Services to selected entry-span aggregates with no root join. The real-source test explicitly expects child-entry latency instead of participating-root latency. Task evidence calls this a ruling, but no overriding approval was found in the governing packet. | FAIL: FIND-TASK-002-8; the changed answer does not close the optimization finding. |
| UIPERF-002-2: shared span population and copied-trend execution | Overview retains five telemetry operations, three against spans. The combined-read latency claim is preliminary and insufficiently attributable for a sound dispute. Portable panels now share identical executed SQL/parameters; equality assertions do not count actual saved-dashboard analytical executions. The task explicitly leaves that proof unpinned. | FAIL: prior finding partly corrected; shared SQL is useful, but dispute and execution-count proof remain open. |
| UIPERF-002-3: bounded trend work and exact pooled aggregates | overviewBucket bounds buckets for long absolute ranges; loader folding limits displayed series. SQL still emits environment-dependent rows and computes discarded per-environment percentiles. The 24-environment/400-day test proves presentation and bucket bounds, not a fixed SQL row bound. SQL-fold timing claims lack an attributable equivalent-workload comparison. | FAIL: bucket correction retained; required server-side bound or sound measured dispute remains open. |
| UIPERF-002-4: indexed exact Card identities | field_resolver.rs compiles identity comparisons against name/version; migration 20261126120000_cards_listing_identity.sql supplies idx_cards_listing_identity. The large-history EXPLAIN test checks that index. Merged lookup uses the separate live identity index from migration 20261024000000_flat_card_identity.sql. | PASS for source/index correction; successful current-candidate gate proof remains subject to FIND-TASK-002-7. |
| UIPERF-002-5: one bounded description read independent of visible identities/history | Loader intends one exact-ref cards.lookup and tests expect batches [5,1]. The merged server supports the operation, but the imported UI helper does not exist. Shared lookup StatementCapture asserts one SELECT only for the small fixture; its 600-ref EXPLAIN is not a second statement-count assertion. | FAIL: FIND-TASK-002-7 plus prior count-proof gap. |
| UIPERF-002-6: retry avoids unrelated tenant-shell reads | Page declares wyrd:overview; component uses scoped invalidate. Component assertion verifies that call, but the evidence explicitly leaves real navigation HTTP counts for /auth/browser/session and /principals/me open. | FAIL: conventional code fix present; mandatory traffic proof missing. |
| Required before/after requests, statements, waves and measured medians | Task lines 340–387 contain tables, but candidate-after rows still describe three Card-list requests and unchanged Card waves while source/tests intend one lookup. Several required interaction medians are absent. | FAIL: FIND-TASK-002-9. |
| Merge, contracts and mandatory checks | Server cards.lookup exists; UI lookupCards import remains unresolved. Supplied ui:check exits 1 with that exact missing export. schemas.ts was changed and the task explicitly skipped the UI skill's required codegen:check. No new wire contract, error family, SDK surface or framework is needed for these corrections. | FAIL: FIND-TASK-002-7. |
| Tenancy, audit, durability, bounds and proportionality | Card SQL uses TenantConn/RLS; Oracle retains tenant-scoped reads. Lookup is capped at 1000 identities, exceeding Overview's at-most-600 visible identities, and Overview does not request inbound previews. Existing permission/audit and save durability owners remain. Conventional SQL/query changes introduce no cache, materialized view or execution framework. | PASS for inspected structural invariants; Service correctness and mandatory proof failures above prevent overall acceptance. |

## Verification and limits

The supplied /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-002-r1-checks.log ends with exit 1. Its ui:check build reports that lookupCards is not exported from packages/ui/src/lib/cards.ts. Independent source checks confirm the failure still applies after the merge; it is not dismissed as stale merely because the server operation now exists. The earlier Rust lint completion does not turn this combined check record into a passing UI gate.

No new build, Docker lifecycle, benchmark or runtime suite was run during this review. The existing failed build and immutable source establish the build defect; regenerating/package-building source artifacts was unnecessary. No unattempted command is described as a sandbox denial. Implementer test-pass claims and historical latency notes were inspected as evidence, not relabelled as independently reproduced current-candidate results. No benchmark lane or new performance framework is required.

The measurements for rejected combinations are not rejected merely because their harness was uncommitted/deleted or used a debug build. They lack sufficient attribution to the alternative SQL and an equivalent seed, range, cardinality and run protocol to establish the permitted latency dispute, especially across the changed population. The current candidate's own before/after table is also inconsistent with its changed description path.

## Prior closure and convergence

The indexed identity comparison, adaptive bucket width, shared portable SQL and scoped invalidation are retained improvements. No original performance finding is accepted on the basis of an unexecuted assertion, a changed population, or operation-batch counts standing in for required executed-statement counts. The merge preserves the server lookup and indexes but leaves the UI integration broken.

This is the first focused UI performance remediation review, distinct from the earlier task presentation/correctness rounds. Remaining work is incomplete remediation and evidence, with one concrete merge integration defect and a population regression. It does not expand the product scope. The next bounded scope is TASK-002-R1-overview-performance-closure.md: restore the approved answer and working helper, close the existing measured-dispute/count requirements, and replace stale evidence with current-candidate results.

Retained new findings: FIND-TASK-002-7, FIND-TASK-002-8 and FIND-TASK-002-9. Existing human audit IDs remain unchanged in findings-validation.md.

FIX_REQUIRED
