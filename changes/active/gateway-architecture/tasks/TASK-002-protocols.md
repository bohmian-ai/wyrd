---
id: TASK-002
kind: implementation
status: in_progress
spec: SPEC-gateway-architecture
spec_revision: 2
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-006, REQ-008]
depends_on: [TASK-001]
---

# Keep wire conversion with each protocol

Use the [direct Chat path](TASK-001-direct-dispatch.md)
to demonstrate [all three provider integrations](../design/notes.md#how-to-add-a-provider).
Today ChatChunks interprets supplier events. Keep framing, bounds,
backpressure, cancellation and one terminal signal in the shared relay.
Keep the existing supported combinations, including translated stream
refusals. No plugin system, parallel capability table or new crate.

Apply the [file and Clippy limits, fixture rules and baseline checks](TASK-001-direct-dispatch.md#verification-for-all-four-tasks).
Select dev:test adapter cases, gateway operations and stock OpenAI pytest.
Reuse TASK-001 evidence for unchanged variants. Recheck affected paths.

## Acceptance

1. **REQ-004/006/008 · Local source and adapter checks.** Trace each
   existing provider's typed per-operation selection through wyrd-spec
   serves restrictions, CallPlan and adapter check, prepare, complete
   and stream handling. Reuse exhaustive choices and agreement cases.
   Keep identity, price, destination, auth and restrictions distinct from
   protocol. Prefer borrowing native inputs. Inspect for extra
   serialization, per-frame dispatch allocation or supplier logic in
   governance. Apply TASK-003's cost comparison to changed paths.
2. **REQ-001/004 · Local reuse and variation.** Compare the same Chat
   input in the existing Gemini and Vertex HTTP cases. Require one Google
   GenerateContent conversion, Gemini model path and API key versus
   Vertex project/location path and bearer only. Point to the typed
   selection and local conversion site for a hypothetical field difference
   without implementing one. Pair operations.rs Gemini Decisions success
   with a Vertex refusal and zero Vertex deliveries. Correct bytes alone
   cannot detect duplicated codecs or an expanded capability.
3. **REQ-001/002/003/004 · Local distinct protocols.** Follow Messages
   and GenerateContent through the same Chat entry, attempt loop, bounded
   relay and settlement. Move provider event interpretation beside each
   protocol's checks, request, reply, error and usage conversion. Use
   adapter acceptance and rejection, buffered, ordered stream, malformed
   or interrupted event and usage cases plus the affected stock Chat
   journeys from TASK-001. Check finish reasons and terminal usage, no
   replay after output and one settlement. A relay decoding provider
   events or a converter depending on its peer fails even with green SDKs.
4. **REQ-001/008 · Surface continuity.** Reuse native client journeys,
   gateway_onboards_compatible_provider_at_runtime, Jev adapter cases
   and operations.rs media and batches. Compare native bytes, terminal
   refusal status/body and delivery counts. Run affected cases locally,
   credit unchanged variants in integrated coverage. Keep pins and batch
   replay safeguards intact.
