//! Thin napi projection of Verifier inputs, submissions, execution
//! handles, approval decisions, and deferred evidence publication.
//!
//! Slot projection, file pinning, routing, retry keys, and polling stay in
//! `wyrd_client::verify`; this module only converts Node values into the
//! shared [`Inputs`] and carries handles and catalog errors back.

use std::time::Duration;

use napi::Env;
use napi::bindgen_prelude::{Buffer, PromiseRaw};
use napi_derive::napi;
use serde_json::{Value, json};
use wyrd_client::verify::{
    ApprovalDecision, ArtifactRef, Evidence, Execution, ExecutionPageQuery, File, Input, Inputs,
    PublicationName, PublicationSelector, Submission, TaskId,
};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{ApprovalId, ExecutionId};
use wyrd_spec::verification::feedback::{FindingFeedbackQuery, SaveFindingFeedbackRequest};

use crate::cards::parse_card_ref;
use crate::client::NativeWyrdClient;
use crate::{NativeLifecycleResult, NativeWyrdError};

/// A local file for a `media` slot, read only when the call pins it.
#[napi(object)]
pub struct NativeFileInput {
    /// A file on disk; exclusive with `bytes`.
    pub path: Option<String>,
    /// In-memory contents; exclusive with `path`.
    pub bytes: Option<Buffer>,
    /// Canonical format name, such as `pdf`; inferred when omitted.
    pub format: Option<String>,
    /// Display name sent with the declaration.
    pub filename: Option<String>,
}

/// One slot value: exactly one of `value_json`, `file`, or `artifact`.
#[napi(object)]
pub struct NativeVerifierInput {
    /// The Verifier input slot this value fills; absent for the one
    /// positional value of a single-slot Verifier.
    pub slot: Option<String>,
    /// A JSON value for a `json`, `trace`, or `samples` slot.
    pub value_json: Option<String>,
    /// A local file for a `media` slot.
    pub file: Option<NativeFileInput>,
    /// An exact Artifact Card reference, as text or JSON, for a `media` slot.
    pub artifact: Option<String>,
    /// The file inside `artifact`, when it holds several.
    pub artifact_path: Option<String>,
}

/// Convert Node slot values into the shared client's [`Inputs`]: one value
/// without a slot is [`Inputs::One`], which the shared client projects onto
/// the Verifier's only slot; otherwise every value names its slot.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` for a slot value that is not exactly
/// one kind, malformed JSON, a malformed Artifact reference, or a value
/// without a slot beside others, and `WYRD_VERIFICATION_400_INPUT_INVALID`
/// for an unknown file format or a file that is not exactly one of path and
/// bytes.
pub(crate) fn inputs(mut values: Vec<NativeVerifierInput>) -> Result<Inputs, WyrdError> {
    if let [NativeVerifierInput { slot: None, .. }] = values.as_slice() {
        let value = values.remove(0);
        return Ok(Inputs::One(input("input", value)?));
    }
    let mut named = Vec::with_capacity(values.len());
    for mut value in values {
        let Some(slot) = value.slot.take() else {
            return Err(WyrdError::Validation {
                message: "a positional input is passed alone".to_owned(),
                details: json!({ "field": "inputs" }),
            });
        };
        let input = input(&slot, value)?;
        named.push((slot, input));
    }
    Ok(Inputs::named(named))
}

/// Convert one Node value, labelled `slot` in refusals, into a shared
/// [`Input`].
///
/// # Errors
/// As [`inputs`], for this one value.
fn input(slot: &str, value: NativeVerifierInput) -> Result<Input, WyrdError> {
    Ok(match (value.value_json, value.file, value.artifact) {
        (Some(json), None, None) => {
            Input::Value(serde_json::from_str::<Value>(&json).map_err(|error| {
                WyrdError::Validation {
                    message: format!("input {slot} is not JSON: {error}"),
                    details: json!({ "field": "inputs", "slot": slot }),
                }
            })?)
        }
        (None, Some(file), None) => Input::File(file_input(slot, file)?),
        (None, None, Some(artifact)) => Input::Artifact(ArtifactRef::new(
            parse_card_ref(&artifact)?,
            value.artifact_path,
        )),
        _ => {
            return Err(WyrdError::Validation {
                message: format!("input {slot} must be exactly one value, File, or ArtifactRef"),
                details: json!({ "field": "inputs", "slot": slot }),
            });
        }
    })
}

