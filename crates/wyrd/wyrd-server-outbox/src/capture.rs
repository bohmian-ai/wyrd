//! Persistence-facing gateway call capture record and Arrow/OTLP projection.
//!
//! Owns [`CallCapture`], [`GatewayCallContext`], [`PayloadObjects`],
//! [`CaptureDrop`], and [`object_path`] so [`crate::ScribeOutbox`] projects
//! gateway calls and attempt spans without depending on `wyrd-gateway` or the
//! gateway invocation owner.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::Write;
use std::sync::{Arc, LazyLock};

use arrow::array::{ArrayRef, AsArray as _, RecordBatch, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::json::ReaderBuilder;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bifrost_oracle::tables::DomainTable;
use bifrost_oracle::tables::gateway::{CallsTable, REQUEST_PAYLOAD, RESPONSE_PAYLOAD};
use bifrost_oracle::tables::signal::correlation_fields;
use chrono::{DateTime, Utc};
use futures_util::FutureExt as _;
use futures_util::future::Shared;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;
use wyrd_queue::variant::VariantColumnBuilder;
use wyrd_runtime::resources::ByteCharge;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Attribution;
use wyrd_spec::gateway::{
    GatewayAttemptSpanFieldsV1, GatewayCallId, GatewayCallOutcome, GatewayCallPayloadV1,
    GatewayOperation, GatewayPayloadObjectRefV1,
};
use wyrd_spec::ids::CardUid;
use wyrd_spec::storage::ObjectDetail;
use wyrd_spec::trace::TraceContext;
use wyrd_spec::vala::ids::RunId;
use wyrd_spec::vala::{
    DEPLOYMENT_ENVIRONMENT, RUN_ID, SUBJECT_CARD_UID, WORKLOAD_CARD_UID, WYRD_REQUEST_ID,
};
use wyrd_storage::recorded::CAPTURED_OBJECT_OWNER;
use wyrd_storage::tenant_path::{self, ValidatedPath};
use wyrd_storage::{StorageError, StorageHandle};
use wyrd_tonic::otlp::common::v1::any_value::Value as AnyValueKind;
use wyrd_tonic::otlp::common::v1::{AnyValue, InstrumentationScope, KeyValue};
use wyrd_tonic::otlp::resource::v1::Resource;
use wyrd_tonic::otlp::trace::v1::span::SpanKind;
use wyrd_tonic::otlp::trace::v1::status::StatusCode;
use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span, Status};

use crate::scribe_outbox::{Owner, ScribeTable, project_spans};

/// Service and instrumentation-scope name of published attempt spans.
const GATEWAY_SERVICE: &str = "wyrd.gateway";

/// Admitted Run, workload, subject Card, and deployment-environment context
/// attached to one gateway call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GatewayCallContext {
    /// UID of the exact Service release the call ran for; `None` for a
    /// rootless caller.
    pub workload_card_uid: Option<CardUid>,
    /// UID of the Card the call is attributed to; `None` when the
    /// originating request named no Card.
    pub subject_card_uid: Option<CardUid>,
    /// Application Run the call belongs to; `None` when the originating
    /// request carried no Run.
    pub run_id: Option<RunId>,
    /// Descriptive deployment environment of the originating request or
    /// accepted execution; `None` when unknown. It grants nothing.
    pub deployment_environment: Option<String>,
}

/// Why one call's capture was not staged; the call itself is unaffected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureDrop {
    /// A selected payload could not be encoded within the fixed ceiling, so it
    /// is dropped rather than persisted unreviewed.
    Payload,
    /// The projected record violated its public contract.
    Invalid,
    /// The record could not be assembled into its Arrow batch.
    Projection,
    /// Request-content resolution or object persistence did not finish by the
    /// call's deadline.
    Unavailable,
    /// A selected binary object could not be written to or verified in object
    /// storage, so the whole capture is dropped rather than referencing bytes
    /// that may not be retrievable.
    Storage,
    /// The row was shed by a full Scribe outbox, or staged after shutdown.
    Shed,
}

