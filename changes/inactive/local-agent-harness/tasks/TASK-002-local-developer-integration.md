---
id: TASK-002
status: proposed
spec: SPEC-local-agent-harness
spec_revision: 1
obligations: [ACP-03, ACP-12, ACP-13, ACP-14, ACP-15]
depends_on: [TASK-001]
---

# Local developer setup and invocation

Deliver the everyday journey: configure a native-authenticated local harness,
author normal Cards, and invoke verification from SDKs, CLI, MCP, skills and
host tool/stop hooks with correct feedback and source-session correlation.
Consume Task 1's working typed profiles, route projections, direct/submitted
engine, stable errors and external provenance. Do not introduce another execution
service or duplicate its judgment and lifecycle logic.

Use [spec revision 1](../spec.md), [design sections 2 and 8](../design/notes.md#agreed-implementation)
and the [two-sided workflow](../design/local-workflow.md). Local init and directly
started Rust server must load the same server configuration. Architecture changes
for entry points/capture belong with their owning sections before implementation.

## Owners and connected flow

Extend existing CLI init/local lifecycle, MCP host/proxy and execution commands,
`wyrd-client` authoring/verification, and thin Rust/Python/TypeScript SDK projections.
Host integrations translate native events into ordinary captured inputs and
verify/submit calls, then project their structured result into the documented host
feedback contract. Existing OTLP/journal/trace owners consume source observation
and correlation; the server remains the durable behavior owner. Output is a usable
configured local workflow and connected journeys on every shipped surface.
Task 3 will exercise these integrations in the actual released native hosts.

## Acceptance scenarios and evidence

Record assertion locations, exact focused commands, tested revision, results and
limitations beside each scenario during implementation.

1. **Local setup produces the configuration the server consumes** (ACP-03,
   ACP-14, ACP-15). Through existing local init/start lifecycle, supply known or
   custom command/args, fixed absolute repository cwd and authenticated owner.
   Inspect the typed server configuration and run a check through the Task 1
   fixture process. A directly started server with the same configuration behaves
   identically. Setup explains executable/runtime/native-login prerequisites and
   never installs a package, changes login or assumes host paths work in containers.
   Cover invalid/incomplete configuration through actionable existing errors.

2. **Each public caller reaches the working backend** (ACP-14). Rust, Python and
   TypeScript SDK journeys declare/read/hydrate route-bearing Cards, apply an
   invocation override, call direct verify and submit/read the result against
   WyrdTestServer + repository Postgres + the Task 1 fixture ACP executable.
   Assert route/settings projection, normal result/details and typed failure
   propagation; CLI journeys exercise equivalent ordinary commands. Include
   language-owned object/lifetime behavior where affected. Necessary binding and
   authored stub/generated projection wiring must agree with Task 1's contracts;
   do not substitute serialization-only tests for these connected callers.

3. **MCP and skills use ordinary verification authority** (ACP-12, ACP-14).
   Through the shipped MCP journey harness, discover and invoke existing
   verification surfaces for direct and submitted ACP work; inspect structured
   results/details and existing write-scope refusal. Skill entry points call those
   operations/ordinary CLI and consume the same responses. No worker-management
   API or special result API appears. Exercise the actual packaged invocation
   content rather than an unrelated request fixture.

4. **Host feedback follows delivery mode and policy** (ACP-12, ACP-14).
   Drive packaged integrations with representative native tool-execution and
   stop/turn-completion events for each of the four named hosts' selected released
   local surfaces. Observe report-only default and explicit blocking using the
   host's documented decision contract. Direct results produce the appropriate
   verdict feedback; blocking inconclusive/unavailable/timeout never reports pass,
   and a submit receipt never becomes a blocking verdict. Test available native
   event families; verified genuinely absent families have explicit limitations
   and a working skill/MCP alternative, subject to Task 3's installed proof.

5. **Re-entry protection distinguishes delivery from a new action** (ACP-12,
   ACP-13). Feed a duplicate native event identity, a legitimate later repeated
   action, judge-origin events, Wyrd helpers and export events through the actual
   packaged integration. Only the duplicate and recursive verification are
   suppressed; permitted observations remain. No permanent argument hash dedupe
   or disabling unrelated native safety hooks is used. Correlate source coding
   session, Wyrd execution and separate ACP judge attempt in retained telemetry.

6. **Captured evidence and trace visibility stay honest** (ACP-13, ACP-14).
   Follow a host event through capture and ordinary verification into Task 1's
   backend. Observe permitted direct parent versus queued link propagation,
   policy-controlled content and provenance on failure as well as success.
   Immediate event/file evidence can drive a check; a local path alone is not
   pinned evidence. A direct check against an unlanded trace stays inconclusive,
   while submitted work uses existing trace deferral. MCP invocation alone never
   claims capture of the entire interactive conversation or unknown native usage.

Evidence: pending implementation, recorded beside the relevant scenario.

## Focused verification

Reuse CLI `crates/wyrd/wyrd-cli/tests/cli.rs` and its local lifecycle/MCP journey
modules, MCP `crates/wyrd/wyrd-mcp/tests/bifrost/mcp/verification.rs`, Rust SDK
`sdks/wyrd-sdk-rust/tests/integration/`, Python
`sdks/wyrd-sdk-python/tests/integration/test_verify_in_real_time.py` and
`test_local_development.py`, and TypeScript
`sdks/wyrd-sdk-ts/wyrd/tests/integration/verify-in-real-time.test.ts` and authoring
journeys. Shared Card fixtures belong in `fixtures/cards/`; host event fixtures
may be deterministic here. New tests must reach the real backend where promised;
do not repeat Task 1's protocol failure matrix in every language.

Choose exact new selectors within `test:cli:journey`,
`test:bifrost:journey:mcp`, existing Rust SDK integration runners and Python/TS
integration mise lanes; record focused commands rather than requiring each whole
aggregate during implementation. Run affected language formatting, lints,
typechecks and binding/codegen checks. No SDK owns durable ACP behavior. Installed
host compatibility and final reproducible recipes are Task 3's dependent outcome.
