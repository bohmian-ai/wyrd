//! `PyO3` boundary for Experiment tracking.
//!
//! Python values are converted into the typed `wyrd-spec` records here and
//! every recording, publication and read is delegated to
//! [`wyrd_client::experiments`]. The shared client owns validation, the
//! writer, delivery, hardware sampling and publication; this module only
//! projects them. Reads return native classes wrapping the shared client's
//! records. Matplotlib figures and table schemas are converted by the private
//! `wyrd.experiment._convert` helpers, framework tables leave as Arrow IPC
//! through the Data interface detection, and Card holders are declared through
//! `wyrd.cards.Cards`, before their bytes or exact references reach the
//! shared client.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use chrono::{DateTime, FixedOffset, Utc};
use pyo3::IntoPyObjectExt;
use pyo3::exceptions::{PyKeyboardInterrupt, PyTypeError};
use pyo3::prelude::*;
use pyo3::types::{
    PyBool, PyBytes, PyDateTime, PyDict, PyFloat, PyInt, PyList, PyMapping, PyModule, PyString,
    PyType,
};
use pyo3::{PyClass, PyClassInitializer};
use serde::Serialize;
use serde::de::DeserializeOwned;
use wyrd_cards::card_ref::CardRefPy;
use wyrd_client::WyrdClient;
use wyrd_client::experiments::{
    ArtifactSource, CardRole, DownloadOutcome, ExperimentSource, Experiments, HardwareLimitation,
    HardwareRecording, Metric, MetricHistoryQuery, MetricPoint, Page, Parameter, ParameterValue,
    Recording, ResumeRun, RunArtifact, RunArtifactsQuery, RunCardAssociation, RunId, RunQuery,
    RunRecord, RunStatus, RunSummary, RunTableOutput, StartRun, TableData,
};
use wyrd_interfaces::data::dtype::{DataSourceKind, detect_data_source, is_framework_class};
use wyrd_spec::envelope::CardKind;
use wyrd_spec::error::WyrdError;
use wyrd_spec::vala::api::PhysicalLayoutWire;
use wyrd_utils::py::{WyrdPyError, WyrdPyResult, json_to_pyobject, pyobject_to_json};

use crate::client::PyWyrdClient;

/// The refusal of a Python value that is not a valid recording input.
fn invalid(field: &str, reason: &str) -> WyrdError {
    WyrdError::experiment_invalid_input(field, reason)
}

/// The refusal of a call on a handle that has already ended its Run.
fn closed(run_id: &str) -> WyrdError {
    WyrdError::ExperimentRunClosed {
        message: "this handle has ended its Run and records nothing more".to_owned(),
        details: serde_json::json!({ "run_id": run_id }),
    }
}

/// `value` copied into a dict when it is a non-dict `Mapping`, such as a
/// read-only `MappingProxyType`, so the dict-only JSON conversion reads its
/// entries rather than its `str()`; any other value is returned unchanged.
///
/// # Errors
/// Returns the `PyErr` of a mapping whose items cannot be read.
fn plain<'py>(value: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    match value.cast::<PyMapping>() {
        Ok(mapping) if !value.is_instance_of::<PyDict>() => {
            let dict = PyDict::new(value.py());
            dict.update(mapping)?;
            Ok(dict.into_any())
        }
        _ => Ok(value.clone()),
    }
}

/// Decode a JSON-compatible Python value into the typed contract `T`.
///
/// # Errors
/// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` naming `field` when the
/// value is not JSON-compatible or does not match the contract.
fn decode<T: DeserializeOwned>(field: &str, value: &Bound<'_, PyAny>) -> WyrdPyResult<T> {
    let json = pyobject_to_json(&plain(value)?)
        .map_err(|_| invalid(field, "expected a JSON-compatible value"))?;
    serde_json::from_value(json).map_err(|error| invalid(field, &error.to_string()).into())
}

/// Decode a Python mapping into the typed contract `T`, reading its
/// top-level timezone-aware datetimes as RFC 3339 instants and its exact
/// `CardRef` values as references; `None` fields are omitted.
///
/// # Errors
/// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` naming `field` for a value
/// that is not a mapping, a naive datetime, a value that is not
/// JSON-compatible, or a mapping that does not match the contract.
fn decode_fields<T: DeserializeOwned>(field: &str, value: &Bound<'_, PyAny>) -> WyrdPyResult<T> {
    let fields = plain(value)?;
    let fields = fields
        .cast::<PyDict>()
        .map_err(|_| invalid(field, "expected a mapping"))?;
    let mut wire = serde_json::Map::new();
    for (key, value) in fields.iter() {
        let key = text(field, &key)?;
        let value = if value.is_none() {
            continue;
        } else if value.is_instance_of::<PyDateTime>() {
            serde_json::Value::from(instant(&key, &value)?.to_rfc3339())
        } else if let Ok(card) = value.cast::<CardRefPy>() {
            serde_json::to_value(&card.get().0)?
        } else {
            pyobject_to_json(&plain(&value)?)
                .map_err(|_| invalid(&key, "expected a JSON-compatible value"))?
        };
        wire.insert(key, value);
    }
    serde_json::from_value(serde_json::Value::Object(wire))
        .map_err(|error| invalid(field, &error.to_string()).into())
}

/// Raise a shared-client failure as its catalog exception, for methods that
/// also let a Python helper's own exception, such as `TypeError`, propagate
/// unchanged.
///
/// # Errors
/// Returns the catalog `PyErr` of `result`'s error.
fn edge<T>(result: Result<T, WyrdError>) -> PyResult<T> {
    result.map_err(|error| WyrdPyError::from(error).into())
}

/// The wire spelling of a unit enum such as a recording state.
fn spelling<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// A Python `int`, `float`, `str`, `bool` or JSON value for a typed
/// parameter value.
///
/// # Errors
/// Returns the `PyErr` of a failed conversion.
fn parameter_object(py: Python<'_>, value: &ParameterValue) -> WyrdPyResult<Py<PyAny>> {
    Ok(match value {
        ParameterValue::Int(value) => value.into_py_any(py)?,
        ParameterValue::Float(value) => value.into_py_any(py)?,
        ParameterValue::Str(value) => value.into_py_any(py)?,
        ParameterValue::Bool(value) => value.into_py_any(py)?,
        ParameterValue::Json(value) => json_to_pyobject(py, value)?,
    })
}

/// Parse a wire-spelled enum value such as a Run status or Card role.
///
/// # Errors
/// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` naming `field` for any
/// other spelling.
fn spelled<T: DeserializeOwned>(field: &str, value: &str) -> WyrdPyResult<T> {
    serde_json::from_value(serde_json::Value::from(value))
        .map_err(|_| invalid(field, "not a recognized value").into())
}

/// Read a timezone-aware Python `datetime` as a UTC instant.
///
/// # Errors
/// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` naming `field` for a naive
/// datetime or any other value.
fn instant(field: &str, value: &Bound<'_, PyAny>) -> WyrdPyResult<DateTime<Utc>> {
    let aware: DateTime<FixedOffset> = value
        .extract()
        .map_err(|_| invalid(field, "expected a timezone-aware datetime"))?;
    Ok(aware.with_timezone(&Utc))
}

/// Connect the tracking handle as `client`'s principal, or through the
/// ambient chain when none is given.
///
/// # Errors
/// Returns the configuration, credential or refused-exchange error of the
/// shared connect.
async fn connect(client: Option<WyrdClient>) -> Result<Experiments, WyrdError> {
    match client {
        Some(client) => Experiments::connect_with(&client).await,
        None => Experiments::connect().await,
    }
}

/// The native client a Python `client` argument names, if any.
fn native(client: Option<PyRef<'_, PyWyrdClient>>) -> WyrdPyResult<Option<WyrdClient>> {
    Ok(client
        .map(|client| PyWyrdClient::resolve(Some(&client)))
        .transpose()?)
}

/// What one Artifact download wrote.
#[pyclass(
    module = "wyrd._wyrd.experiment",
    name = "DownloadOutcome",
    frozen,
    eq,
    skip_from_py_object
)]
#[derive(Clone, PartialEq)]
pub struct PyDownloadOutcome(DownloadOutcome);

#[pymethods]
impl PyDownloadOutcome {
    /// Total bytes written to the destination.
    #[getter]
    fn bytes_written(&self) -> u64 {
        self.0.bytes_written
    }

