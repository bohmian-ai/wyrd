//! Governed Batches lifecycle and batch input files.
//!
//! [`GatewayBatches`] runs every provider action as a governed Batches call
//! through [`GatewayInvocation::invoke`], so authorization, audit, admission,
//! and accounting apply. Tenant Postgres keeps what every replica must agree
//! on: each uploaded file pinned to the deployment holding it, and each batch
//! claimed under the digest of its canonical create request before the
//! provider is called, so a replayed creation never creates a second upstream
//! batch. Public ids are Wyrd's; provider ids never reach the caller.

use std::collections::BTreeMap;
use std::time::Duration;

use axum::body::{Body, Bytes};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::Utc;
use serde_json::value::to_raw_value;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wyrd_gateway::{
    BatchAction, BatchInput, IngressDialect, RequestJson, ResponseBody, UploadContent,
};
use wyrd_runtime::{Action, PermissionScope, Resource};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::GatewayAccess;
use wyrd_spec::error::WyrdError;
use wyrd_spec::gateway::openai::{GatewayFile, GatewayFileDeleted};
use wyrd_spec::gateway::{DeploymentAccess, GatewayContractError, GatewayOperation, ModelRef};
use wyrd_spec::ids::ProviderDeploymentName;
use wyrd_sql::TenantConn;
use wyrd_sql::queries::gateway::{
    claim_gateway_batch, delete_gateway_batch_file, gateway_batch_by_request,
    insert_gateway_batch_file, record_gateway_batch, release_gateway_batch,
};
use wyrd_sql::row_types::gateway::{GatewayBatchFileRow, GatewayBatchRow};

use super::invocation::{
    CallFailure, GatewayCallAttribution, GatewayCallRequest, GatewayCallResponse,
    GatewayInvocation, OPERATION, invalid_request,
};
use super::multipart::{FileSink, FormReader};
use super::service::{GatewayAdministration, internal, unavailable};
use super::snapshots::BatchPage;
use crate::state::GatewayState;
use wyrd_server_auth::Caller;
use wyrd_server_auth::errors::permission_deny_reason_to_wyrd;

/// Deadline of one Batches provider action.
const BATCH_CALL_TIMEOUT: Duration = Duration::from_mins(5);

/// Batches listed per page when the caller names no limit.
const DEFAULT_LIST_LIMIT: u32 = 20;

/// Largest page the caller may request.
const MAX_LIST_LIMIT: u32 = 100;

/// Answer of a Batches operation: the gateway's object, or the provider's
/// refusal or file content relayed unchanged.
#[derive(Debug)]
pub struct BatchAnswer {
    /// HTTP status.
    pub status: u16,
    /// JSON object or relayed provider bytes.
    pub body: ResponseBody,
}

impl BatchAnswer {
    /// Answers `200` with a gateway `object`.
    ///
    /// # Errors
    /// Returns `Internal` when the object cannot be serialized.
    fn object(object: &impl serde::Serialize) -> Result<Self, WyrdError> {
        Ok(Self {
            status: 200,
            body: ResponseBody::Json(to_raw_value(object).map_err(internal)?.into()),
        })
    }
}

impl From<GatewayCallResponse> for BatchAnswer {
    /// Relays a provider answer with its status.
    fn from(response: GatewayCallResponse) -> Self {
        Self {
            status: response.status,
            body: response.body,
        }
    }
}

/// The outcome of one batch creation's tracked claim-and-settle work.
///
/// [`GatewayBatches::claim_and_settle`] returns it to [`GatewayBatches::create`],
/// which answers a settled creation directly and turns a digest another
/// creation already holds into a refresh or a conflict.
enum BatchCreation {
    /// This creation claimed the digest and settled it with this answer.
    Settled(BatchAnswer),
    /// Another creation already holds the digest; carries its row when it is
    /// still readable.
    Held(Option<GatewayBatchRow>),
}

/// Public file id, which names an uploaded input file or a batch's output or
/// error file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileId {
    /// `file-<id>`: an uploaded batch input file.
    Uploaded(Uuid),
    /// `file-<batch>-output`: the output file of a batch.
    Output(Uuid),
    /// `file-<batch>-error`: the error file of a batch.
    Error(Uuid),
}

impl FileId {
    /// Parses a public file id; `None` for any id the gateway never issued.
    fn parse(raw: &str) -> Option<Self> {
        let rest = raw.strip_prefix("file-")?;
        if let Some(batch) = rest.strip_suffix("-output") {
            return simple(batch).map(Self::Output);
        }
        if let Some(batch) = rest.strip_suffix("-error") {
            return simple(batch).map(Self::Error);
        }
        simple(rest).map(Self::Uploaded)
    }
}

/// Parses `raw` as a UUID in its canonical simple form only.
fn simple(raw: &str) -> Option<Uuid> {
    Uuid::try_parse(raw)
        .ok()
        .filter(|id| id.simple().to_string() == raw)
}

