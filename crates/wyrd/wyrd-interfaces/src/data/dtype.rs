//! Data source detection and Python type guards.

use std::path::Path;

#[cfg(feature = "python")]
use {
    pyo3::exceptions::PyModuleNotFoundError,
    pyo3::prelude::*,
    pyo3::types::{PyAny, PyDict, PyString, PyTuple},
    serde_json::{Map, Value},
    std::collections::BTreeMap,
    std::path::PathBuf,
    wyrd_spec::card::data::DataSchema,
    wyrd_spec::card::field::{Dim, FieldSpec},
    wyrd_spec::ids::ColumnName,
    wyrd_types::dtype::normalize_dtype,
    wyrd_utils::py::pyobject_to_json,
};

#[cfg(feature = "python")]
use wyrd_utils::py::WyrdPyResult;

/// Detected Python data source family used to build a `DataInterface`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataSourceKind {
    /// A `pandas.DataFrame`.
    Pandas,
    /// A `polars.DataFrame`.
    Polars,
    /// A `pyarrow.Table`.
    Arrow,
    /// A parquet path.
    ParquetPath,
    /// A `numpy.ndarray`.
    Numpy,
    /// A `torch.Tensor`.
    Torch,
    /// A SQL query dictionary.
    Sql,
    /// A JSON Lines path.
    JsonlPath,
    /// An image directory.
    ImageDirectory,
    /// A text directory.
    TextDirectory,
    /// A `datasets.Dataset`.
    Huggingface,
}

/// Return a JSONL compression label from a path suffix.
#[must_use]
pub fn jsonl_compression_for_path(path: &Path) -> Option<&'static str> {
    if path_has_extension(path, "gz") && path_stem_has_extension(path, "jsonl") {
        Some("gzip")
    } else if path_has_extension(path, "zst") && path_stem_has_extension(path, "jsonl") {
        Some("zstd")
    } else if path_has_extension(path, "jsonl") {
        Some("none")
    } else {
        None
    }
}

/// Return true when a path suffix identifies parquet data.
#[must_use]
pub fn is_parquet_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("parquet"))
}

/// Infer a Wyrd `DataSchema` for a Python data object held by an interface.
///
/// # Errors
/// Returns a Wyrd Python-boundary error when the object cannot be inspected or
/// its dtype values are not in the locked normalization table.
#[cfg(feature = "python")]
pub fn infer_schema_for_interface(
    py: Python<'_>,
    data: &Bound<'_, PyAny>,
    kind: &str,
) -> WyrdPyResult<DataSchema> {
    match kind {
        "Pandas" => infer_pandas_schema(data),
        "Polars" => infer_polars_schema(data),
        "Parquet" if is_path_like(py, data)? => infer_parquet_path_schema(py, data),
        "Arrow" | "Parquet" => infer_arrow_schema(data),
        "Numpy" => infer_numpy_schema(data),
        "Torch" => infer_torch_schema(data),
        "Jsonl" => infer_jsonl_schema(py, data),
        "Sql" | "Image" | "Text" | "Huggingface" => Ok(DataSchema::empty()),
        _ => Err(crate::error::unknown_data_type(format!(
            "unknown DataCard interface kind: {kind}"
        ))
        .into()),
    }
}

/// Normalize a live Python dtype object into a canonical Wyrd dtype string.
///
/// `source` selects the existing dtype normalization table. `NumPy` uses the
/// same private dtype extraction path as `DataInterface` schema inference; other
/// sources stringify the dtype object before normalization.
///
/// # Errors
/// Returns a Wyrd Python-boundary error when dtype inspection fails or the
/// resulting token is outside the locked normalization table.
#[cfg(feature = "python")]
pub fn dtype_string_from_py(
    _py: Python<'_>,
    source: &str,
    obj: &Bound<'_, PyAny>,
) -> WyrdPyResult<String> {
    let dtype = if source.eq_ignore_ascii_case("numpy") {
        numpy_dtype_string(obj)?
    } else {
        obj.str()?.extract::<String>()?
    };
    normalize_dtype(source, &dtype).map_err(Into::into)
}

