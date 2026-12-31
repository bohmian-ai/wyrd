---
id: TASK-007
kind: implementation
status: proposed
spec: SPEC-gateway-provider-expansion
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-005, REQ-006, REQ-009, REQ-010]
depends_on: [TASK-002]
---

# Round-trip signed Google calls through stock Chat

[Phase 5](../design/notes.md#delivery-plan) · [Spec](../spec.md) · [Shared delivery rules](TASK-001-streamed-tools.md#shared-delivery-rules)

Reuse TASK-001 stream handling and TASK-002 eligibility. Phase 4 precedes
rollout. The supplier additions do not implement Google translation.
Extend Skald openai_chat and Google wire contracts and wyrd-gateway
protocols/google. Preserve the distinct Gemini and Vertex bindings.
The [experiment](../design/experiments.md#google-signed-replay) proves SDK
assembly only. Current Chat validation rejects its actual replay shape.

## Acceptance

1. Using openai 3.14.1, discover and invoke gemini-3.5-flash separately
   through Gemini and Vertex. Exercise bounded buffered and streamed
   generation. Verify native GenerateContent still works on both using
   google-genai 2.30.1. Check API key versus issued bearer, project,
   location, actual SSE request, errors and terminal usage independently.
2. On each channel replay a signed first call and unsigned peer through
   the SDK. Interleave their fragments once at the conversion owner.
   Inspect both upstream bodies. Preserve whole arguments as single
   deltas where supplied. Use the actual
   SDK-assembled assistant message including indices, null annotations and
   parsed_arguments. Return local results in reverse order. Inspect Google
   parts for the original opaque signature on exactly the original call,
   correct IDs and results. Verify the client finishes the turn. Preserve
   provider IDs and unambiguous turn-local association if IDs are absent.
3. Cover malformed fragment ordering once at the owner. Validate indices,
   forced choice by observing the requested function upstream, mismatched
   results and unsupported parallel settings.
   Reject unrepresentable requests before dispatch. Do not strip SDK fields
   in fixtures, fabricate signatures, log opaque state or cache the turn.
4. Verify discovery exposes the working combination only for qualified
   targets. Keep native Google Decisions and Vertex restrictions intact.

## Verification

Run dev:test on wyrd-skald-spec wire and wyrd-gateway Google conversion
and routing cases. Run both Python native and OpenAI lanes from TASK-001.
Inspect schemas and use existing
Rust gateway native cases for altered boundaries. Coordinate Chat types,
eligibility facts and test_gateway_openai_client.py with TASK-008.
Reuse TASK-001 interruption and TASK-002 paging proofs.

Apply shared file and Clippy caps, open baseline and evidence rules.