/// Parses a public `batch_<id>` id.
fn batch_id(raw: &str) -> Option<Uuid> {
    simple(raw.strip_prefix("batch_")?)
}

/// Public id of an uploaded file.
fn public_file(file_id: Uuid) -> String {
    format!("file-{}", file_id.simple())
}

/// OpenAI file object of an uploaded batch input file.
fn file_object(row: &GatewayBatchFileRow) -> GatewayFile {
    GatewayFile {
        id: public_file(row.file_id),
        object: "file".to_owned(),
        bytes: row.size_bytes,
        created_at: row.created_at.timestamp(),
        filename: row.filename.clone(),
        purpose: "batch".to_owned(),
    }
}

/// Provider batch members stored beside `id`: the batch's identity and
/// lifecycle and the file ids later reads route on.
const STORED_MEMBERS: [&str; 5] = [
    "object",
    "status",
    "input_file_id",
    "output_file_id",
    "error_file_id",
];

/// The stored projection of provider batch `object` bound to `upstream`:
/// `id` as `upstream`, and each of [`STORED_MEMBERS`] the provider gave as a
/// string or null. Nothing else is persisted, so request counts, usage,
/// errors, metadata and provider extensions never reach storage; the table's
/// `CHECK` refuses any other shape.
fn stored(object: &Value, upstream: &str) -> Value {
    let mut stored = serde_json::Map::new();
    stored.insert("id".to_owned(), json!(upstream));
    for member in STORED_MEMBERS {
        if let Some(value) = object
            .get(member)
            .filter(|value| value.is_string() || value.is_null())
        {
            stored.insert(member.to_owned(), value.clone());
        }
    }
    Value::Object(stored)
}

/// Provider batch `object` of `row` with every id replaced by its public id.
fn public_batch(row: &GatewayBatchRow, object: &Value) -> Value {
    let mut object = object.clone();
    if let Some(members) = object.as_object_mut() {
        let batch = row.batch_id.simple();
        members.insert("id".to_owned(), json!(format!("batch_{batch}")));
        members.insert("input_file_id".to_owned(), json!(public_file(row.file_id)));
        for (member, suffix) in [("output_file_id", "output"), ("error_file_id", "error")] {
            if members.get(member).is_some_and(Value::is_string) {
                members.insert(member.to_owned(), json!(format!("file-{batch}-{suffix}")));
            }
        }
    }
    object
}

/// Deployment names and exact `<deployment>/<model>` addresses the caller's
/// scoped gateway invoke grants reach, and whether an `all` grant also
/// reaches every deployment not marked `granted`.
///
/// Only prunes the batch listing with the reach [`GatewayInvocation::decide`]
/// enforces: a model outside it can never pass the audited invoke decision,
/// which stays authoritative for the rest.
fn invocable(caller: &Caller) -> (Vec<String>, Vec<String>, bool) {
    let (mut deployments, mut models, mut all) = (Vec::new(), Vec::new(), false);
    for permission in caller
        .principal
        .effective_permissions
        .grants()
        .iter()
        .filter(|permission| {
            permission.resource.covers(&Resource::Gateway)
                && permission.action.covers(&Action::Invoke)
        })
    {
        match &permission.scope {
            PermissionScope::All => all = true,
            PermissionScope::Gateway(GatewayAccess::Deployment { deployment }) => {
                deployments.push(deployment.as_str().to_owned());
            }
            PermissionScope::Gateway(GatewayAccess::Model { deployment, model }) => {
                models.push(format!("{}/{}", deployment.as_str(), model.as_str()));
            }
            PermissionScope::Bifrost(_)
            | PermissionScope::Card(_)
            | PermissionScope::Destination(_)
            | PermissionScope::Connection(_)
            | PermissionScope::GithubConnection(_)
            | PermissionScope::Tool(_)
            | PermissionScope::Analytics(_) => {}
        }
    }
    (deployments, models, all)
}

/// Stable absence of a tenant file or batch.
fn missing(resource: &str, id: &str) -> WyrdError {
    WyrdError::GatewayResourceNotFound {
        message: format!("{resource} {id} not found in tenant"),
        details: json!({ "resource": resource, "name": id }),
    }
}

/// A provider success that is not the expected JSON object.
fn unexpected() -> WyrdError {
    WyrdError::GatewayUpstreamUnavailable {
        message: "the provider answered without the expected object".to_owned(),
        details: json!({}),
    }
}

/// Decodes a provider success body as JSON.
///
/// # Errors
/// Returns `GatewayUpstreamUnavailable` for a body that is not JSON.
fn provider_object(body: ResponseBody) -> Result<Value, WyrdError> {
    match body {
        ResponseBody::Json(raw) => serde_json::from_str(raw.get()).map_err(|_| unexpected()),
        ResponseBody::Media(_) | ResponseBody::Events(_) | ResponseBody::MediaStream { .. } => {
            Err(unexpected())
        }
    }
}

