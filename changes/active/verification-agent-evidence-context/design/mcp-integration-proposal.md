# MCP integration before the remaining Experiment tasks

Status: finalized — approved discovery revision 2 and Experiment revision 16
record the corrected direction. Branch counts below are the original research
snapshot, not new integration evidence. No production or Git integration performed.

## Problem and desired outcome

TASK-005 Artifact inspection is complete. Before TASK-006 begins, the maintainer wants to bring the compact MCP and journey-selected surface work from verification-workflow-ui TASK-009 into this worktree. The outcome is one coherent public MCP discovery/dispatch surface and remaining Experiment tasks that deliver their approved journeys without automatically duplicating every HTTP capability into CLI, MCP and SDK methods.

The maintainer explicitly rejects blanket surface parity and requires MCP work before TASK-006. The existing source design already records agreement on compact discovery, administration on demand and the generic-write client-approval limitation. This proposal does not reopen those decisions. The corrected ordering below is authorized: discovery here, then branch convergence
before Experiment TASK-006.

## Verified repository state

Inspected local refs on 2026-11-26:

| Ref | Commit | Relationship |
|---|---|---|
| Current `change/verdict-response-mapping` | `e42673750` | 247 commits beyond `origin/main` |
| `task/verification-workflow-ui/TASK-005` | `bd83ece8c` | 90 commits beyond `origin/main` |
| `origin/main` | `57665045e` | Common ancestor of the two branches |
| Local `main` | `5436d19a2` | Different from current remote main; do not use as the integration baseline |

`mise exec -- git ls-remote origin refs/heads/main` returned the same full hash as `origin/main`, `57665045e356f6b684020dead6af12b14ae61a2c`. Main freshness was verified without fetching or moving a ref. Recheck at eventual integration time.

The source branch adds 255 changed paths relative to remote main; 38 paths also changed on this branch. Overlap includes contracts, authorization, hosted execution, UI, generated types, tests, architecture and mise configuration. This establishes a substantial integration boundary, not a claim that 38 textual conflicts will occur. No trial merge was run.

Both worktrees contain uncommitted work. This worktree includes workflow-skill updates, spec revision 15, task edits and review records. The source worktree includes staged and unstaged UI changes, workflow edits and additional tests. A merge of the source branch tip would not include those uncommitted changes.

Source TASK-009 is **proposed**, not implemented. It was introduced with the approval of source spec revisions 12/13 in commit `24dd70fa1b`. Its explicit dependency is source TASK-008, currently in **review**. Task number 005 in the branch name does not describe the branch's complete contents.

Current TASK-005 has a PASS remediation verdict at [the reviewed candidate](../review/task-005-r3-e42673750-20261126/verdict.md). Its review distinguishes the reviewed authority from newer uncommitted packet changes; retain that distinction when reconciling current revision 15.

## Recommended integration and ownership

Transfer the bounded MCP change, rather than merge the entire UI branch to obtain a proposed task. Bring its finalized design, research and REQ-030–032 contract into a small dedicated MCP packet in this worktree. Preserve original provenance and the approved behavior; do not copy the UI packet's unrelated requirements into the Experiment spec. Retire the source TASK-009 assignment when the transfer is accepted so two packets do not independently implement the same refactor. The source task ID remains provenance; a task in the new packet gets that packet's own ID.

This new packet is justified by an independent server-MCP owner and repository-wide surface-policy change, whose outcome does not depend on finishing the PR UI. It requires a bounded specification/planning handoff, not rediscovery of the approved MCP design. Source design files are `changes/active/verification-workflow-ui/design/task-009-mcp-{notes,discovery,research}.md`; source task is `tasks/TASK-009-compact-mcp-discovery.md`, all inspected at `bd83ece8c`.

Rebase the task's prerequisites onto actual capabilities already present here. The existing handler already has typed operation descriptors, request caller context, domain adapters, permissions and lifecycle tracking. Preserve the complete catalog in this integration baseline, including Experiment operations added here. Remove the dependency on PR feedback/completed-detail additions unavailable here; do not introduce their server behavior as MCP-refactor prerequisites. Future domain additions use the same operation owner and default to on-demand discovery.

Important source contradiction: approved UI spec revision 13 removes SDK/CLI/MCP finding-feedback surfaces, but TASK-009 and its design still require MCP feedback discovery/invocation. Reconcile those examples and acceptance scenarios to revision 13. Do not add feedback operations to satisfy stale task text. Existing verification/admin operations supply real read/write/idempotency/authorization proof.

Current delivery order (supersedes earlier pre-discovery merge advice):

