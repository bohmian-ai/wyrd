//! \`PyO3\` boundary for Experiment tracking.
//!
//! Python values are converted into the typed \`wyrd-spec\` records here and
//! every recording, publication and read is delegated to
//! [\`wyrd_client::experiments\`]. The shared client owns validation, the
//! writer, delivery, hardware sampling and publication; this module only
//! projects them. Matplotlib figures, dataframes and Card holders are
//! converted in the pure-Python \`wyrd.experiment\` wrapper before they reach
//! these functions.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use chrono::{DateTime, FixedOffset, Utc};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyFloat, PyInt, PyModule, PyString};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use wyrd_cards::card_ref::CardRefPy;
use wyrd_client::WyrdClient;
use wyrd_client::experiments::{
    ArtifactSource, CardRole, ExperimentSource, Experiments, Metric, MetricHistoryQuery, Parameter,
    ParameterValue, ResumeRun, RunArtifactsQuery, RunId, RunQuery, RunStatus, StartRun,
};
use wyrd_spec::envelope::CardKind;
use wyrd_spec::error::WyrdError;
use wyrd_spec::vala::api::PhysicalLayoutWire;
use wyrd_utils::py::{WyrdPyResult, json_to_pyobject, pyobject_to_json};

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

/// Decode a JSON-compatible Python value into the typed contract \`T\`.
///
/// # Errors
/// Returns \`WYRD_EXPERIMENT_422_INVALID_INPUT\` naming \`field\` when the
/// value is not JSON-compatible or does not match the contract.
fn decode<T: DeserializeOwned>(field: &str, value: &Bound<'_, PyAny>) -> WyrdPyResult<T> {
    let json =
        pyobject_to_json(value).map_err(|_| invalid(field, "expected a JSON-compatible value"))?;
    serde_json::from_value(json).map_err(|error| invalid(field, &error.to_string()).into())
}

/// Project a typed result into plain Python data.
///
/// # Errors
/// Returns an internal error when the value cannot be projected.
fn project<T: Serialize>(py: Python<'_>, value: &T) -> WyrdPyResult<Py<PyAny>> {
    Ok(json_to_pyobject(py, &serde_json::to_value(value)?)?)
}

/// Parse a wire-spelled enum value such as a Run status or Card role.
///
/// # Errors
/// Returns \`WYRD_EXPERIMENT_422_INVALID_INPUT\` naming \`field\` for any
/// other spelling.
fn spelled<T: DeserializeOwned>(field: &str, value: &str) -> WyrdPyResult<T> {
    serde_json::from_value(serde_json::Value::from(value))
        .map_err(|_| invalid(field, "not a recognized value").into())
}

/// Read a timezone-aware Python \`datetime\` as a UTC instant.
///
/// # Errors
/// Returns \`WYRD_EXPERIMENT_422_INVALID_INPUT\` naming \`field\` for a naive
/// datetime or any other value.
fn instant(field: &str, value: &Bound<'_, PyAny>) -> WyrdPyResult<DateTime<Utc>> {
    let aware: DateTime<FixedOffset> = value
        .extract()
        .map_err(|_| invalid(field, "expected a timezone-aware datetime"))?;
    Ok(aware.with_timezone(&Utc))
}

/// Connect the tracking handle as \`client\`'s principal, or through the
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

