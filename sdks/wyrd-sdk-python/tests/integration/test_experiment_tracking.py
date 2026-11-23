"""A scientist records trials through ``wyrd.experiment`` and reads them back.

Each journey runs against the session ``WyrdTestServer``: a managed Run
records typed and dictionary values, publishes outputs and links Cards, keeps
the application's own error on cleanup, and samples its producer's hardware.
"""

from __future__ import annotations

import io
import subprocess
import sys
import time
from collections.abc import Callable
from datetime import datetime
from pathlib import Path

import matplotlib
import pandas as pd
import polars as pl
import pyarrow as pa
import pytest
from sklearn.linear_model import LinearRegression
from wyrd import WyrdError
from wyrd.bifrost import Bifrost
from wyrd.cards import CardKind, CardRef
from wyrd.data import DataCard, FieldSpec, PandasInterface
from wyrd.experiment import (
    ExperimentRun,
    Metric,
    Parameter,
    RunRecord,
    get_metric_history,
    get_run,
    list_artifacts,
    resume_run,
    search_runs,
    start_run,
)
from wyrd.model import ModelCard, ModelCardMetadata, ModelSignature, SklearnInterface
from wyrd.testing import WyrdTestServer

matplotlib.use("Agg")
from matplotlib import pyplot as plt  # noqa: E402

pytestmark = pytest.mark.integration

INVALID = "WYRD_EXPERIMENT_422_INVALID_INPUT"
VISIBLE = 60.0


def read_until(run_id: str, ready: Callable[[RunRecord], bool]) -> RunRecord:
    """Read the Run until ``ready`` holds, failing after the visibility budget.

    Args:
        run_id: The Run to read.
        ready: Whether the read Run is in the expected state.

    Returns:
        The first read Run for which ``ready`` holds.
    """
    deadline = time.monotonic() + VISIBLE
    while True:
        try:
            record = get_run(run_id)
        except WyrdError as error:
            if error.code != "WYRD_EXPERIMENT_404_RUN_NOT_FOUND":
                raise
        else:
            if ready(record):
                return record
        assert time.monotonic() < deadline, f"Run {run_id} never reached the expected state"
        time.sleep(0.25)


def complete(record: RunRecord) -> bool:
    """Whether the read Run's recording is a complete terminal cut.

    Args:
        record: A read Run.

    Returns:
        True once the Run's recording is complete.
    """
    return record["recording"] == "complete"


def png() -> bytes:
    """A rendered PNG plot.

    Returns:
        The PNG bytes of a small line plot.
    """
    figure, axis = plt.subplots()
    axis.plot([0, 1, 2], [0.5, 0.4, 0.3])
    buffer = io.BytesIO()
    figure.savefig(buffer, format="png")
    plt.close(figure)
    return buffer.getvalue()


