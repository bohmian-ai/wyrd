---
id: TASK-016
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [WF-1, WF-2, ADM-1, STORE-1, AC-4, AC-5]
depends_on: [TASK-012]
---

# Configure and test a destination

Expose 012’s scoped operations and destination records through the existing workspace administration surface. Extend `OperatorConnectionControl` and the existing connection and provider paths. Keep credentials with the connection owner. Supply one management path and provider fixture to 017.

**[Focused proof](README.md#focused-checks)** — Focus `server_platform/pg_operator_connection_routes` and Board. Reuse encrypted connection and attachment cases. Compare actual provider requests, separate Bifrost test records and configuration readback.

## Acceptance

1. **ADM-1, WF-1** — Create, page, inspect, edit and disable destinations with independent connection and destination scopes. Require write and use on attachment. Reject cross-workspace references and in-use removal. Return only authorized, redacted configuration.

2. **WF-2, ADM-1** — From browser and HTTP, invoke the unchanged saved target with invoke alone. Test new and edited drafts with workspace write and invoke plus use of the selected connection. Verify the actual target. Remove each grant and exercise the wrong scopes in AC-4. Denials, disabled targets, incompatible providers, disallowed origins and rate excess make zero provider calls.

3. **WF-2** — Confirm the target and real-page warning. Check synthetic content, Slack confirmation, PagerDuty acceptance and unknown timeout without resend. No implicit save, credential disclosure, binding or execution.
