"""Per-format Artifact inspection smoke tests across all four tool-capable dialects.

Uploads tiny valid real bytes for all 13 supported Artifact formats (17 format x
read-kind cases), registers one Verifier with 4 requirements (OpenAI Chat, OpenAI
Responses, Anthropic Messages, Gemini GenerateContent), submits and waits through
public queued ``observe.submit``, and verifies tool execution, workspace-source
continuity, delivered media/text/cells, and captured answers through Bifrost
gateway payload capture and trace spans.

Default mode is completely credential-free (even when provider keys or
``WYRD_SMOKE_LIVE=1`` are set). Live mode is activated exclusively by
``WYRD_SMOKE_ARTIFACT_LIVE=1`` and requires OpenAI, Anthropic, and Gemini
credentials (Vertex, Jev, and Gemini Decisions remain excluded).
"""

from __future__ import annotations

import os
import secrets
import time
from collections.abc import Iterator, Mapping
from contextlib import nullcontext
from dataclasses import dataclass
from pathlib import Path
from typing import Literal

import pytest
from wyrd.cards import CardRef, Cards
from wyrd.client import WyrdClient
from wyrd.gateway_admin import Gateway, GatewayOperation, ProviderAuth, ProviderDeployment
from wyrd.prompt import (
    AnthropicSettings,
    GeminiSettings,
    OpenAIResponsesSettings,
    OpenAISettings,
    Prompt,
)
from wyrd.state import WyrdState
from wyrd.testing import WyrdTestServer, cli
from wyrd.verify import (
    Agent,
    AgentRunConfig,
    Check,
    Execution,
    ExecutionRoute,
    Requirement,
    Service,
    ToolSource,
    Verifier,
)

from ._artifact_fixtures import (
    ALL_CASES,
    ALL_DIALECTS,
    ALL_FIXTURES,
    ArtifactFixtureSpec,
    ArtifactMockReceiver,
    Dialect,
    ReadKind,
    artifact_mock_upstream,
)
from ._bifrost_capture import (
    CheckTelemetry,
    payload_capture_enabled,
    verify_bifrost_capture_and_collect_telemetry,
)
from .conftest import API_KEY_HEADERS, CREDENTIAL_VARIABLES, model

ARTIFACT_LIVE_ENV = "WYRD_SMOKE_ARTIFACT_LIVE"
ARTIFACT_FORMATS_ENV = "WYRD_SMOKE_ARTIFACT_FORMATS"
ARTIFACT_READ_KINDS_ENV = "WYRD_SMOKE_ARTIFACT_READ_KINDS"

ArtifactProvider = Literal["openai", "anthropic", "gemini"]
ARTIFACT_PROVIDERS: tuple[ArtifactProvider, ...] = ("openai", "anthropic", "gemini")

ARTIFACT_TOOLS: tuple[str, ...] = (
    "artifacts.list_files",
    "artifacts.download",
    "artifacts.open",
)

# Bounded output and call limits shared by offline and live runs.
MAX_OUTPUT_TOKENS = 1024
MAX_ITERATIONS = 8
AGENT_TIMEOUT_MS = 60_000
WAIT_TIMEOUT_SECONDS = 120.0


@dataclass(frozen=True)
class SelectionPlan:
    """Resolved format x read-kind selection and explicit coverage label."""

    cases: tuple[tuple[str, ReadKind], ...]
    is_partial: bool
    label: str


@dataclass(frozen=True)
class LiveConfig:
    """Validated mode and credential configuration for the Artifact format matrix."""

    live: bool
    keys: dict[ArtifactProvider, str]
    models: dict[ArtifactProvider, str]
    dialects: tuple[Dialect, ...]


def is_artifact_live(env: Mapping[str, str] | None = None) -> bool:
    """Return True only when the dedicated ``WYRD_SMOKE_ARTIFACT_LIVE=1`` selector is set.

    Generic ``WYRD_SMOKE_LIVE=1`` and present provider credentials never activate
    live mode for the Artifact matrix.
    """
    source = os.environ if env is None else env
    return source.get(ARTIFACT_LIVE_ENV) == "1"


