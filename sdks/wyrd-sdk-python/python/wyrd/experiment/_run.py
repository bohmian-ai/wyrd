"""Explicit Run handles, context-managed cleanup and Run reads.

The native handle owns validation, queueing, delivery, hardware sampling and
publication. This module adds only what is Python's own: the context manager,
Matplotlib and dataframe conversion, and declaring Card holders through
``wyrd.cards`` before their exact reference is linked.
"""

from __future__ import annotations

import asyncio
import io
import os
import sys
from collections.abc import Mapping, Sequence
from datetime import datetime
from pathlib import Path
from types import TracebackType
from typing import TYPE_CHECKING, Any, Generic, Literal, NotRequired, TypedDict, TypeVar

import pyarrow

from .._wyrd import experiment as _native
from .._wyrd.experiment import Metric, Parameter
from ..bifrost._client import PhysicalLayout, _batch_ipc
from ..cards import CardRef, Cards
from ..client import WyrdClient
from ..errors import WyrdError

if TYPE_CHECKING:
    from typing_extensions import Self

    from ..cards import DataSaveArgs, ModelSaveArgs, VersionBump
    from ..data import DataCard
    from ..model import ModelCard

_T = TypeVar("_T")

RunStatus = Literal["running", "finished", "failed", "killed"]
"""A Run's lifecycle status."""

CardRole = Literal["input", "output"]
"""Whether a Run consumed or produced a linked Card."""

MetricInput = Metric | Mapping[str, Any]
"""A ``Metric`` or its ``name``/``value``/``step``/``timestamp`` field dictionary."""

ParameterInput = Parameter | Mapping[str, Any]
"""A ``Parameter`` or its ``name``/``value`` field dictionary."""


class ExperimentSource(TypedDict, total=False):
    """Where the code that produced a Run came from."""

    repository: dict[str, Any]
    commit: str
    uri: str
    dirty: bool


class MetricPoint(TypedDict):
    """One recorded metric sample."""

    name: str
    value: float
    step: int
    timestamp: str
    recorded_at: str


class RunSummary(TypedDict):
    """One Run's identity, status and latest values."""

    run_id: str
    experiment_ref: dict[str, Any]
    run_name: NotRequired[str]
    parent_run_id: NotRequired[str]
    status: RunStatus
    started_at: str
    ended_at: NotRequired[str]
    description: NotRequired[str]
    labels: dict[str, str]
    parameters: dict[str, dict[str, Any]]
    metrics: list[MetricPoint]
    source: NotRequired[ExperimentSource]
    recording: Literal["pending", "complete"]


class RunCardAssociation(TypedDict):
    """One Card a Run consumed or produced."""

    card: dict[str, Any]
    role: CardRole
    context: NotRequired[str]


class HardwareLimitation(TypedDict):
    """A hardware measurement a producer could not observe, and why."""

    producer_id: NotRequired[str]
    measurement: str
    reason: str
    observed_at: str


class HardwareRecording(TypedDict):
    """Whether a Run recorded hardware, what it measured and what it could not."""

    enabled: bool
    measurements: NotRequired[list[str]]
    limitations: NotRequired[list[HardwareLimitation]]


class RunTableOutput(TypedDict):
    """A Run's native table output and the Bifrost table it lands in."""

    name: str
    table_uid: str
    table_name: str
    expected_rows: NotRequired[int]


class RunRecord(RunSummary):
    """One Run in full."""

    cards: list[RunCardAssociation]
    hardware: HardwareRecording
    table_outputs: list[RunTableOutput]


class RunArtifact(TypedDict):
    """One named Artifact output of a Run."""

    path: str
    card: dict[str, Any]
    recorded_at: str
    current: bool


class Page(TypedDict, Generic[_T]):
    """One bounded page of results."""

    items: list[_T]
    next_cursor: NotRequired[str]
    recording: Literal["pending", "complete"]


