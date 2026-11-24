"""Native ``wyrd._wyrd.experiment`` declarations, re-exported by ``wyrd.experiment``."""

from collections.abc import Mapping, Sequence
from datetime import datetime
from os import PathLike
from types import TracebackType
from typing import Any, Generic, Literal, TypeAlias, TypedDict, TypeVar, final

import pyarrow

from ..bifrost import PhysicalLayout
from ..cards import CardRef, DataSaveArgs, ModelSaveArgs, VersionBump
from ..client import WyrdClient
from ..data import DataCard
from ..model import ModelCard

_T = TypeVar("_T")

RunStatus: TypeAlias = Literal["running", "finished", "failed", "killed"]
"""A Run's lifecycle status."""

CardRole: TypeAlias = Literal["input", "output"]
"""Whether a Run consumed or produced a linked Card."""

Recording: TypeAlias = Literal["pending", "complete"]
"""Whether every accepted record of the selected history is visible."""

ParameterType: TypeAlias = Literal["int", "float", "str", "bool", "json"]
"""A recorded parameter value's canonical tag."""

MetricInput: TypeAlias = "Metric | Mapping[str, Any]"
"""A ``Metric`` or its ``name``/``value``/``step``/``timestamp`` field dictionary."""

ParameterInput: TypeAlias = "Parameter | Mapping[str, Any]"
"""A ``Parameter`` or its ``name``/``value`` field dictionary."""

class ExperimentSourceFields(TypedDict, total=False):
    """An ``ExperimentSource`` as a field dictionary."""

    repository: CardRef | Mapping[str, Any]
    commit: str
    uri: str
    dirty: bool

class RunQuery(TypedDict, total=False):
    """Filters, sort and page of a Run search; every filter given must hold."""

    experiment: str | CardRef
    statuses: list[RunStatus]
    cards: list[Mapping[str, Any]]
    labels: Mapping[str, str]
    parameters: Mapping[str, Mapping[str, Any]]
    metrics: list[Mapping[str, Any]]
    source: Mapping[str, Any]
    parent_run_id: str
    run_ids: list[str]
    started_from: datetime
    started_before: datetime
    ended_from: datetime
    ended_before: datetime
    metric_observed_from: datetime
    metric_observed_before: datetime
    include_pending: bool
    sort: Mapping[str, Any]
    cursor: str
    limit: int

@final
class Metric:
    """One immutable, validated metric sample of a Run.

    Example:
        ```python
        run.log_metric(Metric("loss", 0.42, step=3))
        ```
    """

    def __init__(
        self, name: str, value: float, *, step: int = 0, timestamp: datetime | None = None
    ) -> None:
        """Build a sample of ``value`` at ``step``.

        Args:
            name: The metric name.
            value: The finite observed value.
            step: The nonnegative training or evaluation step.
            timestamp: A timezone-aware observation instant; omitted, the
                instant the sample is logged.

        Raises:
            WyrdError: ``WYRD_EXPERIMENT_422_INVALID_INPUT`` for an empty or
                long name, a non-finite value, a negative step or a naive
                timestamp.
        """
        ...
    @property
    def name(self) -> str:
        """The metric name."""
        ...
    @property
    def value(self) -> float:
        """The observed value."""
        ...
    @property
    def step(self) -> int:
        """The training or evaluation step."""
        ...
    @property
    def timestamp(self) -> datetime | None:
        """The observation instant, ``None`` until the sample is logged."""
        ...

@final
class Parameter:
    """One immutable, validated Run parameter; its first value is fixed for the Run.

    Example:
        ```python
        run.log_parameter(Parameter("learning_rate", 0.05))
        ```
    """

    def __init__(self, name: str, value: Any) -> None:
        """Build a parameter.

        Args:
            name: The parameter name.
            value: A signed 64-bit integer, finite float, string, boolean, or
                JSON-compatible list or dictionary.

        Raises:
            WyrdError: ``WYRD_EXPERIMENT_422_INVALID_INPUT`` for an empty or
                long name, an integer outside the signed 64-bit range, a
                non-finite float or a value that is not JSON-compatible.
        """
        ...
    @property
    def name(self) -> str:
        """The parameter name."""
        ...
    @property
    def value(self) -> Any:
        """The parameter value."""
        ...

@final
class ParameterValue:
    """One recorded parameter value and its canonical type tag."""

    @property
    def type(self) -> ParameterType:
        """``int``, ``float``, ``str``, ``bool`` or ``json``."""
        ...
    @property
    def value(self) -> Any:
        """The value as the Python ``int``, ``float``, ``str``, ``bool`` or JSON value its tag names."""
        ...

