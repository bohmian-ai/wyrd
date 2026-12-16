# TASK-001 focused UI performance remediation verdict

FIX_REQUIRED

## Immutable subject and scope

Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-001-r1.
Base: c76e32a839ecbeb143a008643963148abf5ad9a8.
Candidate: b48a122d230f23859eadd0910eeed46772353b18.
Comparison: git diff c76e32a839ecbeb143a008643963148abf5ad9a8 b48a122d230f23859eadd0910eeed46772353b18.
HEAD remained detached at the candidate. Only this review directory was written.

Original task: changes/active/wyrd-ui-refresh/tasks/TASK-001-core-pages.md.
Prior closure sources: review/ui-performance-audit/TASK-001.md and review/ui-performance-audit/UNOWNED.md under the same change packet. This review covers UIPERF-001-1 through UIPERF-001-7 and UIPERF-UNOWNED-6's Prompt comparison/header portion. Repository-policy binding count belongs to UIPERF-UNOWNED and is excluded.

The candidate contains approved spec revision 5; the original task records revision 4. The current instruction additionally supplies the 2026-11-26 revision-6 ruling that Verifier results carry verifier_ref, with production owned by UIPERF-VERIFY. That ruling governs the affected result-label consumer without reopening unrelated task scope or requiring this checkout to contain that producer's work.

## Authority and independent coverage

The maintainer's revised wyrd-task-review/SKILL.md in the wyrd-ui-refresh worktree superseded this checkout's skill. Applicable root and nested AGENTS.md, changes/spec-driven-development.md, TESTING.md, agent_docs maintainer/Rust guidance, the Card/inventory/artifact portions of architecture/wyrd-design.md and the tenant-binding portions of architecture/wyrd-security-posture.md were applied. Assigned behavior maps to REQ-001/002/003/004/030 and implementation-plan.md hard rule 2. The audit's explicit targets are the requested closure criteria; no measured dispute establishes that a target worsens latency.

A fresh remediation reviewer covered prior closure, changed owners, affected callers, SQL/contract boundaries, actual test assertions and evidence. A separate fresh focused validator checked every proposed retained blocker against source and authority. The calling role only coordinated and assembled these records. No additional broad specialist was selected: the changes use existing TenantConn/RLS and registry/query owners, conventional indexes and wire projections, and introduce no new audit writer, durable lifecycle, concurrency protocol or recovery topology. The assigned reviewers inspected those boundaries directly; additional review would duplicate that coverage.

Navigation map: tenant Home/detail routes consume overview.ts, service-host.ts, subject-host.ts and the shared cards/loaders/node executor. Registry reads pass through server Card routes/service into wyrd-sql cards/list.rs and field_resolver.rs. Contracts belong to wyrd-spec with Rust/CLI/Python/TypeScript projections. Proof lives in UI loader/transport/live tests, SQL migrated-plan tests, server route statement capture and SDK listing journeys. Bifrost consumers preserve time/workload/subject pruning and source-local failure states.

## Reconciled review matrix

UI paths below are relative to crates/wyrd/wyrd-server/wyrd-ui. Detailed assertions and retained findings are recorded once in findings-validation.md.

