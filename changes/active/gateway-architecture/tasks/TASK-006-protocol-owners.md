---
id: TASK-006
kind: implementation
status: in_progress
spec: SPEC-gateway-architecture
spec_revision: 3
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-008]
depends_on: [TASK-005]
---

# Give each wire format one conversion owner

Use [TASK-005](TASK-005-provider-bindings.md)'s operation selection in
wyrd-gateway. Move conversion from adapter/mod.rs and its format modules
into [protocols/](../design/notes.md#gateway-source-layout) with its callers
and tests. Split adapter/tests.rs during the move so reviewers can match
the existing cases to the new owners once. Keep common agreement cases
shared. Retain the adapter entry points and Skald wire types and clients.
No new dialects, supplier options, transport or changes to server routes.

Apply [shared verification](TASK-005-provider-bindings.md#revision-3-delivery-and-verification)
including the 2,500-line ceiling, Clippy thresholds of 7 arguments and
complexity 25 where enabled, fixture justification and baseline parity.
Reuse TASK-002's conversion cases and TASK-005's unchanged credential proof.

## Acceptance

1. **REQ-004/005/008 · Local source and library.** Trace OpenAI including
   Responses, Anthropic Messages, Google including Decisions and Jev
   SystemOne from check through prepare, complete and event handling.
   Each protocol owns validation, tool/schema representation, encoding,
   replies, errors and usage once. Keep check and prepare in agreement
   with the same typed capability source. Remove former implementations.
   Fail on supplier logic in shared execution, protocol decoding in the
   relay or indirect selection in production or scripted tests.
2. **REQ-001/002/004 · Local adapter and operations cases.** Trace one
   supported operation and one refusal per binding. Reuse the same Chat
   input for Gemini and Vertex and inspect one GenerateContent converter.
   Show where a provider-only variation would go without changing peers.
   Compare Messages and GenerateContent behind that Chat entry for ordered
   events, buffered answers, usage and malformed replies. Exercise Jev
   answers and bad forms, native Responses, media and batch cases. Compare
   native bytes and refusal status/body. Unsupported forms send nothing.
3. **REQ-001/003 · Local stock OpenAI pytest.** Use the [existing SDK journey](../spec.md#req-001--existing-sdk-calls-and-refusals)
   on the production dispatcher. Buffered and streamed Chat each send
   once to /v1/messages, return hi and report 5 input and 3 output tokens.
   Check stream terminal usage and both attributed Bifrost outcomes.
   With no fallback, tools on that stream must refuse with no upstream
   delivery. Cover affected native SDK cases with the same lifecycle.
4. **REQ-002/003/006 · Local relay and resilience cases.** Interrupt after
   visible output and cancel pending work. Observe through upstream drain,
   with no replay, one terminal outcome, bounded backpressure and capacity
   held until release. Reuse accounting and saturation evidence where
   unchanged. Inspect warm-path deltas through termination for added waits,
   requests, statements, read waves, locks across awaits, body copies or
   serialization. Native forwarding borrows where possible. Require zero
   dispatch allocations per frame and retain the outer handler size bound.
5. **REQ-007/008 · Local discovery and selected CI.** Compare nextest
   discovery and fast-lane membership before and after, mapping moved
   cases including cross-adapter agreement. Count physical lines in every
   resulting file including retained originals and renames. A passing
   ratchet alone misses an oversized original. Credit selected CI for
   remaining moved cases only where execution is confirmed.
