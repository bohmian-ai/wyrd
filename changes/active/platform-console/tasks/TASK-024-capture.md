---
id: TASK-024
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [ADM-4, DATA-1, PERF-2, AC-5]
depends_on: [TASK-023]
---

# Preserve Gateway calls when capture is saturated

Use 023’s controlled calls and the existing `GatewayInvocation`, ledger, capture and recorder. Remove the blocking reservation at its owner. Leave budget behavior unchanged.

**[Focused proof](README.md#focused-checks)** — Focus `wyrd-server-gateway/pg_invocation_tests` reserved and ordinary saturation cases plus the affected Board control. Compare provider dispatch, settled spend, actual Bifrost records and loss per workspace.

## Acceptance

1. **ADM-4** — Switch between metadata and directional payload capture. Verify prospective changes, explicit return to Metadata, redaction and field authorization both in storage and reads. Platform authority sees no customer content.

2. **ADM-4, PERF-2** — Hold reserved slots across normal and bound calls. Separately fill ordinary staging for successful and refused calls. Verify attributable drops, unchanged other tenant, dispatch and settlement, and resumed recording after drain. Capture adds no wait.