/// Infer ordered Wyrd field specs from a supported Python data object.
///
/// This promotes the existing `DataInterface` schema inference path for model
/// signatures. Tabular objects return scalar fields; `NumPy` and `Torch` tensors
/// return the existing tensor field shape emitted by `DataInterface`.
///
/// # Errors
/// Returns a Wyrd Python-boundary error when the object is unsupported or its
/// dtype/shape cannot be inspected.
#[cfg(feature = "python")]
pub fn fields_from_py(py: Python<'_>, data: &Bound<'_, PyAny>) -> WyrdPyResult<Vec<FieldSpec>> {
    if is_pandas_dataframe(py, data)? {
        return Ok(infer_pandas_schema(data)?.columns);
    }
    if is_polars_dataframe(py, data)? {
        return Ok(infer_polars_schema(data)?.columns);
    }
    if is_pyarrow_table(py, data)? {
        return Ok(infer_arrow_schema(data)?.columns);
    }
    if is_numpy_array(py, data)? {
        return Ok(infer_numpy_schema(data)?.columns);
    }
    if is_torch_tensor(py, data)? {
        return Ok(infer_torch_schema(data)?.columns);
    }
    Err(crate::error::unknown_data_type(
        "expected pandas.DataFrame, polars.DataFrame, pyarrow.Table, numpy.ndarray, or torch.Tensor",
    ).into())
}

/// Infer the canonical dtype for a `NumPy` object when present.
#[cfg(feature = "python")]
pub fn numpy_dtype(py: Python<'_>, data: Option<&Py<PyAny>>) -> Option<WyrdPyResult<String>> {
    data.map(|value| {
        let bound = value.bind(py);
        let dtype = numpy_dtype_string(bound)?;
        normalize_dtype("numpy", &dtype).map_err(Into::into)
    })
}

/// Infer the shape for a `NumPy` object when present.
#[cfg(feature = "python")]
pub fn numpy_shape(py: Python<'_>, data: Option<&Py<PyAny>>) -> Option<WyrdPyResult<Vec<i64>>> {
    data.map(|value| shape_values(value.bind(py)))
}

/// Detect the source family for a raw Python data object.
///
/// Detection order is locked: pandas, polars, pyarrow, numpy, torch,
/// `HuggingFace` datasets, SQL dict, then path-like dispatch.
#[cfg(feature = "python")]
pub fn detect_data_source(py: Python<'_>, data: &Bound<'_, PyAny>) -> WyrdPyResult<DataSourceKind> {
    if is_pandas_dataframe(py, data)? {
        return Ok(DataSourceKind::Pandas);
    }
    if is_polars_dataframe(py, data)? {
        return Ok(DataSourceKind::Polars);
    }
    if is_pyarrow_table(py, data)? {
        return Ok(DataSourceKind::Arrow);
    }
    if is_numpy_array(py, data)? {
        return Ok(DataSourceKind::Numpy);
    }
    if is_torch_tensor(py, data)? {
        return Ok(DataSourceKind::Torch);
    }
    if is_huggingface_dataset(py, data)? {
        return Ok(DataSourceKind::Huggingface);
    }
    if data.is_instance_of::<PyDict>() {
        return Ok(DataSourceKind::Sql);
    }
    if is_path_like(py, data)? {
        let path = extract_pathbuf(data)?;
        if is_parquet_path(&path) {
            return Ok(DataSourceKind::ParquetPath);
        }
        if jsonl_compression_for_path(&path).is_some() {
            return Ok(DataSourceKind::JsonlPath);
        }
        if path.is_dir() {
            return if directory_contains_image_file(&path) {
                Ok(DataSourceKind::ImageDirectory)
            } else {
                Ok(DataSourceKind::TextDirectory)
            };
        }
    }
    Err(crate::error::unknown_data_type(
        "DataCard requires a supported data object, SQL dictionary, or data path",
    )
    .into())
}

