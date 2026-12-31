---
id: TASK-008
kind: implementation
status: proposed
spec: SPEC-gateway-provider-expansion
spec_revision: 1
requirements: [REQ-002, REQ-005, REQ-007, REQ-009, REQ-010]
depends_on: [TASK-002]
---

# Preserve output constraints, media and reasoning

[Phase 6](../design/notes.md#delivery-plan) · [Spec](../spec.md) · [Shared delivery rules](TASK-001-streamed-tools.md#shared-delivery-rules)

TASK-002 supplies combination discovery. Roll out after phase 5.
Extend the existing Chat checks and Anthropic conversion with Skald wire
owners. Keep native OpenAI behavior and preserve stronger existing
translations. This slice settles option fidelity separately from the
Responses item lifecycle. No prompt-based schema enforcement or new IO.

## Acceptance

1. Discover and request a closed object with required scalar properties
   and string enums on translated Chat for claude-sonnet-4-6. Inspect
   Messages constraints and the stock-client result. Truncated and refused
   schema outputs must remain distinct from success. An unsupported keyword
   must produce an explicit field error and no upstream request, including
   when an otherwise healthy fallback cannot preserve the schema.
2. Exercise JSON mode, strict schema and strict function parameters as
   distinct capabilities on gpt-5.4. Cover native Chat and Responses,
   reusing owner proof where the two operations share behavior.
   For each operation extend stock-client cases for this exact model.
   Check bounded buffered and streamed text, native errors and terminal
   usage against the actual path, unqualified ID and supplier-only auth.
   Exercise refusal and truncation.
   Neither incomplete output nor a refusal counts as valid structured data.
3. On gpt-5.4 verify image input and explicit reasoning effort separately
   reach the native receiver unchanged.
   Verify reported reasoning tokens counted once,
   independent of requested effort. No private reasoning disclosure,
   dropped media, URL fetch or approximate budget conversion.
4. Recheck option combinations in discovery and selection. Preserve
   authorized native passthrough for unknowns. No inferred translation
   from independent flags or automatic weaker route.

## Verification

Run dev:test on wyrd-skald-spec and wyrd-gateway for schema, usage
and translation. Use TASK-001 Python OpenAI for Chat and Responses
and native for affected Messages cases. Check generated
wire contracts. Reuse existing valid media, strict and refusal cases
where they exercise these exact semantics. Coordinate OpenAI types,
Anthropic conversion and shared receiver changes with TASK-009.

Apply shared file and Clippy caps, open baseline and evidence rules.