    /// Readable form naming every field.
    fn __repr__(&self) -> String {
        format!("DownloadOutcome(bytes_written={})", self.0.bytes_written)
    }
}

/// Portable table rows: ordered, unique column names and equal-width rows
/// of `str`, `int`, finite `float`, `bool` or `None` cells.
#[pyclass(module = "wyrd._wyrd.experiment", name = "TableData", frozen)]
pub struct PyTableData(TableData);

#[pymethods]
impl PyTableData {
    /// Validate `rows` under `columns`.
    ///
    /// # Errors
    /// Raises `WYRD_EXPERIMENT_422_INVALID_INPUT` for no, empty or repeated
    /// column names, a row of another width, or a cell that is not a string,
    /// a signed 64-bit integer, a finite float, a boolean or `None`.
    #[new]
    #[pyo3(signature = (columns, rows))]
    fn __new__(columns: Vec<String>, rows: Vec<Vec<Bound<'_, PyAny>>>) -> WyrdPyResult<Self> {
        let rows = rows
            .iter()
            .map(|row| row.iter().map(Self::cell).collect::<Result<Vec<_>, _>>())
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self(TableData::new(columns, rows)?))
    }
}

impl PyTableData {
    /// One cell as its JSON scalar; a non-finite float is refused here
    /// because JSON has no spelling for it.
    ///
    /// # Errors
    /// As `__new__`, for the cell.
    fn cell(cell: &Bound<'_, PyAny>) -> WyrdPyResult<serde_json::Value> {
        let refused = |reason: &str| WyrdPyError::from(invalid("data", reason));
        if cell.is_none() {
            Ok(serde_json::Value::Null)
        } else if let Ok(flag) = cell.cast::<PyBool>() {
            Ok(flag.is_true().into())
        } else if cell.is_instance_of::<PyInt>() {
            let value: i64 = cell
                .extract()
                .map_err(|_| refused("an integer cell is beyond signed 64 bits"))?;
            Ok(value.into())
        } else if let Ok(float) = cell.cast::<PyFloat>() {
            serde_json::Number::from_f64(float.value())
                .map(serde_json::Value::Number)
                .ok_or_else(|| refused("a float cell is not finite"))
        } else if let Ok(text) = cell.cast::<PyString>() {
            Ok(text.to_str()?.into())
        } else {
            Err(refused("a cell is not a str, int, float, bool or None"))
        }
    }
}

/// One immutable, validated metric sample.
#[pyclass(
    module = "wyrd._wyrd.experiment",
    name = "Metric",
    frozen,
    eq,
    skip_from_py_object
)]
#[derive(Clone, PartialEq)]
pub struct PyMetric(Metric);

#[pymethods]
impl PyMetric {
    /// Build a sample of `value` at `step`, observed at `timestamp` or,
    /// when omitted, when it is logged.
    ///
    /// # Errors
    /// Raises `WYRD_EXPERIMENT_422_INVALID_INPUT` for an empty or long
    /// name, a non-finite value, a negative step or a naive timestamp.
    #[new]
    #[pyo3(signature = (name, value, *, step = 0, timestamp = None))]
    fn __new__(
        name: String,
        value: f64,
        step: i64,
        timestamp: Option<&Bound<'_, PyAny>>,
    ) -> WyrdPyResult<Self> {
        let metric = Metric::new(name, value)?.with_step(step)?;
        Ok(Self(match timestamp {
            Some(timestamp) => metric.with_timestamp(instant("metric.timestamp", timestamp)?),
            None => metric,
        }))
    }

    /// Metric name.
    #[getter]
    fn name(&self) -> &str {
        self.0.name()
    }

    /// Observed value.
    #[getter]
    fn value(&self) -> f64 {
        self.0.value()
    }

    /// Training or evaluation step.
    #[getter]
    fn step(&self) -> i64 {
        self.0.step()
    }

    /// Observation instant, `None` until the sample is logged.
    #[getter]
    fn timestamp(&self) -> Option<DateTime<Utc>> {
        self.0.timestamp()
    }

    /// Readable form naming every field.
    fn __repr__(&self) -> String {
        format!(
            "Metric(name={:?}, value={}, step={}, timestamp={:?})",
            self.0.name(),
            self.0.value(),
            self.0.step(),
            self.0.timestamp().map(|at| at.to_rfc3339()),
        )
    }
}

impl PyMetric {
    /// Read a `Metric` or a `name`/`value`/`step`/`timestamp` field
    /// mapping, such as a dict or a read-only `MappingProxyType`.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for another value, an
    /// unknown or missing field, or an invalid sample.
    fn input(value: &Bound<'_, PyAny>) -> WyrdPyResult<Metric> {
        if let Ok(metric) = value.cast::<Self>() {
            return Ok(metric.get().0.clone());
        }
        let value = plain(value)?;
        let fields = value
            .cast::<PyDict>()
            .map_err(|_| invalid("metric", "expected a Metric or a field dictionary"))?;
        let (mut name, mut sample, mut step, mut timestamp) = (None, None, 0, None);
        for (key, field) in fields.iter() {
            match key.extract::<String>().unwrap_or_default().as_str() {
                "name" => name = Some(text("metric.name", &field)?),
                "value" => {
                    sample = Some(
                        field
                            .extract::<f64>()
                            .map_err(|_| invalid("metric.value", "expected a number"))?,
                    );
                }
                "step" => {
                    step = field
                        .extract::<i64>()
                        .map_err(|_| invalid("metric.step", "expected an integer"))?;
                }
                "timestamp" => timestamp = Some(instant("metric.timestamp", &field)?),
                _ => {
                    return Err(invalid(
                        "metric",
                        "unknown field; expected name, value, step or timestamp",
                    )
                    .into());
                }
            }
        }
        let name = name.ok_or_else(|| invalid("metric.name", "required"))?;
        let sample = sample.ok_or_else(|| invalid("metric.value", "required"))?;
        let metric = Metric::new(name, sample)?.with_step(step)?;
        Ok(match timestamp {
            Some(timestamp) => metric.with_timestamp(timestamp),
            None => metric,
        })
    }

    /// Read a sequence of metric inputs, or a name-to-value mapping whose
    /// samples share `step` and `timestamp`.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for any invalid input,
    /// and when `step` or `timestamp` is given for a sequence, whose
    /// records carry their own.
    fn inputs(
        metrics: &Bound<'_, PyAny>,
        step: Option<i64>,
        timestamp: Option<&Bound<'_, PyAny>>,
    ) -> WyrdPyResult<Vec<Metric>> {
        let metrics = plain(metrics)?;
        if let Ok(mapping) = metrics.cast::<PyDict>() {
            let timestamp = timestamp
                .map(|timestamp| instant("metrics.timestamp", timestamp))
                .transpose()?;
            return mapping
                .iter()
                .map(|(name, value)| {
                    let value = value
                        .extract::<f64>()
                        .map_err(|_| invalid("metric.value", "expected a number"))?;
                    let metric = Metric::new(text("metric.name", &name)?, value)?
                        .with_step(step.unwrap_or(0))?;
                    Ok(match timestamp {
                        Some(timestamp) => metric.with_timestamp(timestamp),
                        None => metric,
                    })
                })
                .collect();
        }
        if step.is_some() || timestamp.is_some() {
            return Err(invalid(
                "metrics",
                "step and timestamp apply only to a name-to-value mapping; records carry their own",
            )
            .into());
        }
        metrics
            .try_iter()?
            .map(|item| Self::input(&item?))
            .collect()
    }
}

/// One immutable, validated Run parameter.
#[pyclass(
    module = "wyrd._wyrd.experiment",
    name = "Parameter",
    frozen,
    eq,
    skip_from_py_object
)]
#[derive(Clone, PartialEq)]
pub struct PyParameter(Parameter);

#[pymethods]
impl PyParameter {
    /// Build a parameter from a signed 64-bit integer, finite float, string,
    /// boolean, or JSON-compatible list or dictionary.
    ///
    /// # Errors
    /// Raises `WYRD_EXPERIMENT_422_INVALID_INPUT` for an empty or long
    /// name, an integer outside the signed 64-bit range, a non-finite float
    /// or a value that is not JSON-compatible.
    #[new]
    #[pyo3(signature = (name, value))]
    fn __new__(name: String, value: &Bound<'_, PyAny>) -> WyrdPyResult<Self> {
        Ok(Self(Parameter::new(name, parameter_value(value)?)?))
    }

