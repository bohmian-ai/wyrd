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

import json
import os
import statistics
from datetime import UTC, datetime, timedelta
from pathlib import Path

import pytest
import tomllib

from ._experiment_fixtures import (
    COMPACT_DISCOVERY_CONTROLS,
    EXPERIMENT_LIVE_MODE,
    EXPERIMENT_LIVE_MODEL,
    LATEST_TRIAL,
    REQUIRED_REVIEW_TOOLS,
    REVIEW_PROMPT_SHA256,
    WORK_PLOT_DESTINATION,
    ExperimentReviewFailure,
    _ReviewGatewayCallRow,
    build_benchmark_scorecard,
    format_benchmark_scorecard,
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
    """Scenario 3: opt-in live interpretation lane against OpenAI gpt-6-luna.

    Set ``WYRD_SMOKE_EXPERIMENT_TRIALS=3`` to run multiple independent benchmark
    trials and print pass rate plus median/min-max turns, input tokens, and elapsed
    time (never retries failed trials).
    """
    if os.environ.get(EXPERIMENT_LIVE_MODE) != "1":
        pytest.skip(f"experiment review live smoke requires {EXPERIMENT_LIVE_MODE}=1")  # ty: ignore[too-many-positional-arguments]

    config = resolve_experiment_review_config()
    assert config.live is True
    assert config.model == EXPERIMENT_LIVE_MODEL

    trials = int(os.environ.get("WYRD_SMOKE_EXPERIMENT_TRIALS", "1"))
    assert trials >= 1, "WYRD_SMOKE_EXPERIMENT_TRIALS must be >= 1"

    passed = 0
    turns_list: list[int] = []
    tokens_list: list[int] = []
    cached_list: list[int] = []
    uncached_list: list[int] = []
    costs_list: list[float] = []
    elapsed_list: list[float] = []
    trial_records: list[dict[str, object]] = []
    failures: list[str] = []

    for trial in range(1, trials + 1):
        trial_usage = None
        trial_error: str | None = None
        try:
            outcome = run_experiment_review_journey(config)
            assert outcome.recorder is None
            assert outcome.usage.requests >= 1
            assert outcome.usage.input_tokens > 0
            assert outcome.usage.output_tokens > 0
            assert outcome.usage.elapsed_seconds > 0.0
            passed += 1
            trial_usage = outcome.usage
        except AssertionError as exc:
            trial_error = str(exc)
            failures.append(f"trial {trial}/{trials}: {exc}")
            if isinstance(exc, ExperimentReviewFailure):
                trial_usage = exc.usage

        record: dict[str, object] = {
            "trial": trial,
            "outcome": "pass" if trial_error is None else "fail",
        }
        if trial_error is not None:
            record["error"] = trial_error
        if trial_usage is not None:
            turns_list.append(trial_usage.requests)
            tokens_list.append(trial_usage.input_tokens)
            if trial_usage.cached_input_tokens is not None:
                cached_list.append(trial_usage.cached_input_tokens)
            if trial_usage.uncached_input_tokens is not None:
                uncached_list.append(trial_usage.uncached_input_tokens)
            if trial_usage.cost is not None:
                costs_list.append(float(trial_usage.cost))
            elapsed_list.append(trial_usage.elapsed_seconds)
            record.update(
                {
                    "turns": trial_usage.requests,
                    "input_tokens": trial_usage.input_tokens,
                    "cached_input_tokens": trial_usage.cached_input_tokens,
                    "uncached_input_tokens": trial_usage.uncached_input_tokens,
                    "output_tokens": trial_usage.output_tokens,
                    "reasoning_tokens": trial_usage.reasoning_tokens,
                    "cost": trial_usage.cost,
                    "currency": trial_usage.currency,
                    "elapsed_seconds": round(trial_usage.elapsed_seconds, 2),
                }
            )
        trial_records.append(record)
        if trial_error is None and trial_usage is not None:
            print(
                f"experiment_review_live trial={trial}/{trials} outcome=pass "
                f"model={config.model} requests={trial_usage.requests} "
                f"input_tokens={trial_usage.input_tokens} "
                f"cached_input_tokens={trial_usage.cached_input_tokens} "
                f"uncached_input_tokens={trial_usage.uncached_input_tokens} "
                f"output_tokens={trial_usage.output_tokens} "
                f"reasoning_tokens={trial_usage.reasoning_tokens} "
                f"cost={trial_usage.cost} currency={trial_usage.currency} "
                f"elapsed_seconds={trial_usage.elapsed_seconds:.2f}"
            )
        else:
            print(f"experiment_review_live trial={trial}/{trials} outcome=fail error={trial_error}")

    if trials > 1:
        summary = {
            "event": "experiment_review_trials_summary",
            "model": config.model,
            "prompt_sha256": REVIEW_PROMPT_SHA256,
            "trials": trials,
            "passed": passed,
            "pass_rate": round(passed / trials, 3),
            "turns_median": statistics.median(turns_list) if turns_list else None,
            "turns_range": [min(turns_list), max(turns_list)] if turns_list else None,
            "input_tokens_median": statistics.median(tokens_list) if tokens_list else None,
            "input_tokens_range": [min(tokens_list), max(tokens_list)] if tokens_list else None,
            "cached_input_tokens_median": statistics.median(cached_list) if cached_list else None,
            "uncached_input_tokens_median": (
                statistics.median(uncached_list) if uncached_list else None
            ),
            "cost_median": (
                round(statistics.median(costs_list), 6) if len(costs_list) == trials else None
            ),
            "cost_range": (
                [round(min(costs_list), 6), round(max(costs_list), 6)]
                if len(costs_list) == trials
                else None
            ),
            "elapsed_median": round(statistics.median(elapsed_list), 2) if elapsed_list else None,
            "elapsed_range": (
                [round(min(elapsed_list), 2), round(max(elapsed_list), 2)] if elapsed_list else None
            ),
            "per_trial": trial_records,
        }
        print(json.dumps(summary, sort_keys=True))

    assert not failures, "\n".join(failures)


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


def test_benchmark_scorecard_tracks_per_turn_bloat_and_latency_split() -> None:
    """Benchmark scorecard records prompt hash, per-turn token deltas, call categories, and latency split."""
    t0 = datetime(2026, 12, 11, 12, 0, 0, tzinfo=UTC)
    rows = [
        _ReviewGatewayCallRow(
            started_at=t0,
            terminal_at=t0 + timedelta(seconds=1.2),
            usage=[
                {"dimension": "input_tokens", "quantity": 1000},
                {"dimension": "cache_read_input_tokens", "quantity": 0},
                {"dimension": "output_tokens", "quantity": 40},
                {"dimension": "reasoning_output_tokens", "quantity": 12},
            ],
            cost="0.0012",
            currency="USD",
            pricing_versions=["catalog:rev1"],
            request_payload={"input": [{"role": "user", "content": "review"}]},
            response_payload={
                "output": [
                    {
                        "type": "function_call",
                        "name": "wyrd_search_tools",
                        "arguments": "{}",
                    }
                ]
            },
        ),
        _ReviewGatewayCallRow(
            started_at=t0 + timedelta(seconds=1.5),
            terminal_at=t0 + timedelta(seconds=3.0),
            usage=[
                {"dimension": "input_tokens", "quantity": 2600},
                {"dimension": "cache_read_input_tokens", "quantity": 900},
                {"dimension": "output_tokens", "quantity": 90},
                {"dimension": "reasoning_output_tokens", "quantity": 30},
            ],
            cost="0.0023",
            currency="USD",
            pricing_versions=["catalog:rev1"],
            request_payload={"input": []},
            response_payload={
                "output": [
                    {
                        "type": "function_call",
                        "name": "wyrd_tool",
                        "arguments": json.dumps({"tool": "code.run", "arguments": {"source": "1"}}),
                    }
                ]
            },
        ),
        _ReviewGatewayCallRow(
            started_at=t0 + timedelta(seconds=4.0),
            terminal_at=t0 + timedelta(seconds=5.5),
            usage=[
                {"dimension": "input_tokens", "quantity": 4100},
                {"dimension": "cache_read_input_tokens", "quantity": 2500},
                {"dimension": "output_tokens", "quantity": 60},
                {"dimension": "reasoning_output_tokens", "quantity": 18},
            ],
            cost="0.0035",
            currency="USD",
            pricing_versions=["catalog:rev1"],
            request_payload={
                "input": [
                    {
                        "type": "function_call_output",
                        "output": [
                            {"type": "input_image", "image_url": "data:image/png;base64,AA"}
                        ],
                    }
                ]
            },
            response_payload={"output": [{"type": "message", "content": []}]},
        ),
    ]
    usage, scorecard = build_benchmark_scorecard(
        rows,
        model=EXPERIMENT_LIVE_MODEL,
        elapsed_seconds=6.0,
        outcome="pass",
    )
    assert usage.requests == 3
    assert usage.input_tokens == 7700
    assert usage.cached_input_tokens == 3400
    assert usage.uncached_input_tokens == 4300
    assert usage.reasoning_tokens == 60
    assert usage.cost == "0.007"
    assert usage.currency == "USD"
    assert scorecard.prompt_sha256 == REVIEW_PROMPT_SHA256
    assert scorecard.cached_input_tokens == 3400
    assert scorecard.uncached_input_tokens == 4300
    assert scorecard.cost == "0.007"
    assert scorecard.currency == "USD"
    assert scorecard.pricing_versions == ("catalog:rev1",)
    assert scorecard.initial_input_tokens == 1000
    assert scorecard.peak_input_tokens == 4100
    assert scorecard.discovery_input_delta == 1600
    assert scorecard.image_turn_input_delta == 1500
    assert scorecard.llm_seconds == 4.2
    assert scorecard.tool_and_overhead_seconds == 1.8
    assert scorecard.call_counts == {"search": 1, "describe": 0, "code_run": 1, "direct_tool": 0}
    rendered = format_benchmark_scorecard(scorecard)
    parsed = json.loads(rendered.splitlines()[-1])
    assert parsed["event"] == "experiment_review_scorecard"
    assert parsed["prompt_sha256"] == REVIEW_PROMPT_SHA256
    assert parsed["cached_input_tokens"] == 3400
    assert parsed["uncached_input_tokens"] == 4300
    assert parsed["reasoning_tokens"] == 60
    assert parsed["cost"] == "0.007"
    assert parsed["currency"] == "USD"
    assert [t["delta_input_tokens"] for t in parsed["per_turn"]] == [0, 1600, 1500]
