---
id: TASK-008
kind: implementation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 8
requirements: [REQ-021]
depends_on: [TASK-004, TASK-005, TASK-007]
---

# Run the queued experiment review smoke offline or on Luna

A maintainer runs one public Python journey: register a small review pipeline,
record experiments, observe.submit and wait, then verify the Agent read the selected
plot/table. Default mode needs no credentials; explicit live mode uses only OpenAI
gpt-6-luna and reports measured usage.

## Flow and owners

This handoff targets draft spec revision 8; implementation requires its explicit
approval. The connected Artifact download/open outcome remains unchanged.

Use [smoke contract](../spec.md#connected-smoke-publish-submit-wait-inspect) and
[approved executable smoke design](../design/observable-scenarios.md#maintainer-required-executable-review-smoke).
Extend sdks/wyrd-sdk-python/tests/smoke and its conftest, existing WyrdTestServer,
managed gateway/provider mock, queued verification and mise smoke lifecycle.
The existing test_verification_providers.py proves mounted-policy judging via
observe.verify and sweeps providers; that cannot substitute for this new submit/
wait + tracking-discovery journey. Keep its existing behavior intact.

TASK-004 supplies public recording/publication and true read-visible Run outputs;
its TASK-003A core uses native log_table. Publish the smoke's downloadable table
as an actual CSV/JSON Artifact through ordinary file publication, rather than
assuming log_table creates a file. This preserves the existing download/open
proof without adding a native table reader to Artifact inspection.
TASK-005 supplies discover/list/download/workspace-open with actual pixels/cells;
TASK-007 supplies the connected small-budget compaction/recovery proof. Use these
real outputs through the same public paths, not a fake tracking backend, prebound
Artifacts or direct Agent invocation. UI proof remains TASK-006, not a prerequisite
for headless review. TASK-001/002 are consumed transitively through bound tools;
external-MCP consumption is proven in TASK-005 rather than adding another paid run.

Deliver checked-in small fixture Cards/plot/table and top-level Python tests,
minimal explicit OpenAI-only live setup, runnable owning mise commands and concise
operator docs. Set concrete low call/output limits using measured successful
behavior; do not claim an unmeasured cost ceiling. No second LLM judge, provider
sweep, automatic paid rerun or live 300K compaction.

## Acceptance scenarios, in implementation order

Append actual assertion locations, exact commands, RED/GREEN and limitations.

1. **Offline registered review consumes the recorded trial** (REQ-021).
   Using public Python SDKs against real WyrdTestServer/repository Postgres/Bifrost/
   storage and managed gateway with native provider mocks, register one review Agent
   (no more than two), record two completed, read-visible Runs in one Experiment
   with different tiny plot/table contents at the same logical paths, then submit
   and wait through the queued execution API. Bounded public visibility waits
   establish eligibility; no arbitrary sleeps/direct database setup. The Agent
   discovers latest finished/recording-complete, lists outputs/files, downloads at
   least one original to /work and opens the returned workspace path; the other
   content may be opened directly. The mock inspects real tool media/cells/continuity
   before returning the structured report. Assert selected Run/exact source versions,
   a plot-only fact, independent table values/aggregate, citations and queued
   completion. Older content is a decoy; answers never appear in prompt/metadata/
   metrics/alt text or duplicate sources. Tier 1 connected smoke; missing connection
   between real published outputs and the queued reader is the initial RED.
2. **Mode selection is explicit and narrow** (REQ-021). Run default mode with
   provider credentials present: it still uses mocks and needs no operator/provider
   keys. Explicit live selection with no OpenAI key fails setup clearly; other
   provider keys are unnecessary. The live lane selects only this journey and
   gpt-6-luna, ignoring/rejecting a more expensive model override rather than sweeping
   the existing smoke suite. Tier 2 fixture/config tests and runnable command
   inspection; no live call is needed to establish these failures. No secret value
   appears in diagnostics.
3. **Live interpretation of the same published material** (REQ-021).
   Explicitly run the same public recording/submission/wait journey against OpenAI
   gpt-6-luna through managed credentials/gateway. Enforce bounded calls/output and
   supported low reasoning effort, then assert the exact independent image/table
   facts and citations. Emit aggregate requests/input/output/reported reasoning
   usage and elapsed time. A wrong answer fails with compact selection/delivery/
   interpretation diagnostics; do not rerun the paid journey until it passes or
   add a second judge. Tier 1 opt-in live test. A native mock proves plumbing only;
   it cannot stand in for this vision interpretation observation. If the execution
   environment lacks authorized credentials, deliver the runnable lane and report
   live verification unperformed, never mark it passed.
4. **The integrated context path is included without paid inflation**
   (REQ-021 acceptance; REQ-018–020 proof owned by TASK-007).
   Run TASK-007's existing small-budget inspect-A/compact/recover/reread-A journey
   on the integrated tracking/tools candidate while B finishes. Reuse its assertion
   locations and runner, recording the connected result here; do not create another
   compaction framework or duplicate test. It must keep A's actual content/identity
   without replaying effects. No forced compaction is added to the paid smoke.

## Verification owners and runners

Current baseline runner: `mise run test:verification:smoke`; it currently targets
only the existing five-provider case. Extend/register dedicated offline/live
selection through the same repository Postgres and py:setup lifecycle; document
the actual new commands when they exist, not invented runnable commands now.
New Python tests stay in the existing smoke owner. Record each new focused command
before RED. For the existing named baseline, the exact focused command under its
provisioned lifecycle is:

```bash
mise exec -C sdks/wyrd-sdk-python -- uv run python -m pytest -q -rs -m smoke tests/smoke/test_verification_providers.py::test_five_providers_verify_one_service
```

Run Python format/lints/typecheck and the affected smoke fixtures; Rust format/
lints only if shared test harness/provider code changes. Integrated change review
runs required shipped-surface journeys and all eight tasks' evidence; this smoke
cannot replace those task-owned negative, language-lifetime or platform checks.