@final
class TableData:
    """Portable table rows: ordered, unique columns and equal-width rows of scalar cells.

    Example:
        ```python
        run.log_table(TableData(["label", "score"], [["a", 0.9], ["b", None]]), name="scores")
        ```
    """

    def __init__(
        self, columns: Sequence[str], rows: Sequence[Sequence[str | int | float | bool | None]]
    ) -> None:
        """Validate ``rows`` under ``columns``.

        Args:
            columns: The column names, in order.
            rows: The rows, one cell per column.

        Raises:
            WyrdError: ``WYRD_EXPERIMENT_422_INVALID_INPUT`` for no, empty or
                repeated column names, a row of another width, or a cell that
                is not a string, a signed 64-bit integer, a finite float, a
                boolean or ``None``.
        """
        ...

@final
class MetricPoint:
    """One recorded metric sample."""

    @property
    def name(self) -> str:
        """The metric name."""
        ...
    @property
    def value(self) -> float:
        """The observed value."""
        ...
    @property
    def step(self) -> int:
        """The training or evaluation step."""
        ...
    @property
    def timestamp(self) -> datetime:
        """When the producer observed the sample, in UTC."""
        ...
    @property
    def recorded_at(self) -> datetime:
        """When the server recorded the sample, in UTC."""
        ...

@final
class ExperimentSource:
    """Where the code that produced a Run came from."""

    def __init__(
        self,
        *,
        repository: CardRef | None = None,
        commit: str | None = None,
        uri: str | None = None,
        dirty: bool | None = None,
    ) -> None:
        """Build a source.

        Args:
            repository: The exact producing Repository Card.
            commit: The producing commit; requires ``repository``.
            uri: The notebook, job or source location, recorded only.
            dirty: Whether the producing checkout had uncommitted changes.

        Raises:
            WyrdError: ``WYRD_EXPERIMENT_422_INVALID_INPUT`` for a reference
                to another kind, a commit without a repository, or an empty or
                long commit or URI.
        """
        ...
    @property
    def repository(self) -> CardRef | None:
        """The exact producing Repository Card, if recorded."""
        ...
    @property
    def commit(self) -> str | None:
        """The producing commit, if recorded."""
        ...
    @property
    def uri(self) -> str | None:
        """The source location, if recorded."""
        ...
    @property
    def dirty(self) -> bool | None:
        """Whether the checkout had uncommitted changes, if recorded."""
        ...

@final
class HardwareLimitation:
    """A hardware measurement a producer could not observe, and why."""

    @property
    def producer_id(self) -> str | None:
        """The producer that could not measure, when known."""
        ...
    @property
    def measurement(self) -> str:
        """The unavailable measurement."""
        ...
    @property
    def reason(self) -> str:
        """Why it is unavailable."""
        ...
    @property
    def observed_at(self) -> datetime:
        """When the producer observed the limitation, in UTC."""
        ...

@final
class HardwareRecording:
    """Whether a Run recorded hardware, what it measured and what it could not."""

    @property
    def enabled(self) -> bool:
        """Whether hardware recording was enabled for the Run."""
        ...
    @property
    def measurements(self) -> list[str]:
        """The hardware measurements recorded so far."""
        ...
    @property
    def limitations(self) -> list[HardwareLimitation]:
        """The measurements the producer reported unavailable."""
        ...

@final
class RunCardAssociation:
    """One exact Card a Run consumed or produced."""

    @property
    def card(self) -> CardRef:
        """The exact associated Card."""
        ...
    @property
    def role(self) -> CardRole:
        """``input`` or ``output``."""
        ...
    @property
    def context(self) -> str | None:
        """The user-chosen purpose, if any."""
        ...

@final
class RunTableOutput:
    """A Run's native table output and the Bifrost table its rows land in."""

    @property
    def name(self) -> str:
        """The logical output name."""
        ...
    @property
    def table_uid(self) -> str:
        """The resolved Bifrost table identity."""
        ...
    @property
    def table_name(self) -> str:
        """The resolved Bifrost table name."""
        ...
    @property
    def expected_rows(self) -> int | None:
        """The rows the Run's accepted writes appended, known once the Run ended."""
        ...

@final
class DownloadOutcome:
    """What one Artifact download wrote."""

    @property
    def bytes_written(self) -> int:
        """Total bytes written to the destination."""
        ...

@final
class RunArtifact:
    """One named Artifact output of a Run."""

    @property
    def path(self) -> str:
        """The Run-relative logical path."""
        ...
    @property
    def card(self) -> CardRef:
        """The exact Artifact Card holding the output."""
        ...
    @property
    def recorded_at(self) -> datetime:
        """When the server recorded the association, in UTC."""
        ...
    @property
    def current(self) -> bool:
        """Whether this is the path's current selection."""
        ...

