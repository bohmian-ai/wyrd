# Client-side and Wyrd-side local workflow

This describes the agreed behavior in [the finalized design](notes.md), researched
and agreed on 2026-12-11. Harness install/transport facts are sourced in [Research](research.md).
ACP support in Wyrd and its example configuration below are not implemented yet.

Here client side means the developer's coding environment calling Wyrd. In ACP
protocol terminology, Rust Wyrd is the ACP client and the harness adapter is the
ACP agent/server. These are different uses of the word client.

```mermaid
sequenceDiagram
    participant Dev as Existing coding harness
    participant W as Local Rust wyrd-server
    participant A as Configured ACP harness executable
    Dev->>W: verify or submit through MCP, skill, hook or SDK
    Note over W: Resolve exact Verifier, Agent, Prompt and evidence
    W->>A: Start stdio connection; initialize; session/new(cwd)
    A-->>W: Capabilities and advertised configuration
    W->>A: Set supported model/effort; session/prompt(task)
    A-->>W: Stream response/tool events; final stop reason
    Note over W: Validate answer; aggregate and record normally
    W-->>Dev: Direct result, or execution ID then later result
```

For submit, the execution ID is returned at admission before later ACP work; the
last diagram message is abbreviated to show the common execution flow. No third
Wyrd worker, manual local listener or server-to-local-runner callback exists.

## Client side: one-time setup

### Install the harness's ACP entry point

Keep using the normal interactive harness. Install its ACP entry point, complete
native authentication for the runtime that entry point uses, and make it executable
on the same machine/account as local Wyrd.

| Harness | Actual setup | Command Wyrd will launch |
|---|---|---|
| Claude | Install @agentclientprotocol/claude-agent-acp via npm or a released standalone archive; complete Claude login for the selected bundled/installed runtime. | claude-agent-acp |
| Codex | Install @agentclientprotocol/codex-acp; configure its native account/API-key auth. The package includes a compatible Codex dependency. | codex-acp |
| Antigravity | Install the CLI; authenticate interactively or with agy acp --login. | agy, args [acp] |
| Hermes | Install Hermes with its documented ACP dependencies; configure provider credentials through native setup. | hermes, args [acp] |
| Custom | Install any compatible ACP agent executable and configure its native authentication. | The user's explicit command and args |

For example, npm installations documented by the package names are:

```sh
npm install -g @agentclientprotocol/claude-agent-acp
npm install -g @agentclientprotocol/codex-acp
```

Choose the harnesses needed; Wyrd does not install packages automatically. The
Claude npm adapter needs Node >=22; a standalone distribution is another option.
Adapter selection of an already installed interactive binary is explicit
(CLAUDE_CODE_EXECUTABLE for Claude, CODEX_PATH for Codex). Do not assume identical
versions merely because the interactive harness is already installed.

The developer does not need to start a listening ACP HTTP server. For these
commands, Wyrd starts the ACP executable as standard stdio connection setup.
The executable is the chosen harness/adapter, not another Wyrd runner service.

### Configure the local Wyrd host

Add the named command and checkout to trusted server configuration. Proposed
example section:

```toml
[verification.acp]
max_concurrent_sessions = 2

[verification.acp.harnesses.claude]
command = "/absolute/path/to/claude-agent-acp"
args = []
cwd = "/absolute/path/to/project"
```

The profile also binds the local tenant/principal. Local setup should resolve
that binding from the developer's existing authenticated Wyrd setup. It is not
provided by Agent YAML or an untrusted execution request. The server's existing
TOML discovery uses WYRD_CONFIG_PATH or the standard server.toml locations;
implementation extends that owner and the local-init projection of it.

Start local Wyrd normally as the user whose harness configuration and checkout
should be used. Wyrd verifies configuration without asking an HTTP call to perform
an interactive provider login. No user-facing worker ID, claim loop or relay is
needed. Paths and login are those visible to the Wyrd process, including when it
is deliberately run in a container.

### Author and declare normal Wyrd Cards

Write the Prompt as usual. It holds provider/model, instructions, input variables,
settings and response format. The intended portable fragment is:

```yaml
# Proposed ACP-compatible authoring after the Prompt preparation change.
provider: anthropic
model: <advertised-model-id>
settings:
  reasoning_effort: high
response_format: verdict
```

Current Wyrd eagerly compiles that provider and rejects portable Anthropic effort.
The design includes the required preparation/validation change; this fragment is
not represented as already supported in the current build.

The Agent references its normal pinned Prompt and selects the local name:

```yaml
# Proposed Agent spec fragment.
prompt: {kind: Prompt, name: review-instructions, version: 1.0.0}
execution_route:
  kind: external_harness
  harness: claude
```

The Verifier uses ordinary Agent actions/checks. Declare these Cards normally.
No ACP-specific Verifier kind, provider deployment, executable path in a Card or
separate local copy of the Verifier is needed. Invocation route overrides remain
available, subject to the actual selected harness's model/settings support.