1. Implement the approved discovery TASK-009 here using this worktree's actual
   catalog and completed tool/recording/reader capabilities. Source UI TASK-008
   completion/live proof and a source merge are not prerequisites.
2. Converge the branches before Experiment TASK-006. Reconcile additional
   operations through the new discovery path and verify the affected seams.
3. Continue Experiment 006–008 under their actual dependencies; the headless
   smoke does not depend on UI completion.

The maintainer explicitly authorized this correction. Earlier proposals to wait
for source UI closure or merge before discovery were unnecessary scheduling
gates, not functional dependencies. Preserve the source task's own deferred live
obligation without attaching it to TASK-009. No merge or commit occurs here.

## Connected MCP implementation flow

Authenticated MCP client → ten read descriptors, or eleven including eligible write dispatch → bounded search/browse → inspect one exact operation schema/effect/scopes → direct call or `wyrd.read` / `wyrd.write` envelope → existing typed domain adapter → existing service → unchanged structured result or stable refusal.

Keep the seven agreed direct tools: `wyrd.guide`, `cards.list`, `cards.get`, `bifrost.list_tables`, `bifrost.describe_table`, `bifrost.query`, `verification.get_execution`. Add search, describe, read and conditionally write. Other existing operations remain accessible by operation ID. Search does not mutate tools/list. Known IDs do not require a prior describe call.

Extend `crates/wyrd/wyrd-server/src/mcp/mod.rs::WyrdMcpHandler`, with one process-owned operation catalog supplying descriptors, discovery, selected schemas, exposure metadata and adapter dispatch. Reuse domain adapters and installed schema validation; avoid per-call schema compilation, external schema fetching, self-HTTP or another execution runtime. Pure facade contracts belong in wyrd-spec. The catalog earns its existence by preventing discovery/schema/dispatch drift.

Preserve exact-resource permissions, caller/tenant identity, audit boundaries, cancellation/shutdown tracking, idempotency and query bounds. Facades cannot recurse or change effects; `read` refuses mutations and `write` refuses reads. One visible write never grants another write. Generic `wyrd.write` has coarse host approval: blanket client approval covers the mutations allowed by its credential. The source design explicitly accepts this limitation; operation inspection does not restore native per-operation host approval.

### Public MCP versus hosted Agent tools

CodeGraph inspection shows two distinct adapters: public `WyrdMcpHandler` and hosted `verification/hosted/tools.rs::HostedTools`. Hosted dispatch accepts `BuiltinTool`, performs `tool:invoke` authorization, and supplies workspace-scoped Artifact readers and typed media. The public handler's catalog separately includes Experiment tracking operations. They share domain behavior where appropriate, not identical advertised tool inventories.

Limit this transfer to public MCP discovery and its real consumers. Do not replace hosted `BuiltinTool` names, per-tool permission identities, recording or Artifact media delivery with `wyrd.read`/`wyrd.write`. Those identities are persisted security/evidence contracts; migrating them is a different design. Audit hard-coded public-MCP calls and any registered external selection of Wyrd's public MCP. If those consumers actually use the changed catalog, update them without assuming all Agent tool sources do. TASK-007 must account for the actual request each route sends.

## TASK-006–008 revisions

| Task | Preserve | Proposed revision |
|---|---|---|
| 006 Experiment UI | Real recorded Runs → authenticated host/BFF → bounded query/preview → approved screens; browser interaction, stale response, authorization and large-file proof | Record MCP as the maintainer-required scheduling predecessor, while retaining 004/005 as data dependencies. Use the established UI host/backend contracts. Do not add CLI/MCP/SDK domain mirrors for UI-only needs. Replace “fail first” and selectors “before RED” mechanics with focused proof. Reconcile revision-10 references with applicable revision-15 requirements and TASK-005's shipped reader/citation behavior. |
| 007 context compaction | One Skald accounting owner; actual rendered request; native/fallback/stop/recovery; exact references, media, charged usage and no repeated effects; shipped config/language proof | Reconcile older authority/freshness wording against the approved current contract and TASK-005 retained-authority behavior. Count actual direct hosted, external MCP and public-facade schemas/results where those routes are used; do not mandate changing every route to the facade. Remove per-scenario RED instructions. Keep explicitly approved SDK/YAML projections and language-boundary tests; no new CLI/HTTP/MCP convenience surface inferred from config changes. |
| 008 review smoke | Public Python record → submit → queue → registered Agent → real plot/table → cited result; offline default, explicitly selected live mode; separately selected live MLflow | Consume current TASK-005 returned references and actual tool-source path. Update any hard-coded public MCP invocations only where present. Preserve the independent external MCP path and its existing exact-tool authorization. Remove manufactured initial RED/per-scenario sequencing and reuse predecessor proof instead of rerunning its full negative matrix. Keep explicit paid-test selection, usage reporting and isolated MLflow command; no blanket new Rust/TS/CLI/MCP smoke replicas. |

