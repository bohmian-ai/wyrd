---
id: TASK-021
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [ADM-3, RT-6, STORE-1, AC-5]
depends_on: [TASK-004]
---

# Sign in as an operator and provision a workspace

Use the separate platform session, `TenantProvisioning` and existing platform identity and recovery owners. Provide authenticated directories and operator entry to 022, 027 and 032. Workspace access never follows from platform identity.

**[Focused proof](README.md#focused-checks)** — Focus `server_platform/platform_admin_e2e` console, setup, methods and signup plus Identity. Retain replica session termination. Exercise sensitive operations through the real confirmation boundary.

## Acceptance

1. **ADM-3** — Enter through registered methods, navigate bounded directories and configure mail and providers. Check idle, absolute and same-method fresh proof limits. Wrong identity, cancellation, blocked popup and late callback preserve drafts without resuming a different action.

2. **ADM-3, STORE-1** — Race workspace reservation and owner acceptance. Exercise expiry, revocation, replacement, mail failure and manual handoff. Activate once on acceptance. Reject duplicate creation and respect suspension and protected workspaces.

3. **ADM-3** — Prove atomic local admin creation or rollback and preregistered OIDC access. Refuse cross-plane credentials, browser recovery and self-escalation. Preserve separately authorized headless operations.