class RunQuery(TypedDict, total=False):
    """Filters, sort and page of a Run search; every filter given must hold."""

    experiment: str | dict[str, Any]
    statuses: list[RunStatus]
    cards: list[dict[str, Any]]
    labels: dict[str, str]
    parameters: dict[str, dict[str, Any]]
    metrics: list[dict[str, Any]]
    source: dict[str, Any]
    parent_run_id: str
    run_ids: list[str]
    started_from: datetime | str
    started_before: datetime | str
    ended_from: datetime | str
    ended_before: datetime | str
    metric_observed_from: datetime | str
    metric_observed_before: datetime | str
    include_pending: bool
    sort: dict[str, Any]
    cursor: str
    limit: int


_PLOT_FORMATS = {".png": "png", ".jpg": "jpeg", ".jpeg": "jpeg"}


class ExperimentRun:
    """The recording handle of one Run.

    Recording methods validate and queue synchronously; publication, links
    and ``end`` wait for the server. Used as a context manager, a block that
    returns ends the Run ``finished``, one that raises ends it ``failed``, and
    a ``KeyboardInterrupt`` or cancellation ends it ``killed``; the block's own
    exception always propagates, carrying any cleanup failure as a note.
    Entering the context starts nothing.
    """

    def __init__(self, native: _native.ExperimentRun, client: WyrdClient | None) -> None:
        """Wrap a native handle; ``start_run`` and ``resume_run`` build it.

        Args:
            native: The native recording handle.
            client: The client the handle connected as, reused to declare Cards.
        """
        self._native = native
        self._client = client
        self._ended = False

    def __enter__(self) -> Self:
        """Return this handle; entering starts no Run."""
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        traceback: TracebackType | None,
    ) -> None:
        """End the Run unless it already ended, keeping the block's own exception.

        Args:
            exc_type: The raised exception's type, if any.
            exc: The raised exception, if any.
            traceback: The raised exception's traceback, if any.

        Raises:
            WyrdError: The cleanup failure, only when the block returned.
        """
        if self._ended:
            return
        if exc is None:
            self.end("finished")
            return
        cancelled = isinstance(exc, (KeyboardInterrupt, asyncio.CancelledError))
        status: RunStatus = "killed" if cancelled else "failed"
        try:
            self.end(status)
        except WyrdError as cleanup:
            exc.add_note(f"ending Run {self.run_id} as {status} failed: [{cleanup.code}] {cleanup}")

    def __repr__(self) -> str:
        return f"ExperimentRun(run_id={self.run_id!r}, status={self.status!r})"

    @property
    def run_id(self) -> str:
        """The Run identity."""
        return self._native.run_id

    @property
    def experiment_ref(self) -> CardRef:
        """The exact Experiment the Run belongs to."""
        return self._native.experiment_ref

    @property
    def run_name(self) -> str | None:
        """The name the Run was started with, ``None`` when it has none."""
        return self._native.run_name

    @property
    def status(self) -> RunStatus:
        """``running`` while the handle records; the ended status after ``end``."""
        status: RunStatus = self._native.status  # ty: ignore[invalid-assignment]
        return status

    def log_metric(self, metric: MetricInput) -> None:
        """Queue one metric sample.

        Args:
            metric: A ``Metric`` or its field dictionary; unknown fields are refused.

        Raises:
            WyrdError: ``WYRD_EXPERIMENT_422_INVALID_INPUT`` for an invalid
                sample, ``WYRD_CLIENT_429_QUEUE_FULL`` when the queue is full,
                the error that stopped an earlier delivery, or
                ``WYRD_EXPERIMENT_409_RUN_CLOSED`` after ``end``.
        """
        self._native.log_metric(metric)

    def log_metrics(
        self,
        metrics: Sequence[MetricInput] | Mapping[str, float],
        *,
        step: int | None = None,
        timestamp: datetime | None = None,
    ) -> None:
        """Queue metric samples, all or none.

        Args:
            metrics: ``Metric`` records or field dictionaries, or a
                name-to-value mapping.
            step: The mapping's shared step, 0 when omitted.
            timestamp: The mapping's shared timezone-aware observation instant.

        Raises:
            WyrdError: As ``log_metric``, and
                ``WYRD_EXPERIMENT_422_INVALID_INPUT`` when ``step`` or
                ``timestamp`` is given with records, which carry their own.
        """
        self._native.log_metrics(metrics, step=step, timestamp=timestamp)

    def log_parameter(self, parameter: ParameterInput) -> None:
        """Queue one parameter; its first value is fixed for the Run.

        Args:
            parameter: A ``Parameter`` or its field dictionary.

        Raises:
            WyrdError: As ``log_metric``.
        """
        self._native.log_parameter(parameter)

    def log_parameters(self, parameters: Sequence[ParameterInput] | Mapping[str, Any]) -> None:
        """Queue parameters, all or none.

        Args:
            parameters: ``Parameter`` records or field dictionaries, or a
                name-to-value mapping.

        Raises:
            WyrdError: As ``log_metric``.
        """
        self._native.log_parameters(parameters)

    def set_label(self, key: str, value: str) -> None:
        """Queue one label; a repeated key replaces its value.

        Args:
            key: The label key; protected keys are refused.
            value: The label value.

        Raises:
            WyrdError: As ``log_metric``.
        """
        self._native.set_label(key, value)

    def set_labels(self, labels: Mapping[str, str]) -> None:
        """Queue labels, all or none.

        Args:
            labels: The labels to set.

        Raises:
            WyrdError: As ``log_metric``.
        """
        self._native.set_labels(dict(labels))

    def set_description(self, description: str | None) -> None:
        """Queue a new description.

        Args:
            description: The description, or ``None`` to clear it.

        Raises:
            WyrdError: As ``log_metric``.
        """
        self._native.set_description(description)

    def log_artifact(
        self, source: CardRef | str | os.PathLike[str], path: str | None = None
    ) -> CardRef:
        """Attach a local file or directory, or an exact Artifact, at a logical path.

        Args:
            source: A file or directory to publish, or an exact Artifact
                reference to attach without uploading it again.
            path: The Run-relative logical path; omitted, the source's
                basename or the Artifact's name.

        Returns:
            The exact Artifact reference; the same content at the same path
            returns the snapshot already published.

        Raises:
            WyrdError: ``WYRD_EXPERIMENT_422_INVALID_INPUT`` for an unsafe
                path or a reference to another kind, and the upload's errors.
        """
        return self._native.log_artifact(source, path)

    def log_plot(self, source: Any, path: str) -> CardRef:
        """Publish a rendered plot at a ``.png``, ``.jpg`` or ``.jpeg`` path.

        Args:
            source: Rendered PNG or JPEG bytes, an image file, or a
                Matplotlib figure, rendered in the path's format.
            path: The Run-relative logical path.

        Returns:
            The exact Artifact reference.

        Raises:
            TypeError: For any other source.
            WyrdError: ``WYRD_EXPERIMENT_422_INVALID_INPUT`` for an unsafe
                path, another extension or bytes that are not that image
                encoding, before anything is published.
        """
        if isinstance(source, (bytes, bytearray, memoryview)):
            image = bytes(source)
        elif isinstance(source, (str, os.PathLike)):
            image = Path(source).read_bytes()
        elif callable(getattr(source, "savefig", None)):
            buffer = io.BytesIO()
            source.savefig(buffer, format=_PLOT_FORMATS.get(Path(path).suffix.lower(), "png"))
            image = buffer.getvalue()
        else:
            raise TypeError(
                "log_plot takes rendered image bytes, an image file, or a Matplotlib figure; "
                f"got {type(source).__name__}"
            )
        return self._native.log_plot(image, path)

    def log_table(
        self,
        data: Any,
        name: str,
        schema: pyarrow.Schema | None = None,
        layout: PhysicalLayout | Mapping[str, Any] | None = None,
    ) -> RunTableOutput:
        """Append rows to the Run's native table output ``name``.

        Args:
            data: A ``pyarrow.Table`` or ``RecordBatch``, a pandas
                ``DataFrame`` or a polars ``DataFrame``; other values need
                explicit conversion.
            name: The logical output name; every Run of the Experiment
                appends to the same Bifrost table.
            schema: An Arrow schema to cast ``data`` to first.
            layout: The table's physical layout on first registration.

        Returns:
            The output and the resolved Bifrost table its rows land in.

        Raises:
            TypeError: For an unsupported ``data`` value.
            WyrdError: ``WYRD_EXPERIMENT_422_INVALID_INPUT`` for an invalid
                name or a reserved column, and Bifrost's refusal of the
                schema, layout or rows.
        """
        batch = _record_batch(data, schema)
        output: RunTableOutput = self._native.log_table(  # ty: ignore[invalid-assignment]
            name, _batch_ipc(batch), None if layout is None else dict(layout)
        )
        return output

    def log_text(self, text: str, path: str) -> CardRef:
        """Publish text at a logical path.

        Args:
            text: The text, stored as given.
            path: The Run-relative logical path.

        Returns:
            The exact Artifact reference.

        Raises:
            WyrdError: As ``log_artifact``.
        """
        return self._native.log_text(text, path)

    def log_json(self, value: Any, path: str) -> CardRef:
        """Publish a JSON document at a ``.json`` path.

        Args:
            value: A JSON-compatible value.
            path: The Run-relative logical path.

        Returns:
            The exact Artifact reference.

        Raises:
            WyrdError: ``WYRD_EXPERIMENT_422_INVALID_INPUT`` for another
                extension or a value that is not JSON-compatible.
        """
        return self._native.log_json(value, path)

    def log_model(
        self,
        card: ModelCard[Any] | CardRef,
        role: CardRole = "output",
        context: str | None = None,
        version_bump: VersionBump | None = None,
        save_args: ModelSaveArgs | None = None,
    ) -> CardRef:
        """Link a Model Card to the Run, declaring a holder first.

        Args:
            card: A ``ModelCard``, declared through ``Cards.model``, or an exact Model reference.
            role: ``input`` or ``output``.
            context: The optional purpose, such as ``training``.
            version_bump: How a declared holder's version is derived.
            save_args: Options forwarded to a declared holder's interface.

        Returns:
            The exact reference that was linked.

        Raises:
            WyrdError: ``WYRD_EXPERIMENT_422_INVALID_INPUT`` for a Card of
                another kind or an invalid context, and the declaration's
                errors.
        """
        if not isinstance(card, CardRef):
            card = _declared(self._cards().model, card, version_bump, save_args)
        return self._native.log_model(card, role, context)

    def log_data(
        self,
        card: DataCard[Any] | CardRef,
        role: CardRole = "output",
        context: str | None = None,
        version_bump: VersionBump | None = None,
        save_args: DataSaveArgs | None = None,
    ) -> CardRef:
        """Link a Data Card to the Run, declaring a holder first.

        Args:
            card: A ``DataCard``, declared through ``Cards.data``, or an exact Data reference.
            role: ``input`` or ``output``.
            context: The optional purpose, such as ``training``.
            version_bump: How a declared holder's version is derived.
            save_args: Options forwarded to a declared holder's interface.

        Returns:
            The exact reference that was linked.

        Raises:
            WyrdError: ``WYRD_EXPERIMENT_422_INVALID_INPUT`` for a Card of
                another kind or an invalid context, and the declaration's
                errors.
        """
        if not isinstance(card, CardRef):
            card = _declared(self._cards().data, card, version_bump, save_args)
        return self._native.log_data(card, role, context)

    def log_card(
        self,
        card: Any,
        role: CardRole = "output",
        context: str | None = None,
        version_bump: VersionBump | None = None,
        save_args: DataSaveArgs | ModelSaveArgs | None = None,
    ) -> CardRef:
        """Link a Card to the Run, declaring a holder first.

        Args:
            card: Any declarable Card, declared through ``Cards.declare``, or an exact reference.
            role: ``input`` or ``output``.
            context: The optional purpose, such as ``training``.
            version_bump: How a declared holder's version is derived.
            save_args: Options forwarded to a declared holder's interface.

        Returns:
            The exact reference that was linked.

        Raises:
            WyrdError: ``WYRD_EXPERIMENT_422_INVALID_INPUT`` for an invalid context, and the declaration's
                errors.
        """
        if not isinstance(card, CardRef):
            card = _declared(self._cards(), card, version_bump, save_args)
        return self._native.log_card(card, role, context)

    def end(self, status: RunStatus = "finished") -> RunSummary:
        """Deliver every queued record, then end the Run.

        The handle records nothing more afterwards, even when ending fails;
        a Run whose final delivery failed stays running and can be resumed.

        Args:
            status: ``finished``, ``failed`` or ``killed``.

        Returns:
            The ended Run.

        Raises:
            WyrdError: The failed delivery's error, with the Run left
                running, or the server's refusal of the end.
        """
        if status in ("finished", "failed", "killed"):
            self._ended = True
        summary: RunSummary = self._native.end(status)  # ty: ignore[invalid-assignment]
        return summary

    def _cards(self) -> Cards:
        """The registry client, as the same principal as this handle."""
        return Cards(self._client)