/// Model and deployment a stored row pins.
///
/// # Errors
/// Returns `Internal` when the stored names are invalid.
fn pinned(model: &str, deployment: &str) -> Result<(ModelRef, ProviderDeploymentName), WyrdError> {
    Ok((
        ModelRef::from_projection(model).map_err(internal)?,
        ProviderDeploymentName::new(deployment).map_err(internal)?,
    ))
}

/// Dependency-owning handle for governed Batches operations.
pub struct GatewayBatches<'a> {
    /// Server state carrying storage and the governed invocation pipeline.
    state: &'a GatewayState,
    /// Caller-requested attribution every provider action of this request
    /// carries, admitted like an invoke call's.
    context: Option<GatewayCallAttribution>,
}

impl<'a> GatewayBatches<'a> {
    /// Borrows Batches dependencies from server state for one request whose
    /// provider actions carry `context`.
    #[must_use]
    pub fn new(state: &'a GatewayState, context: Option<GatewayCallAttribution>) -> Self {
        Self { state, context }
    }

    /// Governed Batches call of `action` for the exact `model`, pinned to
    /// `deployment` when it continues provider state, attributed to this
    /// request's context.
    fn request(
        &self,
        model: ModelRef,
        deployment: Option<ProviderDeploymentName>,
        action: BatchAction,
        body: Value,
    ) -> GatewayCallRequest {
        GatewayCallRequest {
            operation: GatewayOperation::Batches,
            ingress: IngressDialect::OpenAi,
            model,
            fallback: None,
            body: RequestJson::from(body),
            media: None,
            batch: Some(action),
            deployment,
            stream: false,
            usage_bound: None,
            timeout: BATCH_CALL_TIMEOUT,
            prompt_provider: None,
            subject: self.context.clone(),
        }
    }

    /// Uploads one batch input file from a `multipart/form-data` body.
    ///
    /// The form carries `purpose=batch` and exactly one `file`, validated as
    /// batch JSONL before any provider work. The file uploads as a governed
    /// call for the model its lines name; the serving deployment is recorded
    /// with the file's size, SHA-256, and content type so every later action
    /// reaches it. An upload whose row cannot be stored leaves the provider
    /// file unreferenced.
    ///
    /// # Errors
    /// Returns `GatewayInvalidRequest` naming `body`, `purpose`, `file`, or the
    /// offending line member; every error of [`GatewayInvocation::invoke`];
    /// `GatewayUpstreamUnavailable` when the provider answers without a file
    /// id; and `ServiceUnavailable` when storage fails.
    pub async fn upload(
        &self,
        caller: &Caller,
        content_type: Option<&str>,
        bytes: Bytes,
    ) -> Result<BatchAnswer, WyrdError> {
        let limit = bytes.len();
        let (fields, mut files) = FormReader::new(Body::from(bytes), limit)
            .decode(content_type, FileSink::Memory)
            .await?;
        if fields.get("purpose").and_then(Value::as_str) != Some("batch") {
            return Err(invalid_request(GatewayContractError::new(
                "purpose",
                "must be batch",
            )));
        }
        let file = match (files.pop(), files.is_empty()) {
            (Some(file), true) if file.field == "file" => file,
            _ => {
                return Err(invalid_request(GatewayContractError::new(
                    "file",
                    "must be exactly one uploaded file",
                )));
            }
        };
        let UploadContent::Bytes(content) = &file.content else {
            return Err(invalid_request(GatewayContractError::new(
                "file",
                "must be decoded into memory",
            )));
        };
        let input = BatchInput::parse(content).map_err(invalid_request)?;
        let (model, endpoint) = (input.model.clone(), input.endpoint.clone());
        let action = BatchAction::UploadFile {
            filename: file.filename.clone(),
            input,
        };
        let response = self
            .call(
                caller,
                self.request(model, None, action, json!({ "purpose": "batch" })),
                &self.state.shutdown_token,
            )
            .await?;
        if response.status != 200 {
            return Ok(response.into());
        }
        let resolved = response.resolved.to_string();
        let deployment = response.deployment.clone().ok_or_else(unexpected)?;
        let object = provider_object(response.body)?;
        let upstream = object
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(unexpected)?;
        let row = GatewayBatchFileRow {
            file_id: Uuid::now_v7(),
            filename: file.filename,
            size_bytes: i64::try_from(content.len()).map_err(internal)?,
            sha256: STANDARD.encode(Sha256::digest(content)),
            content_type: file.content_type,
            endpoint,
            model: resolved,
            deployment: deployment.as_str().to_owned(),
            upstream_file_id: upstream.to_owned(),
            created_at: Utc::now(),
        };
        let mut conn = self.conn(caller.data_tenant_id).await?;
        let row = insert_gateway_batch_file(&mut conn, &row)
            .await
            .map_err(unavailable)?;
        conn.commit().await.map_err(unavailable)?;
        self.changed(caller.data_tenant_id);
        BatchAnswer::object(&file_object(&row))
    }