/// Return true when a Python object can be coerced through `os.fspath`.
#[cfg(feature = "python")]
pub fn is_path_like(py: Python<'_>, data: &Bound<'_, PyAny>) -> WyrdPyResult<bool> {
    if data.is_instance_of::<PyString>() {
        return Ok(true);
    }
    if !data.hasattr("__fspath__")? {
        return Ok(false);
    }
    let os = py.import("os")?;
    Ok(os.call_method1("fspath", (data,)).is_ok())
}

/// Coerce a Python string or path-like object into a local path.
#[cfg(feature = "python")]
pub fn extract_pathbuf(data: &Bound<'_, PyAny>) -> WyrdPyResult<PathBuf> {
    if data.is_instance_of::<PyString>() {
        return Ok(PathBuf::from(data.extract::<String>()?));
    }
    let os = data.py().import("os")?;
    let path = os.call_method1("fspath", (data,))?;
    Ok(PathBuf::from(path.extract::<String>()?))
}

/// Infer a JSONL compression label from a Python path-like object.
#[cfg(feature = "python")]
pub fn jsonl_compression_from_path(data: &Bound<'_, PyAny>) -> WyrdPyResult<String> {
    let path = extract_pathbuf(data)?;
    jsonl_compression_for_path(&path)
        .map(str::to_string)
        .ok_or_else(|| {
            crate::error::validation_with_details(
                "JSONL data paths must end with .jsonl, .jsonl.gz, or .jsonl.zst",
                serde_json::json!({ "path": path.to_string_lossy() }),
            )
        })
        .map_err(Into::into)
}

/// Require a `pandas.DataFrame`.
#[cfg(feature = "python")]
pub fn ensure_pandas_dataframe(py: Python<'_>, data: &Bound<'_, PyAny>) -> WyrdPyResult<()> {
    ensure_kind(py, data, DataSourceKind::Pandas, "pandas.DataFrame")
}

/// Require a `polars.DataFrame`.
#[cfg(feature = "python")]
pub fn ensure_polars_dataframe(py: Python<'_>, data: &Bound<'_, PyAny>) -> WyrdPyResult<()> {
    ensure_kind(py, data, DataSourceKind::Polars, "polars.DataFrame")
}

/// Require a `pyarrow.Table`.
#[cfg(feature = "python")]
pub fn ensure_pyarrow_table(py: Python<'_>, data: &Bound<'_, PyAny>) -> WyrdPyResult<()> {
    ensure_kind(py, data, DataSourceKind::Arrow, "pyarrow.Table")
}

/// Require a `numpy.ndarray`.
#[cfg(feature = "python")]
pub fn ensure_numpy_array(py: Python<'_>, data: &Bound<'_, PyAny>) -> WyrdPyResult<()> {
    ensure_kind(py, data, DataSourceKind::Numpy, "numpy.ndarray")
}

/// Require a `torch.Tensor` or mapping of tensor values.
#[cfg(feature = "python")]
pub fn ensure_torch_tensor_or_mapping(py: Python<'_>, data: &Bound<'_, PyAny>) -> WyrdPyResult<()> {
    if is_torch_tensor(py, data)? {
        return Ok(());
    }
    if data.is_instance_of::<PyDict>() || (data.hasattr("keys")? && data.hasattr("items")?) {
        return Ok(());
    }
    Err(
        crate::error::unknown_data_type("expected a torch.Tensor or mapping of tensor values")
            .into(),
    )
}

#[cfg(feature = "python")]
fn ensure_kind(
    py: Python<'_>,
    data: &Bound<'_, PyAny>,
    kind: DataSourceKind,
    expected: &str,
) -> WyrdPyResult<()> {
    if detect_data_source(py, data)? == kind {
        Ok(())
    } else {
        Err(crate::error::unknown_data_type(format!("expected {expected}")).into())
    }
}