class RunSummary:
    """One Run's identity, status, metadata, parameters and latest metrics."""

    @property
    def run_id(self) -> str:
        """The Run identity."""
        ...
    @property
    def experiment_ref(self) -> CardRef:
        """The exact Experiment the Run belongs to."""
        ...
    @property
    def run_name(self) -> str | None:
        """The display and search name, if any."""
        ...
    @property
    def parent_run_id(self) -> str | None:
        """The parent Run, for a child trial."""
        ...
    @property
    def status(self) -> RunStatus:
        """The lifecycle status."""
        ...
    @property
    def started_at(self) -> datetime:
        """When the server started the Run, in UTC."""
        ...
    @property
    def ended_at(self) -> datetime | None:
        """When the server ended the Run, ``None`` while it runs."""
        ...
    @property
    def description(self) -> str | None:
        """The current description, if any."""
        ...
    @property
    def labels(self) -> dict[str, str]:
        """The current labels."""
        ...
    @property
    def parameters(self) -> dict[str, ParameterValue]:
        """The recorded parameters by name."""
        ...
    @property
    def metrics(self) -> list[MetricPoint]:
        """The latest point of each metric series."""
        ...
    @property
    def source(self) -> ExperimentSource | None:
        """The producing source, ``None`` when none was recorded."""
        ...
    @property
    def recording(self) -> Recording:
        """``pending`` until every accepted record is visible, then ``complete``."""
        ...

@final
class RunRecord(RunSummary):
    """One Run in full: its summary plus linked Cards, hardware state and table outputs."""

    @property
    def cards(self) -> list[RunCardAssociation]:
        """The exact Cards associated with the Run."""
        ...
    @property
    def hardware(self) -> HardwareRecording:
        """The recorded hardware state."""
        ...
    @property
    def table_outputs(self) -> list[RunTableOutput]:
        """The native table outputs the Run bound."""
        ...

@final
class Page(Generic[_T]):
    """One bounded page of a tracking read."""

    @property
    def items(self) -> list[_T]:
        """The page's items, in the read's order."""
        ...
    @property
    def next_cursor(self) -> str | None:
        """The continuation of the same read; ``None`` on the last page."""
        ...
    @property
    def recording(self) -> Recording:
        """Whether the selected history is complete, independent of whether another page exists."""
        ...

