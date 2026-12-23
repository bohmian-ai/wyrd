---
id: SPEC-local-agent-harness
revision: 1
status: approved
---

# Local ACP-backed Agent execution

## Problem and outcome

A developer already using a local coding harness wants Wyrd Agent checks and
steps to execute through that harness's tools, skills, checkout and native
provider authentication. Today server-controlled Agent execution requires the
Wyrd gateway. This change adds a named local ACP execution route to ordinary
Agents, preserving normal Prompt and Verifier authoring.

For example, a Claude Code stop hook invokes a direct Verifier. Local Rust Wyrd
prepares the pinned Agent/Prompt, uses its internal ACP client to run a fresh
Claude judge session, validates the answer and returns the ordinary result. The
same Verifier can be submitted for background execution or invoked from a skill,
MCP call, CLI or SDK. The existing interactive coding conversation stays separate.

The agreement is recorded in the [finalized design](design/notes.md), with the
[two-sided developer journey](design/local-workflow.md) and [research](design/research.md).
This revision records that agreement; approval is recorded below.

## Scope and approach

Rust wyrd-server implements the ACP client once using the official
[agentclientprotocol/rust-sdk](https://github.com/agentclientprotocol/rust-sdk).
The harness's ACP implementation owns its native runtime translation. Initial
transport is stable ACP v1 over stdio: Wyrd starts a trusted configured executable
and communicates through its pipes. This is standard connection setup, not another
Wyrd worker product or a manually started HTTP listener.

The same machine/account running local Wyrd must have the executable, its required
runtime, checkout and native login/configuration available. A container does not
automatically inherit its host's binaries, paths or credentials. Remote/network ACP
hosting, distributed worker routing, production governance, persistent ACP session
recovery and interactive permission UI are outside scope. No separate Wyrd runner,
registration/claim/complete API, handoff table, MCP sampling, per-harness execution
adapter or second Verifier engine is introduced.

The connected implementation flow is: ordinary request admission -> exact Card and
evidence resolution -> shared portable task/schema preparation -> named-profile
ACP invocation -> shared output/citation validation -> existing engine aggregation
and recording. It extends the current owners, rather than duplicating their
orchestration. Detailed research and private implementation suggestions stay in
the design.

## Required behavior

### Named Agent execution selection

**ACP-01.** Agent execution routes admit `external_harness` with a validated
`harness` name and optional canonical `model` and `effort` overrides. The name
selects a trusted local profile, never an executable from a Card/request. The
ordinary Agent still references its exact Prompt; the ordinary Verifier uses it
in Agent actions and checks. Existing per-block whole-route overrides replace the
route only for that invocation and do not mutate Cards, hashes or concurrent work.
Normal model/settings come from the pinned Prompt; explicit route overrides take
precedence. In particular, an omitted route effort uses Prompt-authored effort;
only omission from both places preserves the fresh harness default. The required
Prompt model is not silently ignored.

```yaml
# Agent spec fragment; this route is the new capability.
prompt: {kind: Prompt, name: review-instructions, version: 1.0.0}
execution_route:
  kind: external_harness
  harness: claude
```

Prompt.provider retains its current protocol-family meaning; for example,
`anthropic` is distinct from a local profile named `claude`.

### Portable task preparation

**ACP-02.** Portable Prompts are validated/prepared independently of provider-wire
lowering so an ACP invocation can use canonical model/settings, instructions,
ordered messages, bound inputs/media and the exact response schema without first
constructing a native provider API request. Canonical input/range/schema validation,
authored serialization/hashing, exact Prompt identity, hydration and derived
variable/media status remain intact. Native/gateway execution still performs its
own destination-support validation before a model call. Native provider-body
Prompts and native verdict_transform calls are initially refused on the ACP route.
Media and instruction delivery honor negotiated capabilities; any fallback to an
explicit task transcript is recorded and not represented as native system-role
execution.

### Trusted host setup

**ACP-03.** Server verification configuration owns named ACP profiles, each with
an explicit executable, argument list, absolute fixed cwd and exact tenant/principal
binding, plus a bounded process-wide concurrent-session limit. Cards/execution
requests cannot create or change those launch values or select an arbitrary cwd.
Wyrd's local setup projects the same typed server configuration; a directly started
server loads it through existing server-TOML discovery. Setup resolves the local
owner binding from authenticated developer configuration. Known and custom ACP
commands use the same profile mechanism. Wyrd does not automatically install
packages, change native logins or assume an interactive harness includes ACP.

**ACP-04.** Before launching, Wyrd checks the accepted execution tenant/subject
against the profile binding and applies existing Verifier/evidence/tool permission
rules. Another tenant or principal cannot use the profile merely by naming it.
The child's environment contains only required portable process/configuration
inputs and explicitly supplied native harness inputs; it excludes server database,
KMS, Wyrd-authentication and gateway credentials. Secrets do not enter argv, task
content, logs, telemetry or errors. Native credential access remains the harness's
approved local mechanism; this grants no OS sandbox or same-user file isolation.

### One Rust ACP execution path

**ACP-05.** The server-owned client uses stable ACP v1 and the official Rust SDK
on Wyrd's existing runtime. Each Agent invocation owns a fresh process/session
and its configured cwd, isolated from other judge conversations and the active
coding conversation. Capacity waiting and protocol activity consume the existing
invocation deadline. Independent invocations may run concurrently within the
configured bound. Inbound callbacks/events are serviced while requests are pending;
unsupported client services are never advertised. Protocol logs on stderr do not
corrupt stdout. Missing profile/executable, startup/authentication failure and
unsupported protocol/capability produce actionable typed Wyrd errors; an HTTP
verification request does not start interactive provider login.

**ACP-06.** Configuration uses advertised ACP options/values first. Wyrd applies
model selection, refreshes the returned option list, then applies effort and other
explicit supported controls and verifies returned current values before prompting.
Optional explicit option/value aliases cover missing/ambiguous metadata; there
is no mandatory per-harness mapping implementation, fuzzy model match, guessed
ordinal effort equivalence or hidden provider/account switch. Unsupported explicit
settings fail before prompting rather than being dropped. Record requested values,
selected option/value IDs and harness-reported configuration. Unreported values
remain unknown. Wyrd does not claim to enforce the harness's hidden model-loop,
context or native-tool behavior through Skald controls.

### Server-owned judgment

**ACP-07.** Wyrd consumes standard ACP response content and validates the final
answer at the shared schema/citation owner; progress, tool output and thinking
are not substituted for the final answer. `end_turn` permits answer validation,
not automatic success. Allow at most one external correction turn within the same
invocation/session/deadline; provider refusal, cancellation and truncated output
do not become authored judgments. Exhausted invalid output follows existing
inconclusive/invocation-error semantics. Preserve optional versus required
citations, custom Verdict data, text/structured action outputs, code-review report
handling and existing aggregation. A valid independent failed requirement may
still determine the aggregate result; the hard deadline may terminate an execution.

### Direct, submitted and interrupted work

**ACP-08.** Direct verify executes ACP within the existing live request/resource
admission/deadline and returns its normal result without creating a queued Verifier
job or gaining restart/resume behavior. Submit returns the ordinary execution ID
and uses the existing durable queue and shared execution assembly; its accepted
work survives caller disconnection while local Wyrd remains running. ACP selection
alone does not derive queue_only; existing queued-only feature restrictions remain.
No timeout/disconnect silently switches a direct request to submit.

**ACP-09.** Invocation cancellation, deadline, queued lease loss and server shutdown
stop new ACP work and initiate connection/owned-child cleanup. Normal completion
also closes the session when supported and releases/reaps its directly owned child
and capacity. A late answer cannot settle cancelled or stale work. Queued recovery
uses existing accepted state and retry/attempt rules; interrupted ACP work gets a
fresh session only when those rules permit it. There is no exactly-once guarantee
for native tool effects or restoration of an opaque ACP conversation as Wyrd state.
Adapters own nested/background-process cleanup; direct-child exit alone is not
reported as proof that every native background operation stopped.

### Native and selected Wyrd tools

**ACP-10.** The harness retains its own tools/skills/native policy without requiring
those tools to be registered as Wyrd tools. Agent tool selection does not claim to
restrict that entire native catalog. Where an Agent explicitly selects Wyrd tools,
Wyrd supplies an invocation-scoped in-process MCP surface through a supported stable
local transport, declared in ACP session setup. It exposes the existing selected
search/describe/invoke controls and dispatches through the current ToolSession,
workspace, evidence-reference and producer/publication owners. Its short-lived
capability authorizes only that invocation, never a general Wyrd bearer or expanded
subject authority, and expires on invocation end. Ordinary tool permissions/audit
and queued-only publication restrictions remain. Native-tool-only Agents need no
bridge; a required but unsupported bridge transport fails preflight.

**ACP-11.** Verification execution is noninteractive. Preconfigured native
permissions remain in force; an ACP permission callback without prior explicit
authorization receives cancellation/permission-required handling and an actionable
invocation error, rather than automatic approval or an indefinite terminal wait.
No unrelated native safety hook is disabled to make a judge run.

### Local entry points and observation

**ACP-12.** Skills, MCP and thin host-specific tool/stop hook integrations invoke
ordinary verify/submit operations and consume their normal structured results.
Local setup exposes report-only behavior initially; blocking is an explicit user
choice using that host's documented decision contract. Blocking inconclusive,
unavailable or timed-out work is not pass; a submit receipt is not a blocking
verdict. Wyrd integrations suppress recursive invocation of the same verification
from judge-origin events, Wyrd helpers and export operations while retaining
permitted observations. Duplicate host delivery uses event identity or a scoped
local sequence; a legitimate repeated action is not suppressed by a permanent
argument hash. Unsupported native hook events/surfaces are documented explicitly,
not represented as universal ACP behavior.

**ACP-13.** Existing recording owners retain distinguishable source coding session,
Wyrd execution and ACP judge/session-attempt identities. External Agent provenance
extends existing action/check details with profile/configuration identity, exact Card/evidence
references, authenticated subject/profile owner and requested/reported settings,
including failed/inconclusive attempts. Preserve compact VerificationResult shape.
Record negotiated ACP version and advertised harness name/version when available;
unreported identity/version remains unknown. Native-reported tools/usage are
sourced external observations, not Wyrd-observed
ToolCallRecords or gateway-attested inference. Hidden model calls, missing usage
and uncaptured content remain unknown. Existing capture/security rules apply.
Direct traces continue available caller context; submitted work links to enqueue
context. MCP alone does not reveal the interactive harness's whole trace. Immediate
hook checks may consume captured event/file inputs; eventual trace visibility,
direct inconclusive behavior and submitted trace deferral remain unchanged. A local
path is not automatically pinned/citable evidence.

## Surfaces, compatibility and read budgets

**ACP-14.** Project the route, overrides and result/detail metadata through existing
Card/declaration schemas, HTTP, CLI, Rust/Python/TypeScript SDKs and normal MCP
verification surfaces; each shipped surface keeps its connected journey. Extend
trusted local setup and supported host hook/skill integrations. Do not add public
worker-management tools or another verification/result API. Existing native and
gateway routes, authentication, write scopes and result-read behavior remain.
Known launch presets cover released Claude/Codex adapters, Antigravity and Hermes;
a custom compatible ACP implementation uses the same client. Document versions,
installation/authentication prerequisites and capability limitations; source
research alone is not executable compatibility proof.

The required host coverage is the four named local harnesses above, each on the
released local host surface used in its installed compatibility proof. For each,
deliver a tested setup/invocation recipe for the applicable skill/MCP path and
native tool-execution and stop/turn-completion event families. A documented event
family available on that tested host must be integrated; it cannot be omitted
merely by labeling it unsupported. If that host genuinely lacks an event family,
document the verified limitation and show ordinary skill/MCP invocation instead.
The compatibility record names the host surface, version and actual native event
names, avoiding any implied promise covering every App/IDE variant. The custom
ACP case proves the generic execution path, not a new native hook ecosystem.

The ACP-specific preparation/launch and scoped capability lookup add zero SQL/
Bifrost reads beyond existing Card/evidence/catalog preparation; profiles,
accepted invocation context and the prepared tool selection are local runtime
state. Per scoped MCP discovery/search/describe call: one request/response exchange,
zero SQL/Bifrost statements and zero database waves, independent of catalog size;
search remains bounded/paged through existing tool discovery. Invocation delegates
its actual capability work to the current owner and that owner's budgets, adding
no per-row reads. Provenance is retained/read with the existing result/detail
records, with zero extra retrieval statements or sequential waves solely for the
new metadata. Existing authentication/audit and underlying tool/evidence IO keep
their own budgets; none is implicitly free or bypassed. Any implementation that
requires another persistent read must reconcile its budget before claiming these
observations. No new handoff queue/query budget or benchmark is introduced.

## Ownership and authority transition

**ACP-15.** Before implementing affected behavior, reconcile the owning architecture with
this approved contract: hosted Agent routes permit trusted local ACP launch;
portable authored preparation is distinct from executable-destination validation;
external run-control/provenance limits and scoped MCP capability/profile custody
are explicit. Preserve the [Agent/Prompt and Verifier authority](../../../architecture/wyrd-design.md#per-kind-specs),
[direct/queued lifecycle](../../../architecture/wyrd-design.md#verifier),
[trace propagation](../../../architecture/wyrd-design.md#trace-context--w3c-traceparent-and-tracestate),
and [security/accepted authority](../../../architecture/wyrd-security-posture.md)
except for those agreed changes. The original no-server-harness-launch proposal
is replaced by trusted configured stdio launch, not an OS-confinement claim.
No architecture update is enacted by drafting or approving a design alone.

Contracts/pure preparation remain in wyrd-spec/Skald; Vala keeps Agent preparation,
interpretation and engine judgment; the server owns ACP process IO/configuration
and common HostedBlocks assembly. Reuse existing executor seams or a standard
async callback across the tier boundary. No upward Vala dependency, new private
Tokio runtime, per-harness provider framework or SDK-owned durable behavior is
introduced. Module/helper names, compatible released SDK pin, typed error spelling,
transport buffers and fixture details remain implementation-owned.

## Acceptance observations

These observations connect the agreement to proof; they prescribe outcomes and
boundaries, not test names, implementation tasks or execution order.

| Observation | Required boundary and distinguishing result | Obligations |
|---|---|---|
| Normal authoring and preparation | Declare/read/hydrate portable Cards through shipped language/CLI surfaces; inspect exact authored identities, variables/schema and route overrides. Exercise ACP-compatible canonical effort that previously hit provider compilation, plus malformed canonical input and unsupported native-body/transform cases. Native/gateway destination refusals still occur before calls. | ACP-01, ACP-02, ACP-14, ACP-15 |
| Trusted local setup and isolation | Actual server config/local setup feeds a fixture ACP executable; inspect received cwd/environment and child count using synthetic credentials. Wrong tenant/principal and request-supplied launch/path attempts reach no executable; independent invocations obey the configured bound without cross-session settings/content. | ACP-03, ACP-04, ACP-05 |
| ACP negotiation and settings | Bidirectional fixture process advertises model-dependent options, missing categories and optional aliases; verify applied IDs/values and unsupported/mismatched returned values. Exercise auth/capability refusal, stderr noise, fragmented/bounded output and permission requests while a prompt is pending. | ACP-05, ACP-06, ACP-11 |
| Real judgments and failures | Existing engine consumes fixture answers for Agent actions/checks: valid pass/fail/custom data/report output, optional/required citations, one bounded repair and exhausted/refused/truncated answers. Inspect normal result/details; the CLI/ACP stop reason never chooses the aggregate verdict. | ACP-07, ACP-13 |
| Direct and queued lifecycle | Real SDK -> WyrdTestServer + repository Postgres -> fixture ACP -> SDK/result reads. Exercise direct completion, timeout/disconnect, submit acknowledgement before later execution, caller disconnect, queued lease loss/cancellation/restart and late answers. Observe cleanup/capacity release and accepted-state reuse through the existing lifecycle. | ACP-08, ACP-09, ACP-14 |
| Selected tools and custody | A native-tool-only fixture works without the bridge. With declared Wyrd tools, invoke through the real scoped MCP surface and existing ToolSession; unselected/unauthorized calls and expired capabilities are refused, exact workspace/evidence/producer semantics survive, and direct cannot publish queued-only work. | ACP-04, ACP-10, ACP-11 |
| Local invocation and telemetry | Exercise shipped SDK/MCP/CLI paths and the four-host integration coverage specified above, including available native tool/stop event families and verified missing-event limitations, with report-only/blocking/direct/submit choices. Repeated event delivery versus a new repeated action and judge-origin events distinguish dedup/re-entry. Inspect separate session/execution correlation, capture policy, direct parent/queued links and missing trace/usage behavior. | ACP-12, ACP-13, ACP-14 |
| Read cost and retained contracts | At small/large catalogs and returned row sizes, capture the new layer's statement counts and observe bounded discovery pages. Confirm metadata requires no extra read and delegated data reads retain owner budgets/index proof. Regenerated contracts preserve compact results and existing routes. | ACP-10, ACP-13, ACP-14 |
| Installed compatibility | Provisioned released Claude/Codex adapters, Antigravity, Hermes and a custom ACP agent run the connected journey with documented native tool/skill/settings/authentication behavior. Record actual versions/platforms, cleanup and limitations; do not substitute documentation or fixtures for these claims. | ACP-05, ACP-06, ACP-09, ACP-14 |

Required journey proof uses real SDK/MCP/CLI consumers, WyrdTestServer and repository
Postgres as applicable, with fixture ACP processes for deterministic protocol/failure
coverage. Python/Node lifetime behavior is checked in its owning language. Focused
existing mise lanes and exact selectors are selected during planning/implementation;
no test or compatibility result is claimed by this specification.

## Approval and handoff

Revision 1 is approved. On 2026-12-11 the maintainer instructed:
“$wyrd-plan agree. decompose the spec into tasks”, following agreement on the
three-task breakdown. This approves the specified local behavior and authority
transition for planning. Implementation, installation and Git actions are not
performed by this handoff.

Revision history: revision 1 records the finalized local ACP design; its behavior
is unchanged by recording approval and preparing tasks.