def _declared(registry: Any, card: Any, version_bump: Any, save_args: Any) -> CardRef:
    """Declare a Card holder through ``registry`` and return its exact reference."""
    options: dict[str, Any] = {}
    if version_bump is not None:
        options["version_bump"] = version_bump
    if save_args is not None:
        options["save_args"] = save_args
    return registry.declare(card, **options).root


def _record_batch(data: Any, schema: pyarrow.Schema | None) -> pyarrow.RecordBatch:
    """Convert supported tabular ``data`` into one Arrow batch.

    pandas and polars are recognised only when the caller already imported
    them, so neither is imported here.
    """
    pandas = sys.modules.get("pandas")
    polars = sys.modules.get("polars")
    if isinstance(data, pyarrow.RecordBatch):
        table = pyarrow.Table.from_batches([data])
    elif isinstance(data, pyarrow.Table):
        table = data
    elif pandas is not None and isinstance(data, pandas.DataFrame):
        table = pyarrow.Table.from_pandas(data, preserve_index=False)
    elif polars is not None and isinstance(data, polars.DataFrame):
        table = data.to_arrow()
    else:
        raise TypeError(
            "log_table takes a pyarrow Table or RecordBatch, a pandas DataFrame, or a polars "
            f"DataFrame; convert {type(data).__name__} explicitly"
        )
    if schema is not None:
        table = table.cast(schema)
    batches = table.combine_chunks().to_batches()
    if not batches:
        return pyarrow.RecordBatch.from_pylist([], schema=table.schema)
    return batches[0]