/// Return true when a Python object is an instance of an optional framework class.
///
/// Missing framework modules are treated as a non-match so ordered detection
/// probes can run without requiring every optional dependency.
///
/// # Errors
/// Returns a Python-boundary error when an installed module fails to import for
/// reasons other than being absent, or when the class lookup/probe fails.
#[cfg(feature = "python")]
pub fn is_framework_class(
    py: Python<'_>,
    data: &Bound<'_, PyAny>,
    module_name: &str,
    class_name: &str,
) -> WyrdPyResult<bool> {
    let root = module_name.split('.').next().unwrap_or(module_name);
    let mut belongs_to_framework = false;
    for base in data.get_type().getattr("__mro__")?.try_iter()? {
        let module: String = base?.getattr("__module__")?.extract()?;
        if module == root
            || module
                .strip_prefix(root)
                .is_some_and(|tail| tail.starts_with('.'))
        {
            belongs_to_framework = true;
            break;
        }
    }
    if !belongs_to_framework {
        return Ok(false);
    }
    let module = match py.import(module_name) {
        Ok(module) => module,
        Err(error) if error.is_instance_of::<PyModuleNotFoundError>(py) => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let class = module.getattr(class_name)?;
    Ok(data.is_instance(&class)?)
}

#[cfg(feature = "python")]
fn is_pandas_dataframe(py: Python<'_>, data: &Bound<'_, PyAny>) -> WyrdPyResult<bool> {
    is_framework_class(py, data, "pandas", "DataFrame")
}

#[cfg(feature = "python")]
fn is_polars_dataframe(py: Python<'_>, data: &Bound<'_, PyAny>) -> WyrdPyResult<bool> {
    is_framework_class(py, data, "polars", "DataFrame")
}

#[cfg(feature = "python")]
fn is_pyarrow_table(py: Python<'_>, data: &Bound<'_, PyAny>) -> WyrdPyResult<bool> {
    is_framework_class(py, data, "pyarrow", "Table")
}

#[cfg(feature = "python")]
fn is_numpy_array(py: Python<'_>, data: &Bound<'_, PyAny>) -> WyrdPyResult<bool> {
    is_framework_class(py, data, "numpy", "ndarray")
}

#[cfg(feature = "python")]
fn is_torch_tensor(py: Python<'_>, data: &Bound<'_, PyAny>) -> WyrdPyResult<bool> {
    is_framework_class(py, data, "torch", "Tensor")
}

#[cfg(feature = "python")]
fn is_huggingface_dataset(py: Python<'_>, data: &Bound<'_, PyAny>) -> WyrdPyResult<bool> {
    is_framework_class(py, data, "datasets", "Dataset")
}

#[cfg(feature = "python")]
fn directory_contains_image_file(path: &Path) -> bool {
    walkdir::WalkDir::new(path)
        .max_depth(4)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
        .any(|entry| !entry.file_type().is_dir() && is_image_path(entry.path()))
}

#[cfg(feature = "python")]
fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "jpg" | "jpeg" | "png" | "gif" | "bmp" | "webp" | "tif" | "tiff"
            )
        })
}

fn path_has_extension(path: &Path, expected: &str) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case(expected))
}

fn path_stem_has_extension(path: &Path, expected: &str) -> bool {
    path.file_stem()
        .map(Path::new)
        .is_some_and(|stem| path_has_extension(stem, expected))
}

#[cfg(feature = "python")]
fn infer_pandas_schema(data: &Bound<'_, PyAny>) -> WyrdPyResult<DataSchema> {
    let dtypes = data
        .getattr("dtypes")
        .map_err(|_| crate::error::validation("PandasInterface data must be a pandas.DataFrame"))?;
    let items = dtypes.call_method0("items")?;
    schema_from_items(&items, "pandas")
}

#[cfg(feature = "python")]
fn infer_polars_schema(data: &Bound<'_, PyAny>) -> WyrdPyResult<DataSchema> {
    let items = data.getattr("schema")?.call_method0("items")?;
    schema_from_items(&items, "polars")
}