At the original research snapshot, the three tasks referred to revisions 10/11
while the spec was revision 15. Their current handoffs now use revision 16. Do not mechanically bump their headers: check affected requirements and design, then carry forward unchanged promises and revise actual differences. Workflow simplification alone does not authorize dropping UI, provider-adapter, language-lifetime, tenancy or connected recovery proof. The current workflow already supersedes per-scenario RED/GREEN mechanics; task edits should remove the contradiction at its source.

No additional acceptance ledger, review gate, benchmark or model A/B harness is needed. Keep one existing acceptance list per task, add actual assertion locations/results there, and use focused affected verification with no routine baseline suite repetition.

## Standards conflicts and disposition

The current root AGENTS Code rule says “Put the durable contract in wyrd-spec, the behavior in the owning server crate, and the projection in each SDK.” Source REQ-032 and the maintainer's present instruction choose journey-selected projections instead. Update that owning rule during the MCP change. Keep first-class languages, shared server behavior and tests on every surface actually shipped. Review named explicit per-capability commitments separately; ending blanket parity does not erase them.

Clarify `agent_docs/agent-surfaces.md`'s “Read tools are always available” to cover eligible read discovery and invocation, without requiring every read to be individually advertised. Update `architecture/wyrd-design.md`'s named MCP projection sections, MCP docs/guide/setup and applicable spec/plan/implement/review wording where contradictory. Do not rewrite unrelated workflow material or silently alter the standards during this design turn.

## Verification and evidence limits

Prove real MCP client → authenticated `/mcp` → WyrdTestServer + repository Postgres → client behavior: exact compact list, deterministic bounded search/paging, exact schema inspection, real Experiment read, administrative read/change/readback, wrong-effect/unavailable/invalid-argument refusals, cross-tenant and insufficient-scope refusal, unchanged audit/lifecycle/cancellation, and no recursion. Update existing MCP/proxy/guide journeys under their owning runners. Use existing domain proof for unchanged services and add the missing facade-path assertions. Inventory all current operations rather than treating the source's historical count of 65 as a ceiling.

Primary sources checked:

