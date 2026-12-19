# Mcp Card · C selected

[Interactive study](index.html) · [Rebuild references](../references.md)

**Selected · C, Connection summary.** When an engineer follows the Agent’s reference to
`Mcp/order-tools@1.0.0`, the first questions are where it points and which
scopes it requires. Keep the endpoint and transport together. Place required
scopes alongside the declared details. Stack those sections on a phone.

## Review journey

- Compare the exact Agent tool source with the
  [registered connection](c-light.png) and YAML. The Agent
  selects `get_order` and `get_return_window`. The remote server owns the
  available tools and their schemas.
- Choose Minimal. Only the endpoint and transport are required by the spec.
  An empty scopes list says nothing about anonymous access.
- Choose 24 scopes and filter for refund. Search covers the
  loaded scope strings in declaration order. The example shows the filter
  when the list exceeds eight entries. This is a design example.
- Check dark mode, laptop and [phone](narrow.png).

## Product precedents

[GitHub MCP Registry](https://github.com/mcp/github/github-mcp-server)
presents server identity and setup information.
[Docker MCP Catalog](https://docs.docker.com/ai/mcp-catalog-and-toolkit/catalog/)
groups server descriptions, tools and configuration for discovery.
[MCP Inspector](https://modelcontextprotocol.io/docs/tools/inspector)
connects to a server for interactive inspection. The Wyrd Card view reads
a registration. It does not connect, fetch tools, check health, test
credentials or invoke a tool.

## Handoff

Follow the [Mcp architecture](../../../../../../architecture/wyrd-design.md#mcp)
and [McpSpec](../../../../../../crates/wyrd-spec/src/card/mcp.rs#L84).
Active describes the Card lifecycle. Required scopes describe the registration.
Neither establishes access. Display the optional description and non-secret
details as supplied. Environment, owner, region and support channel are
example detail keys. Use existing Card reads and local filtering.

The [HTML](index.html), [CSS](mcp.css) and [JavaScript](mcp.js) share the
approved Card frame. The order-tools identity matches the Registry study.
The endpoint, descriptions, scopes, details and two additional registrations
are fictional. These offline controls are for design review only.
