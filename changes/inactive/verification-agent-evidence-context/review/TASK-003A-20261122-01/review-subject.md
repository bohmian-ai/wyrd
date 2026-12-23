# TASK-003A review subject

Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/verification-agent-evidence-context-task-003

Base: `2fd4f9c77c7b704ad904b8676993a6a1bfc399e5` (approved revision 8 and original TASK-003A, before implementation).
Candidate: `036d5cef7cb2515fb27fdfa126db4e8d09bf5d46`.
Read `git diff 2fd4f9c77...036d5cef7` directly. The caller's seven-commit checkpoint `5aeeb4563` is intermediate implementation, not the task base. Initial tracked working tree was clean; no .codegraph directory exists.

Authority: spec.md revision 8, TASK-003A-experiment-storage-queries-table-outputs.md, changes/spec-driven-development.md, AGENTS.md and nested directory rules, TESTING.md, agent_docs/{index,rust,errors,maintainer-style,agent-surfaces}.md. Owning architecture: wyrd-design.md Experiment and Recording and eventual consistency; bifrost-design.md Experiment tracking history and relevant append/catalog/query boundaries; wyrd-security-posture.md Tenant and data isolation/Postgres tenant binding. Design supplements referenced by task explain agreed mechanics; they do not create requirements.

## Navigation and assignments

- behavior-rev: all assigned requirements REQ-001–009 and all nine task scenarios; consumer contract, query composition/bounds/paging/completeness, Rust/HTTP/MCP/CLI, docs and deferred Python/TS surfaces, assertion/execution strength, TDD and applicable rules. Report task-review-behavior.md.
- invariant-rev: shared Run handle and lifecycle, native Arrow table registration/correlation, batching/partial delivery/retry/close fences and accepted counts, Bifrost-only completion and complete-only page refill. Trace client experiments.rs → server experiments service/history and existing ingest/ack owners → outbox/tables/readback. Report task-review-invariant.md.
- domain-rev: tenant/trust/persistent-data boundary, production SQL capability types and forward migration, caller-controlled descriptors/table/schema/layout, authenticated Bifrost query and SYSTEM output-count grants. Trace contracts → server → SQL/Bifrost owners → read consumers. Report task-review-domain.md.
- Fresh ponytail-rev will validate reports, every finding and coverage independently; report findings-validation.md. Validator-only new blockers require a separate focused source check.

Primary retains cross-tier rules/maintainability and unassigned boundaries. Separate repo/maintainer reviewers omitted: those concerns remain with primary, without a distinct material boundary. Separate system reviewer omitted: delivery failure/recovery is covered by invariant reviewer; domain covers persistent trust boundaries.

Changed owners: wyrd-spec experiment/card common contracts; shared wyrd-client experiments and bifrost re-exports; vala-bifrost-redux tracking schemas/default layouts; server experiments service/history/routes/MCP and scribe_outbox; wyrd-sql experiment_runs and forward hardware migration; CLI and MCP journeys/docs. Consumers: Rust integration/experiment_tracking; wyrd-testing server/experiment_tracking; existing HTTP/MCP/CLI clients and downstream TASK-004/005/006. Full SDK wrappers and UI remain deferred by TASK-003A.

Evidence: per-scenario assertions, commands, observed results and limitations in original task at candidate, plus commit chronology. User reports all nine pass, targeted journeys and mandatory checks pass. Independently inspect assertions and evidence; do not infer correctness from summary. TDD violations disclosed for scenario 7 re-splitting and scenario 8 refill/coordination-row removal; preserve separately. No benchmark target is part of current approved task; assess any applicable mandatory performance authority rather than inventing a target.

Only reports/remediation may be written in this directory. Do not change reviewed source, commit, push, implement fixes, or overwrite older reviews. Verify HEAD remains candidate. Report concrete material findings with requirement, exact source/assertions, scenario, consequence and smallest owner-level correction. No optional advice or new product requirements.
