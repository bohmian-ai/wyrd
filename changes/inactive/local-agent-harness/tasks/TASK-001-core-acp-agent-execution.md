---
id: TASK-001
status: proposed
spec: SPEC-local-agent-harness
spec_revision: 1
obligations: [ACP-01, ACP-02, ACP-03, ACP-04, ACP-05, ACP-06, ACP-07, ACP-08, ACP-09, ACP-10, ACP-11, ACP-13, ACP-14, ACP-15]
depends_on: []
---

# Core ACP-backed Agent execution

Deliver the complete server execution path: a normal Agent check or action selects
a trusted local ACP profile and produces the ordinary validated Wyrd result in
direct or submitted mode. Fixture-backed journeys prove this task independently
of interactive host integrations and installed commercial harnesses.

Use [spec revision 1](../spec.md) and finalized [design sections 2–7](../design/notes.md#agreed-implementation),
plus section 8 for provenance. Reconcile the affected Agent/Prompt, Verifier,
trace and security architecture owners before changing their behavior (ACP-15).
The approved change replaces the original ban on server harness launch with
trusted local stdio launch; it does not promise OS isolation.

## Existing owners and connected flow

Input is an authenticated ordinary verification request and exact Agent/Prompt,
evidence and tool selection resolved by the current pipeline. Extend
`wyrd-spec` routes/details, Skald portable authored preparation, Vala
`AgentExecutor`, and the common server `HostedBlocks` assembly. The server owns
typed `verification.acp` configuration and a concrete ACP client using the
released official Rust SDK; use the existing runtime and executor seam across
Vala/server tiers. Current eager provider lowering cannot supply portable ACP
tasks, so separate that preparation at its owner rather than cloning the executor.

The client receives the prepared task, profile and accepted authority, negotiates
ACP, services callbacks, and returns final content/events to shared judgment and
recording. Consumers are the existing engine, direct response, submitted execution
state and detail/trace reads. Reuse verification control/runner, hosted sessions,
ToolSession/workspace and telemetry owners. Extend their full lifecycle, not a
parallel runner, handoff queue or per-harness provider framework. Include generated
contracts and necessary SDK binding/wiring changes for changed types here; Task 2
adds the complete local caller journeys. Private helpers and fixture layout remain
implementation choices.

## Acceptance scenarios and evidence

For each scenario below, record actual assertion locations, exact focused commands,
tested revision, outcomes and material limitations inline during implementation.
Use credential-free bidirectional ACP **child processes** for deterministic proof.

1. **Ordinary authoring reaches portable preparation** (ACP-01, ACP-02, ACP-14,
   ACP-15). Declare/read/hydrate exact portable Prompt and Agent Cards through the
   public Rust client into WyrdTestServer and repository Postgres. Execute both an
   Agent action and check with a named route, including whole-route overrides and
   Prompt-authored effort omitted from the route. Observe unchanged authored hashes,
   variable/media/schema validation, precedence and isolation from concurrent Cards.
   Cover canonical effort that formerly required provider-wire compilation, malformed
   input, native-body Prompts and native verdict_transform refusal. Native/gateway
   destinations still reject unsupported controls before a provider call. Inspect
   architecture amendments and regenerated projections as structural proof.

2. **Trusted configuration controls launch** (ACP-03, ACP-04, ACP-05). Start the
   actual server with typed profiles through existing TOML discovery; invoke from
   the bound subject and inspect the fixture child's command inputs, absolute cwd
   and environment. Wrong tenant/principal, unknown profile and request/Card launch
   injection never start a child. Synthetic server database/KMS/auth/gateway secrets
   are absent from child inputs, argv, errors, logs and telemetry; explicitly supplied
   native configuration remains usable. Observe configured bounded concurrency and
   distinct process/session content without synthetic host load.

3. **Negotiation, settings and permission callbacks work while awaiting IO**
   (ACP-02, ACP-05, ACP-06, ACP-11). Drive the real server/client against a fixture that
   changes advertised effort options after model selection. Assert model, refreshed
   options, effort/other explicit controls and reported current values before prompt;
   cover explicit aliases, omitted route effort and omission from both sources.
   Exercise negotiated instruction/media delivery and an explicit task-transcript
   fallback; inspect the retained fallback record and ensure it never claims native
   system-role execution.
   Unsupported/mismatched controls, missing executable, auth/protocol/capability
   refusals produce actionable typed failures. Fragmented output and stderr noise
   do not corrupt the protocol. An unapproved permission callback during prompt is
   cancelled without auto-approval, terminal wait or interactive login.

4. **Shared judgment determines results** (ACP-07, ACP-13). Through real engine
   actions/checks, return pass/fail, custom Verdict data, text/structured action
   output and code-review reports; inspect ordinary result/details and aggregation.
   Exercise optional versus required citations and exact pinned evidence checks.
   Progress/thinking/tool output and end_turn alone never become verdicts. Invalid
   answers receive at most one correction in the same session/deadline; exhausted,
   refused and truncated output retain inconclusive/invocation-error behavior,
   including aggregation with an independently failed requirement.

5. **Direct and submit retain their actual lifecycle** (ACP-05, ACP-08, ACP-09, ACP-14).
   Public Rust SDK → WyrdTestServer + repository Postgres → fixture ACP → SDK and
   existing result reads proves direct completion without a queued job, direct
   timeout/disconnect without conversion, and submit acknowledgement followed by
   execution after caller disconnection. Exercise queued cancellation, lease loss,
   server restart and late replies through existing execution controls. Observe
   accepted-state/attempt rules, fresh sessions only when retry is permitted, no
   stale settlement, child reap and capacity release on success/interruption/shutdown.
   Hold the configured capacity with an active invocation, then let another request
   exhaust its deadline while waiting: it must fail without starting a later child.
   A direct-child exit does not assert cleanup of arbitrary native grandchildren.

6. **Native tools and selected Wyrd tools retain their owners** (ACP-04, ACP-10,
   ACP-11). Native-tool-only execution works without a bridge. A fixture ACP child
   receives the declared invocation-scoped MCP connection and calls selected
   search/describe/invoke through the real ToolSession/workspace path. Assert
   permission/audit, exact evidence references and producer/publication behavior;
   unselected/unauthorized calls, expired capabilities and unsupported required
   bridge transport fail. The capability never grants general Wyrd credentials;
   direct execution cannot publish queued-only work. No Wyrd selection is represented
   as a restriction of the harness's complete native tools/skills.

7. **External provenance survives success and failure** (ACP-13, ACP-14). Inspect
   existing result/details and retained telemetry for fixture executions, including
   failed/inconclusive attempts. Observe exact refs, subject/profile/configuration,
   requested and reported settings/option IDs, negotiated protocol and advertised
   harness identity/version. Unknown usage/identity remains unknown; native-reported
   tools are sourced observations, not server ToolCallRecords. Direct parent context
   and submitted enqueue links remain distinct; compact VerificationResult stays
   unchanged. Task 2 supplies the interactive source-session side of this correlation.

8. **Read costs remain bounded** (ACP-10, ACP-13, ACP-14). At small/large catalogs
   and result sizes (for example 1 and 50), StatementCapture through the real scoped
   discovery and existing result/detail consumers distinguishes existing auth/data
   costs from zero additional ACP preparation/lookup/metadata statements and waves.
   Observe bounded/paged discovery with one exchange per call and no per-row reads.
   Actual delegated tool IO retains its owner's budgets. If existing persistent
   queries change, supply the required intended-index EXPLAIN proof at their owner;
   do not invent SQL/index tests for in-memory lookup.

Evidence: pending implementation, recorded beside the relevant scenario.

## Focused verification

Use existing pure tests in `skald-spec`/`wyrd-spec`, Vala Agent tests in
`crates/vala/vala-verify/tests/integration/blocks_agent.rs`, and server/runtime
journey owners in `crates/wyrd/wyrd-testing/tests/bifrost/server/verification_runtime.rs`
and `crates/wyrd/wyrd-server/tests/integration/pg_verification_routes.rs`.
Extend WyrdTestServer configuration only as needed to launch the actual fixture
executable, not to replace this backend with a mocked engine. The public Rust SDK
journey owner is `sdks/wyrd-sdk-rust/tests/integration/` (package `wyrd-ai`).
New tests assert the distinctions above; implementation records their exact
selectors and focused commands using repository Postgres and existing mise lanes.
Use `cargo nextest ... --lib` for pure owners and the existing `server`/`integration`
targets for journeys, through mise. Run affected format/lint, generated-contract,
dependency and tenant-isolation checks; do not require a broad gate or rerun all
surface journeys here. No native credentials or installed-harness proof is needed
for this task; Task 3 owns those claims.
