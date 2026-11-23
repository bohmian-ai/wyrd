"""Native ``wyrd._wyrd.experiment`` declarations the ``wyrd.experiment`` wrapper calls.

``Metric`` and ``Parameter`` are public through ``wyrd.experiment``; the
handle and functions here are private and wrapped there.
"""

from collections.abc import Mapping
from datetime import datetime
from os import PathLike
from typing import Any, final

from ..cards import CardRef
from ..client import WyrdClient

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
class ExperimentRun:
    """Native recording handle of one Run, wrapped by ``wyrd.experiment.ExperimentRun``."""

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
        """The Run name, if any."""
        ...
    @property
    def status(self) -> str:
        """``running``, or the status the handle ended the Run with."""
        ...
    def log_metric(self, metric: Any) -> None:
        """Queue one sample.

        Args:
            metric: A ``Metric`` or field dictionary.
        """
        ...
    def log_metrics(
        self, metrics: Any, *, step: int | None = None, timestamp: datetime | None = None
    ) -> None:
        """Queue samples, all or none.

        Args:
            metrics: Records or a name-to-value mapping.
            step: The mapping's shared step.
            timestamp: The mapping's shared observation instant.
        """
        ...
    def log_parameter(self, parameter: Any) -> None:
        """Queue one parameter.

        Args:
            parameter: A ``Parameter`` or field dictionary.
        """
        ...
    def log_parameters(self, parameters: Any) -> None:
        """Queue parameters, all or none.

        Args:
            parameters: Records or a name-to-value mapping.
        """
        ...
    def set_label(self, key: str, value: str) -> None:
        """Queue one label.

        Args:
            key: The label key.
            value: The label value.
        """
        ...
    def set_labels(self, labels: Mapping[str, str]) -> None:
        """Queue labels, all or none.

        Args:
            labels: The labels to set.
        """
        ...
    def set_description(self, description: str | None) -> None:
        """Queue a new description.

        Args:
            description: The description, or ``None`` to clear it.
        """
        ...
    def log_artifact(
        self, source: CardRef | str | PathLike[str], path: str | None = None
    ) -> CardRef:
        """Attach a file, directory or exact Artifact.

        Args:
            source: The local path or exact Artifact reference.
            path: The Run-relative logical path.
        """
        ...
    def log_plot(self, image: bytes, path: str) -> CardRef:
        """Publish rendered image bytes.

        Args:
            image: PNG or JPEG bytes.
            path: The logical path, ending in the image's extension.
        """
        ...
    def log_text(self, text: str, path: str) -> CardRef:
        """Publish text.

        Args:
            text: The text.
            path: The logical path.
        """
        ...
    def log_json(self, value: Any, path: str) -> CardRef:
        """Publish a JSON document.

        Args:
            value: The JSON-compatible value.
            path: The logical path, ending in ``.json``.
        """
        ...
    def log_table(
        self, name: str, batch_ipc: bytes, layout: Mapping[str, Any] | None = None
    ) -> dict[str, Any]:
        """Append one Arrow IPC batch to a table output.

        Args:
            name: The logical output name.
            batch_ipc: One single-batch Arrow IPC stream.
            layout: The physical layout on first registration.
        """
        ...
    def log_card(self, card: CardRef, role: str, context: str | None = None) -> CardRef:
        """Link an exact Card.

        Args:
            card: The exact reference.
            role: ``input`` or ``output``.
            context: The optional purpose.
        """
        ...
    def log_model(self, card: CardRef, role: str, context: str | None = None) -> CardRef:
        """Link an exact Model Card.

        Args:
            card: The exact Model reference.
            role: ``input`` or ``output``.
            context: The optional purpose.
        """
        ...
    def log_data(self, card: CardRef, role: str, context: str | None = None) -> CardRef:
        """Link an exact Data Card.

        Args:
            card: The exact Data reference.
            role: ``input`` or ``output``.
            context: The optional purpose.
        """
        ...
    def end(self, status: str = "finished") -> dict[str, Any]:
        """Drain and end the Run.

        Args:
            status: ``finished``, ``failed`` or ``killed``.
        """
        ...

def start_run(
    experiment: str | CardRef,
    options: Mapping[str, Any],
    *,
    record_hardware: bool = False,
    client: WyrdClient | None = None,
) -> ExperimentRun:
    """Start one fresh Run.

    Args:
        experiment: The Experiment name or exact reference.
        options: The optional start fields in their wire spelling.
        record_hardware: Whether the handle samples its producer's hardware.
        client: The client to connect as; omitted, the configured one.
    """
    ...

def resume_run(
    run_id: str, *, record_hardware: bool = False, client: WyrdClient | None = None
) -> ExperimentRun:
    """Open a new handle for one unfinished Run.

    Args:
        run_id: The Run to resume.
        record_hardware: Whether this handle samples its producer's hardware.
        client: The client to connect as; omitted, the configured one.
    """
    ...

def get_run(run_id: str, *, client: WyrdClient | None = None) -> Any:
    """Read one Run.

    Args:
        run_id: The Run to read.
        client: The client to connect as; omitted, the configured one.
    """
    ...

def search_runs(query: Mapping[str, Any], *, client: WyrdClient | None = None) -> Any:
    """Search Runs.

    Args:
        query: The ``RunQuery`` mapping.
        client: The client to connect as; omitted, the configured one.
    """
    ...

def get_metric_history(
    run_id: str, name: str, query: Mapping[str, Any], *, client: WyrdClient | None = None
) -> Any:
    """Read one page of a metric's samples.

    Args:
        run_id: The Run to read.
        name: The metric name.
        query: The ``MetricHistoryQuery`` mapping.
        client: The client to connect as; omitted, the configured one.
    """
    ...

def list_artifacts(
    run_id: str, query: Mapping[str, Any], *, client: WyrdClient | None = None
) -> Any:
    """Read one page of a Run's Artifact outputs.

    Args:
        run_id: The Run to read.
        query: The ``RunArtifactsQuery`` mapping.
        client: The client to connect as; omitted, the configured one.
    """
    ...

__all__ = [
    "ExperimentRun",
    "Metric",
    "Parameter",
    "get_metric_history",
    "get_run",
    "list_artifacts",
    "resume_run",
    "search_runs",
    "start_run",
]
