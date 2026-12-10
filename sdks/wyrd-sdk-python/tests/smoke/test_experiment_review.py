"""Experiment review smoke tests (offline mock, mode selection, and opt-in live lane).

Covers:
- Offline registered review consuming the latest recorded Experiment trial
  through public ``observe.submit`` + wait, compact hosted tool discovery, ``/work``
  download + open, real PNG/CSV inspection, and Bifrost artifact/object agreement.
- Explicit, narrow, secret-free mode selection: default mode uses mocks even when
  provider keys or ``WYRD_SMOKE_LIVE=1`` are set; explicit live mode requires only
  ``OPENAI_API_KEY`` and pins OpenAI ``gpt-6-luna``.
- Explicit opt-in live lane (``WYRD_SMOKE_EXPERIMENT_LIVE=1``) running the
  identical public journey against OpenAI ``gpt-6-luna`` with bounded calls/output,
  low reasoning effort, usage reporting, and no automatic paid retry.
"""

from __future__ import annotations

import os
from pathlib import Path

import pytest
import tomllib

from ._experiment_fixtures import (
    COMPACT_DISCOVERY_CONTROLS,
    EXPERIMENT_LIVE_MODE,
    EXPERIMENT_LIVE_MODEL,
    LATEST_TRIAL,
    REQUIRED_REVIEW_TOOLS,
    WORK_PLOT_DESTINATION,
    parse_png_dimensions,
    resolve_experiment_review_config,
    run_experiment_review_journey,
)


@pytest.mark.smoke
def test_experiment_review_offline_consumes_latest_recorded_trial() -> None:
    """Scenario 1: offline queued review discovers latest Run, downloads to /work, and inspects media/table."""
    config = resolve_experiment_review_config(env={})
    assert config.live is False
    assert config.model == EXPERIMENT_LIVE_MODEL

    outcome = run_experiment_review_journey(config)

    assert outcome.recorder is not None
    assert outcome.recorder.refusal_reason is None
    assert outcome.recorder.initial_offered_tools == list(COMPACT_DISCOVERY_CONTROLS)
    assert outcome.recorder.initial_had_prebound_media is False
    assert set(REQUIRED_REVIEW_TOOLS) <= set(outcome.recorder.discovered_tools)
    assert set(REQUIRED_REVIEW_TOOLS) <= set(outcome.recorder.described_tools)
    assert outcome.recorder.selected_run_id == outcome.latest_run_id
    assert outcome.recorder.downloaded_workspace_path == WORK_PLOT_DESTINATION
    assert outcome.recorder.delivered_image_sha256 == LATEST_TRIAL.plot_sha256()
    assert outcome.recorder.delivered_image_dimensions == parse_png_dimensions(
        LATEST_TRIAL.plot_path.read_bytes()
    )
    assert len(outcome.recorder.delivered_table_rows) == 3
    assert outcome.usage.requests >= 7
    assert outcome.usage.input_tokens > 0
    assert outcome.usage.output_tokens > 0
    assert outcome.usage.elapsed_seconds >= 0.0


def test_experiment_review_default_mode_uses_mock_even_with_provider_keys() -> None:
    """Scenario 2: default mode uses mocks even when all provider keys and WYRD_SMOKE_LIVE=1 are set."""
    env = {
        "OPENAI_API_KEY": "sk-dummy-openai-secret",
        "ANTHROPIC_API_KEY": "sk-dummy-anthropic-secret",
        "GOOGLE_API_KEY": "dummy-google-secret",
        "GEMINI_API_KEY": "dummy-gemini-secret",
        "TYPESAFE_API_KEY": "dummy-jev-secret",
        "WYRD_SMOKE_LIVE": "1",
        "WYRD_SMOKE_OPENAI_MODEL": "gpt-5",
    }
    config = resolve_experiment_review_config(env=env)
    assert config.live is False
    assert config.model == EXPERIMENT_LIVE_MODEL
    assert config.api_key != env["OPENAI_API_KEY"]


def test_experiment_review_live_mode_requires_only_openai_key_without_leaking_secrets() -> None:
    """Scenario 2: explicit live mode requires OPENAI_API_KEY only and never leaks secret values."""
    decoy_secret = "sk-anthropic-must-not-leak-98765"
    with pytest.raises(RuntimeError) as missing:
        resolve_experiment_review_config(
            env={
                EXPERIMENT_LIVE_MODE: "1",
                "ANTHROPIC_API_KEY": decoy_secret,
            }
        )
    message = str(missing.value)
    assert "OPENAI_API_KEY" in message
    assert decoy_secret not in message
    assert "ANTHROPIC_API_KEY" not in message

    # With only OPENAI_API_KEY set, no Anthropic/Gemini/Jev keys are needed.
    live_config = resolve_experiment_review_config(
        env={
            EXPERIMENT_LIVE_MODE: "1",
            "OPENAI_API_KEY": "sk-openai-only-test-key",
        }
    )
    assert live_config.live is True
    assert live_config.model == EXPERIMENT_LIVE_MODEL
    assert live_config.api_key == "sk-openai-only-test-key"


