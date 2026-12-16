# MCP discovery research

Research date: 2026-11-25. Source inspection and primary documentation only;
no runtime catalog capture, token measurement, agent evaluation, or production
change was performed.

## What the sources establish

**MCP separates server discovery from model context management.** The current
[client best practices](https://modelcontextprotocol.io/docs/2026-07-28/develop/clients/client-best-practices)
recommend fetching the catalog normally but injecting definitions only when
needed. A host can search brief capability descriptions, inspect selected
schemas, then invoke the operation. Therefore, 65 advertised tools do not imply
that every client places 65 definitions in model context. Wyrd cannot assume
external hosts implement this optimization.

**The catalog must not depend on conversation state.** The
[2026-07-28 tools specification](https://modelcontextprotocol.io/specification/2026-07-28/server/tools)
allows authorization-dependent catalogs, requires that the set not vary per
connection or as a side effect of other requests, and recommends deterministic
ordering. Consequently, a Wyrd `load_toolset` call that changes subsequent
`tools/list` results is unsuitable. Pagination transports a catalog in pages;
it does not determine which definitions a host injects into a model.

**Design around tasks rather than endpoint coverage.** Anthropic's
[tool-design guidance](https://www.anthropic.com/research/writing-tools-for-agents)
recommends distinct tools for useful workflows, selective consolidation,
relevant responses, bounded results, and evaluation against real tasks.
Combining CRUD tools into one enormous schema can reduce the count while
retaining the same context burden. Neither that guidance nor MCP establishes
a universal maximum tool count.

**Deferred loading has measured benefits in particular systems.** Anthropic
[reports](https://www.anthropic.com/research/advanced-tool-use) an 85% token
reduction in its illustrated tool-search setup and improved accuracy in its
internal MCP evaluations. Its `defer_loading` mechanism is a provider/host
facility, not a portable MCP server schema flag. These results justify testing
the approach; they do not predict a Wyrd percentage.

**Capability selection is a deployed alternative.** GitHub's
[official MCP server](https://github.com/github/github-mcp-server#tool-configuration)
supports explicit toolsets and individual-tool allowlists. This can reduce
irrelevant capabilities, but users must choose the needed set. It is not
automatic progressive discovery. Any Wyrd selection mechanism must fit Wyrd's
stateless protocol and current always-discoverable-read rules.

**A fixed server facade works without special host support.** Cloudflare
[exposes search and execution tools](https://blog.cloudflare.com/code-mode-mcp/)
over its API and reports roughly 1,000 upfront tokens for access to more than
2,500 endpoints. It executes submitted code in Workers isolates. This is a
real server-side approach, not a requirement to add code execution to Wyrd.
A plain JSON operation dispatcher is a smaller candidate for this problem;
its usability and approval behavior remain untested here.

## Verified repository facts

- The server owner is
  [`WyrdMcpHandler`](../../../../crates/wyrd/wyrd-server/src/mcp/mod.rs),
  not the client-only `wyrd-mcp` crate. `catalog()` assembles all read
  descriptors; `list_tools()` appends write descriptors permitted by the
  request's authenticated caller. It returns all items, with private cache
  scope and zero TTL. Changing cache policy is not needed to reduce schemas.
- The source catalog fixture in
  [`discovery.rs`](../../../../crates/wyrd/wyrd-mcp/tests/bifrost/mcp/discovery.rs)
  lists 65 tools for an extensively privileged caller: 30 read descriptors
  followed by 35 scoped write descriptors. This is source evidence, not a
  fresh execution of that journey.
- Namespace totals are gateway 18, principals 16, verification 15, and
  the remaining namespaces 16. Policy operations total **eight**, not nine:
  three gets, three puts, and two deletes. Capture has no delete tool.
- [`verification.rs`](../../../../crates/wyrd/wyrd-server/src/mcp/verification.rs)
  distinguishes compact execution status, detailed inspection, paged invocation
  history, paged publications, publication contents, download planning, and
  paged finding feedback. Folding all of these into every details response
  could increase result context or lose pagination. Consolidation needs an
  actual workflow and bounded projection, not just a shared execution ID.
- Existing request context and domain services own tenancy, authorization,
  audit, and durable behavior. A new discovery facade should reuse those
  paths rather than reimplement them or turn arbitrary HTTP into a tool.
- The existing real-client journey lane is
  `mise run test:bifrost:journey:mcp`. No tests were run for this research.

## Alternatives and recommendation

| Approach | Benefit | Cost or limitation |
|---|---|---|
| Compact direct task tools | Clear typed arguments and operation-specific hints; works with ordinary clients | Requires choosing useful task boundaries; future operations can grow the catalog again |
| Host-side progressive loading | Keeps the current server contract while reducing loaded definitions | Wyrd cannot require every external host to implement it |
| Explicit toolsets | Established, simple capability selection | Requires configuration and can hide needed capabilities; authority changes may be required |
| Server search, inspect, and dispatch | Fixed small advertised surface with broad on-demand access in ordinary clients | Extra discovery calls; operation schemas and side effects move out of native tool definitions |
| Server code execution | Supports composition and filtering before returning results | Adds a runtime and execution boundary not justified by discovery reduction alone |

**Recommendation, not an agreed decision:** keep a small direct surface for
frequent verification/investigation tasks and explore a server-side search,
inspect, and JSON dispatch path for the remaining operations. Do not remove
administration merely because it is less frequent. Do not add an execution
runtime solely to reduce tool count. Host-side deferred loading remains useful
for Wyrd-controlled consumers, but cannot be the whole external-client solution.

Proposed flow: an agent discovers the small stable facade; searches concise
capability records; inspects one exact input/output schema, required scopes,
and side effects; submits the operation identifier and arguments; the existing
server adapter validates against that operation's contract and invokes its
owning service. The response carries the existing structured result or stable
error. Searches do not alter the advertised catalog or grant permission.

Read dispatch and scoped mutation dispatch must be separate so a read-only
caller never sees a mutation-capable tool. Dispatch must recheck each selected
operation's own write scope and resource authorization. A search result is
never authorization. Precise handling of heterogeneous write scopes remains
to be designed.

This loses native per-operation schema enforcement and fine-grained tool
annotations at the MCP facade; inspect responses and server validation only
partially compensate. Approval UX must be checked in target clients before
choosing this approach. A smaller typed direct catalog wins if that tradeoff
prevents safe or reliable task completion.

## Verification scope after maintainer feedback

Use existing real MCP client/server journeys to verify discovery, invocation,
administration and permission refusals. The maintainer rejected a live A/B
comparison as overkill; no separate model evaluation or quantitative improvement
threshold is required. Research supports the direction, but Wyrd-specific token,
accuracy and latency improvements have not been measured.

## Authority decisions still open

- [`agent-surfaces.md`](../../../../agent_docs/agent-surfaces.md) requires stable
  names, typed spec contracts, always-available read tools and scoped writes.
  Replacing named reads with discoverable operation records needs an explicit
  authority decision about what remains directly advertised.
- [`wyrd-design.md`](../../../../architecture/wyrd-design.md), around the
  verification MCP projection, explicitly names execution and evidence tools.
  Feedback also promises reads/writes across MCP. The approved
  verification-workflow-ui packet must be checked during the eventual impact
  mapping; this research does not revise it.

## Maintainer decision after research

Administration remains available through MCP, discovered only when needed.
Moving administration entirely to HTTP/CLI is excluded. The discovery and
invocation mechanism remains open; this decision does not approve generic
dispatch, code execution, or changes to existing authorization.
