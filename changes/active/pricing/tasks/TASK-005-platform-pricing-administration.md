---
id: TASK-005
kind: implementation
status: proposed
spec: SPEC-pricing
spec_revision: 4
requirements: [REQ-012, REQ-013, REQ-014, REQ-015]
depends_on: [TASK-004]
---

# Let platform operators create, edit and publish plans

Follow the [administration design](../../../initiatives/pricing/design.md#administration-and-presentation)
and [approved workflows](../spec.md#5-administration-and-presentation).
TASK-004 provides the platform API, billing activation and live catalog.
Add Pricing to the existing platform console alongside Resources. Use the
same platform session, controls, generated contracts and server validation
for structured edits and runtime YAML or JSON imports. PostgreSQL supplies
the active revision at startup. No file discovery, separate pricing service,
CLI, SDK or MCP administration.

## Acceptance

1. **REQ-012, REQ-014.** With billing enabled and no catalog, create a
   plan in the structured editor. Publish and read it back through HTTP.
   Edit charges, grants, funding and resource limits. Publish a new revision
   and check the prior revision and accepted workspace terms remain intact.
   With billing disabled, omit commercial navigation and administration
   while keeping Resources and Usage available.
2. **REQ-012.** Import both YAML and JSON through Pricing and verify the
   active terms through HTTP. Publish through HTTP and reload Pricing to
   verify the same revision and ordered plans. Surface server validation
   failures and preserve the active revision on invalid or oversized input.
   Reuse TASK-004's exact body-limit proof.
3. **REQ-012–013.** Check what the console shows when read access is
   denied, a session is read-only or recent authentication is required
   to publish. Reuse TASK-004's HTTP authorization and isolation proof.
4. **REQ-012–014.** Use the published plans in the existing Resources,
   Usage and subscription journeys from TASK-001 and TASK-003. Check that
   a 1 GB workspace override round-trips as 1,000,000,000 bytes without
   changing prices. Compare browser and tenant HTTP results for Free,
   scheduled downgrade, scheduled cancellation and ended service. Verify
   rates, allowances, usage, limits, calendar estimates and anniversary
   invoices remain distinct, including separate ingress and storage excess
   and corrections. Preserve unknown measurements and absent fees or grants.
5. **REQ-015.** Capture the full empty, one-plan and fifty-plan Pricing
   views. Expect one HTTP request in one wave with zero product SQL or
   Bifrost statements. Check independent browser reads start together and
   reuse TASK-004's server capture where unchanged. Preserve the existing
   [Resources, Usage and status budgets](../spec.md#integration-and-activation).

## Evidence

Check editor behavior with focused SPA cases. Extend the existing platform
and usage browser journeys for the UI-to-API flows above. Use the integrated
`mise run test:identity:ui` result for real browser proof. Reuse TASK-004's
server measurements and earlier billing and SDK evidence. At integration,
cover the remaining required surface journeys and applicable gates once.