def test_experiment_review_live_mode_pins_gpt_6_luna_and_rejects_model_override() -> None:
    """Scenario 2: explicit live mode pins gpt-6-luna and rejects more expensive model overrides."""
    secret_val = "sk-openai-never-echo-12345"
    for var, bad_model in (
        ("WYRD_SMOKE_OPENAI_MODEL", "gpt-5"),
        ("WYRD_SMOKE_OPENAI_MODEL", "o3"),
        ("WYRD_SMOKE_EXPERIMENT_MODEL", "gpt-5.4-pro"),
    ):
        with pytest.raises(ValueError) as refused:
            resolve_experiment_review_config(
                env={
                    EXPERIMENT_LIVE_MODE: "1",
                    "OPENAI_API_KEY": secret_val,
                    var: bad_model,
                }
            )
        message = str(refused.value)
        assert EXPERIMENT_LIVE_MODEL in message
        assert var in message
        assert secret_val not in message

    # Setting the override to the pinned model itself is accepted.
    pinned = resolve_experiment_review_config(
        env={
            EXPERIMENT_LIVE_MODE: "1",
            "OPENAI_API_KEY": secret_val,
            "WYRD_SMOKE_OPENAI_MODEL": EXPERIMENT_LIVE_MODEL,
        }
    )
    assert pinned.live is True
    assert pinned.model == EXPERIMENT_LIVE_MODEL


@pytest.mark.smoke
def test_experiment_review_live_openai_gpt_6_luna() -> None:
    """Scenario 3: opt-in live interpretation lane against OpenAI gpt-6-luna."""
    if os.environ.get(EXPERIMENT_LIVE_MODE) != "1":
        pytest.skip(f"experiment review live smoke requires {EXPERIMENT_LIVE_MODE}=1")  # ty: ignore[too-many-positional-arguments]

    config = resolve_experiment_review_config()
    assert config.live is True
    assert config.model == EXPERIMENT_LIVE_MODEL

    outcome = run_experiment_review_journey(config)
    assert outcome.recorder is None
    assert outcome.usage.requests >= 1
    assert outcome.usage.input_tokens > 0
    assert outcome.usage.output_tokens > 0
    assert outcome.usage.elapsed_seconds > 0.0
    print(
        f"experiment_review_live model={config.model} requests={outcome.usage.requests} "
        f"input_tokens={outcome.usage.input_tokens} output_tokens={outcome.usage.output_tokens} "
        f"reasoning_tokens={outcome.usage.reasoning_tokens} "
        f"elapsed_seconds={outcome.usage.elapsed_seconds:.2f}"
    )


def test_mise_smoke_tasks_isolate_paid_lanes_from_default_and_broad_suites() -> None:
    """Repository mise tasks keep paid Experiment, Artifact, and MLflow lanes strictly isolated."""
    repo_root = Path(__file__).resolve().parents[4]
    tasks = tomllib.loads((repo_root / "mise.toml").read_text(encoding="utf-8"))["tasks"]

    broad_live_run = str(tasks["test:gateway:smoke:live:inner"]["run"])
    assert "test_experiment_review.py" not in broad_live_run
    assert "test_artifact_formats.py" not in broad_live_run
    assert "test_mlflow_external_mcp.py" not in broad_live_run
    assert not broad_live_run.rstrip().endswith("tests/smoke")

    paid_tasks = {
        "test:verification:experiment:smoke:live": ("WYRD_SMOKE_EXPERIMENT_LIVE", "1"),
        "test:verification:artifacts:smoke:live": ("WYRD_SMOKE_ARTIFACT_LIVE", "1"),
        "test:verification:mlflow:smoke:live": ("WYRD_SMOKE_MLFLOW_LIVE", "1"),
    }
    for task_name, (env_var, env_val) in paid_tasks.items():
        assert task_name in tasks, f"missing owning mise task {task_name}"
        inner = tasks[f"{task_name}:inner"]
        assert inner.get("env", {}).get(env_var) == env_val
        assert "WYRD_SMOKE_LIVE" not in inner.get("env", {})

    for aggregate in ("gate", "test:verification:smoke", "py:test:unit", "test:gateway:smoke:live"):
        if aggregate not in tasks:
            continue
        deps = set(tasks[aggregate].get("depends", []))
        run_cmd = str(tasks[aggregate].get("run", ""))
        for paid in paid_tasks:
            assert paid not in deps, f"{aggregate} must not depend on {paid}"
            assert paid not in run_cmd, f"{aggregate} must not invoke {paid}"
