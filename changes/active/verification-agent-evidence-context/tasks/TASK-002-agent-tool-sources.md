---
id: TASK-002
kind: implementation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 9
requirements: [REQ-010, REQ-013]
depends_on: [TASK-001]
---

# Bind Agent tool catalogs and preserve typed content

An Agent author selects Wyrd and external MCP catalogs rather than listing every
tool. Hosted Wyrd calls stay local; remote MCP calls use the registered connection,
and actual text/structured/image results survive into the model and continuation.

## Flow and owners

Use [source/dispatch design](../design/remaining-mechanics.md#internal-versus-external-agent-dispatch-concrete-proposal)
and [source selection](../spec.md#select-internal-and-external-tool-catalogs).
Extend AgentSpec/authoring and the existing ToolResolver/ToolRegistry composition,
HostedTools and public MCP catalog adapters. TASK-001 supplies exact registered
connections and upstream schemas; existing internal catalog descriptors/domain
handlers supply Wyrd tools. Resolve once into executable handles with accepted
Caller/invocation context; do not build a new domain mega-service or self-HTTP path.

skald-tool/src/trait_.rs currently returns JSON Value; that cannot carry dynamic
image media. Extend the common tool result and its provider/conversation/journal/
session consumers using existing skald-spec media types. Preserve text and
structured outputs without repeated media JSON conversion. Export ToolSource
consistently through Rust, Python/PyO3, TypeScript/native and YAML, updating stubs,
generated projections, fixtures and machine-readable docs. No new tools field.

Outputs are pinned source bindings, a direct internal execution path, standard
remote adapters and typed model-visible content. TASK-005 supplies Artifact readers
through these bindings; TASK-007 consumes this conversation/continuation path.
A local URL is still remote unless selected by trusted ToolSource.wyrd().

## Acceptance scenarios, in implementation order

Append assertion locations, exact commands, RED/GREEN and limitations here.

1. **Select the internal catalog** (REQ-010, REQ-013). Author/load an Agent with
   ToolSource.wyrd() through public SDKs/YAML. Its hosted call to an existing read
   handler returns the same authorized domain result as public MCP without any
   request to Wyrd's own /mcp, extra login or per-call catalog reconstruction.
   Tier 1 hosted Agent → shared owner → response plus outgoing-transport capture;
   current source-authoring/binding absence should fail first. Test external
   clients accessing Wyrd MCP through its normal authenticated transport separately;
   they must not acquire AppState or another invocation's workspace.

   - **Evidence (behavioral: PASS; TDD: VIOLATED for the spec contract, see below).**
     Commands, each run from the repository root:
     - C1 `mise exec -- cargo nextest run --locked -p wyrd-spec -p wyrd-client --lib -E 'test(/tool_sources_round_trip_and_select_builtins/) | test(/verifier_spec_admits/) | test(/unversioned_definitions_take_the_original_prompt_and_typed_values/)'`
     - C2 `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-mcp --test mcp -P journey --run-ignored=all -E 'test(=verification::pg_tests::a_wyrd_tool_source_runs_handlers_in_process)'"`
     - C3 `cd sdks/wyrd-sdk-python && uv run pytest tests/unit/cards/test_authoring.py -q -k tool_sources` (after `mise run py:setup`)
     - C4 `mise run ts:build && mise run ts:test:unit`
   - Assertions:
     - Tier 1 journey `crates/wyrd/wyrd-mcp/tests/bifrost/mcp/verification.rs`
       `a_wyrd_tool_source_runs_handlers_in_process` (C2): the YAML Agent
       `fixtures/cards/verify_in_real_time/catalog-agent.yaml` declares only
       `tool_sources: [{kind: wyrd}]`; the provider is offered the eleven
       built-ins (no `publish`); the model-visible `cards.get` result equals
       the structured result the same principal gets from public MCP
       `cards.get` over the normal authenticated transport; the call is an
       `execute_tool` span in the execution's trace; every `request` Server
       span served during the run has the caller's span as parent, so the
       server sent itself no request. A tool-less judge runs first as the
       control (offered nothing).
     - Contract `crates/wyrd-spec/src/card/agent.rs`
       `tool_sources_round_trip_and_select_builtins` and
       `crates/wyrd-spec/src/card/verifier/validate.rs`
       `verifier_spec_admits_tool_sources` (C1): wire round trip, union with
       `tool_names`, each tool once, refusals.
     - Authoring: Rust `crates/shared/wyrd-client/src/authoring/tests.rs`
       `unversioned_definitions_take_the_original_prompt_and_typed_values`
       (C1); Python `tests/unit/cards/test_authoring.py::test_agent_selects_tool_sources`
       (C3); TypeScript `wyrd/tests/unit/authoring.test.ts`
       `agent_selects_tool_sources` (C4).
   - RED: `verifier_spec_admits_tool_sources` failed before validation used
     the union with `steps[1].action: filesystem tools require a workspace or
     a scratch writer` (rule `agent_tools`). C2 with the executor reverted to
     HEAD failed `the source offers the catalog without naming a tool`
     (`left: {}`); this is a mutation check made after the executor change,
     not a test-first RED.
   - GREEN: C1 4 passed; C2 1 passed; C3 1 passed; C4 112 passed.
   - TDD violation: `ToolSource` and `AgentSpec::builtin_tools` were written
     before `tool_sources_round_trip_and_select_builtins`; the executor line
     and the three SDK projections were written before their tests ran.
   - Local decisions: a whole `wyrd` source excludes `publish` (step-only;
     selecting it changes routing), which a source selects only through
     `only`. "Per-call catalog reconstruction" is covered by reuse: the
     executor resolves the union once per invocation into the existing
     `HostedTools` registry, whose dispatch calls the same domain owners as
     public MCP (`GetCardArgs::read`, `list_cards_for`, Bifrost service).
   - Limitations: "extra login" has no dedicated assertion beyond the absence
     of server-originated requests. The external-client isolation clause
     (no `AppState`, no other invocation's workspace) is exercised only by the
     public MCP read in C2; workspace isolation is owed under scenario 4. No
     Python or TypeScript hosted journey was added: the hosted path is
     language-independent and those SDKs prove authoring only.
   - Mechanical deviation: this file named `spec_revision: 6` when implemented; the external
     scenarios (2, 3, 4) are implemented against approved revisions 7 and 8: 7
     settles the external `tool:invoke` target and call-record identity; 8
     says a source resolves per attempt and is not kept across recovery.
2. **Select and pin external tools** (REQ-010, REQ-013). Use TASK-001's runtime
   registration in the same real journey; select by name with no version, then
   activate another version/add an upstream tool during the attempt. That attempt's
   calls retain the first exact identity and definitions; a later attempt, a
   recovered run or a new invocation resolves again and sees the eligible update. Explicit version stays exact. Exercise optional exact
   name narrowing and union with tool_names: duplicates collapse, qualified name
   collisions fail. Tier 1 SDK/hosted/MCP and round-trip authoring tests; no copied
   remote schema fixture may replace registered discovery.

   - **Evidence (behavioral: PASS; TDD: PASS for
     the first journey, VIOLATED for the contract types and the second
     journey).** Commands:
     - C6 `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-mcp --test mcp -P journey --run-ignored=all -E 'test(/an_mcp_tool_source_/)'"`
     - C7 `mise exec -- cargo nextest run --locked -p wyrd-spec --lib -E 'test(/tool_sources_round_trip_and_select_builtins/) | test(/external_tool_scope_covers_only_its_exact_card_and_tool/)'`
     - C8 `mise exec -- cargo nextest run --locked -p vala-verify --test integration -E 'test(=blocks_agent::bound_tools_deliver_media_and_refuse_a_shared_name)'`
   - Assertions (`crates/wyrd/wyrd-mcp/tests/bifrost/mcp/verification.rs`, C6):
     - `an_mcp_tool_source_calls_the_registered_server`: the Agent
       `fixtures/cards/verify_in_real_time/mlflow-agent.yaml` selects
       `{kind: mcp, name: mlflow}` with no version; the tool offered comes from
       the registered server's own listing (`RemoteMcp`), the call reaches it,
       and the record's `tool` is `{mcp_card_uid, tool}` with `mcp_card`
       holding the exact version and UID. After 1.1.0 is registered a new
       invocation binds 1.1.0.
     - `an_mcp_tool_source_stays_pinned_and_revocable`: a new version and a
       grown upstream catalog arrive between two calls of one invocation; both
       records name the first UID at 1.0.0 and all three model turns are
       offered only `mlflow_search_runs`. The next invocation records 1.1.0
       and is offered `mlflow_get_run` too. `mlflow-pinned-agent.yaml`
       (`version: 1.0.0`, `only: [search_runs]`, plus `tool_names:
       [cards.get, mlflow.search_runs]`) stays on 1.0.0 and is offered
       `[cards_get, mlflow_search_runs]`: the duplicate collapses.
     - Name collision (C8, `crates/vala/vala-verify/tests/integration/blocks_agent.rs`):
       two bound tools under one provider-facing name fail `Terminal`
       ("both named") before any model call.
     - Contract (C7): `McpSelection` from `AgentSpec::mcp_selections()`;
       an external `tool:invoke` scope covers only its exact Card UID and tool.
   - RED: the first journey failed `tool 'mlflow_search_runs' is not attached
     to this agent` before the server bound MCP sources. GREEN: C6 2 passed;
     C7 2 passed; C8 1 passed.
   - TDD violation: `ToolId`/`ExternalTool` and `mcp_selections` were written
     with or before their tests; the pinning journey and C8 passed on first
     run against code already built, with no RED and no mutation check.
   - Reuse: `ExternalMcp` (TASK-001) lists and calls; the existing `Dispatch`
     records, limits and delivers. Gap filled: `Dispatch` could hold only
     built-ins, so it now holds declared tools by index.
   - Recovery (revision 8): a source binds as each attempt opens its tools
     and holds for that attempt's calls; a retry or recovered run resolves
     again, since the earlier version may no longer exist. Nothing is kept
     between attempts (`HostedTools::pinned`), so there is no recovery state
     to test; the within-attempt hold is the pinning journey above.
3. **Carry media through the real loop** (REQ-013). The registered remote tool
   returns text, structured cells and an image; an internal bound tool returns
   equivalent content. Controlled provider requests must contain the real image
   representation and cells linked to their tool call, including journal/session
   continuation. JSON metadata/base64 fields alone fail the assertion. Cover each
   existing adapter's supported native representation; unsupported JSON-only bridges
   report a limitation. Tier 2 provider protocol fixtures plus a Tier 1 hosted loop.
   This establishes delivery, not visual reasoning.

   - **Evidence (Tier 2: PASS; Tier 1 hosted loop: PASS for the remote tool;
     TDD: PASS for the provider tests, see scenario 2 for the hosted ones).** Command C5:
     `mise exec -- cargo nextest run --locked -p wyrd-skald-agent -E 'test(/tool_media_/)'`;
     lane `mise run test:skald` 381 passed.
   - Assertions:
     - `crates/skald/skald-agent/src/request_builder.rs`
       `tool_media_reaches_each_provider_natively_linked_to_its_call`: one
       tool result with cells and a PNG becomes, in the provider request,
       an Anthropic `tool_result` holding a text block and an `image` block;
       an OpenAI Responses `function_call_output` holding `input_text` and
       `input_image`; a Gemini function content holding the
       `function_response` and an `inline_data` part; and for OpenAI Chat the
       text tool message, then, after the last tool message, a user message
       naming the call with an `image_url` part.
     - `crates/skald/skald-agent/tests/integration/session_journal.rs`
       `tool_media_survives_conversation_journal_and_session_continuation`:
       a tool implementing `AgentTool::invoke_content` returns cells and an
       image; the conversation turn, the `JournalEvent::ToolResult` and the
       session turn hold the typed `MediaRef` unchanged, and a second run of
       the same session replays it with its call id.
   - RED (C5, after only the `ToolOutput`/`media` fields existed): both
     failed; the Anthropic result was the text
     `"content": "{\"cells\":[[1,2]]}"` with no image block, and the loop
     test saw no media. GREEN: C5 2 passed.
   - Reuse: `skald_spec::MediaRef` and the existing per-provider media
     builders in `skald-spec/src/prompt.rs`, exposed as `MediaRef` methods;
     `AgentTool::invoke_content` defaults to `invoke_call`, so no existing
     tool changed.
   - Limitations:
     - OpenAI Chat has no image content in a tool message, so the image is
       linked to its call by position and by the call id in text, not by a
       protocol field.
     - Tier 1 (C6, `an_mcp_tool_source_calls_the_registered_server`): the
       registered server returns text, structured cells and a PNG; the next
       provider request holds the cells and a `data:image/png;base64,` image
       part, not a JSON field. Internal bound tool (C8): a toolset tool
       returning an image through `invoke_content` has it delivered; the
       record's bytes and digest cover value plus media.
     - No built-in returns media, so the internal case is proven only with a
       test tool at Tier 2. The `code.run` bridge is JSON-only and resolves
       built-ins only. Remote content other than text, structured and image is
       refused. The hosted journey uses OpenAI Chat only.
     - A session replays a tool result's JSON as a string, as before.
4. **Selection cannot grant authority** (REQ-010, REQ-013; security authority).
   With readable catalog metadata but denied source/tool access, actual invocation
   refuses without returning source content. Revocation/unavailability remains
   enforceable after binding. Workspace/fs/code/publish tools bind only the accepted
   invocation; foreign paths/claimed execution IDs fail. Exercise existing tool
   allowances and audit at their owners; no cached authorization bypass.
   Tier 1 two-principal/two-invocation journeys and focused Tier 2 negative tests.

   - **Evidence (internal denial: PASS; the rest: FAIL, not proven; TDD:
     NOT_APPLICABLE, existing behavior).** C2, same journey: a second
     Service holding the model grant but no `tool:invoke` runs the
     `tool_sources: [{kind: wyrd}]` judge. The catalog is still offered; its
     `cards.get` result is `WYRD_PERMISSION_403_DENIED_RBAC` and does not
     contain the Card. No production change was needed: `HostedTools`
     authorizes each call at dispatch, so there was no RED.
   - External (C6, both journeys; behavioral PASS): with the catalog offered,
     a Service with no grant and one granted only `delete_run` get
     `WYRD_PERMISSION_403_DENIED_RBAC`, the server receives no request and
     `returned_bytes` is 0; the exact grant and `All` both reach it; the
     1.0.0 grant is refused against 1.1.0. Audit rows for
     `<uid>/search_runs` read back as two `allowed`, two `denied`. Deleting
     the Card between two calls of one invocation fails the second call with
     no further upstream request: permission and Card are read on every call.
   - Workspace, fs, code and publish through a source (PASS, existing
     behavior, no RED): `fixtures/cards/hosted_agent_tools/drafter.yaml` and
     `peeker.yaml` now select through `{kind: wyrd, only: [...]}`; C9
     `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai -P journey --run-ignored=all -E 'test(/^hosted_agent_tools::/)'"`
     7 passed, including `agent_writes_private_workspace_files`,
     `agent_publishes_file_directory_and_json` and
     `tool_calls_recheck_permissions_and_revocation`.
   - Limitation: external calls use the Mcp Card's registered connection;
     no assertion inspects the upstream request for absent Wyrd caller
     credentials.
5. **Measure local overhead** (REQ-013). Use existing verification profiling with
   deterministic model fixtures to compare representative bound internal reads to
   the existing local path. Report CPU/allocations/latency and backend waits; traces
   establish no self-HTTP, per-call connection/runtime or discovery. This is a
   measurement, not a numerical performance gate or a new benchmark framework.

   - **Evidence: measured at smoke scale only (diagnostic, not a
     qualification).** `mise run bench:l2:verification -- --smoke --allow-dirty`
     at 92e0b1295, twice, both VALID: once as committed (canonical Agents
     select `code.run` through `tool_names`) and once with those two lines
     changed to `tool_sources: [{kind: wyrd, only: [code.run]}]` (not
     committed). Records under
     `target/benchmarks/smoke/verification/competing/`:
     `20261121T223705Z-92e0b1295.json` (names) and
     `20261121T223930Z-92e0b1295.json` (source).

     | reading | names | source |
     |---|---|---|
     | rate | 749.861 verifications/s | 749.833 verifications/s |
     | server p50/p95/p99 ms | 0.125 / 0.229 / 0.32 | 0.114 / 0.182 / 0.231 |
     | server CPU | 112 s, 3.111 cores | 94.69 s, 2.63 cores |
     | peak memory | 2348.371 MiB | 2295.605 MiB |
     | errors | 0 | 0 |

     One 36 s repetition each, so there is no spread: no measured change can
     be claimed either way. Both selections resolve once per invocation into
     the same `HostedTools` registry; scenario 1's trace shows no
     server-originated request.
   - Not measured: allocations and backend waits (the smoke record declares
     no diagnostics), the full 3 x 360 s plan, and an external MCP call's
     overhead (the benchmark has no MCP server).

## Verification owners and runners

Own protocol/result tests in skald-tool/skald-agent/provider adapters; own hosted
and catalog journeys under wyrd-server/wyrd-testing/wyrd-mcp. Reuse language-owned
Agent authoring/lifetime tests. Runners: `mise run test:skald`,
`mise run test:wyrd`, `mise run test:bifrost:journey:mcp`,
`mise run test:rust-sdk:journey`, `mise run py:test:integration`,
`mise run ts:test:integration`. Record actual new test selectors before RED.
Use `mise run bench:l2:verification` only for the scoped performance measurement,
not a CI assertion. Run Rust format/lints, check:deps, codegen:check and changed
Python/TypeScript export/type/N-API checks. No standalone Tool Card or dispatch
queue is in scope.