### Connect the desired invocations and observation

Connect the existing Wyrd MCP surface to the coding harness. A skill can instruct
the coding agent to invoke an exact Verifier. Native tool/stop hooks use thin Wyrd
helpers around the same verify/submit SDK operations; each host's actual event and
feedback format is respected.

The user chooses direct versus submit and report-only versus blocking behavior.
Report-only is the recommended first connection. Configure native telemetry or
permitted hook observations if the interactive coding session should be observed;
MCP installation alone does not reveal its entire conversation/model trace.

## Client side: everyday use

The developer codes in the existing interactive session. A skill/MCP call or
configured hook supplies the Verifier's declared inputs: for example the task,
selected diff/files, tool result, tests or authorized trace references. Only
selected evidence is acquired/pinned; there is no implicit whole-repository upload.

A direct tool/stop hook waits for a normal structured verification result and
translates it into the host's supported feedback/continue decision. A submitted
review returns an execution ID and allows the coding session to continue.
An accepted submit receipt cannot satisfy a synchronous blocking check.

The interactive harness can differ from the judge harness: Claude Code may invoke
a Verifier whose Agent selects Codex. The judge Prompt/override must request a
model that selected harness actually advertises. No cross-product model substitute
is inferred automatically.

## Wyrd side: what happens for each invocation

1. **Admit normally.** Existing HTTP/MCP verification handlers authenticate the
   caller and resolve exact Verifier/subject identities and evidence. Direct owns
   the live request deadline; submit uses the existing durable execution queue.
2. **Prepare the Agent.** Apply route overrides, resolve its pinned Prompt and
   verify permission to use the local profile. Render portable task/media and the
   exact narrowed response/citation schema through shared Wyrd preparation.
3. **Connect using Rust ACP.** The internal client uses the official Rust SDK,
   acquires a bounded session slot, starts the configured executable with pipes
   and a deliberate environment, negotiates stable v1 and creates a fresh session
   in the fixed cwd. There is no separate Wyrd executable in this path.
4. **Apply advertised settings.** Select exact model, refresh options, then apply
   effort and supported explicit controls. Unknown/unsupported values fail clearly.
   The harness's ACP implementation performs its native runtime translation.
5. **Run the task.** Send standard ACP content. Native tools/skills/auth remain
   harness-owned. A scoped in-process Wyrd MCP surface is supplied only when the
   Agent explicitly needs Wyrd tools. Unexpected interactive permission requests
   produce an actionable permission-required error rather than automatic approval.
6. **Consume events and validate.** Stream permitted observations while servicing
   callbacks. Decode the final candidate using Wyrd's schema and existing citation
   policy. An ACP stop reason alone is not a judgment. A bounded correction can
   occur within the same invocation deadline.
7. **Settle and record.** Existing engine aggregation, result/custom-data/report
   handling and Bifrost retention apply. Details identify external execution and
   requested versus harness-reported settings. Then close/cancel the session and
   clean up its owned connection/process.

A fresh judge session does not overwrite the interactive conversation or settings.
Its own Wyrd tool/stop hooks are marked to avoid recursively starting the same
verification. Native safety hooks remain active and permitted judge observations
can still be recorded.

## Results and lifecycle

| Situation | What the developer observes |
|---|---|
| Direct completed | Normal immediate VerificationResult; retained details become visible through existing eventual recording. |
| Submitted | Execution ID immediately; status/wait/details provide the normal result later. The coding client may disconnect while local Wyrd continues. |
| Missing adapter/profile/login | Actionable setup error; no silently selected provider or model. |
| Explicit setting unsupported | Capability/configuration error before prompting. |
| Invalid answer or required citations invalid | Existing inconclusive/invocation-error behavior; not an invented authored failure. |
| Direct deadline/disconnect | New judge work stops; no background submit fallback or direct resume. |
| Queued lease loss/server restart | Existing fenced recovery/retry rules; settled output is reused and interrupted work is retried only when permitted. |
| Source trace not yet visible | Direct trace checks remain inconclusive; immediate event/file evidence or existing submitted deferral handles the intended workflow. |

Inspect the source event/session, Wyrd execution and ACP judge separately through
existing results/telemetry surfaces. Preserve trace parent/link relationships;
unknown tokens, unreported internal model calls and uncaptured content remain
unknown. A local checkout path is not automatically authoritative citable evidence.

## What implementation adds

The implementation adds typed Agent route/provenance support, portable Prompt
preparation, trusted server ACP configuration, one internal Rust ACP client,
existing direct/queued executor integration, scoped tools where selected, and
normal SDK/MCP/hook/telemetry projections. It does not add a Wyrd runner product,
worker queue, manual daemon or presumed network ACP endpoint.
