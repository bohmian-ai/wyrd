---
id: TASK-002
kind: implementation
status: in_progress
spec: SPEC-gateway-provider-expansion
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-003, REQ-005, REQ-009, REQ-010]
depends_on: [TASK-001]
---

# Select and invoke a verified combination

[Phase 2](../design/notes.md#delivery-plan) · [Spec](../spec.md) · [Shared delivery rules](TASK-001-streamed-tools.md#shared-delivery-rules)

Use TASK-001’s eligibility decision for the first HTTP discovery consumer.
Extend wyrd-spec and GatewayInvocation alongside routes/models.rs. Register
the standard authenticated read in wyrd-server routing and served OpenAPI.
Keep raw-key inference middleware and native lists unchanged. No additional
client wrappers, persistence, live probes or second capability table.

## Acceptance

1. Call GET /v1/gateway/capabilities with a scoped token and no admin role.
   Select the exact advertised Anthropic streamed tool combination and
   complete TASK-001 using its returned address and options. Inspect the
   response against REQ-002 including revision, limits, modalities, combined
   feature support, refusals, unknowns and payer. Distinguish dated estimates
   from charges and unknown prices. No balance, private terms or secrets.
2. Page two distinct grant sets, exercising default 50, maximum 100,
   deployment/model ordering and cursor continuation. Compare exact visible
   sets and audited checks. Hidden and missing exact filters give identical
   empty results. Open deployments invent no inventory. Exercise authorized
   exact native lookup with unknown features. Reject raw keys and malformed
   cursors or filters. Verify native list clients still parse unchanged data.
3. Change a grant between pages and before invocation. Recheck the actual
   request for primary, policy fallback and explicit override. Capture all
   receivers including a healthy target missing a required option. Refuse
   when none qualifies. No denied traffic, downgrade or inferred combination.
4. Measure authenticated page through response with StatementCapture at 1
   and 50 targets including denials. One HTTP request, zero warm SQL, remote
   waves, Bifrost or supplier reads. Concurrent cold and invalidated reads
   share one load per resource with size-independent statements and waves.
   Run large-seed EXPLAIN on affected cold reads for indexed access without
   sort or full scans. Exclude only initial key exchange from page cost.
5. Verify published OpenAPI and gateway guide against actual inputs,
   response and stable errors. Preserve existing stock-client key exchange.
6. Keep Jev discovery limited to existing keyed operations. At integration
   extend test_gateway_jev.py coverage from jev-latest to the required
   jev-1.16.0 for native SystemOne and constrained Chat. Inspect the
   unqualified upstream ID, unchanged answers and refusal of streaming.
   Retain existing alias coverage without duplicating the policy suite.

## Verification

Run server PG capture, invalidation and EXPLAIN checks, Rust gateway HTTP
for raw denials, and the Python OpenAI lane using openai.OpenAI.get
with a scoped token. Run test:principals:integration for served OpenAPI
and verify the guide. Include tests/integration/test_gateway_jev.py for
item 6. Reuse TASK-001 stream edge proof. Later bindings supply their
own discovery evidence on the integrated gateway.

Apply shared file and Clippy caps, open baseline and evidence rules.
