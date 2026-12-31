---
id: TASK-012
kind: implementation
status: proposed
spec: SPEC-gateway-provider-expansion
spec_revision: 1
requirements: [REQ-008, REQ-009, REQ-010]
depends_on: [TASK-010]
---

# Make native Antigravity compatibility reproducible

[Phase 7](../design/notes.md#delivery-plan) · [Spec](../spec.md) · [Shared delivery rules](TASK-001-streamed-tools.md#shared-delivery-rules)

TASK-007 protects signed Google behavior. TASK-010 supplies the shared
[real CLI journey](TASK-010-claude-code.md#common-session-proof-for-phase-7).
The [temporary probe](../design/early-qualification.md#antigravity-cli-167)
already worked. Close the durable acceptance and onboarding gap through
the shared external CLI journey and gateway docs owners. Do not add new
gateway machinery solely for a passing route. No Gemini CLI substitute.

## Acceptance

1. Document and run Antigravity CLI 1.6.7 with modelProvider gemini,
   the Wyrd origin and key and the tested customModelsConfig entry.
   Select gemini-api://gemini/gemini-3.5-flash. Inspect the actual native
   streamGenerateContent path at both boundaries. Never infer success
   from the display label or accept a bare model. Preserve auth scope.
2. Verify native read and write calls, IDs, opaque signed parts and
   corresponding responses through the next turn without stripping the
   prefix at the client. Keep a complete signed replay distinct from
   the reduced conversation if compaction drops earlier parts.
3. Exercise the common session with the pinned Antigravity binary.
   Require its actual text-summary request on GenerateContent, marked
   continuation and successful file edit. A summary retry without the
   expected tool result cannot pass. Verify cancellation directly.
4. Publish working configuration and version-specific limitations. Check
   docs against actual invocation. No extension of compatibility claims
   to other versions, translated Chat, Vertex or live service.

## Verification

Run TASK-010’s new test:gateway:coding-clients lane selecting Antigravity
and docs:check for the published setup guide. Verify the external script
through that invocation. Reuse TASK-007 protocol proof unless that boundary changes.
TASK-011 shares harness and documentation resources only. Integrated
acceptance needs all three binary results on equivalent inputs, including
any rerun invalidated by later common harness changes.

Apply shared file and Clippy caps, open baseline and evidence rules.
