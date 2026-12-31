---
id: TASK-009
kind: implementation
status: proposed
spec: SPEC-gateway-provider-expansion
spec_revision: 1
requirements: [REQ-002, REQ-005, REQ-007, REQ-009, REQ-010]
depends_on: [TASK-002]
---

# Complete caller-replayed Responses through Anthropic

[Phase 6](../design/notes.md#delivery-plan) · [Spec](../spec.md) · [Shared delivery rules](TASK-001-streamed-tools.md#shared-delivery-rules)

Use TASK-002 eligibility and TASK-001 Messages tool semantics. Phase 5
precedes rollout. Extend existing Responses wire and gateway protocol
selection to reach Anthropic Messages. Keep existing native state pinned.
TASK-008 shares conversion and tests but adds no required state machinery.
No hosted continuation, lossy Chat intermediate or new storage.

## Acceptance

1. Discover the stateless combination for claude-sonnet-4-6. Through
   stock Responses send store=false, explicit output bound, instructions,
   ordered text items and functions. Check the exact Messages payload,
   buffered answer, and streamed item order, IDs, argument fragments,
   finish event and terminal usage. For this exact model include bounded
   streamed text and a supplier error. Inspect the Messages path, stripped
   model prefix and supplier-only auth.
2. Execute the function locally and replay full history with its matching
   result. Verify the upstream association and final answer using only
   supplied history. Detect mixed item and call IDs. Inspect accounting
   for each billable call. A failed terminal event cannot report success.
3. Exercise absent or true store, stored references, background work,
   hosted tools, unrepresentable items and invalid result history. Verify
   stable errors and zero dispatch for refused translations. Protect
   pinned native state against cross-target retry or fallback.
4. At integration with TASK-004 and TASK-005 check existing OpenAI,
   Grok and DeepSeek storage rules independently.
   Reuse unchanged native storage proof. Protocol names alone cannot
   enable translation.

## Verification

Run dev:test on wyrd-skald-spec and wyrd-gateway for Responses, Messages,
routing and events. Run the Python OpenAI lane for the translated lifecycle
and codegen:check for changed contracts. Reuse TASK-001 backpressure
and cancellation evidence where the same code is exercised.
Coordinate Responses input and event shapes with
TASK-011. Integrated storage checks need both phase 3 and 4 bindings.

Apply shared file and Clippy caps, open baseline and evidence rules.