def resolve_live_config(env: Mapping[str, str] | None = None) -> LiveConfig:
    """Resolve mode, credentials, and models without ever echoing secret values.

    Raises:
        RuntimeError: When ``WYRD_SMOKE_ARTIFACT_LIVE=1`` is set and any of the
            three required provider credentials (OpenAI, Anthropic, Gemini) is
            missing. The error reports unperformed status and names only the
            missing environment variable names.
    """
    source = os.environ if env is None else env
    live = is_artifact_live(source)
    models: dict[ArtifactProvider, str] = {
        provider: source.get(f"WYRD_SMOKE_{provider.upper()}_MODEL") or model(provider)
        for provider in ARTIFACT_PROVIDERS
    }
    if not live:
        return LiveConfig(
            live=False,
            keys={provider: f"mock-{provider}-key" for provider in ARTIFACT_PROVIDERS},
            models=models,
            dialects=ALL_DIALECTS,
        )

    keys: dict[ArtifactProvider, str] = {}
    missing: list[str] = []
    for provider in ARTIFACT_PROVIDERS:
        found = next(
            (source[var] for var in CREDENTIAL_VARIABLES[provider] if source.get(var)), None
        )
        if found:
            keys[provider] = found
        else:
            missing.append(" or ".join(CREDENTIAL_VARIABLES[provider]))
    if missing:
        raise RuntimeError(
            f"live Artifact format smoke unperformed: missing required credentials "
            f"({', '.join(missing)})"
        )
    return LiveConfig(live=True, keys=keys, models=models, dialects=ALL_DIALECTS)


def resolve_selection(env: Mapping[str, str] | None = None) -> SelectionPlan:
    """Resolve optional focused format/read-kind selection with explicit coverage labeling."""
    source = os.environ if env is None else env
    raw_formats = source.get(ARTIFACT_FORMATS_ENV, "").strip()
    raw_kinds = source.get(ARTIFACT_READ_KINDS_ENV, "").strip()

    selected_formats = (
        {item.strip().lower() for item in raw_formats.split(",") if item.strip()}
        if raw_formats
        else set(ALL_FIXTURES)
    )
    selected_kinds = (
        {item.strip().lower() for item in raw_kinds.split(",") if item.strip()}
        if raw_kinds
        else {"image", "table", "text"}
    )

    unknown_formats = selected_formats - set(ALL_FIXTURES)
    if unknown_formats:
        raise ValueError(f"unknown formats in {ARTIFACT_FORMATS_ENV}: {sorted(unknown_formats)}")
    unknown_kinds = selected_kinds - {"image", "table", "text"}
    if unknown_kinds:
        raise ValueError(
            f"unknown read kinds in {ARTIFACT_READ_KINDS_ENV}: {sorted(unknown_kinds)}"
        )

    cases = tuple(
        (fmt, rk) for fmt, rk in ALL_CASES if fmt in selected_formats and rk in selected_kinds
    )
    is_partial = len(cases) < len(ALL_CASES)
    if is_partial:
        summary = ", ".join(f"{fmt}:{rk}" for fmt, rk in cases) or "none"
        label = f"partial ({len(cases)}/{len(ALL_CASES)} cases: {summary})"
    else:
        label = f"full ({len(ALL_CASES)}/{len(ALL_CASES)} cases)"
    return SelectionPlan(cases=cases, is_partial=is_partial, label=label)


@dataclass
class ArtifactSmokeEnv:
    """Shared verifying server, admin client, scoped reviewer client, and optional mock."""

    server: WyrdTestServer
    admin: WyrdClient
    reviewer: WyrdClient
    config: LiveConfig
    mock: ArtifactMockReceiver | None
    telemetry: list[CheckTelemetry]


def _deploy_artifact_provider(
    admin: WyrdClient, provider: ArtifactProvider, key: str, model_name: str
) -> None:
    cred_name = f"art-{provider}"
    view = cli.put_provider_credential(
        {"name": cred_name, "provider": provider, "source": {"managed_secret": {"secret": key}}},
        client=admin,
    )
    assert key not in str(view), f"credential view echoed secret for {provider}"
    header = API_KEY_HEADERS.get(provider)
    auth: ProviderAuth = (
        {"api_key_header": {"header": header, "credential": cred_name}}
        if header
        else {"bearer": {"credential": cred_name}}
    )
    capabilities: list[GatewayOperation] = (
        ["chat_completions", "responses"] if provider == "openai" else ["chat_completions"]
    )
    deployment: ProviderDeployment = {
        "name": provider,
        "adapter": provider,
        "auth": auth,
        "models": [model_name],
        "capabilities": capabilities,
    }
    Gateway(admin).put_deployment(deployment)


