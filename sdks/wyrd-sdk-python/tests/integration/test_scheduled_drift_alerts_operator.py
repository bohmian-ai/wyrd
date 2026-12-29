"""A scheduled drift check over submitted samples fails and its reaction alerts the on-call hook.

The story follows the full scheduled lifecycle: register the baseline and the
``latency-watch`` Service, let the real fitter fit the baseline,
``observe.submit`` the samples, make the schedule due, read the retained
result back, and receive the binding's delivery exactly
once on the origin, and with the bearer token, of the ``on-call-hooks``
connection. A passing or empty window alerts no one. A second Service,
``latency-steady``, control-charts the same latency against its fitted SPC
baseline.
"""

import contextlib
import io
import json
import re
import runpy
import shutil
import sys
import time
from collections.abc import Iterable, Iterator
from pathlib import Path
from typing import Any, cast

import pytest
from pydantic import BaseModel
from wyrd import WyrdError, verify
from wyrd.bifrost import Bifrost
from wyrd.cards import CardRef, Cards
from wyrd.testing import WyrdTestServer

from .support import (
    FIXTURES,
    ON_CALL_TOKEN,
    Watch,
    client_of,
    details,
    runtime_account,
    scheduled_result,
)

pytestmark = pytest.mark.integration

WAIT_SECONDS = 90.0
"""How long the story waits for the result and for the alert."""

QUIET_SECONDS = 5.0
"""How long the story listens for an alert that must not arrive."""

HOOK = "/hooks/latency-shift"
"""The path the reaction posts to on the connection's origin."""


class Origin(BaseModel):
    """What admitted one execution, from its input record."""

    origin: str


def submit(watch: Watch, latencies: Iterable[int]) -> None:
    """Submit every latency as the Service, each recorded for the schedule, and publish them."""
    observe = watch.state.run().observe
    for latency in latencies:
        assert isinstance(observe.submit(watch.verifier, {"latency": latency}), verify.Recorded)
    watch.state.flush()
    watch.server.flush_bifrost()


def assert_quiet(watch: Watch) -> None:
    """Assert the hook receives nothing for ``QUIET_SECONDS``."""
    time.sleep(QUIET_SECONDS)
    assert watch.hooks.to(HOOK) == []


def test_failed_schedule_alerts_on_the_connection_origin(
    latency_watch: Watch,
) -> None:
    submit(latency_watch, [99] * 100)
    assert latency_watch.hooks.to(HOOK) == [], "submitting alone runs no check"

    result = scheduled_result(latency_watch.server, latency_watch.binding_id, WAIT_SECONDS)

    assert result.verdict == "failed"
    assert result.subject == latency_watch.root
    assert result.verifier.name == "latency-shift"
    assert result.run_id is None, "a scheduled execution has no Run"
    [requirement] = result.requirements
    assert (requirement["id"], requirement["outcome"]) == ("latency-unshifted", "failed")
    [described] = details(result.execution_id, client_of(latency_watch.server))["outcome"][
        "requirements"
    ]
    provenance = described.get("provenance")
    assert provenance is not None and provenance["kind"] == "drift", provenance
    window = provenance.get("window")
    assert window is not None and window["start"] < window["end"], window
    check = described["check"]
    assert check["kind"] == "drift", check
    signal = cast("dict[str, Any]", check["signal"])
    assert signal["baseline_ref"]["name"] == "latency-baseline"
    score = requirement["detail"]["drift"]["features"]["latency"]["score"]
    assert score is not None and score > 0.25

    alert = latency_watch.hooks.wait_for(HOOK, WAIT_SECONDS)
    assert alert.headers["authorization"] == f"Bearer {ON_CALL_TOKEN}"
    assert result.execution_id in json.dumps(alert.body), alert.body
    time.sleep(QUIET_SECONDS)
    assert len(latency_watch.hooks.to(HOOK)) == 1, "the alert is delivered once"


def test_passing_window_alerts_no_one(latency_watch: Watch) -> None:
    submit(latency_watch, ((row * 37) % 100 for row in range(100)))

    result = scheduled_result(latency_watch.server, latency_watch.binding_id, WAIT_SECONDS)

    assert result.verdict == "passed"
    [requirement] = result.requirements
    assert requirement["detail"]["drift"]["features"]["latency"]["score"] is not None
    records = Bifrost(client=client_of(latency_watch.server)).sql(
        "SELECT origin FROM bifrost.verification.execution_history "
        "WHERE kind = 'input' AND execution_id = $1",
        [result.execution_id],
        model=Origin,
    )
    assert [record.origin for record in records] == ["schedule"]
    assert_quiet(latency_watch)


