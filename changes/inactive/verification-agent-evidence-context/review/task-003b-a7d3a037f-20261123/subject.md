# TASK-003B immutable review subject

- Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping
- Candidate: a7d3a037f7e3893780252ef540bffa29de831d0e (evidence commit).
- Destination checkpoint/base: 9b31998b280ab1b28b57bde6c34aaec8dd0cb48f.
- Merge: d85a22b8d34a6e0dd0faaa5647f67895a0811422.
- Pinned source: 05fc05138a0a72d59a2fd9b96fae5e6e4ad6f285.
- Earlier destination: 571d0e4c242d90896fa9c7c475152a149627cd34.
- Original task: ../../tasks/TASK-003B-merge-authorization-parent.md, checkpoint version; candidate version holds execution evidence.
- Contract: maintainer direct integration instruction; no separate spec, no TDD, benchmarks waived. Existing product/security/storage architecture remains authoritative. Do not invent spec prerequisite or benchmark obligation.
- Initial working tree: clean; HEAD equals candidate. Review writes reports only.

## Inspection ranges and navigation

Read git diff 9b31998b2...a7d3a037f for integration delta; git show --remerge-diff d85a22b8d for merge resolution context; compare candidate to pinned source to distinguish destination behavior preserved from integration repairs. Do not re-review the entire upstream feature as newly implemented here.

- Pure permission owner: wyrd-spec auth permission.rs/permission_scope.rs; runtime checker; boot SYSTEM caller, Cards service and hosted blocks.
- MCP/KMS: server mcp/external.rs, components/operators/secrets.rs, boot/mod.rs, config.rs, testing server builder; external MCP and Agent-source journeys.
- Tracking/recovery: vala-bifrost-redux tables/experiments.rs and shared Scribe fence/replay; server experiments history/service; migration hardware_rows version; server/Rust SDK experiment_tracking journeys.
- Projections/consumers: Python verify exports/stubs and conftest; TypeScript support judges/authoring types; Rust example judges; docs verification guides; generated workspace-hack/codegen/docs.
- Extra repairs: Forge shared-root assertions; operator renewal role fixture; Desk deployment future boxing.
- Verification evidence: candidate task acceptance entries. Check actual assertions/source and accessible command records; reported results are claims to audit, not predetermined PASS.

## Assignments

- behavior-rev: all four acceptance entries, evidence sufficiency and shipped-language projection/consumer assertions, ordinary repo rules, Git completion and integration scope; retains all unassigned coverage.
- domain-rev: permission/Card-scope/ToolId and external MCP credential/KMS/tenant boundaries, including startup and per-invocation failure isolation.
- invariant-rev: Bifrost accepted/rejected replay, experiment history/coordination and migration collision, shared memory accounting assertion repair; includes system interruption/recovery implications for this bounded seam.
- Fresh ponytail-rev follows discovery: independently validate coverage, proof and proposed findings, challenge unnecessary correction burden; independently validate any new validator finding via another reader.
- No separate repo/maintainer/system reviewer: behavior-rev owns cross-tier conventions and consumer changes; no new owner/abstraction is proposed, and domain/invariant assignments explicitly include failure containment and recovery.
