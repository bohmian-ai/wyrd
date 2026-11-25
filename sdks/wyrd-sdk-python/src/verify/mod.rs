//! `PyO3` boundary for `wyrd.verify`: the Card definitions in
//! [`definitions`], the evidence values `Observe.verify` and `Observe.submit`
//! accept, and the queued execution and result they return.
//!
//! Each class wraps the shared `wyrd_client::verify` type unchanged; file
//! hashing, upload, polling, and backoff stay in the shared client.

use std::path::PathBuf;
use std::time::Duration;

use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyModule};
use tokio::time::Instant;
use wyrd_cards::card_ref::CardRefPy;
use wyrd_client::WyrdClient;
use wyrd_client::verify::{
    ArtifactRef, Execution, ExecutionPageQuery, File, Producer, PublicationName,
    PublicationSelector, TaskId,
};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{ApprovalId, ExecutionId};
use wyrd_spec::verification::execution::{ApprovalDecision, VerificationResult};
use wyrd_spec::verification::feedback::{
    FindingAssessment, FindingFeedbackQuery, FindingTarget, SaveFindingFeedbackRequest,
};
use wyrd_utils::py::{WyrdPyError, WyrdPyResult, json_to_pyobject, pyobject_to_json};

use crate::observe::invalid_argument;

pub(crate) mod definitions;
mod evidence;

/// A local file to verify, read only when `verify` or `submit` uses it.
#[pyclass(module = "wyrd._wyrd.verify", name = "File", frozen)]
pub struct PyFile {
    /// The shared client's lazy file.
    pub(crate) inner: File,
}

#[pymethods]
impl PyFile {
    /// A file at a path or in-memory bytes, performing no IO.
    ///
    /// # Arguments
    /// * `source` - A `str` or `os.PathLike` path, or `bytes`.
    /// * `format` - The canonical format, such as `"pdf"`; inferred from the
    ///   filename extension or the slot's single format when omitted.
    /// * `filename` - Display name; defaults to the path's file name.
    ///
    /// # Errors
    /// Raises `WYRD_SPEC_400_VALIDATION` for a source of another type or an
    /// unknown format.
    #[new]
    #[pyo3(signature = (source, *, format=None, filename=None))]
    fn __new__(
        source: &Bound<'_, PyAny>,
        format: Option<&str>,
        filename: Option<String>,
    ) -> WyrdPyResult<Self> {
        let mut inner = if let Ok(bytes) = source.cast::<PyBytes>() {
            File::bytes(bytes.as_bytes().to_vec())
        } else {
            File::path(source.extract::<PathBuf>().map_err(|_| {
                invalid_argument("source", "expected a str or os.PathLike path, or bytes")
            })?)
        };
        if let Some(format) = format {
            inner =
                inner.with_format(format.parse().map_err(|_| {
                    invalid_argument("format", format!("unknown format {format:?}"))
                })?);
        }
        if let Some(filename) = filename {
            inner = inner.with_filename(filename);
        }
        Ok(Self { inner })
    }
}

/// A registered Artifact's file, verified with its normal authorization.
#[pyclass(module = "wyrd._wyrd.verify", name = "ArtifactRef", frozen)]
pub struct PyArtifactRef {
    /// The shared client's Artifact selection.
    pub(crate) inner: ArtifactRef,
}

#[pymethods]
impl PyArtifactRef {
    /// Select `artifact`'s only file, or `path` within it.
    ///
    /// # Arguments
    /// * `artifact` - The exact Artifact Card reference.
    /// * `path` - The file inside the Artifact, when it holds several.
    #[new]
    #[pyo3(signature = (artifact, path=None))]
    fn __new__(artifact: CardRefPy, path: Option<String>) -> Self {
        Self {
            inner: ArtifactRef::new(artifact.0, path),
        }
    }
}

/// `submit`'s answer for scheduled-window samples: recorded, judged later by
/// the Verifier's schedule, with no execution to wait for.
#[pyclass(module = "wyrd._wyrd.verify", name = "Recorded", frozen)]
pub struct PyRecorded;

/// One queued Verifier execution, addressed by its server-issued ID.
#[pyclass(module = "wyrd._wyrd.verify", name = "Execution", frozen)]
pub struct PyExecution {
    /// The execution identity, parsed locally so it reads without IO.
    id: ExecutionId,
    /// The shared execution handle every status read and wait delegates to,
    /// connected on the first server operation, by `connect`, or already
    /// connected when `submit` queued it.
    inner: crate::client::LazyConnection<Execution>,
}