def test_a_managed_trial_records_typed_and_dictionary_values(wyrd_server: WyrdTestServer) -> None:
    """Typed records, field dictionaries and mappings record the same values."""
    handle = start_run("py-churn", run_name="typed", labels={"team": "growth"})
    assert isinstance(handle, ExperimentRun)
    with handle as run:
        assert run is handle
        run.log_parameter(Parameter("seed", 42))
        run.log_parameter({"name": "learning_rate", "value": 0.05})
        run.log_parameters({"max_depth": 3, "large": 2**62, "options": {"layers": [64, 32]}})
        run.log_parameters([Parameter("optimizer", "adam"), {"name": "shuffle", "value": True}])
        run.log_parameter(Parameter("seed", 42))
        run.log_metric(Metric("loss", 0.5, step=1))
        run.log_metric({"name": "loss", "value": 0.4, "step": 2})
        run.log_metrics({"auc": 0.8, "f1": 0.7}, step=2)
        run.log_metrics([Metric("auc", 0.9, step=3), {"name": "loss", "value": 0.3, "step": 3}])
        run.set_label("stage", "tuning")
        run.set_labels({"owner": "ml"})
        run.set_description("depth 3, seed 42")
        run_id = run.run_id

        for refused in (
            lambda: run.log_metrics([Metric("auc", 0.1)], step=1),
            lambda: run.log_metric({"name": "loss", "value": 0.2, "model": "m"}),
            lambda: run.log_metric({"name": "loss"}),
            lambda: run.log_parameter({"name": "seed", "value": 1, "unit": "x"}),
            lambda: Metric("loss", float("nan")),
            lambda: Metric("loss", 0.1, step=-1),
            lambda: Metric("loss", 0.1, timestamp=datetime(2026, 1, 1)),  # noqa: DTZ001
            lambda: Parameter("too_large", 2**63),
        ):
            with pytest.raises(WyrdError) as invalid:
                refused()
            assert invalid.value.code == INVALID

    assert run.status == "finished"
    record = read_until(run_id, complete)
    assert record["status"] == "finished"
    assert record["run_name"] == "typed"
    assert record["experiment_ref"]["name"] == "py-churn"
    assert record["parameters"] == {
        "seed": {"type": "int", "value": 42},
        "learning_rate": {"type": "float", "value": 0.05},
        "max_depth": {"type": "int", "value": 3},
        "large": {"type": "int", "value": 2**62},
        "options": {"type": "json", "value": {"layers": [64, 32]}},
        "optimizer": {"type": "str", "value": "adam"},
        "shuffle": {"type": "bool", "value": True},
    }
    latest = {metric["name"]: (metric["value"], metric["step"]) for metric in record["metrics"]}
    assert latest == {"loss": (0.3, 3), "auc": (0.9, 3), "f1": (0.7, 2)}
    assert record["labels"] == {"team": "growth", "stage": "tuning", "owner": "ml"}
    assert record["description"] == "depth 3, seed 42"
    found = search_runs({"experiment": "py-churn", "run_ids": [run_id]})
    assert [summary["run_id"] for summary in found["items"]] == [run_id]
    history = get_metric_history(run_id, "loss")
    assert [(point["step"], point["value"]) for point in history["items"]] == [
        (1, 0.5),
        (2, 0.4),
        (3, 0.3),
    ]

    with pytest.raises(WyrdError) as closed:
        run.log_metric(Metric("loss", 0.1))
    assert closed.value.code == "WYRD_EXPERIMENT_409_RUN_CLOSED"