impl CaptureDrop {
    /// Closed metric label and diagnostic reason of this drop.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Payload => "payload",
            Self::Invalid => "invalid",
            Self::Projection => "projection",
            Self::Unavailable => "unavailable",
            Self::Storage => "storage",
            Self::Shed => "shed",
        }
    }
}

/// Tenant-scoped storage key of the object named by `digest`, or `None` when
/// the digest is not the canonical `sha256:` form.
#[must_use]
pub fn object_path(tenant: DataTenantId, digest: &str) -> Option<ValidatedPath> {
    let hex = digest.strip_prefix("sha256:")?;
    if hex.len() != 64
        || !hex
            .chars()
            .all(|character| character.is_ascii_hexdigit() && !character.is_uppercase())
    {
        return None;
    }
    let full = tenant_path::build(
        tenant,
        &CAPTURED_OBJECT_OWNER.to_string(),
        &format!("gateway/payload-objects/{hex}"),
    );
    tenant_path::validate(&full, tenant).ok()
}

/// Bytes of every selected binary object one capture must persist, keyed by
/// the typed reference that stands in for them.
#[derive(Default)]
pub struct PayloadObjects {
    /// Exact bytes behind each reference.
    objects: BTreeMap<GatewayPayloadObjectRefV1, Vec<u8>>,
}

impl std::fmt::Debug for PayloadObjects {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PayloadObjects")
            .field("objects", &self.objects.len())
            .finish()
    }
}

impl PayloadObjects {
    /// Total length of every object held.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.objects.values().map(Vec::len).sum()
    }

    /// Records `bytes` under their canonical digest and returns the reference
    /// that replaces them in the captured payload.
    pub fn reference(&mut self, content_type: &str, bytes: Vec<u8>) -> Value {
        let reference = GatewayPayloadObjectRefV1 {
            digest: format!("sha256:{}", hex::encode(Sha256::digest(&bytes))),
            content_type: content_type.to_owned(),
            size_bytes: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
        };
        let projection = json!({
            "digest": reference.digest,
            "content_type": reference.content_type,
            "size_bytes": reference.size_bytes,
        });
        self.objects.insert(reference, bytes);
        projection
    }

    /// The sorted, duplicate-free references the row publishes.
    #[must_use]
    pub fn refs(&self) -> Vec<GatewayPayloadObjectRefV1> {
        self.objects.keys().cloned().collect()
    }

    /// Persists and verifies every held object under `tenant` via `storage`.
    ///
    /// # Errors
    ///
    /// Returns [`CaptureDrop::Storage`] when a key cannot be derived or any
    /// read, write, or verification fails.
    pub async fn persist(
        &self,
        storage: &StorageHandle,
        tenant: DataTenantId,
        call_id: &GatewayCallId,
        attribution: Attribution,
    ) -> Result<(), CaptureDrop> {
        for (reference, bytes) in &self.objects {
            let path = object_path(tenant, &reference.digest).ok_or(CaptureDrop::Storage)?;
            match storage.get_object(&path).await {
                Ok(stored) if stored == *bytes => continue,
                Err(StorageError::ObjectNotFound { .. }) => {}
                Ok(_) | Err(_) => return Err(CaptureDrop::Storage),
            }
            let sha256 = reference
                .digest
                .strip_prefix("sha256:")
                .and_then(|digest| hex::decode(digest).ok())
                .map(|digest| STANDARD.encode(digest))
                .ok_or(CaptureDrop::Storage)?;
            let detail = ObjectDetail {
                attribution: Some(attribution),
                sha256: Some(sha256),
                content_type: Some(reference.content_type.clone()),
                intake_id: Some(format!("{}/{}", call_id.as_uuid(), reference.digest)),
                ..ObjectDetail::default()
            };
            storage
                .put_object(&path, bytes.clone(), detail)
                .await
                .map_err(|_| CaptureDrop::Storage)?;
            let stored = storage
                .get_object(&path)
                .await
                .map_err(|_| CaptureDrop::Storage)?;
            if stored != *bytes {
                return Err(CaptureDrop::Storage);
            }
        }
        Ok(())
    }
}

