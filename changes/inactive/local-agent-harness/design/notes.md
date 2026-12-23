# Local ACP-backed Agent execution

Status: finalized

Finalized: 2026-12-11, following the maintainer's agreement to the researched
local workflow and Wyrd-side implementation approach. Earlier runner, claim-table
and callback proposals are superseded. Finalization settles the design for
$wyrd-spec; it is not specification approval or implementation authorization.
No production implementation, architecture authority change, installation,
authentication or live harness test has been performed.

## Problem

A developer already uses Claude Code, Codex, Antigravity, Hermes or another local
coding harness. They want normal Wyrd Verifiers to execute Agent checks/actions
through that harness, using its tools, skills, checkout and local authentication.
They invoke Wyrd from normal SDK/CLI, skills, MCP or tool/stop hooks, and inspect
verification results and available telemetry through Wyrd.

## Desired outcome

Confirmed direction:

- Local development is the target workflow.
- The developer authors normal Prompts, Agents and Verifiers. The Prompt supplies
  model/settings/instructions/output contract; the Agent selects a named ACP
  execution route. Both direct verification and submitted execution work.
- Rust Wyrd owns one internal ACP client. Each harness's ACP implementation owns
  translation into its own runtime. No per-harness Wyrd execution implementation.
- There are two user-facing products: the developer's harness and local Wyrd.
  No separate Wyrd runner, worker registration, claim endpoint or callback queue.
- Wyrd keeps exact identities, judgment, validation, evidence and recording.
  Harness-reported behavior remains distinguishable from server-observed behavior.

[The client-side and Wyrd-side journey](local-workflow.md) explains the proposed
experience. [Research](research.md) distinguishes actual protocol/setup facts,
current repository seams and untested compatibility claims.

## Constraints and non-goals

No MCP sampling, arbitrary command supplied by a Card/request, silent model
fallback, unrestricted server-secret inheritance, or claim of complete telemetry
from the interactive coding session. Wyrd remains Rust; a selected third-party
adapter may have its own Node/Python/native runtime requirements.

Standard ACP stdio requires its client to launch the configured agent executable.
The agreed local design lets the internal Rust ACP client own that connection
lifecycle. This revises the original no-server-subprocess proposal; it does not
introduce a separate Wyrd service. See Standards conflicts below.

This is a same-machine setup: the Wyrd process must be able to execute the configured
adapter and access the intended checkout and harness configuration. Docker does
not automatically supply host binaries, host login or host paths. Remote-host
connectivity, network ACP hosting and distributed worker routing are outside the
initial scope. The SDK supporting a network transport does not prove that a named
harness exposes it. Production governance and fleet scheduling are not expanded.

## Agreed implementation

### 1. Real ACP setup

Current ACP v1 standardizes bidirectional JSON-RPC over stdio. The client launches
the agent executable, writes its stdin and reads its stdout. The word server names
the protocol role; the common executable is not a manually started HTTP listener.

For Claude, install `@agentclientprotocol/claude-agent-acp` or its released native
executable. It exposes the `claude-agent-acp` command. Authenticate its selected
Claude runtime using the documented local login. The native distribution bundles
a Claude executable; choosing an already installed Claude binary is an explicit
adapter setting, not an assumption. A cached login/configuration is usable only
when Wyrd runs with access to that same local user environment.

Codex has `@agentclientprotocol/codex-acp` and `codex-acp`; the current package
includes a compatible Codex dependency. Antigravity documents native `agy acp`.
Hermes documents `hermes acp` after its ACP dependencies are installed. All are
launch presets for the same ACP client, not different execution backends in Wyrd.
Commands/authentication prerequisites and original sources are in Research.

### 2. Configure named local launch profiles on the Wyrd host

Current server TOML discovery is WYRD_CONFIG_PATH, then /etc/wyrd/server.toml,
then ~/.config/wyrd/server.toml. The proposed section belongs to that server
configuration, not the SDK-only config.toml file.

Extend existing server verification configuration with a typed
`verification.acp` owner. Profiles are trusted local operator configuration;
registration over tenant Card APIs never creates or edits executables. Proposed
shape, not an existing configuration feature:

```toml
[verification.acp]
max_concurrent_sessions = 2

[verification.acp.harnesses.claude]
command = "/absolute/path/to/claude-agent-acp"
args = []
cwd = "/absolute/path/to/project"
```

