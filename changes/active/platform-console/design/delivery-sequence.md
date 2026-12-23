# Console rebuild delivery sequence

The [finalized design](notes.md#rebuild-handoff) defines six outcomes in one console release. [Revision 6](../spec.md#approval-boundary) preserves the order through 004 and makes 005–011 ordered delivery groups. The sequence governs development only. Concurrent reads, cancellation and race tests remain mandatory.

## Spec-driven delivery and test-driven tasks

Follow [SDD](../../../spec-driven-development.md#delivery-sequence) and the
[task handoff](../acceptance.md#before-starting-a-task). After independent
004 PASS, work one slice at a time. Exercise the first real consumer before
extending a shared design. Verify the affected behavior, obtain independent
PASS and commit the reviewed slice with its evidence when authorized.
Verify integration before dependent work. If Git actions are outside scope,
hand off the pending integration. Keep the order even where work could
overlap so each review has a stable predecessor. The last slice proves the handoff with the actual
predecessor outputs. Reuse earlier verdicts without another group review.

Apply [AC-P and AC-I](../spec.md#evidence) to the affected reads and interactions from the first test.
Pin the inherited per-owner costs before recomposition. Use positive controls
and show how each distinct measurement detects an omitted or extra operation.
Exercise each affected surface through its real journey against WyrdTestServer
and repository PostgreSQL. Browser slices drive the SPA through Rust to storage. Mock external
providers only where the journey calls for them. Unit tests, renders and
intercepted browser responses alone cannot close a server guarantee.
Keep broad integrated verification at change review. No benchmark run is
requested by this packet.

## Execution target after approval

Read down the table. AC numbers identify product outcomes. Plan each remaining
group when its predecessor closes. The 006–011 links preserve scope and proof
until then. Replace each group with executable slices in order, transferring
every case to its first capable owner. Resolve the next group’s dependency to
the last slice. The boundaries below guide planning within the approved scope.

| Order | Assignment | Product evidence |
| --- | --- | --- |
| 001 | [Connect to one Rust server](../tasks/TASK-001-transport-host.md) | AC-1 |
| 002 | [Sign in, recover access and enforce explicit grants](../tasks/TASK-002-identity-authorization.md) | AC-1, AC-5 |
| 003 | [Enter the TanStack console and manage your account](../tasks/TASK-003-spa-shell.md) | AC-1 |
| 003B | [Cut over to the embedded SPA and generated contracts](../tasks/TASK-003B-single-owner-contracts-and-spa-cutover.md) | AC-1 foundation, RT-1/2 distribution removal and assertion transfer |
| 004 | [Investigate a recorded result without losing context](../tasks/TASK-004-investigation.md) | AC-2 |
| 005A | [Promote supported declarations and bindings together](../tasks/TASK-005/TASK-005A-declaration-cutover.md) | AC-3, AC-4, AC-5 |
| 005B | [Schedule each binding across restart](../tasks/TASK-005/TASK-005B-binding-scheduling.md) | AC-3, AC-4 |
| 005C | [Manage destinations and send authorized tests](../tasks/TASK-005/TASK-005C-destination-management.md) | AC-4, AC-5 |
| 005D | [Recover partial delivery and inspect retained outcomes](../tasks/TASK-005/TASK-005D-delivery-recovery.md) | AC-4, AC-5 |
| 006 | [Inspect exact Card versions and compare Runs](../tasks/TASK-006-registry-experiments.md) — One real Card from list to pinned detail and Back · remaining kind-specific views by distinct behavior · binding selection and file access · Service charts · Run comparison and curves · current outputs and lineage | AC-3. 007 opens the exact Repository, version and Verifier. |
| 007 | [Configure notifications and review a pull request](../tasks/TASK-007-verification-workflows.md) — Configure and test a destination from the browser · edit a binding and follow delivery history · connect a repository · distinguish two reviews of one commit · inspect findings and return from the exact execution | AC-4. 008 reuses the existing integration state and links. |
| 008 | [Administer access, Gateway and platform operations](../tasks/TASK-008-administration-gateway.md) — Scoped access and Settings navigation · invitations and Service accounts · SSO and credentials · integration and retention controls · Gateway usage and deployments · budgets and pricing · capture under pressure · platform sign-in and provisioning · operational diagnostics | AC-5. 009 receives the eight measured Settings sources, Gateway summary and platform access. |
| 009 | [Measure usage, free space and adjust quota](../tasks/TASK-009-usage-capacity.md) — Historical storage versus current capacity · accepted ingress and replay · usage report · operator quotas · eligible cleanup · workspace overview | AC-5, AC-6. 010 consumes measured usage, coverage, acceptance times and policy revisions. |
| 010 | [Manage simulated subscriptions and workspace recovery](../tasks/TASK-010-hosted-lifecycle.md) — One simulated operation through restart with local startup and CI discovery · plan selection across hosting modes · cycle charges and corrections · delinquency and recovery · voluntary deletion and undo | AC-6. 011 can exercise OSS, priced-only and simulated hosted installations. Follow the [billing order](new_style/usage/delivery-plan.md#7-delivery-order-and-exit-criteria). |
| 011 | [Run the guides and release the Rust-hosted console](../tasks/TASK-011-onboarding-release.md) — Verification quickstart · Bifrost quickstart · telemetry quickstart · verify the single distribution and required image matrix · run the [four connected journeys](#evidence-that-crosses-workstreams) | AC-1–6 integrated. Final review reconciles the same candidate and evidence once. Product fixes return to the affected owner. |

005A keeps registration, grant encodings and immutable dispatch fields atomic.
Review the first working promotion and registration path before extending
scheduling or provider behavior. 005D connects those bindings to delivery.
006 consumes exact versions and bindings. 007 uses the same destination
operations and delivery history. It proves browser behavior with the 005
fixture. After 011, reconcile all journeys, transfers and release results
against the same candidate once at change review.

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
| 009 | Usage, capacity and cleanup | Correct meter semantics first. Verify quota overrides and eligible cleanup against the measured inventory in order. Confirm unknown periods, delayed refresh and no retrospective charge changes. | workspace-overview, usage, storage, quota |
| 010 | Hosted lifecycle | Policy boundaries enable the provider simulator. Join correct meters, quotas and cleanup before plan UI acceptance. Prove anniversary charges, grants, tax, corrections, delinquency, cancellation, deletion and recovery. | lifecycle, billing, deletion |
| 011 | Developer onboarding | Use actual SDK and CLI examples and the new transport. Exercise YAML and native verification, Bifrost create/write/read and OTEL configuration and transmission. | quickstarts |

## Evidence that crosses workstreams

- **Developer journey.** Start from a clean install. Exercise the three guides, inspect the resulting evidence and return using a saved link. Verify cancellation through Oracle, bounded reads at two sizes, pruning, exact selection, and isolation on sign-out and Back.
- **Team journey.** Provision a workspace, invite a member, assign explicit access and bind multiple Verifiers. Drive the GitHub mock through a multi-step review, inspect findings and confirm delivery history. Repeat as a denied viewer and platform admin.
- **Resource journey.** Follow the [billing dependency order and acceptance matrix](new_style/usage/delivery-plan.md#7-delivery-order-and-exit-criteria). Exercise independent pricing expectations in ordinary integration coverage. Start the GitHub and billing mocks together in plain `mise run dev:full`. Demonstrate stock OSS, priced-only OSS and simulated hosted behavior, including replay, interrupted confirmation and isolation.
- **Release journey.** Exercise both supported image families, local and gateway deployment, native gRPC and explicit overrides, security headers, cookies, streaming, static cache updates and an old tab after deployment. Verify supported headless surfaces, internal UI reuse and absence of retired runtime or publishing paths. Record measured results separately from design ceilings.
