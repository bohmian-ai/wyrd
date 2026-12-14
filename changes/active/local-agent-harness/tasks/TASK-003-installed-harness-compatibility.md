---
id: TASK-003
status: proposed
spec: SPEC-local-agent-harness
spec_revision: 1
obligations: [ACP-03, ACP-05, ACP-06, ACP-09, ACP-12, ACP-13, ACP-14]
depends_on: [TASK-001, TASK-002]
---

# Installed harness compatibility and usable recipes

Prove and document the complete local workflow using actual released Claude and
Codex ACP adapters, Antigravity, Hermes and a custom ACP implementation. Consume
Task 1's generic server backend and Task 2's packaged setup, calls, capture and
hook feedback. This task owns executable compatibility evidence and reproducible
user documentation, not a deferred catch-all for their tests.

Use [spec revision 1](../spec.md), the [developer workflow](../design/local-workflow.md)
and [research](../design/research.md). Revalidate released setup/protocol facts
against current primary sources before publishing recipes. The design's commands
are research inputs, not proof that a version is installed or compatible.

## Connected flow and owners

Install/run the selected released ACP implementation on the local Wyrd host under
its native authenticated account; use the trusted profiles and ordinary Card/
verification surfaces from the predecessor tasks. Existing journey/smoke and
repository Postgres conventions own the opt-in compatibility runner. Existing
docs/examples own the resulting recipes; follow their local guidance and source
examples from executed journeys. Minimal generic client/integration corrections
found here belong at their original owners with focused regression proof, within
the approved spec. No per-harness provider runtime or extra task is required.

## Acceptance scenarios and evidence

For each scenario record actual released host surface/version, adapter version,
platform/runtime, command and test selector, assertions, tested Wyrd revision,
results and material limitations. Never record credentials or secret content.

1. **Real prerequisites produce usable profiles** (ACP-03, ACP-05, ACP-14).
   With explicitly provisioned native login/configuration, execute the documented
   setup for Claude's released ACP adapter, Codex's released ACP adapter,
   Antigravity, Hermes and one custom ACP executable. Feed the resulting profiles
   through local setup to the real Rust server. Record executable/runtime and
   native-auth prerequisites, including bundled versus separately selected host
   binaries where relevant. Do not substitute a fixture, gateway provider, assumed
   package name or automatic login for a required installed case.

2. **Installed ACP sessions produce actual Wyrd judgments** (ACP-05, ACP-06,
   ACP-09, ACP-13, ACP-14). For each case, ordinary direct verification and submitted
   execution use the selected profile, exact Prompt and supported native model/
   effort controls; inspect normal results/details and retained provenance.
   Demonstrate native tool/skill use when supported, requested versus reported
   settings and capability refusal where a control is unsupported. Observe fresh
   session separation and directly owned process cleanup on completion/interruption;
   unknown internal calls/usage and adapter-owned background effects remain honestly
   bounded. The custom case proves the same generic ACP client without a new
   implementation branch or promised custom hook ecosystem.

3. **Native host entry points deliver the intended feedback** (ACP-12, ACP-13,
   ACP-14). On each named host's tested released local surface, run the packaged
   skill/MCP invocation and available native tool-execution and stop/turn-completion
   event integrations from Task 2. Record actual event names and observe report-only
   default, explicit blocking direct feedback, submit receipt behavior, re-entry
   suppression and distinct source/execution/judge correlation. A documented family
   available on that surface must work; a genuinely absent family needs primary
   source/runtime evidence and an executed skill/MCP alternative. Do not imply
   support for every application/IDE variant or infer full trace capture from MCP.

4. **A developer can reproduce the supported journey** (ACP-03, ACP-12, ACP-14).
   Publish setup/authentication, server-profile, ordinary Prompt/Agent authoring,
   direct/submit invocation, native event and result/telemetry recipes grounded in
   the executions above. Include known/custom launch presets, tested versions,
   permissions, model/effort capability limitations, container locality and
   actionable unavailable/auth/configuration guidance. Run the examples through
   their actual packaged consumers; docs reuse these tested sources instead of
   maintaining invented parallel snippets. Provide an explicit opt-in command for
   the installed compatibility suite, with truthful prerequisites and outcomes.

Evidence: pending installed executions, recorded beside the relevant scenario.

## Focused verification and genuine blockers

Extend the existing verification journey/smoke infrastructure with a focused
opt-in installed-ACP selection, using repository-managed Postgres and the actual
public consumers and packaged integrations. Keep deterministic tests credential-free
in Tasks 1–2. Add only necessary mise wiring after inspecting existing task owners;
record exact commands/selectors for the new installed tests. Run documentation/
example checks for published recipes and targeted format/lint/regression checks
for any generic corrections. Do not repurpose gateway-provider smoke success as
ACP compatibility, introduce benchmarks or defer predecessor acceptance to this task.

Native credentials and the selected released executables are external prerequisites.
If unavailable, report the exact unproven harness/event/settings case as blocked
or pending evidence; never mark it complete, silently skip it into a pass, fabricate
results or expand installation/login authorization. Actual observations determine
limitations within the approved capability contract; a material behavioral change
returns to the spec rather than being silently adopted here.
