---
id: TASK-008
kind: implementation
status: ready
spec: SPEC-verification-agent-evidence-context
spec_revision: 23
requirements: [REQ-021]
depends_on: [TASK-004, TASK-005, TASK-005A, TASK-007]
---

# Run Experiment review and provider/format Artifact inspection smoke tests

A maintainer runs one public Python journey: register a small review pipeline,
record experiments, observe.submit and wait, then verify the Agent read the selected
plot/table. Default mode needs no credentials; explicit live mode uses only OpenAI
gpt-6-luna and reports measured usage.
A separate per-format Artifact smoke uploads each supported file and has four
Agent checks inspect it in offline and opt-in live modes, with Bifrost gateway
request/response capture proving delivery. The OpenAI-only restrictions below
apply to the original native Experiment and MLflow journeys, not this matrix.
An additional independent live scenario records an MLflow trial and reviews its
experiment, metrics and plot through a registered external MCP server.

## Flow and owners

This handoff uses [approved spec revision 23](../spec.md) and the
[agreed replacement smoke proposal](../design/tasks-006-008-proposal.md#task-008-connected-smoke).
Select ordinary finished Runs, consume the prepared schemas and do not restore
count-based completeness checks or role/context options/filters. The native
offline/live, independent MLflow and four-dialect provider/format coverage stays.

Use [smoke contract](../spec.md#connected-smoke-publish-submit-wait-inspect) and
[approved executable smoke design](../design/observable-scenarios.md#maintainer-required-executable-review-smoke).
Extend sdks/wyrd-sdk-python/tests/smoke and its conftest, existing WyrdTestServer,
managed gateway/provider mock, queued verification and mise smoke lifecycle.
The existing test_verification_providers.py proves mounted-policy judging via
observe.verify and sweeps providers; that cannot substitute for this new submit/
wait + tracking-discovery journey. Keep its existing behavior intact.

Use the current `WyrdTestServer` KMS setup and existing public principal/role
binding fixtures; roles hold resource/action operations and bindings hold scope.
All public calls use `WyrdClient`-backed SDK handles. Offline provider mocks need
no real provider or deployment secrets; the test server supplies its isolated
KMS configuration. Live selection reuses the gateway's existing credential
source and, for stored secrets, its shared `WyrdKms` owner. Add no custom sealing
keyring, plaintext credential persistence or forwarding of Wyrd caller tokens
to providers/external MCP servers.

TASK-005A must already have merged `thorrester/wyrd-ui-react` and completed all
agreed Experiment remediation. Consume that same integrated candidate's schemas,
client projections and corrected recording/read paths from TASK-004/005. Do not
perform a separate merge or defer shared remediation into this smoke. Publish the downloadable table as a real
CSV/JSON file through existing Artifact publication; native log_table does not
create a downloadable file. Select the intended finished Run through ordinary
reads. Its file/table references are in `bifrost.experiments.artifacts`; file
metadata comes from `bifrost.storage.objects` and bytes from existing authorized
storage readers. Native table rows remain in their recorded Bifrost table.
Standalone Artifact Cards remain part of the per-format inspection matrix.

The only ingestion acknowledgement is existing Scribe ACK with its accepted
gap. Use existing test-harness visibility controls to arrange read-visible test
inputs and capture readback; no new production polling API, completeness field,
receipt query, PostgreSQL Experiment logic or Oracle coverage proof. Duplicate
avoidance belongs to the client Run state delivered by TASK-005A, not this smoke.
TASK-007 supplies small-budget continuation/recovery proof. Reuse its passing
proof when inputs are unchanged and recheck affected seams on this baseline.
TASK-006 is not a prerequisite; browser proof and UI pagination remain there.

TASK-001/002 are consumed transitively through bound tools;
TASK-005 owns the generic external-MCP reader proof. Scenario 5 adds the
maintainer-requested live MLflow compatibility observation; it does not duplicate
TASK-005's full protocol/security matrix or expand the native paid journey.

[Tool-discovery TASK-009](../../tool-discovery/tasks/TASK-009-compact-mcp-discovery.md)
is the external execution predecessor for the compact hosted tool path. Once its
approved revision-2 contract is implemented and its task delivered, the Agent/provider mock must
search/describe/invoke the real selected catalog through its three controls.
It must not expect every underlying tool schema in the initial request. Preserve
TASK-005's actual returned evidence references and exact underlying-tool records;
no prebound plot/table may bypass discovery. TASK-009 owns facade/security proof;
this smoke proves the scientist-to-queued-reviewer connection, not its full matrix.
This remains a Python user journey: add no Rust/TS/CLI/MCP smoke copy for parity.

Deliver checked-in small fixture Cards/plot/table and top-level Python tests,
explicit live setup for each separately selected journey, runnable owning mise commands and concise
operator docs. Set concrete low call/output limits using measured successful
behavior; do not claim an unmeasured cost ceiling. No second LLM judge, unrelated provider
sweep, automatic paid rerun or live 300K compaction.

## Acceptance scenarios and implementation evidence

Add actual assertion locations, exact focused commands/results and limitations
to these entries. Record observed pre-fix failures when available; no separate
RED/GREEN cycle or forced scenario order is required. Reuse unchanged predecessor
proof and run one focused affected verification set without overlapping lanes.

1. **Offline registered review consumes the recorded trial** (REQ-021).
   Using public Python SDKs against real WyrdTestServer/repository Postgres/Bifrost/
   storage and managed gateway with native provider mocks, register one review Agent
   (no more than two), record two completed, read-visible Runs in one Experiment
   with different tiny plot/table contents at the same logical paths, then submit
   and wait through the queued execution API. Existing harness visibility controls
   establish read-visible inputs; no arbitrary sleeps/direct database setup or
   production visibility barrier. The Agent discovers the intended latest
   finished Run, lists outputs/files, downloads at
   least one original to /work and opens the returned workspace path; the other
   content may be opened directly. The mock inspects real tool media/cells/continuity
   before returning the structured report. Assert selected Run/exact source versions,
   a plot-only fact, independent table values/aggregate, citations and queued
   completion. Output identities and original object metadata agree with the
   Bifrost artifact/object facts consumed by the shared reader;
   no upload-state/manifest fallback or UI completeness workflow is introduced.
   Older content is a decoy; answers never appear in prompt/metadata/
   metrics/alt text or duplicate sources. Tier 1 connected smoke; assertions must fail when the queued reader never
   consumes the real published outputs, even if a fixture returns the expected
   report text.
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
   locations, runner and passing evidence when relevant inputs are unchanged;
   rerun only when integration changes invalidate that result. Record the result here; do not create another
   compaction framework or duplicate test. It must keep A's actual content/identity
   without replaying effects. No forced compaction is added to the paid smoke.
5. **Review a real MLflow experiment through external MCP, independently**
   (REQ-021; consumes REQ-011–016).
   - Provision a real MLflow tracking service with isolated metadata/artifact
     storage and a separately deployed existing MLflow MCP implementation. Pin
     and document both versions and runnable setup/teardown. Require an actual
     Streamable HTTP endpoint and verify discovered tools can query experiments,
     Runs and metrics and provide usable plot content. The official MLflow
     [MCP launch examples](https://mlflow.org/docs/latest/genai/mcp/) use stdio;
     do not assume the tracking server URL or an MCP-registry entry is a remote
     MCP endpoint. Select a compatible existing server; a standard external
     transport proxy may be part of its documented deployment if needed, but
     Wyrd still connects only to HTTP and spawns no stdio process. Do not write
     a Wyrd-specific MLflow adapter or fake compatibility server. Record missing
     capabilities as setup failure before spending provider calls.
   - Use MLflow's public Python SDK to create a small named Experiment/Run, log
     deterministic parameters/metric values and a tiny real plot, then finish it.
     Keep independent expected metrics and a fact visible only in the plot for
     assertions; do not leak the visual answer through tags, filenames, prompt
     text, plot descriptions or metric values. The plot must require image
     inspection, not a copied textual answer.
   - Declare a versioned Mcp Card through Wyrd's ordinary public Cards API,
     pointing at the real external endpoint. Reuse TASK-001's implemented
     registration path and existing Card shape, not a second registry. Local
     network access uses the existing development/profile or operator-approved
     destination policy; no egress bypass. Credentials, when required, stay with
     the existing integration/KMS owners and never enter the Card or model input.
   - Declare one Agent and a Verifier with an Agent check selecting that exact
     Mcp Card through `ToolSource.mcp`. Give its principal the ordinary exact
     tool and underlying read permissions through current scoped bindings.
     Through public `observe.submit` and wait, ask it to query the MLflow
     experiment/Run and metrics, retrieve the plot through MCP and TASK-005's
     admitted remote-content reader as appropriate, then analyze them. No direct
     Agent invocation, local MLflow-client shortcut inside the Agent, native
     experiment import or prebound plot may replace the registered MCP path.
   - Against real OpenAI gpt-6-luna, assert the selected MLflow Experiment/Run,
     exact metric facts, the independent plot-only fact, an analysis connecting
     those observations, external server/Card/tool/Run/file provenance and
     citations, and queued completion. Inspect call/evidence records to prove
     the registered MCP tools ran and actual plot media reached the model;
     metadata URLs or the fixture harness fetching the image alone cannot pass.
     Assert deterministic facts directly rather than adding another LLM judge.
     Report bounded calls/tokens/reported reasoning usage and elapsed time.
   - Add a dedicated live-only task named
     `test:verification:mlflow:smoke:live` (planned command, not implemented yet).
     It selects only this scenario and provisions its Wyrd/Postgres and external
     service lifecycle independently of the native scenarios and TASK-007's
     compaction test. Use a separate explicit MLflow-live opt-in in addition to
     any generic provider-live setting. Unselected collection must neither
     import/install MLflow nor start services, demand credentials or make paid
     calls. The new task is not a dependency of core integration, verify/gate,
     CI or existing default/live-provider smoke aggregates. Defer optional
     MLflow dependencies to this isolated smoke setup.
     Explicit selection with missing services, capabilities or credentials
     reports a clear setup failure; unperformed live execution is never PASS.
     Stop and close every process/socket/storage fixture created by this run,
     including on failure; preserve user-supplied services. No automatic paid
     retry loop. Tier 1 opt-in real-service/live-provider compatibility smoke.

6. **Upload and inspect every supported Artifact format with four Agents**
   (REQ-021; consumes REQ-014–016 and discovery TASK-009).
   Extend the Python smoke owner with one top-level test per format, using
   conventional shared fixtures and read-kind parameterization where useful.
   Upload a tiny real Artifact through the public SDK. Register one Verifier
   with four requirements, each backed by its own Agent check: OpenAI Chat,
   OpenAI Responses, Anthropic Messages and Gemini GenerateContent. These are
   four tool-capable request dialects, not the existing five judging modes.
   Submit and wait through public queued verification. Give each Agent ordinary
   scoped tool/read permissions and instruct it to search/describe selected
   tools, list the uploaded file, download it to its own `/work`, and open that
   returned workspace path. No prebound media, direct Agent invocation, URL-only
   result or fixture-side read substitutes for the actual tool sequence.

   | Source formats | Required read kinds, each against all four checks |
   |---|---|
   | PNG, JPEG, GIF, TIFF | Image |
   | PDF | Image and text |
   | CSV, XLSX | Table and text |
   | Text, Markdown, JSON, HTML, DOCX, PPTX | Text |

   Expected facts live only in the fixture content and independent assertions,
   never filenames, metadata, prompt text or duplicate sources. Image facts
   require visual inspection; PDF image mode renders a selected page; HTML
   extracts text/structure without executing scripts or browser rendering.
   Native provider mocks inspect real media/text/cells and tool/source continuity
   before returning the answer. Assert all four requirement outcomes, expected
   content-derived facts, valid citations and completion. Tier 1 public Python →
   server/storage/gateway → Python journey. A canned correct answer without
   matching delivered content fails. Detailed crop/frame/page/cursor, denial and
   resource coverage stays with TASK-005 rather than duplicating its full matrix.
7. **Prove tool execution and model delivery through Bifrost** (REQ-021).
   For every scenario-6 case, explicitly enable the existing public gateway
   capture policy in `payload` mode selecting both `request` and `response`.
   Reuse existing scoped capture/binary-object permissions, isolate changes and
   restore them during fixture cleanup. Query through public Bifrost handles
   using existing harness visibility controls, not direct SQL, arbitrary sleeps
   or a new visibility-wait endpoint.
   Correlate execution/check, trace/span and gateway call using recorded IDs;
   timestamps or generic `wyrd_tool` span names cannot establish the association.
   Assert successful underlying `artifacts.download` and `artifacts.open` records,
   exact Artifact version/UID/path, downloaded workspace-source continuity,
   nonzero delivered output bytes/digest and model recipient.

   Inspect `bifrost.gateway.calls` request/response payloads and linked
   `bifrost.traces.spans`. Match the post-open request's tool call/result and
   actual native image content or selected text/cells. Resolve the existing typed
   binary references through their authorized payload-object read path; compare
   delivered bytes/digest, MIME type and dimensions to the selected image
   representation. Keep the original digest distinct: rendering, cropping or
   downscaling changes delivered bytes. Match the captured answer and final check
   result to the expected fact and valid citation. Missing/null capture,
   metadata-only mode, unresolved references, wrong-check/source correlation, or
   spans naming tools without delivered content fail the smoke. Reuse existing
   capture/redaction/storage; no body capture in span attributes or new capture
   mechanism. The evidence boundary is the recorded gateway request, not an
   independent upstream receipt or measurement of cognition. Tier 1 assertions
   apply identically in offline and live modes.
8. **Run the same format matrix live through explicit selection** (REQ-021).
   Deliver dedicated offline/live selectors through the existing smoke lifecycle.
   Live mode uses the same uploads, four-requirement Verifiers, tool path,
   Bifrost payload assertions and expected facts/citations as scenarios 6–7.
   Use documented supported tool/vision models for OpenAI Chat/Responses,
   Anthropic Messages and Gemini GenerateContent through managed credentials and
   the gateway. Jev/Gemini Decisions are not substitute inspection dialects;
   preserve the current live runner's Vertex credential-mode exclusion rather
   than adding a fifth dialect or new credential support.

   Default execution remains credential-free even when keys exist. Explicit full
   live selection requires all three provider credentials; missing access fails
   setup clearly and is reported unperformed, never PASS. Allow focused format/
   read-kind selections for diagnosis and label partial coverage explicitly.
   Record pass/fail/unperformed, actual model/dialect, measured requests/input/
   output/reported reasoning usage and elapsed time per format/read kind/check.
   Bound calls/output and use supported low reasoning effort; no silent model
   substitution, second judge or repeat-until-pass paid execution. A wrong answer
   fails even when delivery evidence is correct. Keep paid execution outside
   automatic CI/gate/default lanes and unrelated smoke/MLflow selection. Close
   run-owned resources and restore capture changes even on failure. Deliver
   runnable commands and mode/credential-selection checks; no paid calls are
   performed or authorized by this task revision. Tier 1 opt-in live journey and
   focused fixture/configuration checks.

## Verification owners and runners

Current baseline runner: `mise run test:verification:smoke`; it currently targets
only the existing five-provider case. Extend/register dedicated offline/live
selection through the same repository Postgres and py:setup lifecycle; document
the actual new commands when they exist, not invented runnable commands now.
The separate Artifact offline/live selectors in scenarios 6–8 and MLflow-live
command in scenario 5 are new deliverables, not an
existing runner. Verify with collection/selection tests and task dependency
inspection that ordinary suites cannot activate it, even with provider keys or
the native live flag present. Ensure the existing broad live smoke runner cannot
accidentally collect the paid Artifact matrix without its dedicated explicit
selection. Reuse existing service lifecycle/setup mechanisms;
record actual pinned MLflow/MCP versions and the one focused test selector when
implemented. Planning this scenario does not install services or authorize a
paid test run now.
New Python tests stay in the existing smoke owner. Record each new focused command
after the tests exist. For the existing named baseline, the exact focused command under its
provisioned lifecycle is:

```bash
mise exec -C sdks/wyrd-sdk-python -- uv run python -m pytest -q -rs -m smoke tests/smoke/test_verification_providers.py::test_five_providers_verify_one_service
```

Run Python format/lints/typecheck and the affected smoke fixtures; Rust format/
lints only if shared test harness/provider code changes. Integrated change review
runs required shipped-surface journeys and all eight tasks' evidence; this smoke
cannot replace those task-owned negative, language-lifetime or platform checks.

## Implementation evidence

- **Observed pre-fix defect caught during Scenario 1 execution:**
  - `crates/skald/skald-spec/src/context.rs` (`openai_image_tokens`) returned `SKALD_AGENT_422_CONTEXT_ACCOUNTING_UNSUPPORTED: image token bound is unknown for unrecognized OpenAI model 'gpt-6-luna'` on the post-open image turn. Added `gpt-6`, `gpt-6-mini`, and `gpt-6-nano` family recognition plus unit coverage in `openai_image_accounting_is_model_aware_and_strips_gateway_prefix` (`76348562a`).
- **Scenario 1 (Offline registered review consumes the recorded trial):**
  - `sdks/wyrd-sdk-python/tests/smoke/test_experiment_review.py` (`test_experiment_review_offline_consumes_latest_recorded_trial`), `sdks/wyrd-sdk-python/tests/smoke/_experiment_fixtures.py`, and checked-in fixtures `sdks/wyrd-sdk-python/tests/smoke/fixtures/experiment/{older_plot.png,older_table.csv,latest_plot.png,latest_table.csv}`.
  - Records two completed Runs in one Experiment (decoy older Run + latest Run) with real PNG plots and CSV Artifact files at identical logical paths, flushes Bifrost (`flush_bifrost(to="published")`), submits via `observe.submit` and waits via `wait_typed`/`details_typed`, asserts compact 3-control discovery (`wyrd_search_tools`, `wyrd_describe_tool`, `wyrd_tool`) with no prebound media, `/work` download + open continuity, mock validation of real delivered PNG dimensions/SHA-256 and CSV cells, exact latest Run selection, plot-only & table facts, valid citations, and agreement with `bifrost.experiments.artifacts` and `bifrost.storage.objects`.
- **Scenario 2 (Mode selection is explicit and narrow):**
  - `sdks/wyrd-sdk-python/tests/smoke/test_experiment_review.py` (`test_experiment_review_default_mode_ignores_provider_credentials_and_generic_live_flag`, `test_experiment_review_live_mode_requires_only_openai_key_without_secret_leakage`, `test_experiment_review_live_mode_pins_gpt_6_luna_and_rejects_expensive_overrides`, `test_mise_smoke_tasks_isolate_paid_lanes_from_default_and_broad_suites`).
- **Scenario 3 (Live interpretation of the same published material):**
  - `sdks/wyrd-sdk-python/tests/smoke/test_experiment_review.py` (`test_experiment_review_live_openai_gpt_6_luna`), wired to `mise run test:verification:experiment:smoke:live` (`WYRD_SMOKE_EXPERIMENT_LIVE=1`, pinned to `gpt-6-luna`, bounded iterations/output, low reasoning effort, usage/elapsed reporting, compact failure diagnostics, no automatic paid retry). **Live execution unperformed** (no authorized paid run in this environment; never claimed passed).
- **Scenario 4 (Integrated context path without paid inflation):**
  - Reused unchanged TASK-007 proof (`crates/wyrd/wyrd-server/tests/integration/pg_hosted_compaction.rs::hosted_inspect_compact_recover_and_reread_pinned_run`, passed 3/3 in `pg_hosted_compaction::` on `09291bd64a`; only `gpt-6` OpenAI image-model recognition was added to `wyrd-skald-spec/src/context.rs`, leaving compaction/session/journal paths unchanged).
- **Scenario 5 (Independent live MLflow external-MCP review):**
  - `sdks/wyrd-sdk-python/tests/smoke/_mlflow_lifecycle.py` (pinned `mlflow[mcp]==3.5.1` + `mcp-proxy==0.15.0`, lazy `importlib.import_module("mlflow")` only inside live recording, mutually exclusive `ExternalMlflowTarget | LocalMlflowProvisioning` config, Streamable HTTP pre-flight capability probe, managed `finally` teardown preserving external endpoints), `sdks/wyrd-sdk-python/tests/smoke/test_mlflow_external_mcp.py` (15 offline isolation/setup-failure/probe/model-pin/teardown tests + opt-in `test_mlflow_external_mcp_review_live` via `Mcp` Card, `ToolSource.mcp`, `observe.submit`/`wait`, and Bifrost call/media assertions), `sdks/wyrd-sdk-python/tests/smoke/README.md`, and `mise run test:verification:mlflow:smoke:live` (`WYRD_SMOKE_MLFLOW_LIVE=1`). **Live execution unperformed** (no authorized credentials/external MLflow service; never claimed passed).
- **Scenarios 6, 7, and 8 (13-format × 4-dialect Artifact matrix, Bifrost payload/binary capture proof, and opt-in live mode):**
  - `sdks/wyrd-sdk-python/tests/smoke/_artifact_fixtures.py` (tiny real bytes for PNG, JPEG, GIF, TIFF, PDF, CSV, XLSX, TXT, MD, JSON, HTML, DOCX, PPTX across 16 format × read-kind cases + 4-dialect content-validating native mock), `sdks/wyrd-sdk-python/tests/smoke/_bifrost_capture.py` (enables/restores `payload` capture for `request`+`response`, flushes Bifrost, correlates `bifrost.gateway.calls` and `bifrost.traces.spans` strictly by `gateway_call_id`, verifies `artifacts.download`/`artifacts.open` records and workspace/Artifact continuity, resolves `payload_object_refs` via `GET /v1/gateway/payload-objects/{digest}` with `X-Wyrd-Access-Token` comparing bytes/digest/MIME/dimensions while keeping original digest distinct for rendered images), and `sdks/wyrd-sdk-python/tests/smoke/test_artifact_formats.py` (13 top-level format tests covering all 16 format × read-kind cases × 4 dialects + 5 mode/credential/Vertex-exclusion/partial-coverage/content-isolation tests).
  - Wired to `mise run test:verification:artifacts:smoke` (offline) and `mise run test:verification:artifacts:smoke:live` (`WYRD_SMOKE_ARTIFACT_LIVE=1`). Narrowed `test:gateway:smoke:live:inner` in `mise.toml` to only `test_gateway_live_providers.py`, `test_prompt_live_providers.py`, and `test_verification_providers.py` so broad live sweeps cannot accidentally collect paid Experiment/Artifact/MLflow suites. **Live matrix execution unperformed** (no authorized paid run; never claimed passed).
- **Runnable owning commands delivered:**
  - `mise run test:verification:smoke` (unchanged baseline)
  - `mise run test:verification:experiment:smoke` / `mise run test:verification:experiment:smoke:live`
  - `mise run test:verification:artifacts:smoke` / `mise run test:verification:artifacts:smoke:live`
  - `mise run test:verification:mlflow:smoke:live`
- **Focused verification executed on `761a6d201` (all PASS; unchanged `wyrd-skald-spec` fmt/clippy/nextest passed on `70e04b520` and `test:verification:smoke:inner` 1/1 passed on `16aebcd4f`):**
  - `mise run py:format && mise run py:lints && mise run py:typecheck`
  - `mise exec -C sdks/wyrd-sdk-python -- uv run python -m pytest -q -rs tests/smoke/test_mlflow_external_mcp.py` -> `19 passed, 1 skipped in 4.89s` (includes `requested_model`/`resolved_model` readback SQL test, typed `Bifrost.sql(model=MlflowGatewayCallRow)` Variant decoding + raw-bytes guard, resolved binary plot-delivery linkage test, and live Streamable HTTP `tools/call` preflight retrieval test)
  - `scripts/postgres/with-test-postgres.sh -- bash -lc 'set -e; mise run db:migrate:all:inner; mise run test:verification:experiment:smoke:inner; mise run test:verification:artifacts:smoke:inner'`
    - `test:verification:experiment:smoke:inner`: `5 passed, 1 skipped`
    - `test:verification:artifacts:smoke:inner`: `24 passed in 151.67s` (64/64 checks reported via uncaptured `-s` JSON stdout including failure/unperformed paths, pixel-level visual fact decoding & negative decoy rejection)
- **Limitations:** Opt-in live paid lanes (`test:verification:experiment:smoke:live`, `test:verification:artifacts:smoke:live`, `test:verification:mlflow:smoke:live`) were not executed in this environment and are reported as unperformed rather than passed.
