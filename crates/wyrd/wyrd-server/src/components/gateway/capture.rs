//! Opt-in analytical capture of terminal gateway calls into Bifrost.
//!
//! After a call's accounting settles, [`CallCapture`] projects its terminal
//! facts under the policy admitted with the call into one
//! `bifrost.gateway.calls` row and one linked GenAI span per attempt, applying
//! mandatory secret redaction and binary-content references to any selected
//! payload. Once every referenced object is persisted, the capture is staged
//! on the process [`crate::scribe_outbox::ScribeOutbox`], which owns its
//! encoding and delivery. Capture holds no token, evaluates no permission,
//! and writes no audit decision; payload resolution and object persistence
//! are bounded by the call's deadline, and no outcome ever changes the call.
//!
//! Non-content metadata is recorded under every policy, including a disabled
//! one: a payload that is not selected, cannot be encoded, or cannot be
//! persisted leaves both payload columns null while the row is still staged.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};

use arrow::array::{ArrayRef, AsArray as _, RecordBatch, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::json::ReaderBuilder;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use uuid::Uuid;
use vala_bifrost_redux::tables::DomainTable;
use vala_bifrost_redux::tables::gateway::{CallsTable, REQUEST_PAYLOAD, RESPONSE_PAYLOAD};
use vala_bifrost_redux::tables::signal::correlation_fields;
use wyrd_gateway::{AttemptRecord, FailureClass, IngressDialect, MediaRequest, UploadContent};
use wyrd_queue::variant::{EncodedVariant, VariantColumnBuilder};
use wyrd_runtime::resources::ByteCharge;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Attribution;
use wyrd_spec::gateway::{
    GATEWAY_CALL_ATTEMPTS_MAX, GATEWAY_JSON_MAX_BYTES, GatewayAccountingEntryV1,
    GatewayAttemptFailure, GatewayAttemptKind, GatewayAttemptSpanFieldsV1, GatewayCallAttemptV1,
    GatewayCallId, GatewayCallOutcome, GatewayCallPayloadV1, GatewayCallTimingV1,
    GatewayCaptureMode, GatewayCapturePolicy, GatewayOperation, GatewayPayloadField,
    GatewayPayloadObjectRefV1, ModelRef,
};
use wyrd_spec::ids::CardUid;
use wyrd_spec::request_id::RequestId;
use wyrd_spec::trace::TraceContext;
use wyrd_spec::vala::ids::RunId;
use wyrd_spec::vala::{
    DEPLOYMENT_ENVIRONMENT, RUN_ID, SUBJECT_CARD_UID, WORKLOAD_CARD_UID, WYRD_REQUEST_ID,
};
use wyrd_storage::StorageError;
use wyrd_storage::tenant_path::{self, ValidatedPath};
use wyrd_tonic::otlp::common::v1::any_value::Value as AnyValueKind;
use wyrd_tonic::otlp::common::v1::{AnyValue, InstrumentationScope, KeyValue};
use wyrd_tonic::otlp::resource::v1::Resource;
use wyrd_tonic::otlp::trace::v1::span::SpanKind;
use wyrd_tonic::otlp::trace::v1::status::StatusCode;
use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span, Status};

use super::GatewayRecorder;
use super::invocation::GatewayCallContext;
use super::routes::SerializedLength;
use crate::components::storage::inventory::{ObjectFact, ObjectIntake, ObjectOrigin, ObjectState};
use crate::scribe_outbox::{Owner, ScribeTable, project_spans};
use crate::state::AppState;

/// Value substituted for a redacted secret.
const REDACTED: &str = "[REDACTED]";

/// Service and instrumentation-scope name of published attempt spans.
const GATEWAY_SERVICE: &str = "wyrd.gateway";

/// Normalized key fragments whose values are always credentials.
///
/// Keys are lowercased and stripped to ASCII alphanumerics first, so
/// `x-goog-api-key`, `apiKey`, and `api_key` all match `apikey`.
const SECRET_KEY_FRAGMENTS: &[&str] = &[
    "authorization",
    "apikey",
    "secret",
    "password",
    "passwd",
    "credential",
    "cookie",
    "privatekey",
    "bearer",
    "accesstoken",
    "refreshtoken",
    "idtoken",
    "sessiontoken",
];

/// Why one call's capture was not staged; the call itself is unaffected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptureDrop {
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
    pub(crate) const fn reason(self) -> &'static str {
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
/// Terminal facts of one admitted call, owned so capture can outlive it.
pub(crate) struct CallFacts {
    /// Logical call.
    pub(crate) call_id: GatewayCallId,
    /// Verified tenant.
    pub(crate) tenant: DataTenantId,
    /// Subject and actor pair the call was performed under, which Scribe
    /// stamps as the row's managed attribution.
    pub(crate) attribution: Attribution,
    /// Request that admitted the call, which both publications carry.
    pub(crate) request_id: RequestId,
    /// Requested operation.
    pub(crate) operation: GatewayOperation,
    /// Dialect the caller spoke.
    pub(crate) ingress: IngressDialect,
    /// Whether the caller asked for a streamed answer.
    pub(crate) streaming: bool,
    /// Model the caller requested.
    pub(crate) requested: ModelRef,
    /// Model that completed the call, if any.
    pub(crate) resolved: Option<ModelRef>,
    /// Admission time.
    pub(crate) started_at: DateTime<Utc>,
    /// Terminal time.
    pub(crate) terminal_at: DateTime<Utc>,
    /// Settled logical-call outcome, which is `failed` when accounting
    /// prevented the answer even though the provider attempt succeeded.
    pub(crate) outcome: GatewayCallOutcome,
    /// Stable error code of the settled call: the caller's actual error when
    /// the call failed after its attempts or was refused, otherwise the code
    /// of `outcome`.
    pub(crate) error_code: Option<String>,
    /// Whether the Gateway refused the authenticated call before any
    /// provider attempt.
    pub(crate) refused: bool,
    /// Admission and provider phase waits plus first-content and generation
    /// timing; unknown parts stay null.
    pub(crate) timing: GatewayCallTimingV1,
    /// Every attempt in ordinal order.
    pub(crate) attempts: Vec<AttemptRecord>,
    /// Ledger entries this call's accounting appended; empty when accounting
    /// failed, which leaves usage and cost unknown.
    pub(crate) entries: Vec<GatewayAccountingEntryV1>,
    /// Budget-enforcement valuation, present only when it differs from the
    /// analytics cost.
    pub(crate) budget: Option<super::ledger::BudgetValuation>,
    /// Capture policy admitted with the call.
    pub(crate) policy: GatewayCapturePolicy,
    /// Authorized Run and Card attribution, its Card carrying the UID.
    pub(crate) subject: Option<GatewayCallContext>,
    /// Context of the call's `gateway.call` span when the call continued a
    /// caller's trace, the parent of every attempt span.
    pub(crate) trace: Option<TraceContext>,
    /// Unredacted request content, present only when the policy selects it.
    pub(crate) request: Option<Value>,
    /// Response content, present only when the policy selects it: a
    /// buffered or streamed answer already scrubbed of the provider credential
    /// by the adapter, a refusal, or a binary content reference. An error
    /// drops the capture because selected content could not be represented
    /// within the capture ceiling.
    pub(crate) response: Result<Option<Value>, CaptureDrop>,
    /// Bytes of every selected binary object already substituted by a typed
    /// reference, awaiting persistence before the referencing row is delivered.
    pub(crate) objects: PayloadObjects,
    /// The process memory charge of a streamed `response`'s content, kept
    /// until the capture drops or the outbox takes it over.
    pub(crate) custody: Option<ByteCharge>,
}