def test_a_trial_publishes_outputs_and_links_cards(
    wyrd_server: WyrdTestServer, bifrost: Bifrost, tmp_path: Path
) -> None:
    """Data, Model, plots, text, JSON, files, tables and an existing Artifact attach to the Run."""
    training = pd.DataFrame({"x": [1.0, 2.0, 3.0], "y": [2.0, 4.0, 6.0]})
    data_card = DataCard(PandasInterface(data=training), name="py-training", version="1.0.0")
    model = LinearRegression().fit(training[["x"]], training["y"])
    model_card = ModelCard(
        SklearnInterface(model=model),
        name="py-regressor",
        version="1.0.0",
        metadata=ModelCardMetadata(
            task_type="regression",
            signature=ModelSignature([FieldSpec("x", "float64")], [FieldSpec("y", "float64")]),
        ),
    )
    report = tmp_path / "report.csv"
    report.write_text("step,auc\n1,0.9\n")
    outputs = tmp_path / "outputs"
    (outputs / "by-step").mkdir(parents=True)
    (outputs / "a.txt").write_text("a")
    (outputs / "by-step" / "b.txt").write_text("b")

    with start_run("py-churn", run_name="published") as run:
        run_id = run.run_id
        training_ref = run.log_data(data_card, role="input", context="training")
        assert isinstance(training_ref, CardRef)
        assert training_ref.kind == CardKind.Data
        assert training_ref.uid
        run.log_metric(Metric("auc", 0.9, step=1))
        model_ref = run.log_model(model_card)
        assert model_ref.kind == CardKind.Model
        with pytest.raises(WyrdError) as not_data:
            run.log_data(model_ref)
        assert not_data.value.code == INVALID
        assert run.log_card(training_ref, role="input", context="evaluation") == training_ref

        figure, axis = plt.subplots()
        axis.plot([0, 1], [0, 1])
        figure_ref = run.log_plot(figure, path="plots/roc.png")
        plt.close(figure)
        bytes_ref = run.log_plot(png(), path="plots/loss.png")
        text_ref = run.log_text("first", path="notes/summary.txt")
        json_ref = run.log_json({"auc": 0.9, "classes": [0, 1]}, path="metrics/final.json")
        file_ref = run.log_artifact(report)
        tree_ref = run.log_artifact(outputs, path="outputs")
        assert run.log_artifact(file_ref, path="reports/again.csv") == file_ref
        changed = run.log_text("second", path="notes/summary.txt")
        assert changed != text_ref
        assert run.log_text("second", path="notes/summary.txt") == changed

        for refused in (
            lambda: run.log_text("x", path="../escape.txt"),
            lambda: run.log_plot(b"not an image", path="plots/bad.png"),
            lambda: run.log_plot(png(), path="plots/bad.jpg"),
            lambda: run.log_json({"a": 1}, path="metrics/final.txt"),
        ):
            with pytest.raises(WyrdError) as invalid:
                refused()
            assert invalid.value.code == INVALID
        with pytest.raises(TypeError):
            run.log_table(object(), name="predictions")

        predictions = run.log_table(
            pd.DataFrame(
                {"actual": pd.array([1, 0, None], dtype="Int64"), "probability": [0.9, 0.2, 0.4]}
            ),
            name="predictions",
        )
        assert (
            run.log_table(
                pl.DataFrame(
                    {"actual": [1], "probability": [None]},
                    schema={"actual": pl.Int64, "probability": pl.Float64},
                ),
                name="predictions",
            )
            == predictions
        )
        run.log_table(
            pa.table({"actual": pa.array([0], pa.int64()), "probability": [0.1]}),
            name="predictions",
        )

    for ref in (figure_ref, bytes_ref, json_ref, file_ref, tree_ref):
        assert ref.kind == CardKind.Artifact and ref.uid
    record = read_until(run_id, complete)
    assert record["status"] == "finished"
    linked = {(card["card"]["uid"], card["role"], card.get("context")) for card in record["cards"]}
    assert (training_ref.uid, "input", "training") in linked
    assert (training_ref.uid, "input", "evaluation") in linked
    assert (model_ref.uid, "output", None) in linked
    assert [output["name"] for output in record["table_outputs"]] == ["predictions"]
    current = {item["path"]: item["card"]["uid"] for item in list_artifacts(run_id)["items"]}
    assert current["plots/roc.png"] == figure_ref.uid
    assert current["notes/summary.txt"] == changed.uid
    assert current["report.csv"] == file_ref.uid
    assert current["reports/again.csv"] == file_ref.uid
    assert current["outputs"] == tree_ref.uid
    history = list_artifacts(run_id, path="notes/summary.txt", history=True)["items"]
    assert {item["card"]["uid"] for item in history} == {text_ref.uid, changed.uid}

    rows = bifrost.sql(
        f"SELECT actual, probability FROM {predictions['table_name']} "
        "WHERE run_id = $1 ORDER BY probability NULLS FIRST",
        [run_id],
    ).to_arrow()
    assert rows.schema.field("actual").type == pa.int64()
    assert rows.schema.field("probability").type == pa.float64()
    assert rows.to_pylist() == [
        {"actual": 1, "probability": None},
        {"actual": 0, "probability": 0.1},
        {"actual": 0, "probability": 0.2},
        {"actual": None, "probability": 0.4},
        {"actual": 1, "probability": 0.9},
    ]


def test_a_training_error_ends_the_run_failed_and_keeps_the_error(
    wyrd_server: WyrdTestServer,
) -> None:
    """Cleanup drains and ends failed, raising the application's own error."""
    with pytest.raises(ValueError, match="diverged"):
        with start_run("py-churn", run_name="diverged") as run:
            run.log_metric(Metric("loss", 9.0, step=1))
            raise ValueError("diverged")

    record = read_until(run.run_id, complete)
    assert record["status"] == "failed"
    assert [metric["name"] for metric in record["metrics"]] == ["loss"]

    with pytest.raises(KeyboardInterrupt):
        with start_run("py-churn", run_name="cancelled") as cancelled:
            raise KeyboardInterrupt
    assert read_until(cancelled.run_id, complete)["status"] == "killed"

    with start_run("py-churn", run_name="ended-early") as early:
        early.end("killed")
    assert read_until(early.run_id, complete)["status"] == "killed"