@pytest.fixture(scope="module")
def artifact_env() -> Iterator[ArtifactSmokeEnv]:
    """One verifying server with the 3 providers (4 tool-capable dialects) and scoped reviewer."""
    config = resolve_live_config()
    telemetry: list[CheckTelemetry] = []
    with (
        nullcontext() if config.live else artifact_mock_upstream() as mock,
        WyrdTestServer(
            mutate_env=False,
            verification_runtime=True,
            live_providers=config.live,
            provider_base_url=mock.url if mock else None,
        ) as server,
    ):
        admin = WyrdClient(
            server_url=server.base_url,
            credential=server.api_key,
            grpc_url=server.grpc_url,
        )
        for provider in ARTIFACT_PROVIDERS:
            _deploy_artifact_provider(
                admin, provider, config.keys[provider], config.models[provider]
            )

        permissions: list[str | dict[str, object]] = [
            {"resource": "verifier", "action": "run", "scope": "all"},
            {"resource": "verifier", "action": "read", "scope": "all"},
            {"resource": "cards", "action": "read", "scope": "all"},
            {"resource": "bifrost_query", "action": "read", "scope": "all"},
        ]
        for provider in ARTIFACT_PROVIDERS:
            permissions.append(
                {
                    "resource": "gateway",
                    "action": "invoke",
                    "scope": {
                        "gateway": {
                            "model": {
                                "deployment": provider,
                                "model": config.models[provider],
                            }
                        }
                    },
                }
            )
        for tool_name in ARTIFACT_TOOLS:
            permissions.append(
                {"resource": "tool", "action": "invoke", "scope": {"tool": tool_name}}
            )
        reviewer_key = server.scoped_api_key("artifact_inspector", permissions)
        reviewer = WyrdClient(
            server_url=server.base_url,
            credential=reviewer_key,
            grpc_url=server.grpc_url,
        )
        yield ArtifactSmokeEnv(
            server=server,
            admin=admin,
            reviewer=reviewer,
            config=config,
            mock=mock,
            telemetry=telemetry,
        )


def _agent_prompt_text(artifact_ref: CardRef, read_kind: ReadKind) -> str:
    """Build the neutral inspection instruction (never leaks filename or expected fact)."""
    return (
        f"Inspect the uploaded Artifact Card ARTIFACT_CARD=Artifact/"
        f"{artifact_ref.name}@{artifact_ref.version} using READ_KIND={read_kind}.\n"
        "You must:\n"
        "1. Discover the Artifact tools with wyrd_search_tools and inspect their schemas "
        "with wyrd_describe_tool.\n"
        "2. Call artifacts.list_files via wyrd_tool to list the Artifact's files.\n"
        "3. Call artifacts.download via wyrd_tool to download the file to /work/inspected/<name>.\n"
        f"4. Call artifacts.open via wyrd_tool on the returned /work workspace path with "
        f'selection {{"{read_kind}": {{}}}}.\n'
        "5. Report the exact SIG-### marker observed inside the opened content in your Verdict "
        "reason, and cite the reference returned by artifacts.open."
    )