impl PyExecution {
    /// Wrap the connected execution `submit` queued, keeping its client.
    pub(crate) fn queued(execution: Execution) -> Self {
        Self {
            id: *execution.id(),
            inner: crate::client::LazyConnection::ready(execution),
        }
    }

    /// Return the connected shared execution, connecting it on first use.
    ///
    /// # Errors
    /// Returns the client's configuration, credential, or refused-exchange
    /// error; nothing is retained, so the next operation connects again.
    fn handle(&self, py: Python<'_>) -> WyrdPyResult<&Execution> {
        let id = self.id;
        Ok(self.inner.get(py, |client| Self::open(id, client))?)
    }

    /// The step and attempt selector of the wire `producer` mapping, with
    /// the directory file `path` a download names.
    ///
    /// # Errors
    /// Raises `WYRD_SPEC_400_VALIDATION` for a mapping that is not a
    /// producer.
    fn selector(
        producer: &Bound<'_, PyAny>,
        path: Option<String>,
    ) -> WyrdPyResult<(TaskId, PublicationSelector)> {
        let producer: Producer = serde_json::from_value(pyobject_to_json(producer)?)
            .map_err(|error| invalid_argument("producer", error))?;
        Ok((
            producer.step_id,
            PublicationSelector {
                attempt: producer.attempt,
                item_index: producer.item_index,
                iteration_index: producer.iteration_index,
                path,
            },
        ))
    }

    /// Connect the handle of `id` as `client`, or the ambient client.
    ///
    /// # Errors
    /// Returns the client's configuration or credential error.
    async fn open(id: ExecutionId, client: Option<WyrdClient>) -> Result<Execution, WyrdError> {
        match client {
            Some(client) => Execution::connect_with(id, &client).await,
            None => Execution::connect(id).await,
        }
    }
}

#[pymethods]
impl PyExecution {
    /// The handle of `id`, read as `client` or the ambient client, performing
    /// no IO until its first status read or wait.
    ///
    /// # Errors
    /// Raises `WYRD_SPEC_400_VALIDATION` for an `id` that is not an
    /// execution ID.
    #[new]
    #[pyo3(signature = (id, client=None))]
    fn __new__(
        id: &str,
        client: Option<PyRef<'_, crate::client::PyWyrdClient>>,
    ) -> WyrdPyResult<Self> {
        Ok(Self {
            id: id
                .parse::<ExecutionId>()
                .map_err(|error| invalid_argument("id", error))?,
            inner: crate::client::LazyConnection::new(client.as_deref()),
        })
    }

    /// Rebuild the handle of `id` as `client`, or the ambient client, and
    /// connect it now.
    ///
    /// # Errors
    /// Raises `WYRD_SPEC_400_VALIDATION` for an `id` that is not an
    /// execution ID, and the client's configuration or credential error.
    #[staticmethod]
    #[pyo3(signature = (id, client=None))]
    fn connect(
        py: Python<'_>,
        id: &str,
        client: Option<PyRef<'_, crate::client::PyWyrdClient>>,
    ) -> WyrdPyResult<Self> {
        let execution = Self::__new__(id, client)?;
        execution.handle(py)?;
        Ok(execution)
    }

    /// The execution ID.
    #[getter]
    fn id(&self) -> String {
        self.id.to_string()
    }

    /// The execution's current status, terminal error, and visible result as
    /// their wire mapping.
    ///
    /// # Errors
    /// Raises the client's connection error on first use, the server's
    /// not-found error before the execution is visible, and its
    /// authorization or transport error.
    fn status(&self, py: Python<'_>) -> WyrdPyResult<Py<PyAny>> {
        let state = crate::trace::block_on(py, self.handle(py)?.status())?;
        Ok(json_to_pyobject(py, &serde_json::to_value(state)?)?)
    }

    /// [`PyExecution::status`], with a present result's custom `data`
    /// converted by `data_type.model_validate`.
    ///
    /// # Errors
    /// As [`PyExecution::status`], then
    /// `WYRD_SDK_422_VERIFICATION_DATA_INVALID` for data `data_type`
    /// refuses.
    fn status_typed(
        &self,
        py: Python<'_>,
        data_type: &Bound<'_, PyAny>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let state = self.status(py)?;
        if let Some(result) = state.bind(py).cast::<PyDict>()?.get_item("result")? {
            decode_data(
                &result.get_item("outcome")?.get_item("requirements")?,
                data_type,
            )?;
        }
        Ok(state)
    }