/// Build one lazy shared [`File`] from its Node description.
///
/// # Errors
/// Returns `WYRD_VERIFICATION_400_INPUT_INVALID` for an unknown format or a
/// file that is not exactly one of path and bytes.
fn file_input(slot: &str, input: NativeFileInput) -> Result<File, WyrdError> {
    let invalid = |message: String| WyrdError::VerificationInputInvalid {
        message,
        details: json!({ "slot": slot }),
    };
    let mut file = match (input.path, input.bytes) {
        (Some(path), None) => File::path(path),
        (None, Some(bytes)) => File::bytes(bytes.to_vec()),
        _ => {
            return Err(invalid(
                "a File is exactly one of a path or bytes".to_owned(),
            ));
        }
    };
    if let Some(format) = input.format {
        file = file.with_format(
            serde_json::from_value(Value::String(format.clone()))
                .map_err(|_| invalid(format!("unknown file format {format:?}")))?,
        );
    }
    if let Some(filename) = input.filename {
        file = file.with_filename(filename);
    }
    Ok(file)
}

/// Closed result of `submit` or `connect`: Recorded when both fields are
/// absent, a queued execution handle, or a catalog error.
#[napi(object, object_from_js = false)]
pub struct NativeSubmission {
    /// The queued execution, for Run evidence.
    pub execution: Option<NativeExecution>,
    /// Catalog failure otherwise.
    pub error: Option<NativeWyrdError>,
}

impl NativeSubmission {
    /// Project one shared submission outcome onto the closed result.
    pub(crate) fn outcome(result: Result<Submission, WyrdError>) -> Self {
        match result {
            Ok(Submission::Recorded) => Self {
                execution: None,
                error: None,
            },
            Ok(Submission::Queued(execution)) => Self::queued(execution),
            Err(error) => Self {
                execution: None,
                error: Some(NativeWyrdError::from_wyrd(&error)),
            },
        }
    }

    /// The result carrying one execution handle.
    fn queued(execution: Execution) -> Self {
        Self {
            execution: Some(NativeExecution { execution }),
            error: None,
        }
    }
}

/// Node-facing handle of one queued Verifier execution.
#[napi]
pub struct NativeExecution {
    /// The shared handle owning the ID and client.
    execution: Execution,
}

#[napi]
impl NativeExecution {
    /// The server-issued execution ID.
    #[napi(getter)]
    pub fn id(&self) -> String {
        self.execution.id().to_string()
    }

