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
from datetime import datetime, timedelta
from decimal import Decimal
from pathlib import Path
from types import MappingProxyType
from typing import assert_type

import matplotlib
import pandas as pd
import polars as pl
import pyarrow as pa
import pytest
from sklearn.linear_model import LinearRegression
from wyrd import WyrdError
from wyrd.bifrost import Bifrost
from wyrd.cards import CardKind, CardRef
from wyrd.client import WyrdClient
from wyrd.data import DataCard, FieldSpec, PandasInterface
from wyrd.experiment import (
    DownloadOutcome,
    ExperimentRun,
    ExperimentSource,
    HardwareRecording,
    Metric,
    MetricPoint,
    Page,
    Parameter,
    ParameterValue,
    RunArtifact,
    RunCardAssociation,
    RunRecord,
    RunSummary,
    RunTableOutput,
    TableData,
    download_artifact,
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
    """Whether the read Run has reached a terminal status.

    Args:
        record: A read Run.

    Returns:
        True once the Run has ended.
    """
    return record.status != "running"


def artifacts_until(
    run_id: str,
    ready: Callable[[list[RunArtifact]], bool],
    *,
    path: str = "",
    history: bool = False,
) -> Page[RunArtifact]:
    """Read Run artifacts until ``ready`` holds, failing after the visibility budget.

    Args:
        run_id: The Run to read.
        ready: Whether the listed artifacts match the expected state.
        path: Optional logical path prefix.
        history: Whether to include earlier snapshots.

    Returns:
        The first artifact page for which ``ready`` holds.
    """
    deadline = time.monotonic() + VISIBLE
    while True:
        try:
            page = list_artifacts(run_id, path=path, history=history)
        except WyrdError as error:
            if error.code != "WYRD_EXPERIMENT_404_RUN_NOT_FOUND":
                raise
        else:
            if ready(page.items):
                return page
        assert time.monotonic() < deadline, f"Run {run_id} artifacts never reached expected state"
        time.sleep(0.25)


def _uid(ref: CardRef) -> str:
    """Return a CardRef's non-None UID."""
    assert ref.uid is not None
    return ref.uid


def aware(instant: datetime | None) -> bool:
    """Whether a read instant is timezone-aware UTC.

    Args:
        instant: A read instant.

    Returns:
        True for a UTC instant.
    """
    return instant is not None and instant.utcoffset() == timedelta(0)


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
    handle = start_run(
        "py-churn",
        run_name="typed",
        labels=MappingProxyType({"team": "growth"}),
        source={"uri": "notebooks/churn.ipynb"},
    )
    assert isinstance(handle, ExperimentRun)
    with handle as run:
        assert run is handle
        run.log_parameter(Parameter("seed", 42))
        run.log_parameter({"name": "learning_rate", "value": 0.05})
        run.log_parameters(
            {
                "max_depth": 3,
                "largest": 2**63 - 1,
                "smallest": -(2**63),
                "options": {"layers": [64, 32]},
            }
        )
        run.log_parameters([Parameter("optimizer", "adam"), {"name": "shuffle", "value": True}])
        run.log_parameter(Parameter("seed", 42))
        run.log_metric(Metric("loss", 0.5, step=1))
        run.log_metric({"name": "loss", "value": 0.4, "step": 2})
        run.log_metrics({"auc": 0.8, "f1": 0.7}, step=2)
        run.log_metrics([Metric("auc", 0.9, step=3), {"name": "loss", "value": 0.3, "step": 3}])
        run.log_metrics(MappingProxyType({"recall": 0.6}), step=4)
        run.log_metric(MappingProxyType({"name": "precision", "value": 0.65, "step": 4}))
        run.log_parameters(MappingProxyType({"frozen": "yes"}))
        run.log_parameter(MappingProxyType({"name": "batch_size", "value": 32}))
        run.set_label("stage", "tuning")
        run.set_labels(MappingProxyType({"owner": "ml"}))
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
            lambda: run.set_labels(MappingProxyType({"owner": 1})),  # ty: ignore[invalid-argument-type]
            lambda: run.log_metric(MappingProxyType({"name": "loss", "value": 0.2, "model": "m"})),
            lambda: run.log_metrics(MappingProxyType({"recall": float("inf")}), step=5),
            lambda: run.log_parameters(MappingProxyType({"seed": 7, "": 1})),
        ):
            with pytest.raises(WyrdError) as invalid:
                refused()
            assert invalid.value.code == INVALID

    assert run.status == "finished"
    record = read_until(
        run_id,
        lambda current: (
            current.status == "finished"
            and len(current.parameters) == 10
            and len(current.metrics) == 5
            and current.description == "depth 3, seed 42"
        ),
    )
    assert_type(get_run(run_id), RunRecord)
    assert type(record) is RunRecord
    assert isinstance(record, RunSummary)
    assert not hasattr(record, "recording")
    assert not hasattr(record, "table_outputs")
    assert record.run_id == run_id
    assert record.status == "finished"
    assert record.run_name == "typed"
    assert isinstance(record.experiment_ref, CardRef)
    assert record.experiment_ref == run.experiment_ref
    assert record.experiment_ref.name == "py-churn"
    assert record.parent_run_id is None
    assert aware(record.started_at)
    assert aware(record.ended_at)
    assert record.ended_at is not None and record.started_at <= record.ended_at
    assert all(type(value) is ParameterValue for value in record.parameters.values())
    parameters = {name: (value.type, value.value) for name, value in record.parameters.items()}
    assert parameters == {
        "seed": ("int", 42),
        "learning_rate": ("float", 0.05),
        "max_depth": ("int", 3),
        "largest": ("int", 2**63 - 1),
        "smallest": ("int", -(2**63)),
        "options": ("json", {"layers": [64, 32]}),
        "optimizer": ("str", "adam"),
        "shuffle": ("bool", True),
        "frozen": ("str", "yes"),
        "batch_size": ("int", 32),
    }
    assert type(record.parameters["seed"].value) is int
    assert type(record.parameters["learning_rate"].value) is float
    assert type(record.parameters["shuffle"].value) is bool
    assert all(type(metric) is MetricPoint for metric in record.metrics)
    assert all(aware(metric.timestamp) and aware(metric.recorded_at) for metric in record.metrics)
    latest = {metric.name: (metric.value, metric.step) for metric in record.metrics}
    assert latest == {
        "loss": (0.3, 3),
        "auc": (0.9, 3),
        "f1": (0.7, 2),
        "recall": (0.6, 4),
        "precision": (0.65, 4),
    }
    assert record.labels == {"team": "growth", "stage": "tuning", "owner": "ml"}
    assert record.description == "depth 3, seed 42"
    assert type(record.source) is ExperimentSource
    assert record.source.uri == "notebooks/churn.ipynb"
    assert record.source.repository is None
    assert record.source.commit is None
    assert record.source.dirty is None
    assert record.cards == []
    assert type(record.hardware) is HardwareRecording
    assert record.hardware.enabled is False
    assert record.hardware.measurements == []
    assert record.hardware.limitations == []

    found = search_runs({"experiment": run.experiment_ref, "run_ids": [run_id]})
    assert_type(found, Page[RunSummary])
    assert isinstance(found, Page)
    assert not hasattr(found, "recording")
    assert [type(summary) for summary in found.items] == [RunSummary]
    assert [summary.run_id for summary in found.items] == [run_id]
    assert found.items[0].parameters["largest"].value == 2**63 - 1
    assert found.next_cursor is None
    assert search_runs({"run_ids": [run_id], "ended_before": record.started_at}).items == []

    first = get_metric_history(run_id, "loss", order="step", limit=2)
    assert_type(first, Page[MetricPoint])
    assert [type(point) for point in first.items] == [MetricPoint, MetricPoint]
    assert [(point.step, point.value) for point in first.items] == [(1, 0.5), (2, 0.4)]
    assert isinstance(first.next_cursor, str)
    rest = get_metric_history(run_id, "loss", order="step", cursor=first.next_cursor)
    assert [(point.step, point.value) for point in rest.items] == [(3, 0.3)]
    assert rest.next_cursor is None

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

    source = ExperimentSource(uri="jobs/publish.py", dirty=True)
    with start_run("py-churn", run_name="published", source=source) as run:
        run_id = run.run_id
        training_ref = run.log_data(data_card)
        assert isinstance(training_ref, CardRef)
        assert training_ref.kind == CardKind.Data
        assert training_ref.uid
        run.log_metric(Metric("auc", 0.9, step=1))
        model_ref = run.log_model(model_card)
        assert model_ref.kind == CardKind.Model
        with pytest.raises(WyrdError) as not_data:
            run.log_data(model_ref)
        assert not_data.value.code == INVALID
        assert run.log_card(training_ref) == training_ref
        with pytest.raises(TypeError):
            run.log_card(training_ref, role="input")  # ty: ignore[unknown-argument]
        with pytest.raises(TypeError):
            run.log_data(data_card, context="training")  # ty: ignore[unknown-argument]
        with pytest.raises(TypeError):
            run.log_model(model_card, role="output")  # ty: ignore[unknown-argument]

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
        with pytest.raises(WyrdError) as unknown:
            run.log_table(
                pa.table({"actual": pa.array([0], pa.int64())}),
                name="refused",
                layout=MappingProxyType({"bloom_columns": ["actual"], "unknown": True}),
            )
        assert unknown.value.code == INVALID

        predictions = run.log_table(
            pd.DataFrame(
                {"actual": pd.array([1, 0, None], dtype="Int64"), "probability": [0.9, 0.2, 0.4]}
            ),
            name="predictions",
            layout=MappingProxyType({"bloom_columns": ["actual"]}),
        )
        assert_type(predictions, RunTableOutput)
        assert type(predictions) is RunTableOutput
        assert predictions.name == "predictions"
        assert predictions.table_uid
        assert not hasattr(predictions, "expected_rows")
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
    record = read_until(
        run_id,
        lambda current: current.status == "finished" and len(current.cards) >= 2,
    )
    assert record.status == "finished"
    assert record.source == source
    assert record.source is not None and record.source.dirty is True
    assert all(type(card) is RunCardAssociation for card in record.cards)
    assert all(isinstance(card.card, CardRef) for card in record.cards)
    assert all(not hasattr(card, "role") and not hasattr(card, "context") for card in record.cards)
    linked = [card.card for card in record.cards]
    assert training_ref in linked
    assert model_ref in linked

    expected_paths = {
        "plots/roc.png",
        "plots/loss.png",
        "notes/summary.txt",
        "metrics/final.json",
        "report.csv",
        "reports/again.csv",
        "outputs/a.txt",
        "outputs/by-step/b.txt",
        "predictions",
    }
    artifacts = artifacts_until(
        run_id, lambda items: expected_paths <= {item.path for item in items}
    )
    assert_type(artifacts, Page[RunArtifact])
    assert all(type(item) is RunArtifact for item in artifacts.items)
    assert all(item.current is True and aware(item.recorded_at) for item in artifacts.items)
    assert artifacts.next_cursor is None
    by_path = {item.path: item for item in artifacts.items}
    assert by_path["plots/roc.png"].kind == "file"
    assert _uid(figure_ref) in (by_path["plots/roc.png"].storage_path or "")
    assert by_path["plots/roc.png"].table_uid is None
    assert by_path["notes/summary.txt"].kind == "file"
    assert _uid(changed) in (by_path["notes/summary.txt"].storage_path or "")
    assert _uid(file_ref) in (by_path["report.csv"].storage_path or "")
    assert _uid(file_ref) in (by_path["reports/again.csv"].storage_path or "")
    assert _uid(tree_ref) in (by_path["outputs/a.txt"].storage_path or "")
    assert _uid(tree_ref) in (by_path["outputs/by-step/b.txt"].storage_path or "")
    table_artifact = by_path["predictions"]
    assert (
        table_artifact.kind,
        table_artifact.storage_path,
        table_artifact.table_uid,
        table_artifact.table_name,
    ) == ("table", None, predictions.table_uid, predictions.table_name)
    history = artifacts_until(
        run_id,
        lambda items: len(items) == 2,
        path="notes/summary.txt",
        history=True,
    ).items
    assert {
        _uid(ref)
        for ref in (text_ref, changed)
        if any(_uid(ref) in (item.storage_path or "") for item in history)
    } == {_uid(text_ref), _uid(changed)}
    current_history = [item for item in history if item.current]
    assert len(current_history) == 1
    assert _uid(changed) in (current_history[0].storage_path or "")

    namespace, table = predictions.table_name.rsplit(".", 1)
    assert "actual" in bifrost.describe_table(namespace, table)["physical_layout"]["bloom_columns"]
    rows = bifrost.sql(
        f"SELECT actual, probability FROM {predictions.table_name} "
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

    def notes(*values: str | None) -> pa.Table:
        return pa.table({"note": pa.array(values, pa.string())})

    # The same values at other chunk boundaries, and from pandas or polars,
    # append in order to one output without being combined first.
    with start_run("py-churn", run_name="chunked") as chunked:
        chunked_id = chunked.run_id
        whole = chunked.log_table(notes("a", "b", None), name="notes")
        for data in (
            pa.concat_tables([notes("a"), notes(), notes("b", None)]),
            pd.DataFrame({"note": pd.array(["a", "b", None], dtype="string")}),
            pl.concat(
                [pl.DataFrame({"note": ["a"]}), pl.DataFrame({"note": ["b", None]})],
                rechunk=False,
            ),
        ):
            assert chunked.log_table(data, name="notes") == whole
    read_until(chunked_id, complete)
    (chunked_table,) = artifacts_until(chunked_id, lambda items: len(items) == 1).items
    assert (chunked_table.kind, chunked_table.path, chunked_table.table_name) == (
        "table",
        "notes",
        whole.table_name,
    )
    landed = bifrost.sql(
        f"SELECT note FROM {whole.table_name} WHERE run_id = $1 ORDER BY note NULLS FIRST",
        [chunked_id],
    ).to_arrow()
    assert landed.column("note").to_pylist() == [None] * 4 + ["a"] * 4 + ["b"] * 4

    # A row over the frame ceiling is refused. Rows accepted before it in the
    # same call stay, exactly once, and the Run can no longer finish; a
    # refusal before anything was accepted leaves the Run recording.
    oversized = "x" * (5 * 1024 * 1024)
    for data, accepted in (
        (pa.concat_tables([notes("accepted"), notes(oversized)]), ["accepted"]),
        (notes("first", "second", oversized), ["first", "second"]),
        (pa.concat_tables([notes(oversized), notes("never sent")]), []),
    ):
        partial = start_run("py-churn", run_name="partial")
        output = partial.log_table(notes(), name="notes")
        with pytest.raises(WyrdError) as refused:
            partial.log_table(data, name="notes")
        assert refused.value.code == "WYRD_CLIENT_413_PAYLOAD_TOO_LARGE"
        landed = bifrost.sql(
            f"SELECT note FROM {output.table_name} WHERE run_id = $1 ORDER BY note",
            [partial.run_id],
        ).to_arrow()
        assert landed.column("note").to_pylist() == sorted(accepted)
        if accepted:
            with pytest.raises(WyrdError) as failed:
                partial.end()
            assert failed.value.code == "WYRD_CLIENT_413_PAYLOAD_TOO_LARGE"
            assert get_run(partial.run_id).status == "running"
        else:
            partial.log_table(notes("recovered"), name="notes")
            assert partial.end().status == "finished"

    # An explicit schema converts exact values and refuses one it would alter,
    # before anything of that call lands; after an accepted chunk the refusal
    # leaves the Run unable to finish.
    # Numeric leaves inside lists and structs, decimals and dictionary-encoded
    # floats follow the same rule, an unused dictionary value is not cast, and
    # lost integer precision, decimal scale and temporal precision are refused:
    # each outcome matches PyArrow's safe cast.
    integer = pa.schema([("value", pa.int64())])
    double = pa.schema([("value", pa.float64())])
    scaled = pa.schema([("value", pa.decimal128(10, 2))])
    micros = pa.schema([("value", pa.timestamp("us"))])
    mills = pa.decimal128(10, 3)
    nanos = pa.timestamp("ns")
    listed = pa.schema([("value", pa.list_(pa.int64()))])
    nested = pa.schema([("value", pa.struct([("x", pa.int64())]))])
    float_list = pa.list_(pa.float64())
    float_struct = pa.struct([("x", pa.float64())])
    cents = pa.decimal128(5, 2)
    encoded = pa.dictionary(pa.int8(), pa.float64())

    def column(values: list, source: pa.DataType) -> pa.Table:
        return pa.table({"value": pa.array(values, source)})

    with start_run("py-churn", run_name="cast") as cast:
        cast_id = cast.run_id
        for name, lossy_table, schema in (
            ("values", column([1.5], pa.float64()), integer),
            ("values", column([2.0**63], pa.float64()), integer),
            ("lists", column([[1.5]], float_list), listed),
            ("structs", column([{"x": 1.5}], float_struct), nested),
            ("decimals", column([Decimal("1.50")], cents), integer),
            ("encoded", column([1.5], encoded), integer),
            ("precise", column([2**53 + 1], pa.int64()), double),
            ("scaled", column([Decimal("1.555")], mills), scaled),
            ("timed", column([1001], nanos), micros),
            ("payloads", column(["nan(1-2)"], pa.string()), double),
        ):
            with pytest.raises(pa.ArrowInvalid):
                lossy_table.cast(schema)
            with pytest.raises(WyrdError) as lossy:
                cast.log_table(lossy_table, name=name, schema=schema)
            assert lossy.value.code == INVALID, name
        exact = {
            "values": (column([2.0, None, -0.0], pa.float64()), integer),
            "lists": (column([[2.0, -0.0], None], float_list), listed),
            "structs": (column([{"x": 4.0}, {"x": None}], float_struct), nested),
            "decimals": (column([Decimal("2.00"), None], cents), integer),
            "encoded": (column([2.0, None, -0.0], encoded), integer),
            "unused": (
                pa.table(
                    {
                        "value": pa.DictionaryArray.from_arrays(
                            pa.array([1], pa.int8()), pa.array([1.5, 2.0])
                        )
                    }
                ),
                integer,
            ),
            "bounds": (column([9223372036854774784.0, None], pa.float64()), integer),
            "zoned": (
                pa.table(
                    {"value": pa.array([0, None, 1]).view(pa.timestamp("s", "not-a-timezone"))}
                ),
                integer,
            ),
            "precise": (column([2**53, None], pa.int64()), double),
            "scaled": (column([Decimal("1.550"), None], mills), scaled),
            "timed": (column([2000, None], nanos), micros),
            "tenths": (
                column([Decimal("0.3"), None, Decimal("9007199254740993.1")], pa.decimal128(17, 1)),
                double,
            ),
        }
        cast_outputs = {
            name: cast.log_table(table, name=name, schema=schema)
            for name, (table, schema) in exact.items()
        }
        payloads = cast.log_table(
            column(["nan(123)", None, "-nan(abc_9)", "1.5"], pa.string()),
            name="payloads",
            schema=double,
        )
    landed = bifrost.sql(
        f"SELECT value FROM {payloads.table_name} WHERE run_id = $1", [cast_id]
    ).to_arrow()
    parsed = sorted(map(str, landed.column("value").to_pylist()))
    assert parsed == ["1.5", "None", "nan", "nan"]
    for name, (table, schema) in exact.items():
        landed = bifrost.sql(
            f"SELECT value FROM {cast_outputs[name].table_name} WHERE run_id = $1", [cast_id]
        ).to_arrow()
        assert landed.schema.field("value").type == schema.field("value").type, name
        reference = table.cast(schema).column("value").to_pylist()
        assert sorted(landed.column("value").to_pylist(), key=str) == sorted(reference, key=str)
    values, lists = cast_outputs["values"], cast_outputs["lists"]
    for output, schema, source, accepted, refused, prefix in (
        (values, integer, pa.float64(), [3.0], [3.5], [3]),
        (lists, listed, float_list, [[3.0]], [[3.5]], [[3]]),
        (cast_outputs["encoded"], integer, encoded, [3.0], [3.5], [3]),
    ):
        partial = start_run("py-churn", run_name="cast-partial")
        with pytest.raises(WyrdError) as lossy:
            partial.log_table(
                pa.concat_tables([column(accepted, source), column(refused, source)]),
                name=output.name,
                schema=schema,
            )
        assert lossy.value.code == INVALID
        landed = bifrost.sql(
            f"SELECT value FROM {output.table_name} WHERE run_id = $1", [partial.run_id]
        ).to_arrow()
        assert landed.column("value").to_pylist() == prefix
        with pytest.raises(WyrdError) as failed:
            partial.end()
        assert failed.value.code == INVALID
        assert get_run(partial.run_id).status == "running"


def test_portable_rows_record_a_typed_table(wyrd_server: WyrdTestServer, bifrost: Bifrost) -> None:
    """Ordered scalar/null rows land as typed columns; ambiguous or malformed rows are refused."""
    columns = ["label", "actual", "probability", "kept"]
    with start_run("py-portable", run_name="rows") as run:
        run_id = run.run_id
        refusals = {
            "a repeated column": lambda: TableData(["a", "a"], []),
            "a short row": lambda: TableData(["a", "b"], [[1]]),
            "a NaN cell": lambda: TableData(["a"], [[float("nan")]]),
            "an infinite cell": lambda: TableData(["a"], [[float("inf")]]),
            "an integer beyond int64": lambda: TableData(["a"], [[2**64]]),
            "a nested cell": lambda: TableData(["a"], [[{"nested": 1}]]),  # ty: ignore[invalid-argument-type]
            "an untyped all-null column": lambda: run.log_table(
                TableData(["a"], [[None]]), name="scores"
            ),
            "untyped empty rows": lambda: run.log_table(TableData(["a"], []), name="scores"),
            "a column of mixed kinds": lambda: run.log_table(
                TableData(["a"], [["x"], [1]]), name="scores"
            ),
        }
        for case, refused in refusals.items():
            with pytest.raises(WyrdError) as invalid:
                refused()
            assert invalid.value.code == INVALID, case

        scores = run.log_table(
            TableData(
                columns,
                [["a", 1, 0.5, True], [None, -(2**62), 1, None], ["c", None, None, False]],
            ),
            name="scores",
        )
        assert (
            run.log_table(
                pa.table({"label": ["d"], "actual": [2], "probability": [0.25], "kept": [True]}),
                name="scores",
            )
            == scores
        )
        typed = pa.schema([("note", pa.string()), ("weight", pa.float64())])
        held = run.log_table(
            TableData(["note", "weight"], [[None, None]]), name="held", schema=typed
        )
        empty = run.log_table(TableData(["note", "weight"], []), name="empty", schema=typed)
        assert len({scores.table_name, held.table_name, empty.table_name}) == 3

    read_until(run_id, complete)
    table_artifacts = {
        item.path: item
        for item in artifacts_until(
            run_id, lambda items: {"scores", "held", "empty"} <= {item.path for item in items}
        ).items
    }
    assert {
        name: (item.kind, item.table_uid, item.table_name) for name, item in table_artifacts.items()
    } == {
        "scores": ("table", scores.table_uid, scores.table_name),
        "held": ("table", held.table_uid, held.table_name),
        "empty": ("table", empty.table_uid, empty.table_name),
    }
    rows = bifrost.sql(
        f"SELECT label, actual, probability, kept FROM {scores.table_name} "
        "WHERE run_id = $1 ORDER BY label NULLS FIRST",
        [run_id],
    ).to_arrow()
    assert rows.schema.names == columns
    assert [field.type for field in rows.schema] == [
        pa.string(),
        pa.int64(),
        pa.float64(),
        pa.bool_(),
    ]
    assert rows.to_pylist() == [
        {"label": None, "actual": -(2**62), "probability": 1.0, "kept": None},
        {"label": "a", "actual": 1, "probability": 0.5, "kept": True},
        {"label": "c", "actual": None, "probability": None, "kept": False},
        {"label": "d", "actual": 2, "probability": 0.25, "kept": True},
    ]
    held_rows = bifrost.sql(
        f"SELECT note, weight FROM {held.table_name} WHERE run_id = $1", [run_id]
    ).to_arrow()
    assert [field.type for field in held_rows.schema] == [pa.string(), pa.float64()]
    assert held_rows.to_pylist() == [{"note": None, "weight": None}]
    empty_rows = bifrost.sql(
        f"SELECT note, weight FROM {empty.table_name} WHERE run_id = $1", [run_id]
    ).to_arrow()
    assert [field.type for field in empty_rows.schema] == [pa.string(), pa.float64()]
    assert empty_rows.to_pylist() == []


def test_a_recorded_artifact_downloads_current_and_earlier_bytes(
    wyrd_server: WyrdTestServer, other_tenant: str, tmp_path: Path
) -> None:
    """A Run's current or earlier output downloads as verified bytes; bad selections are refused."""
    outputs = tmp_path / "outputs"
    (outputs / "by-step").mkdir(parents=True)
    (outputs / "a.txt").write_text("a")
    (outputs / "by-step" / "b.txt").write_text("bb")
    with start_run("py-downloads", run_name="snapshots") as run:
        first = run.log_text("first", path="notes/summary.txt")
        second = run.log_text("second take", path="notes/summary.txt")
        tree = run.log_artifact(outputs, path="outputs")
    read_until(run.run_id, complete)
    artifacts_until(
        run.run_id,
        lambda items: (
            {"notes/summary.txt", "outputs/a.txt", "outputs/by-step/b.txt"}
            <= {item.path for item in items}
        ),
    )
    before = get_run(run.run_id)

    current = download_artifact(run.run_id, "notes/summary.txt", tmp_path / "current")
    assert_type(current, DownloadOutcome)
    assert type(current) is DownloadOutcome
    assert current.bytes_written == 11
    assert (tmp_path / "current" / "summary.txt").read_text() == "second take"
    earlier = download_artifact(
        run.run_id, "notes/summary.txt", str(tmp_path / "earlier"), artifact=first
    )
    assert earlier.bytes_written == 5
    assert (tmp_path / "earlier" / "summary.txt").read_text() == "first"
    download_artifact(run.run_id, "notes/summary.txt", tmp_path / "earlier", artifact=second)
    assert (tmp_path / "earlier" / "summary.txt").read_text() == "second take"
    assert download_artifact(run.run_id, "outputs", tmp_path / "tree").bytes_written == 3
    assert (tmp_path / "tree" / "by-step" / "b.txt").read_text() == "bb"

    refused = tmp_path / "refused"
    foreign = WyrdClient(
        credential=wyrd_server.bootstrap_service_in_tenant(
            other_tenant, ["admin"], name="py-download-other"
        )
    )
    denied = WyrdClient(credential=wyrd_server.scoped_api_key("py_download_denied", []))
    refusals = {
        "a path without an output": (
            lambda: download_artifact(run.run_id, "notes/x.txt", refused),
            INVALID,
        ),
        "a prefix of a recorded path": (
            lambda: download_artifact(run.run_id, "notes", refused),
            INVALID,
        ),
        "an Artifact recorded at another path": (
            lambda: download_artifact(run.run_id, "notes/summary.txt", refused, artifact=tree),
            INVALID,
        ),
        "an unknown Run": (
            lambda: download_artifact(
                "01900000-0000-7000-8000-000000000000", "notes/summary.txt", refused
            ),
            "WYRD_EXPERIMENT_404_RUN_NOT_FOUND",
        ),
        "another tenant": (
            lambda: download_artifact(run.run_id, "notes/summary.txt", refused, client=foreign),
            "WYRD_EXPERIMENT_404_RUN_NOT_FOUND",
        ),
    }
    for case, (refusal, code) in refusals.items():
        with pytest.raises(WyrdError) as error:
            refusal()
        assert error.value.code == code, case
    with pytest.raises(WyrdError) as forbidden:
        download_artifact(run.run_id, "notes/summary.txt", refused, client=denied)
    assert "_403_" in forbidden.value.code
    assert not refused.exists()
    assert get_run(run.run_id).cards == before.cards


def test_a_training_error_ends_the_run_failed_and_keeps_the_error(
    wyrd_server: WyrdTestServer,
) -> None:
    """Cleanup drains and ends failed, raising the application's own error."""
    with pytest.raises(ValueError, match="diverged"):
        with start_run("py-churn", run_name="diverged") as run:
            run.log_metric(Metric("loss", 9.0, step=1))
            raise ValueError("diverged")

    record = read_until(run.run_id, complete)
    assert record.status == "failed"
    assert [metric.name for metric in record.metrics] == ["loss"]

    with pytest.raises(KeyboardInterrupt):
        with start_run("py-churn", run_name="cancelled") as cancelled:
            raise KeyboardInterrupt
    assert read_until(cancelled.run_id, complete).status == "killed"

    with start_run("py-churn", run_name="ended-early") as early:
        ended = early.end("killed")
        assert_type(ended, RunSummary)
        assert type(ended) is RunSummary
        assert (ended.run_id, ended.status) == (early.run_id, "killed")
        assert aware(ended.ended_at)
    assert early.status == "killed"
    assert read_until(early.run_id, complete).status == "killed"


def test_ending_a_handle_again_returns_the_same_run(wyrd_server: WyrdTestServer) -> None:
    """A repeated end with the same status replays it; another status conflicts."""
    run = start_run("py-churn", run_name="ended-twice")
    run.log_metric(Metric("loss", 0.5, step=1))
    first = run.end()
    again = run.end("finished")
    assert (again.run_id, again.status, again.ended_at) == (
        first.run_id,
        "finished",
        first.ended_at,
    )

    with pytest.raises(WyrdError) as conflict:
        run.end("failed")
    assert conflict.value.code == "WYRD_EXPERIMENT_409_STATUS_CONFLICT"
    with pytest.raises(WyrdError) as closed:
        run.log_metric(Metric("loss", 0.1, step=2))
    assert closed.value.code == "WYRD_EXPERIMENT_409_RUN_CLOSED"
    with run:
        pass
    assert run.status == "finished"

    record = read_until(run.run_id, complete)
    assert (record.status, record.ended_at) == ("finished", first.ended_at)
    history = get_metric_history(run.run_id, "loss")
    assert [(point.step, point.value) for point in history.items] == [(1, 0.5)]


def test_a_failed_drain_keeps_the_run_open_and_resume_continues_it(
    wyrd_server: WyrdTestServer,
) -> None:
    """Local parameter conflicts refuse before enqueue; a failed drain keeps the Run open and resumable."""
    # Parameter cache: identical repeat is a no-op, conflict fails locally before enqueue,
    # plural conflict is rejected atomically, and resume restores the cache from readback.
    resumable = start_run("py-churn", run_name="param-resume")
    resumable.log_parameter(Parameter("seed", 1))
    resumable.log_parameter(Parameter("seed", 1))
    with pytest.raises(WyrdError) as local_conflict:
        resumable.log_parameter(Parameter("seed", 2))
    assert local_conflict.value.code == "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT"
    with pytest.raises(WyrdError) as plural_conflict:
        resumable.log_parameters({"lr": 0.1, "seed": 2})
    assert plural_conflict.value.code == "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT"
    resumable.log_parameter(Parameter("lr", 0.2))
    read_until(resumable.run_id, lambda record: {"seed", "lr"} <= set(record.parameters))
    with resume_run(resumable.run_id, record_hardware=True) as resumed:
        assert resumed.run_id == resumable.run_id
        assert resumed.experiment_ref == resumable.experiment_ref
        resumed.log_parameter(Parameter("seed", 1))
        with pytest.raises(WyrdError) as resumed_conflict:
            resumed.log_parameter(Parameter("seed", 2))
        assert resumed_conflict.value.code == "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT"
        resumed.log_metric(Metric("loss", 0.2, step=1))

    record = read_until(
        resumable.run_id,
        lambda current: current.status == "finished" and current.hardware.enabled,
    )
    assert record.status == "finished"
    assert {name: (value.type, value.value) for name, value in record.parameters.items()} == {
        "seed": ("int", 1),
        "lr": ("float", 0.2),
    }
    assert record.hardware.enabled is True
    assert "memory.total_memory" in record.hardware.measurements

    # Failed drain via partial table write failure: context manager keeps application error
    # with cleanup note, Run stays running, and a normal exit raises the drain failure.
    oversized = "x" * (5 * 1024 * 1024)
    partial_table = pa.concat_tables(
        [
            pa.table({"note": pa.array(["accepted"], pa.string())}),
            pa.table({"note": pa.array([oversized], pa.string())}),
        ]
    )
    run = start_run("py-churn", run_name="failed-drain-with-exc")
    with pytest.raises(WyrdError) as refused:
        run.log_table(partial_table, name="drain_notes")
    assert refused.value.code == "WYRD_CLIENT_413_PAYLOAD_TOO_LARGE"
    with pytest.raises(ValueError, match="training failed") as raised:
        with run:
            raise ValueError("training failed")
    notes = "\n".join(getattr(raised.value, "__notes__", []))
    assert "WYRD_CLIENT_413_PAYLOAD_TOO_LARGE" in notes
    running = get_run(run.run_id)
    assert (running.status, running.ended_at) == ("running", None)
    with resume_run(run.run_id) as continued:
        continued.log_metric(Metric("loss", 0.1, step=2))
    assert read_until(run.run_id, complete).status == "finished"

    other = start_run("py-churn", run_name="failed-drain-at-exit")
    with pytest.raises(WyrdError) as refused_other:
        other.log_table(partial_table, name="drain_notes")
    assert refused_other.value.code == "WYRD_CLIENT_413_PAYLOAD_TOO_LARGE"
    with pytest.raises(WyrdError) as cleanup:
        with other:
            pass
    assert cleanup.value.code == "WYRD_CLIENT_413_PAYLOAD_TOO_LARGE"
    with pytest.raises(WyrdError) as repeated:
        other.end()
    assert repeated.value.code == "WYRD_EXPERIMENT_409_RUN_CLOSED"
    assert get_run(other.run_id).status == "running"


def test_unchanged_repeat_upload_reuses_reference_across_resume(
    wyrd_server: WyrdTestServer, tmp_path: Path
) -> None:
    """Repeating an unchanged upload reuses its remembered/restored reference; changes publish new."""
    report = tmp_path / "summary.csv"
    report.write_text("step,auc\n1,0.91\n")
    run = start_run("py-churn", run_name="upload-cache")
    first = run.log_artifact(report, path="reports/summary.csv")
    second = run.log_artifact(report, path="reports/summary.csv")
    assert second == first
    artifacts_until(
        run.run_id,
        lambda items: any(item.path == "reports/summary.csv" for item in items),
    )

    with resume_run(run.run_id) as resumed:
        after_resume = resumed.log_artifact(report, path="reports/summary.csv")
        assert after_resume == first
        report.write_text("step,auc\n1,0.91\n2,0.95\n")
        updated = resumed.log_artifact(report, path="reports/summary.csv")
        assert updated != first

    read_until(run.run_id, complete)
    history = artifacts_until(
        run.run_id,
        lambda items: len(items) == 2,
        path="reports/summary.csv",
        history=True,
    ).items
    assert {
        _uid(ref)
        for ref in (first, updated)
        if any(_uid(ref) in (item.storage_path or "") for item in history)
    } == {_uid(first), _uid(updated)}
    current_items = [item for item in history if item.current]
    assert len(current_items) == 1
    assert _uid(updated) in (current_items[0].storage_path or "")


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

    read_until(run_id, lambda record: record.status == "running")
    with resume_run(run_id) as resumed:
        resumed.log_metric(Metric("loss", 0.5, step=2))
    assert read_until(run_id, complete).status == "finished"


def test_a_trial_samples_its_hardware(wyrd_server: WyrdTestServer, bifrost: Bifrost) -> None:
    """Hardware recording samples the producer apart from metrics and stops with the Run."""
    with start_run("py-churn", run_name="sampled", record_hardware=True) as run:
        time.sleep(0.5)
        run.log_metric(Metric("loss", 0.5, step=1))

    record = read_until(run.run_id, complete)
    assert type(record.hardware) is HardwareRecording
    assert record.hardware.enabled is True
    for name in ("cpu.cpu_percent_utilization", "memory.total_memory", "process.resident_memory"):
        assert name in record.hardware.measurements, name
    rows = (
        bifrost.sql(
            "SELECT DISTINCT name FROM bifrost.experiments.hardware "
            "WHERE run_id = $1 ORDER BY name",
            [run.run_id],
        )
        .to_arrow()
        .to_pylist()
    )
    names = {row["name"] for row in rows}
    assert "process.resident_memory" in names
    assert "memory.total_memory" in names

    with start_run("py-churn", run_name="unsampled") as plain:
        plain.log_metric(Metric("loss", 0.5, step=1))
    unsampled = read_until(plain.run_id, complete).hardware
    assert (unsampled.enabled, unsampled.measurements, unsampled.limitations) == (False, [], [])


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
    assert record.experiment_ref.name == "churn-training"
    assert {name: (value.type, value.value) for name, value in record.parameters.items()} == {
        "learning_rate": ("float", 0.05),
        "max_depth": ("int", 3),
    }
    history = get_metric_history(run_id, "loss")
    assert [(point.step, point.value) for point in history.items] == [
        (1, 0.52),
        (2, 0.41),
        (3, 0.33),
    ]
    assert [item.path for item in list_artifacts(run_id).items] == ["notes/summary.txt"]