def test_empty_window_is_inconclusive_and_alerts_no_one(latency_watch: Watch) -> None:
    result = scheduled_result(latency_watch.server, latency_watch.binding_id, WAIT_SECONDS)

    assert result.verdict == "inconclusive"
    assert_quiet(latency_watch)


def test_ready_spc_baseline_charts_a_scheduled_window(latency_steady: Watch) -> None:
    submit(latency_steady, [99] * 20)

    result = scheduled_result(latency_steady.server, latency_steady.binding_id, WAIT_SECONDS)

    assert result.verdict == "failed"
    assert result.verifier.name == "latency-control"
    [requirement] = result.requirements
    assert (requirement["id"], requirement["outcome"]) == ("latency-in-control", "failed")
    [described] = details(result.execution_id, client_of(latency_steady.server))["outcome"][
        "requirements"
    ]
    check = described["check"]
    assert check["kind"] == "drift", check
    assert check["method"] == "Spc", check
    latency = requirement["detail"]["drift"]["features"]["latency"]
    assert (latency["score"], latency["threshold"]) == (4.0, 0.0), latency
    chart = cast("dict[str, Any]", latency.get("evidence"))["Spc"]
    assert (
        chart["subgroup_size"],
        chart["subgroups"],
        chart["x_bar"]["center"],
        chart["x_bar"]["signals"],
        chart["s"]["signals"],
    ) == (5, 4, 49.5, 4, 0), chart


def test_path_only_reaction_without_connection_is_refused(cards: Cards) -> None:
    with pytest.raises(WyrdError) as raised:
        cards.declare_from_path(FIXTURES / "invalid/reaction-path-without-connection/service.yaml")
    assert raised.value.code == "WYRD_SPEC_400_INVALID_OPERATOR"


@pytest.mark.parametrize(
    "file,field,kind,name",
    [
        (
            "scheduled-binding-empty-inputs.yaml",
            "verified_by[0].inputs",
            "Service",
            "budget-with-empty-inputs",
        ),
        (
            "scheduled-binding-exact-inputs.yaml",
            "verified_by[0].inputs",
            "Service",
            "budget-with-exact-inputs",
        ),
        ("optional-samples-slot.yaml", "inputs.latency", "Verifier", "optional-latency"),
    ],
)
def test_scheduled_binding_rejects_redundant_inputs(
    cards: Cards, file: str, field: str, kind: str, name: str
) -> None:
    with pytest.raises(WyrdError) as raised:
        cards.declare_from_path(FIXTURES / "invalid" / file)
    assert field in json.dumps(raised.value.details), raised.value.details
    with pytest.raises(WyrdError) as absent:
        cards.resolve_latest(kind, name)
    assert absent.value.code == "WYRD_REGISTRY_404_CARD_NOT_FOUND"


@pytest.mark.parametrize(
    "sample,verdict,outcomes",
    [
        (
            {"latency": 120, "error_rate": 0.01},
            "failed",
            {"latency-within-budget": "failed", "error-rate-within-budget": "passed"},
        ),
        (
            {"latency": 80},
            "inconclusive",
            {"latency-within-budget": "passed", "error-rate-within-budget": "inconclusive"},
        ),
    ],
)
def test_scheduled_binding_scores_every_requirement(
    latency_budget: Watch, sample: dict[str, Any], verdict: str, outcomes: dict[str, str]
) -> None:
    observe = latency_budget.state.run().observe
    for _ in range(10):
        assert isinstance(observe.submit(latency_budget.verifier, **sample), verify.Recorded)
    latency_budget.state.flush()
    latency_budget.server.flush_bifrost()

    result = scheduled_result(latency_budget.server, latency_budget.binding_id, WAIT_SECONDS)

    assert result.verdict == verdict
    assert result.subject == latency_budget.root
    assert result.verifier.name == "latency-error-budget"
    assert {
        requirement["id"]: requirement["outcome"] for requirement in result.requirements
    } == outcomes
    described = details(result.execution_id, client_of(latency_budget.server))
    for requirement in described["outcome"]["requirements"]:
        assert requirement["provenance"]["kind"] == "drift"
        window = requirement["provenance"]["window"]
        assert window["start"] < window["end"], window