    /// Parameter name.
    #[getter]
    fn name(&self) -> &str {
        self.0.name()
    }

    /// Parameter value as the Python value it was built from.
    #[getter]
    fn value(&self, py: Python<'_>) -> WyrdPyResult<Py<PyAny>> {
        parameter_object(py, self.0.value())
    }

    /// Readable form naming every field.
    fn __repr__(&self) -> String {
        format!(
            "Parameter(name={:?}, value={:?})",
            self.0.name(),
            self.0.value()
        )
    }
}

impl PyParameter {
    /// Read a `Parameter` or a `name`/`value` field mapping.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for another value, an
    /// unknown or missing field, or an invalid parameter.
    fn input(value: &Bound<'_, PyAny>) -> WyrdPyResult<Parameter> {
        if let Ok(parameter) = value.cast::<Self>() {
            return Ok(parameter.get().0.clone());
        }
        let value = plain(value)?;
        let fields = value
            .cast::<PyDict>()
            .map_err(|_| invalid("parameter", "expected a Parameter or a field dictionary"))?;
        let (mut name, mut setting) = (None, None);
        for (key, field) in fields.iter() {
            match key.extract::<String>().unwrap_or_default().as_str() {
                "name" => name = Some(text("parameter.name", &field)?),
                "value" => setting = Some(parameter_value(&field)?),
                _ => {
                    return Err(
                        invalid("parameter", "unknown field; expected name or value").into(),
                    );
                }
            }
        }
        let name = name.ok_or_else(|| invalid("parameter.name", "required"))?;
        let setting = setting.ok_or_else(|| invalid("parameter.value", "required"))?;
        Ok(Parameter::new(name, setting)?)
    }

    /// Read a sequence of parameter inputs or a name-to-value mapping.
    ///
    /// # Errors
    /// As [`Self::input`].
    fn inputs(parameters: &Bound<'_, PyAny>) -> WyrdPyResult<Vec<Parameter>> {
        let parameters = plain(parameters)?;
        if let Ok(mapping) = parameters.cast::<PyDict>() {
            return mapping
                .iter()
                .map(|(name, value)| {
                    Ok(Parameter::new(
                        text("parameter.name", &name)?,
                        parameter_value(&value)?,
                    )?)
                })
                .collect();
        }
        parameters
            .try_iter()?
            .map(|item| Self::input(&item?))
            .collect()
    }
}

/// Read a string field.
fn text(field: &str, value: &Bound<'_, PyAny>) -> WyrdPyResult<String> {
    value
        .cast::<PyString>()
        .map_err(|_| invalid(field, "expected a string"))?
        .extract()
        .map_err(Into::into)
}

/// Convert a Python value into its typed parameter value.
///
/// # Errors
/// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an integer outside the
/// signed 64-bit range or a value that is not JSON-compatible.
fn parameter_value(value: &Bound<'_, PyAny>) -> WyrdPyResult<ParameterValue> {
    if let Ok(flag) = value.cast::<PyBool>() {
        return Ok(ParameterValue::Bool(flag.is_true()));
    }
    if value.is_instance_of::<PyInt>() {
        return value
            .extract::<i64>()
            .map(ParameterValue::Int)
            .map_err(|_| {
                invalid(
                    "parameter.value",
                    "an integer parameter fits a signed 64-bit integer",
                )
                .into()
            });
    }
    if let Ok(float) = value.cast::<PyFloat>() {
        return Ok(ParameterValue::Float(float.value()));
    }
    if let Ok(string) = value.cast::<PyString>() {
        return Ok(ParameterValue::Str(string.extract()?));
    }
    pyobject_to_json(value)
        .map(ParameterValue::Json)
        .map_err(|_| invalid("parameter.value", "expected a JSON-compatible value").into())
}

/// One recorded parameter value with its canonical type tag.
#[pyclass(
    module = "wyrd._wyrd.experiment",
    name = "ParameterValue",
    frozen,
    eq,
    skip_from_py_object
)]
#[derive(Clone, PartialEq)]
pub struct PyParameterValue(ParameterValue);

#[pymethods]
impl PyParameterValue {
    /// Canonical tag: `int`, `float`, `str`, `bool` or `json`.
    #[getter]
    fn r#type(&self) -> &'static str {
        self.0.type_name()
    }

    /// The value as the Python value its tag names.
    #[getter]
    fn value(&self, py: Python<'_>) -> WyrdPyResult<Py<PyAny>> {
        parameter_object(py, &self.0)
    }

    /// Readable form naming the tag and value.
    fn __repr__(&self) -> String {
        format!("ParameterValue({:?})", self.0)
    }
}

/// One recorded metric sample, as reads return it.
#[pyclass(
    module = "wyrd._wyrd.experiment",
    name = "MetricPoint",
    frozen,
    eq,
    skip_from_py_object
)]
#[derive(Clone, PartialEq)]
pub struct PyMetricPoint(MetricPoint);

#[pymethods]
impl PyMetricPoint {
    /// Metric name.
    #[getter]
    fn name(&self) -> &str {
        &self.0.name
    }

    /// Observed value.
    #[getter]
    fn value(&self) -> f64 {
        self.0.value
    }

    /// Training or evaluation step.
    #[getter]
    fn step(&self) -> i64 {
        self.0.step
    }

    /// When the producer observed the sample.
    #[getter]
    fn timestamp(&self) -> DateTime<Utc> {
        self.0.timestamp
    }

    /// When the server recorded the sample.
    #[getter]
    fn recorded_at(&self) -> DateTime<Utc> {
        self.0.recorded_at
    }

    /// Readable form naming the series, step and value.
    fn __repr__(&self) -> String {
        format!(
            "MetricPoint(name={:?}, value={}, step={})",
            self.0.name, self.0.value, self.0.step
        )
    }
}

/// Where the code that produced a Run came from.
#[pyclass(
    module = "wyrd._wyrd.experiment",
    name = "ExperimentSource",
    frozen,
    eq,
    skip_from_py_object
)]
#[derive(Clone, PartialEq)]
pub struct PyExperimentSource(ExperimentSource);

#[pymethods]
impl PyExperimentSource {
    /// Build a source from its optional fields.
    ///
    /// # Errors
    /// Raises `WYRD_EXPERIMENT_422_INVALID_INPUT` when `repository` is not
    /// a Repository reference, a commit is given without a repository, or a
    /// commit or URI is empty or too long.
    #[new]
    #[pyo3(signature = (*, repository = None, commit = None, uri = None, dirty = None))]
    fn __new__(
        repository: Option<CardRefPy>,
        commit: Option<String>,
        uri: Option<String>,
        dirty: Option<bool>,
    ) -> WyrdPyResult<Self> {
        let source = ExperimentSource {
            repository: repository.map(|card| card.0),
            commit,
            uri,
            dirty,
        };
        source.validate()?;
        Ok(Self(source))
    }

    /// Exact producing Repository Card, if recorded.
    #[getter]
    fn repository(&self) -> Option<CardRefPy> {
        self.0.repository.clone().map(CardRefPy)
    }

    /// Producing commit, if recorded.
    #[getter]
    fn commit(&self) -> Option<&str> {
        self.0.commit.as_deref()
    }

    /// Notebook, job or source location, if recorded.
    #[getter]
    fn uri(&self) -> Option<&str> {
        self.0.uri.as_deref()
    }

    /// Whether the producing checkout had uncommitted changes, if recorded.
    #[getter]
    fn dirty(&self) -> Option<bool> {
        self.0.dirty
    }
}

impl PyExperimentSource {
    /// Read an `ExperimentSource` or its field mapping.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for another value or a
    /// mapping that does not match the contract.
    fn input(value: &Bound<'_, PyAny>) -> WyrdPyResult<ExperimentSource> {
        if let Ok(source) = value.cast::<Self>() {
            return Ok(source.get().0.clone());
        }
        decode_fields("source", value)
    }
}

/// A hardware measurement a producer could not observe, and why.
#[pyclass(
    module = "wyrd._wyrd.experiment",
    name = "HardwareLimitation",
    frozen,
    eq,
    skip_from_py_object
)]
#[derive(Clone, PartialEq)]
pub struct PyHardwareLimitation(HardwareLimitation);

#[pymethods]
impl PyHardwareLimitation {
    /// Producer that could not measure, when known.
    #[getter]
    fn producer_id(&self) -> Option<&str> {
        self.0.producer_id.as_deref()
    }