    /// What the completed execution ran, as its wire mapping: each
    /// requirement's authored check and provenance, every step, and the
    /// pinned evidence declarations, beside the same judgments as its result.
    ///
    /// One read, never polled; no Prompt is compiled to decode it.
    ///
    /// # Errors
    /// Raises the client's connection error on first use,
    /// `WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND` when no complete details
    /// are visible to the caller, and its authorization or transport error.
    fn details(&self, py: Python<'_>) -> WyrdPyResult<Py<PyAny>> {
        let details = crate::trace::block_on(py, self.handle(py)?.details())?;
        Ok(json_to_pyobject(py, &serde_json::to_value(details)?)?)
    }

    /// [`PyExecution::details`], with each present requirement `data`
    /// converted by `data_type.model_validate`.
    ///
    /// # Errors
    /// As [`PyExecution::details`], then
    /// `WYRD_SDK_422_VERIFICATION_DATA_INVALID` for data `data_type`
    /// refuses.
    fn details_typed(
        &self,
        py: Python<'_>,
        data_type: &Bound<'_, PyAny>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let details = self.details(py)?;
        decode_data(
            &details
                .bind(py)
                .get_item("outcome")?
                .get_item("requirements")?,
            data_type,
        )?;
        Ok(details)
    }

    /// Poll until a result, the execution's own error, or `timeout` seconds.
    ///
    /// One deadline starts at the call and bounds the whole wait: a first
    /// connection, including waiting for another caller's, and every status
    /// read. An expired budget performs no IO, and an abandoned first
    /// connection leaves the next operation free to connect.
    ///
    /// # Errors
    /// Raises `WYRD_SPEC_400_VALIDATION` for a negative or non-finite
    /// `timeout`, the client's connection error on first use, the
    /// execution's terminal error, including a delayed idempotency conflict,
    /// `WYRD_SDK_409_VERIFICATION_CANCELLED` for a cancelled execution,
    /// `WYRD_SDK_504_VERIFICATION_WAIT_TIMEOUT` when `timeout` passes first,
    /// and any other status-read error.
    fn wait(&self, py: Python<'_>, timeout: f64) -> WyrdPyResult<PyVerificationResult> {
        let timeout = Duration::try_from_secs_f64(timeout)
            .map_err(|error| invalid_argument("timeout", error))?;
        let deadline = Instant::now() + timeout;
        let id = self.id;
        let execution = self
            .inner
            .get_before(py, deadline, |client| Self::open(id, client))
            .ok_or_else(|| Execution::wait_timed_out(&id, None))??;
        crate::trace::block_on(py, execution.wait_until(deadline))
            .map(PyVerificationResult::plain)
            .map_err(WyrdPyError::from)
    }

    /// [`PyExecution::wait`], with the result's custom `data` converted by
    /// `data_type.model_validate`.
    ///
    /// # Errors
    /// As [`PyExecution::wait`], then
    /// `WYRD_SDK_422_VERIFICATION_DATA_INVALID` for data `data_type`
    /// refuses.
    fn wait_typed(
        &self,
        py: Python<'_>,
        timeout: f64,
        data_type: &Bound<'_, PyAny>,
    ) -> WyrdPyResult<PyVerificationResult> {
        PyVerificationResult::typed(py, self.wait(py, timeout)?.result, data_type)
    }

    /// One page of the execution's invocation attempts with its status and
    /// history projection position, as their wire mapping.
    ///
    /// # Errors
    /// Raises `WYRD_SPEC_400_VALIDATION` for a `limit` outside 1–200 or a
    /// cursor of another listing, the server's not-found error for an
    /// absent or foreign execution, and its authorization or transport error.
    #[pyo3(signature = (limit=None, cursor=None))]
    fn invocations(
        &self,
        py: Python<'_>,
        limit: Option<u32>,
        cursor: Option<String>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let page = ExecutionPageQuery { limit, cursor };
        let page = crate::trace::block_on(py, self.handle(py)?.invocations(&page))?;
        Ok(json_to_pyobject(py, &serde_json::to_value(page)?)?)
    }