/// The native client a Python \`client\` argument names, if any.
fn native(client: Option<PyRef<'_, PyWyrdClient>>) -> WyrdPyResult<Option<WyrdClient>> {
    Ok(client
        .map(|client| PyWyrdClient::resolve(Some(&client)))
        .transpose()?)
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
    /// Build a sample of \`value\` at \`step\`, observed at \`timestamp\` or,
    /// when omitted, when it is logged.
    ///
    /// # Errors
    /// Raises \`WYRD_EXPERIMENT_422_INVALID_INPUT\` for an empty or long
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

    /// Observation instant, \`None\` until the sample is logged.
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
    /// Read a \`Metric\` or a \`name\`/\`value\`/\`step\`/\`timestamp\` field
    /// dictionary.
    ///
    /// # Errors
    /// Returns \`WYRD_EXPERIMENT_422_INVALID_INPUT\` for another value, an
    /// unknown or missing field, or an invalid sample.
    fn input(value: &Bound<'_, PyAny>) -> WyrdPyResult<Metric> {
        if let Ok(metric) = value.cast::<Self>() {
            return Ok(metric.get().0.clone());
        }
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
    /// samples share \`step\` and \`timestamp\`.
    ///
    /// # Errors
    /// Returns \`WYRD_EXPERIMENT_422_INVALID_INPUT\` for any invalid input,
    /// and when \`step\` or \`timestamp\` is given for a sequence, whose
    /// records carry their own.
    fn inputs(
        metrics: &Bound<'_, PyAny>,
        step: Option<i64>,
        timestamp: Option<&Bound<'_, PyAny>>,
    ) -> WyrdPyResult<Vec<Metric>> {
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
    /// Raises \`WYRD_EXPERIMENT_422_INVALID_INPUT\` for an empty or long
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
        let value = match self.0.value() {
            ParameterValue::Int(value) => serde_json::Value::from(*value),
            ParameterValue::Float(value) => serde_json::Value::from(*value),
            ParameterValue::Str(value) => serde_json::Value::from(value.as_str()),
            ParameterValue::Bool(value) => serde_json::Value::from(*value),
            ParameterValue::Json(value) => value.clone(),
        };
        Ok(json_to_pyobject(py, &value)?)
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
    /// Read a \`Parameter\` or a \`name\`/\`value\` field dictionary.
    ///
    /// # Errors
    /// Returns \`WYRD_EXPERIMENT_422_INVALID_INPUT\` for another value, an
    /// unknown or missing field, or an invalid parameter.
    fn input(value: &Bound<'_, PyAny>) -> WyrdPyResult<Parameter> {
        if let Ok(parameter) = value.cast::<Self>() {
            return Ok(parameter.get().0.clone());
        }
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
    /// As [\`Self::input\`].
    fn inputs(parameters: &Bound<'_, PyAny>) -> WyrdPyResult<Vec<Parameter>> {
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
/// Returns \`WYRD_EXPERIMENT_422_INVALID_INPUT\` for an integer outside the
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

/// The recording handle of one Run.
///
/// Recording methods validate and queue synchronously; publication, link and
/// \`end\` await IO with the GIL released. \`end\` consumes the shared
/// client's handle, after which every call raises
/// \`WYRD_EXPERIMENT_409_RUN_CLOSED\`. Dropping the handle without ending
/// stops its delivery and sampler.
#[pyclass(module = "wyrd._wyrd.experiment", name = "ExperimentRun", frozen)]
pub struct PyExperimentRun {
    /// Identity of the Run.
    run_id: String,
    /// Exact Experiment the Run belongs to.
    experiment_ref: wyrd_spec::reference::CardRef,
    /// Name the Run was started with.
    run_name: Option<String>,
    /// The Run's status as this handle last knew it.
    status: Mutex<RunStatus>,
    /// The shared client's handle; a read lock records or publishes, and
    /// \`end\` takes it.
    run: tokio::sync::RwLock<Option<wyrd_client::experiments::ExperimentRun>>,
}

impl PyExperimentRun {
    /// Wrap an opened shared-client handle.
    fn new(run: wyrd_client::experiments::ExperimentRun) -> Self {
        Self {
            run_id: run.run_id().as_str().to_owned(),
            experiment_ref: run.experiment_ref().clone(),
            run_name: run.run_name().map(str::to_owned),
            status: Mutex::new(run.status()),
            run: tokio::sync::RwLock::new(Some(run)),
        }
    }

    /// Run one queueing call on the open handle, with the GIL released.
    ///
    /// # Errors
    /// Returns \`WYRD_EXPERIMENT_409_RUN_CLOSED\` once the handle has ended,
    /// otherwise the error of \`call\`.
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
}

#[pymethods]
impl PyExperimentRun {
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

    /// Name the Run was started with, \`None\` when it has none.
    #[getter]
    fn run_name(&self) -> Option<&str> {
        self.run_name.as_deref()
    }

    /// \`running\` while the handle records; the ended status after \`end\`.
    #[getter]
    fn status(&self) -> WyrdPyResult<String> {
        let status = *self
            .status
            .lock()
            .map_err(|_| WyrdError::internal("the Run status lock was poisoned"))?;
        Ok(serde_json::to_value(status)?
            .as_str()
            .unwrap_or_default()
            .to_owned())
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
    /// As \`log_metric\`, and for \`step\` or \`timestamp\` with a sequence.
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
    /// As \`log_parameter\`.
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

    /// Queue several labels, all or none.
    ///
    /// # Errors
    /// As \`set_label\`.
    fn set_labels(&self, py: Python<'_>, labels: BTreeMap<String, String>) -> WyrdPyResult<()> {
        self.queue(py, |run| run.set_labels(&labels))
    }

    /// Queue a new description; \`None\` clears it.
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

    /// Publish rendered PNG or JPEG bytes at \`path\`.
    ///
    /// # Errors
    /// Raises the shared client's path, image and publication errors.
    fn log_plot(&self, py: Python<'_>, image: &[u8], path: &str) -> WyrdPyResult<CardRefPy> {
        let card = crate::trace::block_on(py, async {
            let run = self.run.read().await;
            let run = run.as_ref().ok_or_else(|| closed(&self.run_id))?;
            run.log_plot(image, path).await
        })?;
        Ok(CardRefPy(card))
    }

    /// Publish \`text\` at \`path\`.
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

    /// Publish a JSON-compatible \`value\` at a \`.json\` \`path\`.
    ///
    /// # Errors
    /// Raises \`WYRD_EXPERIMENT_422_INVALID_INPUT\` for a value that is not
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

    /// Append one Arrow IPC batch to the Run's table output \`name\`.
    ///
    /// # Errors
    /// Raises the shared client's name, layout, schema and delivery errors.
    #[pyo3(signature = (name, batch_ipc, layout = None))]
    fn log_table(
        &self,
        py: Python<'_>,
        name: &str,
        batch_ipc: &[u8],
        layout: Option<&Bound<'_, PyAny>>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let batch = crate::bifrost::decode_batch_ipc(batch_ipc)?;
        let layout = layout
            .map(|layout| decode::<PhysicalLayoutWire>("table.layout", layout))
            .transpose()?;
        let output = crate::trace::block_on(py, async {
            let run = self.run.read().await;
            let run = run.as_ref().ok_or_else(|| closed(&self.run_id))?;
            run.log_table(name, &batch, layout).await
        })?;
        project(py, &output)
    }

    /// Link an exact Card reference as an input or output.
    ///
    /// # Errors
    /// Raises the shared client's role, context and queue errors.
    #[pyo3(signature = (card, role, context = None))]
    fn log_card(
        &self,
        py: Python<'_>,
        card: CardRefPy,
        role: &str,
        context: Option<&str>,
    ) -> WyrdPyResult<CardRefPy> {
        let role: CardRole = spelled("role", role)?;
        let card = crate::trace::block_on(py, async {
            let run = self.run.read().await;
            let run = run.as_ref().ok_or_else(|| closed(&self.run_id))?;
            run.log_card(card.0, role, context).await
        })?;
        Ok(CardRefPy(card))
    }

    /// Link an exact Model reference as an input or output.
    ///
    /// # Errors
    /// As `log_card`, and for a reference to another kind.
    #[pyo3(signature = (card, role, context = None))]
    fn log_model(
        &self,
        py: Python<'_>,
        card: CardRefPy,
        role: &str,
        context: Option<&str>,
    ) -> WyrdPyResult<CardRefPy> {
        if card.0.kind != CardKind::Model {
            return Err(invalid("model", "log_model links a Model Card").into());
        }
        self.log_card(py, card, role, context)
    }

    /// Link an exact Data reference as an input or output.
    ///
    /// # Errors
    /// As \`log_card\`, and for a reference to another kind.
    #[pyo3(signature = (card, role, context = None))]
    fn log_data(
        &self,
        py: Python<'_>,
        card: CardRefPy,
        role: &str,
        context: Option<&str>,
    ) -> WyrdPyResult<CardRefPy> {
        let role: CardRole = spelled("role", role)?;
        let card = crate::trace::block_on(py, async {
            let run = self.run.read().await;
            let run = run.as_ref().ok_or_else(|| closed(&self.run_id))?;
            run.log_data(card.0, role, context).await
        })?;
        Ok(CardRefPy(card))
    }

    /// Deliver every queued record, then end the Run with \`status\`.
    ///
    /// The handle is closed afterwards whether or not the end succeeded; a
    /// Run whose final delivery failed stays running and resumable.
    ///
    /// # Errors
    /// Raises \`WYRD_EXPERIMENT_422_INVALID_INPUT\` for a status that is not
    /// terminal, before the handle closes, then the shared client's
    /// delivery and end errors.
    #[pyo3(signature = (status = "finished"))]
    fn end(&self, py: Python<'_>, status: &str) -> WyrdPyResult<Py<PyAny>> {
        let status: RunStatus = spelled("status", status)?;
        if status == RunStatus::Running {
            return Err(invalid("status", "a Run ends finished, failed or killed").into());
        }
        let summary = crate::trace::block_on(py, async {
            let run = self.run.write().await.take();
            run.ok_or_else(|| closed(&self.run_id))?.end(status).await
        })?;
        *self
            .status
            .lock()
            .map_err(|_| WyrdError::internal("the Run status lock was poisoned"))? = summary.status;
        project(py, &summary)
    }
}

/// The optional start fields \`wyrd.experiment.start_run\` passes as one
/// mapping, in their wire spelling.
#[derive(Deserialize)]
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
    /// Where the producing code came from.
    source: Option<ExperimentSource>,
}

/// Start one fresh Run in \`experiment\`, a name or exact reference, and
/// return its recording handle.
///
/// # Errors
/// Raises the shared client's validation, connection and start errors.
#[pyfunction]
#[pyo3(signature = (experiment, options, *, record_hardware = false, client = None))]
fn start_run(
    py: Python<'_>,
    experiment: &Bound<'_, PyAny>,
    options: &Bound<'_, PyAny>,
    record_hardware: bool,
    client: Option<PyRef<'_, PyWyrdClient>>,
) -> WyrdPyResult<PyExperimentRun> {
    let options: StartOptions = decode("start", options)?;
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
    if let Some(source) = options.source {
        start = start.source(source);
    }
    let start = start.record_hardware(record_hardware).build()?;
    let client = native(client)?;
    let run = crate::trace::block_on(
        py,
        async move { connect(client).await?.start_run(start).await },
    )?;
    Ok(PyExperimentRun::new(run))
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
    client: Option<PyRef<'_, PyWyrdClient>>,
) -> WyrdPyResult<PyExperimentRun> {
    let client = native(client)?;
    let options = ResumeRun::default().record_hardware(record_hardware);
    let run = crate::trace::block_on(py, async move {
        connect(client)
            .await?
            .resume_run(&RunId::from_string(run_id), options)
            .await
    })?;
    Ok(PyExperimentRun::new(run))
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
) -> WyrdPyResult<Py<PyAny>> {
    let client = native(client)?;
    let record = crate::trace::block_on(py, async move {
        connect(client)
            .await?
            .get_run(&RunId::from_string(run_id))
            .await
    })?;
    project(py, &record)
}

/// Search the Runs the caller may read.
///
/// # Errors
/// Raises \`WYRD_EXPERIMENT_422_INVALID_INPUT\` for a query that does not
/// match the contract, then the shared client's read errors.
#[pyfunction]
#[pyo3(signature = (query, *, client = None))]
fn search_runs(
    py: Python<'_>,
    query: &Bound<'_, PyAny>,
    client: Option<PyRef<'_, PyWyrdClient>>,
) -> WyrdPyResult<Py<PyAny>> {
    let query: RunQuery = decode("query", query)?;
    let client = native(client)?;
    let page = crate::trace::block_on(py, async move {
        connect(client).await?.search_runs(&query).await
    })?;
    project(py, &page)
}

/// Read one page of a metric's recorded samples.
///
/// # Errors
/// Raises \`WYRD_EXPERIMENT_422_INVALID_INPUT\` for a query that does not
/// match the contract, then the shared client's read errors.
#[pyfunction]
#[pyo3(signature = (run_id, name, query, *, client = None))]
fn get_metric_history(
    py: Python<'_>,
    run_id: String,
    name: String,
    query: &Bound<'_, PyAny>,
    client: Option<PyRef<'_, PyWyrdClient>>,
) -> WyrdPyResult<Py<PyAny>> {
    let query: MetricHistoryQuery = decode("query", query)?;
    let client = native(client)?;
    let page = crate::trace::block_on(py, async move {
        connect(client)
            .await?
            .get_metric_history(&RunId::from_string(run_id), &name, &query)
            .await
    })?;
    project(py, &page)
}

/// Read one page of a Run's named Artifact outputs.
///
/// # Errors
/// Raises \`WYRD_EXPERIMENT_422_INVALID_INPUT\` for a query that does not
/// match the contract, then the shared client's read errors.
#[pyfunction]
#[pyo3(signature = (run_id, query, *, client = None))]
fn list_artifacts(
    py: Python<'_>,
    run_id: String,
    query: &Bound<'_, PyAny>,
    client: Option<PyRef<'_, PyWyrdClient>>,
) -> WyrdPyResult<Py<PyAny>> {
    let query: RunArtifactsQuery = decode("query", query)?;
    let client = native(client)?;
    let page = crate::trace::block_on(py, async move {
        connect(client)
            .await?
            .list_artifacts(&RunId::from_string(run_id), &query)
            .await
    })?;
    project(py, &page)
}

/// Register the native \`wyrd._wyrd.experiment\` module.
///
/// # Errors
/// Returns the \`PyErr\` of a failed class or function registration.
pub fn register_experiment(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<PyMetric>()?;
    module.add_class::<PyParameter>()?;
    module.add_class::<PyExperimentRun>()?;
    module.add_function(wrap_pyfunction!(start_run, module)?)?;
    module.add_function(wrap_pyfunction!(resume_run, module)?)?;
    module.add_function(wrap_pyfunction!(get_run, module)?)?;
    module.add_function(wrap_pyfunction!(search_runs, module)?)?;
    module.add_function(wrap_pyfunction!(get_metric_history, module)?)?;
    module.add_function(wrap_pyfunction!(list_artifacts, module)?)?;
    Ok(())
}
