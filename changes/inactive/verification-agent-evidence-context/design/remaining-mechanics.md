# Remaining design mechanics

Status: standard external MCP direction approved by the maintainer. This current
record replaces the earlier custom credential-binding/header design and OAuth
deferral; those mechanisms are withdrawn.

## External MCP: use the standard

Wyrd is an MCP client of independently deployed external MCP servers. Use the
official SDK for Streamable HTTP, protocol/capability discovery, tool discovery,
tool invocation, typed results and standard HTTP authorization. Follow standard
authorization discovery, client identification/registration, token acquisition
and refresh as applicable. Unauthenticated servers are supported. Do not create
a Wyrd-specific authentication protocol or custom credential-binding/header
schema as a substitute. The previous interactive OAuth deferral is withdrawn.

Mcp Cards identify the external connection with ordinary name/version metadata,
transport=http and url. Runtime registry declaration needs no restart. Operator
server.toml registrations reference the same Card documents plus tenant. Both
feed one resolver. Same exact identity/content is a no-op; changed content
conflicts. Agent tool_sources can select the source by name and optional version,
resolving omitted versions once per invocation. No per-tool Cards, manual remote
schema copies, MLflow connector or raw-API mapping is required.

Credentials remain in existing secure owners, tenant-scoped and outside Cards,
model input and diagnostics. Follow standard audience/resource/token rules;
never forward a Wyrd caller token. Existing egress/resource controls remain:
production HTTPS, screened/pinned addresses, bounded/cancellable requests, no
automatic MCP-transport redirects initially and explicit operator allowlisting
for private origins. Standard authorization redirects remain supported under
destination validation.
Runtime authors cannot widen policy; metadata/link-local stay denied.

[MCP authorization standard](https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization)
defines the HTTP authorization flow. Wyrd's Card identity, tenant assignment,
secret storage and deployment egress policy are host responsibilities, not a new
MCP protocol. Installed SDK capability must be verified during implementation;
this research is not evidence that Wyrd already implements the flow.

## 1. Approved simple Run lifecycle

The maintainer approved one unique Run per trial, one active recording handle and
sequential resume after the previous writer stops. Run status is
running/finished/failed/killed with start/end times. Clean managed exit drains
logging and ends finished; an exception attempts drain and ends failed while
preserving its error; explicit cancellation ends killed. Abrupt client loss may
leave running. Resume only continues unfinished Runs; terminal Runs remain closed.
No scheduled state, heartbeat, writer lease or takeover system is required.

PostgreSQL tracking state coordinates writes; recorded reads and history belong
to the Bifrost tables in [experiment-storage.md](experiment-storage.md). End drains logging before reporting successful completion, while query
visibility remains eventual. Parameter immutability, ordinary retries and post-end
rejection still apply. The earlier concurrent-writer premise and proposed compact
PostgreSQL admission/fingerprint/replay ledger are withdrawn. No separate admission
subsystem decision remains. Existing internal sequence columns can describe
ordering/completeness without a public through_sequence coordination protocol.

## Internal versus external Agent dispatch: concrete proposal

The maintainer requests a clear combined model with minimal overhead for Wyrd-owned tools. The source-selection interface and invocation-time name/version resolution are now approved; the following dispatch details remain the documented implementation proposal.

### Three caller journeys

1. External Agent (for example a coding assistant or an SDK Agent outside wyrd-server) using Wyrd's MCP: model tool call -> remote MCP client -> HTTPS /mcp -> verified Caller -> shared Wyrd operation -> typed result -> MCP response. Network/protocol/authentication overhead is appropriate across this process boundary. The external Agent does not gain in-process AppState access.
2. Wyrd-hosted review Agent using Wyrd-owned tools: model tool call -> already bound local tool -> accepted Caller and invocation context -> same shared Wyrd operation -> typed result back into its model conversation. No HTTP request to its own public /mcp, MCP framing, service login, self-discovery request or synthetic transport RequestContext is required.
3. Wyrd-hosted Agent using a registered external Mcp: model tool call -> bound remote tool -> operator/runtime registered connection -> shared rmcp HTTP client/transport -> remote server -> typed result back into the same conversation. The external server authenticates with the configured integration credential, not the Agent's Wyrd bearer.

One Agent can use both local and remote tools in one loop. Resolve selected source references and optional tool filters to bound executable handles before its model loop; check current call permissions and resource limits when invoking. Tool-source selection may choose Wyrd's built-in catalog plus exact registered external Mcp references; tool_names remains the precise per-name selection. This separates authoring convenience from backend dispatch without duplicating tool implementations or forcing every tool through MCP.

