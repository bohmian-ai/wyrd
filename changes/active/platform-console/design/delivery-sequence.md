# Console rebuild delivery sequence

The [finalized design](notes.md#rebuild-handoff) defines six product outcomes. Revision 5 delivers them through twelve sequential assignments. Each task consumes the reviewed result of its predecessor. The order governs development only. Concurrent reads, cancellation and race tests remain mandatory.

## Spec-driven delivery and test-driven tasks

Follow [SDD](../../../spec-driven-development.md) and the
[task handoff](../acceptance.md#before-starting-a-task). Each task owns
its scenarios from the first focused test through independent review of
the complete result. Use existing capabilities or the named predecessor
output. Keep each task intact and run the twelve tasks sequentially.

Include [AC-P and AC-I](../spec.md#evidence) with the initial tests.
Pin the inherited per-owner costs before recomposition. Use positive controls
and show how each distinct measurement detects an omitted or extra operation.
Use real browser → Rust → storage journeys and applicable SDK, CLI and MCP
journeys against WyrdTestServer and repository PostgreSQL. Mock external
providers only where the journey calls for them. Unit tests, renders and
intercepted browser responses alone cannot close a server guarantee.
Keep broad integrated verification at change review. No benchmark run is
requested by this packet.

## Execution target after approval

Read down the table. Each link names one complete assignment. Its completion section defines the output available to the next task. AC numbers identify product outcomes independently of task numbers.

| Order | Assignment | Product evidence |
| --- | --- | --- |
| 001 | [Connect to one Rust server](../tasks/TASK-001-transport-host.md) | AC-1 |
| 002 | [Sign in, recover access and enforce explicit grants](../tasks/TASK-002-identity-authorization.md) | AC-1, AC-5 |
| 003 | [Enter the TanStack console and manage your account](../tasks/TASK-003-spa-shell.md) | AC-1 |
| 003B | [Cut over to the embedded SPA and generated contracts](../tasks/TASK-003B-single-owner-contracts-and-spa-cutover.md) | AC-1 foundation, RT-1/2 distribution removal and assertion transfer |
| 004 | [Investigate a recorded result without losing context](../tasks/TASK-004-investigation.md) | AC-2 |
| 005 | [Register supported Cards and dispatch from their bindings](../tasks/TASK-005-declaration-cutover.md) | AC-3, AC-4, AC-5 |
| 006 | [Inspect exact Card versions and compare Runs](../tasks/TASK-006-registry-experiments.md) | AC-3 |
| 007 | [Configure notifications and review a pull request](../tasks/TASK-007-verification-workflows.md) | AC-4 |
| 008 | [Administer access, Gateway and platform operations](../tasks/TASK-008-administration-gateway.md) | AC-5 |
| 009 | [Measure usage, free space and adjust quota](../tasks/TASK-009-usage-capacity.md) | AC-5, AC-6 |
| 010 | [Manage simulated subscriptions and workspace recovery](../tasks/TASK-010-hosted-lifecycle.md) | AC-6 |
| 011 | [Run the guides and release the Rust-hosted console](../tasks/TASK-011-onboarding-release.md) | AC-1–6 integrated |

Transport is verified through existing callers before browser boot. Account exercises the shell before Verify. The declaration change includes its grant encodings and delivery snapshots. Registry consumes that model before review uses it. Administration provides measured sources before Usage composes Overview. Policy and cleanup precede hosted simulation. 011 verifies the integrated distribution across all release targets.

003B follows independent 003 PASS immediately and supersedes temporary host retention. It owns removal, adds no study and hands 004 the Rust-served SPA, generated wire contracts, shared Query lifecycle and Chromium harness. Require independent 003B PASS before 004. No intermediate release. Use the [assertion ledger](../acceptance.md#browser-assertion-transfer) for each task’s first available browser proof.

Throughout the incorporated designs, earlier task counts, deleted UI source links, loader diagrams and host commands describe the historical baseline only. Resolve historical files against the ledger revision. Use the [003B owner map](../tasks/TASK-003B-single-owner-contracts-and-spa-cutover.md#canonical-single-owner-map) and current tasks for implementation. Product decisions, study assignments, read contracts and limits still apply.

## Integration responsibilities

- **Replace the runtime end to end.** Keep React and Vite. TanStack Router replaces React Router, Query owns remote state and Virtual handles waterfall rows. Rust serves assets and owns all former BFF duties. Node remains build and development tooling. Remove runtime SSR, bundled NGINX, public UI package distribution, Node executor and interactive MCP App. Preserve headless MCP tools and discovery.
- **Cut over clients together.** Inventory tenant product routes, bootstrap, platform and external protocols. Move tenant product routes to the shared tenant prefix. Update OpenAPI, HTTP consumers, shared client, affected SDKs, CLI, MCP, docs and examples together. Keep explicit credentials and cookie audiences separate. Include tenant discovery, HTTPS gRPC defaults and overrides, local HTTP, public origin, trusted proxy, TLS and streaming. No aliases or automatic new SDK methods for UI projections.
- **Move analytical ownership first.** Apply [Verify](ui-architecture.md#verify-read-contract-and-budgets), [Observe, Execution and Trace](backend-reads.md) and [Gateway, Home, Experiments and Service charts](product-reads.md). Keep raw user SQL in Workbench and authored dashboards. Record HTTP requests, sequential waves, Bifrost statements and control-plane work separately. Preserve historical evidence independently of live Cards and queue rows.
- **Reconcile product contracts.** Replace Trigger, Operator and Audit Cards with binding-owned activation, reusable destinations and the existing permission audit mechanism respectively. Execution stays outside the Card inventory. Separate Card and execution grants, role definition and scoped assignment. Preserve explicit key ceilings. Specify notification permissions, delivery snapshots and retries, Gateway principal budgets, capture permissions and workspace secret ownership.
- **Cover both hosting models.** Signup and discovery depend on deployment configuration. Workspace and platform sessions stay isolated. Keep human-only browser access, admin reset-code recovery without email and fresh proof on sensitive operations. Storage correction, cleanup, quota overrides and disabled commercial paths ship in OSS. Hosted subscription behavior and simulation share the OSS implementation. The live Stripe connector stays external.
- **Prove each outcome at delivery.** Every slice includes its affected backend, client, browser, negative cases, documentation and evidence. The [gallery](new_style/index.html) defines visual states. It cannot grant a capability. Follow the [authority reconciliation](ui-architecture.md#authority-reconciliation). Name any proposed migrations explicitly. Preserve tenant isolation and independent failure handling.

## Integration rule

003B preserves SQL correctness evidence with executable server checks before deleting client SQL. Each later task builds its typed Rust read before attaching the corresponding SPA consumer and measures the actual plan there. Keep one owner for each shared registration point. Integrate small verifiable changes frequently within an assignment, following [DORA’s small-batch guidance](https://dora.dev/capabilities/working-in-small-batches/). No compatibility layer or separately released transition is needed.

## Study coverage

These rows map the 78 approved studies to owners. They are acceptance coverage within the assigned work. Companion states and shared styling apply wherever reused.

| Task | Outcome | Dependency and proof | Approved studies |
| --- | --- | --- | --- |
| 003 | Runtime and visual foundation | Build-time assets, semantic tokens, fonts, accessibility, narrow layouts, shell, routing, session cancellation and deployment skeleton. Verify deep links, API errors, callback handling and theme persistence. | shells |
| 003 | Workspace access | Rust session and method contracts. Cover signup, discovery, invite, switching, contact verification, recovery, SSO, expiration and idle or restored tabs. Prove first-admin recovery before removing key login. | workspace-entry, workspace-login, invitation, password-reset, account |
| 004 | Verify | Typed search, independent summaries and facets, bounded predicates, cursors, time, Live and share links. Prove malformed and unauthorized filters never broaden results. | filters, charts, tables |
| 004 | Execution and Trace | Recorded authorization parent, exact identifiers and selective evidence retrieval. Prove approval, cancellation, retained results, waterfall, graph and OTel and GenAI inspectors. | executions, traces |
| 004 | Observe | Shared search and trace identity. Cover overview, trace matching, large traces, logs, metrics and Browser RUM with correct workspace scope. | overview, explorer, logs, metrics, browser |
| 004 | Home and analytical tools | Typed Home sections and authorized SQL paths. Verify partial failures, schema exploration, saved queries and authored dashboards. | home, workbench, schema, saved, dashboards, workspace |
| 006 | Registry and Card detail | Final Card inventory, scoped reads and shared frame. Preserve exact versions and kind-specific content. Service charts use typed reads. | registry, prompts, agents, services, models, data, artifacts, mcp, verifiers, repositories |
| 006 | Experiments and runs | Registry identity and typed experiments. Verify multiple metrics, plots, parameters and artifacts, comparison and lineage. | experiments, runs, run-metrics, run-comparison, run-lineage, run-hardware, run-artifacts, run-parameters, run-plots |
| 007 | Bindings and notifications | Activation and connection contracts. Prove trigger configuration, multiple Verifiers, destination changes, templates, test sends, retries and delivery history with current permission checks. | binding-detail, notifications |
| 007 | Pull request review | GitHub fixtures, bindings and execution links. Verify context extraction, step graph, findings, source navigation, multiple Verifiers and completion distinct from judgment. | github-integration, repository-list, repository-onboarding, review-repository, pull-list, review-navigation, review-workflow, findings |
| 008 | Workspace administration | Grant model and tenant controls. Cover custom roles, scoped grants, people, Service accounts, SSO, credential replacement, integrations and retention. Prove denial outside assigned scope. | settings-navigation, people, roles, service-accounts, sign-in, secrets, integrations, expiration |
| 008 | Gateway | Typed usage and principal authorization. Exercise deployment state, pricing, Service account budgets and redacted or authorized capture. No platform content access. | gateway-overview, gateway-deployments, gateway-controls, budget-editor, gateway-capture, gateway-pricing |
| 008 | Platform operations | Separate platform sessions, grants and diagnostics. Confirm sensitive changes as the same admin, provision workspaces and admins, configure mail and providers, inspect server-only traces. | platform-auth, platform-overview, platform-directory, platform-config, platform-performance |
| 009 | Usage, capacity and cleanup | Correct meter semantics first. Then inventory and deletion can proceed alongside quota overrides. Confirm unknown periods, delayed refresh and no retrospective charge changes. | workspace-overview, usage, storage, quota |
| 010 | Hosted lifecycle | Policy boundaries enable the provider simulator. Join correct meters, quotas and cleanup before plan UI acceptance. Prove anniversary charges, grants, tax, corrections, delinquency, cancellation, deletion and recovery. | lifecycle, billing, deletion |
| 011 | Developer onboarding | Use actual SDK and CLI examples and the new transport. Exercise YAML and native verification, Bifrost create/write/read and OTEL configuration and transmission. | quickstarts |

## Evidence that crosses workstreams

- **Developer journey.** Start from a clean install. Exercise the three guides, inspect the resulting evidence and return using a saved link. Verify cancellation through Oracle, bounded reads at two sizes, pruning, exact selection, and isolation on sign-out and Back.
- **Team journey.** Provision a workspace, invite a member, assign explicit access and bind multiple Verifiers. Drive the GitHub mock through a multi-step review, inspect findings and confirm delivery history. Repeat as a denied viewer and platform admin.
- **Resource journey.** Follow the [billing dependency order and acceptance matrix](new_style/usage/delivery-plan.md#7-delivery-order-and-exit-criteria). Exercise independent pricing expectations in ordinary integration coverage. Start the GitHub and billing mocks together in plain `mise run dev:full`. Demonstrate stock OSS, priced-only OSS and simulated hosted behavior, including replay, interrupted confirmation and isolation.
- **Release journey.** Exercise both supported image families, local and gateway deployment, native gRPC and explicit overrides, security headers, cookies, streaming, static cache updates and an old tab after deployment. Verify supported headless surfaces, internal UI reuse and absence of retired runtime or publishing paths. Record measured results separately from design ceilings.
