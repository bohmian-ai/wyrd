---
id: TASK-004
kind: implementation
status: proposed
spec: SPEC-pricing
spec_revision: 4
requirements: [REQ-003, REQ-004, REQ-005, REQ-006, REQ-012, REQ-014, REQ-015, REQ-016]
depends_on: [TASK-003]
---

# Publish plans live and activate billing through one injected adapter

Follow the [catalog design](../../../initiatives/pricing/design.md#catalog-ownership)
and [approved spec](../spec.md#2-catalog-management-and-billing-activation).
Use TASK-003's supported invoice terms for the simulator cutover.
Both tasks touch cycle settlement and billing fixtures.
Keep two checkpoints in one deployable change because startup, the test
server and local development currently depend on file configuration and
the external billing transport.

First connect the platform HTTP API and quote reservations to the shared
wyrd-spec decoder and durable revisions in wyrd-sql. Reuse Gateway's
catalog refresh and recovery pattern. Then switch wyrd-server StartInputs,
the existing subscription owner, WyrdTestServer, dev-billing and dev:full
together. Preserve the browser routes and existing permission boundaries.
Enterprise owns Stripe calls, credentials, webhook verification and sandbox
tests. TASK-005 owns the new Pricing page. Reuse the workspace and
Resources changes from TASK-001 and TASK-003.

## Acceptance

1. **REQ-016.** Add only the [specified migration](../spec.md#2-catalog-management-and-billing-activation)
   for platform.subscription_catalogs. Store immutable documents keyed by
   revision with indexed publication order. Retain history and prevent
   revision reuse from overwriting terms. Force RLS using wyrd.operator_session().
   Apply the [platform exception](../../../../architecture/wyrd-security-posture.md#postgres-tenant-binding)
   for data_tenant_id to this table alone. Verify a tenant SQL session
   cannot read or publish rows and tenant agreements remain isolated.
2. **REQ-003, REQ-012.** Start without an adapter. Omit commercial
   administration, offers, requests and provider work while retaining
   usage, estimates, cleanup and quotas. With an adapter and no catalog,
   allow authorized publication and preserve accepted terms but refuse
   enrollment. Publication alone cannot authorize checkout. Exercise
   permissions directly over HTTP in both modes.
3. **REQ-004, REQ-012.** Read with platform tenants:read and publish
   with tenants:write and recent authentication. Use one validator for YAML
   and JSON. Accept valid input at the configured body limit (default
   1,048,576 bytes). Oversized, invalid and unauthorized writes preserve
   the active revision. Deny disclosure to unauthorized readers. Leave
   tenant calendar pricing and Gateway model prices independent.
4. **REQ-004.** Publish on one running replica and observe the new offers
   on another and after restart. Publish between listener registration and
   initial lookup, then separately while disconnected. Verify convergence
   after startup and reconnect. Fail a refresh with LISTEN/NOTIFY connected.
   Retain the last good state and recover by background retry without a
   request, restart or further notification. Only successful lookups can
   establish a loaded empty state.
5. **REQ-005, REQ-016.** Check the active revision in the authorized
   transaction that durably reserves paid checkout, activates Free or
   schedules a change. Preserve tenant isolation and operator-only catalog
   access. Overlap publication with each path on a stale replica. If
   publication wins, reject without checkout, activation or scheduling.
   Reserve first, replace the revision,
   restart and retry. Verify the original actor, request identity, terms,
   amounts, grants and limits govern the operation and accepted terms
   survive renewal until an authorized change.
6. **REQ-006.** Supply `Option<Arc<dyn BillingAuthority>>` once per process.
   Use typed BoxFuture results for checkout, lookup, invoice, credit and
   portal calls. Keep provider identity and URL checks in the adapter.
   Verify mismatched workspace, operation, document, terms or amount leave
   receipts unsettled. Exercise two authorized administrators in different
   tenants. Swapped references cannot expose portals, apply receipts or
   change terms. Browser returns cannot confirm payment. Expose existing
   reconciliation to the adapter for verified notices. With polling held
   off, have the simulator signal an operation or invoice reference and
   verify settlement from the provider record. Duplicate confirmation across restart
   grants once and outages preserve access.
7. **REQ-006, REQ-014.** Inject the simulator in tests and local development.
   Publish fixtures through the platform API. Verify checkout and portal
   pages, failure injection, retries and recovery. Remove startup and
   temporary catalog files, server-to-server transport, signed relay and
   obsolete origin, token and notice-secret settings from configuration,
   simulator, scripts and mise consumers. Check independent OSS startup.
8. **REQ-015.** Capture full authorized reads for empty, one and fifty
   plans at the API. Offers and catalog reads use memory with zero
   product SQL or Bifrost statements. Hosted status adds
   zero catalog statements. Capture startup, publication refresh, retry and
   reconnect separately from writes and listener setup. Each attempt uses
   one indexed lookup at one and fifty revisions. Apply StatementCapture
   and large seeded EXPLAIN to changed reads per the [read budgets](../spec.md#integration-and-activation).
   Preserve hot-path budgets with positive probe controls and inspect for
   added waits, dispatch, allocations or provider calls.

## Evidence

Use focused SQL checks for isolation and reservation ordering. Extend
existing WyrdTestServer and simulator cases for notice delivery and recovery.
Use two running replicas with repository PostgreSQL for publication and
refresh. Verify dev:full through its launcher. Reuse earlier transitions
and invoices, repeating only cases whose adapter or fixtures changed.
Use selected integration or CI evidence for isolation and platform gates.
