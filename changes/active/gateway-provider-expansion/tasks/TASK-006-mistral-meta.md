---
id: TASK-006
kind: implementation
status: proposed
spec: SPEC-gateway-provider-expansion
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-004, REQ-005, REQ-009, REQ-010]
depends_on: [TASK-004]
---

# Serve Mistral and Meta Muse over shared Chat

[Phase 4](../design/notes.md#delivery-plan) · [Spec](../spec.md) · [Shared delivery rules](TASK-001-streamed-tools.md#shared-delivery-rules)

Use [TASK-004 setup and common proof](TASK-004-deepseek.md#binding-proof).
Extend wyrd-spec adapter choices and wyrd-gateway providers/ over the
shared OpenAI Chat consumer and receiver. Keep separate
bindings, model restrictions and activation evidence. Coordinate common
adapter and schema edits with TASK-005. No dependency on Grok or new
protocol, endpoint override or generic compatible expansion.

## Acceptance

1. Apply the common binding proof to mistral with builtin:mistral and
   mistral-large-4-0 at api.mistral.ai/v1/chat/completions. Complete
   a streamed local function and result round trip. Check returned IDs,
   final usage and the actual mistral-large-4 catalog matching rule.
   A similar identifier outside that rule cannot inherit the price.
2. Apply the same proof to meta with builtin:meta and muse-spark-1.3
   at api.meta.ai/v1/chat/completions. Observe streamed text and usage.
   Refuse stop before dispatch and expose no inherited Responses path.
   Verify a direct Meta call cannot use a similarly named Google price.
3. Verify each model's independent discovery, credentials and restrictions.
   Neither supplier changes the other or existing native Chat. Keep both
   under TASK-004 writer and rollback proof. Require written Meta authorization
   before
   external activation even for BYOK. Keep absent permission visible.

## Verification

Run dev:test on wyrd-gateway pricing and provider checks. Select the
TASK-004 administration lanes and Python OpenAI lane for both adapters.
Run test:principals:integration for served schema changes. Reuse shared
Chat conversion, setup atomicity and settlement proof.
Inspect generated contracts for both provider choices. Carry independent
live qualification rows forward without contacting suppliers.

Apply shared file and Clippy caps, open baseline and evidence rules.