Each profile also binds an exact local tenant and principal; local setup resolves
those identities from the existing authenticated developer configuration rather
than asking the developer to copy them into every request. Store non-secret IDs
in trusted configuration, never trust caller-supplied principal/tenant fields.
Normal Verifier run/read and downstream permissions remain necessary. Restricting
the profile prevents another authenticated tenant/user from invoking this person's
cached provider login, skills and files merely by naming `claude`.

Use one exact cwd per named profile initially. It is an absolute host path fixed
at setup, not an arbitrary path in an execution request. Another checkout can
have another explicitly configured profile. There is no ambient cwd inference,
latest-runner selection or remote process path resolution.

Existing `wyrd init` can project this non-secret setup into the actual server
configuration it launches. Plain `wyrd-server` loads the same typed configuration
through WyrdServerConfig. Do not put executable launch definitions in checked-out
`wyrd.toml`, or rely on a server implicitly reading SDK user configuration. Exact
setup-command spelling and diagnostics are implementation-owned; profile format,
authority and host/path behavior are part of the contract.

Construct a deliberate environment: required portable process/home/config basics
and explicit harness environment inputs, excluding database URLs, KMS material,
Wyrd authentication credentials and server gateway credentials. Pass native harness
credentials only through its normal approved local credential mechanism. Never
include secrets in argv, prompt text, errors or logs. Same-user file/keychain access
is still possible; environment filtering is not OS confinement.

### 3. Keep Prompt authoring and Agent execution selection distinct

Extend ExecutionRoute with `ExternalHarness { harness, model?, effort? }` using a
validated HarnessName. Optional model/effort overrides, if supplied, use canonical
Wyrd selections. Normal authoring uses the Prompt and a route that names only the
harness:

```yaml
# Agent spec fragment, proposed extension.
prompt: {kind: Prompt, name: review-instructions, version: 1.0.0}
execution_route:
  kind: external_harness
  harness: claude
```

The Prompt retains provider/model, instructions/messages, settings and response
format. In existing Wyrd vocabulary Claude's provider family is `anthropic`;
`claude` above is the local execution profile. ACP does not reinterpret a custom
Prompt provider string as a launch command.

Default settings come from the exact pinned Prompt. Explicit route model/effort
overrides take precedence for one invocation, without changing Cards or concurrent
work. An absent optional effort keeps the fresh harness default. The currently
required Prompt model is never silently ignored. Whole-route replacement through
VerificationRequest.execution_route_overrides remains available.

Use one generic ACP option-selection flow. Discover advertised configOptions;
select exact model values, refresh the complete returned options, then select
canonical effort and other explicitly authored controls. ACP's optional `model`
and `thought_level` categories aid discovery, but are not mandatory option IDs.
Where discovery is insufficient, a profile may explicitly identify an option/value
alias. No fuzzy model selection, ordinal effort guesses or required mapping table
for every supported harness. Auth/backends remain harness-owned; do not silently
switch provider accounts to satisfy a model label.

Temperature, token limits and other generation controls are supported only when
an advertised, semantics-preserving mapping exists. Reject an explicit unsupported
setting before prompting. Record canonical requested values and actual option/value
IDs plus returned configuration. A harness report is not proof of its internal
model computation or tool policy.

### 4. Factor the actual Prompt preparation seam

Current AuthoredPrompt.compile eagerly lowers portable content into a provider
request. PortableSettings.reasoning_effort is currently Chat-Completions-only;
Anthropic and Google lowering reject it. A CLI argument mapper would never fix a
Prompt that fails before execution.

Factor canonical portable validation, placeholder/media discovery,
rendering and response-schema preparation at the existing Skald Prompt owner.
Agent execution then chooses provider lowering for native/gateway calls or ACP
content preparation for the external route. Keep one shared validator for canonical
ranges, shapes, placeholders and schemas. Preserve exact authored hashing, registry
storage, hydration and read-only variable status.

This intentionally distinguishes valid portable authoring from support at a
particular executable destination. Native-body Prompts retain native validation
and are initially unsupported through ACP, as are native verdict_transform calls.
Gateway/native destination refusal must still happen before a model call; document
any changed standalone Prompt refusal timing in the owning architecture.

Both Action::Agent and Check::Agent reuse preparation and result interpretation.
AgentExecutor resolves Cards, applies routes, binds actual inputs/evidence and
narrows citation slots. Branch to the ACP invocation before creating/running a
Skald tool loop, then return the same text/structured-output and provenance
information to existing action/check handlers. Do not implement a second Verifier.

### 5. Implement one Rust-owned ACP lifecycle