SCHEDULED_CHECK = FIXTURES.parent / "examples/scheduled-check"


@pytest.fixture
def checkout_reader(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Iterator[WyrdTestServer]:
    """The scheduled-check example in an empty directory, declared, pulled, and on a server of its own."""
    reader = tmp_path / "scheduled-check"
    shutil.copytree(SCHEDULED_CHECK, reader, ignore=shutil.ignore_patterns("*.rs", "*.ts", "*.txt"))
    monkeypatch.chdir(reader)
    monkeypatch.setenv("WYRD_CONFIG_HOME", str(tmp_path / "config"))
    with WyrdTestServer(verification_runtime=True, mutate_env=False) as server:
        monkeypatch.setenv("WYRD_SERVER_URL", server.base_url)
        monkeypatch.setenv("WYRD_GRPC_URL", server.grpc_url)
        monkeypatch.setenv("WYRD_API_KEY", server.tenant_admin_key())
        # What `wyrd declare checkout/checkout.yaml` and `wyrd pull` do in the guide.
        cards = Cards(client_of(server))
        cards.declare_from_path(reader / "checkout/checkout.yaml")
        cards.pull(CardRef("Service", "checkout", "1.0.0"), reader / ".wyrd-bundle")
        yield server


def run_program(monkeypatch: pytest.MonkeyPatch, program: str, *args: str) -> str:
    """Run ``program`` as ``uv run <program> <args>`` does and return what it printed."""
    printed = io.StringIO()
    with monkeypatch.context() as scope, contextlib.redirect_stdout(printed):
        scope.setattr(sys, "argv", [program, *args])
        runpy.run_path(program, run_name="__main__")
    return printed.getvalue()


def record(monkeypatch: pytest.MonkeyPatch, key: str, latency: str) -> float:
    """Record with the runtime key at least ten seconds before a minute boundary; return when, in epoch seconds."""
    # A window is one minute: keep the samples clear of the boundary they would straddle.
    if time.time() % 60 >= 50:
        time.sleep(61 - time.time() % 60)
    at = time.time()
    with monkeypatch.context() as scope:
        scope.setenv("WYRD_API_KEY", key)
        printed = run_program(monkeypatch, "record.py", latency)
    assert printed == f"recorded 5 requests at {latency} ms\n"
    return at


def window_verdict(server: WyrdTestServer, at: float) -> str:
    """The verdict of the scheduled window holding ``at``, once the real scheduler stores it."""
    admin = client_of(server)
    uid = Cards(admin).get(CardRef("Verifier", "latency-budget", "1.0.0")).card_ref.uid
    query = (
        "SELECT to_unixtime(window_start) AS opened, to_unixtime(window_end) AS closed, verdict"
        " FROM bifrost.verification.executions"
        " WHERE verifier_card_uid = $1 AND result_id IS NOT NULL"
    )
    deadline = time.monotonic() + WAIT_SECONDS
    while True:
        server.flush_bifrost()
        for row in Bifrost(client=admin).sql(query, [uid]).to_arrow().to_pylist():
            if row["opened"] <= at < row["closed"]:
                return row["verdict"]
        assert time.monotonic() < deadline, f"no window holding {at} was judged"
        time.sleep(1)


def test_docsite_scheduled_verification_example(
    checkout_reader: WyrdTestServer, monkeypatch: pytest.MonkeyPatch
) -> None:
    # What `wyrd principal credential create-principal ... --workload-name checkout` does.
    _, runtime_key = runtime_account("checkout", client_of(checkout_reader))

    # The every-minute schedule, not the test, judges each window.
    fast = record(monkeypatch, runtime_key, "80")
    assert window_verdict(checkout_reader, fast) == "passed"
    slow = record(monkeypatch, runtime_key, "250")
    assert window_verdict(checkout_reader, slow) == "failed"
    quiet = time.time()
    assert window_verdict(checkout_reader, quiet) == "inconclusive"

    times = re.compile(r"\d\d:\d\d-\d\d:\d\d")
    printed = run_program(monkeypatch, "results.py")
    expected = (SCHEDULED_CHECK / "results-output.txt").read_text()
    assert times.sub("HH:MM-HH:MM", printed) == times.sub("HH:MM-HH:MM", expected)