The internal/local source is explicitly server-owned, not inferred from a Card's URL, hostname, server_name, or a claimed alias such as wyrd. A runtime Card pointing at a Wyrd HTTP URL is still a remote source unless resolved through the explicit trusted internal source contract; no URL heuristic upgrades its authority or removes transport checks. A client on another machine always uses the remote surface for server capabilities.

### Smallest owner changes

- Keep executable behavior in existing domain owners. A canonical tool definition identifies its name, description and typed input/output; MCP and hosted adapters share it where they expose the same operation. Avoid creating a new mega-service containing every domain implementation.
- Extend existing resolver/catalog composition to bind either a local owner call or an external MCP adapter. A resolved local tool holds the existing accepted Caller/AppState references; a remote tool holds a tenant/integration-bound connection handle. Do not rebuild a catalog or scan registry Cards per tool call.
- Share resource permission checks at the domain owner and preserve required audit. Hosted selection/tool-invoke permissions and call allowances remain additional policy, not a substitute for resource authorization. Cache static definitions/handles, not authorization decisions forever; current source revocation/unavailability must remain enforceable.
- Normalize local results and MCP text/structured/image content into the same bounded typed tool-result representation already required by Artifact inspection. Keep intentional provider/request serialization; avoid JSON-RPC/HTTP encoding for local calls or converting media repeatedly through JSON strings.

### Invocation-scoped tools

fs.read/search/extract need this invocation's workspace; code.run needs its sandbox and remaining allowances; publish needs the exact producer attempt, execution state and provider call identity. Bind those when HostedTools opens the tool session, as it already does. A name or caller-supplied execution_id alone cannot select another invocation's workspace. These are local runtime tools rather than global stateless MCP operations today.

An external Agent can invoke a Wyrd pipeline through public MCP/HTTP; the hosted pipeline Agent then receives its own workspace tools from the server. Exposing a remote per-invocation fs/code/publish interface would require a distinct explicitly authorized execution-scoped API and is not implied by this design. The external Agent's own local filesystem tools refer to its machine, not the hosted workspace.

### Performance requirements and observable proof

- Local dispatch adds only selection lookup/bound-handle invocation, necessary argument validation, accepted-context binding, authorization/audit and bounded result projection; it performs no transport self-call. Domain work can still involve required Bifrost/storage IO, so this is not a zero-latency claim.
- Resolve definitions once per invocation and reuse immutable versioned definitions. Reuse existing shared server clients, pools, runtime and prepared schemas. Do not create a reqwest client, Tokio runtime, MCP connection or credential exchange per internal call.
- External bindings reuse compatible HTTP connection pools and protocol clients with correct tenant/credential separation. Discovery caches follow MCP cacheScope/ttl and config/Card revisions; do not assume a globally cached private catalog. In particular current public Wyrd tools/list is caller-dependent, private and ttl=0. Connection pooling is distinct from removed protocol-level sessions in MCP 2026-07-28.
- Lookup/cache locks are short-lived and released before IO; use existing async/blocking boundaries for readers and bounded result/resource controls. Do not add a queue or background dispatch hop merely to invoke a local tool.
- Verify that local cards.get/query and remote MCP equivalents have matching domain results and resource refusals; hosted-only tool selection/allowances are also enforced. Trace or capture outgoing transport to establish that an internal tool never calls Wyrd's public /mcp. Verify workspace tools use their bound invocation and foreign paths fail.
- Use existing verification profiling/benchmark owners to measure tool lookup/validation/authorization/operation/result costs with deterministic provider fixtures, so provider generation latency does not hide dispatch overhead. Report measured CPU/allocations/latency and backend waits; no invented zero-overhead or numeric performance claim. A full required lane is needed during implementation acceptance, not a benchmark run during this design discussion.

### Source evidence read this turn

Current HostedTools::open constructs the invocation context and registers bound Builtin handles. Invocation::dispatch performs tool-invoke authorization and calls list_cards_for, GetCardArgs::read, Bifrost service methods and BoundedQuery directly. Public MCP cards.get calls the same GetCardArgs::read and cards.list the same list_cards_for. The public MCP adapter derives Caller from verified request extensions. This is partial existing reuse to extend, not a claim that all current MCP tools can already be selected by hosted Agents.

Sources: crates/wyrd/wyrd-server/src/verification/hosted/tools.rs; crates/wyrd/wyrd-server/src/mcp/cards.rs; crates/wyrd/wyrd-server/src/mcp/bifrost.rs; crates/wyrd/wyrd-server/src/mcp/mod.rs. Current Wyrd MCP serving code explicitly supports protocol 2026-07-28; outgoing third-party MCP registration/compatibility is still the proposed new feature. No implementation or performance measurements were made here.

## Proposed Agent source-selection interface

Use a shared typed ToolSource tagged contract projected through Python/Rust/TypeScript, and Agent.tool_sources as an additional authoring field. Python sketch (not implemented):