def _query(fields: Mapping[str, Any]) -> dict[str, Any]:
    """The given query fields, datetimes as RFC 3339 text."""
    return {
        key: value.isoformat() if isinstance(value, datetime) else value
        for key, value in fields.items()
        if value is not None
    }


def start_run(
    experiment: str | CardRef,
    *,
    run_name: str | None = None,
    description: str | None = None,
    labels: Mapping[str, str] | None = None,
    parent_run_id: str | None = None,
    source: ExperimentSource | None = None,
    record_hardware: bool = False,
    client: WyrdClient | None = None,
) -> ExperimentRun:
    """Start one fresh Run and return its recording handle.

    Args:
        experiment: An Experiment name, which selects its latest Active
            version and declares a minimal one when none exists, or an exact
            Experiment reference.
        run_name: The Run's display name.
        description: The Run's description.
        labels: The labels the Run starts with.
        parent_run_id: The Run this one nests under.
        source: Where the producing code came from.
        record_hardware: Whether this handle samples its producer's hardware.
        client: The client to record as; omitted, the configured one.

    Returns:
        The handle; use it as a context manager to end the Run on exit.

    Raises:
        WyrdError: ``WYRD_EXPERIMENT_422_INVALID_INPUT`` for invalid
            options, and the server's refusal of the start.

    Example:
        ```python
        with start_run("churn", run_name="depth-3") as run:
            run.log_parameters({"max_depth": 3})
            run.log_metrics({"auc": 0.91}, step=10)
        ```
    """
    options = {
        "run_name": run_name,
        "description": description,
        "labels": None if labels is None else dict(labels),
        "parent_run_id": parent_run_id,
        "source": None if source is None else dict(source),
    }
    native = _native.start_run(
        experiment,
        {key: value for key, value in options.items() if value is not None},
        record_hardware=record_hardware,
        client=client,
    )
    return ExperimentRun(native, client)