@final
class ExperimentRun:
    """The recording handle of one Run.

    Recording methods validate and queue synchronously; publication, links
    and ``end`` wait for the server. Used as a context manager, a block that
    returns ends the Run ``finished``, one that raises ends it ``failed``, and
    a ``KeyboardInterrupt`` or cancellation ends it ``killed``; the block's own
    exception always propagates, carrying any cleanup failure as a note.
    Entering the context starts nothing.
    """

    def __enter__(self) -> ExperimentRun:
        """Return this handle; entering starts no Run."""
        ...
    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        traceback: TracebackType | None,
    ) -> bool:
        """End the Run unless it already ended, keeping the block's own exception.

        Args:
            exc_type: The raised exception's type, if any.
            exc: The raised exception, if any.
            traceback: The raised exception's traceback, if any.

        Raises:
            WyrdError: The cleanup failure, only when the block returned.
        """
        ...
    @property
    def run_id(self) -> str:
        """The Run identity."""
        ...
    @property
    def experiment_ref(self) -> CardRef:
        """The exact Experiment the Run belongs to."""
        ...
    @property
    def run_name(self) -> str | None:
        """The name the Run was started with, ``None`` when it has none."""
        ...
    @property
    def status(self) -> RunStatus:
        """``running`` while the handle records; the ended status after ``end``."""
        ...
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
        ...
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
        ...
    def log_parameter(self, parameter: ParameterInput) -> None:
        """Queue one parameter; its first value is fixed for the Run.

        Args:
            parameter: A ``Parameter`` or its field dictionary.

        Raises:
            WyrdError: As ``log_metric``.
        """
        ...
    def log_parameters(self, parameters: Sequence[ParameterInput] | Mapping[str, Any]) -> None:
        """Queue parameters, all or none.

        Args:
            parameters: ``Parameter`` records or field dictionaries, or a
                name-to-value mapping.

        Raises:
            WyrdError: As ``log_metric``.
        """
        ...
    def set_label(self, key: str, value: str) -> None:
        """Queue one label; a repeated key replaces its value.

        Args:
            key: The label key; protected keys are refused.
            value: The label value.

        Raises:
            WyrdError: As ``log_metric``.
        """
        ...
    def set_labels(self, labels: Mapping[str, str]) -> None:
        """Queue labels, all or none.

        Args:
            labels: The labels to set, from any string mapping.

        Raises:
            WyrdError: ``WYRD_EXPERIMENT_422_INVALID_INPUT`` for a value that is not a
                string mapping, then as ``log_metric``.
        """
        ...
    def set_description(self, description: str | None) -> None:
        """Queue a new description.

        Args:
            description: The description, or ``None`` to clear it.

        Raises:
            WyrdError: As ``log_metric``.
        """
        ...
    def log_artifact(
        self, source: CardRef | str | PathLike[str], path: str | None = None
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
        ...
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
        ...
    def log_table(
        self,
        data: Any,
        name: str,
        schema: pyarrow.Schema | None = None,
        layout: PhysicalLayout | Mapping[str, Any] | None = None,
    ) -> RunTableOutput:
        """Append rows to the Run's native table output ``name``.

        Args:
            data: Portable ``TableData``, a ``pyarrow.Table`` or
                ``RecordBatch``, a pandas ``DataFrame`` or a polars
                ``DataFrame``; other values need explicit conversion.
            name: The logical output name; every Run of the Experiment
                appends to the same Bifrost table.
            schema: An Arrow schema to cast ``data`` to first; for
                ``TableData``, the column types, otherwise inferred from the
                cells: ``bool``, ``int64``, ``float64`` (also for mixed
                ints and floats) or ``string``.
            layout: The table's physical layout on first registration.

        Returns:
            The output and the resolved Bifrost table its rows land in.

        Raises:
            TypeError: For an unsupported ``data`` value.
            WyrdError: ``WYRD_EXPERIMENT_422_INVALID_INPUT`` for an invalid
                name or a reserved column, for ``TableData`` whose types
                cannot be inferred (an empty or all-null column, or mixed
                kinds) without ``schema``, or data that does not fit
                ``schema``, and Bifrost's refusal of the schema, layout or
                rows. Rows accepted before a failure stay; once any row of
                the call may be durable, the failure also stops the Run's
                recording, so ``end`` raises it and the Run stays running.
        """
        ...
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
        ...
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
        ...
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
        ...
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
        ...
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
            WyrdError: ``WYRD_EXPERIMENT_422_INVALID_INPUT`` for an invalid
                context, and the declaration's errors.
        """
        ...
    def end(self, status: Literal["finished", "failed", "killed"] = "finished") -> RunSummary:
        """Deliver every queued record, then end the Run.

        The handle records nothing more afterwards, even when ending fails;
        a Run whose final delivery failed stays running and can be resumed.
        Ending again after a successful end returns the ended Run for the
        same status and refuses another with
        ``WYRD_EXPERIMENT_409_STATUS_CONFLICT``.

        Args:
            status: ``finished``, ``failed`` or ``killed``.

        Returns:
            The ended Run.

        Raises:
            WyrdError: The failed delivery's error, with the Run left
                running, the server's refusal of the end, or
                ``WYRD_EXPERIMENT_409_RUN_CLOSED`` once an end of this handle failed.
        """
        ...

def start_run(
    experiment: str | CardRef,
    *,
    run_name: str | None = None,
    description: str | None = None,
    labels: Mapping[str, str] | None = None,
    parent_run_id: str | None = None,
    source: ExperimentSource | ExperimentSourceFields | None = None,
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
    ...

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
    ...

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
    ...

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
    ...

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
    ...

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
    ...

def download_artifact(
    run_id: str,
    path: str,
    destination: str | PathLike[str],
    *,
    artifact: CardRef | None = None,
    client: WyrdClient | None = None,
) -> DownloadOutcome:
    """Download and verify the Artifact a Run recorded at ``path``.

    A file keeps its basename and a directory its relative paths beneath
    ``destination``, which is replaced only after every file verifies.
    Nothing is recorded on the Run.

    Example:
        ```python
        download_artifact(run_id, "plots/roc.png", "work/roc")
        ```

    Args:
        run_id: The Run that recorded the output.
        path: The output's exact logical path.
        destination: The directory the Artifact's files are written to.
        artifact: An exact Artifact recorded at ``path``, such as an
            earlier snapshot; omitted, the path's current one.
        client: The client to read as; omitted, the configured one.

    Returns:
        The bytes written.

    Raises:
        WyrdError: ``WYRD_EXPERIMENT_404_RUN_NOT_FOUND`` for an unknown or
            unreadable Run, ``WYRD_EXPERIMENT_422_INVALID_INPUT`` for a path
            without an output or an ``artifact`` not recorded there, and the
            download's authorization, transfer and integrity errors.
    """
    ...

__all__ = [
    "DownloadOutcome",
    "ExperimentRun",
    "ExperimentSource",
    "HardwareLimitation",
    "HardwareRecording",
    "Metric",
    "MetricPoint",
    "Page",
    "Parameter",
    "ParameterValue",
    "RunArtifact",
    "RunCardAssociation",
    "RunRecord",
    "RunSummary",
    "RunTableOutput",
    "TableData",
    "download_artifact",
    "get_metric_history",
    "get_run",
    "list_artifacts",
    "resume_run",
    "search_runs",
    "start_run",
]
