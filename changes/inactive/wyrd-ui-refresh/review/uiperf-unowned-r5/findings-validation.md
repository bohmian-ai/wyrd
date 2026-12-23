# UIPERF-UNOWNED r5 findings validation

Recommendation: PASS. The residual root statement-budget EVIDENCE_GAP is closed. No blocking finding remains.

## Immutable subject and authority

Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-unowned-r5.
Base: 570314d3b4eb919b5bdd912ede61884d68154e86.
Candidate: 85ece7fff8235d450e0a887f61f2ec6aafa64418.
Remediation delta base: 068ddfc33b3969c4bcf6f8f6c329c5339d1a4569.
Approved contract: SPEC-wyrd-ui-refresh revision 6; spec.md blob ed0578a551feacaa589fa0e16c027f5473281699, matching r4.

Reviewed the actual two-file delta, the original task's UI performance remediation evidence, and review/uiperf-unowned-r4/verdict.md, findings-validation.md and UIPERF-UNOWNED-R4-pin-root-statement-budgets.md. Relative task and review paths are under changes/active/wyrd-ui-refresh. The cumulative base-to-candidate range remains context; the r5 requirement is the sole residual proof gap rather than a new audit of accepted implementation.

Authority checked: current review instructions; the revised maintainer-worktree wyrd-task-review skill; root AGENTS.md, especially Testing read budgets; changes/spec-driven-development.md; agent_docs/index.md, rust.md and maintainer-style.md; TESTING.md; implementation-plan.md hard rule 2; architecture/wyrd-design.md Card envelope and Related Cards sections. No nested AGENTS.md applies to either changed path.

## FIND-UIPERF-UNOWNED-1 — residual root budget proof

Prior classification: EVIDENCE_GAP. Closure validation: CONFIRMED; closed.

The existing real HTTP/server test remains at crates/wyrd/wyrd-server/tests/integration/pg_card_declaration_route.rs:6031-6202. It declares a Prompt and one referencing Agent through authenticated server requests, reads the Prompt through by-reference and by-UID routes, seeds 1,000 additional referencing Agents and edges in the same tenant, then repeats both reads. The fixture and production read paths are unchanged by r5.

At lines 6051-6052, BY_REF_BUDGET and BY_UID_BUDGET separately specify (6 captured statements, 5 Card data SELECTs). At lines 6106-6131, each route runs sequentially and drains StatementCapture immediately after its response, retaining separate vectors in URI order. The capture is cleared before each pair, so declaration and seeding work cannot satisfy a root's budget. At lines 6132-6141, the budget counts all captured statements and separately counts SELECT/WITH statements naming the wyrd schema. At lines 6179-6184, both routes independently assert the exact numeric pair at both 1 and 1,001 sources. An empty capture produces (0, 0); an additional captured read increases the total count, even if the data-read filter does not classify it. Either fails the exact assertion.

The unchanged shared owner, crates/wyrd/wyrd-testing/src/statements.rs:36-45, installs a global tracing subscriber before server startup. Its on_event at lines 74-115 retains sqlx query events inside the selected handler spans and takes full SQL when available. Authentication middleware and background work are outside this declared capture boundary. The task honestly distinguishes that boundary from all database protocol work: the recorded six comprise five Card-data SELECTs plus COMMIT, with no captured BEGIN.

The test preserves exact statement-vector equality between cardinalities at line 6185, the forbidden inbound relationship SELECT assertion across both vectors at lines 6186-6192, Card equality at line 6193, and exact UID plus absence of inbound/inbound_refs at lines 6194-6198. Equality extends the no-inbound assertion to the larger fixture. The numeric checks strengthen the original test without weakening its semantic assertions or introducing alternate machinery.

The changed test's rustdoc states the workflow, invariant and panic conditions. It returns no Result, so an Errors section is not applicable. No public contract, generated artifact, error type or production SQL changes in this delta.

## Task evidence and unchanged acceptance

tasks/UIPERF-UNOWNED.md:404-415 now records the same per-route (6, 5) capture budget, COMMIT accounting and both fixture sizes. Its FIND-1 server-statements closure row at line 433 describes the exact assertions and retains the exact focused selector with a passing result. This agrees with the test rather than confusing five data SELECTs with six captured statements.

The existing before/after sections retain HTTP requests, SQL/Bifrost counts, sequential waves, five-sample median latency and measured-versus-derived provenance. The r3 table and later follow-up remain historical production measurements; r5 changes only proof and its description, so production latency remeasurement is unnecessary. The additional captured COMMIT does not increase the data-SELECT budgets used by those tables.

The r4 accepted implementation criteria (a)-(e), related-page request/statement pins, EXPLAIN coverage, live reference/declaration behavior, intake attribution, tenancy, audit, durability, contracts and user journeys are carried forward. There is no production change in the r5 delta, and the previously reviewed Card SQL/service, relevant Data consumers, migration and completion-route paths have no changes between the r4 candidate and the r5 delta base. The inherited index/tenant evidence cites 20260601000018_card_relationships.sql, 20261024000000_flat_card_identity.sql and 20261126070000_card_relationship_source_identity.sql. No new SQL requires a new migration or plan proof. No cache, materialized view, framework or benchmark is introduced. Previously closed findings remain closed; UNOWNED-5/-11 remain outside this review's assigned scope.

## Execution and limits

The current request supplies candidate-bound execution evidence: the exact selector pg_card_declaration_route::card_read_statements_do_not_grow_with_referencing_cards passed 1/1 at 85ece7fff through scripts/postgres/with-test-postgres.sh using repository Postgres. This is accepted as supplied orchestrator execution, not claimed as rerun during validation. The task's R selector maps to that existing focused runner.

The supplied review-uiperf-unowned-r5-checks.log ends with exit 0. It records workspace all-feature/all-target Clippy, server Clippy, TypeScript/native/package checks, UI checks with zero errors/warnings and 194 passing tests, and codegen synchronization. That log does not itself contain the focused Postgres test result; the candidate-bound execution supplied in the request is separate evidence. Historical broader SQL/SDK/MCP/Python executions remain carried-forward evidence rather than new executions.

Review-time git diff --check 068ddfc33 85ece7fff and mise run fmt:check passed. HEAD was checked at the immutable candidate, and no source or test edits were made. No new runtime suite, load or benchmark was run. There is no unresolved requirement or necessary execution gap after considering the supplied focused run and source assertions.

Convergence: r4 left an incomplete mandatory assertion, not a production defect. R5 makes precisely that bounded correction in the existing test and aligns the task record; no expanded expectation or redesign is needed.