    /// One page of the execution's accepted publication names, kinds, and
    /// producers, never their content, as their wire mapping.
    ///
    /// # Errors
    /// As [`PyExecution::invocations`].
    #[pyo3(signature = (limit=None, cursor=None))]
    fn publications(
        &self,
        py: Python<'_>,
        limit: Option<u32>,
        cursor: Option<String>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let page = ExecutionPageQuery { limit, cursor };
        let page = crate::trace::block_on(py, self.handle(py)?.publications(&page))?;
        Ok(json_to_pyobject(py, &serde_json::to_value(page)?)?)
    }

    /// Publication `name` of the exact `producer` attempt, a mapping of
    /// `step_id`, `attempt`, and optional `item_index` and `iteration_index`
    /// as a publications page lists it: its JSON value or file or directory
    /// manifest, as its wire mapping.
    ///
    /// # Errors
    /// Raises `WYRD_SPEC_400_VALIDATION` for a malformed producer, name, or
    /// zero attempt, `WYRD_VERIFICATION_404_PUBLICATION_NOT_FOUND` when that
    /// attempt published no such name, and the errors of
    /// [`PyExecution::invocations`].
    fn publication(
        &self,
        py: Python<'_>,
        producer: &Bound<'_, PyAny>,
        name: &str,
    ) -> WyrdPyResult<Py<PyAny>> {
        let (step, selector) = Self::selector(producer, None)?;
        let publication = crate::trace::block_on(
            py,
            self.handle(py)?
                .publication(&step, &PublicationName::new(name)?, &selector),
        )?;
        Ok(json_to_pyobject(py, &serde_json::to_value(publication)?)?)
    }

    /// The download plan of `producer`'s file publication `name`, or of the
    /// manifest `path` of its directory publication, as its wire mapping.
    ///
    /// # Errors
    /// Raises `WYRD_SPEC_400_VALIDATION` for a JSON publication, a `path` on
    /// a file, a directory without a listed `path`, and the errors of
    /// [`PyExecution::publication`].
    #[pyo3(signature = (producer, name, path=None))]
    fn download(
        &self,
        py: Python<'_>,
        producer: &Bound<'_, PyAny>,
        name: &str,
        path: Option<String>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let (step, selector) = Self::selector(producer, path)?;
        let plan = crate::trace::block_on(
            py,
            self.handle(py)?
                .download(&step, &PublicationName::new(name)?, &selector),
        )?;
        Ok(json_to_pyobject(py, &serde_json::to_value(plan)?)?)
    }

    /// Cancel the execution durably and return its status, which an already
    /// terminal execution keeps, as its wire mapping.
    ///
    /// # Errors
    /// Raises the server's not-found error for an absent or foreign
    /// execution, its `verifier:run` authorization error, and its transport
    /// error.
    fn cancel(&self, py: Python<'_>) -> WyrdPyResult<Py<PyAny>> {
        let cancelled = crate::trace::block_on(py, self.handle(py)?.cancel())?;
        Ok(json_to_pyobject(py, &serde_json::to_value(cancelled)?)?)
    }

    /// Approve or reject the pending approval occurrence `approval_id` and
    /// return its durable receipt as its wire mapping; the same execution
    /// then continues. The same decision and reason again replays it.
    ///
    /// # Errors
    /// Raises `WYRD_SPEC_400_VALIDATION` for a malformed `approval_id` or a
    /// `decision` other than `approved` or `rejected`, and the server's
    /// authorization, `WYRD_VERIFICATION_404_APPROVAL_NOT_FOUND`,
    /// `WYRD_VERIFICATION_409_APPROVAL_NOT_PENDING`, availability, or
    /// transport error.
    #[pyo3(signature = (approval_id, decision, reason=None))]
    fn decide(
        &self,
        py: Python<'_>,
        approval_id: &str,
        decision: &str,
        reason: Option<String>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let approval_id = approval_id
            .parse::<ApprovalId>()
            .map_err(|error| invalid_argument("approval_id", error))?;
        let decision: ApprovalDecision =
            serde_json::from_value(serde_json::Value::String(decision.to_owned()))
                .map_err(|error| invalid_argument("decision", error))?;
        let receipt =
            crate::trace::block_on(py, self.handle(py)?.decide(approval_id, decision, reason))?;
        Ok(json_to_pyobject(py, &serde_json::to_value(receipt)?)?)
    }