| Assigned scope | Implementation and proof | Result |
|---|---|---|
| UIPERF-001-1 bounded subjects, exact whole/declared totals, currencies and p95 | src/lib/overview.ts:315-392; bounded rendered-row test and live Bifrost cross-page/p95 cases | PASS initial load; FAIL continuation, FIND-TASK-001-18 |
| UIPERF-001-2 typed indexed UID batch | SQL field resolver/compiler, migrated UID plan for 1/20 UIDs, server one-SELECT capture, UI one-batch assertions | PASS SQL fix; result-only consumer violates current ruling, FIND-TASK-001-20 |
| UIPERF-001-3 newest stable version per newest readable family | Home latest/newest/limit12; SQL long-history/late-family/new-release rows, semver/visibility and route count assertions | PASS |
| UIPERF-001-4 one inventory statement, indexed narrow recent rows | SQL inventory and scoped long-history assertions; one route SELECT; migrated registration-index plan | PASS |
| UIPERF-001-5 bounded version page, independent evidence schedule and explicit continuation | Detail route and held-version-response test; shared header count; migrated family-order plans | PASS initial load; FAIL continuation, FIND-TASK-001-18 |
| UIPERF-001-6 artifact inventory reused from authorized exact read | wyrd-spec GetCardResponse, node executor transport assertion, real one-manifest route capture, completed/empty/denied reads and Model/Data journey | PASS |
| UIPERF-001-7 names issue without unrelated telemetry wait | Service/Model held-telemetry scheduling assertions | PASS former scheduling target; result-only enrichment superseded by ruling, FIND-TASK-001-20 |
| UIPERF-UNOWNED-6 Prompt comparison/header | One bounded header page; cards.ts:374-393 fallback; stable-only regression fixture | FAIL prerelease predecessor, FIND-TASK-001-19 |
| SQL tenancy, bounds and index support | TenantConn/RLS/object visibility retained; validated limits; migration and real production-statement plan tests | PASS |
| Contract ownership, projections, errors and generated parity | wyrd-spec owns new fields; SDK/CLI parity journeys, WyrdError and fallible-helper # Errors, supplied codegen check | PASS except mandatory item rustdoc, FIND-TASK-001-21 |
| Before/after counts, waves and measured medians | Task closure/before-after tables, inspected assertions, disclosed SQL timing method | PASS disclosed SQL timing scope; FAIL Home wave entry, FIND-TASK-001-22 |
| Correctness, tenancy, audit, durability and journey preservation | Existing exact authorization/integrity, independent section refusals, scoped SQL and real dependency tests inspected | FAIL Prompt correctness as above; no additional regression established |

Index evidence: crates/wyrd/wyrd-sql/migrations/20261126000000_card_list_indexes.sql:10-12 defines tenant registration order, :15-17 kind registration order, :20-22 family registration order, and :27-33 stable semantic latest selection. Partial lifecycle predicates match the reads. UID probes reuse the primary key in 20260601000006_cards.sql and tenant/UID uniqueness in 20260601000014_card_declaration_operations.sql. The measured family-step change and plan block bound support the recursive family walk in place of DISTINCT ON. No cache, materialized view or new framework was introduced.

## Findings, evidence and limits

Retained IDs are FIND-TASK-001-18 through FIND-TASK-001-22; prior rounds already used 1 through 17. Full validated scenarios, exact locations, authority, consequences and smallest corrections are in findings-validation.md. In particular, the stable-only predecessor limit is disclosed but violates the audit's explicit prerelease case. UID enrichment labels Bifrost result groups/windows on Home, Service and Model; it is not merely labeling bound Verifier Cards.

The before/after method reports a 30,000-row analyzed seed, one discarded warm-up and median of five statement-group runs with before/after identities. End-to-end loader and Bifrost latency were explicitly not measured; the temporary timing harness was not retained. These figures are accepted as disclosed SQL statement-group evidence, not independently reproduced page latency. No additional benchmark or end-to-end timing exercise is imposed. Domain statement counts distinguish SET/transaction/control-plane overhead. Continuation rows disclose their extra reads but do not close the targets.

The supplied /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-001-r1-checks.log ends with exit 0 and records workspace Clippy, UI checks with 14 files/174 tests and no Svelte errors/warnings, and codegen synchronization. Focused Rust/SQL, SDK and live UI/Bifrost execution is recorded in the task and was assessed against source assertions. No independent behavioral execution was attempted; no sandbox denial is claimed. The immutable comparison passed git diff --check. Shared guarantees are accepted at their existing owner; no redundant full-route harness is demanded.

This is the first focused performance remediation review, not a new full-task acceptance restart. Substantial conventional initial-load fixes close their targets. Remaining work is bounded continuation, comparison and result-label correction plus mandatory documentation repair; no arbitrary round limit or expanded product requirement applies.

Remediation: changes/active/wyrd-ui-refresh/review/uiperf-001-r1/TASK-001-R1-performance-closure.md.

FIX_REQUIRED
