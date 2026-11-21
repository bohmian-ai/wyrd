---
id: TASK-002
kind: implementation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 6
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
2. **Select and pin external tools** (REQ-010, REQ-013). Use TASK-001's runtime
   registration in the same real journey; select by name with no version, then
   activate another version/add an upstream tool during the invocation. Existing
   calls/recovery retain the first exact identity and definitions; a new invocation
   sees the eligible update. Explicit version stays exact. Exercise optional exact
   name narrowing and union with tool_names: duplicates collapse, qualified name
   collisions fail. Tier 1 SDK/hosted/MCP and round-trip authoring tests; no copied
   remote schema fixture may replace registered discovery.
3. **Carry media through the real loop** (REQ-013). The registered remote tool
   returns text, structured cells and an image; an internal bound tool returns
   equivalent content. Controlled provider requests must contain the real image
   representation and cells linked to their tool call, including journal/session
   continuation. JSON metadata/base64 fields alone fail the assertion. Cover each
   existing adapter's supported native representation; unsupported JSON-only bridges
   report a limitation. Tier 2 provider protocol fixtures plus a Tier 1 hosted loop.
   This establishes delivery, not visual reasoning.
4. **Selection cannot grant authority** (REQ-010, REQ-013; security authority).
   With readable catalog metadata but denied source/tool access, actual invocation
   refuses without returning source content. Revocation/unavailability remains
   enforceable after binding. Workspace/fs/code/publish tools bind only the accepted
   invocation; foreign paths/claimed execution IDs fail. Exercise existing tool
   allowances and audit at their owners; no cached authorization bypass.
   Tier 1 two-principal/two-invocation journeys and focused Tier 2 negative tests.
5. **Measure local overhead** (REQ-013). Use existing verification profiling with
   deterministic model fixtures to compare representative bound internal reads to
   the existing local path. Report CPU/allocations/latency and backend waits; traces
   establish no self-HTTP, per-call connection/runtime or discovery. This is a
   measurement, not a numerical performance gate or a new benchmark framework.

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