    /// The unavailable measurement.
    #[getter]
    fn measurement(&self) -> &str {
        &self.0.measurement
    }

    /// Why it is unavailable.
    #[getter]
    fn reason(&self) -> &str {
        &self.0.reason
    }

    /// When the producer observed the limitation.
    #[getter]
    fn observed_at(&self) -> DateTime<Utc> {
        self.0.observed_at
    }
}

/// Whether a Run recorded hardware, what it measured and what it could not.
#[pyclass(
    module = "wyrd._wyrd.experiment",
    name = "HardwareRecording",
    frozen,
    eq,
    skip_from_py_object
)]
#[derive(Clone, PartialEq)]
pub struct PyHardwareRecording(HardwareRecording);

#[pymethods]
impl PyHardwareRecording {
    /// Whether hardware recording was enabled for the Run.
    #[getter]
    fn enabled(&self) -> bool {
        self.0.enabled
    }

    /// Names of the hardware measurements recorded so far.
    #[getter]
    fn measurements(&self) -> Vec<String> {
        self.0.measurements.clone()
    }

    /// Measurements the producer reported unavailable.
    #[getter]
    fn limitations(&self) -> Vec<PyHardwareLimitation> {
        self.0
            .limitations
            .iter()
            .cloned()
            .map(PyHardwareLimitation)
            .collect()
    }
}

/// One exact Card a Run consumed or produced.
#[pyclass(
    module = "wyrd._wyrd.experiment",
    name = "RunCardAssociation",
    frozen,
    eq,
    skip_from_py_object
)]
#[derive(Clone, PartialEq)]
pub struct PyRunCardAssociation(RunCardAssociation);

#[pymethods]
impl PyRunCardAssociation {
    /// Exact associated Card.
    #[getter]
    fn card(&self) -> CardRefPy {
        CardRefPy(self.0.card.clone())
    }

    /// `input` or `output`.
    #[getter]
    fn role(&self) -> &'static str {
        self.0.role.as_str()
    }

    /// User-chosen purpose, if any.
    #[getter]
    fn context(&self) -> Option<&str> {
        self.0.context.as_deref()
    }
}

/// A Run's native table output and the Bifrost table its rows land in.
#[pyclass(
    module = "wyrd._wyrd.experiment",
    name = "RunTableOutput",
    frozen,
    eq,
    skip_from_py_object
)]
#[derive(Clone, PartialEq)]
pub struct PyRunTableOutput(RunTableOutput);

#[pymethods]
impl PyRunTableOutput {
    /// Logical output name.
    #[getter]
    fn name(&self) -> &str {
        &self.0.name
    }

    /// Resolved Bifrost table identity.
    #[getter]
    fn table_uid(&self) -> &str {
        &self.0.table_uid
    }

    /// Resolved Bifrost table name.
    #[getter]
    fn table_name(&self) -> &str {
        &self.0.table_name
    }

    /// Rows the Run's accepted writes appended, known once the Run ended.
    #[getter]
    fn expected_rows(&self) -> Option<i64> {
        self.0.expected_rows
    }
}

/// One named Artifact output of a Run.
#[pyclass(
    module = "wyrd._wyrd.experiment",
    name = "RunArtifact",
    frozen,
    eq,
    skip_from_py_object
)]
#[derive(Clone, PartialEq)]
pub struct PyRunArtifact(RunArtifact);

#[pymethods]
impl PyRunArtifact {
    /// Run-relative logical path.
    #[getter]
    fn path(&self) -> &str {
        &self.0.path
    }

    /// Exact Artifact Card holding the output.
    #[getter]
    fn card(&self) -> CardRefPy {
        CardRefPy(self.0.card.clone())
    }

    /// When the server recorded the association.
    #[getter]
    fn recorded_at(&self) -> DateTime<Utc> {
        self.0.recorded_at
    }

    /// Whether this is the path's current selection.
    #[getter]
    fn current(&self) -> bool {
        self.0.current
    }
}

/// One Run's identity, status, metadata, parameters and latest metrics.
///
/// `RunRecord` extends it, so a full read carries these fields directly.
#[pyclass(
    module = "wyrd._wyrd.experiment",
    name = "RunSummary",
    frozen,
    subclass,
    skip_from_py_object
)]
pub struct PyRunSummary(RunSummary);

#[pymethods]
impl PyRunSummary {
    /// Run identity.
    #[getter]
    fn run_id(&self) -> &str {
        self.0.run_id.as_str()
    }

    /// Exact Experiment the Run belongs to.
    #[getter]
    fn experiment_ref(&self) -> CardRefPy {
        CardRefPy(self.0.experiment_ref.clone())
    }

    /// Display and search name, if any.
    #[getter]
    fn run_name(&self) -> Option<&str> {
        self.0.run_name.as_deref()
    }

    /// Parent Run, for a child trial.
    #[getter]
    fn parent_run_id(&self) -> Option<&str> {
        self.0.parent_run_id.as_ref().map(RunId::as_str)
    }

    /// `running`, `finished`, `failed` or `killed`.
    #[getter]
    fn status(&self) -> &'static str {
        self.0.status.as_str()
    }

    /// When the server started the Run.
    #[getter]
    fn started_at(&self) -> DateTime<Utc> {
        self.0.started_at
    }

    /// When the server ended the Run, `None` while it runs.
    #[getter]
    fn ended_at(&self) -> Option<DateTime<Utc>> {
        self.0.ended_at
    }

    /// Current description, if any.
    #[getter]
    fn description(&self) -> Option<&str> {
        self.0.description.as_deref()
    }

    /// Current labels.
    #[getter]
    fn labels(&self) -> BTreeMap<&str, &str> {
        self.0
            .labels
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect()
    }

    /// Recorded parameters by name.
    #[getter]
    fn parameters(&self) -> BTreeMap<&str, PyParameterValue> {
        self.0
            .parameters
            .iter()
            .map(|(name, value)| (name.as_str(), PyParameterValue(value.clone())))
            .collect()
    }

    /// Latest point of each metric series.
    #[getter]
    fn metrics(&self) -> Vec<PyMetricPoint> {
        self.0.metrics.iter().cloned().map(PyMetricPoint).collect()
    }

    /// Producing source provenance, `None` when none was recorded.
    #[getter]
    fn source(&self) -> Option<PyExperimentSource> {
        self.0.source.clone().map(PyExperimentSource)
    }

    /// `pending` until every accepted record is visible, then `complete`.
    #[getter]
    fn recording(&self) -> String {
        spelling(&self.0.recording)
    }

    /// Readable form naming the Run and its status.
    fn __repr__(slf: &Bound<'_, Self>) -> PyResult<String> {
        let summary = &slf.get().0;
        Ok(format!(
            "{}(run_id={:?}, status={:?})",
            slf.get_type().name()?,
            summary.run_id.as_str(),
            summary.status.as_str(),
        ))
    }
}

/// One Run in full: its summary fields plus linked Cards, hardware state
/// and table outputs.
#[pyclass(
    module = "wyrd._wyrd.experiment",
    name = "RunRecord",
    frozen,
    extends = PyRunSummary,
    skip_from_py_object
)]
pub struct PyRunRecord {
    /// Exact Cards associated with the Run.
    cards: Vec<RunCardAssociation>,
    /// Recorded hardware state.
    hardware: HardwareRecording,
    /// Native table outputs the Run bound.
    table_outputs: Vec<RunTableOutput>,
}

impl PyRunRecord {
    /// Project a full read as a `RunRecord` whose base holds its summary.
    ///
    /// # Errors
    /// Returns the `PyErr` of a failed allocation.
    fn project(py: Python<'_>, record: RunRecord) -> PyResult<Py<Self>> {
        let fields = Self {
            cards: record.cards,
            hardware: record.hardware,
            table_outputs: record.table_outputs,
        };
        Py::new(
            py,
            PyClassInitializer::from(PyRunSummary(record.summary)).add_subclass(fields),
        )
    }
}

#[pymethods]
impl PyRunRecord {
    /// Exact Cards associated with the Run.
    #[getter]
    fn cards(&self) -> Vec<PyRunCardAssociation> {
        self.cards
            .iter()
            .cloned()
            .map(PyRunCardAssociation)
            .collect()
    }

    /// Recorded hardware state.
    #[getter]
    fn hardware(&self) -> PyHardwareRecording {
        PyHardwareRecording(self.hardware.clone())
    }

