---
id: TASK-001
kind: implementation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 6
requirements: [REQ-011, REQ-012]
depends_on: []
---

# Register an external MCP at startup or runtime

An operator supplies a Card through server.toml, or a user declares that Mcp Card
through the registry. The registered external server becomes discoverable and
callable without restarting Wyrd, using standard MCP authorization.

## Flow and owners

Read [the spec](../spec.md#select-internal-and-external-tool-catalogs) and
[standard MCP mechanics](../design/remaining-mechanics.md#external-mcp-use-the-standard).
Extend ordinary Card declaration/resolution and server configuration with one
external connection owner. McpSpec currently describes metadata, not an executable
endpoint. Replace its redundant server_name/tool_refs shape with the approved
HTTP/url connection contract and project the change through the SDKs, generated
contracts, CLI/Card authoring, docs and fixtures that consume it.

The existing public MCP server in wyrd-server/src/mcp/mod.rs owns clients calling
Wyrd. wyrd-mcp/src/client.rs decorates rmcp with WyrdClient credentials for that
journey; it must not authorize arbitrary external integrations. Reuse official
rmcp transport/authorization and the existing secure credential/network owners for
outbound connections, keeping integration and Wyrd caller credentials distinct.
Verify the installed SDK capability and adapt its supported standard flow; do not
invent an auth protocol. No custom credential-binding/header schema, remote tool
Cards, stdio spawning, MLflow connector or raw API mapping.

Inputs are the spec's Mcp Card and server.toml registrations, ordinary registry
permissions and operator private-origin policy. Output is a tenant-bound exact
registration and reusable standard connection/discovered catalog, consumed by
TASK-002. Startup and runtime use the same resolver; runtime cannot widen egress.
The owning security exception is in architecture/wyrd-security-posture.md.

## Acceptance scenarios, in implementation order

Add assertion locations, exact focused commands, observed RED/GREEN and limitations
to these entries during implementation; no runtime results are recorded yet.

1. **Runtime registration reaches a real server** (REQ-011). Starting with a
   controlled independent, unprotected Streamable HTTP server and a tenant client,
   declare the checked-in Mcp Card through the public SDK/registry and discover/call
   its tool through the registered connection. The returned schema/result must
   originate at that server without restart or manually copied tool definitions.
   Tier 1 SDK → WyrdTestServer/Postgres → remote fixture → client; currently missing
   endpoint/resolver behavior should fail first. A direct rmcp-only fixture is not
   sufficient proof of registration.
2. **Startup and identity use the same contract** (REQ-011). Bootstrap the same
   Card via server.toml in a deployment-shaped server; discovery yields the same
   exact identity/content as runtime declaration. Repeat identical declaration:
   no duplicate; changed content at that identity conflicts; a new version uses
   ordinary registry rules. Exercise public Rust/Python/TypeScript Card declaration
   and MCP/HTTP registry projections; CLI consumes the same document. Tier 1 and
   configuration integration tests; no separate startup catalog is permitted.
3. **Standard protected-server flow** (REQ-012). Register a controlled protected
   MCP with standard authorization discovery/client identification or registration
   and token acquisition/refresh as applicable. Through the registered connection,
   a permitted call succeeds and rejection/refresh failure remains explicit.
   Assert the fixture receives the resource/audience-correct integration token,
   never a Wyrd caller token; secrets stay outside Card/model/log projections.
   Tier 2 protocol/credential integration plus Tier 1 registered-call proof.
   Unprotected registration from scenario 1 must continue working.
4. **Network and tenant boundaries** (REQ-011–012; security authority). With two
   tenants and startup/runtime registrations, foreign registration/credentials are
   inaccessible. Production non-HTTPS or disallowed destinations, metadata/link-local
   and unsafe resolutions are refused before connection. An explicitly operator-
   allowed private origin works under address screening/pinning; runtime authors
   cannot allow it themselves. Transport redirects remain disabled while standard
   authorization redirects receive destination validation. Cancellation and bounded
   responses release resources. Tier 2 controlled DNS/HTTP tests plus Tier 1 tenant
   calls; denied requests must not reach the remote fixture or reveal secrets.

## Verification owners and runners

Use existing registry/WyrdTestServer journeys, wyrd-mcp protocol fixtures and secure
outbound-client tests; keep pure normalization negative tests credential-free.
Existing relevant lanes: `mise run test:wyrd`, `mise run test:bifrost:journey:mcp`,
`mise run py:test:integration`, `mise run ts:test:integration` and
`mise run test:rust-sdk:journey`, scoped to the new assertion owners during work.
No new test names/selectors are assumed; record them before RED. Run
`mise run fmt`, `mise run lints`, `mise run check:deps`,
`mise run check:tenant-isolation`, `mise run codegen:check`, plus Python
format/lints/typecheck and TypeScript typecheck/N-API check for changed projections.
