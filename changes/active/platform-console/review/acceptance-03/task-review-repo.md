# TASK-001 revision 4 · acceptance · repo-rev

**ACCEPTANCE_FIX_REQUIRED** for SDK transport, deployment and route inventory. These are proof gaps, with no production verdict.

Reviewed Wyrd at HEAD `72a548213`, starting tree `6e50646c57e3845404eabefc0ffb3446842bf19c`, candidate `6813f8c2cf2bdf221ee62760b18999a274fa1721`. SHA-256 of the eight-file binary tree diff is `407cf76fd1f9fc29a77b2fe8be54d5d0504e8d688ddd53cee170abda6826e798`. Changes are confined to tests and test support. Diff whitespace and Bash syntax checks passed. The coordinator owns focused Rust, Python and TypeScript executions. No image, gateway or TLS run is claimed here. Paths below for pg_* modules are under `crates/wyrd/wyrd-server/tests/integration/`.

### REPO-1 · EVIDENCE_GAP · RT-2, RT-3, AC-1 · journey 1

`crates/shared/wyrd-client/src/config.rs:318–430` checks precedence and authority normalization. Python `tests/unit/client/test_client.py:35–61` and TypeScript `wyrd/tests/unit/wyrd-client.test.ts:23–40` now clear the environment override and check exposed addresses. The Rust image journey at `crates/shared/wyrd-client/tests/integration/startup_image_journey.rs:161–186,256–274` exercises HTTP with derived loopback gRPC. Existing integration fixtures supply gRPC separately (Python `tests/integration/conftest.py:3`, TypeScript `wyrd/tests/support/server.ts:249`).

A client could expose the correct URL and still dial 50051 on HTTPS, ignore the override when opening a channel or retry another port. Extend the real SDK journeys for all three languages on local HTTP and HTTPS. Remove saved and fixture overrides for derivation, then use a distinct override. Observe which listener receives the append, compare queried rows with independent inputs, and detect alternate attempts when the selected listener fails. Record focused selectors and controls.

### REPO-2 · EVIDENCE_GAP · RT-2 · journeys 1–2

`pg_openapi_contract.rs:234–300` checks the served document and rejects old keys for a selected list. The security walk at 1007–1063 accepts a browser operation on any non-OTLP /v1 path. The anonymous walk at 2669–2723 cannot distinguish authenticated routing from a protected fallback. `pg_principal_roles.rs:2039–2073` supplies useful matched human and service controls for principals. `scripts/server/test-startup-prod.sh:103–126` checks Cards document keys, an unrelated retired authz operation and MCP discovery.

The separate analytics router (`src/http/router.rs:87–105`) could remain unscoped. Existing `pg_analytics.rs:189,229` still expects /v1/analytics/assets. An undocumented old Cards handler could also serve authenticated requests while the new document and principals probes pass. Check the complete product inventory against the preserved external namespaces and expected route groups. Exercise the same real operation with allowed, denied, mismatched and retired requests, including an authenticated old Cards probe and a valid scoped control. Inventory affected caller expectations and select real retained MCP calls and discovery. Existing MCP coverage is reusable, but its verification fixture at `crates/wyrd/wyrd-mcp/tests/bifrost/mcp/verification.rs:1967` still posts to an unscoped upload path. Demonstrate that a leftover mount or caller fails.

### REPO-3 · EVIDENCE_GAP · RT-1, RT-3, AC-1 · journey 3

`pg_router_smoke.rs:2642–2671` sends spoofed host and forwarding headers to real local OAuth metadata. A constant localhost response passes even if configured public origins, redirect destinations and trusted client addresses are ignored. `pg_grpc_smoke.rs:284–307` and `pg_grpc_ingest_smoke.rs:500–526` use dedicated local listeners. Peer TLS at 258–305 cannot exercise gateway upstream authentication. The startup script uses separate loopback ports. These checks can pass without a working public HTTP/2 listener.

Add executable public-listener cases for configured and default origin, exact Origin refusal, callback and redirect targets, trusted versus untrusted forwarding, certificate rotation and restart, gateway gRPC over authenticated encrypted upstream and the sole trusted loopback exception. Exercise rejected upstream configurations, stream interruption, disconnect propagation and graceful shutdown. Retain peer mTLS controls. Follow the network and TLS boundaries in `architecture/operations/deployment-and-release.md`. For an unavailable new entry point pin the actual test, selector and control now.

`pg_router_smoke.rs:2513–2541` checks a missing asset and an unknown API path. Any non-HTML 4xx passes for the latter. A callback, download or stream could still be swallowed by page routing. Exercise successful and failed real requests with HTML negotiation, checking status, body or stream and cache policy. Built asset success and anonymous page boot remain with 003 and final image replacement with 011.