    /// Reads the execution's status, terminal error, and visible result.
    ///
    /// # Errors
    /// Returns a napi error only when the state cannot be projected; read
    /// failures are returned in [`NativeLifecycleResult`].
    #[napi]
    pub fn status<'env>(
        &self,
        env: &'env Env,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let execution = self.execution.clone();
        crate::trace::spawn(env, async move {
            NativeLifecycleResult::outcome(execution.status().await)
        })
    }

    /// Reads what the completed execution ran: each requirement's authored
    /// check and provenance, every step, and the pinned evidence.
    ///
    /// # Errors
    /// Returns a napi error only when the details cannot be projected; read
    /// failures, including `WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND`, are
    /// returned in [`NativeLifecycleResult`].
    #[napi]
    pub fn details<'env>(
        &self,
        env: &'env Env,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let execution = self.execution.clone();
        crate::trace::spawn(env, async move {
            NativeLifecycleResult::outcome(execution.details().await)
        })
    }

    /// Polls until a result, the execution's terminal error, or `timeout_ms`.
    ///
    /// # Errors
    /// Returns a napi error only when the result cannot be projected; the
    /// terminal error, `WYRD_SDK_409_VERIFICATION_CANCELLED`, and
    /// `WYRD_SDK_504_VERIFICATION_WAIT_TIMEOUT` are returned in
    /// [`NativeLifecycleResult`].
    #[napi]
    pub fn wait<'env>(
        &self,
        env: &'env Env,
        timeout_ms: u32,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let execution = self.execution.clone();
        crate::trace::spawn(env, async move {
            NativeLifecycleResult::outcome(
                execution
                    .wait(Duration::from_millis(u64::from(timeout_ms)))
                    .await,
            )
        })
    }

    /// Reads one stable page of the execution's invocation attempts.
    ///
    /// # Errors
    /// Returns a napi error only when the page cannot be projected; a
    /// malformed `page_json` and read failures are returned in
    /// [`NativeLifecycleResult`].
    #[napi]
    pub fn invocations<'env>(
        &self,
        env: &'env Env,
        page_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let execution = self.execution.clone();
        crate::trace::spawn(env, async move {
            NativeLifecycleResult::outcome(match parsed::<ExecutionPageQuery>("page", &page_json) {
                Ok(page) => execution.invocations(&page).await,
                Err(error) => Err(error),
            })
        })
    }

    /// Reads one stable page of the execution's accepted publications.
    ///
    /// # Errors
    /// As [`Self::invocations`].
    #[napi]
    pub fn publications<'env>(
        &self,
        env: &'env Env,
        page_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let execution = self.execution.clone();
        crate::trace::spawn(env, async move {
            NativeLifecycleResult::outcome(match parsed::<ExecutionPageQuery>("page", &page_json) {
                Ok(page) => execution.publications(&page).await,
                Err(error) => Err(error),
            })
        })
    }

    /// Reads publication `name` of `step_id`'s exact producer attempt.
    ///
    /// # Errors
    /// Returns a napi error only when the publication cannot be projected; a
    /// malformed step, name, or selector and read failures are returned in
    /// [`NativeLifecycleResult`].
    #[napi]
    pub fn publication<'env>(
        &self,
        env: &'env Env,
        step_id: String,
        name: String,
        selector_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let execution = self.execution.clone();
        crate::trace::spawn(env, async move {
            NativeLifecycleResult::outcome(match selected(step_id, name, &selector_json) {
                Ok((step, name, selector)) => execution.publication(&step, &name, &selector).await,
                Err(error) => Err(error),
            })
        })
    }

    /// Plans the download of a file publication, or of one listed file of a
    /// directory publication.
    ///
    /// # Errors
    /// As [`Self::publication`].
    #[napi]
    pub fn download<'env>(
        &self,
        env: &'env Env,
        step_id: String,
        name: String,
        selector_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let execution = self.execution.clone();
        crate::trace::spawn(env, async move {
            NativeLifecycleResult::outcome(match selected(step_id, name, &selector_json) {
                Ok((step, name, selector)) => execution.download(&step, &name, &selector).await,
                Err(error) => Err(error),
            })
        })
    }

    /// Cancels the execution durably; a terminal execution keeps its status.
    ///
    /// # Errors
    /// Returns a napi error only when the response cannot be projected;
    /// refusals are returned in [`NativeLifecycleResult`].
    #[napi]
    pub fn cancel<'env>(
        &self,
        env: &'env Env,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let execution = self.execution.clone();
        crate::trace::spawn(env, async move {
            NativeLifecycleResult::outcome(execution.cancel().await)
        })
    }

    /// Approves or rejects the pending approval occurrence `approval_id`
    /// and resolves to its durable receipt; the same decision and reason
    /// replay it.
    ///
    /// # Errors
    /// Returns a napi error only when the receipt cannot be projected; an
    /// invalid ID or decision and every server refusal are returned in
    /// [`NativeLifecycleResult`].
    #[napi]
    pub fn decide<'env>(
        &self,
        env: &'env Env,
        approval_id: String,
        decision: String,
        reason: Option<String>,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let execution = self.execution.clone();
        let parsed = approval_id
            .parse::<ApprovalId>()
            .map_err(|error| WyrdError::Validation {
                message: format!("approval ID is invalid: {error}"),
                details: json!({ "field": "approval_id" }),
            })
            .and_then(|id| {
                Ok((
                    id,
                    parsed::<ApprovalDecision>("decision", &json!(decision).to_string())?,
                ))
            });
        crate::trace::spawn(env, async move {
            NativeLifecycleResult::outcome(match parsed {
                Ok((id, decision)) => execution.decide(id, decision, reason).await,
                Err(error) => Err(error),
            })
        })
    }

    /// Reads the caller's own assessment of one finding and one page of
    /// other authors'.
    ///
    /// # Errors
    /// Returns a napi error only when the page cannot be projected; a
    /// malformed `query_json` and every server refusal are returned in
    /// [`NativeLifecycleResult`].
    #[napi]
    pub fn finding_feedback<'env>(
        &self,
        env: &'env Env,
        query_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let execution = self.execution.clone();
        crate::trace::spawn(env, async move {
            NativeLifecycleResult::outcome(
                match parsed::<FindingFeedbackQuery>("query", &query_json) {
                    Ok(query) => execution.finding_feedback(&query).await,
                    Err(error) => Err(error),
                },
            )
        })
    }

    /// Saves the caller's own assessment of one finding and resolves to it
    /// as stored; the same assessment and note replay it.
    ///
    /// # Errors
    /// As [`Self::finding_feedback`].
    #[napi]
    pub fn save_finding_feedback<'env>(
        &self,
        env: &'env Env,
        request_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let execution = self.execution.clone();
        crate::trace::spawn(env, async move {
            NativeLifecycleResult::outcome(
                match parsed::<SaveFindingFeedbackRequest>("request", &request_json) {
                    Ok(request) => execution.save_finding_feedback(&request).await,
                    Err(error) => Err(error),
                },
            )
        })
    }
}

