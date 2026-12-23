# Progressive discovery for Wyrd Agent tools

Status: finalized — maintainer agreed the hosted progressive-discovery proposal on 2026-11-26. Ready for specification; not implementation approval.

## Problem and desired outcome

The maintainer requires a design that accommodates continued growth of Wyrd's internal tool catalog. Users should keep writing `tool_sources: [{kind: wyrd}]` without manually curating names to avoid context overhead. Selecting a capability catalog must not mean putting every tool's full schema into every model request.

Extend TASK-009 to cover public MCP discovery and Wyrd-bound Agent tool sessions. The selected capabilities remain available, while the model discovers detailed schemas only when needed. The fixed initial tool surface must stay independent of catalog size. The maintainer agreed the concrete interface below. It is design input for the TASK-009 specification amendment, not approved implementation scope.

## Current behavior and existing owners

`crates/wyrd-spec/src/card/agent.rs::AgentSpec::builtin_tools` combines tool_names and tool_sources. A whole Wyrd source currently selects 16 tools out of 17 catalog entries, excluding explicit step-only publish. Selection is not authorization.

`crates/wyrd/wyrd-server/src/verification/hosted/tools.rs::HostedTools::open` registers the selected built-ins and binds external sources. `crates/vala/vala-verify/src/blocks/tools.rs::ToolSession::resolve` creates one Dispatch over exact built-in/external identities and exposes RecordedTool wrappers. `skald-agent/src/loop_runtime.rs::tool_descriptors` projects every attached tool's name, full description and input schema into the model request template. There is no deferred schema discovery in this path.

The existing Dispatch and RecordedTool path already owns allowances, concurrency, cancellation, exact identity, recipient, call_id, errors and typed delivery. ToolBridge already invokes selected built-ins from code through the same dispatch with additional restrictions. Reuse these complete execution paths. Public WyrdMcpHandler is a different boundary with a different operation inventory; it does not own invocation-private workspaces.

## Research and its applicability

Primary documentation checked on 2026-11-26:

- [OpenAI tool search](https://developers.openai.com/api/docs/guides/tools-tool-search): deferred discovery keeps unused definitions out of model context; namespaced catalogs reduce initial detail; application-controlled discovery supports tenant/project-specific inventories. Native tool_search support depends on API/model. This supports separating capability inventory from model exposure, not assuming every supported Wyrd provider implements that API.
- [Anthropic tool search](https://platform.claude.com/docs/en/agents-and-tools/tool-use/tool-search-tool): definitions load on demand; custom search can return tool references, but each referenced tool must be declared in that provider's tool inventory. Native expansion therefore has provider-specific request/continuation requirements.
- [Anthropic progressive disclosure](https://www.anthropic.com/research/code-execution-with-mcp#progressive-disclosure): a compact search interface can retrieve selected definitions instead of presenting the whole catalog. Code execution is an additional approach, not a prerequisite for discovering or calling a tool.
- [Anthropic context engineering](https://www.anthropic.com/research/effective-context-engineering-for-ai-agents): clear, minimally overlapping tool definitions and relevant context matter alongside raw token count.
- [MCP tools](https://modelcontextprotocol.io/specification/2026-07-28/server/tools): public tools/list remains stable with respect to connection actions; discovery must not mutate that public catalog. A fixed facade meets this boundary without requiring dynamic native function loading.

Conclusion: progressive disclosure is supported by current provider guidance and experience. There is no universal research-backed tool-count cutoff, nor a guarantee that one interface improves every workload. The maintainer's catalog-growth requirement justifies implementing bounded exposure now; measuring today's schema tokens is useful evidence, not a prerequisite to deciding whether to solve growth. Vendor token/accuracy results are not Wyrd measurements.

## Recommended interface and connected flow

For a Wyrd-bound Agent with selected tools, give the model three fixed control tools:

| Logical name | Input | Output |
|---|---|---|
| `wyrd.search_tools` | Bounded query or empty browse, optional continuation | A bounded page of selected tool IDs, concise summaries, source and effect metadata, plus continuation |
| `wyrd.describe_tool` | One selected tool ID | Its exact description, input schema, available output schema, source, effects and authorization-on-call information |
| `wyrd.tool` | `{ "tool": "artifacts.open", "arguments": { ... } }` | The selected tool's existing typed result/media or stable failure, without an extra result wrapper |

Logical dotted names follow Wyrd vocabulary; existing provider-name projection makes them `wyrd_search_tools`, `wyrd_describe_tool`, and `wyrd_tool` where required. They are model-facing runtime controls, not new Card kinds or tools users must enumerate in tool_sources.

1. Existing Agent authoring and accepted invocation binding resolve tool_sources/tool_names into the selected catalog. Keep only and name collision validation; keep explicit publish semantics.
2. The model receives the fixed control schemas and short fixed instructions explaining search → describe → call. Do not embed a growing list of tool IDs, an enum of all names, all source names or a union of all argument schemas in those controls or instructions.
3. Search runs locally over the bound selected catalog, returning concise records. Reuse TASK-009's bounded deterministic lexical search/browse/paging mechanics. Describe reads one exact bound definition. Neither step calls the underlying tool or grants authority.
4. wyrd.tool resolves one selected ID, validates the nested arguments against its actual schema, and invokes the existing exact-tool Dispatch path. Known IDs may skip search/describe; discovery is guidance, not a capability handshake or persisted prerequisite.
5. The exact tool performs its existing invocation and resource authorization. Built-ins execute in process; external tools use their already-bound registered MCP client/credentials. Return existing ToolOutput with real media/references intact.

Example: an author selects kind: wyrd. The model searches for experiment review, describes experiments.search_runs and invokes it. It then discovers Artifact inspection, describes artifacts.open and calls it using the exact returned Artifact reference/path. The model receives real image pixels/cells and citations through the same TASK-005 delivery path. Adding another internal tool updates the catalog but does not attach its schema to that Agent's initial request.

Use this exposure for tools bound through the shared Wyrd verification tool session, covering step/check consumers and any other consumer of that same binding. Ordinary Skald custom/local tools outside Wyrd binding retain their existing owner and are not silently swept into a server capability catalog. Keep Skald provider execution domain-neutral. Explicitly selected individual Wyrd tools remain selected capabilities and are reached through the same compact session surface; no new eager/deferred authoring flag or size threshold is needed.

All selected registered external MCP tools participate in the same discovery. Leaving those eager would preserve the same growth problem behind another source kind. Search identifies exact qualified selected names; invocation resolves them to the existing pinned Mcp Card/tool identity. Do not use provider-normalized display names as authorization identity.

## Ownership and reuse with public MCP

Keep two context-bound projections over shared mechanics:

- Public MCP retains TASK-009's agreed seven direct tools plus operation search/describe/read/scoped write. It searches public operations available to that authenticated caller.
- Wyrd Agent sessions expose search/describe/tool over their accepted selected built-ins and external sources. They never inherit public admin operations just because the server also supports them.

Reuse a descriptor's actual schema, concise discovery metadata, deterministic search/paging and selected-schema validation where responsibilities match. Put the smallest domain-neutral catalog/search mechanics at the existing tool tier if both consumers need them. Keep public adapter behavior in wyrd-server and exact Wyrd execution/recording in the existing Vala ToolSession/Dispatch owner. Pure new public/control DTOs belong in wyrd-spec; Skald must not acquire a dependency on Vala/server. Exact private storage/module placement remains implementation-owned.

One authoritative definition per underlying tool supplies describe and invocation. Do not duplicate an operation's contract between public and hosted projections, add a second registry of executable behavior, call public MCP/HTTP from a hosted session, or introduce an extensibility framework. Existing tool descriptions/schema owners stay responsible for their meaning.

## Permissions, failures, limits and evidence

- A generic tool control grants no generic invocation permission. Resolve exact BuiltinTool or bound external identity before invoking existing authorization. Preserve accepted authority and the existing recovery/freshness contract; no new revocation model is introduced here.
- Search/describe expose definitions only from the attempt's selected catalog, not tenant resources or unselected admin capabilities. Unknown and unselected IDs fail consistently without invoking a handler. A selected definition's visibility is not a claim that a particular resource call will be allowed.
- The control tools are not entries callable through wyrd.tool, so recursion is impossible. Envelope objects are closed; arguments must be an object. Validate nested schema and semantic constraints at their existing owners, with safe error paths rather than echoing secrets. Validators resolve local references only and are prepared once at the appropriate catalog/source binding lifetime.
- Preserve existing max argument/result bytes, concurrency, deadlines, cancellation and stop behavior. Check the full outer envelope as well as the selected nested arguments. Discovery consumes one existing tool-call allowance per request; one actual invocation consumes one allowance, not one for the envelope and another for its target. Invalid/unknown requests remain bounded and counted. No new budget/configuration subsystem.
- Keep discovery exchanges in existing conversation/journal history. An invocation writes one existing ToolCallRecord for the exact underlying tool with the provider call_id and recipient model; do not replace it with a generic wyrd.tool identity or duplicate the operation record. This lets publish retain the original idempotency anchor. Admission failures produce no domain side effects; preserve existing refusal/error recording rules where an exact identity is available.
- The facade must implement the existing content-returning path, not a JSON-only shortcut. Keep image media, original-source references, digests, returned-reference charging and custody behavior. Query cancellation and external source destination/credential rules remain under existing owners.
- ToolBridge retains its current code-recipient recording, exact selection boundary and prohibition on nested code.run/fs.write/publish. The new generic model control must not become an escape hatch inside code execution.
- Rebuild the compact projection from the normal accepted binding on continuation/recovery; do not store another catalog or loaded-tool state. Discovery never widens a selection. Preserve existing attempt pinning and recovered-run rebinding rules rather than silently changing them. Reread a definition when compaction has removed it; known IDs still work without a new discovery handshake.

## Context behavior and costs

New catalog entries do not enlarge the initial control schemas or instructions. Search results are bounded pages and describe returns only one definition, so the model controls which detail enters its conversation. Existing result/history bounds and TASK-007 compaction still matter: inspecting every tool or receiving large results can grow active context. Progressive discovery does not make all future turns constant-size.

Costs: first use commonly needs discovery and inspection before invocation; these consume model turns and existing tool-call/iteration/time allowances. Generic nested arguments lose provider-native per-operation strict-schema enforcement; selected-schema validation must catch errors and return actionable feedback. The model must use supplied definitions rather than invent argument shapes. Do not silently increase default allowances or promise equal latency/accuracy. Existing small-budget fixtures may need explicit sufficient test budgets while still asserting budget exhaustion.

Recommendation is **three stable controls without an eager builtin shortlist**. This gives a structural growth guarantee without choosing a supposedly universal set of commonly used verification tools or growing that list over time. TASK-009's public MCP shortlist remains its separately settled journey choice.

Alternatives considered:

- Native OpenAI/Anthropic deferred loading retains native typed calls and may reduce cache/selection overhead, but adds provider/model capability handling and loaded-tool continuation state. It is not a portable prerequisite for Wyrd's existing adapters. Leave it out of this bounded change.
- Loading discovered functions dynamically in Wyrd's tool array preserves direct calls but adds mutable request schemas and recovery/accounting concerns; it also eventually accumulates loaded definitions. Fixed controls reuse the current loop without dynamic registration.
- Mandatory manual only lists abandon the agreed kind: wyrd authoring convenience and do not solve whole-catalog growth.
- Requiring code.run for discovery/invocation excludes direct media/judging flows and changes capability requirements. Keep code execution optional under its current rules.

These are engineering tradeoffs, not claims that generic dispatch is a protocol standard or scientifically optimal. No live A/B study or evaluation platform is required to establish the structural property.

## Proposed addition to TASK-009

Add the following outcome to the transferred task after design agreement and contract approval:

> Wyrd-bound verification Agents retain existing tool_sources/tool_names authoring while exposing a fixed search/describe/invoke interface over their selected built-in and registered MCP capabilities. Adding tools does not attach their definitions to the initial model request. Dispatch retains exact tool identity, authorization, existing allowances, call IDs, recording, media, evidence references and source binding. Public MCP and hosted sessions reuse catalog/discovery/schema mechanics while retaining their separate inventories and invocation contexts.

Extend the existing acceptance list rather than create another evidence ledger:

1. **Catalog-growth proof.** A real hosted Agent selecting kind: wyrd sends only the three fixed control definitions. Extend its selected test catalog with many distinct sentinel definitions; assert the prepared first provider request's tool definitions and fixed instructions remain identical and contain none of those sentinel bodies/names. Real names remain discoverable in bounded pages. This is a functional structural regression test, not a throughput benchmark or invented production tool.
2. **Connected internal review.** Through real queued verification, search/describe/call Run discovery and Artifact inspection using actual predecessor outputs. Assert real pixels/cells/citations reach the provider fixture; retained records name the underlying tools and keep call IDs, effects and TASK-005 returned-reference charging. Verify an explicitly selected publish still works only in its existing step context.
3. **Selected external source.** Through a real controlled registered MCP, discover/describe/invoke a selected tool and deliver typed content. Refuse an unselected tool/source and insufficient exact-tool authority without upstream execution; retain pinned registration identity, credential isolation and existing binding behavior.
4. **Input/control/resource failures.** Refuse recursive controls, unknown IDs, malformed/nested-invalid/oversized arguments and forbidden code bridges. Reuse owner tests for tenant/workspace isolation and add only missing facade assertions. Assert each discovery/invocation spends exactly one request, bounds results and preserves cancellation/stop behavior without duplicate operation records.
5. **Providers and continuation.** Exercise the three tool descriptors and generic result/media path through existing supported adapter fixtures. With a small context budget, describe/open → compact/recover → rediscover/reread retains source identity and performs no completed side effect twice. TASK-007 owns full accounting/compaction behavior; TASK-009 supplies the actual compact tool/request path and recovery seam proof.
6. **Authoring and callers.** Existing kind: wyrd, only, explicit names and explicit publish retain selection meaning. Update first-party mock-provider scripts/prompts that expect direct built-in names. Agent examples teach discovery rather than enumerate the catalog; no CLI/SDK facade convenience methods are added just for parity.

Use existing server/Vala hosted journeys, Skald adapter fixtures, public MCP/CLI proxy journeys and the existing smoke owner as appropriate. New exact test names/selectors are implementation-owned. No new fixture framework, paid rerun matrix, benchmark or aggregate gate is introduced. Task verification uses focused affected checks; integrated review retains required real journeys.

## Authority, integration and handoff

This extension changes model-visible hosted behavior and the selected-tool invocation contract, so it needs the normal task-009 spec amendment and approval, not just a private implementation note. Update the Agent/tool-selection owner in architecture/wyrd-design.md and affected permission/recording explanations to distinguish selected capabilities from exposed controls while preserving exact security semantics. New facade envelopes must not be mistaken for new broad permission identities. Keep the previously agreed removal of blanket HTTP/CLI/MCP/SDK parity.

Corrected integration order, explicitly authorized by the maintainer: implement discovery here against this worktree's catalog without waiting for source UI TASK-008, its live GitHub proof or a merge; then converge the branches before Experiment TASK-006 and reconcile additional operations at integration. Revise TASK-007/008 to consume the new actual model-facing flow while preserving their promised outcomes. This proposal expands TASK-009 under the maintainer's current request; it does not reopen or implement unrelated UI work.

No production changes, source-branch task edits, merges, commits, provider calls, token measurements or runtime tests were performed for this proposal. The maintainer agreed this concrete hosted interface. Implementation mechanics remain implementation-owned; the normal specification amendment and approval precede implementation.

## Agreed shared path

One common discover → inspect → validate → invoke path supplies shared descriptor/schema and search mechanics. Public MCP supplies its authenticated caller-visible operation catalog and existing domain adapters; hosted Agent sessions supply the accepted selected built-in/external catalog and existing exact-tool Dispatch. Context-specific policy and execution remain with those owners. This is shared machinery with boundary-specific projections, not one global catalog or identical outer tools: public MCP retains its agreed direct shortlist/read-write facades, while hosted sessions use the three agreed search/describe/tool controls. No hosted self-HTTP or MCP framing is introduced.