- [MCP tools, protocol 2026-07-28](https://modelcontextprotocol.io/specification/2026-07-28/server/tools): tools/list may depend on presented authorization, should be deterministic, and must not change as a side effect of other connection requests. Preserve typed schemas, content and error conventions. Compact facades are a Wyrd design choice, not a protocol mandate.
- [Anthropic advanced tool use](https://www.anthropic.com/research/advanced-tool-use): supports deferred tool discovery to reduce initial context. Its provider-specific tool loading is not identical to this generic MCP facade and does not establish Wyrd savings or an optimal ten/eleven-tool count.

This was read-only research plus design-note maintenance. No merge, checkout, production changes, model calls, services, tests or performance experiment were run. Branch overlap is source evidence; runtime correctness and actual conflict resolution remain implementation/integration proof.

## Open decisions and handoff

Recommendation: move the bounded MCP work into its own packet here, remove its unrelated UI dependency, implement it before TASK-006, and revise 006–008 without changing their approved outcomes. Retain source provenance and record the ownership transfer in both packets when accepted. Full UI-branch integration is a separate delivery decision and is unnecessary for this transfer.

The maintainer agreed the transfer and progressive-discovery direction and
explicitly authorized removal of the pre-discovery merge gate. Current specs and
tasks record that correction; earlier selection-first recommendations below are
marked superseded. This document does not initiate implementation or a merge.

## Follow-up: built-ins and a concrete convergence milestone

### Hosted Agent tools (initial recommendation superseded)

The maintainer now explicitly requires progressive exposure as the internal catalog grows. [Hosted tool discovery](hosted-tool-discovery.md) is the current concrete proposal for TASK-009; it supersedes the earlier selection-first and measurement-gated recommendations in this record.

Verified in `crates/wyrd-spec/src/card/agent.rs`: there are 17 built-ins: Cards (2), Bifrost (3), filesystem (5), code execution (1), publication (1), Artifacts (3), and Experiments (2). Availability is not automatic exposure to every Agent. `AgentSpec::builtin_tools` resolves explicit `tool_names` and `tool_sources`; `{kind: wyrd, only: [...]}` narrows the built-ins. Whole-catalog selection includes every built-in except `publish`, which stays explicit and step-only. `HostedTools::open` constructs the registry from that selected list. The checked-in PR reviewer selects only `fs.read`.

Earlier recommendation, withdrawn as a default authoring policy: prefer explicit per-Agent narrowing over broad selection. The maintainer clarified that `tool_sources: [{kind: wyrd}]` deliberately removes that authoring burden and asked whether broad selection should use progressive disclosure at runtime. Preserve that authoring convenience. Tool count alone does not establish whether eager exposure or runtime discovery is preferable.

- A mounted-source reviewer selects `fs.read`, adding search/list only when its inputs require navigation.
- An Experiment reviewer selects Run search, Run Artifact listing and Artifact list/download/open; add Bifrost query for native table analysis and workspace/code tools when the workflow needs them.
- A producing step explicitly selects `publish`; judging checks do not acquire it merely because other Agents use it.

Keep per-tool authorization, domain permissions, exact recording identities, typed media/citations and workspace restrictions. Selection grants no authority. Clarify descriptions where necessary to distinguish filesystem text, original-byte download, bounded previews and native table queries; their different effects/outputs justify separate tools. No built-in removal or renaming is proposed.

If selected catalogs later become large, particularly through external MCP sources, deferred discovery can be designed over the attempt's accepted selected catalog. It must not expand an author's `only` selection, replace underlying built-in/external recording identities or add a broad invocation grant. No arbitrary threshold or provider-specific loading dependency is proposed now.

[Anthropic's tool-design guidance](https://www.anthropic.com/research/writing-tools-for-agents) supports distinct workflow-relevant tools with little overlap; [its deferred-discovery research](https://www.anthropic.com/research/advanced-tool-use) addresses larger catalogs. Applied to Wyrd, these support selection first for hosted Agents and progressive discovery for the broader public MCP operation inventory. This is a recommendation, not measured Wyrd selection-quality evidence.

Reuse existing selection and hosted journey proof: selected definitions reach the request, publication/workspace restrictions hold, exact authorization and recording remain intact, and real media/citations reach the Experiment reviewer. TASK-007 accounts for the actual selected definitions. No new evaluation harness, paid A/B study or benchmark is proposed.

### Corrected integration order

Approved discovery revision 2 removes source UI task completion and branch merge
as TASK-009 prerequisites. Implement discovery here, then converge branches
before Experiment TASK-006. Experiment revision 16 resolves the stale current-grant
wording to the existing accepted-run rule. The source's live GitHub proof remains
its own outstanding obligation; it does not block discovery in this worktree.

### Clarification: author selection versus model exposure

The earlier answer did not sufficiently separate these layers. A whole Wyrd source selects **16** current built-ins; the catalog has 17 and `publish` is excluded unless explicitly selected. This is authoring-time selection, not runtime discovery.

Verified request flow: `AgentSpec::builtin_tools` selects definitions → `HostedTools::open` registers them → `ToolSession::resolve` wraps selected built-ins and external tools for recording → `skald-agent/src/loop_runtime.rs::tool_descriptors` projects every attached tool's name, full description and input schema into the request template at line 418. The normal loop reuses that template while replacing messages. There is no on-demand built-in schema discovery in this path. Sharing request allocations does not remove the definitions from model context. The public MCP refactor alone does not change this hosted path.

Research qualification: [Anthropic advanced tool use](https://www.anthropic.com/research/advanced-tool-use), sections “When to use the Tool Search Tool” and “Set up Tool Search Tool for better discovery,” identifies 10+ tools, large schema token footprints (>10K), selection errors and multiple MCP servers as reasons to consider search. It recommends keeping frequently used tools loaded and deferring others, while explicitly acknowledging extra discovery latency and lower benefit for compact/frequently used tools. These are vendor guidance and vendor experiments, not a universal cutoff or proof about Wyrd. [Context engineering guidance](https://www.anthropic.com/research/effective-context-engineering-for-ai-agents) likewise emphasizes concise, unambiguous tools and the actual complete context.

Seventeen tools do not imply context exhaustion; neither does a large model window make schema tokens free. Actual cost depends on serialized descriptions/schemas, provider representation, attached external tools, instructions, history, media and reserved output. No Wyrd schema-token measurement or eager-versus-discovery quality measurement has been performed. The prior claim that this catalog is small enough to exempt categorically was unsupported.

Current direction: catalog growth is an explicit maintainer requirement, so hosted progressive discovery belongs in the TASK-009 proposal without a measurement prerequisite. The [current hosted proposal](hosted-tool-discovery.md) preserves broad kind: wyrd selection and uses three fixed search/describe/invoke controls over selected built-ins and external tools. It supersedes the proposed direct core and measurement-dependent scope decision above. Exact hosted permissions, recording and media remain authoritative; the concrete interface awaits agreement.
