# Wyrd Python Verification & Provider Smoke Suite

This directory holds opt-in live provider smokes and offline-default connected
verification smoke tests for `wyrd-sdk-python`.

## Mode Selection & Cost Controls

- **Offline by default.** Default runs use `WyrdTestServer`, repository
  PostgreSQL, Bifrost, storage, and native provider mocks. Exporting provider
  credentials alone never activates live mode.
- **Explicit live opt-in.**
  - Existing five-provider / gateway live smoke (`mise run test:gateway:smoke:live`)
    uses `WYRD_SMOKE_LIVE=1` and targets only `test_gateway_live_providers.py`,
    `test_prompt_live_providers.py`, and `test_verification_providers.py`.
  - Native Experiment review live smoke (`mise run test:verification:experiment:smoke:live`)
    requires `WYRD_SMOKE_EXPERIMENT_LIVE=1` + `OPENAI_API_KEY` (pins `gpt-6-luna` only).
  - 13-format × 4-dialect Artifact matrix live smoke (`mise run test:verification:artifacts:smoke:live`)
    requires `WYRD_SMOKE_ARTIFACT_LIVE=1` + `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`,
    and `GOOGLE_API_KEY`/`GEMINI_API_KEY` (Vertex excluded; supports partial
    selection via `WYRD_SMOKE_ARTIFACT_FORMATS` / `WYRD_SMOKE_ARTIFACT_READ_KINDS`
    or `pytest -k`).
  - The independent MLflow external-MCP live smoke (`mise run test:verification:mlflow:smoke:live`)
    requires `WYRD_SMOKE_MLFLOW_LIVE=1` + `OPENAI_API_KEY`. Setting
    `WYRD_SMOKE_LIVE=1` or `OPENAI_API_KEY` without `WYRD_SMOKE_MLFLOW_LIVE=1`
    leaves the MLflow live test skipped and never imports `mlflow` or starts
    external services.
- **Model pinning & bounds.**
  - The native Experiment review and MLflow external-MCP live smokes pin
    OpenAI `gpt-6-luna` only (`WYRD_SMOKE_OPENAI_MODEL` overrides to any other
    model are rejected before any call is made).
  - Requests use bounded `max_output_tokens`, `reasoning.effort = "low"`,
    bounded `AgentRunConfig.max_iterations`, no automatic paid retry loop, and
    no second LLM judge. Each live run emits aggregate request/token/reasoning
    usage and elapsed time.
- **Secrets.** Provider keys come from standard environment variables
  (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GOOGLE_API_KEY`/`GEMINI_API_KEY`,
  `TYPESAFE_API_KEY`) and are stored via Wyrd's managed secret / KMS path.
  Credential values are never logged or included in skip/failure messages.

## Smoke Lanes

| Module | Scope | Offline command | Live command / opt-in |
|---|---|---|---|
| `test_verification_providers.py` | Existing five-provider `observe.verify` baseline | `mise run test:verification:smoke` | `mise run test:gateway:smoke:live` (`WYRD_SMOKE_LIVE=1`) |
| `test_gateway_live_providers.py`, `test_prompt_live_providers.py` | Direct gateway & prompt live provider checks | — | `mise run test:gateway:smoke:live` (provider keys) |
| `test_experiment_review.py` | Queued `observe.submit` Experiment review (latest vs decoy Run, compact discovery, plot + CSV Artifact) | `mise run test:verification:experiment:smoke` | `mise run test:verification:experiment:smoke:live` (`WYRD_SMOKE_EXPERIMENT_LIVE=1` + `OPENAI_API_KEY`) |
| `test_artifact_formats.py` | 13 formats (16 format × read-kind cases) × 4 dialects + Bifrost payload/binary capture proof | `mise run test:verification:artifacts:smoke` | `mise run test:verification:artifacts:smoke:live` (`WYRD_SMOKE_ARTIFACT_LIVE=1` + 3 provider keys) |
| `test_mlflow_external_mcp.py` | Isolated MLflow tracking + external Streamable HTTP MCP live journey + offline isolation/probe/teardown unit tests | `mise exec -C sdks/wyrd-sdk-python -- uv run python -m pytest -q -rs tests/smoke/test_mlflow_external_mcp.py` | `mise run test:verification:mlflow:smoke:live` (`WYRD_SMOKE_MLFLOW_LIVE=1` + `OPENAI_API_KEY`) |

## Isolated MLflow External-MCP Live Smoke

`test_mlflow_external_mcp.py` proves that a queued Wyrd Verifier Agent can
inspect an external MLflow Experiment/Run, its metrics, and a logged PNG plot
exclusively through an ordinary registered `Mcp` Card (`ToolSource.mcp`) and
Wyrd's admitted remote-content reader (`artifacts.open`), without importing the
Run into native Wyrd tracking or adding an MLflow-specific adapter.

### Pinned Versions

Managed local provisioning pins both external components in `_mlflow_lifecycle.py`:

- **MLflow tracking + official MCP server:** `mlflow[mcp]==3.5.1`
- **External stdio-to-Streamable-HTTP transport proxy:** `mcp-proxy==0.15.0`

Wyrd connects strictly to **Streamable HTTP** (`http://` or `https://`) MCP
endpoints and never spawns stdio MCP subprocesses. Because MLflow's official
`mlflow mcp run` server speaks `stdio` by default, managed local provisioning
wraps it behind the standard external `mcp-proxy` transport bridge on
`127.0.0.1`.

### Running with User-Supplied External Services

Supply both endpoints (they are preserved untouched on teardown):

```bash
export OPENAI_API_KEY="..."
export WYRD_SMOKE_MLFLOW_LIVE=1
export WYRD_SMOKE_MLFLOW_TRACKING_URI="http://127.0.0.1:5000"
export WYRD_SMOKE_MLFLOW_MCP_URL="http://127.0.0.1:8080/mcp"

mise exec -C sdks/wyrd-sdk-python -- \
  uv run python -m pytest -q -rs -m smoke tests/smoke/test_mlflow_external_mcp.py::test_mlflow_external_mcp_review_live
```

### Running with Managed Local Provisioning

To let `_mlflow_lifecycle.py` start an isolated SQLite-backed `mlflow server`
and `mcp-proxy` wrapping `mlflow mcp run` (requires `uvx` on `PATH` and
`mlflow[mcp]==3.5.1` available to the test Python environment):

```bash
export OPENAI_API_KEY="..."
export WYRD_SMOKE_MLFLOW_LIVE=1
export WYRD_SMOKE_MLFLOW_PROVISION=1

mise run test:verification:mlflow:smoke:live
```

### Pre-Flight Capability Check & Teardown

Before spending any provider call, `probe_streamable_http_capabilities` runs a
Streamable HTTP `initialize` + `tools/list` check against the MCP endpoint and
fails setup clearly (`MlflowSmokeSetupError`) if:

- the URL is not `http://`/`https://` or returns non-MCP content (such as the
  MLflow tracking UI HTML), or
- the discovered tool list lacks experiment/Run queries, metric queries, or
  usable plot/artifact content retrieval (metadata listing alone is refused).

Managed processes (`mlflow server` and `mcp-proxy`) and their temporary SQLite
and artifact directories are always terminated and deleted in `finally` blocks,
even when setup or assertions fail. User-supplied services are never stopped or
modified.

### Running Offline Isolation & Teardown Checks

No credentials, PostgreSQL, or `mlflow` package are required:

```bash
mise exec -C sdks/wyrd-sdk-python -- \
  uv run python -m pytest -q -rs tests/smoke/test_mlflow_external_mcp.py
```