/// A staged record's objects, stored by its producer after the outbox admitted
/// the record.
///
/// Dropping it unstored, on failure, cancellation or a shed record, leaves the
/// objects out of the row.
#[derive(Debug)]
pub struct DeferredObjects {
    /// The bytes to store.
    objects: PayloadObjects,
    /// Tenant the record belongs to.
    tenant: DataTenantId,
    /// The call whose content the objects are.
    call_id: GatewayCallId,
    /// The pair the objects are inventoried under.
    attribution: Attribution,
    /// Tells the staged record its objects are stored.
    stored: oneshot::Sender<()>,
}

impl DeferredObjects {
    /// Writes and verifies every object through `storage`, then lets the
    /// staged row reference them.
    ///
    /// # Errors
    ///
    /// Returns [`CaptureDrop::Storage`] when any object cannot be stored or
    /// verified; the row is then recorded without its payload.
    pub async fn persist(self, storage: &StorageHandle) -> Result<(), CaptureDrop> {
        self.objects
            .persist(storage, self.tenant, &self.call_id, self.attribution)
            .await?;
        // The record is gone only when the outbox already lost it.
        let _ = self.stored.send(());
        Ok(())
    }
}

/// What a staged record knows of its [`DeferredObjects`].
#[derive(Debug)]
pub struct AwaitedObjects {
    /// Bytes the objects hold, accounted until the record is written.
    bytes: usize,
    /// Resolves once the objects are stored, or failed when they never will
    /// be.
    stored: Shared<oneshot::Receiver<()>>,
}

/// One call's validated analytical record: its row and attempt spans.
#[derive(Debug)]
pub struct CallCapture {
    /// Tenant the record belongs to.
    pub tenant: DataTenantId,
    /// Operation, which names the GenAI spans.
    pub operation: GatewayOperation,
    /// The `bifrost.gateway.calls` row's scalar fields; both payload texts
    /// stay `None` because [`Self::request`] and [`Self::response`] hold them
    /// encoded.
    pub payload: GatewayCallPayloadV1,
    /// The selected request payload encoded as a one-row Variant column.
    pub request: Option<ArrayRef>,
    /// The selected response payload encoded as a one-row Variant column.
    pub response: Option<ArrayRef>,
    /// Bytes of every object the row references, until
    /// [`Self::defer_objects`] hands them over.
    pub objects: PayloadObjects,
    /// The objects the row waits for before it is delivered; `None` when it
    /// references none.
    pub awaited: Option<AwaitedObjects>,
    /// Why the selected payload was left out of a row still recorded.
    pub payload_drop: Option<CaptureDrop>,
    /// One span's admitted-adapter provider and fields per attempt, in
    /// ordinal order.
    pub spans: Vec<(&'static str, GatewayAttemptSpanFieldsV1)>,
    /// Subject and actor pair both batches are stamped with.
    pub attribution: Attribution,
    /// Authorized Run and Card the row is correlated to.
    pub subject: Option<GatewayCallContext>,
    /// Context of the `gateway.call` span the attempt spans are children of,
    /// when the call continued a caller's trace.
    pub trace: Option<TraceContext>,
    /// The charge of the captured content this record still carries, handed
    /// to the outbox with the record once it is staged.
    pub custody: Option<ByteCharge>,
}

/// Byte counter implementing [`std::io::Write`] for measuring serialized JSON
/// size without allocating.
struct ByteCounter(usize);

impl Write for ByteCounter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Snake-case wire name of `operation`.
#[must_use]
pub const fn operation_name(operation: GatewayOperation) -> &'static str {
    match operation {
        GatewayOperation::ChatCompletions => "chat_completions",
        GatewayOperation::Responses => "responses",
        GatewayOperation::Embeddings => "embeddings",
        GatewayOperation::Images => "images",
        GatewayOperation::Audio => "audio",
        GatewayOperation::Batches => "batches",
        GatewayOperation::SystemOne => "system_one",
        GatewayOperation::Decisions => "decisions",
    }
}

/// OpenTelemetry `gen_ai.operation.name` of `operation`.
const fn gen_ai_operation(operation: GatewayOperation) -> &'static str {
    match operation {
        GatewayOperation::ChatCompletions | GatewayOperation::Responses => "chat",
        other => operation_name(other),
    }
}

