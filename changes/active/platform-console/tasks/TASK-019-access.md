---
id: TASK-019
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [ADM-1, ADM-2, RT-6, AC-5]
depends_on: [TASK-012]
---

# Assign scoped access and manage members

Use 012’s permission vocabulary with 002’s catalog and compiler. Apply the same compiler to `create_service_principal` and assignment. Supply access counts and invitations to 025.

**[Focused proof](README.md#focused-checks)** — Library checks for grant contribution. Focus `server_platform/pg_principal_roles`, Identity enrollment and Board. Reuse explicit grant and credential ceiling cases.

## Acceptance

1. **ADM-1** — Preview applicable and excluded operations for workspace and resource scopes including family, version, destination and connection. Reject empty assignments in browser and server. One cold catalog read, none for preview or fresh reuse.

2. **ADM-1** — Change a grant and observe affected results invalidate. Compare Card-only, execution-only, combined and denied callers on scoped lists, counts, direct reads, downloads and SQL. Keep audit independent.

3. **ADM-2, RT-6** — Invite, enroll, approve CLI access, select and suspend a member. Create a Service account with credentials alone or one scoped role. A family restriction grants nothing. Show the key once. Invalid assignment leaves no principal or key. Refresh affected counts once.