def resume_run(
    run_id: str, *, record_hardware: bool = False, client: WyrdClient | None = None
) -> ExperimentRun:
    """Open a new recording handle for one unfinished Run.

    The previous handle must have stopped. Records it accepted but never
    delivered are not recovered; resuming without hardware recording hides
    nothing the Run already recorded.

    Args:
        run_id: The Run to continue.
        record_hardware: Whether this handle samples its producer's hardware.
        client: The client to record as; omitted, the configured one.

    Returns:
        The handle.

    Raises:
        WyrdError: ``WYRD_EXPERIMENT_404_RUN_NOT_FOUND`` or
            ``WYRD_EXPERIMENT_409_RUN_CLOSED``.
    """
    native = _native.resume_run(run_id, record_hardware=record_hardware, client=client)
    return ExperimentRun(native, client)


def get_run(run_id: str, *, client: WyrdClient | None = None) -> RunRecord:
    """Read one Run in full.

    Args:
        run_id: The Run to read.
        client: The client to read as; omitted, the configured one.

    Returns:
        The Run, its linked Cards, hardware recording and table outputs.

    Raises:
        WyrdError: ``WYRD_EXPERIMENT_404_RUN_NOT_FOUND``.
    """
    record: RunRecord = _native.get_run(run_id, client=client)
    return record