    /// The caller's own assessment of the finding `target` names, a mapping
    /// of `step`, `finding`, and an optional fanout `item`, and one page of
    /// other authors', as its wire mapping.
    ///
    /// # Errors
    /// Raises `WYRD_SPEC_400_VALIDATION` for a malformed argument, and the
    /// server's validation, authorization,
    /// `WYRD_VERIFICATION_404_FINDING_NOT_FOUND`, or transport error.
    #[pyo3(signature = (target, limit=None, cursor=None))]
    fn finding_feedback(
        &self,
        py: Python<'_>,
        target: &Bound<'_, PyAny>,
        limit: Option<u32>,
        cursor: Option<String>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let target = finding_target(target)?;
        let query = FindingFeedbackQuery {
            step: target.step,
            item: target.item,
            finding: target.finding,
            limit,
            cursor,
        };
        let page = crate::trace::block_on(py, self.handle(py)?.finding_feedback(&query))?;
        Ok(json_to_pyobject(py, &serde_json::to_value(page)?)?)
    }

    /// Save the caller's own `assessment` of the finding `target` names and
    /// return it as stored as its wire mapping. The same assessment and note
    /// again returns it unchanged; a change names the `expected_revision`
    /// last read.
    ///
    /// # Errors
    /// Raises `WYRD_SPEC_400_VALIDATION` for a malformed `target` or an
    /// assessment other than `correct`, `incorrect`, or `not_actionable`,
    /// and the server's validation, authorization,
    /// `WYRD_VERIFICATION_404_FINDING_NOT_FOUND`,
    /// `WYRD_VERIFICATION_409_FEEDBACK_CONFLICT`, or transport error.
    #[pyo3(signature = (target, assessment, note=None, expected_revision=None))]
    fn save_finding_feedback(
        &self,
        py: Python<'_>,
        target: &Bound<'_, PyAny>,
        assessment: &str,
        note: Option<String>,
        expected_revision: Option<u64>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let request = SaveFindingFeedbackRequest {
            target: finding_target(target)?,
            assessment: FindingAssessment::parse(assessment).ok_or_else(|| {
                invalid_argument(
                    "assessment",
                    "expected correct, incorrect, or not_actionable",
                )
            })?,
            note,
            expected_revision,
        };
        let saved = crate::trace::block_on(py, self.handle(py)?.save_finding_feedback(&request))?;
        Ok(json_to_pyobject(py, &serde_json::to_value(saved)?)?)
    }
}

/// Decode a Python finding target mapping as its wire contract.
///
/// # Errors
/// Raises `WYRD_SPEC_400_VALIDATION` when `target` is not a mapping of a
/// task-ID `step`, a non-empty `finding`, and an optional non-negative `item`.
fn finding_target(target: &Bound<'_, PyAny>) -> WyrdPyResult<FindingTarget> {
    serde_json::from_value(pyobject_to_json(target)?)
        .map_err(|error| invalid_argument("target", error))
}

/// Read-only Python view of one attributable Verifier result, generic over
/// its requirements' custom `data` type.
#[pyclass(
    module = "wyrd._wyrd.verify",
    name = "VerificationResult",
    frozen,
    generic
)]
pub struct PyVerificationResult {
    /// The shared client's result, read by every getter and never mutated.
    pub(crate) result: VerificationResult,
    /// The requirements with every present `data` already converted by a
    /// typed read's `data_type`; `None` for an ordinary result.
    typed: Option<Py<PyAny>>,
    /// Whether the verdict is `passed`, set once from the result.
    #[pyo3(get)]
    passed: bool,
    /// Whether the verdict is `failed`, set once from the result.
    #[pyo3(get)]
    failed: bool,
    /// Whether the verdict is `inconclusive`, set once from the result.
    #[pyo3(get)]
    inconclusive: bool,
}

impl PyVerificationResult {
    /// `result` and its `typed` requirements, with the verdict predicates
    /// set once from its verdict.
    const fn new(result: VerificationResult, typed: Option<Py<PyAny>>) -> Self {
        Self {
            passed: result.is_passed(),
            failed: result.is_failed(),
            inconclusive: result.is_inconclusive(),
            result,
            typed,
        }
    }

    /// An ordinary result, whose `data` reads as JSON.
    pub(crate) const fn plain(result: VerificationResult) -> Self {
        Self::new(result, None)
    }