    /// Native table outputs the Run bound.
    #[getter]
    fn table_outputs(&self) -> Vec<PyRunTableOutput> {
        self.table_outputs
            .iter()
            .cloned()
            .map(PyRunTableOutput)
            .collect()
    }
}

/// One bounded page of a tracking read; generic over its native item class.
#[pyclass(
    module = "wyrd._wyrd.experiment",
    name = "Page",
    frozen,
    skip_from_py_object
)]
pub struct PyPage {
    /// The page's items, already projected as native records.
    items: Vec<Py<PyAny>>,
    /// Continuation of the same read; `None` on the last page.
    next_cursor: Option<String>,
    /// Whether the selected history is complete.
    recording: Recording,
}

impl PyPage {
    /// Project a shared-client page, wrapping each item as `P`.
    ///
    /// # Errors
    /// Returns the `PyErr` of a failed allocation.
    fn project<T, P: PyClass + Into<PyClassInitializer<P>>>(
        py: Python<'_>,
        page: Page<T>,
        wrap: fn(T) -> P,
    ) -> PyResult<Self> {
        Ok(Self {
            items: page
                .items
                .into_iter()
                .map(|item| Ok(Py::new(py, wrap(item))?.into_any()))
                .collect::<PyResult<_>>()?,
            next_cursor: page.next_cursor,
            recording: page.recording,
        })
    }
}

#[pymethods]
impl PyPage {
    /// The page's items, in the read's order.
    #[getter]
    fn items<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        PyList::new(py, self.items.iter().map(|item| item.bind(py)))
    }

    /// Continuation of the same read; `None` on the last page.
    #[getter]
    fn next_cursor(&self) -> Option<&str> {
        self.next_cursor.as_deref()
    }

    /// `pending` while the selected history may grow, then `complete`;
    /// independent of whether another page exists.
    #[getter]
    fn recording(&self) -> String {
        spelling(&self.recording)
    }

    /// Subscript the class for annotations such as `Page[RunSummary]`.
    ///
    /// # Errors
    /// Returns the `PyErr` of building the generic alias.
    #[classmethod]
    fn __class_getitem__<'py>(
        cls: &Bound<'py, PyType>,
        item: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        cls.py()
            .import("types")?
            .getattr("GenericAlias")?
            .call1((cls, item))
    }

    /// Readable form naming the item count and continuation.
    fn __repr__(&self) -> String {
        format!(
            "Page(items={}, next_cursor={:?}, recording={:?})",
            self.items.len(),
            self.next_cursor,
            spelling(&self.recording),
        )
    }
}

/// The recording handle of one Run.
///
/// Recording methods validate and queue synchronously; publication, link and
/// `end` await IO with the GIL released. `end` consumes the shared
/// client's handle, after which every recording call raises
/// `WYRD_EXPERIMENT_409_RUN_CLOSED`; a repeated end after a successful one
/// is the server's same-status replay. As a context manager, entering
/// returns this handle and leaving ends the Run unless it already ended:
/// `finished` when the block returned, `killed` on `KeyboardInterrupt` or
/// cancellation, otherwise `failed`, keeping the block's own exception and
/// noting any cleanup failure on it. Dropping the handle without ending
/// stops its delivery and sampler.
#[pyclass(module = "wyrd._wyrd.experiment", name = "ExperimentRun", frozen)]
pub struct PyExperimentRun {
    /// The client the handle connected as, reused to declare Card holders.
    client: Option<Py<PyWyrdClient>>,
    /// Identity of the Run.
    run_id: String,
    /// Exact Experiment the Run belongs to.
    experiment_ref: wyrd_spec::reference::CardRef,
    /// Name the Run was started with.
    run_name: Option<String>,
    /// The Run's status as this handle last knew it.
    status: Mutex<RunStatus>,
    /// The shared client's handle; a read lock records or publishes, and
    /// `end` takes it.
    run: tokio::sync::RwLock<Option<wyrd_client::experiments::ExperimentRun>>,
    /// Set once `end` succeeded: a repeated end is sent to the server, which
    /// replays the same status and refuses another, while a handle whose end
    /// failed stays closed.
    ended: std::sync::OnceLock<wyrd_client::experiments::Experiments>,
}

impl PyExperimentRun {
    /// Wrap an opened shared-client handle connected as `client`.
    fn new(run: wyrd_client::experiments::ExperimentRun, client: Option<Py<PyWyrdClient>>) -> Self {
        Self {
            client,
            run_id: run.run_id().as_str().to_owned(),
            experiment_ref: run.experiment_ref().clone(),
            run_name: run.run_name().map(str::to_owned),
            status: Mutex::new(run.status()),
            run: tokio::sync::RwLock::new(Some(run)),
            ended: std::sync::OnceLock::new(),
        }
    }

    /// Run one queueing call on the open handle, with the GIL released.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_409_RUN_CLOSED` once the handle has ended,
    /// otherwise the error of `call`.
    fn queue(
        &self,
        py: Python<'_>,
        call: impl FnOnce(&wyrd_client::experiments::ExperimentRun) -> Result<(), WyrdError> + Send,
    ) -> WyrdPyResult<()> {
        py.detach(|| {
            let run = self.run.blocking_read();
            call(run.as_ref().ok_or_else(|| closed(&self.run_id))?)
        })?;
        Ok(())
    }

    /// Drain and end the Run with a terminal `status`, closing the handle
    /// whether or not the end succeeds. After a successful end, the same
    /// request is repeated to the server without draining.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_409_RUN_CLOSED` once an end of this handle
    /// failed, `WYRD_EXPERIMENT_409_STATUS_CONFLICT` when repeating an end
    /// with another status, otherwise the shared client's delivery and end
    /// errors.
    fn finish(&self, py: Python<'_>, status: RunStatus) -> Result<RunSummary, WyrdError> {
        let summary = crate::trace::block_on(py, async {
            let Some(run) = self.run.write().await.take() else {
                let experiments = self.ended.get().ok_or_else(|| closed(&self.run_id))?;
                return experiments
                    .end_run(&RunId::from_string(self.run_id.clone()), status)
                    .await;
            };
            let experiments = run.experiments();
            let summary = run.end(status).await?;
            self.ended.get_or_init(|| experiments);
            Ok(summary)
        })?;
        *self
            .status
            .lock()
            .map_err(|_| WyrdError::internal("the Run status lock was poisoned"))? = summary.status;
        Ok(summary)
    }

    /// Declare a Card holder through `registry` of `wyrd.cards.Cards` (the
    /// client itself when `None`), as this handle's principal, and return
    /// its exact reference; an exact reference passes through.
    ///
    /// # Errors
    /// Returns the declaration's `PyErr`.
    fn declared(
        &self,
        card: &Bound<'_, PyAny>,
        registry: Option<&str>,
        version_bump: Option<&Bound<'_, PyAny>>,
        save_args: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<CardRefPy> {
        if let Ok(card) = card.extract::<CardRefPy>() {
            return Ok(card);
        }
        let py = card.py();
        let mut cards = py
            .import("wyrd.cards")?
            .getattr("Cards")?
            .call1((self.client.as_ref().map(|client| client.bind(py)),))?;
        if let Some(registry) = registry {
            cards = cards.getattr(registry)?;
        }
        let options = PyDict::new(py);
        if let Some(version_bump) = version_bump {
            options.set_item("version_bump", version_bump)?;
        }
        if let Some(save_args) = save_args {
            options.set_item("save_args", save_args)?;
        }
        let root = cards
            .call_method("declare", (card,), Some(&options))?
            .getattr("root")?;
        Ok(root.extract::<CardRefPy>()?)
    }

    /// The Arrow IPC stream of a pyarrow `Table` or `RecordBatch`, or of a
    /// pandas or polars `DataFrame` as the Data interface detection
    /// classifies it, one batch per chunk, without combining them.
    ///
    /// # Errors
    /// Raises `TypeError` for any other value, then the framework's export
    /// errors.
    fn table_stream(py: Python<'_>, data: &Bound<'_, PyAny>) -> PyResult<Vec<u8>> {
        let pyarrow = py.import("pyarrow")?;
        let table = if is_framework_class(py, data, "pyarrow", "RecordBatch")? {
            pyarrow
                .getattr("Table")?
                .call_method1("from_batches", ([data],))?
        } else {
            match detect_data_source(py, data) {
                Ok(DataSourceKind::Arrow) => data.clone(),
                Ok(DataSourceKind::Pandas) => {
                    let kwargs = PyDict::new(py);
                    kwargs.set_item("preserve_index", false)?;
                    pyarrow
                        .getattr("Table")?
                        .call_method("from_pandas", (data,), Some(&kwargs))?
                }
                Ok(DataSourceKind::Polars) => data.call_method0("to_arrow")?,
                _ => {
                    return Err(PyTypeError::new_err(format!(
                        "log_table takes a pyarrow Table or RecordBatch, a pandas DataFrame, \
                         or a polars DataFrame; convert {} explicitly",
                        data.get_type().name()?
                    )));
                }
            }
        };
        let sink = pyarrow.call_method0("BufferOutputStream")?;
        let writer = py
            .import("pyarrow.ipc")?
            .call_method1("new_stream", (&sink, table.getattr("schema")?))?;
        writer.call_method1("write_table", (&table,))?;
        writer.call_method0("close")?;
        let stream = sink.call_method0("getvalue")?.call_method0("to_pybytes")?;
        Ok(stream.cast_into::<PyBytes>()?.as_bytes().to_vec())
    }

    /// Call one private `wyrd.experiment._convert` helper.
    ///
    /// # Errors
    /// Returns the helper's `PyErr`, such as `TypeError` for an unsupported
    /// value.
    fn convert<'py>(
        py: Python<'py>,
        helper: &str,
        args: impl pyo3::call::PyCallArgs<'py>,
    ) -> PyResult<Bound<'py, PyBytes>> {
        Ok(py
            .import("wyrd.experiment._convert")?
            .getattr(helper)?
            .call1(args)?
            .cast_into::<PyBytes>()?)
    }
}

