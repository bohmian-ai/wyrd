---
id: TASK-011
kind: implementation
status: proposed
spec: SPEC-gateway-provider-expansion
spec_revision: 1
requirements: [REQ-008, REQ-009, REQ-010]
depends_on: [TASK-010]
---

# Preserve typed namespaces in Codex Responses

[Phase 7](../design/notes.md#delivery-plan) · [Spec](../spec.md) · [Shared delivery rules](TASK-001-streamed-tools.md#shared-delivery-rules)

TASK-010 supplies the common
[session proof](TASK-010-claude-code.md#common-session-proof-for-phase-7).
Keep the native route distinct. Extend Skald openai_responses, accounting
and affected Python tool projections, gateway native checks and the
existing Responses consumer. Avoid a second serialization on the hot path.
No hosted search, model alias, proxy compaction trigger or client patch.

## Acceptance

1. With Codex CLI 0.180.0 use the Wyrd custom HTTP provider, qualified
   openai/gpt-5.4 and top-level web_search = "disabled". Verify search is
   absent at ingress, not silently removed by Wyrd. Observe nested function
   definitions, names and schemas intact at the receiver alongside ordinary
   functions. Check safe accounting of namespace contents and typed SDK
   projections. Retain the qualified model metadata warning if unresolved.
2. Exercise a namespaced function and matching result through native
   Responses separately from ordinary exec_command. Detect crossed namespace
   or call identity. Reject malformed shapes without flattening or granting
   new hosted capabilities. Withhold unsupported execution claims.
3. Complete the common session through Responses, including the actual
   tool result and client-initiated summary after the configured threshold,
   ordinary continuation and direct cancellation. Check replayed history
   without relying on provider-side state or an optional metadata lookup.

## Verification

Run dev:test on wyrd-skald-spec and wyrd-skald-providers for wire and
accounting. Use py:setup and affected py:test:unit projection tests,
the Python OpenAI Responses journey and TASK-010’s new
test:gateway:coding-clients lane selecting Codex. Verify generated
contracts and published configuration. Reuse the common session harness,
not another client's evidence. Coordinate fixture edits with TASK-012.
The [experiment](../design/experiments.md#codex-cli-01800) exercised only
ordinary function execution despite carrying namespaces.

Apply shared file and Clippy caps, open baseline and evidence rules.