#[cfg(feature = "python")]
fn infer_arrow_schema(data: &Bound<'_, PyAny>) -> WyrdPyResult<DataSchema> {
    let schema = data.getattr("schema")?;
    infer_pyarrow_schema_object(&schema)
}

#[cfg(feature = "python")]
fn infer_parquet_path_schema(py: Python<'_>, data: &Bound<'_, PyAny>) -> WyrdPyResult<DataSchema> {
    let path = extract_pathbuf(data)?;
    let schema = py
        .import("pyarrow.parquet")?
        .call_method1("read_schema", (path.to_string_lossy().as_ref(),))?;
    infer_pyarrow_schema_object(&schema)
}

#[cfg(feature = "python")]
fn infer_pyarrow_schema_object(schema: &Bound<'_, PyAny>) -> WyrdPyResult<DataSchema> {
    let names = schema.getattr("names")?.extract::<Vec<String>>()?;
    let types = schema.getattr("types")?;
    let mut fields = Vec::new();
    for (name, dtype) in names.iter().zip(types.try_iter()?) {
        let dtype = dtype?.str()?.extract::<String>()?;
        fields.push(field_spec(
            name,
            normalize_dtype("pyarrow", &dtype)?,
            Vec::new(),
        )?);
    }
    Ok(DataSchema::new(fields))
}

#[cfg(feature = "python")]
fn infer_jsonl_schema(_py: Python<'_>, data: &Bound<'_, PyAny>) -> WyrdPyResult<DataSchema> {
    let sample = if is_path_like(data.py(), data)? {
        let path = extract_pathbuf(data)?;
        let first_line = read_first_jsonl_line(&path)?;
        if first_line.is_empty() {
            Value::Object(Map::default())
        } else {
            serde_json::from_str::<Value>(&first_line)?
        }
    } else {
        match pyobject_to_json(data)? {
            Value::Array(values) => values
                .into_iter()
                .next()
                .unwrap_or(Value::Object(Map::default())),
            value => value,
        }
    };

    let Value::Object(values) = sample else {
        return Ok(DataSchema::empty());
    };
    let mut fields = Vec::new();
    for (name, value) in values {
        fields.push(field_spec(&name, json_value_dtype(&value), Vec::new())?);
    }
    Ok(DataSchema::new(fields))
}

#[cfg(feature = "python")]
fn read_first_jsonl_line(path: &Path) -> WyrdPyResult<String> {
    use std::io::{BufRead, BufReader};
    // BLOCKING: synchronous filesystem I/O; do not call from an async executor
    // without tokio::task::spawn_blocking.
    let file = std::fs::File::open(path)?;
    let mut reader: Box<dyn BufRead> = match jsonl_compression_for_path(path) {
        Some("gzip") => Box::new(BufReader::new(flate2::read::GzDecoder::new(
            BufReader::new(file),
        ))),
        Some("zstd") => Box::new(BufReader::new(
            zstd::Decoder::new(file).map_err(|e| crate::error::io_error(&e))?,
        )),
        Some("none") | None => Box::new(BufReader::new(file)),
        Some(value) => {
            return Err(crate::error::invalid_interface_option(
                "compression",
                value,
                ["none", "gzip", "zstd"],
            )
            .into());
        }
    };
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| crate::error::io_error(&e))?;
        if n == 0 {
            return Ok(String::new());
        }
        if !line.trim().is_empty() {
            return Ok(line);
        }
    }
}

#[cfg(feature = "python")]
fn json_value_dtype(value: &Value) -> String {
    match value {
        Value::Bool(_) => "bool",
        Value::Number(number) if number.is_i64() || number.is_u64() => "int64",
        Value::Number(_) => "float64",
        Value::String(_) => "utf8",
        Value::Null => "null",
        Value::Array(_) | Value::Object(_) => "json",
    }
    .to_string()
}

