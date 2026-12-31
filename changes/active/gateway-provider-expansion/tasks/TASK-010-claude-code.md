---
id: TASK-010
kind: implementation
status: proposed
spec: SPEC-gateway-provider-expansion
spec_revision: 1
requirements: [REQ-005, REQ-008, REQ-009, REQ-010]
depends_on: []
---

# Complete Claude Code sessions with validated Messages options

[Phase 7](../design/notes.md#delivery-plan) · [Spec](../spec.md) · [Shared delivery rules](TASK-001-streamed-tools.md#shared-delivery-rules)

Start phase 7 after phase 6 rollout. Native Messages needs its own
proof independent of the translated Chat path. Extend ingress.rs,
the Anthropic provider and Skald auth at their existing boundaries.
Use [observed client settings](../design/experiments.md#claude-code-21354).
Do not forward arbitrary headers or change raw key scope.

## Acceptance

1. Claude Code 2.1.354 selects anthropic/claude-sonnet-4-6. Accept the
   literal beta=true on POST /v1/messages and the existing query-free
   path. Reject duplicates, false, unrelated names and URL credentials
   before dispatch. No other route inherits this exception. Extend native
   Anthropic SDK cases for this exact model on the query-free path. Check
   bounded buffered and streamed text, native errors and terminal usage.
   Verify the Messages path, unqualified ID and supplier-only auth.
2. Check the actual version and supported beta/body pairs. Reject
   incompatible options before sending content. A receiver must refuse
   missing required headers. Observe cache markers and read/write usage
   without double charging. Include absent counters. Preserve supplier
   auth without passing caller credentials. The prototype lost betas.
3. Complete the common session below through Messages using Read and
   scoped local copy permission. A tool error with exit zero must fail.
4. Apply the cancellation check below to Claude Code. Confirm upstream
   closure and settlement even if the interrupted client exits zero.

## Common session proof for phase 7

Each client task owns the following proof on its own pinned binary. Reuse
WyrdTestServer, repository Postgres, existing Python gateway support and
controlled receivers. Add a focused mise lane (proposed test:gateway:coding-clients)
with client selection and an external journey script
alongside scripts/server/test-sdk-transport.py, following test:ingress:journey.
Keep subprocesses outside SDK tests. Share setup starting with Claude Code.
Coordinate test registration and shared harness edits. Do not substitute
SDK calls or the live agent-readiness lane. No live credentials.

- Run the unmodified binary in an isolated profile with only a Wyrd key.
  Capture all destinations including auxiliary requests and denied traffic.
  Verify qualified address and supplier-only auth. Fail direct inference.
- Require the real read of an unpredictable file value and matching tool
  result before the receiver supplies a marked summary. Use the observed
  [usage triggers](../design/experiments.md#context-reduction-and-cancellation)
  for client-initiated reduction. Verify summary request and marker in the
  resumed turn, edited file, returned result and final answer. Check all
  billable attempts including summaries, attribution and eventual evidence.
- Interrupt a separate active stream directly. Observe upstream EOF, no
  replay, cancellation evidence and exactly one terminal settlement.
  Publish tested settings and limits. No independent count/compact API.

## Verification

Run affected server PG ingress and wyrd-skald-providers auth cases,
Rust gateway HTTP and native Python Messages checks. Run the new
test:gateway:coding-clients lane for Claude separately. Missing or wrong
binary versions must fail by name. Keep routine lanes independent of CLI
installs. Reuse the common lane in TASK-011 and TASK-012. No existing
gateway aggregate exercises these binaries.

Apply shared file and Clippy caps, open baseline and evidence rules.