def _build_four_dialect_verifier(
    name: str,
    artifact_ref: CardRef,
    read_kind: ReadKind,
    config: LiveConfig,
) -> Verifier:
    """Build one Verifier with 4 requirements, one per tool-capable request dialect."""
    prompt_text = _agent_prompt_text(artifact_ref, read_kind)
    run_cfg = AgentRunConfig(max_iterations=MAX_ITERATIONS, timeout_ms=AGENT_TIMEOUT_MS)
    sources = [ToolSource.wyrd(only=list(ARTIFACT_TOOLS))]

    agents: dict[Dialect, Agent] = {
        "openai_chat": Agent(
            f"{name}-openai-chat",
            prompt=Prompt.openai_chat(
                config.models["openai"],
                messages=prompt_text,
                response_format="verdict",
                model_settings=OpenAISettings(
                    max_completion_tokens=MAX_OUTPUT_TOKENS,
                    reasoning_effort="low",
                ),
            ),
            tool_sources=sources,
            run_config=run_cfg,
            execution_route=ExecutionRoute.wyrd_gateway(deployment="openai"),
        ),
        "openai_responses": Agent(
            f"{name}-openai-responses",
            prompt=Prompt.openai_responses(
                config.models["openai"],
                messages=prompt_text,
                response_format="verdict",
                model_settings=OpenAIResponsesSettings(
                    max_output_tokens=MAX_OUTPUT_TOKENS,
                    reasoning={"effort": "low"},
                ),
            ),
            tool_sources=sources,
            run_config=run_cfg,
            execution_route=ExecutionRoute.wyrd_gateway(deployment="openai"),
        ),
        "anthropic_messages": Agent(
            f"{name}-anthropic-messages",
            prompt=Prompt.anthropic(
                config.models["anthropic"],
                messages=prompt_text,
                response_format="verdict",
                model_settings=AnthropicSettings(max_tokens=MAX_OUTPUT_TOKENS),
            ),
            tool_sources=sources,
            run_config=run_cfg,
            execution_route=ExecutionRoute.wyrd_gateway(deployment="anthropic"),
        ),
        "gemini_generate_content": Agent(
            f"{name}-gemini-generate-content",
            prompt=Prompt.gemini(
                config.models["gemini"],
                messages=prompt_text,
                response_format="verdict",
                model_settings=GeminiSettings(
                    generation_config={
                        "max_output_tokens": MAX_OUTPUT_TOKENS,
                        "thinking_config": {"thinking_budget": 128},
                    }
                ),
            ),
            tool_sources=sources,
            run_config=run_cfg,
            execution_route=ExecutionRoute.wyrd_gateway(deployment="gemini"),
        ),
    }

    requirements = [
        Requirement(
            dialect,
            f"Inspect the uploaded Artifact with {read_kind} read kind and report its marker.",
            Check.agent(agent),
        )
        for dialect, agent in agents.items()
    ]
    return Verifier(name, inputs={"trigger": str}, requirements=requirements, decide="all")


def _run_format_case(
    env: ArtifactSmokeEnv,
    tmp_path: Path,
    fixture: ArtifactFixtureSpec,
    read_kind: ReadKind,
) -> None:
    """Upload ``fixture``, run all 4 dialect checks via queued submit/wait, and verify Bifrost."""
    selection = resolve_selection()
    if (fixture.fmt, read_kind) not in selection.cases:
        msg = f"{fixture.fmt}:{read_kind} excluded by selection ({selection.label})"
        pytest.skip(msg)  # ty: ignore[too-many-positional-arguments]

    suffix = secrets.token_hex(4)
    artifact_dir = tmp_path / f"art-{fixture.fmt}-{read_kind}-{suffix}"
    artifact_dir.mkdir(parents=True, exist_ok=True)
    file_path = artifact_dir / fixture.filename
    file_path.write_bytes(fixture.content_bytes)

    artifact_name = f"smoke-{fixture.fmt}-{read_kind}-{suffix}"
    artifact_ref = Cards(env.admin).upload_artifact(
        file_path,
        {"name": artifact_name, "version": "1.0.0"},
    )
    assert artifact_ref.uid is not None
    env.server.flush_bifrost(to="published")

    verifier_name = f"inspect-{fixture.fmt}-{read_kind}-{suffix}"
    service_name = f"svc-{fixture.fmt}-{read_kind}-{suffix}"
    verifier = _build_four_dialect_verifier(verifier_name, artifact_ref, read_kind, env.config)
    service = Service(service_name, "1.0.0").verified_by([verifier])
    WyrdState.declare(service, client=env.admin)
    bundle_dir = (
        Cards(env.admin)
        .pull(
            CardRef("Service", service_name, "1.0.0"),
            tmp_path / f"bundle-{suffix}",
        )
        .destination
    )
    reviewer_state = WyrdState.from_path(bundle_dir, env.reviewer)

    if env.mock is not None:
        env.mock.active_fixture = fixture
        env.mock.clear()

    start = time.monotonic()
    with payload_capture_enabled(env.admin):
        with reviewer_state.run() as run:
            execution = run.observe.submit(verifier_name, trigger="inspect")
            assert isinstance(execution, Execution), f"expected queued Execution, got {execution!r}"
            result = execution.wait(WAIT_TIMEOUT_SECONDS)
            details = execution.details()
            run_id = run.run_id
    elapsed = time.monotonic() - start

    # Scenario 6 assertions: all 4 requirements passed with expected fact and valid citation.
    assert result.verdict == "passed", result.requirements
    reqs_by_id = {item["id"]: item for item in result.requirements}
    assert set(reqs_by_id) == set(ALL_DIALECTS), reqs_by_id
    for dialect in ALL_DIALECTS:
        item = reqs_by_id[dialect]
        assert item["outcome"] == "passed", (dialect, item)
        assert fixture.expected_fact in item["reason"], (
            f"{dialect} ({fixture.fmt}:{read_kind}) missing expected fact "
            f"{fixture.expected_fact!r} in reason: {item['reason']!r}"
        )
        if fixture.decoy_text is not None:
            assert fixture.decoy_text not in item["reason"], (
                f"{dialect} ({fixture.fmt}:{read_kind}) leaked script decoy {fixture.decoy_text!r}"
            )
        citations = item.get("citations") or []
        assert len(citations) >= 1, (dialect, item)
        assert "rejected_citations" not in item, (dialect, item)

    # Scenario 7 assertions: Bifrost gateway payload capture, spans, and binary object verification.
    records = verify_bifrost_capture_and_collect_telemetry(
        server=env.server,
        admin=env.admin,
        run_id=run_id,
        details=details,
        artifact_ref=artifact_ref,
        fixture=fixture,
        read_kind=read_kind,
        elapsed_seconds=elapsed,
        coverage="partial" if selection.is_partial else "full",
    )
    env.telemetry.extend(records)
    assert len(records) == 4
    assert all(rec.status == "pass" and rec.requests >= 2 for rec in records)