/// The representation table `data` reaches the shared client in.
enum Rows {
    /// Portable rows, typed into one batch.
    Portable(arrow::record_batch::RecordBatch),
    /// A framework table's Arrow IPC stream.
    Stream(Vec<u8>),
}

#[pymethods]
impl PyExperimentRun {
    /// Return this handle; entering starts no Run.
    fn __enter__(slf: Bound<'_, Self>) -> Bound<'_, Self> {
        slf
    }

    /// End the Run unless it already ended, keeping the block's exception.
    ///
    /// # Errors
    /// Raises the cleanup failure only when the block returned; otherwise
    /// the failure is added as a note to the block's exception.
    #[pyo3(signature = (_exc_type, exc, _traceback))]
    fn __exit__(
        &self,
        py: Python<'_>,
        _exc_type: &Bound<'_, PyAny>,
        exc: &Bound<'_, PyAny>,
        _traceback: &Bound<'_, PyAny>,
    ) -> WyrdPyResult<bool> {
        if py.detach(|| self.run.blocking_read().is_none()) {
            return Ok(false);
        }
        if exc.is_none() {
            self.finish(py, RunStatus::Finished)?;
            return Ok(false);
        }
        let cancelled = exc.is_instance_of::<PyKeyboardInterrupt>()
            || exc.is_instance(&py.import("asyncio")?.getattr("CancelledError")?)?;
        let status = if cancelled {
            RunStatus::Killed
        } else {
            RunStatus::Failed
        };
        if let Err(cleanup) = self.finish(py, status) {
            exc.call_method1(
                "add_note",
                (format!(
                    "ending Run {} as {} failed: [{}] {cleanup}",
                    self.run_id,
                    status.as_str(),
                    cleanup.code(),
                ),),
            )?;
        }
        Ok(false)
    }

    /// Readable form naming the Run and its status.
    fn __repr__(&self) -> WyrdPyResult<String> {
        Ok(format!(
            "ExperimentRun(run_id={:?}, status={:?})",
            self.run_id,
            self.status()?
        ))
    }

    /// Identity of the Run.
    #[getter]
    fn run_id(&self) -> &str {
        &self.run_id
    }

    /// Exact Experiment the Run belongs to.
    #[getter]
    fn experiment_ref(&self) -> CardRefPy {
        CardRefPy(self.experiment_ref.clone())
    }

    /// Name the Run was started with, `None` when it has none.
    #[getter]
    fn run_name(&self) -> Option<&str> {
        self.run_name.as_deref()
    }

    /// `running` while the handle records; the ended status after `end`.
    #[getter]
    fn status(&self) -> WyrdPyResult<&'static str> {
        let status = *self
            .status
            .lock()
            .map_err(|_| WyrdError::internal("the Run status lock was poisoned"))?;
        Ok(status.as_str())
    }

    /// Queue one metric sample.
    ///
    /// # Errors
    /// Raises the shared client's validation, queue and delivery errors.
    fn log_metric(&self, py: Python<'_>, metric: &Bound<'_, PyAny>) -> WyrdPyResult<()> {
        let metric = PyMetric::input(metric)?;
        self.queue(py, |run| run.log_metric(metric))
    }

    /// Queue metric samples, all or none.
    ///
    /// # Errors
    /// As `log_metric`, and for `step` or `timestamp` with a sequence.
    #[pyo3(signature = (metrics, *, step = None, timestamp = None))]
    fn log_metrics(
        &self,
        py: Python<'_>,
        metrics: &Bound<'_, PyAny>,
        step: Option<i64>,
        timestamp: Option<&Bound<'_, PyAny>>,
    ) -> WyrdPyResult<()> {
        let metrics = PyMetric::inputs(metrics, step, timestamp)?;
        self.queue(py, |run| run.log_metrics(&metrics))
    }

    /// Queue one parameter.
    ///
    /// # Errors
    /// Raises the shared client's validation, queue and delivery errors.
    fn log_parameter(&self, py: Python<'_>, parameter: &Bound<'_, PyAny>) -> WyrdPyResult<()> {
        let parameter = PyParameter::input(parameter)?;
        self.queue(py, |run| run.log_parameter(parameter))
    }

    /// Queue parameters, all or none.
    ///
    /// # Errors
    /// As `log_parameter`.
    fn log_parameters(&self, py: Python<'_>, parameters: &Bound<'_, PyAny>) -> WyrdPyResult<()> {
        let parameters = PyParameter::inputs(parameters)?;
        self.queue(py, |run| run.log_parameters(&parameters))
    }

    /// Queue one label.
    ///
    /// # Errors
    /// Raises the shared client's validation, queue and delivery errors.
    fn set_label(&self, py: Python<'_>, key: &str, value: &str) -> WyrdPyResult<()> {
        self.queue(py, |run| run.set_label(key, value))
    }

    /// Queue several labels from any string `Mapping`, all or none.
    ///
    /// # Errors
    /// Raises `WYRD_EXPERIMENT_422_INVALID_INPUT` for a value that is not a
    /// string mapping, then as `set_label`.
    fn set_labels(&self, py: Python<'_>, labels: &Bound<'_, PyAny>) -> WyrdPyResult<()> {
        let labels: BTreeMap<String, String> = decode("labels", labels)?;
        self.queue(py, |run| run.set_labels(&labels))
    }

    /// Queue a new description; `None` clears it.
    ///
    /// # Errors
    /// Raises the shared client's validation, queue and delivery errors.
    #[pyo3(signature = (description))]
    fn set_description(&self, py: Python<'_>, description: Option<String>) -> WyrdPyResult<()> {
        self.queue(py, |run| run.set_description(description))
    }

    /// Attach a local file or directory, or an exact Artifact reference.
    ///
    /// # Errors
    /// Raises the shared client's path, queue and publication errors.
    #[pyo3(signature = (source, path = None))]
    fn log_artifact(
        &self,
        py: Python<'_>,
        source: &Bound<'_, PyAny>,
        path: Option<&str>,
    ) -> WyrdPyResult<CardRefPy> {
        let source = match source.extract::<CardRefPy>() {
            Ok(card) => ArtifactSource::Card(card.0),
            Err(_) => ArtifactSource::Path(source.extract::<PathBuf>()?),
        };
        let card = crate::trace::block_on(py, async {
            let run = self.run.read().await;
            let run = run.as_ref().ok_or_else(|| closed(&self.run_id))?;
            run.log_artifact(source, path).await
        })?;
        Ok(CardRefPy(card))
    }

