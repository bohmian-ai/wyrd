---
id: TASK-005C
kind: implementation
status: superseded
spec: SPEC-platform-console
spec_revision: 6
requirements: [WF-1, WF-2, ADM-1, STORE-1, AC-4, AC-5, DATA-1, READ-1, READ-2, READ-3, PERF-2, AC-P]
depends_on: [TASK-005B]
---

# Manage a workspace destination and test its actual target

Use 005A’s scopes and destination storage with 005B’s working binding.
Extend `crates/wyrd/wyrd-server-platform/src/operators/{routes,service}.rs`
(`OperatorConnectionControl`) and `wyrd-server-auth/src/operators.rs`.
Connections own credentials. Destinations select routing and defaults under
the [delivery contract](../../../../../architecture/wyrd-design.md#delivery).
Supply the public operations to 005D and 007. Browser setup belongs to 007.

**Open decision before 005C.** [ADM-1](../../spec.md#administration) covers saved
invocation and connection attachment. Clarify which grants authorize a test
to an unsaved target under WF-2 before implementing this slice. Keep the
saved destination’s authority limited to its configured target.

## Acceptance

1. **Configure and attach (WF-1, ADM-1, STORE-1, AC-5).** Through real
   HTTP, create, list, inspect, edit and disable a workspace destination.
   Require workspace write for creation. Exercise read, write and invoke
   separately from connection read, write and use at workspace and individual
   scopes. Attaching requires destination write and connection use. Refuse
   cross-tenant access, incompatible targets and removal while referenced.
   Use the scheduled binding to show the effective default and message override
   in the existing template language. Confirm the saved edit through a new
   read. Preserve permission audit, redaction and the existing HTTP action.
2. **Test a draft or saved destination (WF-2, ADM-1, DATA-1, AC-4/5).**
   Use the confirmed draft or saved target and preserve the [PagerDuty warning](../../design/new_style/notifications/review.md#test-notification-requested)
   for 007’s browser flow. Invoke the real route against
   local provider fixtures. Saved invocation needs no separate connection
   grant and reveals no credential. A grant limited to one saved destination
   cannot authorize a different draft target. Check actual marked synthetic content
   without verification data, Slack confirmation and PagerDuty acceptance
   without claiming a page. Reject unauthorized, disabled, incompatible,
   disallowed-origin and over-limit sends before provider contact. A timeout
   remains unknown with no automatic resend. Compare receipts and separate
   Bifrost test outcomes. No draft save, binding creation or execution.

Extend `server_platform/pg_operator_connection_routes` from
`admin_manages_redacted_encrypted_connections` and
`registration_binds_exact_connection_authority`. Check served schemas in
`server_transport/pg_openapi_contract` and regenerate affected contracts.
Use [read proof](../../acceptance.md#proof-applied-to-each-task-entry) for the
bounded configuration page (READ-1–3, PERF-2, AC-P). Return only authorized
configuration, with zero Bifrost statements. 005D owns the latest-outcome batch.
