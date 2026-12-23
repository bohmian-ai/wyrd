# ACP setup and Wyrd integration evidence

Researched 2026-12-11. Evidence consists of current primary documentation/source
and repository inspection. No packages were installed, credentials exercised,
processes launched or real harness compatibility tested. Upstream main-branch
facts must be checked against the released versions chosen for implementation.
This replaces the earlier runner/claim-system proposal; that topology was not
required by the confirmed local workflow.

## What ACP actually provides

| Fact | Primary evidence | Consequence |
|---|---|---|
| ACP v1's defined transport is stdio; the client launches the agent and exchanges newline-delimited JSON-RPC. HTTP remote transport remains under specification; custom transports are possible. | [ACP transports](https://agentclientprotocol.com/protocol/v1/transports) | Configure a command/args for these harnesses. Do not invent a listening port or an extra Wyrd relay. |
| Initialization negotiates protocol and capabilities; omitted features are unsupported. | [Initialization](https://agentclientprotocol.com/protocol/v1/initialization) | Start with stable v1 and advertise only implemented services. |
| Session creation supplies cwd and MCP servers; close/system-prompt/other optional features need capability checks. | [Session setup](https://agentclientprotocol.com/protocol/v1/session-setup) | A fresh judge has separate context and a declared host cwd; no implicit adoption of the active coding conversation. |
| Session config exposes advertised IDs, values/current selections, optional semantic categories and complete updated options on change. | [Configuration](https://agentclientprotocol.com/protocol/v1/session-config-options) | Generic discovery/exact selection first; optional aliases for gaps. Model changes can alter effort availability. ACP does not mandate a universal inference-parameter object. |
| Response and tool messages stream through session updates; v1 prompt response reports a stop reason. Permission requests are bidirectional. | [Prompt turns](https://agentclientprotocol.com/protocol/v1/prompt-turn) | Drive callbacks while awaiting output. end_turn is not a Wyrd Verdict. No unconditional approval. |
| An official Rust client SDK exists, with process support, stable v1 and preview v2 APIs. | [Rust library](https://agentclientprotocol.com/libraries/rust), [API](https://docs.rs/agent-client-protocol/latest/agent_client_protocol/), [Cargo features](https://github.com/agentclientprotocol/rust-sdk/blob/main/src/agent-client-protocol/Cargo.toml) | Wyrd can implement the client in Rust on its existing runtime. No JavaScript Wyrd service is needed. |

The inspected Rust SDK release/main metadata is 5.8.0. Its process feature is an
optional transport dependency; v2 and MCP-over-ACP are separate unstable features.
Pin a compatible release after checking workspace dependencies/MSRV and use only
features earned by the selected transport. SDK HTTP/WebSocket packages existing
does not prove any particular harness command exposes an attachable listener.

## Actual local harness setup

### Claude

- Package: `@agentclientprotocol/claude-agent-acp`; executable:
  `claude-agent-acp`. The npm package requires Node >=22. Released native archives
  are also provided; they contain the adapter and a Claude executable.
- An existing installed Claude binary is selected explicitly with
  CLAUDE_CODE_EXECUTABLE, subject to the adapter's documented version requirement.
  Installing an adapter does not automatically mean it uses the interactive
  executable found first on PATH.
- Its launch implementation reads stdin/writes stdout. Its authentication source
  advertises native local login methods, including subscription/Console login.
  Wyrd should require completed native authentication instead of inventing login.
- Source has an effort option ID `effort`, illustrating why the semantic category
  thought_level must not be mistaken for a universal configId.

Sources: [README/setup](https://github.com/agentclientprotocol/claude-agent-acp),
[package manifest](https://github.com/agentclientprotocol/claude-agent-acp/blob/main/package.json),
[stdio implementation](https://github.com/agentclientprotocol/claude-agent-acp/blob/main/src/serve.ts),
[auth methods](https://github.com/agentclientprotocol/claude-agent-acp/blob/main/src/auth-methods.ts),
[config IDs](https://github.com/agentclientprotocol/claude-agent-acp/blob/main/src/session-config-ids.ts).

### Codex

- Use `@agentclientprotocol/codex-acp`, not the old package namespace. Its documented
  global install is npm install -g @agentclientprotocol/codex-acp, followed by
  codex-acp --version. The command is codex-acp.
- It is a stdio ACP agent and starts a Codex App Server internally. The npm package
  includes a compatible Codex dependency; CODEX_PATH explicitly selects another.
- Auth methods include ChatGPT and API-key flows. Model/options come from its
  session contract, including model-dependent reasoning options. The adapter can
  itself fall back to a model default when saved effort becomes invalid; Wyrd
  must verify returned configuration when it requested an exact value.

Sources: [current README](https://github.com/agentclientprotocol/codex-acp),
[session options](https://github.com/agentclientprotocol/codex-acp/blob/main/docs/session-options.md).

### Antigravity

The official guide documents `agy acp` over stdin/stdout, using cached credentials
from interactive agy or `agy acp --login`. Clients configure command agy and args
[acp] with the project cwd. ACP is a supported CLI mode; installing only an IDE
application does not establish CLI readiness.

Source: [official ACP setup](https://antigravity.google/docs/ide/extensions/acp/).

### Hermes

The official guide documents ACP dependencies and `hermes acp` / `hermes-acp`.
Configure provider credentials through native Hermes setup. Its ACP toolset is
curated and can differ from other Hermes surfaces; skills/tools/configuration
remain harness-owned. This is source evidence, not proof that every enabled tool
or credential works in an arbitrary Wyrd-launched environment.

Source: [official ACP setup](https://hermesagent.com/docs/user-guide/features/acp).

## Current Wyrd owners and necessary changes

| Inspected owner | Current behavior | Proposed use/change |
|---|---|---|
| [architecture: Prompt/Agent](../../../../architecture/wyrd-design.md#prompt) | Prompt provider selects protocol; Agent owns prompt, route, tools and run configuration. Hosted calls require gateway. | Add explicit external route; keep normal authoring and record the authority revision. |
| [ExecutionRoute](../../../../crates/wyrd-spec/src/card/agent.rs) | Native and WyrdGateway only. | Add validated named external harness; retain whole-route overrides. |
| [VerificationRequest/results](../../../../crates/wyrd-spec/src/verification/execution.rs) | Shared direct/enqueue request; per-block route overrides; Agent provenance already holds exact refs/effective route. | Extend this owner, not a second request/result API or provenance store. |
| [AuthoredPrompt](../../../../crates/skald/skald-spec/src/authoring.rs) | Eager provider compilation; portable reasoning_effort allowed only for Chat Completions; Anthropic/Google reject it. | Factor portable task validation/preparation from destination lowering; keep authored identity and explicit support checks. |
| [AgentExecutor](../../../../crates/vala/vala-verify/src/blocks/agent.rs) | Resolves Cards, routes, binds placeholders/media, narrows schemas, opens tools and runs Skald. Actions/checks interpret outputs separately; shared citation validation exists. | Reuse preparation/interpretation and insert a whole-Agent ACP invocation before the Skald loop. |
| [HostedBlocks](../../../../crates/wyrd/wyrd-server/src/verification/hosted/blocks.rs) | Common direct/queued execution assembly with caller-bound tools/evidence, gateway, schemas and journal/session recording. | Assemble one internal server ACP client and lend a narrow callback/executor boundary into Vala. |
| [Server configuration](../../../../crates/wyrd/wyrd-server/src/config.rs) | Typed WyrdServerConfig has verification config; strict TOML plus environment loading. | Add trusted host launch profiles here; make local init project the same config. |
| [Direct execution](../../../../crates/wyrd/wyrd-server/src/components/verification/service.rs) | run_direct owns an execution ID, arrival-based timeout, admission, engine and result staging. | Await ACP inside this request lifetime; no enqueue impersonation or resume. |
| [Queued runner](../../../../crates/wyrd/wyrd-server/src/verification/runner.rs) | Existing accepted execution/state and token-fenced recovery/settlement. | Invoke ACP through shared HostedBlocks and existing cancellation. No new child-job queue. |
| [Hosted session/journal](../../../../crates/wyrd/wyrd-server/src/verification/hosted/session.rs) | SessionMemory uses RunState; Journal emits structured events. | Reuse suitable recording owners; do not reinterpret an opaque ACP conversation as a persisted Skald continuation. |
| [Trace propagation](../../../../crates/shared/wyrd-client/src/transport/trace.rs) and [trace authority](../../../../architecture/wyrd-design.md#trace-context--w3c-traceparent-and-tracestate) | Direct joins caller trace; queued work links to enqueue context. | Preserve parent/link behavior for external invocation observations. |
| [Security posture](../../../../architecture/wyrd-security-posture.md) | Accepted authority is a frozen ceiling; SYSTEM never adds subject authority. | Bind local profile use to configured tenant/principal as well as ordinary permissions; scope any MCP capability to the invocation. |

Current optional citation behavior remains normative: an uncited result is not
inherently invalid. Required citations and malformed output retain existing
inconclusive/error behavior. Exact native tool effects/usage and local repository
state are not automatically pinned evidence.

## Hooks and existing-session observation

ACP is the Wyrd-to-judge execution protocol. It is not the protocol by which an
already-running interactive session magically exports all its behavior.

- [Claude hooks](https://code.claude.com/docs/en/hooks) document event-dependent
  inputs and feedback decisions; [native monitoring](https://code.claude.com/docs/en/monitoring-usage)
  documents available telemetry export. These need explicit configuration and
  capture rules.
- [Antigravity hooks](https://antigravity.google/docs/hooks/) differ by App/CLI/IDE.
- The Wyrd hook integration should normalize supported events and call normal
  verification, not infer a universal stop JSON or CLI exit convention. Exact
  event support for every named surface needs a versioned acceptance test.

Do not suppress native safety hooks while preventing recursive Wyrd verification
from judge-origin events. Immediate hook checks can use captured event/file inputs;
existing eventual trace visibility and direct/submit semantics must stay explicit.

## Limits of this evidence

No real compatibility test proves settings/skills/tools/login parity for all
harnesses, cancellation of every nested process, full transcript coverage or every
supported platform. These are focused acceptance exercises for implementation.
No network transport was demonstrated for the named launch commands. No existing
Wyrd config syntax in the design is claimed shipped. Architecture edits and spec
approval remain subsequent work.