    /// Publish rendered PNG or JPEG bytes, an image file or a Matplotlib
    /// figure at `path`.
    ///
    /// # Errors
    /// Raises `TypeError` for another source, then the shared client's path,
    /// image and publication errors.
    fn log_plot(
        &self,
        py: Python<'_>,
        source: &Bound<'_, PyAny>,
        path: &str,
    ) -> PyResult<CardRefPy> {
        let image = Self::convert(py, "plot_image", (source, path))?;
        let image = image.as_bytes();
        let card = edge(crate::trace::block_on(py, async {
            let run = self.run.read().await;
            let run = run.as_ref().ok_or_else(|| closed(&self.run_id))?;
            run.log_plot(image, path).await
        }))?;
        Ok(CardRefPy(card))
    }

    /// Publish `text` at `path`.
    ///
    /// # Errors
    /// Raises the shared client's path and publication errors.
    fn log_text(&self, py: Python<'_>, text: &str, path: &str) -> WyrdPyResult<CardRefPy> {
        let card = crate::trace::block_on(py, async {
            let run = self.run.read().await;
            let run = run.as_ref().ok_or_else(|| closed(&self.run_id))?;
            run.log_text(text, path).await
        })?;
        Ok(CardRefPy(card))
    }

    /// Publish a JSON-compatible `value` at a `.json` `path`.
    ///
    /// # Errors
    /// Raises `WYRD_EXPERIMENT_422_INVALID_INPUT` for a value that is not
    /// JSON-compatible, then the shared client's path and publication errors.
    fn log_json(
        &self,
        py: Python<'_>,
        value: &Bound<'_, PyAny>,
        path: &str,
    ) -> WyrdPyResult<CardRefPy> {
        let value = pyobject_to_json(value)
            .map_err(|_| invalid("json.value", "expected a JSON-compatible value"))?;
        let card = crate::trace::block_on(py, async {
            let run = self.run.read().await;
            let run = run.as_ref().ok_or_else(|| closed(&self.run_id))?;
            run.log_json(&value, path).await
        })?;
        Ok(CardRefPy(card))
    }

