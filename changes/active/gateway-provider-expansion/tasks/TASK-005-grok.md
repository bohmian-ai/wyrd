---
id: TASK-005
kind: implementation
status: proposed
spec: SPEC-gateway-provider-expansion
spec_revision: 1
requirements: [REQ-002, REQ-004, REQ-005, REQ-009, REQ-010]
depends_on: [TASK-004]
---

# Offer Grok Responses with explicit storage refusal

[Phase 4](../design/notes.md#delivery-plan) · [Spec](../spec.md) · [Shared delivery rules](TASK-001-streamed-tools.md#shared-delivery-rules)

Reuse [TASK-004 binding proof](TASK-004-deepseek.md#binding-proof)
and its working setup path. Grok needs its own storage decision before
dispatch because omission can persist input. Bind in wyrd-spec gateway
and wyrd-gateway providers/ with the existing Responses protocol. No
deprecated Chat, new hosted tools or retention promises.

## Acceptance

1. Configure grok with builtin:grok. Discover grok-4.7 only for the
   qualified Responses combination. Exercise the common proof against
   api.grok.com/v1/responses with the x-ai catalog. Verify the actual
   upstream body contains store=false for buffered and streamed requests.
2. Omit store, request true, reference stored history, request paid
   server tools or send Chat. Inspect stable refusal and zero traffic to
   Grok or any incompatible fallback. Keep valid OpenAI storage semantics
   and DeepSeek omission behavior unchanged.
3. Check stored Grok values and rollback per TASK-004 binding proof.
   Keep external offers closed without dated supplier evidence.

## Verification

Run dev:test on wyrd-gateway provider and Responses cases. Use the
Python OpenAI lane and TASK-004 administration and discovery lanes for
Grok. Verify served schema changes via test:principals:integration. Reuse shared
price and credential negatives. Coordinate TASK-006 writes to adapter
matches, schema outputs and parameterized journeys. Neither provider
change requires the other's code.

Apply shared file and Clippy caps, open baseline and evidence rules.