impl CallCapture {
    /// The call's request correlation ID, which its audit decision carries
    /// too, so the Scribe outbox writes both in one lane.
    #[must_use]
    pub fn request_id(&self) -> &str {
        self.payload.request_id.as_str()
    }

    /// Bytes of captured content this capture holds: both encoded payloads
    /// and every referenced object, which the Scribe outbox accounts against
    /// its byte limit.
    #[must_use]
    pub fn content_bytes(&self) -> usize {
        let awaited = self.awaited.as_ref().map_or(0, |objects| objects.bytes);
        self.payload_bytes() + self.objects.bytes() + awaited
    }

    /// Encoded bytes of both selected payloads.
    fn payload_bytes(&self) -> usize {
        [&self.request, &self.response]
            .into_iter()
            .flatten()
            .map(|column| {
                let storage = column.as_struct();
                (0..storage.num_columns())
                    .map(|child| storage.column(child).as_binary::<i32>().values().len())
                    .sum::<usize>()
            })
            .sum::<usize>()
    }

    /// Upper estimate of the sliced Arrow bytes this capture's call row holds.
    #[must_use]
    pub fn row_bytes(&self) -> usize {
        let mut scalars = ByteCounter(0);
        let _ = serde_json::to_writer(&mut scalars, &self.payload);
        let correlation = self.subject.as_ref().map_or(0, |context| {
            [
                context.workload_card_uid.as_ref().map(CardUid::as_str),
                context.subject_card_uid.as_ref().map(CardUid::as_str),
                context.run_id.as_ref().map(RunId::as_str),
                context.deployment_environment.as_deref(),
            ]
            .into_iter()
            .map(|value| value.map_or(0, str::len))
            .sum()
        });
        self.payload_bytes() + scalars.0 + correlation + 4 * size_of::<i32>()
    }

    /// Takes the objects out for the producer to store once the record is
    /// staged, or `None` when the row references none. The record is not
    /// delivered until they are stored or given up.
    pub fn defer_objects(&mut self) -> Option<DeferredObjects> {
        let objects = std::mem::take(&mut self.objects);
        if objects.objects.is_empty() {
            return None;
        }
        let (stored, settled) = oneshot::channel();
        self.awaited = Some(AwaitedObjects {
            bytes: objects.bytes(),
            stored: settled.shared(),
        });
        Some(DeferredObjects {
            objects,
            tenant: self.tenant,
            call_id: self.payload.call_id,
            attribution: self.attribution,
            stored,
        })
    }

    /// Resolves once every awaited object is stored or given up, or `None`
    /// when the record awaits none.
    #[must_use]
    pub fn objects_settled(&self) -> Option<Shared<oneshot::Receiver<()>>> {
        self.awaited.as_ref().map(|objects| objects.stored.clone())
    }

    /// Whether the row must leave its payload out because an awaited object
    /// is not known to be stored.
    fn objects_lost(&self) -> bool {
        self.awaited
            .as_ref()
            .is_some_and(|objects| !matches!(objects.stored.peek(), Some(Ok(()))))
    }