    /// Append portable `TableData` rows, typed by `schema` or inferred, or
    /// every chunk of a pyarrow, pandas or polars table, cast to `schema`
    /// when given, to the Run's table output `name` as one shared call.
    ///
    /// # Errors
    /// Raises `TypeError` for unsupported `data`, then the shared client's
    /// typing, name, layout, schema and delivery errors.
    #[pyo3(signature = (data, name, schema = None, layout = None))]
    fn log_table(
        &self,
        py: Python<'_>,
        data: &Bound<'_, PyAny>,
        name: &str,
        schema: Option<&Bound<'_, PyAny>>,
        layout: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<PyRunTableOutput> {
        let schema = schema
            .map(|schema| {
                let ipc = Self::convert(py, "schema_ipc", (schema,))?;
                Ok::<_, PyErr>(
                    crate::bifrost::decode_batch_ipc(ipc.as_bytes())
                        .map_err(PyErr::from)?
                        .schema(),
                )
            })
            .transpose()?;
        let rows = match data.cast::<PyTableData>() {
            Ok(rows) => Rows::Portable(edge(rows.get().0.to_batch(schema.clone()))?),
            Err(_) => Rows::Stream(Self::table_stream(py, data)?),
        };
        let layout = layout
            .map(|layout| decode::<PhysicalLayoutWire>("table.layout", layout))
            .transpose()
            .map_err(PyErr::from)?;
        let output = edge(crate::trace::block_on(py, async {
            let run = self.run.read().await;
            let run = run.as_ref().ok_or_else(|| closed(&self.run_id))?;
            match rows {
                Rows::Portable(batch) => run.log_table(name, &batch, layout).await,
                Rows::Stream(ipc) => run.log_table_ipc(name, &ipc, schema, layout).await,
            }
        }))?;
        Ok(PyRunTableOutput(output))
    }

    /// Link a Card as an input or output, declaring a holder through
    /// `wyrd.cards.Cards.declare` first.
    ///
    /// # Errors
    /// Raises the declaration's errors, then the shared client's role,
    /// context and queue errors.
    #[pyo3(signature = (card, role = "output", context = None, version_bump = None, save_args = None))]
    fn log_card(
        &self,
        py: Python<'_>,
        card: &Bound<'_, PyAny>,
        role: &str,
        context: Option<&str>,
        version_bump: Option<&Bound<'_, PyAny>>,
        save_args: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<CardRefPy> {
        let role: CardRole = spelled("role", role)?;
        let card = self.declared(card, None, version_bump, save_args)?;
        let card = edge(crate::trace::block_on(py, async {
            let run = self.run.read().await;
            let run = run.as_ref().ok_or_else(|| closed(&self.run_id))?;
            run.log_card(card.0, role, context).await
        }))?;
        Ok(CardRefPy(card))
    }

    /// Link a Model Card as an input or output, declaring a `ModelCard`
    /// through `Cards.model` first.
    ///
    /// # Errors
    /// As `log_card`, and `WYRD_EXPERIMENT_422_INVALID_INPUT` for a
    /// reference to another kind.
    #[pyo3(signature = (card, role = "output", context = None, version_bump = None, save_args = None))]
    fn log_model(
        &self,
        py: Python<'_>,
        card: &Bound<'_, PyAny>,
        role: &str,
        context: Option<&str>,
        version_bump: Option<&Bound<'_, PyAny>>,
        save_args: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<CardRefPy> {
        let card = self.declared(card, Some("model"), version_bump, save_args)?;
        if card.0.kind != CardKind::Model {
            return edge(Err(invalid("model", "log_model links a Model Card")));
        }
        self.log_card(py, &card.into_bound_py_any(py)?, role, context, None, None)
    }

    /// Link a Data Card as an input or output, declaring a `DataCard`
    /// through `Cards.data` first.
    ///
    /// # Errors
    /// As `log_card`, and `WYRD_EXPERIMENT_422_INVALID_INPUT` for a
    /// reference to another kind.
    #[pyo3(signature = (card, role = "output", context = None, version_bump = None, save_args = None))]
    fn log_data(
        &self,
        py: Python<'_>,
        card: &Bound<'_, PyAny>,
        role: &str,
        context: Option<&str>,
        version_bump: Option<&Bound<'_, PyAny>>,
        save_args: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<CardRefPy> {
        let role: CardRole = spelled("role", role)?;
        let card = self.declared(card, Some("data"), version_bump, save_args)?;
        let card = edge(crate::trace::block_on(py, async {
            let run = self.run.read().await;
            let run = run.as_ref().ok_or_else(|| closed(&self.run_id))?;
            run.log_data(card.0, role, context).await
        }))?;
        Ok(CardRefPy(card))
    }

    /// Deliver every queued record, then end the Run with `status`.
    ///
    /// The handle is closed afterwards whether or not the end succeeded; a
    /// Run whose final delivery failed stays running and resumable.
    ///
    /// # Errors
    /// Raises `WYRD_EXPERIMENT_422_INVALID_INPUT` for a status that is not
    /// terminal, before the handle closes, then the shared client's
    /// delivery and end errors.
    #[pyo3(signature = (status = "finished"))]
    fn end(&self, py: Python<'_>, status: &str) -> WyrdPyResult<PyRunSummary> {
        let status: RunStatus = spelled("status", status)?;
        if status == RunStatus::Running {
            return Err(invalid("status", "a Run ends finished, failed or killed").into());
        }
        Ok(PyRunSummary(self.finish(py, status)?))
    }
}

/// The optional start fields `start_run` takes as keywords, in their wire
/// spelling; `source` is read separately.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StartOptions {
    /// Display name of the Run.
    run_name: Option<String>,
    /// Free-text description.
    description: Option<String>,
    /// Labels the Run starts with.
    #[serde(default)]
    labels: BTreeMap<String, String>,
    /// Parent Run this one nests under.
    parent_run_id: Option<RunId>,
}

/// Start one fresh Run in `experiment`, a name or exact reference, and
/// return its recording handle.
///
/// `options` are `run_name`, `description`, `labels`, `parent_run_id` and
/// `source`, an `ExperimentSource` or its field mapping.
///
/// # Errors
/// Raises `WYRD_EXPERIMENT_422_INVALID_INPUT` for an unknown or invalid
/// option, then the shared client's validation, connection and start errors.
#[pyfunction]
#[pyo3(signature = (experiment, *, record_hardware = false, client = None, **options))]
fn start_run(
    py: Python<'_>,
    experiment: &Bound<'_, PyAny>,
    record_hardware: bool,
    client: Option<Bound<'_, PyWyrdClient>>,
    options: Option<&Bound<'_, PyDict>>,
) -> WyrdPyResult<PyExperimentRun> {
    let options = options.map_or_else(|| PyDict::new(py), Clone::clone);
    let source = options.get_item("source")?;
    options.del_item("source").ok();
    let options: StartOptions = decode_fields("start", options.as_any())?;
    let mut start = match experiment.extract::<CardRefPy>() {
        Ok(card) => StartRun::exact(card.0),
        Err(_) => StartRun::builder(text("experiment", experiment)?),
    };
    if let Some(run_name) = options.run_name {
        start = start.run_name(run_name);
    }
    if let Some(description) = options.description {
        start = start.description(description);
    }
    for (key, value) in options.labels {
        start = start.label(key, value);
    }
    if let Some(parent) = options.parent_run_id {
        start = start.parent(parent);
    }
    if let Some(source) = source.filter(|source| !source.is_none()) {
        start = start.source(PyExperimentSource::input(&source)?);
    }
    let start = start.record_hardware(record_hardware).build()?;
    let native = native(client.as_ref().map(Bound::borrow))?;
    let run = crate::trace::block_on(
        py,
        async move { connect(native).await?.start_run(start).await },
    )?;
    Ok(PyExperimentRun::new(run, client.map(Bound::unbind)))
}

/// Open a new recording handle for one unfinished Run.
///
/// # Errors
/// Raises the shared client's connection and resume errors.
#[pyfunction]
#[pyo3(signature = (run_id, *, record_hardware = false, client = None))]
fn resume_run(
    py: Python<'_>,
    run_id: String,
    record_hardware: bool,
    client: Option<Bound<'_, PyWyrdClient>>,
) -> WyrdPyResult<PyExperimentRun> {
    let native = native(client.as_ref().map(Bound::borrow))?;
    let options = ResumeRun::default().record_hardware(record_hardware);
    let run = crate::trace::block_on(py, async move {
        connect(native)
            .await?
            .resume_run(&RunId::from_string(run_id), options)
            .await
    })?;
    Ok(PyExperimentRun::new(run, client.map(Bound::unbind)))
}

/// Read one Run in full.
///
/// # Errors
/// Raises the shared client's connection and read errors.
#[pyfunction]
#[pyo3(signature = (run_id, *, client = None))]
fn get_run(
    py: Python<'_>,
    run_id: String,
    client: Option<PyRef<'_, PyWyrdClient>>,
) -> WyrdPyResult<Py<PyRunRecord>> {
    let client = native(client)?;
    let record = crate::trace::block_on(py, async move {
        connect(client)
            .await?
            .get_run(&RunId::from_string(run_id))
            .await
    })?;
    Ok(PyRunRecord::project(py, record)?)
}

/// Search the Runs the caller may read; `query` is a `RunQuery` mapping.
///
/// # Errors
/// Raises `WYRD_EXPERIMENT_422_INVALID_INPUT` for a query that does not
/// match the contract, then the shared client's read errors.
#[pyfunction]
#[pyo3(signature = (query = None, *, client = None))]
fn search_runs(
    py: Python<'_>,
    query: Option<&Bound<'_, PyAny>>,
    client: Option<PyRef<'_, PyWyrdClient>>,
) -> WyrdPyResult<PyPage> {
    let query: RunQuery = match query {
        Some(query) => decode_fields("query", query)?,
        None => RunQuery::default(),
    };
    let client = native(client)?;
    let page = crate::trace::block_on(py, async move {
        connect(client).await?.search_runs(&query).await
    })?;
    Ok(PyPage::project(py, page, PyRunSummary)?)
}

/// Read one page of a metric's recorded samples; `query` holds the
/// `MetricHistoryQuery` fields as keywords.
///
/// # Errors
/// Raises `WYRD_EXPERIMENT_422_INVALID_INPUT` for a query that does not
/// match the contract, then the shared client's read errors.
#[pyfunction]
#[pyo3(signature = (run_id, name, *, client = None, **query))]
fn get_metric_history(
    py: Python<'_>,
    run_id: String,
    name: String,
    client: Option<PyRef<'_, PyWyrdClient>>,
    query: Option<&Bound<'_, PyDict>>,
) -> WyrdPyResult<PyPage> {
    let query: MetricHistoryQuery = match query {
        Some(query) => decode_fields("query", query.as_any())?,
        None => MetricHistoryQuery::default(),
    };
    let client = native(client)?;
    let page = crate::trace::block_on(py, async move {
        connect(client)
            .await?
            .get_metric_history(&RunId::from_string(run_id), &name, &query)
            .await
    })?;
    Ok(PyPage::project(py, page, PyMetricPoint)?)
}

/// Download and verify the Artifact a Run recorded at `path` into the
/// directory `destination`: the current snapshot, or the exact `artifact`
/// recorded there.
///
/// # Errors
/// Raises the shared client's selection, read, authorization, transfer and
/// integrity errors.
#[pyfunction]
#[pyo3(signature = (run_id, path, destination, *, artifact = None, client = None))]
fn download_artifact(
    py: Python<'_>,
    run_id: String,
    path: String,
    destination: PathBuf,
    artifact: Option<CardRefPy>,
    client: Option<PyRef<'_, PyWyrdClient>>,
) -> WyrdPyResult<PyDownloadOutcome> {
    let client = native(client)?;
    let outcome = crate::trace::block_on(py, async move {
        connect(client)
            .await?
            .download_artifact(
                &RunId::from_string(run_id),
                &path,
                &destination,
                artifact.as_ref().map(|artifact| &artifact.0),
            )
            .await
    })?;
    Ok(PyDownloadOutcome(outcome))
}

/// Read one page of a Run's named Artifact outputs.
///
/// # Errors
/// Raises `WYRD_EXPERIMENT_422_INVALID_INPUT` for an out-of-range limit,
/// then the shared client's read errors.
#[pyfunction]
#[pyo3(signature = (run_id, *, path = String::new(), history = false, cursor = None, limit = None, client = None))]
fn list_artifacts(
    py: Python<'_>,
    run_id: String,
    path: String,
    history: bool,
    cursor: Option<String>,
    limit: Option<i64>,
    client: Option<PyRef<'_, PyWyrdClient>>,
) -> WyrdPyResult<PyPage> {
    let limit = limit
        .map(u32::try_from)
        .transpose()
        .map_err(|_| invalid("limit", "a page size is between 1 and 200"))?;
    let query = RunArtifactsQuery {
        path,
        history,
        cursor,
        limit,
    };
    let client = native(client)?;
    let page = crate::trace::block_on(py, async move {
        connect(client)
            .await?
            .list_artifacts(&RunId::from_string(run_id), &query)
            .await
    })?;
    Ok(PyPage::project(py, page, PyRunArtifact)?)
}

/// Register the native `wyrd._wyrd.experiment` module.
///
/// # Errors
/// Returns the `PyErr` of a failed class or function registration.
pub fn register_experiment(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<PyMetric>()?;
    module.add_class::<PyParameter>()?;
    module.add_class::<PyTableData>()?;
    module.add_class::<PyDownloadOutcome>()?;
    module.add_class::<PyExperimentRun>()?;
    module.add_class::<PyParameterValue>()?;
    module.add_class::<PyMetricPoint>()?;
    module.add_class::<PyExperimentSource>()?;
    module.add_class::<PyHardwareLimitation>()?;
    module.add_class::<PyHardwareRecording>()?;
    module.add_class::<PyRunCardAssociation>()?;
    module.add_class::<PyRunTableOutput>()?;
    module.add_class::<PyRunArtifact>()?;
    module.add_class::<PyRunSummary>()?;
    module.add_class::<PyRunRecord>()?;
    module.add_class::<PyPage>()?;
    module.add_function(wrap_pyfunction!(start_run, module)?)?;
    module.add_function(wrap_pyfunction!(resume_run, module)?)?;
    module.add_function(wrap_pyfunction!(get_run, module)?)?;
    module.add_function(wrap_pyfunction!(search_runs, module)?)?;
    module.add_function(wrap_pyfunction!(get_metric_history, module)?)?;
    module.add_function(wrap_pyfunction!(list_artifacts, module)?)?;
    module.add_function(wrap_pyfunction!(download_artifact, module)?)?;
    Ok(())
}
