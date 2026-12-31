# Coding clients through Wyrd

Status: finalized

[Approved change 2](notes.md#delivery-plan) · [Required builds and models](qualification.md#client-acceptance) · Research checked 2026-12-31

The three stock CLIs are required in P0. This design covers how to
qualify them. A developer changes the endpoint, Wyrd key and qualified
model in the client's own settings. The CLI keeps file access, user
approvals, tool execution and conversation history. Wyrd mediates every
model call. No client fork, local proxy, supplier key or Wyrd tool runner.

## First result

Start with Claude Code on an authorized Anthropic deployment. Ask it to
read a temporary project file and use the value inside to edit another.
The CLI sends Messages to Wyrd, receives a streamed tool request and
executes the approved action locally. Its next Messages request carries
the matching result. Wyrd reauthorizes the model, selects the bound
credential and returns the supplier's answer. The file changes and the
developer sees the result. Usage settles once per billable call and the
attributed evidence becomes visible asynchronously.

This native Messages path differs from the first OpenAI Python → Anthropic
translation in phase 1. Neither proves the other. Repeat the same project
journey through Responses and GenerateContent. Cross-provider CLI routing
is unqualified until the exact CLI and target pass together.

## Compatibility decisions

| Client | Evidence and approved handling |
|---|---|
| [Claude Code 2.1.354](https://code.claude.com/docs/en/llm-gateway-protocol) | Set the Wyrd origin, Wyrd key and qualified model as in the matrix. Capture `/v1/messages?beta=true`, version, beta values, corresponding body fields, cache markers and secondary model calls. [Ingress](../../../../crates/wyrd/wyrd-server-gateway/src/ingress.rs) retains body extensions. [The binding](../../../../crates/wyrd/wyrd-gateway/src/providers/anthropic.rs) constructs [Skald auth](../../../../crates/skald/skald-providers/src/auth/anthropic.rs) with version `2023-06-01` and no betas. Check the actual outgoing request. Where needed, validate supported version and beta pairs at ingress and re-create only approved values at the Anthropic destination using existing Skald support. Reject incompatible combinations before sending content. Never relay arbitrary headers. |
| [Codex CLI 0.180.0](https://developers.openai.com/codex/config-reference) | Use a custom provider named Wyrd, HTTP Responses, no WebSockets and no remote compaction override. Confirm the qualified model survives selection. Check streamed output items, tool call IDs, function outputs, terminal usage and caller-replayed history. [Provider defaults](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/model-provider/src/capabilities.rs) select local compaction for this provider. The [compact task](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/core/src/tasks/compact.rs) distinguishes it from remote V2. Any summarization inference still goes through ordinary admission and accounting. |
| [Antigravity CLI 1.6.7](https://antigravity.google/docs/install/?tab=cli) | Use the [tested custom selector](early-qualification.md#antigravity-cli-167) with the Gemini endpoint override. Preserve the qualified model, function IDs and signed parts. Recheck the emitted path on upgrades. |

[Early qualification results](early-qualification.md) cover all three
binaries. Antigravity passed the local edit and cancellation with a
custom model selector. Claude Code and Codex stopped before dispatch.

## P1 boundary

Bring **native cache metadata preservation and accounting** into the
client checks now. On permitted routes retain supported cache markers and
verify read/write counters, including missing counters, without double
charging total input. Reuse the shared usage tests. Never widen retention
or share supplier state between tenants. This exercises P0 compatibility
and pricing. General cache configuration and translation stay in P1.

[Targeted experiments](experiments.md) showed all three clients compacting
through ordinary inference. Require summary accounting and tool continuation
in P0. Retain **exact token counting and remote compaction** in P1. Claude
documents counting as optional. The pinned Codex and Antigravity paths above
do not establish a requirement for a new endpoint. During qualification
observe normal operation with absent auxiliary routes. Exercise the
client's own context reduction where supported and continue with a tool
result. Record whether a failure actually blocks the required journey.
An optional probe alone does not justify shipping an operation.

If a later required journey proves otherwise, reopen only that operation. Require the actual messages, tools and media for counting and
native parity. For compaction, preserve item references and route affinity
through continuation. Apply normal authorization, budgets, usage and error
handling. Never fake a success or let a client estimate determine charges.
If addressing fails, retain qualified names and report the exact request
for a separate decision. No fallback to a bare ID or another payer.

All six [P1 outcomes](../../../initiatives/gateway-access/roadmap.md#p1-routing-and-broader-compatibility)
remain mandatory. Load balancing, other supply channels, reranking,
moderation and inline controls have no demonstrated dependency here.

## Sequence and proof

1. **Early qualification** ran on the three pinned binaries. Repeat blocked
   cases after their respective fixes. Use clean profiles, documented settings,
   repository Postgres, WyrdTestServer and controlled supplier receivers.
   Observe all outbound destinations including helper calls. Record sanitized
   paths, required fields, versions and failures. No live supplier traffic.
2. **During provider expansion**, fix each observed mismatch once at its
   owner. Put protocol conversions in the existing wire owner and enforce
   permissions and lifecycle at the gateway. Keep direct dispatch. A client
   configuration fix takes precedence over adding a route. Verify only
   distinct wire failures below the journey level.
3. **Phase 7**, run each actual CLI. Seed an unpredictable value outside
   the prompt. Verify the real file edit and the value in the matching
   upstream tool result before returning the final answer. A scripted
   receiver must reject missing or mismatched results. Cancel a second
   active stream and verify upstream closure, no replay and one terminal
   settlement. Reuse shared denial evidence unless a new auth path appears.
   Any direct provider inference, lost metadata, unaccounted helper call
   or skipped prerequisite fails qualification.
4. Publish tested configuration, exact release, authorized target, limits
   and sanitized evidence per client. Keep controlled evidence distinct
   from operator-approved live qualification. Withhold failed claims and
   keep the P0 obligation open.
