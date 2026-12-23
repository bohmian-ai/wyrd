# TASK-003 review subject

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verification-agent-evidence-context-task-003`.
- Base: `9ab076082308055da7bba61f51460350adfdb175`.
- Candidate: `c1119d57e2fa4e722e08f0fe4c9d801157722bba`.
- Base is the merge base; inspect `git diff 9ab076082...c1119d57e` directly.
- Approved authority: `changes/active/verification-agent-evidence-context/spec.md`, revision 6, status approved; approval recorded in its introduction.
- Original task: `tasks/TASK-003-experiment-tracking-core.md` in that packet. Evidence C1–C9 and gate results are recorded there at the candidate. Its metadata still says proposed; this review is explicitly maintainer-initiated.
- Initial HEAD equals candidate and working tree was clean. No `.codegraph/` directory exists.
- This directory holds review reports only. Source and original packet remain immutable.

## Navigation map

| Owner | Producers, consumers and evidence |
|---|---|
| `wyrd-spec` | `experiment.rs`, Card Experiment definition, shared record validation, wire shapes and error catalog |
| `wyrd-client` | `Experiments`, StartRun/Run handles, bounded recording and transport; Rust SDK exports |
| `wyrd-server` | Experiment HTTP routes and MCP tools share Tracking service; history reader projects Bifrost rows; Scribe outbox stages records |
| `wyrd-sql` | Experiment Run registration/lifecycle query owner and migration; actual TenantConn/RLS boundary |
| `vala-bifrost-redux`, `vala-sql` | Four built-in schemas, namespace catalog and Forge namespace migration |
| Clients and projections | CLI experiment commands, Rust integration story, HTTP and MCP journeys; Python/TypeScript Card projections |
| Documentation | CLI/MCP references, generated error reference, machine-readable docs and served OpenAPI |

This map identifies navigation only; reports establish coverage. TASK-004 owns Python/TypeScript recording wrappers, publication helpers and hardware sampling. TASK-003 includes associations to existing Cards and affected mechanical projections.

## Review procedure

Fresh behavior, invariant, domain and repository reviewers write separate reports. A fresh validator independently checks all proposed findings and coverage before the orchestrator writes the verdict. No implementation, commit or push is authorized by review. Cargo runs are serialized through the root orchestrator.

The task records TDD violations for scenarios 2–4 and portions of 5. Behavioral verification is evaluated separately; no historical RED reconstruction or production churn is requested.