/// One call's validated analytical record: its row and attempt spans.
#[derive(Debug)]
pub struct CallCapture {
    /// Tenant the record belongs to.
    tenant: DataTenantId,
    /// Operation, which names the GenAI spans.
    operation: GatewayOperation,
    /// The `bifrost.gateway.calls` row's scalar fields; both payload texts
    /// stay `None` because [`Self::request`] and [`Self::response`] hold them
    /// encoded.
    payload: GatewayCallPayloadV1,
    /// The selected request payload, redacted and encoded as a Variant on the
    /// capturing task and moved into a one-row storage column, so the Scribe
    /// lane appends it without re-encoding and a lone capture's batch shares
    /// its buffers.
    request: Option<ArrayRef>,
    /// The selected response payload, held as [`Self::request`] is.
    response: Option<ArrayRef>,
    /// Bytes of every object the row references, persisted before delivery.
    objects: PayloadObjects,
    /// Why the selected payload was left out of a row still recorded.
    payload_drop: Option<CaptureDrop>,
    /// One span's admitted-adapter provider and fields per attempt, in
    /// ordinal order.
    spans: Vec<(&'static str, GatewayAttemptSpanFieldsV1)>,
    /// Subject and actor pair both batches are stamped with.
    attribution: Attribution,
    /// Authorized Run and Card the row is correlated to.
    subject: Option<GatewayCallContext>,
    /// Context of the `gateway.call` span the attempt spans are children of,
    /// when the call continued a caller's trace.
    trace: Option<TraceContext>,
    /// The charge of the captured content this record still carries, handed
    /// to the outbox with the record once it is staged.
    custody: Option<ByteCharge>,
}

impl CallCapture {
    /// Projects `facts` into the exact version-1 row and attempt spans.
    ///
    /// Usage, cost, and pricing come only from the appended ledger entries, so
    /// unknown values stay null; each attempt summary carries its own
    /// accounted usage and cost, which the call's totals already sum, never
    /// adding to them. `Disabled` and `Metadata` write both payload columns
    /// null; `Payload` writes only the selected fields, each redacted and
    /// encoded as a Variant here, on the capturing task. A selected payload
    /// that cannot be encoded within [`GATEWAY_JSON_MAX_BYTES`], or that the
    /// facts carry as dropped, leaves both payload columns and every object
    /// reference null and is reported by [`Self::payload_drop`]; the row is
    /// kept. Arrow rows are built later by [`Self::project`], for many
    /// captures at once.
    ///
    /// # Errors
    ///
    /// Returns [`CaptureDrop::Invalid`] when the row or a span violates its
    /// contract.
    pub(crate) fn from_facts(facts: CallFacts) -> Result<Self, CaptureDrop> {
        let selected = |field| selects(&facts.policy, field);
        let mut objects = facts.objects;
        let payloads = (|| {
            let request = selected(GatewayPayloadField::Request)
                .then_some(facts.request)
                .flatten()
                .map(|value| redacted_payload(value, &mut objects))
                .transpose()?;
            let response = selected(GatewayPayloadField::Response)
                .then_some(facts.response?)
                .flatten()
                .map(|value| redacted_payload(value, &mut objects))
                .transpose()?;
            Ok((request, response))
        })();
        let ((request, response), payload_drop) = match payloads {
            Ok(payloads) => (payloads, None),
            Err(drop) => {
                objects = PayloadObjects::default();
                ((None, None), Some(drop))
            }
        };
        let (usage, cost, currency, pricing_versions) = facts
            .entries
            .iter()
            .find_map(|entry| match entry {
                GatewayAccountingEntryV1::CallAccounted {
                    normalized_usage,
                    cost,
                    currency,
                    pricing_versions,
                    ..
                } => Some((
                    normalized_usage.clone(),
                    cost.clone(),
                    currency.clone(),
                    pricing_versions.clone(),
                )),
                _ => None,
            })
            .unwrap_or_default();
        let spans = facts
            .attempts
            .iter()
            .map(|attempt| {
                (
                    attempt.provider,
                    attempt_span(facts.call_id, attempt, &facts.entries),
                )
            })
            .collect::<Vec<_>>();
        let attempts = facts
            .attempts
            .iter()
            .zip(&spans)
            .take(GATEWAY_CALL_ATTEMPTS_MAX)
            .map(|(attempt, (provider, span))| GatewayCallAttemptV1 {
                ordinal: attempt.ordinal,
                kind: if attempt.ordinal.get() == 1 {
                    GatewayAttemptKind::Initial
                } else if attempt.model == facts.requested {
                    GatewayAttemptKind::Retry
                } else {
                    GatewayAttemptKind::Fallback
                },
                deployment: attempt.deployment.clone(),
                model: attempt.model.clone(),
                provider: (*provider).to_owned(),
                outcome: attempt.outcome,
                error_code: span.error_code.clone(),
                failure: attempt.failure.map(attempt_failure),
                started_at: attempt.started_at,
                duration_ms: (attempt.terminal_at - attempt.started_at)
                    .num_milliseconds()
                    .try_into()
                    .unwrap_or(0),
                billable: attempt.billable,
                usage: span.normalized_usage.clone(),
                cost: span.cost.clone(),
                currency: span.currency.clone(),
                pricing_version: span.pricing_version.clone(),
            })
            .collect();
        let payload = GatewayCallPayloadV1 {
            schema_version: 1,
            call_id: facts.call_id,
            request_id: facts.request_id,
            operation: facts.operation,
            ingress_dialect: ingress_dialect(facts.ingress, facts.operation),
            requested_deployment: facts.requested.deployment.clone(),
            requested_model: facts.requested,
            resolved_deployment: facts
                .resolved
                .as_ref()
                .and(facts.attempts.last())
                .map(|attempt| attempt.deployment.clone()),
            resolved_model: facts.resolved,
            streaming: facts.streaming,
            started_at: facts.started_at,
            terminal_at: facts.terminal_at,
            outcome: facts.outcome,
            error_code: facts.error_code,
            attempt_count: u32::try_from(facts.attempts.len()).unwrap_or(u32::MAX),
            usage,
            cost,
            currency,
            pricing_versions,
            capture_policy_version: facts.policy.version,
            request_payload_json: None,
            response_payload_json: None,
            payload_object_refs: objects.refs(),
            refused: facts.refused,
            timing: facts.timing,
            attempts,
            budget_cost: facts.budget.as_ref().map(|budget| budget.cost.clone()),
            budget_currency: facts.budget.as_ref().map(|budget| budget.currency.clone()),
            budget_pricing_versions: facts
                .budget
                .map(|budget| budget.versions)
                .unwrap_or_default(),
        };
        payload.validate().map_err(|_| CaptureDrop::Invalid)?;
        for (_, span) in &spans {
            span.validate().map_err(|_| CaptureDrop::Invalid)?;
        }
        Ok(Self {
            tenant: facts.tenant,
            operation: facts.operation,
            payload,
            request,
            response,
            objects,
            payload_drop,
            spans,
            attribution: facts.attribution,
            subject: facts.subject,
            trace: facts.trace,
            custody: facts.custody,
        })
    }

    /// The call's request correlation ID, which its audit decision carries
    /// too, so the Scribe outbox writes both in one lane.
    pub(crate) fn request_id(&self) -> &str {
        self.payload.request_id.as_str()
    }