def search_runs(
    query: RunQuery | None = None, *, client: WyrdClient | None = None
) -> Page[RunSummary]:
    """Search the Runs the caller may read.

    Args:
        query: Filters, sort and page; omitted, every readable Run.
        client: The client to read as; omitted, the configured one.

    Returns:
        One page of Runs.

    Raises:
        WyrdError: ``WYRD_EXPERIMENT_422_INVALID_INPUT`` for an invalid query.
    """
    page: Page[RunSummary] = _native.search_runs(_query(query or {}), client=client)
    return page


def get_metric_history(
    run_id: str,
    name: str,
    *,
    observed_from: datetime | None = None,
    observed_before: datetime | None = None,
    order: Literal["recorded", "step", "observed_at"] | None = None,
    direction: Literal["asc", "desc"] | None = None,
    cursor: str | None = None,
    limit: int | None = None,
    client: WyrdClient | None = None,
) -> Page[MetricPoint]:
    """Read one page of a metric's recorded samples.

    Args:
        run_id: The Run to read.
        name: The metric name.
        observed_from: Inclusive lower observation bound.
        observed_before: Exclusive upper observation bound.
        order: ``recorded`` (default), ``step`` or ``observed_at``.
        direction: ``asc`` (default) or ``desc``.
        cursor: The previous page's ``next_cursor``.
        limit: Page size, at most 200.
        client: The client to read as; omitted, the configured one.

    Returns:
        One page of samples.

    Raises:
        WyrdError: ``WYRD_EXPERIMENT_404_RUN_NOT_FOUND`` or
            ``WYRD_EXPERIMENT_422_INVALID_INPUT``.
    """
    query = _query(
        {
            "observed_from": observed_from,
            "observed_before": observed_before,
            "order": order,
            "direction": direction,
            "cursor": cursor,
            "limit": limit,
        }
    )
    page: Page[MetricPoint] = _native.get_metric_history(run_id, name, query, client=client)
    return page


def list_artifacts(
    run_id: str,
    *,
    path: str = "",
    history: bool = False,
    cursor: str | None = None,
    limit: int | None = None,
    client: WyrdClient | None = None,
) -> Page[RunArtifact]:
    """Read one page of a Run's named Artifact outputs.

    Args:
        run_id: The Run to read.
        path: A logical path prefix; empty lists every output.
        history: Include earlier snapshots, not only current outputs.
        cursor: The previous page's ``next_cursor``.
        limit: Page size, at most 200.
        client: The client to read as; omitted, the configured one.

    Returns:
        One page of outputs.

    Raises:
        WyrdError: ``WYRD_EXPERIMENT_404_RUN_NOT_FOUND`` or
            ``WYRD_EXPERIMENT_422_INVALID_INPUT``.
    """
    query = _query(
        {"path": path or None, "history": history or None, "cursor": cursor, "limit": limit}
    )
    page: Page[RunArtifact] = _native.list_artifacts(run_id, query, client=client)
    return page