    /// Builds one `bifrost.gateway.calls` batch holding one row per capture.
    ///
    /// A capture whose awaited objects were not stored keeps its metadata,
    /// with both payload columns and every object reference left out.
    ///
    /// # Errors
    ///
    /// Returns [`CaptureDrop::Projection`] when Arrow cannot decode the rows
    /// or join the payload columns.
    pub fn calls_batch(captures: &[&Self]) -> Result<RecordBatch, CaptureDrop> {
        let (schema, scalars) = &*CALLS_SCHEMAS;
        let mut decoder = ReaderBuilder::new(Arc::clone(scalars))
            .with_batch_size(captures.len().max(1))
            .build_decoder()
            .map_err(|_| CaptureDrop::Projection)?;
        let payloads = captures
            .iter()
            .map(|capture| {
                let mut payload = Cow::Borrowed(&capture.payload);
                if capture.objects_lost() {
                    payload.to_mut().payload_object_refs.clear();
                }
                payload
            })
            .collect::<Vec<_>>();
        decoder
            .serialize(&payloads)
            .map_err(|_| CaptureDrop::Projection)?;
        let decoded = decoder
            .flush()
            .ok()
            .flatten()
            .ok_or(CaptureDrop::Projection)?;
        let subject = |pick: fn(&GatewayCallContext) -> Option<&str>| -> ArrayRef {
            Arc::new(StringArray::from_iter(
                captures
                    .iter()
                    .map(|capture| capture.subject.as_ref().and_then(pick)),
            ))
        };
        let payload = |pick: fn(&Self) -> Option<&ArrayRef>| {
            let rows = captures
                .iter()
                .map(|capture| {
                    pick(capture)
                        .filter(|_| !capture.objects_lost())
                        .unwrap_or(&NULL_PAYLOAD)
                        .as_ref()
                })
                .collect::<Vec<_>>();
            arrow::compute::concat(&rows).map_err(|_| CaptureDrop::Projection)
        };
        let columns = schema
            .fields()
            .iter()
            .map(|field| match field.name().as_str() {
                REQUEST_PAYLOAD => payload(|capture| capture.request.as_ref()),
                RESPONSE_PAYLOAD => payload(|capture| capture.response.as_ref()),
                WORKLOAD_CARD_UID => Ok(subject(|context| {
                    context.workload_card_uid.as_ref().map(CardUid::as_str)
                })),
                SUBJECT_CARD_UID => Ok(subject(|context| {
                    context.subject_card_uid.as_ref().map(CardUid::as_str)
                })),
                RUN_ID => Ok(subject(|context| {
                    context.run_id.as_ref().map(RunId::as_str)
                })),
                DEPLOYMENT_ENVIRONMENT => {
                    Ok(subject(|context| context.deployment_environment.as_deref()))
                }
                name => decoded
                    .column_by_name(name)
                    .cloned()
                    .ok_or(CaptureDrop::Projection),
            })
            .collect::<Result<Vec<_>, _>>()?;
        RecordBatch::try_new(Arc::clone(schema), columns).map_err(|_| CaptureDrop::Projection)
    }

    /// The OTLP attempt spans [`Self::spans_batch`] projects.
    ///
    /// # Errors
    ///
    /// Returns [`CaptureDrop::Projection`] when the parent context or a
    /// span's fields cannot be encoded.
    /// Projects attempt spans into OTLP [`Span`] records.
    ///
    /// # Errors
    /// Returns [`CaptureDrop::Projection`] when span timestamps or metadata cannot project.
    pub fn otlp_spans(&self) -> Result<Vec<Span>, CaptureDrop> {
        let call_id = *self.payload.call_id.as_uuid().as_bytes();
        let parent = self.trace.as_ref().map(parent_ids).transpose()?;
        let operation = gen_ai_operation(self.operation);
        self.spans
            .iter()
            .map(|(provider, fields)| {
                let mut span = otlp_span(&call_id, operation, provider, fields)?;
                if let Some((trace_id, span_id, state)) = &parent {
                    span.trace_id = trace_id.to_vec();
                    span.parent_span_id = span_id.to_vec();
                    span.trace_state.clone_from(state);
                }
                Ok(span)
            })
            .collect()
    }

