---
id: TASK-007
kind: implementation
status: complete
spec: SPEC-verification-agent-evidence-context
spec_revision: 23
requirements: [REQ-018, REQ-019, REQ-020]
depends_on: [TASK-002, TASK-005]
---

# Bound Agent context with shared accounting and safe continuation

An Agent approaching its configured context budget compacts and continues with
the same task and pinned material, or fails explicitly when it cannot fit. All
Agent loops use the same accounting policy; adapters differ only in token math.

Review: **PASS** (maintainer-approved after three independent read-only Codex
`gpt-6.1-sol` reviews closing `FIND-TASK-007-1` through `FIND-TASK-007-10`, plus
verified 1-line rustdoc cleanup in `sdks/wyrd-sdk-rust/src/lib.rs`). See the
[final task verdict](../review/task-007-09291bd64-20261210/verdict.md).

## Flow and owners

This handoff uses [approved spec revision 23](../spec.md); REQ-018–020 are
unchanged from revision 16. The maintainer agreed to the
[replacement context proposal](../design/tasks-006-008-proposal.md#task-007-agent-context).
Revision 23 clarifies task integration/ownership without changing context policy.
TASK-002/005 supply the
existing shared-loop, tool/media and pinned inspection inputs. This task can
start shared Skald implementation independently of TASK-005A, as agreed.
TASK-005A owns merging `thorrester/wyrd-ui-react` and all Experiment remediation;
do not repeat or absorb that work here. Connect hosted continuation and its
recording/inspection proof on the resulting integrated candidate, reusing
unchanged proof and rechecking only affected seams if work proceeded in parallel.
TASK-008 consumes that connected proof; UI page completion is not required.

Use existing queries and Scribe acknowledgement semantics for evidence reads and
recording. Do not add Experiment PostgreSQL logic, a visibility barrier, coverage
receipts or duplicate-guard infrastructure to make continuation tests pass.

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

[Tool-discovery TASK-009](../../tool-discovery/tasks/TASK-009-compact-mcp-discovery.md)
is the external execution predecessor for the revised hosted request surface;
its revision-2 contract is approved and the task can start here without source
UI completion or a merge. Its delivered output supplies the three controls,
selected catalog and preserved exact dispatch/media/recording path. Consume its
real search/describe/invoke exchanges; do not implement discovery again here.
Ordinary SDK/local Agent loops retain their actual selected-tool representation.
REQ-018 requires accounting for what each consumer really sends, not converting
all local custom tools to a server-owned catalog. Public config/SDK/YAML coverage
is explicitly required by REQ-018; no CLI/MCP convenience projection is inferred.

Native compaction is preferred where supported; otherwise bounded same-model
summary with tools disabled. Keep authoritative instructions/task/recent complete
exchanges and retained original references, validate replacement before commit and
persist compatible continuation. Include public config/SDK/YAML projections,
schemas/errors/docs and tests. Defaults stay 300000/compact/90 percent; no automatic
model/route capacity discovery or user-selected compaction model.

Compaction/recovery never mint credentials, widen accepted identity/tenant/
delegation/authority or put credentials/KMS material into summaries or journals.
REQ-010 in the approved baseline matches the narrower security authority and the
completed TASK-005 ruling: protected actions check accepted run authority through
the existing owner, grant revocation takes effect at the next accepted run, and
the running execution stays bounded by its deadline. Current external source
availability/revocation remains independent. No new revocation mechanism or
unresolved authority choice is introduced by this task.

## Acceptance scenarios and implementation evidence

Add actual assertion locations, exact focused commands/results and limitations
to these entries. Record observed pre-fix failures when available; no separate
RED/GREEN cycle or forced scenario order is required. Reuse unchanged predecessor
proof and run one focused affected verification set without overlapping lanes.

1. **Apply one policy to the outgoing request** (REQ-018). Author/load default and
   overridden Agents through SDKs/YAML and run a small request through ordinary and
   hosted loops. Observe defaults and no unnecessary compaction. Provide equal
   ContextUsage values from different adapter fixtures: identical total/trigger/
   admission decisions result. Reject invalid settings/impossible reserves. Tier 1
   configuration/loop journeys plus Tier 3 pure shared-policy tests; current missing
   policy/accounting must be distinguished from defaults that are merely authored
   but never applied to the outgoing request.
2. **Calculate the request actually sent** (REQ-018). Protocol fixtures prepare
   each existing supported adapter's request containing rendered instructions,
   complete history, actual exposed tool definitions, inspected-schema results,
   image content, response schema and hooks.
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
   Retained authority does not widen after compaction/recovery. Changing grants
   during a run does not replace its accepted authority; a subsequent accepted
   run observes grant revocation. Independently revoke an external source and
   assert restoring saved conversation/source handles cannot bypass refusal or
   send a further upstream request (REQ-010 and the owning security contract).
6. **Inspect A, compact, recover, reread A** (REQ-020). Use TASK-005's real query/
   download/open output to inspect Run A, then cross the small test budget and
   persist native or fallback continuation. Finish Run B while recovering the
   invocation. If compaction removed an inspected tool schema, rediscover it
   within the selected catalog and reread A's retained image/next table page
   through TASK-009's actual controls. Assert actual media/cells, original
   identities/citations and no replay of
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
`mise run ts:test:integration`. Record new focused selectors after tests exist.
These are owner/setup references, not a mandate to run every whole lane. Use
focused affected selections, reuse unchanged passing proof, and avoid routine
baselines or overlapping suites. Run Rust format/lints/check:deps/codegen:check
and changed Python/TS export/type checks.
No live provider spend is needed for this task's protocol proof.

## Recorded implementation evidence

- **Pinned implementation commit range:** `1d2cf29768..09291bd64a` (36 commits, including remediation for FIND-TASK-007-1 through FIND-TASK-007-10).
- **Scenario 1 (Apply one policy to the outgoing request):**
  - `crates/wyrd-spec/src/card/agent.rs` (`ContextOverflow`, `AgentRunConfigSpec`, `DEFAULT_MAX_CONTEXT_TOKENS = 300_000`, `DEFAULT_COMPACT_AT_PERCENT = 90`, validation tests).
  - `crates/skald/skald-agent/src/context.rs` (`ContextPolicy`, `ContextAccounting`, pure shared-policy unit tests verifying identical decisions for equal `ContextUsage` across adapters and impossible-reserve rejection).
  - Server-boundary SDK journeys (real SDK -> `WyrdTestServer` + repository Postgres -> SDK):
    - Rust: `sdks/wyrd-sdk-rust/tests/integration/authoring.rs` (`agent_run_config_context_budget_round_trips_through_server`)
    - Python: `sdks/wyrd-sdk-python/tests/integration/cards/test_authoring_journey.py` (`test_agent_run_config_context_budget_round_trips_through_server`) + unit `sdks/wyrd-sdk-python/tests/unit/cards/test_authoring.py` (18/18 passed)
    - TypeScript: `sdks/wyrd-sdk-ts/wyrd/tests/integration/authoring.test.ts` (`agent_run_config_context_budget_round_trips_through_server`) + unit `sdks/wyrd-sdk-ts/wyrd/tests/unit/authoring.test.ts` (10/10 passed)
  - `crates/skald/skald-agent/tests/integration/context_compaction.rs`, `crates/vala/vala-verify/tests/integration/blocks_agent.rs` (`hosted_agent_executor_applies_run_config_and_fails_on_stop_without_summary`), `crates/wyrd/wyrd-server/tests/integration/pg_hosted_compaction.rs` (`hosted_governed_gateway_summary_fallback_and_stop`).
- **Scenario 2 (Calculate the request actually sent):**
  - `crates/skald/skald-spec/src/context.rs` (model-aware conservative image token bounds including OpenAI `gpt-4o-mini` 2833/48169, patch-based `gpt-4.1-mini`/`nano`/`o4-mini`, gateway `<deployment>/` prefix stripping, Anthropic Claude 4.7+ 4,784 high-res ceiling, Gemini tiled ceiling, and explicit `ContextAccountingError::Unsupported` for unrecognized vision models and non-loop/unbounded-media shapes; `ContextAccountingError` is a plain `thiserror::Error` with no hand-written `code()`).
  - `crates/skald/skald-providers/src/clients/openai.rs` and `crates/skald/skald-runtime/src/mock.rs`.
- **Scenario 3 (Continue native state safely):**
  - `crates/skald/skald-spec/src/wire/{openai_responses,anthropic_messages}.rs` (`OpenAiResponseItem::Compaction`, `OpenAiResponsesCompactRequest`/`Response`, `AnthropicContentBlock::Compaction`), `OpenAiClient::compact_responses` (`POST /responses/compact`).
  - `crates/skald/skald-agent/tests/integration/context_compaction.rs`, `crates/vala/vala-verify/tests/integration/blocks_agent.rs` (`hosted_agent_executor_compacts_natively_and_journals_events`, `hosted_agent_executor_persists_and_recovers_session_checkpoint`), `crates/wyrd/wyrd-server/tests/integration/pg_hosted_compaction.rs` (`hosted_inspect_compact_recover_and_reread_pinned_run`).
- **Scenario 4 (Summarize and continue without native support):**
  - `crates/skald/skald-agent/src/compaction.rs` and `crates/skald/skald-agent/src/loop_runtime.rs` (bounded same-model summary with tools disabled, explicit output cap on all 4 dialects including Gemini when `generation_config` is `None`, shared preflight accounting/admission of the complete summary request before dispatch via `ContextAccounting::admit_summary_request`, complete exchange boundaries preserving tool-call/result groups, Artifact content treated as data, strict reduction validation & recount before commit).
  - `crates/skald/skald-agent/tests/integration/context_compaction.rs`, `crates/vala/vala-verify/tests/integration/blocks_agent.rs` (`hosted_agent_executor_falls_back_to_summary_compaction_with_tools_disabled`), `crates/wyrd/wyrd-server/tests/integration/pg_hosted_compaction.rs` (`hosted_governed_gateway_summary_fallback_and_stop`, `hosted_inspect_compact_recover_and_reread_pinned_run`).
- **Scenario 5 (Stop, failure safety, and REQ-010 authority boundaries):**
  - `crates/skald/skald-agent/src/context.rs` (`validate_compacted` rejects unchanged or increased token counts even when below `max_context_tokens`), `crates/skald/skald-agent/tests/integration/context_compaction.rs` (stop without summary, immutable oversized input, oversized summary request rejected before dispatch, ineffective compaction rejected before checkpointing, unsupported accounting, failed compaction preserving history, bounded transient retry, at-most-one successful compaction per pending call, charged compaction usage on failure, non-resetting timeout/allowances).
  - `crates/vala/vala-verify/src/blocks/agent.rs` (`context_errors_are_terminal_with_stable_codes`).
  - `crates/wyrd/wyrd-server/tests/integration/pg_hosted_compaction.rs` (`hosted_authority_grant_and_external_source_revocation` exercising real Postgres `seed_role`/`grant_role`/`revoke_role` + `AuthenticatedPrincipal` resolution mid-run vs subsequent accepted run, and real local `rmcp` Streamable HTTP external MCP server selected/invoked before compaction, persisted, revoked via `cards.delete`, and refused on restored handle + rebind with zero further upstream HTTP hits).
- **Scenario 6 (Inspect A, compact, recover, reread A):**
  - `crates/skald/skald-agent/src/loop_runtime.rs` (`Agent::run_prompt_with_session`), `crates/vala/vala-verify/src/blocks/agent.rs` (`AgentExecutor::with_session` + deterministic `block_session_id`), `crates/wyrd-spec/src/verification/state.rs` (`ExecutionState::agent_sessions`, format 7 backward-compatible with 3..=6, pruning prior turns on compaction checkpoint), `crates/wyrd/wyrd-server/src/verification/state.rs` (`RunState::agent_session_turns` & `record_agent_session_turn` lease-fenced via `bifrost.verification.execution_events`), and `crates/wyrd/wyrd-server/src/verification/hosted/session.rs` (`HostedSessionStore::for_run_state` with zero local scratch files).
  - `crates/wyrd/wyrd-server/tests/integration/pg_hosted_compaction.rs` (`hosted_inspect_compact_recover_and_reread_pinned_run` driving real `AgentExecutor` + `HostedTools` + `RunState` in both summary and native compaction modes, finishing Run B during recovery, verifying lease-fenced accepted-prefix refusal after lease loss, recovering Run A refs on a fresh replica via `RunState::accepted` with zero shared local directory and zero externally injected refs, rediscovering compacted schema via `wyrd_describe_tool`, rereading Run A's ROC PNG & next table page without replaying completed side-effecting calls or retargeting to B, and fresh search selecting B).
- **Focused verification commands executed on `09291bd64a` (all PASS; unchanged Python/TS SDK server-boundary journeys passed on `aaef827d37`):**
  - `mise run codegen:check`
  - `mise exec -- cargo fmt --check -p wyrd-spec -p wyrd-skald-spec -p wyrd-skald-providers -p wyrd-skald-runtime -p wyrd-skald-agent -p vala-verify -p wyrd-server`
  - `mise exec -- cargo clippy --locked -p wyrd-spec -p wyrd-skald-spec -p wyrd-skald-providers -p wyrd-skald-runtime -p wyrd-skald-agent -p vala-verify -p wyrd-server --all-targets -- -D warnings`
  - `mise exec -- cargo nextest run --locked -p wyrd-spec -p wyrd-skald-spec -p wyrd-skald-providers -p wyrd-skald-runtime -p wyrd-skald-agent`
  - `mise exec -- cargo nextest run --locked -p vala-verify --test integration -E 'test(/hosted_agent_executor_/)'` (4/4 passed)
  - `mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(/verification::state::tests::agent_session_turns_/)'` (1/1 passed)
  - `scripts/postgres/with-test-postgres.sh -- bash -lc 'set -e; mise run db:migrate:all:inner; mise exec -- cargo test --locked -p wyrd-server --test integration pg_hosted_compaction:: -- --test-threads=1'` (3/3 passed)
  - `mise run py:typecheck && mise run py:format:check && mise run py:lints`
  - `(cd sdks/wyrd-sdk-python && uv run maturin develop --features testing)` + `scripts/postgres/with-test-postgres.sh -- bash -lc 'set -e; mise run db:migrate:inner; cd sdks/wyrd-sdk-python && uv run python -m pytest -q tests/integration/cards/test_authoring_journey.py -k test_agent_run_config_context_budget_round_trips_through_server'` (1/1 passed)
  - `mise run ts:format:check && mise run ts:lints && mise run ts:build:testing` + `scripts/postgres/with-test-postgres.sh -- bash -lc 'set -e; mise run db:migrate:inner; cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/authoring.test.ts -t agent_run_config_context_budget_round_trips_through_server'` (1/1 passed)
- **Known limitation:** `GatewayOperation` in `wyrd-spec`/`wyrd-gateway` does not currently define a dedicated `/responses/compact` gateway operation, so `ServerWyrdGatewayCaller` inherits `WyrdGatewayCaller::compact`'s default `Ok(None)` and falls back cleanly to governed same-model summarization through `GatewayInvocation::run`, while native-capable `OpenAiClient` and `WyrdGatewayCaller` routes compact natively via `/responses/compact`.