# ---------------------------------------------------------------------------
# Scenario 6 + 7: One top-level test per supported Artifact format (13 formats,
# 17 format x read-kind cases).
# ---------------------------------------------------------------------------


@pytest.mark.smoke
def test_artifact_png(artifact_env: ArtifactSmokeEnv, tmp_path: Path) -> None:
    _run_format_case(artifact_env, tmp_path, ALL_FIXTURES["png"], "image")


@pytest.mark.smoke
def test_artifact_jpeg(artifact_env: ArtifactSmokeEnv, tmp_path: Path) -> None:
    _run_format_case(artifact_env, tmp_path, ALL_FIXTURES["jpeg"], "image")


@pytest.mark.smoke
def test_artifact_gif(artifact_env: ArtifactSmokeEnv, tmp_path: Path) -> None:
    _run_format_case(artifact_env, tmp_path, ALL_FIXTURES["gif"], "image")


@pytest.mark.smoke
def test_artifact_tiff(artifact_env: ArtifactSmokeEnv, tmp_path: Path) -> None:
    _run_format_case(artifact_env, tmp_path, ALL_FIXTURES["tiff"], "image")


@pytest.mark.smoke
@pytest.mark.parametrize("read_kind", ["image", "text"])
def test_artifact_pdf(artifact_env: ArtifactSmokeEnv, tmp_path: Path, read_kind: ReadKind) -> None:
    _run_format_case(artifact_env, tmp_path, ALL_FIXTURES["pdf"], read_kind)


@pytest.mark.smoke
@pytest.mark.parametrize("read_kind", ["table", "text"])
def test_artifact_csv(artifact_env: ArtifactSmokeEnv, tmp_path: Path, read_kind: ReadKind) -> None:
    _run_format_case(artifact_env, tmp_path, ALL_FIXTURES["csv"], read_kind)


@pytest.mark.smoke
@pytest.mark.parametrize("read_kind", ["table", "text"])
def test_artifact_xlsx(artifact_env: ArtifactSmokeEnv, tmp_path: Path, read_kind: ReadKind) -> None:
    _run_format_case(artifact_env, tmp_path, ALL_FIXTURES["xlsx"], read_kind)


@pytest.mark.smoke
def test_artifact_txt(artifact_env: ArtifactSmokeEnv, tmp_path: Path) -> None:
    _run_format_case(artifact_env, tmp_path, ALL_FIXTURES["txt"], "text")


@pytest.mark.smoke
def test_artifact_md(artifact_env: ArtifactSmokeEnv, tmp_path: Path) -> None:
    _run_format_case(artifact_env, tmp_path, ALL_FIXTURES["md"], "text")


