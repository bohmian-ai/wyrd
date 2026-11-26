# TASK-007 r5 focused increment verdict

FIX_REQUIRED

Three independently validated findings remain: FIND-TASK-007-7, FIND-TASK-007-8 and FIND-TASK-007-9. Their complete diagnoses appear once in findings-validation.md. The bounded correction packet is TASK-007-R3-range-binding-roundtrip.md. Findings 1–6 remain closed.

## Immutable subject and scope

- Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-007-r5.
- Base: 7a875f1fb6175e4e5a22abfa48f640a7895b157f.
- Candidate: 3ff8fdfd16a5b5b92e9cf87f7bf710621558f5c3.
- Approved contract: changes/active/wyrd-ui-refresh/spec.md, SPEC-wyrd-ui-refresh revision 4.
- Original task: changes/active/wyrd-ui-refresh/tasks/TASK-007-query.md.
- Reviewed increment: git diff 7a875f1fb 3ff8fdfd1, directly inspected by independent reviewers.

This review covers S03b only: shared save/reopen/stale save through TASK-003's existing analytics asset API, service_uid on reopen, Service-scoped cancellation proof, and affected Query regressions. The prior r4 candidate 5ee7e99899e7999d30b44afa8af7082f004df898 is an ancestor of the base. Prior r3/r4 acceptance carries forward where the increment changes neither implementation nor proof. This review does not reopen r1–r4. HEAD remained the candidate; only the requested review records were written.

## Authority and independent assignments

The maintainer-designated skill at /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/.agents/skills/wyrd-task-review/SKILL.md and TESTING.md in that checkout supersede the local copies. Other applicable authority: root AGENTS.md; changes/spec-driven-development.md; agent_docs/index.md and maintainer-style.md; approved spec REQ-006–010; implementation-plan.md Orchestrator decisions and mandatory mock/query rules; architecture/wyrd-design.md Saved analytics; architecture/wyrd-security-posture.md Saved analytics access; architecture/bifrost-design.md stream cancellation. SQL directory rules apply to tracing the unchanged persistence owner. No nested AGENTS.md governs the changed UI files.

Fresh behavior-rev discovery covered UI behavior, mock fidelity, proportionality, assertions and supplied execution evidence. Fresh domain-rev discovery covered the analytics persistence/authorization seam, actual Bifrost reads and scheduling. Fresh ponytail-rev independently validated coverage, proof strength and all three proposed findings against source. One focused domain follow-up settled whether the serial independent reads violated the explicit concurrency rule; validation checked that conclusion separately. The calling role assembled the records without acting as discovery reviewer or finding validator. Discovery reports remained temporary, outside the repository, to honor the requested record types.

Separate invariant, system, repository and maintainer specialists were omitted: this increment adds conventional UI mapping and existing API calls, with no new shared lifecycle, recovery topology, owner abstraction, runtime or cross-tier contract. The persistence specialist and primary reviewer cover the concrete boundaries; validation checked this selection. No selected report is missing.

Navigation: Workbench Save and URL sync → query-host read/write/definition/reopen mappings → Query load/save actions → existing Analytics server → tenant-bound asset/revision persistence. Service Run retains the existing analytics execution and socket cancellation path. ui-pages.test.ts covers mapping/route reads; ui-pages.integration.test.ts drives browser → actual server/Postgres/Bifrost and rereads assets through Analytics.

## Reconciled coverage matrix

| Requirement / scenario | Implementation and inspected proof | Result |
|---|---|---|
| REQ-006/007, S03b query/chart save and ordinary reopen | Query route:19–45,100–120; query-host:229–283; Workbench save form. Browser test:5060–5147 rereads real query/chart definitions, exact variable binds, chart settings and revision identity; reopen runs no authored SQL. | PASS for these paths |
| REQ-006/007, S03b preserved range bindings | URL sync → reload → revision save can discard the range roles. Separate mapping tests do not exercise this composition. | FAIL; FIND-TASK-007-7 |
| REQ-008, stale save and draft retention | Route forwards base_revision; existing tenant-bound atomic revision owner refuses stale writes. Browser assertions cover revision 2, an external revision 3, conflict, retained editor/URL draft and unchanged server definition. | PASS |
| REQ-006/010, S03b Service context | Workbench/query-host preserve service_uid independently; unchanged scoped Run sends it to analytics execution. Service journey:5684–5714 saves/reopens exact SQL/binds and observes the selected release population. | PASS |
| REQ-006, Service-scoped cancel and subsequent Run | Journey:5716–5745 observes a real admitted/running query, cancels, observes its disappearance, checks no rows, then obtains count 5 in the same release population. Existing r4 transport bridge remains unchanged. | PASS |
| Mandatory per-interaction query audit/count assertion | Actual counts are recorded in findings-validation.md. Existing route count proof does not exercise save or asset reopen; browser counting cannot observe backend metadata/execution. | FAIL; FIND-TASK-007-8 |
| Mandatory concurrent independent reads | Asset GET chain precedes list_tables and optional profile despite their independent inputs. SQL-dependent describe and pinned-revision GET legitimately wait. | FAIL; FIND-TASK-007-9 |
| Mock fidelity, difference 14 | Approved mock Query.svelte:159 has no Save. REQ-007 requires UI save and the approved outcome includes save/reuse. The small disclosed Save form supplies this required capability under the explicit spec-requires-otherwise exception. | PASS |
| Conventional proportionality and repository invariants | Existing UI/API/SQL owners reused; no new durable state, migration, dependency, generated contract or runtime machinery. Tenant/access checks and conflict behavior remain server-owned. | PASS |
| Previously reviewed Query behavior and findings 1–6 | Profile/history/retention and transport owners remain unchanged. Prior r3/r4 source-backed acceptance carries forward; recorded focused Query execution also covers adjacent behavior. The range roundtrip is specifically affected by new asset reopening and is not a reopening of unrelated old scope. | PASS; carried forward |

## Read audit and verification limits

The complete interaction-count table is in findings-validation.md. Normal save/revision/stale save executes zero Bifrost SQL and zero metadata RPCs. Query/inline-chart reopen makes one asset GET; a pinned chart makes two dependent GETs. Workbench metadata is one table list, a conditional table describe and an optional retained-profile read. Revising an existing Service-family-associated asset can additionally perform one existing planning-only EXPLAIN; it reads no data rows. No N+1, duplicate SQL, repeated/combinable data aggregation or missing data-scan pruning predicate was found. Independent metadata scheduling and missing count assertions remain the validated exceptions above.

The candidate task records native/server builds, fmt, codegen:check, ui:check with 160 passing tests across 14 files, and the focused Query/Service Charts browser run with 6 passed and 36 skipped. Reviewers inspected actual assertions and consumer paths, rather than relying on names. The supplied /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-007-r5-lints.log ends exit 0 after workspace and shipped-server Clippy. Independent git diff --check 7a875f1fb 3ff8fdfd1 passed.

Independent unit execution stopped before assertions because mise attempted to create trusted-config state under a read-only home directory. This is an environment limit, not a product finding. As authorized, the review relies on supplied execution evidence plus source/assertion inspection; no independent runtime pass is claimed. No broad suite, benchmark or new verification machinery is required.

This is completion of deferred S03b after TASK-003 integration, not another unsuccessful attempt at findings 1–6. The three new findings are confined to the added saved-query URL composition and explicit interaction audit/scheduling rules. One existing-owner remediation is sufficient; no specification revision or expanded scope is needed.
