---
id: TASK-009
kind: implementation
status: ready
spec: SPEC-tool-discovery
spec_revision: 2
requirements: [REQ-030, REQ-031, REQ-032, REQ-033, REQ-034, REQ-035]
depends_on: []
---

# Share progressive discovery across public MCP and Wyrd Agent tools

## Outcome, contract and execution prerequisites

An MCP client or Wyrd verification Agent discovers a capability, inspects its
exact schema and invokes the existing owner without loading the whole catalog
into initial context. Users keep whole-catalog kind: wyrd authoring. Adding an
internal or registered external tool grows the searchable inventory, not the
hosted model's initial tool definitions.

This is the transferred and revised verification-workflow-ui TASK-009. Its
contract is [approved SPEC-tool-discovery revision 2](../spec.md). The maintainer
authorized removal of the foreign-task gate and the accepted-run wording
correction. This task can start here without a source-worktree merge or source
UI TASK-008 completion; this packet update does not initiate implementation.
The approved original public direction comes from verification-workflow-ui
revision 13; hosted discovery is the newly agreed
design amendment, not an inferred extension of its old task revision 12.

Use [finalized design](../design/notes.md) and the
[hosted flow and research](../../verification-agent-evidence-context/design/hosted-tool-discovery.md).
No new material interface decision remains. Private layout and focused test
scheduling belong to implementation.

Inputs are this worktree's existing public MCP operation inventory and the
completed Experiment TASK-002/004/005 bound-tool, recording and Artifact-reader
capabilities. Consume those actual definitions/results; do not require source UI
TASK-008's additional operations or reproduce its live GitHub proof here. Its
completion is not a discovery dependency.

Experiment revision 16 now matches accepted-run authority in the security owner
and TASK-005 ruling. Preserve that behavior and independent current source
revocation; no unresolved authority choice remains for this task. The original
source TASK-009 is superseded by the approved transfer; do not implement both.

Branch integration remains a delivery milestone before Experiment TASK-006,
**not** before this task. Additional operations are reconciled and exercised at
that integration point. No merge, commit or staging is authorized by this task.

## Existing owner and connected implementation

Extend WyrdMcpHandler in wyrd-server/src/mcp/mod.rs and its existing domain
adapters, including experiments. Its caller-visible operations supply public
search/describe/direct/read/write projection and dispatch. wyrd-mcp owns client
transport, not server execution.

HostedTools::open in wyrd-server/src/verification/hosted/tools.rs supplies selected
built-ins and pinned external bindings to Vala's existing ToolSession::resolve
and Dispatch in vala-verify/src/blocks/tools.rs. They already own complete
execution, exact identity, recording, allowances and typed delivery. Replace the
eager model-facing projection with three controls; retain the underlying dispatch.
Skald's loop/provider preparation consumes the resulting AgentTool definitions
without importing Vala or server behavior.

Both boundaries use shared descriptor/schema, deterministic bounded search/paging
and selected-schema validation mechanics where those responsibilities match.
Reuse the actual owning tool definitions and installed validation support. Avoid
another execution registry, duplicated schema catalog or self-HTTP. Only the
smallest shared mechanics belong at the existing tool tier; no new plugin
framework, single-implementation trait or per-call schema compilation. DTOs for
public/control contracts belong in wyrd-spec. Private representation is not fixed.

The complete flow is accepted caller/source selection → boundary-specific bound
catalog → concise discovery → one exact definition → validated invocation →
existing typed handler/Dispatch → existing result or stable error. Knowing an ID
may skip discovery; discovery grants no permission and creates no session gate.

Public MCP retains seven direct tools: wyrd.guide, cards.list, cards.get,
bifrost.list_tables, bifrost.describe_table, bifrost.query and
verification.get_execution; add search_operations, describe_operation, read and
conditionally write under wyrd. Hosted sessions with tools expose only
wyrd.search_tools, wyrd.describe_tool and wyrd.tool, projected to provider-safe
names normally. Catalogs differ: a hosted session cannot discover public admin
operations absent from its accepted selection. Neither facade embeds a full
catalog enum/union/schema list. Search does not mutate public tools/list.

