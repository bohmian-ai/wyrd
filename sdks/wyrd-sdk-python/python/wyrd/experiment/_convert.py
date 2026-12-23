"""Python-only conversions the native ``ExperimentRun`` calls before publishing.

Matplotlib figures become image bytes and an Arrow schema becomes the empty
IPC batch that types portable rows. Nothing here records, delivers or tracks
state.
"""

from __future__ import annotations

import io
import os
from pathlib import Path
from typing import Any

import pyarrow

from ..bifrost._client import _batch_ipc

_PLOT_FORMATS = {".png": "png", ".jpg": "jpeg", ".jpeg": "jpeg"}


def plot_image(source: Any, path: str) -> bytes:
    """Rendered image bytes of a plot source.

    Args:
        source: Image bytes, an image file, or a Matplotlib figure, rendered in
            the format ``path``'s extension names.
        path: The Run-relative logical path.

    Returns:
        The image bytes.

    Raises:
        TypeError: For any other source.
    """
    if isinstance(source, (bytes, bytearray, memoryview)):
        return bytes(source)
    if isinstance(source, (str, os.PathLike)):
        return Path(source).read_bytes()
    if callable(getattr(source, "savefig", None)):
        buffer = io.BytesIO()
        source.savefig(buffer, format=_PLOT_FORMATS.get(Path(path).suffix.lower(), "png"))
        return buffer.getvalue()
    raise TypeError(
        "log_plot takes rendered image bytes, an image file, or a Matplotlib figure; "
        f"got {type(source).__name__}"
    )


def schema_ipc(schema: pyarrow.Schema) -> bytes:
    """An empty IPC batch carrying ``schema``, which types portable rows.

    Args:
        schema: The Arrow schema.

    Returns:
        The single-batch IPC stream.
    """
    return _batch_ipc(pyarrow.RecordBatch.from_pylist([], schema=schema))