Add a concrete AcpClient owner under the server verification/hosted
runtime, assembled by HostedBlocks. It holds validated profiles, a bounded session
permit pool and shutdown state. Use the maintainer-suggested official
[agentclientprotocol/rust-sdk](https://github.com/agentclientprotocol/rust-sdk),
package agent-client-protocol, with stable v1 APIs and only the process/transport
features needed. The current SDK is
Tokio-based; reuse Wyrd's runtime, not a private runtime or a JavaScript service.
Pin a compatible released version during implementation.

Vala cannot depend upward on wyrd-server. Reuse existing block-executor seams or
a standard async callback for the whole-Agent external invocation; do not create
a single-implementation trait or new provider plugin framework. ACP process IO
and host configuration stay server-side. Shared prepared-task/result data and
pure response validation stay at their existing owners.

Per invocation:

1. Resolve/authorize the exact named profile and acquire capacity within the
   existing request/block/execution deadline. Missing profile or startup failure
   is actionable; there is no unclaimed-step timer because no handoff queue exists.
2. Start the configured executable with pipes and the deliberate environment;
   initialize ACP v1 and inspect advertised capabilities/authentication state.
   Require login completed through the local harness setup; do not run an OAuth
   login or prompt for terminal input inside an HTTP verification request.
3. Create a fresh session with the configured cwd and any required scoped MCP
   tools. Native tools/skills/configuration come from the selected harness.
4. Apply/verify supported requested settings. Use session/new's configuration
   options; optional preview methods are not required for compatibility.
5. Deliver rendered messages/media and exact output schema instructions through
   standard ACP content. Preserve authored task order and record instruction
   delivery mode; optional systemPrompt support must be negotiated. A fallback
   task transcript must not be claimed as native system-role equivalence.
6. Drive the connection while waiting: consume session/update responses and tool
   observations, service supported permission/tool callbacks and race cancellation.
   Do not await a final response while leaving inbound callbacks unserviced.
7. Assemble only the final answer for Wyrd validation. In ACP v1 the prompt reply
   contains a stop reason, not the Verdict. An end_turn is an answer candidate;
   refusal, truncation and cancellation do not establish a judgment.
8. Apply shared schema/citation validation. Allow at most one external
   correction turn under the same deadline. This does not count the harness's
   unknown internal model/tool iterations as Skald iterations.
9. Settle the existing engine output and provenance, close the session when
   supported, close the connection, and terminate/reap the directly owned child
   if necessary. Adapters own their nested-process cleanup. Do not promise arbitrary
   native background tools stop merely because a direct child exits.

Use one fresh process/session per invocation initially to keep context/configuration
separate. Independent checks can run concurrently within the shared session limit.
Process pooling and persistent ACP conversation recovery are not needed here.

### 6. Direct and submitted execution remain existing Wyrd modes

Both modes build through HostedBlocks and use the same ACP invocation owner.
Direct verify waits within its live request/deadline and returns a normal result.
Submit persists a normal execution and returns its ID; the existing Rust queue
worker later invokes ACP and records its result. Closing the submitting coding
session does not stop accepted work while local Wyrd remains running.

External routing alone does not set queue_only. Existing queue-only features
(approval, deferred inputs, publication tools, and other current reasons) retain
their restrictions. Do not replace direct with enqueue-and-wait.

Direct cancellation/disconnect/deadline stops new invocation work and does not
resume after restart. Queued lease loss/cancellation reaches the same cancellation
token, rejects late settlement and stops its child. Existing accepted-state recovery
reuses settled work; an interrupted external invocation starts a fresh attempt only
when existing retry rules permit it. Do not reload an opaque ACP conversation as
Wyrd checkpoint state or promise exactly-once native tool effects.

No new PostgreSQL handoff table, runner registration, claim/complete endpoint,
callback listener on the developer machine or polling round trip is needed. The
existing execution queue remains solely responsible for submitted work.

### 7. Tools and permissions

Native harness tools/skills are a principal purpose of this capability and work
without registering them as Wyrd tools. They remain externally controlled. Do not
claim AgentSpec.tool_names restricts the harness's entire native catalog.

Where the Agent explicitly selects Wyrd tools, preserve its selected catalog,
accepted authority, evidence-reference custody and server workspace/publication
semantics through the existing ToolSession owner. Expose an
invocation-scoped in-process MCP surface over a supported local transport and
supply its declaration via session/new.mcpServers. It contains exactly the existing
Wyrd search/describe/invoke controls for this invocation. A short-lived capability
grants only that surface; never give the harness a general Wyrd bearer. It adds no
subject authority and every underlying call retains normal permission/audit checks.
The capability expires with this invocation; direct calls cannot gain queued-only
publication behavior. Prefer stable MCP transport support; do not require preview
MCP-over-ACP for the base capability. Agents needing unsupported bridge transport
fail preflight; native-tool-only Agents do not need this bridge.

Do not advertise client filesystem or terminal execution unless implemented.
The named harnesses have native tools; a custom agent depending on host-provided
services must fail capability preflight rather than hang or get a false promise.

Initial verification execution is noninteractive. Use the user's preconfigured
native permission policy. If session/request_permission asks Wyrd for a decision
that was not already explicitly authorized, return cancellation/permission-required
and an actionable check error. Do not copy an ACP SDK approve-everything example.
An interactive approval UI is a distinct future behavior, not a hidden requirement
for local Agent checks.

### 8. Hooks, observation and provenance

Skills/MCP/hooks call ordinary Wyrd verification. Thin host-specific hook adapters
normalize actual event payloads, choose direct versus submit and translate returned
results into each host's documented feedback/stop decision. They never implement
judgment. Report-only is the initial setup default; blocking is an
explicit user selection. Inconclusive, timeout or unavailable is not a blocking
pass; an enqueue receipt is not a synchronous verdict.

Prevent judge tool/stop events and Wyrd helper operations from recursively invoking
the same verification workflow. Carry source/parent execution context in the child
setup and require Wyrd hook integrations to honor it; do not suppress unrelated
native safety hooks. Collect allowed judge telemetry even when re-entry is skipped.
Idempotence uses actual host event identity or a scoped local sequence, not a
permanent hash of tool arguments that would hide legitimate repeated work.

Record distinct source coding session, Wyrd execution and ACP judge session/attempt
identities. Reuse existing Wyrd telemetry/OTLP/journal/trace and Bifrost owners. Direct
calls continue available W3C context; queued work links to enqueue context. Safe
reported ACP events can become sourced observations; hidden model calls, missing
usage, private thinking and unreported native tool effects remain unknown.

Connecting Wyrd over MCP does not expose the interactive host's complete trace.
Observe that session through available native telemetry, permitted hook events
and selected inputs. Keep evidence capture policy and ordinary authorization.
For immediate direct hooks, captured event/file inputs avoid reliance on eventually
visible traces. Direct trace checks retain current inconclusive behavior while
traces have not landed; submit can use existing deferred-trace behavior.

Extend existing CallProvenance::Agent for external origin, profile/version, exact
Agent/Prompt/evidence refs, model/effort requested versus reported and the
authenticated execution subject/profile owner. There is no external worker claimant.
Store provenance for failed/inconclusive attempts too. Native-reported tool events
must not masquerade as Wyrd-observed ToolCallRecords. Preserve compact result shape,
custom Verdict data and code-review report handling. A local path is not automatically
pinned citable evidence; use existing evidence upload/Artifact interfaces.

## Evidence and rationale

Repository evidence and setup sources are in [Research](research.md). The main
existing seams are ExecutionRoute, AgentExecutor, AuthoredPrompt, HostedBlocks,
WyrdServerConfig.verification, VerificationControl/run_direct, the existing queued
runner, ToolSession, HostedJournal and existing result/Bifrost recording.

The official ACP Rust SDK already supplies stable v1 client and process support.
Known harness commands implement the same protocol. There is no demonstrated need
for a third Wyrd process, per-harness execution adapter or remote worker queue.
There is also no evidence that every portable setting is supported everywhere;
generic negotiation must preserve unsupported-setting failures.

## Decisions and alternatives

| Decision | Agreed disposition |
|---|---|
| User-facing architecture | Existing local harness plus local Rust Wyrd. One internal ACP client, no separate Wyrd runner. Confirmed user direction. |
| Actual transport | Stable ACP v1 stdio for the verified commands; Wyrd starts the trusted configured executable as connection setup. Agreed stdio connection lifecycle. |
| Agent/Prompt contract | Named ACP route on Agent; normal Prompt model/settings and exact task identity. Confirmed direction. |
| Direct/submit | Both through existing execution owners; no ACP-only queue restriction. Confirmed direction. |
| Settings | Generic advertised options first, optional explicit aliases for gaps, never silent substitution. Agreed; explicit route overrides take precedence over Prompt settings. |
| Configuration | Server-owned trusted launch profiles with fixed cwd and exact owner binding. Agreed. |
| Runtime | Concrete server ACP owner, bounded fresh sessions, official Rust SDK, no new Tokio runtime. Agreed. |
| Tools | Harness-native tools plus an optional scoped Wyrd MCP surface when selected. Agreed. |
| Recording | Existing evidence/results/telemetry owners, explicit reported versus observed provenance. Required preservation. |

The alternative of connecting to an already-listening ACP network service would
fit a harness that actually exposes a compatible transport. The standard commands
researched here use stdio; do not invent a port/listener or require an extra bridge
to make that alternative appear universal.

## Standards conflicts

The original proposal disallowed server-side harness launches. Stable stdio's
client-launch arrangement and the confirmed internal-server-client/no-runner
architecture require revising that proposed constraint. The maintainer agreed
to trusted local configured ACP launch, with explicit owner binding and environment
custody. This is the agreed disposition for the later specification and authority
update, not permission to implement or a claim of operating-system confinement.

Current architecture requires gateway execution for hosted Agents. Update its
Agent execution owner for this explicit local external boundary while retaining
native-route refusal and gateway behavior. Portable Prompt declaration/preparation
versus destination validation, external run-control limits, external provenance
and scoped MCP capability custody also require owner updates. Direct remains
request-bound and non-resumable. No architecture file has been edited.

## Implementation outline and observable proof

1. **Contract and Prompt preparation.** Extend route/provenance/errors and server
   configuration. Factor canonical portable preparation without changing authored
   identity, variable status or schema interpretation. Prove round trips,
   registration/hydration, route overrides, native/gateway refusal and exact output
   schemas. Native-body ACP refusals and unsupported controls must be actionable.
2. **Internal Rust ACP client.** Add the official SDK narrowly to server scope;
   implement launch/environment/callback/event/settings/cancellation/cleanup with
   fixture ACP executables. Prove exact cwd/settings, absent categories, model-
   dependent effort, unsupported values, auth-required, permissions, oversized
   output, stderr noise, truncated messages and no credential inheritance.
3. **Integrate the shared execution seam.** Wire HostedBlocks into both direct
   and submitted calls, reuse Vala response/citation interpretation and existing
   queue/checkpoint/result owners. Real-server proof must cover direct completion,
   timeout/disconnect, queued lease loss/restart, stale answers, concurrent checks,
   cross-owner profile denial, optional/required citations and custom/report output.
4. **Scoped Wyrd tools and telemetry.** Reuse ToolSession and in-process MCP/auth
   integration where declared; preserve producer/workspace/publish restrictions.
   Prove native-tool-only execution does not need the bridge, narrow capability
   expiry, sourced native events and correct direct-parent/queued-link recording.
5. **Developer entry points.** Extend local setup, SDK route types and normal
   MCP/skill/hook paths, including stop feedback and recursion guards. Keep
   executable paths/auth outside Cards. Prove connected journeys from real SDK,
   CLI and MCP surfaces to WyrdTestServer + repository Postgres + fixture ACP and
   retained results/details. Add real Python/Node boundary coverage where exposed.
6. **Installed harness compatibility.** With deliberately provisioned credentials,
   exercise released Claude/Codex adapters, Antigravity, Hermes and a custom ACP
   implementation. Record versions, native skill/tool availability, settings,
   permissions, cleanup and limitations. Source inspection is not this proof.

Use existing mise format/lint, codegen:check, check:deps, affected Wyrd/Vala/SDK
and local-dev journey lanes, with focused test selectors chosen after implementation.
There is no new handoff SQL read/API to budget. Any new MCP read gets the normal
explicit statement budget, StatementCapture at two sizes and indexed EXPLAIN proof
where it reads SQL. No benchmark or production experiment is authorized here.

## Open questions

No material design question remains open. Ordinary implementation choices include
private Rust helper/module names, the compatible released SDK pin, exact typed
configuration/error names and transport-buffer plumbing. Resolve them within the
agreed ownership, security, lifecycle and observable proof above. New behavior or
changed guarantees return to design/specification rather than being inferred.

## Handoff

The maintainer agreed the two-sided local workflow and implementation approach.
This finalized design, [the journey](local-workflow.md) and [research](research.md)
are ready for $wyrd-spec to record as a concise human-approved behavioral contract.
Preserve the shared direct/submit execution path, exact task/evidence identity,
server validation/recording and the explicit limits on external observation.

Architecture authority still needs the updates listed above. Actual compatibility
proof remains implementation work; documentation research is not a substitute.
Only design documents changed. Do not automatically create a spec or tasks,
implement code, install tools, authenticate a harness, stage or commit.