Before runtime changes, correct owning AGENTS, agent-surfaces, Agent/MCP
architecture and applicable workflow wording for journey-selected surfaces and
selected-versus-exposed tools. Update guide/setup/docs, public MCP callers,
hosted provider fixtures and actual registrations together. Preserve explicit
existing capability promises; HTTP-only finding feedback stays HTTP-only.
No new SDK/CLI domain mirrors, provider-native deferred loading, dynamic native
function injection, migration, compatibility aliases, activation toggle, eager
hosted shortlist, live A/B study, benchmark or new evaluation platform.

## Acceptance scenarios and implementation evidence

This ordered list is the only task evidence record. Add actual assertion
locations, focused commands/results and limitations in place. New names/selectors
are implementation-owned; existing domain proof can be carried forward when the
relevant input/behavior is unchanged. Scenarios do not prescribe RED/GREEN cycles.

1. **Public first contact and complete discovery — REQ-030–031.** Connect a real
   authenticated rmcp client to WyrdTestServer/repository Postgres as a reader,
   then as a caller eligible for writes. Assert exact ten/eleven production
   descriptors, deterministic order, valid bounded facade schemas and no ordinary
   fixture probe. Search/browse/page this worktree's entire eligible inventory,
   including Experiment operations; inspect selected exact schemas. Search does
   not change tools/list; unavailable writes stay hidden and known IDs work
   without prior inspection. Invalid cursors/IDs/nested inputs fail clearly.
   Tier 1 owners: wyrd-mcp/tests/bifrost/mcp/{discovery,experiments,verification}.rs;
   pure ranking/schema branches may use owner-local unit tests.

   **Evidence — PASS.** `wyrd-mcp/tests/bifrost/mcp/discovery.rs::agent_discovers_and_reads_every_operation_on_demand`
   (reader then writer: exact 10/11 descriptors in order, instructions, browse/page
   of the whole eligible inventory incl. `experiments.*`, describe exact schemas,
   known IDs without describe, tools/list unchanged by search, invalid cursor/ID/
   nested input refusals); `connectivity.rs` probe test pins compact catalog plus
   `probe::TOOL_NAME` only under the test probe; `DIRECT`/`WRITES` and `operation()`
   route every journey call. Catalog search/paging/validation units:
   `skald-tool/src/discovery.rs` tests. Commands: C1, C6.

2. **Public investigation, writes and lifecycle — REQ-031.** Seed real retained
   execution data and scoped gateway/principal fixtures. Discover/read details,
   history/publications and actual Experiment data; perform administrative
   read/change/readback and existing verification/PR admission with real IDs.
   Preserve existing pagination, idempotency/revisions, visibility, exact-resource
   authorization, audit receipts and stable errors. A caller with only a different
   mutation group's scope cannot administer the gateway. Refuse foreign targets,
   wrong read/write effect, facade/probe recursion and arbitrary IDs without
   unauthorized effects or disclosure. Exercise affected query/verification
   cancellation and shutdown paths, retaining tracking and settlement. Finding
   feedback is not an MCP fixture or required operation. Tier 1 owners: existing
   MCP verification/GitHub/gateway/principals/operators/query/connectivity modules;
   reuse unchanged domain proof and add actual facade-path assertions.

   **Evidence — PASS with limitation.** All MCP journey modules route non-direct
   operations through `wyrd.read`/`wyrd.write` (`connectivity.rs::operation`);
   gateway.rs adds the cross-group refusal (`mcp_operators_only` cannot administer
   the gateway) and wrong-effect/hidden-write refusals; principals/operators/
   experiments/github/query/investigation/verification keep their domain
   readbacks, idempotency, pagination and audit assertions. Command C1 (67/67).
   Limitation (design-specified, task-009-mcp-discovery design ~L131): an
   under-scoped write through the facade is refused `operation_unavailable` before
   any domain check, so it no longer produces the domain's audited 403; schema
   validation now refuses some inputs (capture mode, operator update,
   list_invocations limit, extra `principals.me` field) as `invalid_arguments`.
   Finding feedback stays HTTP-only.

