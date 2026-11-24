"""Python-only conversions the native ``ExperimentRun`` calls before publishing.

Matplotlib figures become image bytes and pandas, polars or pyarrow tables
become one Arrow IPC batch. Nothing here records, delivers or tracks state.
"""

from __future__ import annotations

import io
import os
import sys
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


def table_ipc(data: Any, schema: pyarrow.Schema | None) -> bytes:
    """One Arrow IPC batch of supported tabular data.

    pandas and polars are recognised only when the caller already imported
    them, so neither is imported here.

    Args:
        data: A pyarrow ``Table`` or ``RecordBatch``, or a pandas or polars ``DataFrame``.
        schema: An Arrow schema to cast ``data`` to first.

    Returns:
        The single-batch IPC stream.

    Raises:
        TypeError: For any other value.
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
    batch = batches[0] if batches else pyarrow.RecordBatch.from_pylist([], schema=table.schema)
    return _batch_ipc(batch)


def schema_ipc(schema: pyarrow.Schema) -> bytes:
    """An empty IPC batch carrying ``schema``, which types portable rows.

    Args:
        schema: The Arrow schema.

    Returns:
        The single-batch IPC stream.
    """
    return _batch_ipc(pyarrow.RecordBatch.from_pylist([], schema=schema))
