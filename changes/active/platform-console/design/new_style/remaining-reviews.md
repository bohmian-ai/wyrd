# Console review status

All ten planned UI review groups are approved. See the [selected designs](references.md) and [design decisions](../notes.md). Specification reconciliation remains.

| Round | Review | Approved decisions |
| --- | --- | --- |
| 1 | Billing details and invoices | [Hybrid ownership and billing C approved](billing/review.md). Retain subscription C. |
| 2 | Subscription lifecycle | [Side panel C approved](lifecycle/review.md) with anniversary dates, prorated grants, tax, credits, cancellation, reactivation and past-due states. Verify the connected journey during implementation. |
| 3 | Workspace deletion | [Deletion and recovery C approved](deletion/review.md). Keep the approved behavior. |
| 4 | Notification destinations | [C approved](notifications/review.md) with a test notification action. |
| 5 | Platform navigation and overview | [Grouped sidebar and overview C approved](platform-overview/review.md). |
| 6 | Platform workspaces and admins | [Both directories C approved](platform-directory/review.md), linking to approved Resources C. |
| 7 | Platform configuration | [Configuration C and security revision approved](platform-config/review.md#approved-security-revision). Deployment key maintenance is operator-only. |
| 8 | Platform performance | [Overview A approved](platform-performance/review.md). [Subsystems A approved](platform-performance/review.md#subsystems--a-approved). [Operational traces A approved](platform-performance/review.md#operational-traces--a-approved). Platform diagnostics exclude workspace Gateway captures, prompts, request and response bodies, and customer traces. |
| 9 | Workspace entry | [C approved](workspace-entry/index.html). Direct entry with optional discovery and signup. Existing Account switching stays separate. |
| 10 | Authentication | [Workspace sign-in C approved](workspace-login/index.html). [Invitation C approved](invitation/index.html). [Getting started approved](quickstarts/review.md). [Password recovery C approved](password-reset/index.html). [Human sign-in only approved](workspace-login/index.html). [Contact verification C approved](account/review.md#recovery-email--c-approved). [Platform sign-in and contextual reauthentication C approved](platform-auth/review.md). |

## Handoff

[Finalized design](../notes.md#rebuild-handoff) · [Authority changes](../ui-architecture.md#authority-reconciliation) · [Specification and implementation obligations](../ui-architecture.md#specification-and-implementation-handoff) · [Hosted billing](usage/anniversary-billing.md#approved--hybrid-billing-management)

Obtain approval of the [spec](../../spec.md) before planning the rebuild.