#[cfg(feature = "python")]
fn infer_numpy_schema(data: &Bound<'_, PyAny>) -> WyrdPyResult<DataSchema> {
    let dtype = numpy_dtype_string(data)?;
    Ok(DataSchema::new(vec![field_spec(
        "value",
        normalize_dtype("numpy", &dtype)?,
        shape_dims(data)?,
    )?]))
}

#[cfg(feature = "python")]
fn infer_torch_schema(data: &Bound<'_, PyAny>) -> WyrdPyResult<DataSchema> {
    let dtype = data.getattr("dtype")?.str()?.extract::<String>()?;
    Ok(DataSchema::new(vec![field_spec(
        "value",
        normalize_dtype("torch", &dtype)?,
        shape_dims(data)?,
    )?]))
}

#[cfg(feature = "python")]
fn schema_from_items(items: &Bound<'_, PyAny>, source: &str) -> WyrdPyResult<DataSchema> {
    let mut fields = Vec::new();
    for item in items.try_iter()? {
        let item = item?;
        let tuple = item.cast::<PyTuple>()?;
        let name = tuple.get_item(0)?.str()?.extract::<String>()?;
        let dtype = tuple.get_item(1)?.str()?.extract::<String>()?;
        fields.push(field_spec(
            &name,
            normalize_dtype(source, &dtype)?,
            Vec::new(),
        )?);
    }
    Ok(DataSchema::new(fields))
}

#[cfg(feature = "python")]
fn shape_dims(data: &Bound<'_, PyAny>) -> WyrdPyResult<Vec<Dim>> {
    Ok(shape_values(data)?
        .into_iter()
        .map(Dim::Fixed)
        .collect::<Vec<Dim>>())
}

#[cfg(feature = "python")]
fn shape_values(data: &Bound<'_, PyAny>) -> WyrdPyResult<Vec<i64>> {
    let shape = data.getattr("shape")?;
    let mut values = Vec::new();
    for dim in shape.try_iter()? {
        values.push(dim?.extract::<i64>()?);
    }
    Ok(values)
}

#[cfg(feature = "python")]
fn numpy_dtype_string(data: &Bound<'_, PyAny>) -> WyrdPyResult<String> {
    let dtype = data.getattr("dtype")?;
    if let Ok(dtype_string) = dtype.extract::<String>() {
        return Ok(dtype_string);
    }
    let dtype_string = dtype.str()?.extract::<String>()?;
    if dtype_string.starts_with("datetime64[") {
        return Ok(dtype_string);
    }
    Ok(dtype
        .getattr("type")?
        .getattr("__name__")?
        .extract::<String>()?)
}

#[cfg(feature = "python")]
fn field_spec(name: &str, dtype: String, shape: Vec<Dim>) -> WyrdPyResult<FieldSpec> {
    let name = ColumnName::new(name).map_err(|source| {
        crate::error::validation_with_details(
            "DataCard schema column name is invalid",
            serde_json::json!({
                "column": name,
                "source": source.to_string(),
            }),
        )
    })?;
    Ok(FieldSpec {
        name,
        dtype,
        shape,
        nullable: false,
        extra: BTreeMap::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::{is_parquet_path, jsonl_compression_for_path};
    use std::path::Path;

    #[test]
    fn jsonl_compression_maps_locked_suffixes() {
        assert_eq!(
            jsonl_compression_for_path(Path::new("data.jsonl")),
            Some("none")
        );
        assert_eq!(
            jsonl_compression_for_path(Path::new("data.jsonl.gz")),
            Some("gzip")
        );
        assert_eq!(
            jsonl_compression_for_path(Path::new("data.jsonl.zst")),
            Some("zstd")
        );
        assert_eq!(jsonl_compression_for_path(Path::new("data.json")), None);
    }

    #[test]
    fn parquet_path_is_case_insensitive() {
        assert!(is_parquet_path(Path::new("data.PARQUET")));
        assert!(!is_parquet_path(Path::new("data.jsonl")));
    }
}