    /// Creates a batch from an OpenAI create request, at most once per
    /// canonical request.
    ///
    /// Invoke permission for the file's model is decided and audited before
    /// anything is claimed, so a denied caller claims nothing. The request's
    /// RFC 8785 canonical digest is then claimed in tenant Postgres before the
    /// provider is called. A replay of a created batch returns it refreshed; a
    /// replay while the first creation is pending is refused as a conflict.
    /// The creation or refresh call decides permission again against the
    /// snapshot that routes it. The claim and the creation run on the input
    /// file's deployment with the provider's file id, in tracked server work
    /// ([`Self::claim_and_settle`]) that settles the claim as [`Self::settle`]
    /// describes.
    ///
    /// # Cancellation
    /// Dropping this future cancels the creation call, which starts no
    /// successor attempt. The claim is committed only inside the tracked work,
    /// so it is never stranded: that work still releases it when no attempt
    /// began dispatch and keeps it pending when one did.
    ///
    /// # Errors
    /// Returns `GatewayInvalidRequest` for a missing `input_file_id` or an
    /// `endpoint` other than the file's, `GatewayResourceNotFound` for an
    /// unknown file, `GatewayResourceConflict` for a pending replay, the
    /// permission denial and every error of [`GatewayInvocation::invoke`],
    /// `GatewayUpstreamUnavailable` when the provider answers without a batch
    /// id, and `ServiceUnavailable` or `Internal` on storage failure.
    pub async fn create(&self, caller: &Caller, body: Value) -> Result<BatchAnswer, WyrdError> {
        let tenant = caller.data_tenant_id;
        let input = body
            .get("input_file_id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                invalid_request(GatewayContractError::new(
                    "input_file_id",
                    "must be a file id",
                ))
            })?
            .to_owned();
        let Some(FileId::Uploaded(file_id)) = FileId::parse(&input) else {
            return Err(missing("file", &input));
        };
        let file = self
            .file_row(tenant, file_id)
            .await?
            .ok_or_else(|| missing("file", &input))?;
        if body.get("endpoint").and_then(Value::as_str) != Some(file.endpoint.as_str()) {
            return Err(invalid_request(GatewayContractError::new(
                "endpoint",
                "must be the endpoint every input file request targets",
            )));
        }
        let digest = hex::encode(Sha256::digest(serde_jcs::to_vec(&body).map_err(internal)?));
        let (model, deployment) = pinned(&file.model, &file.deployment)?;
        let snapshot = GatewayAdministration::new(self.state)
            .snapshot(tenant)
            .await?;
        GatewayInvocation::new(self.state)
            .decide(caller, OPERATION, &model, &snapshot)
            .map_err(permission_deny_reason_to_wyrd)?;
        let claim = GatewayBatchRow {
            batch_id: Uuid::now_v7(),
            file_id,
            model: file.model,
            deployment: file.deployment,
            upstream_batch_id: None,
            batch: None,
        };
        let mut native = body;
        native["input_file_id"] = Value::String(file.upstream_file_id);
        let request = self.request(model, Some(deployment), BatchAction::CreateBatch, native);
        let cancel = self.state.shutdown_token.child_token();
        // Dropping this future cancels the call; the tracked task still
        // settles the claim from the call's dispatch evidence.
        let _cancel_on_drop = cancel.clone().drop_guard();
        let state = self.state.clone();
        let context = self.context.clone();
        let task_caller = caller.clone();
        let creation = self
            .state
            .gateway
            .tasks()
            .spawn(async move {
                Box::pin(GatewayBatches::new(&state, context).claim_and_settle(
                    &task_caller,
                    claim,
                    &digest,
                    request,
                    &cancel,
                ))
                .await
            })
            .await
            .map_err(unavailable)??;
        match creation {
            BatchCreation::Settled(answer) => Ok(answer),
            BatchCreation::Held(Some(row)) if row.upstream_batch_id.is_some() => {
                self.refresh(caller, row, BatchAction::RetrieveBatch).await
            }
            BatchCreation::Held(_) => Err(WyrdError::GatewayResourceConflict {
                message: "an identical batch creation is pending; vary metadata to create a distinct batch".to_owned(),
                details: json!({ "input_file_id": input }),
            }),
        }
    }

    /// Claims a batch creation's canonical request digest and, when this
    /// creation wins the claim, creates the batch and settles the claim.
    ///
    /// Runs on tracked server work so the claim commit and its settlement
    /// cannot be separated: a requester that leaves at any point, including
    /// mid-commit, leaves the claim to this work, which settles it as
    /// [`Self::settle`] describes. When another creation already holds the
    /// digest, nothing is claimed and the holder's row is returned for
    /// [`Self::create`] to answer from.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when the claim cannot be written, read, or
    /// committed, and every error of [`Self::settle`].
    async fn claim_and_settle(
        &self,
        caller: &Caller,
        claim: GatewayBatchRow,
        digest: &str,
        request: GatewayCallRequest,
        cancel: &CancellationToken,
    ) -> Result<BatchCreation, WyrdError> {
        let mut conn = self.conn(caller.data_tenant_id).await?;
        let claimed = claim_gateway_batch(&mut conn, &claim, digest)
            .await
            .map_err(unavailable)?;
        if !claimed {
            let holder = gateway_batch_by_request(&mut conn, digest)
                .await
                .map_err(unavailable)?;
            conn.commit().await.map_err(unavailable)?;
            return Ok(BatchCreation::Held(holder));
        }
        conn.commit().await.map_err(unavailable)?;
        self.changed(caller.data_tenant_id);
        self.settle(caller, claim, request, cancel)
            .await
            .map(BatchCreation::Settled)
    }

    /// Creates the claimed batch and settles its claim.
    ///
    /// Runs on tracked server work so the claim settles even after the
    /// requester leaves: `cancel` stops the call without a successor attempt,
    /// and the claim is released only when no provider can have created the
    /// batch (no attempt began dispatch, or the provider refused below `500`),
    /// kept pending when one may have, and recorded with the provider batch on
    /// success. Admission decides and audits invoke permission again against
    /// the snapshot that routes the call, so access replaced after
    /// [`Self::create`] decided is enforced before dispatch, and its denial
    /// releases the claim.
    ///
    /// # Errors
    /// Returns every error of [`GatewayInvocation::invoke`],
    /// `GatewayUpstreamUnavailable` when the provider answers without a batch
    /// id, and `ServiceUnavailable` or `Internal` on storage failure.
    async fn settle(
        &self,
        caller: &Caller,
        claim: GatewayBatchRow,
        request: GatewayCallRequest,
        cancel: &CancellationToken,
    ) -> Result<BatchAnswer, WyrdError> {
        let tenant = caller.data_tenant_id;
        let response = match self.call(caller, request, cancel).await {
            Ok(response) => response,
            Err(failure) => {
                if !failure.dispatched {
                    self.release(tenant, claim.batch_id).await?;
                }
                return Err(failure.error);
            }
        };
        if response.status != 200 {
            // A provider 5xx may still have created the batch, so the claim
            // stays pending and identical replays conflict.
            if response.status < 500 {
                self.release(tenant, claim.batch_id).await?;
            }
            return Ok(response.into());
        }
        let object = provider_object(response.body)?;
        let upstream = object
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(unexpected)?;
        self.record(tenant, claim.batch_id, upstream, &object)
            .await?;
        BatchAnswer::object(&public_batch(&claim, &object))
    }

    /// Reads a batch, refreshing its stored status from the provider.
    ///
    /// # Errors
    /// Returns `GatewayResourceNotFound` for an unknown or pending batch, and
    /// the errors of [`Self::refresh`].
    pub async fn retrieve(&self, caller: &Caller, id: &str) -> Result<BatchAnswer, WyrdError> {
        let row = self.created(caller.data_tenant_id, id).await?;
        self.refresh(caller, row, BatchAction::RetrieveBatch).await
    }

    /// Cancels a batch and stores the provider's resulting status.
    ///
    /// # Errors
    /// Returns `GatewayResourceNotFound` for an unknown or pending batch, and
    /// the errors of [`Self::refresh`].
    pub async fn cancel(&self, caller: &Caller, id: &str) -> Result<BatchAnswer, WyrdError> {
        let row = self.created(caller.data_tenant_id, id).await?;
        self.refresh(caller, row, BatchAction::CancelBatch).await
    }

    /// Lists created batches newest first with their last observed status.
    ///
    /// One tenant read returns at most `limit + 1` batches, newest first,
    /// pruned before the limit to models the caller's invoke grants can reach
    /// under the tenant snapshot, where an `all` grant reaches no `granted`
    /// deployment its scoped grants do not name; `has_more`
    /// reports that an eligible batch follows the page, and `after` is the
    /// last listed batch. Invoke permission is then decided and audited once
    /// per distinct returned model under `gateway.batches.list`, and batches
    /// of a denied model are omitted, so a page shrinks rather than scanning
    /// further when a decision denies what the grants reach.
    ///
    /// # Errors
    /// Returns `GatewayInvalidRequest` naming `limit` outside `1..=100` or an
    /// `after` that is not a batch id, and `ServiceUnavailable` or `Internal`
    /// on storage failure.
    pub async fn list(
        &self,
        caller: &Caller,
        after: Option<&str>,
        limit: Option<u32>,
    ) -> Result<BatchAnswer, WyrdError> {
        let limit = limit.unwrap_or(DEFAULT_LIST_LIMIT);
        if !(1..=MAX_LIST_LIMIT).contains(&limit) {
            return Err(invalid_request(GatewayContractError::new(
                "limit",
                "must be between 1 and 100",
            )));
        }
        let cursor = after
            .map(|raw| {
                batch_id(raw).ok_or_else(|| {
                    invalid_request(GatewayContractError::new("after", "must be a batch id"))
                })
            })
            .transpose()?;
        let snapshot = GatewayAdministration::new(self.state)
            .snapshot(caller.data_tenant_id)
            .await?;
        let (deployments, models, all) = invocable(caller);
        let granted = all.then(|| {
            snapshot
                .deployments
                .iter()
                .filter(|deployment| deployment.access == DeploymentAccess::Granted)
                .map(|deployment| deployment.name.as_str().to_owned())
                .collect::<Vec<_>>()
        });
        let page = BatchPage::new(cursor, i64::from(limit) + 1, deployments, models, granted);
        let rows = self
            .state
            .gateway
            .snapshots()
            .batch_page(self.state.postgres.wyrd(), caller.data_tenant_id, &page)
            .await?;
        let has_more = rows.len() > limit as usize;
        let invocation = GatewayInvocation::new(self.state);
        let mut verdicts: BTreeMap<&str, bool> = BTreeMap::new();
        let mut data = Vec::new();
        for row in rows.iter().take(limit as usize) {
            let visible = if let Some(visible) = verdicts.get(row.model.as_str()) {
                *visible
            } else {
                let model = ModelRef::from_projection(&row.model).map_err(internal)?;
                let visible = invocation
                    .decide(caller, "gateway.batches.list", &model, &snapshot)
                    .is_ok();
                verdicts.insert(&row.model, visible);
                visible
            };
            if let Some(object) = row.batch.as_ref().filter(|_| visible) {
                data.push(public_batch(row, object));
            }
        }
        let id = |object: Option<&Value>| object.map(|object| object["id"].clone());
        BatchAnswer::object(&json!({
            "object": "list",
            "first_id": id(data.first()),
            "last_id": id(data.last()),
            "has_more": has_more,
            "data": data,
        }))
    }

    /// Reads an uploaded file's stored metadata.
    ///
    /// Invoke permission for the file's model is decided and audited under
    /// `gateway.files.read`.
    ///
    /// # Errors
    /// Returns `GatewayResourceNotFound` for an unknown id or a batch output
    /// or error id, the permission denial, and `ServiceUnavailable` on storage
    /// failure.
    pub async fn file(&self, caller: &Caller, id: &str) -> Result<BatchAnswer, WyrdError> {
        let row = self.uploaded(caller.data_tenant_id, id).await?;
        let model = ModelRef::from_projection(&row.model).map_err(internal)?;
        let snapshot = GatewayAdministration::new(self.state)
            .snapshot(caller.data_tenant_id)
            .await?;
        GatewayInvocation::new(self.state)
            .decide(caller, "gateway.files.read", &model, &snapshot)
            .map_err(permission_deny_reason_to_wyrd)?;
        BatchAnswer::object(&file_object(&row))
    }

    /// Relays a file's content from the deployment holding it.
    ///
    /// An uploaded file's content is its provider copy with native models; a
    /// batch output or error id resolves through the batch's last observed
    /// provider object, so it exists once a read or cancel observed it. The
    /// content is bounded by the dispatch response limit.
    ///
    /// # Errors
    /// Returns `GatewayResourceNotFound` for an unknown id or a file not yet
    /// observed, and every error of [`GatewayInvocation::invoke`].
    pub async fn file_content(&self, caller: &Caller, id: &str) -> Result<BatchAnswer, WyrdError> {
        let tenant = caller.data_tenant_id;
        let (model, deployment, upstream) = match FileId::parse(id) {
            Some(FileId::Uploaded(_)) => {
                let row = self.uploaded(tenant, id).await?;
                (row.model, row.deployment, row.upstream_file_id)
            }
            Some(FileId::Output(batch) | FileId::Error(batch)) => {
                let member = if id.ends_with("-output") {
                    "output_file_id"
                } else {
                    "error_file_id"
                };
                let row = self
                    .batch_row(tenant, batch)
                    .await?
                    .ok_or_else(|| missing("file", id))?;
                let upstream = row
                    .batch
                    .as_ref()
                    .and_then(|object| object.get(member))
                    .and_then(Value::as_str)
                    .ok_or_else(|| missing("file", id))?
                    .to_owned();
                (row.model, row.deployment, upstream)
            }
            None => return Err(missing("file", id)),
        };
        let (model, deployment) = pinned(&model, &deployment)?;
        let response = self
            .call(
                caller,
                self.request(
                    model,
                    Some(deployment),
                    BatchAction::FileContent(upstream),
                    json!({}),
                ),
                &self.state.shutdown_token,
            )
            .await?;
        Ok(response.into())
    }

    /// Deletes an uploaded file from its deployment, then its stored row.
    ///
    /// A provider refusal is relayed and keeps the row. Batches created from
    /// the file keep their records.
    ///
    /// # Errors
    /// Returns `GatewayResourceNotFound` for an unknown id or a batch output
    /// or error id, every error of [`GatewayInvocation::invoke`], and
    /// `ServiceUnavailable` on storage failure.
    pub async fn delete_file(&self, caller: &Caller, id: &str) -> Result<BatchAnswer, WyrdError> {
        let tenant = caller.data_tenant_id;
        let row = self.uploaded(tenant, id).await?;
        let (model, deployment) = pinned(&row.model, &row.deployment)?;
        let response = self
            .call(
                caller,
                self.request(
                    model,
                    Some(deployment),
                    BatchAction::DeleteFile(row.upstream_file_id),
                    json!({}),
                ),
                &self.state.shutdown_token,
            )
            .await?;
        if response.status != 200 {
            return Ok(response.into());
        }
        let mut conn = self.conn(tenant).await?;
        delete_gateway_batch_file(&mut conn, row.file_id)
            .await
            .map_err(unavailable)?;
        conn.commit().await.map_err(unavailable)?;
        self.changed(tenant);
        BatchAnswer::object(&GatewayFileDeleted {
            id: id.to_owned(),
            object: "file".to_owned(),
            deleted: true,
        })
    }

    /// Runs `action` on a created batch `row` and stores the provider's
    /// resulting batch object; the invoke decision for the batch's model is
    /// taken and audited by the call's admission.
    ///
    /// # Errors
    /// Returns every error of [`GatewayInvocation::invoke`],
    /// `GatewayUpstreamUnavailable` for a success that is not JSON, and
    /// `ServiceUnavailable` or `Internal` on storage failure.
    async fn refresh(
        &self,
        caller: &Caller,
        row: GatewayBatchRow,
        action: fn(String) -> BatchAction,
    ) -> Result<BatchAnswer, WyrdError> {
        let upstream = row
            .upstream_batch_id
            .clone()
            .ok_or_else(|| internal("a refreshed batch has no provider id"))?;
        let (model, deployment) = pinned(&row.model, &row.deployment)?;
        let response = self
            .call(
                caller,
                self.request(model, Some(deployment), action(upstream.clone()), json!({})),
                &self.state.shutdown_token,
            )
            .await?;
        if response.status != 200 {
            return Ok(response.into());
        }
        let object = provider_object(response.body)?;
        self.record(caller.data_tenant_id, row.batch_id, &upstream, &object)
            .await?;
        BatchAnswer::object(&public_batch(&row, &object))
    }

    /// Runs one governed Batches `request` through [`GatewayInvocation::run`],
    /// which authorizes it against the snapshot that routes it, cancelling
    /// with `cancel`.
    ///
    /// # Errors
    /// Returns every error of [`GatewayInvocation::invoke`], with whether a
    /// provider may have received the request.
    async fn call(
        &self,
        caller: &Caller,
        request: GatewayCallRequest,
        cancel: &CancellationToken,
    ) -> Result<GatewayCallResponse, CallFailure> {
        GatewayInvocation::new(self.state)
            .run(caller, request, cancel)
            .await
    }

    /// Opens a tenant transaction.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when storage fails.
    async fn conn(&self, tenant: DataTenantId) -> Result<TenantConn<'a>, WyrdError> {
        self.state
            .postgres
            .tenant_conn(tenant)
            .await
            .map_err(unavailable)
    }

    /// Reads the uploaded file a public `id` names.
    ///
    /// # Errors
    /// Returns `GatewayResourceNotFound` for any other id and
    /// `ServiceUnavailable` when storage fails.
    async fn uploaded(
        &self,
        tenant: DataTenantId,
        id: &str,
    ) -> Result<GatewayBatchFileRow, WyrdError> {
        let Some(FileId::Uploaded(file_id)) = FileId::parse(id) else {
            return Err(missing("file", id));
        };
        self.file_row(tenant, file_id)
            .await?
            .ok_or_else(|| missing("file", id))
    }

    /// Reads the created batch a public `id` names.
    ///
    /// # Errors
    /// Returns `GatewayResourceNotFound` for an unknown or pending batch and
    /// `ServiceUnavailable` when storage fails.
    async fn created(&self, tenant: DataTenantId, id: &str) -> Result<GatewayBatchRow, WyrdError> {
        let batch = batch_id(id).ok_or_else(|| missing("batch", id))?;
        self.batch_row(tenant, batch)
            .await?
            .filter(|row| row.upstream_batch_id.is_some())
            .ok_or_else(|| missing("batch", id))
    }

    /// Reads one stored file row through the tenant's cached batch rows.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when storage fails.
    async fn file_row(
        &self,
        tenant: DataTenantId,
        file_id: Uuid,
    ) -> Result<Option<GatewayBatchFileRow>, WyrdError> {
        let snapshots = self.state.gateway.snapshots();
        snapshots
            .batch_file(self.state.postgres.wyrd(), tenant, file_id)
            .await
    }

    /// Reads one stored batch row, pending or created, through the tenant's
    /// cached batch rows.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when storage fails.
    async fn batch_row(
        &self,
        tenant: DataTenantId,
        batch_id: Uuid,
    ) -> Result<Option<GatewayBatchRow>, WyrdError> {
        let snapshots = self.state.gateway.snapshots();
        snapshots
            .batch(self.state.postgres.wyrd(), tenant, batch_id)
            .await
    }

    /// Drops this server's cached batch rows of `tenant` once one of its
    /// batch writes committed, before that write's notification arrives.
    fn changed(&self, tenant: DataTenantId) {
        self.state.gateway.snapshots().batches_changed(tenant);
    }

    /// Stores a batch's provider id and the [`stored`] projection of its
    /// latest provider object.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when storage fails and `Internal` when the
    /// batch is gone or bound to another provider id.
    async fn record(
        &self,
        tenant: DataTenantId,
        batch_id: Uuid,
        upstream: &str,
        object: &Value,
    ) -> Result<(), WyrdError> {
        let mut conn = self.conn(tenant).await?;
        let recorded =
            record_gateway_batch(&mut conn, batch_id, upstream, &stored(object, upstream))
                .await
                .map_err(unavailable)?;
        conn.commit().await.map_err(unavailable)?;
        self.changed(tenant);
        if recorded {
            Ok(())
        } else {
            Err(internal("a batch record does not match its provider id"))
        }
    }

    /// Releases a pending creation claim.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when storage fails.
    async fn release(&self, tenant: DataTenantId, batch_id: Uuid) -> Result<(), WyrdError> {
        let mut conn = self.conn(tenant).await?;
        release_gateway_batch(&mut conn, batch_id)
            .await
            .map_err(unavailable)?;
        conn.commit().await.map_err(unavailable)?;
        self.changed(tenant);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    //! Public batch and file id parsing, provider id replacement, and the
    //! stored batch projection.

    use serde_json::json;
    use uuid::Uuid;
    use wyrd_sql::row_types::gateway::GatewayBatchRow;

    use super::{FileId, batch_id, public_batch, stored};

    /// Public ids parse only in their issued simple form, and a provider batch
    /// object leaves with every id public.
    ///
    /// # Panics
    ///
    /// Panics when an id parses wrongly or a provider id survives.
    #[test]
    fn public_ids_parse_strictly_and_replace_provider_ids() {
        let id = Uuid::now_v7();
        let simple = id.simple();
        assert_eq!(
            FileId::parse(&format!("file-{simple}")),
            Some(FileId::Uploaded(id))
        );
        assert_eq!(
            FileId::parse(&format!("file-{simple}-output")),
            Some(FileId::Output(id))
        );
        assert_eq!(
            FileId::parse(&format!("file-{simple}-error")),
            Some(FileId::Error(id))
        );
        assert_eq!(
            FileId::parse(&format!("file-{id}")),
            None,
            "hyphenated ids were never issued"
        );
        assert_eq!(FileId::parse("file-abc"), None);
        assert_eq!(batch_id(&format!("batch_{simple}")), Some(id));
        assert_eq!(batch_id(&format!("file-{simple}")), None);
        let row = GatewayBatchRow {
            batch_id: id,
            file_id: id,
            model: "acme/m".to_owned(),
            deployment: "d".to_owned(),
            upstream_batch_id: Some("b-up".to_owned()),
            batch: None,
        };
        let public = public_batch(
            &row,
            &json!({"id": "b-up", "input_file_id": "f-up", "output_file_id": "o-up", "error_file_id": null, "status": "completed"}),
        );
        assert_eq!(
            public,
            json!({
                "id": format!("batch_{simple}"),
                "input_file_id": format!("file-{simple}"),
                "output_file_id": format!("file-{simple}-output"),
                "error_file_id": null,
                "status": "completed",
            })
        );
    }

    /// A provider batch is stored as its bound id and the five routing and
    /// lifecycle members it gave as strings or nulls; counts, usage,
    /// metadata, provider extensions and non-string values are dropped and a
    /// missing member stays absent.
    ///
    /// # Panics
    /// Panics when the projection keeps another member or loses one.
    #[test]
    fn gateway_cache_batch_projection() {
        let provider = json!({
            "id": "b-other",
            "object": "batch",
            "status": "completed",
            "input_file_id": "f-up",
            "output_file_id": "o-up",
            "error_file_id": null,
            "endpoint": "/v1/chat/completions",
            "request_counts": {"total": 2},
            "usage": {"total_tokens": 9},
            "metadata": {"team": "a"},
            "errors": {"data": []},
            "x_provider": "extension",
        });
        assert_eq!(
            stored(&provider, "b-up"),
            json!({
                "id": "b-up",
                "object": "batch",
                "status": "completed",
                "input_file_id": "f-up",
                "output_file_id": "o-up",
                "error_file_id": null,
            })
        );
        assert_eq!(
            stored(&json!({"status": 3, "object": "batch"}), "b-up"),
            json!({"id": "b-up", "object": "batch"}),
        );
    }
}
