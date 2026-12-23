# TASK-007 immutable review subject

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verification-workflow-ui-resume`.
- Base: `5eb3241d60e230637f3d8686a505cc2ffcb1b785`.
- Candidate: `1010f06eb123cf1f7ff13459c17200461f58bfc4`.
- Original task: `changes/active/verification-workflow-ui/tasks/TASK-007-delivery-status.md`, as committed in the candidate.
- Assigned contract: SPEC-verification-workflow-ui revision 8, approved in `05fc05138`; the candidate contains approved revision 9 (`71355c104`), which adds the separate task-local wait work. Reviewers must establish preservation of the assigned contract.
- Supplied range: four commits adding task evidence, 110 lines to `ui-library.integration.test.ts`, and 178 lines to `ui-pages.integration.test.ts`. The complete task's production implementation predates this range and remains in acceptance scope.
- No prior TASK-007 task-review verdict was found. This is a first review, not remediation.

## Navigation and boundaries

| Owner | Connected paths and consumers |
|---|---|
| Retained status | `components/verification/service.rs`, retained execution/input readers, accepted result and status records |
| Provider facts | `components/github/delivery.rs`, existing canonical delivery records, `pg_github_delivery.rs` |
| Authorization | retained Repository parent, current grants, unknown/unauthorized and tenant boundaries, `pg_github_pull_requests.rs` |
| Shared UI | `VerificationExecution.svelte`, `observe.ts`, Node/MCP read executors and host action intents |
| Page navigation | PR selected generation, exact member URL and return context, production BFF/browser |
| Proof | task scenarios 1–5, UI unit/integration cases, existing server and SDK/MCP selectors cited in task |

This map directs inspection; it is not a coverage claim.

## Independent assignments

- `behavior_rev`: complete requirement/scenario/proof and repository-rule review, shared hosts, browser navigation, visual comparison and TDD history; report `task-review-behavior.md`.
- `domain_rev`: retained execution authority/data lifecycle, queue-free state and delivery reconstruction, visibility failures, provider outcome replacement semantics; report `task-review-domain.md`.
- A fresh `ponytail_rev` will validate both reports, every proposed finding, requirement coverage and specialist sufficiency in `findings-validation.md`.
- No separate broad repository, abstraction or outage/recovery specialist: the primary covers ordinary repository rules and UI failure paths, and the domain specialist covers the material durable-data/security/lifecycle seam. No new service topology, abstraction or production architecture is added by the supplied range.

## Workspace and verification limits

The workspace has unrelated uncommitted TASK-006/006A and UI changes, including other hunks in the browser-test file. Those changes are excluded. Reviewers inspect committed candidate source with `git show` where workspace content differs, and write only new review reports. No source, task implementation, staging or Git configuration changes are authorized by this review.

There is no repository-root `.codegraph/` directory, so CodeGraph is skipped. Shared-memory lookup found general preferences, but no specific TASK-007 review evidence. Current repository instructions override the older memory preference requesting automatic benchmarks.

An attempted `mise exec -- python` failed before execution with `orca-linux.AppImage is not a valid shim`; the `rg` shim fails likewise. Existing recorded candidate test evidence will be assessed independently. No successful review-time runtime verification is claimed unless separately recorded.

Screenshot evidence supplied by the caller is under `/tmp/claude-1000/-home-thorrester-Documents-GitHub-wyrd-worktrees-verification-workflow-ui-resume/4a2bb152-aeaf-46f6-8962-a311be83cdea/scratchpad/mock/` and its sibling `prod/`. Approved mock source and recorded captures are separate from maintainer approval of differences.