    /// `result` with every present requirement `data` converted by
    /// `data_type.model_validate` before it is returned, so no partially
    /// typed result exists.
    ///
    /// # Errors
    /// Raises `WYRD_SDK_422_VERIFICATION_DATA_INVALID` for data `data_type`
    /// refuses, and `WYRD_SPEC_400_VALIDATION` when `data_type` has no
    /// `model_validate`.
    pub(crate) fn typed(
        py: Python<'_>,
        result: VerificationResult,
        data_type: &Bound<'_, PyAny>,
    ) -> WyrdPyResult<Self> {
        let requirements =
            json_to_pyobject(py, &serde_json::to_value(&result.outcome.requirements)?)?;
        decode_data(requirements.bind(py), data_type)?;
        Ok(Self::new(result, Some(requirements)))
    }
}

/// Replace every present `data` in the `requirements` wire list with
/// `data_type.model_validate(data)`.
///
/// # Errors
/// Raises `WYRD_SDK_422_VERIFICATION_DATA_INVALID` naming the first refused
/// requirement with the data root's empty path, never the data, the
/// validator's message, or its location (which may hold a returned
/// dictionary key), and `WYRD_SPEC_400_VALIDATION` when `data_type` has no
/// `model_validate`.
fn decode_data(requirements: &Bound<'_, PyAny>, data_type: &Bound<'_, PyAny>) -> WyrdPyResult<()> {
    let validate = data_type
        .getattr("model_validate")
        .map_err(|_| invalid_argument("data_type", "it has no `model_validate`"))?;
    for requirement in requirements.try_iter()? {
        let requirement = requirement?;
        let requirement = requirement.cast::<PyDict>()?;
        let Some(data) = requirement.get_item("data")? else {
            continue;
        };
        let Ok(model) = validate.call1((data,)) else {
            let id: String = requirement
                .get_item("id")?
                .map_or(Ok(String::new()), |id| id.extract())?;
            return Err(WyrdError::SdkVerificationDataInvalid {
                message: format!("requirement `{id}` data does not match the requested type"),
                details: serde_json::json!({"requirement": id, "path": ""}),
            }
            .into());
        };
        requirement.set_item("data", model)?;
    }
    Ok(())
}

#[pymethods]
impl PyVerificationResult {
    /// Server-issued execution ID.
    #[getter]
    fn execution_id(&self) -> String {
        self.result.execution_id.to_string()
    }

    /// The caller's application Run, when there is one.
    #[getter]
    fn run_id(&self) -> Option<String> {
        self.result
            .run_id
            .as_ref()
            .map(|run| run.as_str().to_owned())
    }

    /// The exact Verifier executed.
    #[getter]
    fn verifier(&self) -> CardRefPy {
        CardRefPy(self.result.verifier.clone())
    }

    /// The exact subject judged.
    #[getter]
    fn subject(&self) -> CardRefPy {
        CardRefPy(self.result.subject.clone())
    }

    /// The deployment environment correlation tag the request supplied, or
    /// `None` when it supplied none.
    #[getter]
    fn deployment_environment(&self) -> Option<&str> {
        self.result.deployment_environment.as_deref()
    }

    /// The overall verdict: `passed`, `failed`, or `inconclusive`.
    ///
    /// # Errors
    /// Raises an internal error only if the wire enum stops serializing as a
    /// string.
    #[getter]
    fn verdict(&self) -> WyrdPyResult<String> {
        match serde_json::to_value(self.result.outcome.verdict)? {
            serde_json::Value::String(text) => Ok(text),
            other => Err(invalid_argument(
                "verdict",
                format!("unexpected wire value {other}"),
            )),
        }
    }

    /// Every requirement's judgment as its wire mapping, in plan order.
    ///
    /// # Errors
    /// Raises an internal error when the breakdown cannot be converted.
    #[getter]
    fn requirements(&self, py: Python<'_>) -> WyrdPyResult<Py<PyAny>> {
        if let Some(typed) = &self.typed {
            return Ok(typed.clone_ref(py));
        }
        Ok(json_to_pyobject(
            py,
            &serde_json::to_value(&self.result.outcome.requirements)?,
        )?)
    }
}

/// Register the verification classes on `wyrd._wyrd.verify`.
///
/// # Errors
/// Propagates the Python error from a failed `add_class` call, such as an
/// allocation failure or an incompatible existing class entry.
pub fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<PyFile>()?;
    module.add_class::<PyArtifactRef>()?;
    module.add_class::<PyRecorded>()?;
    module.add_class::<PyExecution>()?;
    module.add_class::<evidence::PyEvidence>()?;
    module.add_class::<PyVerificationResult>()?;
    definitions::register(module)
}