    /// Builds one canonical `bifrost.traces.spans` batch of every capture's
    /// attempt spans, capture by capture in ordinal order, in one projection.
    ///
    /// # Errors
    ///
    /// Returns [`CaptureDrop::Projection`] when the canonical projection fails
    /// or rejects any span.
    pub fn spans_batch(captures: &[&Self]) -> Result<Option<RecordBatch>, CaptureDrop> {
        let mut spans = Vec::new();
        let mut attempts = Vec::new();
        for capture in captures {
            let projected = capture.otlp_spans()?;
            attempts.extend(std::iter::repeat_n(*capture, projected.len()));
            spans.extend(projected);
        }
        if spans.is_empty() {
            return Ok(None);
        }
        let resource = ResourceSpans {
            resource: Some(Resource {
                attributes: vec![attribute(
                    "service.name",
                    AnyValueKind::StringValue(GATEWAY_SERVICE.to_owned()),
                )],
                ..Default::default()
            }),
            scope_spans: vec![ScopeSpans {
                scope: Some(InstrumentationScope {
                    name: GATEWAY_SERVICE.to_owned(),
                    ..Default::default()
                }),
                spans,
                ..Default::default()
            }],
            ..Default::default()
        };
        let projected = project_spans(&resource).ok_or(CaptureDrop::Projection)?;
        let context = |pick: fn(&GatewayCallContext) -> Option<&str>| -> ArrayRef {
            Arc::new(StringArray::from_iter(
                attempts
                    .iter()
                    .map(|capture| capture.subject.as_ref().and_then(pick)),
            ))
        };
        let schema = projected.schema();
        let mut fields = schema.fields().to_vec();
        let mut columns = projected.columns().to_vec();
        for (name, column) in [
            (
                DEPLOYMENT_ENVIRONMENT,
                context(|context| context.deployment_environment.as_deref()),
            ),
            (
                SUBJECT_CARD_UID,
                context(|context| context.subject_card_uid.as_ref().map(CardUid::as_str)),
            ),
            (
                RUN_ID,
                context(|context| context.run_id.as_ref().map(RunId::as_str)),
            ),
        ] {
            let index = schema.index_of(name).map_err(|_| CaptureDrop::Projection)?;
            columns[index] = column;
        }
        fields.push(Arc::new(Field::new(
            WORKLOAD_CARD_UID,
            DataType::Utf8,
            true,
        )));
        columns.push(context(|context| {
            context.workload_card_uid.as_ref().map(CardUid::as_str)
        }));
        fields.push(Arc::new(Field::new(WYRD_REQUEST_ID, DataType::Utf8, false)));
        columns.push(Arc::new(StringArray::from_iter_values(
            attempts.iter().map(|capture| capture.request_id()),
        )));
        RecordBatch::try_new(Arc::new(Schema::new(fields)), columns)
            .map(Some)
            .map_err(|_| CaptureDrop::Projection)
    }

    /// Projects the captures of `group`, each with its slice position, into
    /// one row batch and one span batch.
    ///
    /// # Errors
    ///
    /// Returns the drop of [`Self::calls_batch`] or [`Self::spans_batch`].
    pub fn project(
        group: &[(usize, &Self)],
    ) -> Result<Vec<(ScribeTable, RecordBatch, Vec<Owner>)>, CaptureDrop> {
        let captures = group
            .iter()
            .map(|(_, capture)| *capture)
            .collect::<Vec<_>>();
        let mut projected = vec![(
            ScribeTable::Calls,
            Self::calls_batch(&captures)?,
            group
                .iter()
                .map(|(index, capture)| (*index, capture.attribution))
                .collect(),
        )];
        if let Some(spans) = Self::spans_batch(&captures)? {
            let owners = group
                .iter()
                .flat_map(|(index, capture)| {
                    std::iter::repeat_n((*index, capture.attribution), capture.spans.len())
                })
                .collect();
            projected.push((ScribeTable::Spans, spans, owners));
        }
        Ok(projected)
    }

    /// Takes the charge of the content this record carries.
    pub const fn take_custody(&mut self) -> Option<ByteCharge> {
        self.custody.take()
    }

    /// Why the selected payload was left out of this still-recorded row.
    #[must_use]
    pub const fn payload_drop(&self) -> Option<CaptureDrop> {
        self.payload_drop
    }

    /// Leaves both payload columns and every object reference out of the
    /// row for `drop`, keeping its non-content metadata.
    pub fn drop_payload(&mut self, drop: CaptureDrop) {
        self.request = None;
        self.response = None;
        self.objects = PayloadObjects::default();
        self.payload.payload_object_refs.clear();
        self.custody = None;
        self.payload_drop.get_or_insert(drop);
    }
}