3. **Hosted catalog growth and authoring — REQ-033.** Start a real verification
   Agent with kind: wyrd, then with narrowed only/explicit tool selections.
   Inspect its actual prepared provider request: only the three controls and
   fixed instructions are attached, with no selected tool-schema/name enumeration.
   Extend the selected test catalog with many distinct sentinel definitions;
   the first request's control definitions/instructions stay identical while
   all entries remain searchable through bounded pages. Describe one exact
   selected schema, not the whole catalog. Empty selection adds no capability;
   explicit publish stays step-only. Tier 1 hosted server journey plus Tier 2
   actual request-preparation fixtures and Tier 3 pure selection/search negatives;
   sentinel test metadata is not a production tool or benchmark framework.

   **Evidence — PASS.**
   Tier 1: `wyrd-mcp/.../verification.rs::a_wyrd_tool_source_runs_handlers_in_process`
   (kind: wyrd: provider requests offer exactly `CONTROLS`; browse returns every
   built-in except `publish`; describe returns one `cards.get` schema; tool-less
   judge offers none), `an_mcp_tool_source_stays_pinned_and_revocable`,
   `..._unions_one_exact_registration`, `..._rebinds_on_a_later_attempt` (narrowed
   and exact selections, catalogs read via `wyrd_search_tools`). Tier 3:
   `vala-verify/src/blocks/tools.rs::tests::controls_are_fixed_and_an_empty_selection_exposes_none`
   (200 sentinel bindings leave names/descriptions/schemas identical; empty
   selection exposes none). Tier 2: `vala-verify/tests/integration/blocks_agent.rs::a_grown_catalog_leaves_the_prepared_request_unchanged`
   (the same `fs.read` Agent with 0 and with 200 selected sentinel external tools:
   the first actual provider request's tools and messages are identical and name
   no sentinel; `wyrd_search_tools` returns a bounded 20-entry sentinel page with a
   cursor; paging the rest is the unit test's `every_control_request_*`). `publish`
   step-only: unchanged Vala/server proof. Commands C1, C2.

4. **Hosted internal execution delivers evidence — REQ-033–035.** Publish real
   Runs/Artifacts using Experiment TASK-004 and use TASK-005's actual results.
   A queued Agent searches/describes/invokes Run discovery and Artifact inventory,
   downloads an original and opens the returned workspace path. The provider
   fixture receives actual pixels/cells with references, not encoded JSON media.
   Read back exact underlying tool identities, arguments, recipient/call IDs,
   delivery digest/bytes and returned-reference charging. A selected publishing
   step retains its original call-ID replay anchor and one underlying record.
   Tier 1 existing hosted server/Experiment journeys; Tier 2 dispatch assertions
   exercise the real recording/delivery path rather than a replacement recorder.

   **Evidence — PASS.** Search/describe before use:
   `sdks/wyrd-sdk-python/tests/integration/test_verifier_building_blocks.py::test_a_judge_cites_a_prior_run_output_it_opened`
   (the queued judge asks `wyrd_search_tools` and `wyrd_describe_tool` for
   `experiments.search_runs` and `artifacts.open` before invoking Run discovery,
   Artifact inventory, download and open; every turn offers only the controls;
   the page holds only its selection; each definition is that tool's exact schema,
   source and effect); scripted control calls are counted out of quoted/cited
   result indices in `conftest.py::judge_turn`. Invocation through `wyrd_tool` of Experiment/Artifact
   tools with real pixels/cells and records: `wyrd-server/tests/integration/pg_hosted_artifacts.rs`
   (`answer()` now emits `wyrd_tool`; artifacts.open/code.run/fs.read journeys),
   Python/TS hosted-agent-tools journeys (fork, see C7). Publish replay anchor and
   one underlying record: `pg_durable_verifier_work.rs::agent_publications_reach_a_recovered_consumer`,
   `vala-verify/tests/integration/blocks_agent.rs` publish test. Commands C3, C7.

5. **Selected external execution and permission boundaries — REQ-033–035.** Bind
   a real controlled registered MCP through normal registration and accepted
   source selection. Discover/describe/invoke it through the same hosted controls;
   assert typed content and exact pinned Card UID/version/upstream tool identity.
   Refuse unselected tools, another registration/version and insufficient exact
   authority before upstream execution. Preserve source-revocation refusal,
   screened destinations, credentials, tenant/workspace isolation and no generic
   grant. Search metadata is not invocation permission. Tier 1 existing hosted
   external-MCP journeys using repository Postgres and a controlled protocol
   server; retain existing source-binding/security proof.

   **Evidence — PASS.** `verification.rs::an_mcp_tool_source_calls_the_registered_server`
   (invoke `mlflow.search_runs` via `wyrd_tool`; typed cells/text/image; exact
   Card UID/version/upstream tool; ungranted/other-grant refusals reach no server;
   audit decisions), `..._stays_pinned_and_revocable`, `..._unions_one_exact_registration`,
   `..._refuses_a_replaced_registration`, `..._rebinds_on_a_later_attempt`. Command C1.

6. **Control/input/resource boundaries — REQ-034–035.** On real hosted controls,
   exercise malformed/unknown/unselected/recursive targets, invalid nested schema,
   oversized envelope/arguments/results and existing deadline/cancellation/stop
   cases. Refusals execute no target. Each search, describe, failed control request
   and actual invocation spends one existing request; an invocation is not charged
   twice. Discovery stays in existing conversation history; real calls keep one
   exact operation record. Code execution cannot reach restricted nested tools
   through the facade. Tier 2 Vala tool-session/ToolBridge tests plus Tier 1 missing
   hosted boundary assertions; reuse existing bounds instead of another harness.

   **Evidence — PASS.** `vala-verify/src/blocks/tools.rs::tests::every_control_request_spends_once_and_refuses_outside_its_selection`
   (each search/describe/invoke/failed request spends exactly one; invocation not
   re-charged; unselected/control-name/recursive IDs → 404; invalid nested schema,
   extra envelope field, oversized request, bad cursor → invalid input; only the
   admitted call recorded under its underlying identity). `blocks_agent.rs` bridge
   case adds `wyrd.tool`/`wyrd_search_tools` → `WYRD_AGENT_404_TOOL_NOT_IN_AGENT`;
   budget/deadline/cancel/halt tests run through `wyrd_tool`. Command C2.

7. **Adapters and continuation seam — REQ-034–035.** Exercise the three controls
   through existing supported tool-capable provider fixtures and actual typed
   result conversion; do not require tools on fixed decision protocols that
   already reject them. Preserve complete call/result groups and existing
   journal/session reconstruction with selected identities. After a simulated
   continuation loses an inspected schema, rediscovery works, original media/
   references survive and completed effects do not replay. This task supplies
   compact tools and existing continuation seam proof. Full real small-budget
   compaction/recovery and accounting remain Experiment TASK-007, downstream;
   do not create a TASK-009↔TASK-007 dependency cycle.

   **Evidence — PASS.** Adapters: OpenAI chat fixtures throughout (C1, C2, C3) and
   `blocks_agent.rs::every_tool_capable_provider_carries_the_controls` (Anthropic
   Messages, OpenAI Responses, Gemini: each request offers exactly the three
   controls in the provider's own tool form; a describe plus `wyrd_tool` turn
   returns both typed results to the model; one record, `fs.read`, recipient
   Model). Continuation seam:
   `skald-agent/tests/integration/session_journal.rs::a_continuation_rediscovers_a_lost_schema_without_replaying_effects`
   (continuation seeded without the describe exchange: the invocation's call,
   result and image survive whole, the model describes again and gets the same
   schema, the invoked tool ran once), beside the existing media/failed-result
   continuation tests. Recovered completed effects do not replay:
   `agent_publications_reach_a_recovered_consumer` (C3). Commands C2, C8.

8. **Instructions, consumers and chosen surfaces — REQ-032–033.** Run real
   guide/setup and affected CLI MCP proxy journeys; examples use actual compact
   public envelopes. Hosted fixtures/prompts use search/describe/tool while YAML
   and SDK selection keep their current meaning. Audit hard-coded first-party
   names and update only affected consumers. Static document proof shows shared
   mechanics, distinct catalogs, exact authorization, the public generic-write
   host approval limitation and journey-selected coverage with no blanket parity.
   Tier 1 existing MCP/proxy journeys plus source/link/command checks. No new
   facade convenience methods or duplicated smoke suite is inferred.

   **Evidence — PASS.** CLI proxy and GitHub journeys: C5 (5/5). Guide/instructions:
   `wyrd-server/src/mcp/guide.rs`, `mod.rs` instructions, asserted in
   `discovery.rs::catalog`. Hosted fixtures converted: Rust (C3, C4), Python/TS
   (C7). Docs: `reference/mcp-tools.md` (compact first contact, envelopes, facade
   refusal reasons, host-approval limitation of `wyrd.write`),
   `reference/agent-tools-and-authorization.md` (three controls, charging,
   selection boundary); authority wording in AGENTS.md, `agent_docs/agent-surfaces.md`,
   `architecture/wyrd-design.md` (2287cf669). Command C6.
   Deviation: workflow wording went into AGENTS.md and agent-surfaces.md, not the
   already-dirty `changes/spec-driven-development.md` or skills.
   Limitation: hosted `execute_tool` spans name `wyrd_tool`; the record keeps the
   underlying tool.

### Commands and results

- C1 `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner >/dev/null && cargo nextest run --locked -p wyrd-mcp --test mcp -P journey --run-ignored=all --no-fail-fast'` — 67/67 (final run).
- C2 `mise exec -- cargo nextest run --locked -p vala-verify --no-fail-fast` — 133/133.
- C3 `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner >/dev/null && cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all --no-fail-fast -E "test(/^(pg_hosted_artifacts|pg_durable_verifier_work|pg_github_pull_request_extraction|pg_github_delivery)::/)"'` — 75/75; `... -p wyrd-server --lib --run-ignored=all -E "test(/verification::hosted::tools::pg_tests::/)"` — 11/11.
- C4 `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner >/dev/null && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E "test(/^verifier_building_blocks::/)"; cargo nextest run --locked -p wyrd-rust-examples -P journey --run-ignored=all -E "test(/finance_release/)"; cargo nextest run --locked -p wyrd-testing --test server --run-ignored=all -E "test(/isolated_capacity/)"'` — 32/32, 3/3, 5/5; `cargo build -p wyrd-testing --bins` ok.
- C5 `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner >/dev/null && cargo nextest run --locked -p wyrd-cli --test cli --run-ignored=all -E "test(/^(mcp_journey|github_journey)::/)"'` — 5/5.
- C6 `mise run fmt`, `cargo clippy -D warnings` (vala-verify, wyrd-mcp, wyrd-server, wyrd-testing, wyrd-ai, wyrd-rust-examples), `mise run check:deps`, `mise run check:tenant-isolation`, `mise run codegen:check`, `mise run docs:check` — pass; `cargo nextest run -p wyrd-skald-tool -E 'test(/discovery/)'` — 3/3.
- C7 `mise run build:server && mise run py:setup && mise run ts:build && mise run ts:build:testing`, then
  `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner >/dev/null && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m "integration and not identity and not local_dev" tests/integration/test_hosted_agent_tools.py tests/integration/test_verifier_building_blocks.py tests/integration/test_verify_in_real_time.py tests/integration/mcp_frameworks'` — 89/89;
  then `... -k "prior_run_output or judge_cites or extracted_page or saved_citations"` after the search/describe change — 6/6;
  `... cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/verifier-building-blocks.test.ts tests/integration/hosted-agent-tools.test.ts` — 37/38 before the capacity-driver tests were deleted, then `verifier-building-blocks.test.ts` 34/34. ruff, ty, biome, `ts:lints`, `ts:typecheck` clean.
- C8 `mise exec -- cargo nextest run --locked -p wyrd-skald-agent --no-fail-fast` — 136/136.
- C9 `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner >/dev/null && cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all --no-fail-fast -E "test(/^pg_openapi_contract::/)"'` — 28/28.

### Diagnoses

- External MCP image fixture: symptom "the file does not read as png"; cause the
  fixture held only the 8-byte PNG signature, which the bound-image decoder
  (1599c1b63) correctly refuses; fix site the fixture (`external.rs::REMOTE_IMAGE`,
  valid 1×1 PNG). Diagnostician concurred.
- `code_mode_preserves_authority_and_records` stack overflow: pre-existing at
  cafe5cedc; cause hosted tool calls from `code.run` awaited inline on the MCP →
  agent → sandbox worker stack, with DataFusion planning exhausting 2 MiB in
  debug. Fixed by cherry-picking 1342bea7a (TASK-005 branch) as c47db3714, extended
  so the model path (`invoke_content`) also spawns each call on its own tracked task.
- `pg_openapi_contract::verification_tool_records_match_served_contract` and
  `..._publishes_fourteen_typed_operations_and_the_local_upload`: symptom field-set
  mismatch (`mcp_card`) and "a recorded tool is one built-in"; cause 6924da3d69
  added `mcp_card` and made `tool` a built-in-or-external `ToolId`, and the
  served-contract assertions still pinned the older shape; fix site the
  assertions, now pinning both `ToolId` arms (built-in enum, external
  `mcp_card_uid` + `tool`) and the `mcp_card` field (4451fa598). C9.
- Python FS judges (`test_a_judge_cites_*`, `test_an_extracted_page_is_cited_as_the_original_page`):
  symptom step inconclusive with `WYRD_GATEWAY_502_UPSTREAM_UNAVAILABLE`; evidence mock
  traceback `KeyError: 'image'` at `conftest.py::judge_turn`; cause the `opened`
  fallback indexed `content["image"]` before testing for it, so any `fs.search`/`fs.read`
  result crashed the mock; fix site the fixture expression. Found independently by
  the fixture-conversion agent.
- Python `mcp_frameworks` readers expected `WYRD_PERMISSION_403_DENIED_RBAC` from a direct
  `verification.execute` call; under REQ-030 that name is no longer a tool, so the
  readers now reach it through `wyrd.write` and assert the facade's
  `operation_unavailable` message (same limitation as scenario 2).
- TS `benchmark heap capture holds real conversion work` (zero V8 heap samples):
  the test checked the capacity harness's profiling driver, not SDK behavior.
  At the maintainer's direction both capacity-driver tests were deleted from the
  TS (ab6b59d9b) and Python (b1689e941) SDK journeys; the drivers stay, used by
  `wyrd-testing` capacity runs.

## Focused verification

Existing environment-owning runners: mise run test:bifrost:journey:mcp for public
MCP; mise run test:bifrost:journey:server for real hosted server journeys;
mise run test:vala for the Vala session/recording seam; mise run test:skald for
request/provider fixtures; mise run test:cli:journey for changed proxy consumers.
They identify owners and setup, not a requirement to run every whole family.
Use focused affected selections with the existing repository-managed lifecycle;
record exact commands for every existing/new test named during implementation.
No invented selectors or routine baseline suites. Reuse passing unchanged proof.

Apply fmt/lints, dependency/tenant-isolation checks, codegen:check and docs:check
for touched owners and contracts. Do not repeat language/UI suites for unchanged
domain behavior or widen to gate merely because this task spans adapters.
Integrated change review owns full shipped-surface journeys. No code/runtime
verification is claimed by this planning handoff.