```python
from wyrd.cards import CardRef
from wyrd.verify import Agent, ToolSource

reviewer = Agent(
    "experiment-reviewer",
    prompt=review_prompt,
    tool_sources=[
        ToolSource.wyrd(),
        ToolSource.mcp(
            CardRef(kind="Mcp", name="mlflow", version="1.0.0")
        ),
    ],
)
```

ToolSource.wyrd() chooses the trusted local Wyrd catalog for hosted execution, not a guessed URL. ToolSource.mcp(exact_ref) selects a registered external Mcp Card and discovers its tools. Both return typed source values; tool_sources is a source list, not a list of individual tool names. Source tools available to this caller/execution are resolved at invocation start; newly added upstream tools become discoverable on later invocations without rewriting every Agent. Authorization remains checked when called. Context-required tools unavailable for this invocation are not silently bound to another execution. Explicit tool_names remains the existing per-tool selection surface; if combined with sources, selected tools form a deduplicated union, with true qualified-name conflicts rejected. No extra permission is granted by selecting a source.

Optional narrowing proposal: ToolSource.wyrd(only=["experiments.search_runs", "artifacts.open"]) or ToolSource.mcp(ref, only=["search_runs", "get_run"]). Wyrd filters use canonical names and MCP filters use the upstream tool names from that selected server; the remote adapter qualifies them by the source. Avoid prefix/glob/filter languages initially. The maintainer approved the typed ToolSource/tool_sources direction and the YAML/name-only refinement below. The exact-name narrowing convenience remains as described; no glob language is introduced.

## Maintainer revision: name-only MCP selection and YAML

User requirement: an external MCP can be selected by name alone; version is optional. Do not require constructing an exact CardRef in ordinary Agent authoring. Proposed Python is ToolSource.mcp("mlflow") or ToolSource.mcp("mlflow", version="1.0.0"); exact-reference input can remain supported as the precise form. There is no new tools field: existing tool_names selects individual tools and tool_sources selects catalogs. Both are optional and combine as a deduplicated selection; most authors need only tool_sources.

Proposed Agent spec authoring YAML:

```yaml
spec:
  prompt: ./review-prompt.yaml
  tool_sources:
    - kind: wyrd
    - kind: mcp
      name: mlflow
      # version: "1.0.0"  # Optional explicit pin.
```

Approved and locked resolution timing: resolve name-only to the tenant's latest Active Mcp version once at invocation start, capture the exact selected identity, and keep that selection fixed for the invocation. Explicit versions never retarget. Remote tool definitions are discovered/bound for that invocation; existing permissions apply. The maintainer explicitly approved this timing with the source-selection interface.

Standards reconciliation is complete in architecture/wyrd-design.md: the approved
ToolSource MCP selector is a narrow invocation-time name/optional-version exception,
not an incomplete CardRef. The invocation retains exact selected identity; other
CardRef and declaration reference contracts remain exact. No authoring-time
resolution alternative is pending.

## Locked source-selection agreement

The maintainer approved tool_sources alongside optional existing tool_names, no new tools field, typed ToolSource.wyrd()/ToolSource.mcp(name, version?) Python authoring and the equivalent tagged YAML. An MCP source requires name and optionally version; omission resolves latest Active once at invocation start and retains the exact selected identity for all subsequent calls/recovery. Both selection fields combine with deduplication. Wyrd source selection uses the trusted internal binding for hosted execution; external MCP sources use Streamable HTTP. Ordinary authoring need not enumerate the MCP catalog. The interface and single-writer lifecycle are settled; no admission-ledger proposal remains.


## Bounded content and proof

Use MCP schemas/cursors unchanged and the shared text/structured/image result
path. Native Artifact inventory/table reads default to 50/max 200 under existing
byte/memory/media ceilings. Unsupported readers/routes and oversized structured
results fail explicitly; never silently cut JSON. Registered external servers
must actually supply content access; metadata URLs alone are not inspection.
Prove startup/runtime registration, standard protected and unprotected servers,
tenant isolation and external discovery -> file selection -> actual pixels/cells
with external identities/digests. Keep the paid Luna smoke native and small.

## Shared context accounting

Approved: one Skald accounting owner and ContextUsage {input_tokens,
reserved_output_tokens, accounting_method: exact|conservative}. All Agent loops
use its budget, headroom, trigger and recount behavior. Adapters supply only the
model-specific input-token calculation for the outgoing representation. Current
accounting is invocation state; events use existing journal/observability owners.
There is no provider-specific store or new accounting table. Actual reported
provider usage remains separate from estimates for execution allowance charging.
Verify shared decisions with identical adapter results and verify calculation
fixtures per model/representation. This is settled design, not an open product
decision.