/// The `bifrost.gateway.calls` row schema with its correlation inputs, and the
/// same schema without the two payload columns.
static CALLS_SCHEMAS: LazyLock<(Arc<Schema>, Arc<Schema>)> = LazyLock::new(|| {
    let mut fields = CallsTable::arrow_fields();
    fields.push(Field::new(WORKLOAD_CARD_UID, DataType::Utf8, true));
    fields.extend(correlation_fields());
    let scalars = fields
        .iter()
        .filter(|field| !is_payload_column(field.name()))
        .cloned()
        .collect::<Vec<_>>();
    (
        Arc::new(Schema::new(fields)),
        Arc::new(Schema::new(scalars)),
    )
});

/// The canonical one-row null payload column.
static NULL_PAYLOAD: LazyLock<ArrayRef> = LazyLock::new(|| {
    let mut column = VariantColumnBuilder::with_capacity(1);
    column.append_null();
    column.finish()
});

/// Whether `name` is one of the two Variant payload columns of `bifrost.gateway.calls`.
fn is_payload_column(name: &str) -> bool {
    name == REQUEST_PAYLOAD || name == RESPONSE_PAYLOAD
}

/// The parent's trace id, span id, and trace state as OTLP bytes.
fn parent_ids(trace: &TraceContext) -> Result<([u8; 16], [u8; 8], String), CaptureDrop> {
    let trace_id =
        u128::from_str_radix(&trace.trace_id, 16).map_err(|_| CaptureDrop::Projection)?;
    let span_id = u64::from_str_radix(&trace.span_id, 16).map_err(|_| CaptureDrop::Projection)?;
    Ok((
        trace_id.to_be_bytes(),
        span_id.to_be_bytes(),
        trace.trace_state.clone(),
    ))
}

/// One OTLP client span carrying `fields`.
fn otlp_span(
    call_id: &[u8; 16],
    operation: &str,
    provider: &str,
    fields: &GatewayAttemptSpanFieldsV1,
) -> Result<Span, CaptureDrop> {
    let Value::Object(members) =
        serde_json::to_value(fields).map_err(|_| CaptureDrop::Projection)?
    else {
        return Err(CaptureDrop::Projection);
    };
    let mut attributes = BTreeMap::new();
    for (key, member) in members {
        let value = match member {
            Value::Null => continue,
            Value::String(text) => AnyValueKind::StringValue(text),
            Value::Number(number) => match number.as_i64() {
                Some(integer) => AnyValueKind::IntValue(integer),
                None => AnyValueKind::StringValue(number.to_string()),
            },
            Value::Bool(flag) => AnyValueKind::BoolValue(flag),
            nested @ (Value::Array(_) | Value::Object(_)) => AnyValueKind::StringValue(
                serde_jcs::to_string(&nested).map_err(|_| CaptureDrop::Projection)?,
            ),
        };
        attributes.insert(key, value);
    }
    for (key, value) in [
        ("gen_ai.operation.name", operation),
        ("gen_ai.provider.name", provider),
        ("gen_ai.request.model", fields.model.model.as_str()),
    ] {
        attributes.insert(key.to_owned(), AnyValueKind::StringValue(value.to_owned()));
    }
    let nanos = |time: DateTime<Utc>| {
        time.timestamp_nanos_opt()
            .and_then(|nanos| u64::try_from(nanos).ok())
            .unwrap_or_default()
    };
    let mut low = [0; 8];
    low.copy_from_slice(&call_id[8..]);
    Ok(Span {
        trace_id: call_id.to_vec(),
        span_id: (u64::from_be_bytes(low) ^ u64::from(fields.attempt_ordinal.get()))
            .to_be_bytes()
            .to_vec(),
        name: operation.to_owned(),
        kind: SpanKind::Client as i32,
        start_time_unix_nano: nanos(fields.started_at),
        end_time_unix_nano: nanos(fields.terminal_at),
        attributes: attributes
            .into_iter()
            .map(|(key, value)| attribute(&key, value))
            .collect(),
        status: Some(Status {
            code: if fields.outcome == GatewayCallOutcome::Succeeded {
                StatusCode::Ok
            } else {
                StatusCode::Error
            } as i32,
            ..Default::default()
        }),
        ..Default::default()
    })
}

/// One OTLP attribute.
fn attribute(key: &str, value: AnyValueKind) -> KeyValue {
    KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue { value: Some(value) }),
    }
}
