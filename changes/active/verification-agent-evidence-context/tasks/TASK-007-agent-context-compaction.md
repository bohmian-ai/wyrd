---
id: TASK-007
kind: implementation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 6
requirements: [REQ-018, REQ-019, REQ-020]
depends_on: [TASK-002, TASK-005]
---

# Bound Agent context with shared accounting and safe continuation

An Agent approaching its configured context budget compacts and continues with
the same task and pinned material, or fails explicitly when it cannot fit. All
Agent loops use the same accounting policy; adapters differ only in token math.

## Flow and owners

Use [context contract](../spec.md#bound-active-agent-context),
[shared accounting design](../design/remaining-mechanics.md#shared-context-accounting)
and the connected scenario in [observable journeys](../design/observable-scenarios.md#connected-1--2-scenario).
Extend skald-agent RunConfig/loop_runtime/conversation/journal/session and the
provider request preparation/calculation owners. One Skald accounting owner holds
ContextUsage and makes policy decisions for hosted step/check and ordinary SDK
Agent loops. Do not put runtime accounting in wyrd-spec, duplicate policy per
provider, invent a model-limit registry or add accounting tables.

TASK-002 supplies the actual typed tool/media conversation and continuation path;
TASK-005 supplies pinned consumed material and rereads from real sources. Existing
rendering/hooks/tool schemas feed the prepared outgoing request. Adapters calculate
its model/representation-specific input cost; the shared owner includes reserved
output/headroom, triggers, validates and recounts. Current usage belongs in
invocation state, events in existing journal/observability. Actual provider usage
continues to charge execution allowances, separately from preflight estimates.

Native compaction is preferred where supported; otherwise bounded same-model
summary with tools disabled. Keep authoritative instructions/task/recent complete
exchanges and retained original references, validate replacement before commit and
persist compatible continuation. Include public config/SDK/YAML projections,
schemas/errors/docs and tests. Defaults stay 300000/compact/90 percent; no automatic
model/route capacity discovery or user-selected compaction model.

## Acceptance scenarios, in implementation order

Append actual assertion locations, exact commands, RED/GREEN and limitations.

1. **Apply one policy to the outgoing request** (REQ-018). Author/load default and
   overridden Agents through SDKs/YAML and run a small request through ordinary and
   hosted loops. Observe defaults and no unnecessary compaction. Provide equal
   ContextUsage values from different adapter fixtures: identical total/trigger/
   admission decisions result. Reject invalid settings/impossible reserves. Tier 1
   configuration/loop journeys plus Tier 3 pure shared-policy tests; current missing
   policy/accounting should fail first.
2. **Calculate the request actually sent** (REQ-018). Protocol fixtures prepare
   each existing supported adapter's request containing rendered instructions,
   complete history, tool definitions, image content, response schema and hooks.
   Assert the adapter's exact/conservative input calculation describes that final
   representation, while common state/total/event handling stays shared. Unsupported
   calculation fails/limits explicitly; character-only media guesses cannot claim
   a hard bound. Tier 2 adapter protocol fixtures plus shared accounting state
   assertions; no per-provider persistence or normal knowingly over-budget call.
3. **Continue native state safely** (REQ-019–020). With a small budget on a native-
   capable controlled route, grow the actual tool conversation beyond safe trigger.
   Observe native compaction before the next normal request, validate/recount fit
   and continue using the returned opaque representation. Preserve instructions,
   task and complete call/result groups. Before/after events and actual charged
   usage/time appear through existing owners. Tier 2 native protocol integration
   plus Tier 1 hosted continuation; don't require human-readable native summaries.
4. **Summarize and continue without native support** (REQ-019–020). On a controlled
   route lacking native compaction, cross a small budget at a complete exchange.
   The bounded same-model summary call has tools disabled and retains findings,
   uncertainty, completed actions, next work and exact source references without
   promoting Artifact content into instructions. Validate/recount before replacing
   active history; the next normal call fits. Tier 2 summary protocol integration
   and Tier 1 SDK/hosted loops; no alternate compaction model.
5. **Stop and fail without destructive history changes** (REQ-018–020).
   Exercise stop, immutable oversized input, unsupported accounting, failed/invalid/
   ineffective compaction and bounded transient retry. Stop makes no summary call;
   failed replacement does not silently truncate/commit corrupt continuation or
   admit an over-budget normal request. No unbounded loop or more than one
   successful compaction per pending normal call. Allowances/deadlines do not reset
   and compaction usage is charged even when it fails. Tier 2 protocol/resource
   negative tests and public error assertions for both loop consumers.
6. **Inspect A, compact, recover, reread A** (REQ-020). Use TASK-005's real query/
   download/open output to inspect Run A, then cross the small test budget and
   persist native or fallback continuation. Finish Run B while recovering the
   invocation. Reread A's retained image/next table page through the real tools;
   assert actual media/cells, original identities/citations and no replay of
   completed side-effecting calls. A fresh explicit search may select B. Retention
   restrictions and provider-bound native state remain explicit. Tier 1 real
   tracking/storage/hosted/journal journey with deterministic provider fixtures,
   not mocked source identities or a paid 300K prompt.

## Verification owners and runners

Shared accounting/loop tests belong to Skald; math/native wire fixtures to adapters;
hosted recovery/custody to existing server verification owners. Language config/
lifetime proof stays with each SDK. Existing runners: `mise run test:skald`,
`mise run test:wyrd`, `mise run test:bifrost:journey:server`,
`mise run test:rust-sdk:journey`, `mise run py:test:integration`,
`mise run ts:test:integration`. Record new focused selectors before RED. Run Rust
format/lints/check:deps/codegen:check and changed Python/TS export/type checks.
No live provider spend is needed for this task's protocol proof.
