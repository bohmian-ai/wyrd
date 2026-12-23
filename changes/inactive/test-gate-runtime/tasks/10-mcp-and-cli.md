---
id: TASK-010
kind: implementation
status: superseded
spec: SPEC-test-gate-runtime
spec_revision: 2
requirements: [REQ-04, REQ-06]
depends_on: []
---

# Reuse bound fixtures for MCP and compiled CLI callers

Use the [five MCP and CLI groups](../../../initiatives/test-gate-runtime/research/gateway-journeys.md) under `crates/wyrd/wyrd-mcp/tests/bifrost/mcp/` and `crates/wyrd/wyrd-cli/tests/`. Keep one owner per group. Preserve real transports, process boundaries and separate credentials. Leave the conditional gateway pair, cooldown and first-request probes isolated.

## Acceptance

1. **Agent queries a bound table and observes its context (REQ-06).** In `query.rs` publish the two rows once. Exercise invalid SQL, explain and analyze, delegated reads and scoped predicates. Reusing a plan cannot authorize the wrong subject. In the second group assert canonical trace, log, metric and nested payload results from one seed. In `connectivity.rs` retain the authenticated streamable session and caller trace attribution. Require distinct actor and request evidence so another call cannot satisfy the probe.
2. **CLI user revokes a principal or queries evidence (REQ-04, REQ-06).** In `principal_journey.rs` and `query_server_journey.rs`, drive the compiled CLI separately for each action. First deny a viewer and prove the target token still works. Then revoke as admin, verify failed key exchange and bounded token invalidation. For queries compare both 403 and 400 refusals with typed client errors and unchanged retained read-decision counts before validating ordered JSONL, terminal metadata and native Variant serialization. A stale credential succeeding or refusal producing normal output fails. Cancel clients, reap children and close the server even on failure. Demonstrate each group still detects a broken outcome through its own transport or subprocess. Compare the twelve declarations and starts with five proposed survivors, separately from duplicate lane execution.

Use `mise run test:bifrost:journey:mcp` for the ignored MCP target and `mise run test:wyrd` for the ordinary compiled CLI journeys. Recheck CLI and MCP target filters, `mise run fmt:check` and `mise run lints`.
