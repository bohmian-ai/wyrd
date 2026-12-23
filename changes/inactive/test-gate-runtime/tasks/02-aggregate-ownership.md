---
id: TASK-002
kind: implementation
status: superseded
spec: SPEC-test-gate-runtime
spec_revision: 2
requirements: [REQ-03, REQ-12]
depends_on: []
---

# Give repeated SDK and MCP cases one aggregate owner

Use [SDK ownership](../../../initiatives/test-gate-runtime/research/sdks.md#eliminate-repeated-work-first) and the [Rust audit](../../../initiatives/test-gate-runtime/research/rust.md). The same default cases enter through the family runner and `test:rust-sdk:journey`. The gateway MCP case also enters through a whole ignored binary. Adjust `mise.toml`, `scripts/run-family-tests.sh` and the consuming family and journey selections in `.github/scripts/select-ci.py` together. Preserve standalone commands, existing profiles, service environments and failure status.

## Acceptance

1. **SDK developer selects the aggregate or a single owner (REQ-03, REQ-12).** Derive the intersection from actual `wyrd-ai` discovery by target and ignored policy. In the full aggregate give the SDK journey the four library, one authoring and three live cases. Verify one execution of each, including quiet telemetry, expired source maps and PDF inspection. Keep identity and installed CLI exclusions assigned to their actual nested consumers. Exercise an SDK-only PR, an overlapping family selection and standalone shared and SDK runs. No empty family may expand to every package or hide a dropped SDK case.
2. **Gateway developer runs the ignored MCP binary (REQ-03, REQ-12).** Match `crates/wyrd/wyrd-mcp/tests/bifrost/mcp/gateway.rs` against the gateway and Bifrost filters. Observe the gateway owner execute it once in the aggregate and the remaining Bifrost cases still run. Exercise scoped and independent verification without the other lane. A global exclusion that loses the case there fails.

Use `mise run test:shared`, `mise run test:rust-sdk:journey`, `mise run test:gateway:gate`, `mise run test:bifrost:gate`, `mise run verify:bifrost` and `mise run check:ci-selection`. Update [lane ownership](../../../../TESTING.md#family-lanes-vs-gated-journeys) alongside the aggregate.