def test_a_failed_drain_keeps_the_run_open_and_resume_continues_it(
    wyrd_server: WyrdTestServer,
) -> None:
    """A refused final delivery never claims success; a resumed handle continues accepted history."""
    run = start_run("py-churn", run_name="conflicting")
    run.log_parameter(Parameter("seed", 1))
    read_until(
        run.run_id, lambda record: record["parameters"].get("seed") == {"type": "int", "value": 1}
    )
    run.log_parameter(Parameter("seed", 2))

    with pytest.raises(ValueError, match="training failed") as raised:
        with run:
            raise ValueError("training failed")
    notes = "\n".join(getattr(raised.value, "__notes__", []))
    assert "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT" in notes
    assert get_run(run.run_id)["status"] == "running"

    with resume_run(run.run_id, record_hardware=True) as resumed:
        assert resumed.run_id == run.run_id
        assert resumed.experiment_ref == run.experiment_ref
        resumed.log_parameter(Parameter("seed", 1))
        resumed.log_metric(Metric("loss", 0.2, step=1))

    record = read_until(run.run_id, complete)
    assert record["status"] == "finished"
    assert record["parameters"] == {"seed": {"type": "int", "value": 1}}
    assert record["hardware"]["enabled"] is True
    assert "memory.total_memory" in record["hardware"]["measurements"]

    other = start_run("py-churn", run_name="conflict-at-exit")
    other.log_parameter(Parameter("seed", 1))
    read_until(
        other.run_id, lambda record: record["parameters"].get("seed") == {"type": "int", "value": 1}
    )
    other.log_parameter(Parameter("seed", 2))
    with pytest.raises(WyrdError) as cleanup:
        with other:
            pass
    assert cleanup.value.code == "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT"
    assert get_run(other.run_id)["status"] == "running"


ABANDONED = """
from wyrd.experiment import Metric, start_run

run = start_run("py-churn", run_name="abandoned", record_hardware=True)
run.log_metric(Metric("loss", 1.0, step=1))
print(run.run_id)
"""


def test_an_unended_sampling_handle_lets_python_exit(wyrd_server: WyrdTestServer) -> None:
    """Interpreter shutdown stops the writer and sampler; the Run stays resumable."""
    exited = subprocess.run(
        [sys.executable, "-c", ABANDONED], capture_output=True, text=True, timeout=60, check=True
    )
    run_id = exited.stdout.strip()

    read_until(run_id, lambda record: record["status"] == "running")
    with resume_run(run_id) as resumed:
        resumed.log_metric(Metric("loss", 0.5, step=2))
    assert read_until(run_id, complete)["status"] == "finished"


def test_a_trial_samples_its_hardware(wyrd_server: WyrdTestServer, bifrost: Bifrost) -> None:
    """Hardware recording samples the producer apart from metrics and stops with the Run."""
    with start_run("py-churn", run_name="sampled", record_hardware=True) as run:
        time.sleep(0.5)
        run.log_metric(Metric("loss", 0.5, step=1))

    record = read_until(run.run_id, complete)
    assert record["hardware"]["enabled"] is True
    for name in ("cpu.cpu_percent_utilization", "memory.total_memory", "process.resident_memory"):
        assert name in record["hardware"]["measurements"], name
    rows = (
        bifrost.sql(
            "SELECT DISTINCT name, unit, scope FROM bifrost.experiments.hardware "
            "WHERE run_id = $1 AND scope <> 'core' AND scope <> 'interface' ORDER BY name",
            [run.run_id],
        )
        .to_arrow()
        .to_pylist()
    )
    assert {"name": "process.resident_memory", "unit": "bytes", "scope": "process"} in rows
    assert {"name": "memory.total_memory", "unit": "bytes", "scope": "host"} in rows

    with start_run("py-churn", run_name="unsampled") as plain:
        plain.log_metric(Metric("loss", 0.5, step=1))
    unsampled = read_until(plain.run_id, complete)["hardware"]
    assert unsampled == {"enabled": False}


def test_the_guide_program_records_a_run(wyrd_server: WyrdTestServer, tmp_path: Path) -> None:
    """The Track an experiment guide's program prints its finished Run, which reads back."""
    program = Path(__file__).resolve().parents[4] / "examples/track-an-experiment/train.py"
    ran = subprocess.run(
        [sys.executable, str(program)],
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=60,
        check=True,
    )
    status, run_id = ran.stdout.strip().split(": Run ")
    assert status == "finished"

    record = read_until(run_id, complete)
    assert record["experiment_ref"]["name"] == "churn-training"
    assert record["parameters"] == {
        "learning_rate": {"type": "float", "value": 0.05},
        "max_depth": {"type": "int", "value": 3},
    }
    history = get_metric_history(run_id, "loss")
    assert [(point["step"], point["value"]) for point in history["items"]] == [
        (1, 0.52),
        (2, 0.41),
        (3, 0.33),
    ]
    assert [item["path"] for item in list_artifacts(run_id)["items"]] == ["notes/summary.txt"]