    /// Bytes of captured content this capture holds: both encoded payloads
    /// and every referenced object, which the Scribe outbox accounts against
    /// its byte limit.
    pub(crate) fn content_bytes(&self) -> usize {
        self.payload_bytes() + self.objects.bytes()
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

    /// Upper estimate of the sliced Arrow bytes this capture's call row
    /// holds, known before any row is built: the encoded payloads, the
    /// scalar fields' serialized JSON, whose quoting and field names outweigh
    /// the columns' offsets and validity, and the correlation strings with
    /// their offsets.
    pub(crate) fn row_bytes(&self) -> usize {
        let mut scalars = SerializedLength(0);
        // Serializing to a counter fails only where the row decoder would.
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

    /// Builds one `bifrost.gateway.calls` batch holding one row per capture, in
    /// order, over the table's user fields followed by its `workload_card_uid`,
    /// `subject_card_uid`, and `run_id` correlation inputs.
    ///
    /// Each row carries its admitted [`GatewayCallContext`]: the owning
    /// workload, the authorized subject Card, which Scribe confirms against the
    /// frame's attributed UIDs, the Run, and the request's deployment
    /// environment, each null when absent. The readable Service and subject
    /// dimensions stay null here; Scribe derives them from the carried UIDs.
    ///
    /// The scalar columns decode from the serialized payloads in one decoder
    /// pass; the `request_payload` and `response_payload` Variant columns
    /// join the one-row columns [`Self::from_facts`] encoded: a lone capture's
    /// batch shares them without a copy, and several are concatenated once
    /// into exactly sized buffers. Every batch shares one schema `Arc`.
    ///
    /// # Errors
    ///
    /// Returns [`CaptureDrop::Projection`] when Arrow cannot decode the rows
    /// or join the payload columns.
    pub(crate) fn calls_batch(captures: &[&Self]) -> Result<RecordBatch, CaptureDrop> {
        let (schema, scalars) = &*CALLS_SCHEMAS;
        let mut decoder = ReaderBuilder::new(Arc::clone(scalars))
            .with_batch_size(captures.len().max(1))
            .build_decoder()
            .map_err(|_| CaptureDrop::Projection)?;
        let payloads = captures
            .iter()
            .map(|capture| &capture.payload)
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
        let payload = |pick: fn(&CallCapture) -> Option<&ArrayRef>| {
            let rows = captures
                .iter()
                .map(|capture| pick(capture).unwrap_or(&NULL_PAYLOAD).as_ref())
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

    /// The OTLP attempt spans [`Self::spans_batch`] projects, one per attempt
    /// in ordinal order, each placed in the call's trace.
    ///
    /// # Errors
    ///
    /// Returns [`CaptureDrop::Projection`] when the parent context or a
    /// span's fields cannot be encoded.
    fn otlp_spans(&self) -> Result<Vec<Span>, CaptureDrop> {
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
    /// Every span of a call shares one trace, so they link to each other and
    /// to the row by `gateway_call_id`: when the call continued a caller's
    /// trace, that trace, each span a child of the exported `gateway.call`
    /// span, and otherwise a trace whose id is the call id. Span ids derive
    /// from the call id and attempt ordinal, so they stay distinct when many
    /// calls share a caller's trace. Each carries exactly the
    /// [`GatewayAttemptSpanFieldsV1`] attributes, nulls omitted, plus the
    /// standard GenAI operation, provider, and request-model attributes.
    /// Returns `None` when no capture made an attempt.
    ///
    /// Every attempt also carries its call's admitted [`GatewayCallContext`]
    /// and request, as [`Self::calls_batch`] does: the canonical
    /// `deployment_environment` and the projection's `subject_card_uid` and
    /// `run_id` correlation columns hold the call's, and `workload_card_uid`
    /// and `wyrd_request_id` follow them, so Scribe stamps each attempt with
    /// the same accepted origin as its call. The gateway resource labels stay
    /// as projected.
    ///
    /// # Errors
    ///
    /// Returns [`CaptureDrop::Projection`] when the canonical projection fails
    /// or rejects any span, so every span of the batch lands or none does.
    pub(crate) fn spans_batch(captures: &[&Self]) -> Result<Option<RecordBatch>, CaptureDrop> {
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
    /// one row batch and one span batch, each with its destination and every
    /// row's slice position and subject/actor pair.
    ///
    /// The outbox writer calls this once per slice, so the per-batch cost of
    /// building Arrow columns is paid once per frame, not once per call. A
    /// row batch has one row per capture; a span batch one row per attempt,
    /// so its owners repeat each capture's once per attempt.
    ///
    /// # Errors
    ///
    /// Returns the drop of [`Self::calls_batch`] or [`Self::spans_batch`];
    /// the caller then projects each capture alone, so one capture that
    /// cannot project never drops the others.
    pub(crate) fn project(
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

    /// Takes the charge of the content this record carries, for the outbox
    /// to take over as the record is staged.
    pub(crate) const fn take_custody(&mut self) -> Option<ByteCharge> {
        self.custody.take()
    }

    /// Why the selected payload was left out of this still-recorded row.
    pub(crate) const fn payload_drop(&self) -> Option<CaptureDrop> {
        self.payload_drop
    }

    /// Leaves both payload columns and every object reference out of the
    /// row for `drop`, keeping its non-content metadata.
    pub(crate) fn drop_payload(&mut self, drop: CaptureDrop) {
        self.request = None;
        self.response = None;
        self.objects = PayloadObjects::default();
        self.payload.payload_object_refs.clear();
        self.custody = None;
        self.payload_drop.get_or_insert(drop);
    }

    /// Writes and verifies every object the row references, then releases
    /// their bytes so the staged record holds only the row and spans, and
    /// returns each object's inventory completion for the caller to stage
    /// with the record.
    ///
    /// Every referenced object is stored *before* the record is staged, so a
    /// published reference always had bytes behind it. Bytes that persist
    /// while the record is later dropped are left for the bucket lifecycle to
    /// expire.
    ///
    /// # Errors
    ///
    /// Returns [`CaptureDrop::Storage`] when any object cannot be stored or
    /// verified; the held bytes are kept.
    pub(crate) async fn persist(
        &mut self,
        state: &AppState,
    ) -> Result<Vec<ObjectFact>, CaptureDrop> {
        self.objects.persist(state, self.tenant).await?;
        let facts = self
            .objects
            .facts(state, self.tenant, &self.payload.call_id)?;
        self.objects = PayloadObjects::default();
        Ok(facts)
    }

    /// Subject and actor pair the record, and its objects' inventory rows,
    /// are stamped with.
    pub(crate) const fn attribution(&self) -> Attribution {
        self.attribution
    }
}

/// Counts and logs one capture outcome, and records it in `tenant`'s
/// recording health on `recorder`. The call is unaffected either way.
///
/// `Ok` is a row staged with every selected payload; [`CaptureDrop::Payload`],
/// [`CaptureDrop::Storage`], and [`CaptureDrop::Unavailable`] are a row
/// staged without its payload; [`CaptureDrop::Shed`], [`CaptureDrop::Invalid`]
/// and [`CaptureDrop::Projection`] are a row lost. The capture metric's
/// `outcome` is `staged` or the drop reason either way.
pub(crate) fn record(
    recorder: &GatewayRecorder,
    tenant: DataTenantId,
    call_id: GatewayCallId,
    result: Result<(), CaptureDrop>,
) {
    let outcome = result.err().map_or("staged", CaptureDrop::reason);
    metrics::counter!("wyrd_gateway_capture_total", "outcome" => outcome).increment(1);
    match result {
        Ok(()) | Err(CaptureDrop::Payload | CaptureDrop::Storage | CaptureDrop::Unavailable) => {
            recorder.staged(tenant);
        }
        Err(drop @ (CaptureDrop::Shed | CaptureDrop::Invalid | CaptureDrop::Projection)) => {
            recorder.dropped(tenant, drop.reason());
        }
    }
    if outcome != "staged" {
        tracing::warn!(
            call_id = %call_id.as_uuid(),
            reason = outcome,
            "gateway call capture dropped; the call is unaffected"
        );
    }
}

/// Request content of a call as capture sees it: the operation body, plus a
/// reference for each uploaded file.
///
/// # Errors
///
/// Returns the IO error of a spooled upload that cannot be reread.
pub(crate) async fn request_content(
    body: Value,
    media: Option<&MediaRequest>,
    objects: &mut PayloadObjects,
) -> std::io::Result<Value> {
    let Some(media) = media else {
        return Ok(body);
    };
    let mut files = Vec::with_capacity(media.files.len());
    for file in &media.files {
        // ponytail: the upload is buffered whole so its exact bytes can be
        // persisted and verified; stream through `operator().writer` if
        // captured uploads ever outgrow one call's memory budget.
        let bytes = match &file.content {
            UploadContent::Bytes(bytes) => bytes.clone(),
            UploadContent::Spooled { file: spooled, len } => {
                let mut reader = tokio::fs::File::from_std(spooled.try_clone()?);
                reader.seek(std::io::SeekFrom::Start(0)).await?;
                let mut buffer = Vec::with_capacity(usize::try_from(*len).unwrap_or(0));
                reader.take(*len).read_to_end(&mut buffer).await?;
                buffer
            }
        };
        let mut entry = objects.reference(&file.content_type, bytes);
        if let Some(members) = entry.as_object_mut() {
            members.insert("field".to_owned(), Value::String(file.field.clone()));
        }
        files.push(entry);
    }
    Ok(json!({ "body": body, "files": files }))
}

/// Whether `policy` persists the `field` payload column.
pub(crate) fn selects(policy: &GatewayCapturePolicy, field: GatewayPayloadField) -> bool {
    policy.mode == GatewayCaptureMode::Payload && policy.payload_fields.contains(&field)
}

/// Reserved owner segment of every captured payload object.
///
/// Captured objects belong to a tenant's capture stream rather than to any
/// Card, so they share one fixed owner segment inside the existing tenant-path
/// grammar instead of widening that shared contract with an optional owner.
const CAPTURED_OBJECT_OWNER: Uuid = Uuid::from_u128(0x0191_f3a6_7c41_7c9d_9f2e_4b61_0a83_d5e7);

/// Tenant-scoped storage key of the object named by `digest`, or `None` when
/// the digest is not the canonical `sha256:` form.
///
/// The key is derived from the verified tenant and the digest alone, and is
/// never returned to a caller or written into a row, so one tenant's digest
/// can never address another tenant's object and a published reference reveals
/// nothing about where its bytes live.
pub(crate) fn object_path(tenant: DataTenantId, digest: &str) -> Option<ValidatedPath> {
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
///
/// Response projection, request-content resolution, and redaction all
/// substitute references through [`Self::reference`], so this collects exactly
/// the objects the row ends up naming. The `BTreeMap` supplies the contract's
/// ordering and duplicate-freedom directly: repeated identical bytes inside one
/// call converge on a single entry, which is also what makes a replayed call
/// write idempotently rather than storing the same bytes twice.
#[derive(Default)]
pub(crate) struct PayloadObjects {
    /// Exact bytes behind each reference.
    objects: BTreeMap<GatewayPayloadObjectRefV1, Vec<u8>>,
}

impl std::fmt::Debug for PayloadObjects {
    /// Prints only how many objects are held.
    ///
    /// The bytes are captured call content, so they never reach a diagnostic
    /// even through a derived `Debug` on an enclosing type.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PayloadObjects")
            .field("objects", &self.objects.len())
            .finish()
    }
}

impl PayloadObjects {
    /// Total length of every object held.
    fn bytes(&self) -> usize {
        self.objects.values().map(Vec::len).sum()
    }

    /// Records `bytes` under their canonical digest and returns the reference
    /// that replaces them in the captured payload.
    ///
    /// The returned value is the exact serialization of
    /// [`GatewayPayloadObjectRefV1`], so the payload JSON and the row's own
    /// reference list carry one shape and no bytes, base64, storage path, or
    /// backend locator ever reaches Bifrost.
    pub(crate) fn reference(&mut self, content_type: &str, bytes: Vec<u8>) -> Value {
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
    fn refs(&self) -> Vec<GatewayPayloadObjectRefV1> {
        self.objects.keys().cloned().collect()
    }

    /// The inventory completion of every held object under `tenant`, each
    /// the new intake of call `call_id`.
    ///
    /// The intake identity is the call and the object's digest, so staging
    /// the same capture again is absorbed by its Scribe fence, while another
    /// call submitting identical bytes is its own intake; the stored object
    /// is one path, which retained storage counts once.
    ///
    /// # Errors
    ///
    /// Returns [`CaptureDrop::Storage`] when a key cannot be derived or a
    /// length or digest does not fit its inventory column.
    fn facts(
        &self,
        state: &AppState,
        tenant: DataTenantId,
        call_id: &GatewayCallId,
    ) -> Result<Vec<ObjectFact>, CaptureDrop> {
        let accepted_at = Utc::now();
        self.objects
            .iter()
            .map(|(reference, bytes)| {
                let path = object_path(tenant, &reference.digest).ok_or(CaptureDrop::Storage)?;
                let sha256 = reference
                    .digest
                    .strip_prefix("sha256:")
                    .and_then(|digest| hex::decode(digest).ok())
                    .map(|digest| STANDARD.encode(digest))
                    .ok_or(CaptureDrop::Storage)?;
                Ok(ObjectFact {
                    storage_path: path.full,
                    upload_id: None,
                    backend: state.storage.backend().to_string(),
                    sha256: Some(sha256),
                    size_bytes: i64::try_from(bytes.len()).map_err(|_| CaptureDrop::Storage)?,
                    content_type: Some(reference.content_type.clone()),
                    sse_marker: None,
                    origin: ObjectOrigin::GatewayCapture,
                    card_uid: None,
                    relative_path: None,
                    state: ObjectState::Completed,
                    intake: Some(ObjectIntake {
                        id: format!("{}/{}", call_id.as_uuid(), reference.digest),
                        accepted_at,
                    }),
                })
            })
            .collect()
    }

    /// Persists and verifies every held object under `tenant`.
    ///
    /// An object already stored with identical bytes is left untouched, so a
    /// replayed call converges on the one object instead of rewriting it;
    /// otherwise the bytes are written and read back, and any disagreement in
    /// content or length fails closed rather than publishing a reference whose
    /// bytes may differ. Keys are tenant-derived, so identical bytes in two
    /// tenants remain two independent objects.
    ///
    /// # Errors
    ///
    /// Returns [`CaptureDrop::Storage`] when a key cannot be derived or any
    /// read, write, or verification fails. The caller's own call, its first
    /// byte, streaming, terminal outcome, and accounting are unaffected.
    async fn persist(&self, state: &AppState, tenant: DataTenantId) -> Result<(), CaptureDrop> {
        for (reference, bytes) in &self.objects {
            let path = object_path(tenant, &reference.digest).ok_or(CaptureDrop::Storage)?;
            match state.storage.get_object(&path).await {
                Ok(stored) if stored == *bytes => continue,
                Err(StorageError::ObjectNotFound { .. }) => {}
                Ok(_) | Err(_) => return Err(CaptureDrop::Storage),
            }
            state
                .storage
                .put_object(&path, bytes.clone())
                .await
                .map_err(|_| CaptureDrop::Storage)?;
            let stored = state
                .storage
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

/// The `bifrost.gateway.calls` row schema with its correlation inputs, and the
/// same schema without the two payload columns, which the JSON row decoder
/// builds. Built once, so every row shares both `Arc`s: rows of one frame
/// compare by pointer and no row rebuilds or frees the schema tree.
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

/// The canonical one-row null payload column: empty child bytes under an
/// invalid row, as [`VariantColumnBuilder::append_null`] writes it.
static NULL_PAYLOAD: LazyLock<ArrayRef> = LazyLock::new(|| {
    let mut column = VariantColumnBuilder::with_capacity(1);
    column.append_null();
    column.finish()
});

/// Whether `name` is one of the two Variant payload columns of
/// `bifrost.gateway.calls`, which the JSON row decoder cannot build.
fn is_payload_column(name: &str) -> bool {
    name == REQUEST_PAYLOAD || name == RESPONSE_PAYLOAD
}

/// Redacts `value` in place, collecting substituted binary content into
/// `objects`, and encodes it as the stored Variant in one pass, with no JSON
/// text in between, moving the encoding into its one-row storage column.
///
/// # Errors
///
/// Returns [`CaptureDrop::Payload`] when inline binary content is malformed,
/// or when the encoding exceeds a Variant limit or [`GATEWAY_JSON_MAX_BYTES`].
fn redacted_payload(
    mut value: Value,
    objects: &mut PayloadObjects,
) -> Result<ArrayRef, CaptureDrop> {
    redact(&mut value, objects)?;
    EncodedVariant::from_serialize(&value)
        .ok()
        .filter(|encoded| encoded.encoded_bytes() <= GATEWAY_JSON_MAX_BYTES)
        .map(EncodedVariant::into_column)
        .ok_or(CaptureDrop::Payload)
}

/// Replaces credentials and inline binary content throughout `value`.
///
/// A member whose normalized key contains a [`SECRET_KEY_FRAGMENTS`] entry,
/// or is exactly `token`, is replaced by [`REDACTED`]. Base64 data URLs,
/// `b64_json` members, and `data` members beside a media-type member become
/// typed references through `objects`, so the decoded bytes are kept for
/// persistence while no base64 content is persisted in the row.
///
/// # Errors
///
/// Returns [`CaptureDrop::Payload`] when any inline binary content is not
/// valid base64, so encoded text is never stored as if it were the content.
// ponytail: key-name and inline-base64 shape rules only; the adapter already
// removes the attempt's exact provider credential from response content and
// drops a projection encoding it, so add value-pattern scanning only for
// secrets the gateway never resolved.
fn redact(value: &mut Value, objects: &mut PayloadObjects) -> Result<(), CaptureDrop> {
    match value {
        Value::Object(map) => redact_object(map, objects)?,
        Value::Array(values) => {
            for member in values {
                redact(member, objects)?;
            }
        }
        Value::String(text) => {
            if let Some(reference) = data_url_reference(text, objects)? {
                *value = reference;
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
    Ok(())
}

/// Applies [`redact`] to one object's members.
///
/// # Errors
///
/// Returns [`CaptureDrop::Payload`] when an inline binary member is not valid
/// base64.
fn redact_object(
    map: &mut Map<String, Value>,
    objects: &mut PayloadObjects,
) -> Result<(), CaptureDrop> {
    // A `data` member beside a media type is referenced first, while the
    // media type's original text can still be borrowed.
    let media = ["mime_type", "mimeType", "media_type", "format"]
        .iter()
        .find_map(|key| map.get(*key).and_then(Value::as_str))
        .zip(map.get("data").and_then(Value::as_str))
        .map(|(kind, encoded)| decode_base64(encoded).map(|bytes| objects.reference(kind, bytes)))
        .transpose()?;
    let referenced = media.is_some();
    if let (Some(reference), Some(member)) = (media, map.get_mut("data")) {
        *member = reference;
    }
    for (key, member) in map.iter_mut() {
        if referenced && key == "data" {
            continue;
        }
        if secret_key(key) {
            *member = Value::String(REDACTED.to_owned());
        } else if let ("b64_json", Some(encoded)) = (key.as_str(), member.as_str()) {
            *member = objects.reference("application/octet-stream", decode_base64(encoded)?);
        } else {
            redact(member, objects)?;
        }
    }
    Ok(())
}

/// Whether `key` names a credential: lowercased and stripped to ASCII
/// alphanumerics, it is exactly `token` or contains a
/// [`SECRET_KEY_FRAGMENTS`] entry.
///
/// The normalized key is walked in place rather than collected, so checking
/// every member of a payload allocates nothing.
fn secret_key(key: &str) -> bool {
    let mut rest = key
        .bytes()
        .filter(u8::is_ascii_alphanumeric)
        .map(|byte| byte.to_ascii_lowercase());
    if rest.clone().eq("token".bytes()) {
        return true;
    }
    loop {
        let starts = |fragment: &&str| {
            let mut tail = rest.clone();
            fragment.bytes().all(|byte| tail.next() == Some(byte))
        };
        if SECRET_KEY_FRAGMENTS.iter().any(starts) {
            return true;
        }
        if rest.next().is_none() {
            return false;
        }
    }
}

/// Reference for a `data:<type>;base64,<content>` URL, or `None` for any
/// other text.
///
/// # Errors
///
/// Returns [`CaptureDrop::Payload`] when the URL's content is not valid base64.
fn data_url_reference(
    text: &str,
    objects: &mut PayloadObjects,
) -> Result<Option<Value>, CaptureDrop> {
    let Some((kind, encoded)) = text
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(";base64,"))
    else {
        return Ok(None);
    };
    Ok(Some(objects.reference(kind, decode_base64(encoded)?)))
}

/// Decoded bytes of `encoded`.
///
/// # Errors
///
/// Returns [`CaptureDrop::Payload`] when `encoded` is not valid standard
/// base64; the encoded text is never substituted for the content.
fn decode_base64(encoded: &str) -> Result<Vec<u8>, CaptureDrop> {
    STANDARD.decode(encoded).map_err(|_| CaptureDrop::Payload)
}

/// Wire name of the ingress dialect a call used.
fn ingress_dialect(ingress: IngressDialect, operation: GatewayOperation) -> String {
    match ingress {
        IngressDialect::OpenAi => format!("openai_{}", operation_name(operation)),
        IngressDialect::AnthropicMessages => "anthropic_messages".to_owned(),
        IngressDialect::GeminiGenerateContent => "gemini_generate_content".to_owned(),
        IngressDialect::VertexGenerateContent => "vertex_generate_content".to_owned(),
        IngressDialect::Jev => "jev_systemone".to_owned(),
    }
}

/// Snake-case wire name of `operation`.
pub(crate) const fn operation_name(operation: GatewayOperation) -> &'static str {
    match operation {
        GatewayOperation::ChatCompletions => "chat_completions",
        GatewayOperation::Responses => "responses",
        GatewayOperation::Embeddings => "embeddings",
        GatewayOperation::Images => "images",
        GatewayOperation::Audio => "audio",
        GatewayOperation::Batches => "batches",
        GatewayOperation::SystemOne => "system_one",
    }
}

/// OpenTelemetry `gen_ai.operation.name` of `operation`, using the standard
/// value where one exists.
const fn gen_ai_operation(operation: GatewayOperation) -> &'static str {
    match operation {
        GatewayOperation::ChatCompletions | GatewayOperation::Responses => "chat",
        other => operation_name(other),
    }
}

/// Stable error code the caller received for a non-successful `outcome`.
pub(crate) fn error_code(outcome: GatewayCallOutcome) -> Option<String> {
    wyrd_gateway::outcome_error_code(outcome).map(str::to_owned)
}

/// Span fields of `attempt`, priced from its ledger entry when one exists.
fn attempt_span(
    call_id: GatewayCallId,
    attempt: &AttemptRecord,
    entries: &[GatewayAccountingEntryV1],
) -> GatewayAttemptSpanFieldsV1 {
    let accounted = entries.iter().find_map(|entry| match entry {
        GatewayAccountingEntryV1::AttemptAccounted {
            attempt_ordinal,
            provider_usage_json,
            normalized_usage,
            cost,
            currency,
            pricing_version,
            ..
        } if *attempt_ordinal == attempt.ordinal => Some((
            provider_usage_json.clone(),
            normalized_usage.clone(),
            cost.clone(),
            currency.clone(),
            pricing_version.clone(),
        )),
        _ => None,
    });
    let (provider_usage_json, normalized_usage, cost, currency, pricing_version) =
        accounted.unwrap_or_default();
    GatewayAttemptSpanFieldsV1 {
        gateway_call_id: call_id,
        attempt_ordinal: attempt.ordinal,
        deployment: attempt.deployment.clone(),
        model: attempt.model.clone(),
        outcome: attempt.outcome,
        error_code: error_code(attempt.outcome),
        started_at: attempt.started_at,
        terminal_at: attempt.terminal_at,
        provider_usage_json,
        normalized_usage,
        cost,
        currency,
        pricing_version,
    }
}

/// The record category of an engine failure class.
const fn attempt_failure(class: FailureClass) -> GatewayAttemptFailure {
    match class {
        FailureClass::BeforeDispatch => GatewayAttemptFailure::BeforeDispatch,
        FailureClass::Upstream => GatewayAttemptFailure::Upstream,
        FailureClass::Rejected => GatewayAttemptFailure::Rejected,
        FailureClass::AfterOutput => GatewayAttemptFailure::AfterOutput,
        FailureClass::CredentialPending => GatewayAttemptFailure::CredentialPending,
    }
}

/// The parent's trace id, span id, and trace state as OTLP bytes.
///
/// # Errors
///
/// Returns [`CaptureDrop::Projection`] when an id is not hex, which a span
/// context read from the tracer precludes.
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

/// One OTLP client span carrying `fields` in the trace whose id is the
/// 16-byte `call_id`, naming `provider`, the attempt's admitted adapter, as
/// `gen_ai.provider.name`.
///
/// The span id is the call id's random low eight bytes XOR the attempt
/// ordinal: distinct across one call's attempts, and, through the call id's
/// randomness, across calls that join one caller trace.
///
/// # Errors
///
/// Returns [`CaptureDrop::Projection`] when the fields cannot be encoded.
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

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeSet;
    use std::num::{NonZeroU32, NonZeroU64};

    use arrow::array::{Array, AsArray as _};
    use chrono::Utc;
    use serde_json::json;
    use wyrd_gateway::{
        AttemptRecord, AttemptUsage, IngressDialect, MediaRequest, OpenAiMediaRoute, UploadContent,
        UploadFile,
    };
    use wyrd_queue::variant::variant_cell_to_json;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::{Attribution, PrincipalId};
    use wyrd_spec::gateway::{
        GATEWAY_JSON_MAX_BYTES, GatewayAttemptFailure, GatewayAttemptKind, GatewayCallId,
        GatewayCallOutcome, GatewayCallTimingV1, GatewayCaptureMode, GatewayCapturePolicy,
        GatewayOperation, GatewayPayloadField, ModelRef,
    };
    use wyrd_spec::ids::ProviderDeploymentName;

    use super::{
        AnyValueKind, ArrayRef, CallCapture, CallFacts, CaptureDrop, EncodedVariant,
        PayloadObjects, REDACTED, REQUEST_PAYLOAD, RESPONSE_PAYLOAD, ScribeTable, object_path,
        request_content,
    };

    /// Secret planted under credential-shaped keys; must never be persisted.
    const CANARY: &str = "sk-capture-canary-7f3a";

    /// Base64 image content that must become a reference.
    const IMAGE_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

    /// Capture policy of `mode` selecting `fields`.
    pub(crate) fn policy(
        mode: GatewayCaptureMode,
        fields: &[GatewayPayloadField],
    ) -> GatewayCapturePolicy {
        GatewayCapturePolicy {
            mode,
            payload_fields: fields.iter().copied().collect::<BTreeSet<_>>(),
            version: NonZeroU64::new(3).expect("nonzero"),
        }
    }

    /// Terminal facts of one succeeded single-attempt chat call under `policy`
    /// whose request and response both carry the secret canary.
    ///
    /// # Panics
    /// Panics when a static fixture value is invalid or metadata does not project.
    pub(crate) fn facts(policy: GatewayCapturePolicy) -> CallFacts {
        let model = ModelRef::from_projection("dep-a/a").expect("model");
        let now = Utc::now();
        CallFacts {
            call_id: GatewayCallId::new_v7(),
            tenant: DataTenantId::new_v7(),
            attribution: Attribution::direct(PrincipalId::new(uuid::Uuid::now_v7())),
            request_id: wyrd_spec::request_id::RequestId::now_v7(),
            operation: GatewayOperation::ChatCompletions,
            ingress: IngressDialect::OpenAi,
            streaming: false,
            requested: model.clone(),
            resolved: Some(model.clone()),
            started_at: now,
            terminal_at: now,
            outcome: GatewayCallOutcome::Succeeded,
            error_code: None,
            refused: false,
            timing: GatewayCallTimingV1::default(),
            attempts: vec![AttemptRecord {
                ordinal: NonZeroU32::MIN,
                deployment: ProviderDeploymentName::new("dep-a").expect("name"),
                model,
                provider: "openai",
                outcome: GatewayCallOutcome::Succeeded,
                failure: None,
                billable: true,
                usage: AttemptUsage::default(),
                started_at: now,
                terminal_at: now,
            }],
            entries: Vec::new(),
            budget: None,
            policy,
            subject: None,
            trace: None,
            request: Some(json!({
                "model": "dep-a/a",
                "api_key": CANARY,
                "headers": {"Authorization": format!("Bearer {CANARY}")},
                "messages": [{"role": "user", "content": [
                    {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{IMAGE_B64}")}},
                    {"inline_data": {"mime_type": "image/png", "data": IMAGE_B64}},
                ]}],
            })),
            response: Ok(Some(json!({"id": "chatcmpl-1", "token": CANARY}))),
            objects: PayloadObjects::default(),
            custody: None,
        }
    }

    /// Proves `Metadata` writes a row with null payload and correlation
    /// columns plus one linked attempt span whose trace id is the call id.
    ///
    /// # Panics
    /// Panics when a fixture fails to build or an assertion fails.
    #[test]
    fn metadata_capture_projects_row_and_linked_spans() {
        let capture = CallCapture::from_facts(facts(policy(GatewayCaptureMode::Metadata, &[])))
            .expect("metadata projects");
        assert_eq!(capture.request, None);
        assert_eq!(capture.response, None);
        assert_eq!(capture.payload.capture_policy_version.get(), 3);
        assert_eq!(capture.payload.ingress_dialect, "openai_chat_completions");
        assert_eq!(capture.payload.attempt_count, 1);
        assert_eq!(capture.payload.usage, None, "unknown usage stays null");

        let calls = CallCapture::calls_batch(&[&capture]).expect("calls batch");
        assert_eq!(calls.num_rows(), 1);
        for column in [
            "subject_card_uid",
            "run_id",
            "request_payload",
            "response_payload",
        ] {
            let array = calls.column_by_name(column).expect(column);
            assert_eq!(array.null_count(), 1, "{column} is null");
        }

        assert_eq!(capture.spans.len(), 1);
        assert_eq!(capture.spans[0].1.gateway_call_id, capture.payload.call_id);
        let spans = CallCapture::spans_batch(&[&capture])
            .expect("spans project")
            .expect("one attempt yields spans");
        assert_eq!(spans.num_rows(), 1);
    }

    /// Proves a group projects into one row batch and one span batch whose
    /// owners follow the rows, each with its call's own subject and actor:
    /// one row per call, and one span row per attempt, so a three-attempt
    /// call owns three span rows.
    ///
    /// # Panics
    /// Panics when a fixture fails to build or an assertion fails.
    #[test]
    fn a_group_projects_in_bulk_with_each_rows_owner() {
        let single = CallCapture::from_facts(facts(policy(GatewayCaptureMode::Metadata, &[])))
            .expect("metadata projects");
        let mut retried = facts(policy(GatewayCaptureMode::Metadata, &[]));
        let template = retried.attempts.remove(0);
        retried.attempts = (1..=3)
            .map(|ordinal| AttemptRecord {
                ordinal: NonZeroU32::new(ordinal).expect("ordinal"),
                ..template.clone()
            })
            .collect();
        let retried = CallCapture::from_facts(retried).expect("metadata projects");

        let projected = CallCapture::project(&[(4, &single), (7, &retried)]).expect("projects");
        let (one, other) = (single.attribution, retried.attribution);
        let shape = projected
            .iter()
            .map(|(table, batch, owners)| (*table, batch.num_rows(), owners.clone()))
            .collect::<Vec<_>>();
        assert_eq!(
            shape,
            [
                (ScribeTable::Calls, 2, vec![(4, one), (7, other)]),
                (
                    ScribeTable::Spans,
                    4,
                    vec![(4, one), (7, other), (7, other), (7, other)]
                ),
            ]
        );
    }

    /// Proves each retained attempt span names its admitted adapter's
    /// provider as `gen_ai.provider.name`, never the operator-chosen
    /// deployment name: two differently named deployments on one adapter
    /// share a provider, the fallback names its own, and the deployment and
    /// requested model stay in their own attributes.
    ///
    /// # Panics
    /// Panics when a fixture fails to build or an assertion fails.
    #[test]
    fn attempt_spans_name_the_admitted_adapter_provider() {
        let mut facts = facts(policy(GatewayCaptureMode::Metadata, &[]));
        let template = facts.attempts.remove(0);
        facts.attempts = [
            ("openai-primary", "gpt-4o", "openai"),
            ("openai-backup", "gpt-4o", "openai"),
            ("claude-fallback", "claude-sonnet", "anthropic"),
        ]
        .into_iter()
        .zip(1..)
        .map(|((deployment, model, provider), ordinal)| AttemptRecord {
            ordinal: NonZeroU32::new(ordinal).expect("ordinal"),
            deployment: ProviderDeploymentName::new(deployment).expect("name"),
            model: ModelRef::from_projection(&format!("{deployment}/{model}")).expect("model"),
            provider,
            ..template.clone()
        })
        .collect();
        let capture = CallCapture::from_facts(facts).expect("metadata projects");
        let spans = capture.otlp_spans().expect("spans project");
        let observed = spans
            .iter()
            .map(|span| {
                ["gen_ai.provider.name", "deployment", "gen_ai.request.model"].map(|key| {
                    span.attributes
                        .iter()
                        .find(|attribute| attribute.key == key)
                        .and_then(|attribute| attribute.value.as_ref())
                        .and_then(|value| value.value.clone())
                        .expect(key)
                })
            })
            .collect::<Vec<_>>();
        let text = |value: &str| AnyValueKind::StringValue(value.to_owned());
        assert_eq!(
            observed,
            [
                [text("openai"), text("openai-primary"), text("gpt-4o")],
                [text("openai"), text("openai-backup"), text("gpt-4o")],
                [
                    text("anthropic"),
                    text("claude-fallback"),
                    text("claude-sonnet")
                ],
            ]
        );
    }

    /// Proves an unresolved call nulls both `resolved_model` children.
    ///
    /// DataFusion `get_field` returns a child without its parent's nulls, so
    /// `resolved_model['deployment']` reads SQL null only when the child slot
    /// itself is null; the nullable children keep that null through Parquet.
    ///
    /// # Panics
    /// Panics when projection, batch building, a column downcast, or an assertion fails.
    #[test]
    fn unresolved_call_nulls_resolved_model_children() {
        let mut facts = facts(policy(GatewayCaptureMode::Metadata, &[]));
        facts.resolved = None;
        let capture = CallCapture::from_facts(facts).expect("metadata projects");
        let calls = CallCapture::calls_batch(&[&capture]).expect("calls batch");
        let resolved = calls
            .column_by_name("resolved_model")
            .and_then(|column| column.as_any().downcast_ref::<arrow::array::StructArray>())
            .expect("resolved_model Struct");
        assert!(resolved.is_null(0));
        for child in ["deployment", "model"] {
            let child = resolved.column_by_name(child).expect(child);
            assert!(child.is_null(0), "an absent model has no child value");
        }
    }

    /// Proves redacted payloads reach the calls columns without an
    /// intermediate copy.
    ///
    /// A lone capture's request and response columns are the very buffers
    /// its redacted encoding produced; a group concatenates them once, in
    /// order, with a metadata-only call's payloads null. The nested request
    /// keeps its redaction and binary references, the response its redacted
    /// token, and the outbox weight stays the encoded bytes.
    ///
    /// # Panics
    /// Panics when a column copies a lone capture's payload or a row differs.
    #[test]
    fn capture_columns_avoid_intermediate_payload_copies() {
        let both = [GatewayPayloadField::Request, GatewayPayloadField::Response];
        let payload = CallCapture::from_facts(facts(policy(GatewayCaptureMode::Payload, &both)))
            .expect("payload projects");
        let metadata = CallCapture::from_facts(facts(policy(GatewayCaptureMode::Metadata, &[])))
            .expect("metadata projects");
        let value_buffer = |column: &ArrayRef| {
            column
                .as_struct()
                .column(1)
                .as_binary::<i32>()
                .values()
                .as_ptr()
        };
        let rendered = |column: &ArrayRef, row| {
            variant_cell_to_json(column.as_ref(), row).expect("the payload renders")
        };
        let request = payload.request.as_ref().expect("request selected");
        let response = payload.response.as_ref().expect("response selected");
        let request_json = rendered(request, 0);
        let response_json = rendered(response, 0);
        assert!(!request_json.to_string().contains(CANARY), "{request_json}");
        assert!(
            !request_json.to_string().contains(IMAGE_B64),
            "{request_json}"
        );
        assert_eq!(
            request_json["messages"][0]["content"][1]["inline_data"]["data"]["content_type"],
            "image/png"
        );
        assert_eq!(
            response_json,
            json!({"id": "chatcmpl-1", "token": REDACTED})
        );
        let encoded = [&request_json, &response_json]
            .into_iter()
            .map(|value| {
                EncodedVariant::from_json(value)
                    .expect("encodes")
                    .encoded_bytes()
            })
            .sum::<usize>();
        assert_eq!(payload.content_bytes(), encoded + payload.objects.bytes());

        let lone = CallCapture::calls_batch(&[&payload]).expect("calls batch");
        for (name, column) in [(REQUEST_PAYLOAD, request), (RESPONSE_PAYLOAD, response)] {
            assert_eq!(
                value_buffer(lone.column_by_name(name).expect(name)),
                value_buffer(column),
                "a lone capture's {name} shares its encoded buffer"
            );
        }

        let group =
            CallCapture::calls_batch(&[&metadata, &payload, &metadata]).expect("calls batch");
        let column = group
            .column_by_name(REQUEST_PAYLOAD)
            .expect("request column");
        assert_eq!(column.data_type(), request.data_type());
        assert_eq!(column.null_count(), 2, "metadata calls keep null payloads");
        assert_eq!(rendered(column, 1), request_json);
        assert_eq!(
            rendered(
                group
                    .column_by_name(RESPONSE_PAYLOAD)
                    .expect("response column"),
                1
            ),
            response_json
        );
        let storage = column.as_struct();
        for child in 0..storage.num_columns() {
            let bytes = storage.column(child).as_binary::<i32>();
            assert_eq!(
                bytes.value_length(0) + bytes.value_length(2),
                0,
                "a null payload keeps empty child bytes"
            );
        }
    }

    /// Proves a selected payload is redacted, binary content becomes a
    /// digest reference with no base64, and the unselected field stays null.
    #[test]
    fn payload_capture_redacts_secrets_and_references_binary_content() {
        let capture = CallCapture::from_facts(facts(policy(
            GatewayCaptureMode::Payload,
            &[GatewayPayloadField::Request],
        )))
        .expect("payload projects");
        let request = capture.request.as_ref().expect("request selected");
        let request = variant_cell_to_json(request.as_ref(), 0)
            .expect("the encoded request renders")
            .to_string();
        assert!(!request.contains(CANARY), "{request}");
        assert!(!request.contains(IMAGE_B64), "{request}");
        assert!(request.contains("image/png"), "{request}");
        assert_eq!(
            request.matches("\"digest\"").count(),
            2,
            "both inline images are replaced by the typed reference shape: {request}"
        );
        let refs = &capture.payload.payload_object_refs;
        assert_eq!(
            refs.len(),
            1,
            "the two inline images are the same bytes, so one call converges on one object: {refs:?}"
        );
        let reference = &refs[0];
        reference.validate().expect("the reference is canonical");
        assert_eq!(reference.content_type, "image/png");
        assert!(reference.size_bytes > 0, "{reference:?}");
        assert!(
            request.contains(&reference.digest),
            "the row's root list names the same object the payload references: {request}"
        );
        assert!(
            !request.contains("payload-objects") && !request.contains(&capture.tenant.to_string()),
            "no storage path or backend locator reaches the row: {request}"
        );
        assert_eq!(capture.response, None);
    }

    /// Proves a selected upload becomes the typed reference shape while its
    /// exact bytes are collected for persistence.
    ///
    /// The form field survives beside the reference so a reader can still tell
    /// which part an object came from, but no upload content is left inline.
    #[tokio::test]
    async fn selected_uploads_become_typed_references_carrying_their_bytes() {
        const UPLOAD: &[u8] = b"upload-object-bytes";
        let media = MediaRequest {
            route: OpenAiMediaRoute::ImageEdits,
            files: vec![UploadFile {
                field: "image".to_owned(),
                filename: "canvas.png".to_owned(),
                content_type: "image/png".to_owned(),
                content: UploadContent::Bytes(UPLOAD.to_vec()),
            }],
        };
        let mut objects = PayloadObjects::default();
        let content = request_content(json!({"prompt": "draw"}), Some(&media), &mut objects)
            .await
            .expect("the upload resolves");
        let files = content["files"].as_array().expect("files");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0]["field"], json!("image"));
        assert_eq!(files[0]["content_type"], json!("image/png"));
        assert_eq!(files[0]["size_bytes"], json!(UPLOAD.len()));
        let refs = objects.refs();
        assert_eq!(refs.len(), 1, "the upload is one captured object: {refs:?}");
        refs[0].validate().expect("canonical");
        assert_eq!(files[0]["digest"], json!(refs[0].digest));
        assert!(
            !content.to_string().contains("upload-object-bytes"),
            "no upload content stays inline: {content}"
        );
    }

    /// Proves the derived object key is tenant-scoped and that only the
    /// canonical digest grammar derives one at all.
    ///
    /// The key is the whole of the isolation story for captured objects: the
    /// same digest under two tenants must name two different objects, and a
    /// caller-supplied digest must never be able to escape its tenant prefix.
    #[test]
    fn object_keys_are_tenant_scoped_and_reject_non_canonical_digests() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let one = DataTenantId::new_v7();
        let two = DataTenantId::new_v7();
        let first = object_path(one, &digest).expect("a canonical digest derives a key");
        let second = object_path(two, &digest).expect("a canonical digest derives a key");
        assert_eq!(first.data_tenant_id, one);
        assert!(first.full.starts_with(&one.to_string()), "{first:?}");
        assert_ne!(
            first.full, second.full,
            "identical bytes in two tenants are two objects: {first:?} {second:?}"
        );
        for rejected in [
            format!("sha256:{}", "A".repeat(64)),
            "sha256:abc".to_owned(),
            "a".repeat(64),
            format!("sha1:{}", "a".repeat(64)),
            format!("sha256:{}/../escape", "a".repeat(63)),
        ] {
            assert!(
                object_path(one, &rejected).is_none(),
                "non-canonical digest derives no key: {rejected}"
            );
        }
    }

    /// Proves repeated identical content converges on one reference while
    /// distinct content keeps its own, in the contract's order.
    ///
    /// This convergence inside one call is the same property that makes a
    /// replayed call write the object once instead of storing it twice.
    #[test]
    fn repeated_content_converges_on_one_object_reference() {
        let mut objects = PayloadObjects::default();
        let first = objects.reference("image/png", b"one".to_vec());
        let again = objects.reference("image/png", b"one".to_vec());
        let other = objects.reference("text/plain", b"two".to_vec());
        assert_eq!(
            first, again,
            "identical bytes and media type yield one reference"
        );
        assert_ne!(first, other);
        let refs = objects.refs();
        assert_eq!(refs.len(), 2, "{refs:?}");
        assert!(
            refs.windows(2).all(|pair| pair[0] < pair[1]),
            "the published list is sorted and duplicate-free: {refs:?}"
        );
        for reference in &refs {
            reference.validate().expect("canonical");
            assert_eq!(reference.size_bytes, 3, "{reference:?}");
        }
    }

    /// Proves a payload over the fixed ceiling drops only the payload: the
    /// metadata row is kept with both payload columns null.
    #[test]
    fn oversized_payload_keeps_metadata() {
        let mut facts = facts(policy(
            GatewayCaptureMode::Payload,
            &[GatewayPayloadField::Request, GatewayPayloadField::Response],
        ));
        facts.request = Some(json!({"input": "x".repeat(GATEWAY_JSON_MAX_BYTES)}));
        let capture = CallCapture::from_facts(facts).expect("metadata is kept");
        assert_eq!(capture.payload_drop(), Some(CaptureDrop::Payload));
        assert_eq!(capture.request, None);
        assert_eq!(capture.response, None, "no partial payload is kept");
        assert!(capture.payload.payload_object_refs.is_empty());
        assert_eq!(capture.payload.attempt_count, 1);
    }

    /// Proves attempt summaries carry their kind, failure category, stable
    /// error, and duration, and the timing and refusal facts reach the row.
    #[test]
    fn attempts_and_timing_reach_the_row() {
        let mut facts = facts(policy(GatewayCaptureMode::Disabled, &[]));
        let first = facts.attempts[0].clone();
        let fallback = ModelRef::from_projection("dep-b/b").expect("model");
        facts.attempts = vec![
            AttemptRecord {
                outcome: GatewayCallOutcome::Failed,
                failure: Some(wyrd_gateway::FailureClass::Upstream),
                terminal_at: first.started_at + chrono::TimeDelta::milliseconds(40),
                ..first.clone()
            },
            AttemptRecord {
                ordinal: NonZeroU32::new(2).expect("nonzero"),
                ..first.clone()
            },
            AttemptRecord {
                ordinal: NonZeroU32::new(3).expect("nonzero"),
                deployment: ProviderDeploymentName::new("dep-b").expect("name"),
                model: fallback,
                ..first
            },
        ];
        facts.timing.admission_ms = Some(3);
        let capture = CallCapture::from_facts(facts).expect("disabled capture keeps metadata");
        let attempts = &capture.payload.attempts;
        assert_eq!(
            attempts
                .iter()
                .map(|attempt| attempt.kind)
                .collect::<Vec<_>>(),
            [
                GatewayAttemptKind::Initial,
                GatewayAttemptKind::Retry,
                GatewayAttemptKind::Fallback
            ]
        );
        assert_eq!(attempts[0].failure, Some(GatewayAttemptFailure::Upstream));
        assert_eq!(attempts[0].duration_ms, 40);
        assert!(attempts[0].error_code.is_some());
        assert_eq!(attempts[1].error_code, None);
        assert_eq!(capture.payload.timing.admission_ms, Some(3));
        assert!(!capture.payload.refused);
        assert_eq!(capture.payload_drop(), None);
        CallCapture::calls_batch(&[&capture]).expect("the row projects");
    }

    /// Proves redaction and Variant encoding keep the selected content
    /// exactly: secret keys match after lowercasing and stripping to ASCII
    /// alphanumerics, so case and separators never matter and a non-ASCII
    /// letter splits a fragment, and `token` matches only whole; a media `data` member is referenced by the first
    /// media-type member's original text even when that member is itself a
    /// data URL; nested objects and arrays, Unicode keys, explicit nulls, and
    /// exact numbers survive the encoding unchanged.
    ///
    /// # Panics
    ///
    /// Panics when any member is redacted, referenced, or encoded differently
    /// from the expected payload.
    #[test]
    fn payload_materialization_preserves_redaction_and_variant_values() {
        let reference = |kind: &str| {
            let mut objects = PayloadObjects::default();
            let bytes = super::decode_base64(IMAGE_B64).expect("the image is base64");
            objects.reference(kind, bytes)
        };
        let url = format!("data:text/plain;base64,{IMAGE_B64}");
        let value = json!({
            "X-Goog-Api-Key": CANARY,
            "Clé API-Key": CANARY,
            "Ünïcode Sécret": "visible",
            "my_ACCESS-token": CANARY,
            "To-Ken": CANARY,
            "tokens": 12,
            "tokenizer": "bpe",
            "clé": null,
            "nested": [{"Authorization": CANARY, "keep": [1, -2, 18_446_744_073_709_551_615_u64, 0.1]}],
            "source": {"format": url, "mime_type": "image/png", "data": IMAGE_B64},
            "audio": {"mimeType": "audio/wav", "format": "wav", "data": IMAGE_B64},
            "plain": {"data": IMAGE_B64},
        });
        let expected = json!({
            "X-Goog-Api-Key": REDACTED,
            "Clé API-Key": REDACTED,
            "Ünïcode Sécret": "visible",
            "my_ACCESS-token": REDACTED,
            "To-Ken": REDACTED,
            "tokens": 12,
            "tokenizer": "bpe",
            "clé": null,
            "nested": [{"Authorization": REDACTED, "keep": [1, -2, 18_446_744_073_709_551_615_u64, 0.1]}],
            "source": {"format": reference("text/plain"), "mime_type": "image/png", "data": reference("image/png")},
            "audio": {"mimeType": "audio/wav", "format": "wav", "data": reference("audio/wav")},
            "plain": {"data": IMAGE_B64},
        });
        let mut objects = PayloadObjects::default();
        let column = super::redacted_payload(value, &mut objects).expect("the payload encodes");
        assert_eq!(
            variant_cell_to_json(column.as_ref(), 0).expect("the payload renders"),
            expected
        );
        assert_eq!(objects.refs().len(), 3, "one object per content type");
        for (key, secret) in [
            ("", false),
            ("token", true),
            ("TOK_EN", true),
            ("tokens", false),
            ("xtoken", false),
            ("ppassword", true),
            ("passwor", false),
            ("user-secret", true),
            ("sécret", false),
            ("Set-Cookie", true),
            ("id", false),
        ] {
            assert_eq!(super::secret_key(key), secret, "{key}");
        }
    }

    /// Proves malformed inline base64 — a `b64_json` member, a media `data`
    /// member, and a data URL — drops the payload instead of storing the
    /// encoded text as the object's bytes, keeping the metadata row.
    ///
    /// # Panics
    ///
    /// Panics when any malformed encoding still projects a payload.
    #[test]
    fn malformed_inline_base64_drops_capture() {
        for response in [
            json!({"data": [{"b64_json": "not base64!"}]}),
            json!({"audio": {"format": "wav", "data": "%%%"}}),
            json!({"image": "data:image/png;base64,***"}),
        ] {
            let mut facts = facts(policy(
                GatewayCaptureMode::Payload,
                &[GatewayPayloadField::Response],
            ));
            facts.response = Ok(Some(response.clone()));
            let kept = CallCapture::from_facts(facts).expect("metadata is kept");
            assert_eq!(
                kept.payload_drop(),
                Some(CaptureDrop::Payload),
                "{response}"
            );
            assert_eq!(kept.response, None, "{response}");
            assert!(kept.payload.payload_object_refs.is_empty(), "{response}");
        }
    }
}

/// A recording stand-in for a pod's own Scribe, shared by every capture test.
#[cfg(test)]
pub(crate) mod recording {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use arrow::array::{Array as _, AsArray as _, RecordBatch};
    use arrow::ipc::reader::StreamReader;
    use bytes::Bytes;
    use vala_bifrost_redux::catalog::{TableRef, TableUid};
    use vala_bifrost_redux::contracts::{
        FrameAdmission, IngressPayload, Scribe, ScribeError, ScribeIngressFrame, StampedAttribution,
    };
    use wyrd_queue::variant::variant_cell_to_json;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::{Attribution, PrincipalId};
    use wyrd_spec::ids::CardUid;
    use wyrd_spec::vala::{ACT_PRINCIPAL_ID, SUB_PRINCIPAL_ID};

    use crate::scribe_outbox::{ScribeSink, ScribeTable, payload_ipc};
    use crate::state::AppState;

    /// One authorization decision the recording Scribe acknowledged on
    /// `bifrost.system.audit_log`, decoded from its frame for content checks.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct AuditDecision {
        /// Tenant whose audit history the decision was written to.
        pub(crate) tenant: DataTenantId,
        /// Request the decision was taken in.
        pub(crate) request_id: String,
        /// Audited operation.
        pub(crate) operation: String,
        /// Resource the decision was taken on.
        pub(crate) resource: String,
        /// Principal the decision was taken for; the platform audit principal
        /// when none resolved.
        pub(crate) sub_principal_id: uuid::Uuid,
        /// Stable snake-case kind tag of the subject.
        pub(crate) sub_principal_kind: String,
        /// Principal that performed the decided operation.
        pub(crate) act_principal_id: uuid::Uuid,
        /// Permission the decision evaluated.
        pub(crate) permission: String,
        /// `allowed` or `denied`.
        pub(crate) outcome: String,
        /// Credential the principal authenticated with, when recorded.
        pub(crate) credential_id: Option<uuid::Uuid>,
        /// Canonical JSON detail, when recorded.
        pub(crate) detail: Option<serde_json::Value>,
    }

    /// One frame the recording Scribe acknowledged.
    #[derive(Debug, Clone)]
    pub(crate) struct Received {
        /// Authenticated tenant of the frame.
        pub(crate) tenant: DataTenantId,
        /// Transport principal the frame was submitted under.
        pub(crate) principal: PrincipalId,
        /// Subject and actor pair Scribe stamps on each of the frame's rows,
        /// in row order: the frame's one pair, or each row's own.
        pub(crate) pairs: Vec<Attribution>,
        /// Card UIDs Scribe authorizes `card_uid` against: the frame's
        /// attributed UIDs when it carries them, otherwise its principal's
        /// signed scope.
        pub(crate) card_scope: Vec<CardUid>,
        /// Fully qualified destination table.
        pub(crate) table: String,
        /// Rows the frame carries.
        pub(crate) rows: usize,
        /// The frame's rows as one IPC stream: the stream it carried, or its
        /// canonical batches encoded.
        pub(crate) ipc: Bytes,
        /// Whether the frame carried canonical batches rather than an IPC
        /// stream for Scribe to decode.
        pub(crate) canonical: bool,
        /// Batch identity the frame was submitted under.
        pub(crate) batch_id: uuid::Uuid,
    }

    impl Received {
        /// Records `frame`'s attribution with its decoded `rows` and `ipc`.
        fn new(frame: &ScribeIngressFrame, rows: usize, ipc: Bytes) -> Self {
            Self {
                tenant: frame.authenticated_tenant,
                principal: frame.principal.id,
                pairs: Self::pairs(frame.attribution, rows, &ipc),
                card_scope: frame
                    .attributed_cards
                    .clone()
                    .or_else(|| frame.principal.card_scope().map(<[_]>::to_vec))
                    .unwrap_or_default(),
                table: frame.table.fqn(),
                rows,
                ipc,
                canonical: matches!(frame.payload, IngressPayload::Canonical(_)),
                batch_id: frame.batch_id,
            }
        }
    }

    impl Received {
        /// The pair Scribe stamps on each of `rows` rows of `ipc` under
        /// `attribution`.
        ///
        /// # Panics
        ///
        /// Panics when a row-attributed stream does not decode or a row's
        /// subject or actor is missing or not a principal id.
        fn pairs(attribution: StampedAttribution, rows: usize, ipc: &Bytes) -> Vec<Attribution> {
            let StampedAttribution::Frame(pair) = attribution else {
                return StreamReader::try_new(std::io::Cursor::new(ipc.clone()), None)
                    .expect("the row-attributed stream opens")
                    .flat_map(|batch| {
                        let batch = batch.expect("the row-attributed batch decodes");
                        let column = |name: &str| {
                            batch
                                .column_by_name(name)
                                .and_then(|column| column.as_string_opt::<i32>())
                                .expect("each row carries its principal")
                                .iter()
                                .map(|id| {
                                    id.and_then(|id| id.parse::<PrincipalId>().ok())
                                        .expect("a row's principal is a principal id")
                                })
                                .collect::<Vec<_>>()
                        };
                        column(SUB_PRINCIPAL_ID)
                            .into_iter()
                            .zip(column(ACT_PRINCIPAL_ID))
                            .map(|(sub, act)| Attribution::new(sub, act))
                            .collect::<Vec<_>>()
                    })
                    .collect();
            };
            vec![pair; rows]
        }
    }

    /// Scribe that records every capture or result submission and
    /// acknowledged frame, refusing as scripted, and decodes every audit
    /// frame it acknowledges.
    ///
    /// Audit frames share the process Scribe outbox with capture, so they are
    /// acknowledged outside the refusal script and the capture record: a
    /// capture assertion counts only what capture submitted, an audit content
    /// assertion reads [`Self::audit_decisions`], and an audit framing
    /// assertion reads [`Self::audit_frames`].
    #[derive(Default)]
    pub(crate) struct RecordingScribe {
        /// Frames acknowledged, in arrival order.
        received: Mutex<Vec<Received>>,
        /// Refusals answered to the next submissions, in order.
        refusals: Mutex<VecDeque<ScribeError>>,
        /// Batch id of every submission seen, acknowledged or not, in order.
        submitted: Mutex<Vec<uuid::Uuid>>,
        /// Audit decisions acknowledged, in arrival order.
        audit: Mutex<Vec<AuditDecision>>,
        /// Audit frames acknowledged, in arrival order.
        audit_frames: Mutex<Vec<Received>>,
    }

    impl RecordingScribe {
        /// Routes `state`'s Scribe outbox to a recording Scribe standing in
        /// for the pod's own, returning the state and the Scribe its batches
        /// land in.
        pub(crate) fn attach(state: AppState) -> (AppState, Arc<Self>) {
            let scribe = Arc::new(Self::default());
            (scribe.record(state), scribe)
        }

        /// Routes `state`'s Scribe outbox to this Scribe, so several states
        /// of one test — replicas of one tenant — land in one record.
        ///
        /// Owners built from `state` before this call keep the replaced
        /// outbox, so record before deriving any.
        ///
        /// # Panics
        /// Panics when `state` or its Bifrost shell is already shared.
        pub(crate) fn record(self: &Arc<Self>, state: AppState) -> AppState {
            let mut owners = state.into_owners_for_test();
            Arc::get_mut(&mut owners.bifrost)
                .expect("a recorded shell's Bifrost is not yet shared")
                .replace_scribe_outbox_for_test(ScribeSink::local_outbox(
                    Arc::clone(self) as _,
                    None,
                ));
            AppState::from_owners_for_test(owners)
        }

        /// Every acknowledged `bifrost.system.audit_log` row, in arrival order.
        ///
        /// Settles nothing itself: settle the outbox first, after which every
        /// staged decision is here.
        ///
        /// # Panics
        ///
        /// Panics when the audit lock is poisoned.
        pub(crate) fn audit_decisions(&self) -> Vec<AuditDecision> {
            self.audit.lock().expect("audit").clone()
        }

        /// Every acknowledged `bifrost.system.audit_log` frame, in arrival order.
        ///
        /// Settles nothing itself: settle the outbox first.
        ///
        /// # Panics
        ///
        /// Panics when the audit frame lock is poisoned.
        pub(crate) fn audit_frames(&self) -> Vec<Received> {
            self.audit_frames.lock().expect("audit frames").clone()
        }

        /// Refuses the next unscripted submission with `error`.
        ///
        /// # Panics
        ///
        /// Panics when the refusal script lock is poisoned.
        pub(crate) fn refuse_next(&self, error: ScribeError) {
            self.refusals.lock().expect("refusals").push_back(error);
        }

        /// Frames acknowledged so far.
        ///
        /// # Panics
        ///
        /// Panics when the received lock is poisoned.
        pub(crate) fn received(&self) -> Vec<Received> {
            self.received.lock().expect("received").clone()
        }

        /// Submissions seen so far, acknowledged or not.
        ///
        /// # Panics
        ///
        /// Panics when the submission lock is poisoned.
        pub(crate) fn attempts(&self) -> usize {
            self.submitted().len()
        }

        /// Batch id of every submission seen so far, in order.
        ///
        /// # Panics
        ///
        /// Panics when the submission lock is poisoned.
        pub(crate) fn submitted(&self) -> Vec<uuid::Uuid> {
            self.submitted.lock().expect("submitted").clone()
        }

        /// Rows across every acknowledged frame.
        pub(crate) fn rows(&self) -> usize {
            self.received().iter().map(|frame| frame.rows).sum()
        }

        /// Every acknowledged `bifrost.gateway.calls` row as a JSON object of
        /// its scalar columns, in arrival order; the Variant payload columns
        /// are omitted.
        ///
        /// A call's usage, cost, and pricing live only on this row and its
        /// attempt spans, so this is how a test reads what a call accounted.
        ///
        /// # Panics
        ///
        /// Panics when a call frame is not one readable Arrow IPC stream or
        /// its scalar columns cannot be written as JSON.
        pub(crate) fn calls(&self) -> Vec<serde_json::Map<String, serde_json::Value>> {
            let mut writer = arrow::json::ArrayWriter::new(Vec::new());
            for frame in self
                .received()
                .iter()
                .filter(|frame| frame.table == ScribeTable::Calls.fqn())
            {
                for batch in StreamReader::try_new(std::io::Cursor::new(frame.ipc.clone()), None)
                    .expect("the call stream opens")
                {
                    let batch = batch.expect("the call batch decodes");
                    let scalars = batch
                        .schema()
                        .fields()
                        .iter()
                        .enumerate()
                        .filter(|(_, field)| !super::is_payload_column(field.name()))
                        .map(|(index, _)| index)
                        .collect::<Vec<_>>();
                    writer
                        .write(&batch.project(&scalars).expect("scalar columns project"))
                        .expect("the call row writes as JSON");
                }
            }
            writer.finish().expect("the call rows finish");
            let json = writer.into_inner();
            if json.is_empty() {
                return Vec::new();
            }
            serde_json::from_slice(&json).expect("call rows are JSON objects")
        }

        /// Every acknowledged IPC stream as lossy text, for content checks.
        pub(crate) fn published(&self) -> String {
            self.received()
                .iter()
                .map(|frame| String::from_utf8_lossy(&frame.ipc).into_owned())
                .collect()
        }
    }

    /// Decodes every row of one `bifrost.system.audit_log` batch for `tenant`.
    ///
    /// # Panics
    ///
    /// Panics when a content column is missing, a text column is not text,
    /// `detail` is not a Variant, or a value is not parseable.
    fn decode_audit(tenant: DataTenantId, batch: &RecordBatch) -> Vec<AuditDecision> {
        let text = |name: &str, row: usize| {
            let values = batch
                .column_by_name(name)
                .unwrap_or_else(|| panic!("audit column {name}"))
                .as_string::<i32>();
            values.is_valid(row).then(|| values.value(row).to_owned())
        };
        let uuid = |value: String| uuid::Uuid::parse_str(&value).expect("audit id is a uuid");
        let detail = batch.column_by_name("detail").expect("audit column detail");
        (0..batch.num_rows())
            .map(|row| {
                let required = |name: &str| text(name, row).unwrap_or_else(|| panic!("{name}"));
                AuditDecision {
                    tenant,
                    request_id: required("wyrd_request_id"),
                    operation: required("operation"),
                    resource: required("resource"),
                    sub_principal_id: uuid(required("sub_principal_id")),
                    sub_principal_kind: required("sub_principal_kind"),
                    act_principal_id: uuid(required("act_principal_id")),
                    permission: required("permission"),
                    outcome: required("outcome"),
                    credential_id: text("credential_id", row).map(uuid),
                    detail: detail.is_valid(row).then(|| {
                        variant_cell_to_json(detail.as_ref(), row).expect("detail is a Variant")
                    }),
                }
            })
            .collect()
    }

    impl RecordingScribe {
        /// Decodes and records every decision of one audit `frame`, then
        /// acknowledges it.
        ///
        /// # Panics
        ///
        /// Panics when the frame does not hold the audit content columns or
        /// the audit lock is poisoned.
        fn acknowledge_audit(&self, frame: &ScribeIngressFrame) -> FrameAdmission {
            let ipc = &payload_ipc(&frame.payload);
            let decisions: Vec<AuditDecision> =
                StreamReader::try_new(std::io::Cursor::new(ipc.clone()), None)
                    .expect("the audit stream opens")
                    .flat_map(|batch| {
                        decode_audit(
                            frame.authenticated_tenant,
                            &batch.expect("the audit batch decodes"),
                        )
                    })
                    .collect();
            let rows = decisions.len();
            self.audit_frames
                .lock()
                .expect("audit frames")
                .push(Received::new(frame, rows, ipc.clone()));
            self.audit.lock().expect("audit").extend(decisions);
            let rows = u64::try_from(rows).unwrap_or(u64::MAX);
            FrameAdmission {
                batch_id: frame.batch_id,
                rows_accepted: rows,
                receipt_micros: 0,
                first_commit: true,
            }
        }
    }

    #[async_trait::async_trait]
    impl Scribe for RecordingScribe {
        /// Records the submission, then refuses as scripted or records
        /// `frame` and acknowledges it.
        ///
        /// # Errors
        ///
        /// Returns the next scripted refusal.
        ///
        /// # Panics
        ///
        /// Panics when the frame's rows do not encode and decode or a lock
        /// is poisoned.
        async fn ingest_frame(
            &self,
            frame: ScribeIngressFrame,
        ) -> Result<FrameAdmission, ScribeError> {
            if frame.table.fqn() == ScribeTable::AuditLog.fqn() {
                return Ok(self.acknowledge_audit(&frame));
            }
            self.submitted
                .lock()
                .expect("submitted")
                .push(frame.batch_id);
            if let Some(error) = self.refusals.lock().expect("refusals").pop_front() {
                return Err(error);
            }
            let ipc = payload_ipc(&frame.payload);
            let rows = StreamReader::try_new(std::io::Cursor::new(ipc.clone()), None)
                .expect("the capture stream opens")
                .map(|batch| batch.expect("the capture batch decodes").num_rows())
                .sum::<usize>();
            self.received
                .lock()
                .expect("received")
                .push(Received::new(&frame, rows, ipc));
            Ok(FrameAdmission {
                batch_id: frame.batch_id,
                rows_accepted: u64::try_from(rows).unwrap_or(u64::MAX),
                receipt_micros: 0,
                first_commit: true,
            })
        }

        /// Capture never resolves a table, so this always refuses.
        ///
        /// # Errors
        ///
        /// Always returns [`ScribeError::Internal`].
        async fn resolve_write_table(
            &self,
            _tenant: DataTenantId,
            _table: &TableRef,
        ) -> Result<TableUid, ScribeError> {
            Err(ScribeError::Internal {
                detail: "the recording Scribe resolves no table".to_owned(),
            })
        }
    }

    /// A Scribe that admits every frame through `inner`, holding each frame
    /// bound for `table` until `release` has a permit.
    pub(crate) struct TableGate {
        /// Records every admitted frame and answers scripted refusals.
        pub(crate) inner: Arc<RecordingScribe>,
        /// The destination whose frames are held.
        pub(crate) table: ScribeTable,
        /// Permits the held frames wait for.
        pub(crate) release: tokio::sync::Semaphore,
        /// Signalled when a held frame arrives.
        pub(crate) arrived: tokio::sync::Notify,
    }

    impl TableGate {
        /// Holds every frame bound for `table`.
        pub(crate) fn new(table: ScribeTable) -> Self {
            Self {
                inner: Arc::default(),
                table,
                release: tokio::sync::Semaphore::new(0),
                arrived: tokio::sync::Notify::new(),
            }
        }
    }

    #[async_trait::async_trait]
    impl Scribe for TableGate {
        /// Always ready.
        fn is_ready(&self) -> bool {
            true
        }

        /// Admits `frame` through the recording Scribe, after a release
        /// permit when it is bound for the held table.
        ///
        /// # Errors
        ///
        /// Returns the recording Scribe's scripted refusal.
        ///
        /// # Panics
        ///
        /// Panics when the release semaphore is closed while a held frame
        /// waits.
        async fn ingest_frame(
            &self,
            frame: ScribeIngressFrame,
        ) -> Result<FrameAdmission, ScribeError> {
            if frame.table.fqn() == self.table.fqn() {
                self.arrived.notify_one();
                self.release
                    .acquire()
                    .await
                    .expect("the release stays open")
                    .forget();
            }
            self.inner.ingest_frame(frame).await
        }

        /// Resolves through the recording Scribe.
        ///
        /// # Errors
        ///
        /// Returns the recording Scribe's resolution error.
        async fn resolve_write_table(
            &self,
            tenant: DataTenantId,
            table: &TableRef,
        ) -> Result<TableUid, ScribeError> {
            self.inner.resolve_write_table(tenant, table).await
        }
    }
}