@pytest.mark.smoke
def test_artifact_json(artifact_env: ArtifactSmokeEnv, tmp_path: Path) -> None:
    _run_format_case(artifact_env, tmp_path, ALL_FIXTURES["json"], "text")


@pytest.mark.smoke
def test_artifact_html(artifact_env: ArtifactSmokeEnv, tmp_path: Path) -> None:
    _run_format_case(artifact_env, tmp_path, ALL_FIXTURES["html"], "text")


@pytest.mark.smoke
def test_artifact_docx(artifact_env: ArtifactSmokeEnv, tmp_path: Path) -> None:
    _run_format_case(artifact_env, tmp_path, ALL_FIXTURES["docx"], "text")


@pytest.mark.smoke
def test_artifact_pptx(artifact_env: ArtifactSmokeEnv, tmp_path: Path) -> None:
    _run_format_case(artifact_env, tmp_path, ALL_FIXTURES["pptx"], "text")


# ---------------------------------------------------------------------------
# Scenario 8: Mode isolation, missing-credential failures, Vertex exclusion,
# and partial-selection labeling (credential-free, zero live calls).
# ---------------------------------------------------------------------------


def test_artifact_default_mode_is_isolated_from_provider_keys_and_generic_live_flag() -> None:
    env = {
        "WYRD_SMOKE_LIVE": "1",
        "OPENAI_API_KEY": "sk-secret-openai-value",
        "ANTHROPIC_API_KEY": "sk-secret-anthropic-value",
        "GOOGLE_API_KEY": "secret-gemini-value",
    }
    assert is_artifact_live(env) is False
    config = resolve_live_config(env)
    assert config.live is False
    assert config.keys == {
        "openai": "mock-openai-key",
        "anthropic": "mock-anthropic-key",
        "gemini": "mock-gemini-key",
    }


def test_artifact_live_mode_missing_credentials_fails_clearly_without_leaking_secrets() -> None:
    present_secret = "sk-do-not-leak-this-openai-secret"
    env = {
        ARTIFACT_LIVE_ENV: "1",
        "OPENAI_API_KEY": present_secret,
    }
    with pytest.raises(RuntimeError) as exc_info:
        resolve_live_config(env)
    message = str(exc_info.value)
    assert "unperformed" in message
    assert "ANTHROPIC_API_KEY" in message
    assert "GOOGLE_API_KEY" in message
    assert present_secret not in message


def test_artifact_matrix_excludes_vertex_jev_and_gemini_decisions() -> None:
    config = resolve_live_config({})
    assert set(config.dialects) == {
        "openai_chat",
        "openai_responses",
        "anthropic_messages",
        "gemini_generate_content",
    }
    assert "vertex" not in config.keys
    assert "jev" not in config.keys
    assert all(
        "vertex" not in d and "jev" not in d and "decision" not in d for d in config.dialects
    )
    assert len(ALL_FIXTURES) == 13
    assert len(ALL_CASES) == 16


def test_artifact_partial_selection_labels_coverage_explicitly() -> None:
    full = resolve_selection({})
    assert full.is_partial is False
    assert full.label == "full (16/16 cases)"

    partial_fmt = resolve_selection({ARTIFACT_FORMATS_ENV: "png,pdf"})
    assert partial_fmt.is_partial is True
    assert partial_fmt.cases == (("png", "image"), ("pdf", "image"), ("pdf", "text"))
    assert partial_fmt.label.startswith("partial (3/16 cases:")

    partial_kind = resolve_selection({ARTIFACT_READ_KINDS_ENV: "table"})
    assert partial_kind.is_partial is True
    assert partial_kind.cases == (("csv", "table"), ("xlsx", "table"))
    assert partial_kind.label.startswith("partial (2/16 cases:")


def test_artifact_fixture_facts_live_only_in_content_not_filenames_or_prompts() -> None:
    for spec in ALL_FIXTURES.values():
        assert spec.expected_fact not in spec.filename
        ref = CardRef("Artifact", f"smoke-{spec.fmt}", "1.0.0")
        for rk in spec.read_kinds:
            prompt = _agent_prompt_text(ref, rk)
            assert spec.expected_fact not in prompt
            assert spec.filename not in prompt