/// Parses the JSON `field` the TypeScript wrapper serialized.
///
/// # Errors
/// Returns [`WyrdError::Validation`] naming `field` when it does not parse.
fn parsed<T: serde::de::DeserializeOwned>(field: &str, json: &str) -> Result<T, WyrdError> {
    serde_json::from_str(json).map_err(|error| WyrdError::Validation {
        message: format!("{field} is invalid: {error}"),
        details: json!({ "field": field }),
    })
}

/// The step, name, and producer selector of one publication read.
///
/// # Errors
/// Returns [`WyrdError::Validation`] for a malformed step, name, or selector.
fn selected(
    step_id: String,
    name: String,
    selector_json: &str,
) -> Result<(TaskId, PublicationName, PublicationSelector), WyrdError> {
    Ok((
        TaskId::new(step_id)?,
        PublicationName::new(name)?,
        parsed("selector", selector_json)?,
    ))
}

#[napi]
impl NativeWyrdClient {
    /// Rebuilds the handle of execution `id` as this client's principal.
    ///
    /// # Errors
    /// Never returns a napi error; a malformed ID and a refused credential
    /// exchange are carried in the result.
    #[napi]
    pub fn connect_execution<'env>(
        &self,
        env: &'env Env,
        id: String,
    ) -> napi::Result<PromiseRaw<'env, NativeSubmission>> {
        let client = self.client.clone();
        crate::trace::spawn(env, async move {
            let connected = match id.parse::<ExecutionId>() {
                Ok(id) => Execution::connect_with(id, &client).await,
                Err(error) => Err(WyrdError::Validation {
                    message: format!("execution ID is invalid: {error}"),
                    details: json!({ "field": "id" }),
                }),
            };
            Ok(match connected {
                Ok(execution) => NativeSubmission::queued(execution),
                Err(error) => NativeSubmission::outcome(Err(error)),
            })
        })
    }
}

/// Node-facing deferred evidence publisher over the shared
/// [`Evidence`] handle; source resolution and upload stay in Rust.
#[napi]
pub struct NativeEvidence {
    /// Shared handle owning transport and authentication.
    evidence: Evidence,
}

/// Closed result of connecting one evidence publisher: the handle or a
/// catalog error.
#[napi(object, object_from_js = false)]
pub struct NativeEvidenceConnection {
    /// Connected handle when the connection succeeded.
    pub handle: Option<NativeEvidence>,
    /// Catalog failure otherwise.
    pub error: Option<NativeWyrdError>,
}

#[napi]
impl NativeWyrdClient {
    /// Connects one evidence publisher that calls the server as this client,
    /// as `Evidence::connect_with` does.
    ///
    /// # Errors
    /// Never returns a napi error; a refused or unreachable exchange is
    /// carried in the result.
    #[napi]
    pub fn evidence<'env>(
        &self,
        env: &'env Env,
    ) -> napi::Result<PromiseRaw<'env, NativeEvidenceConnection>> {
        let client = self.client.clone();
        crate::trace::spawn(env, async move {
            Ok(match Evidence::connect_with(&client).await {
                Ok(evidence) => NativeEvidenceConnection {
                    handle: Some(NativeEvidence { evidence }),
                    error: None,
                },
                Err(error) => NativeEvidenceConnection {
                    handle: None,
                    error: Some(NativeWyrdError::from_wyrd(&error)),
                },
            })
        })
    }
}

#[napi]
impl NativeEvidence {
    /// Publishes `value` as the deferred input `name`; an omitted
    /// `repository` or `commit` resolves as `wyrd_client::verify::source`
    /// does, from `WYRD_REPOSITORY` / `WYRD_COMMIT`, then the working
    /// directory's Git checkout.
    ///
    /// # Errors
    /// Returns a napi error only when the receipt cannot be projected; a
    /// malformed value, an unresolvable source, and a server refusal are
    /// carried in the result.
    #[napi]
    pub fn publish<'env>(
        &self,
        env: &'env Env,
        name: String,
        value: NativeVerifierInput,
        repository: Option<String>,
        commit: Option<String>,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let evidence = self.evidence.clone();
        let value = input(&name, value);
        crate::trace::spawn(env, async move {
            NativeLifecycleResult::outcome(match value {
                Ok(value) => {
                    evidence
                        .publish(&name, value, repository.as_deref(), commit.as_deref())
                        .await
                }
                Err(error) => Err(error),
            })
        })
    }
}
