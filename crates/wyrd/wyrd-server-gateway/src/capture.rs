//! Opt-in analytical capture of terminal gateway calls into Bifrost.
//!
//! After a call's accounting settles, [`CallCapture`] projects its terminal
//! facts under the policy admitted with the call into one
//! `bifrost.gateway.calls` row and one linked GenAI span per attempt, applying
//! mandatory secret redaction and binary-content references to any selected
//! payload. Once every referenced object is persisted, the capture is staged
//! on the process [`wyrd_server_outbox::ScribeOutbox`], which owns its
//! encoding and delivery. Capture holds no token, evaluates no permission,
//! and writes no audit decision; payload resolution and object persistence
//! are bounded by the call's deadline, and no outcome ever changes the call.
//!
//! Non-content metadata is recorded under every policy, including a disabled
//! one: a payload that is not selected, cannot be encoded, or cannot be
//! persisted leaves both payload columns null while the row is still staged.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::collections::BTreeSet;

use arrow::array::ArrayRef;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use wyrd_gateway::{AttemptRecord, FailureClass, IngressDialect, MediaRequest, UploadContent};
use wyrd_queue::variant::EncodedVariant;
use wyrd_runtime::resources::ByteCharge;
use wyrd_spec::DataTenantId;
use wyrd_spec::accounting::Decimal;
use wyrd_spec::auth::Attribution;
use wyrd_spec::gateway::{
    CurrencyCode, GATEWAY_CALL_ATTEMPTS_MAX, GATEWAY_JSON_MAX_BYTES, GatewayAccountingEntryV1,
    GatewayAttemptFailure, GatewayAttemptKind, GatewayAttemptSpanFieldsV1, GatewayCallAttemptV1,
    GatewayCallId, GatewayCallOutcome, GatewayCallPayloadV1, GatewayCallTimingV1,
    GatewayCaptureMode, GatewayCapturePolicy, GatewayOperation, GatewayPayloadField,
    GatewayUsageAmount, ModelRef,
};
use wyrd_spec::request_id::RequestId;
use wyrd_spec::trace::TraceContext;

use wyrd_server_outbox::capture::{CallCapture, CaptureDrop, PayloadObjects, operation_name};

use super::GatewayRecorder;
use wyrd_server_outbox::GatewayCallContext;

/// Value substituted for a redacted secret.
const REDACTED: &str = "[REDACTED]";

/// Normalized key fragments whose values are never captured: credentials, and
/// the opaque signatures Google attaches to calls and thoughts.
///
/// Keys are lowercased and stripped to ASCII alphanumerics first, so
/// `x-goog-api-key`, `apiKey`, and `api_key` all match `apikey`, and
/// `thought_signature` and `thoughtSignature` both match `thoughtsignature`.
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
    "thoughtsignature",
];

/// Terminal facts of one admitted call, owned so capture can outlive it.
pub struct CallFacts {
    /// Logical call.
    pub(crate) call_id: GatewayCallId,
    /// Verified tenant.
    pub tenant: DataTenantId,
    /// Subject and actor pair the call was performed under, which Scribe
    /// stamps as the row's managed attribution.
    pub attribution: Attribution,
    /// Request that admitted the call, which both publications carry.
    pub request_id: RequestId,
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
    pub outcome: GatewayCallOutcome,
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
    pub attempts: Vec<AttemptRecord>,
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
    pub request: Option<Value>,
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

/// Projects `facts` into the exact version-1 row and attempt spans.
///
/// # Errors
///
/// Returns [`CaptureDrop::Invalid`] when the row or a span violates its
/// contract.
pub fn call_capture_from_facts(facts: CallFacts) -> Result<CallCapture, CaptureDrop> {
    let mut objects = facts.objects;
    let payloads = selected_payloads(&facts.policy, facts.request, facts.response, &mut objects);
    let ((request, response), payload_drop) = match payloads {
        Ok(payloads) => (payloads, None),
        Err(drop) => {
            objects = PayloadObjects::default();
            ((None, None), Some(drop))
        }
    };
    let (usage, cost, currency, pricing_versions) = call_totals(&facts.entries);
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
    let attempts = attempt_rows(&facts.attempts, &spans, &facts.requested);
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
    Ok(CallCapture {
        tenant: facts.tenant,
        operation: facts.operation,
        payload,
        request,
        response,
        objects,
        awaited: None,
        payload_drop,
        spans,
        attribution: facts.attribution,
        subject: facts.subject,
        trace: facts.trace,
        custody: facts.custody,
    })
}

/// Encodes the `request` and `response` payloads `policy` selects, redacted,
/// collecting substituted binary content into `objects`.
///
/// # Errors
///
/// Returns the drop `response` already carries, selected or not, or that of
/// [`redacted_payload`]; `objects` may then hold content no payload refers to,
/// which the caller discards.
fn selected_payloads(
    policy: &GatewayCapturePolicy,
    request: Option<Value>,
    response: Result<Option<Value>, CaptureDrop>,
    objects: &mut PayloadObjects,
) -> Result<(Option<ArrayRef>, Option<ArrayRef>), CaptureDrop> {
    let request = selects(policy, GatewayPayloadField::Request)
        .then_some(request)
        .flatten()
        .map(|value| redacted_payload(value, objects))
        .transpose()?;
    let response = selects(policy, GatewayPayloadField::Response)
        .then_some(response?)
        .flatten()
        .map(|value| redacted_payload(value, objects))
        .transpose()?;
    Ok((request, response))
}

/// Usage, cost, currency, and pricing versions of the call entry in `entries`;
/// all empty when accounting appended none.
fn call_totals(
    entries: &[GatewayAccountingEntryV1],
) -> (
    Option<Vec<GatewayUsageAmount>>,
    Option<Decimal>,
    Option<CurrencyCode>,
    BTreeSet<String>,
) {
    entries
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
        .unwrap_or_default()
}

/// Row entries of the first [`GATEWAY_CALL_ATTEMPTS_MAX`] `attempts`, each
/// priced from the provider and span at its own index in `spans`. A later
/// attempt is a retry when it used the `requested` model, else a fallback.
fn attempt_rows(
    attempts: &[AttemptRecord],
    spans: &[(&'static str, GatewayAttemptSpanFieldsV1)],
    requested: &ModelRef,
) -> Vec<GatewayCallAttemptV1> {
    attempts
        .iter()
        .zip(spans)
        .take(GATEWAY_CALL_ATTEMPTS_MAX)
        .map(|(attempt, (provider, span))| GatewayCallAttemptV1 {
            ordinal: attempt.ordinal,
            kind: if attempt.ordinal.get() == 1 {
                GatewayAttemptKind::Initial
            } else if attempt.model == *requested {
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
        .collect()
}

/// Counts and logs one capture outcome, and records it in `tenant`'s
/// recording health on `recorder`. The call is unaffected either way.
///
/// `Ok` is a row staged with every selected payload; [`CaptureDrop::Payload`],
/// [`CaptureDrop::Storage`], and [`CaptureDrop::Unavailable`] are a row
/// staged without its payload; [`CaptureDrop::Shed`], [`CaptureDrop::Invalid`]
/// and [`CaptureDrop::Projection`] are a row lost. The capture metric's
/// `outcome` is `staged` or the drop reason either way.
pub fn record(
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
pub async fn request_content(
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
pub fn selects(policy: &GatewayCapturePolicy, field: GatewayPayloadField) -> bool {
    policy.mode == GatewayCaptureMode::Payload && policy.payload_fields.contains(&field)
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

/// Replaces credentials, opaque signatures and inline binary content throughout
/// `value`.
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

/// Whether `key` names a credential or an opaque signature: lowercased and stripped to ASCII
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
        IngressDialect::AnthropicMessages(_) => "anthropic_messages".to_owned(),
        IngressDialect::GeminiGenerateContent => "gemini_generate_content".to_owned(),
        IngressDialect::VertexGenerateContent => "vertex_generate_content".to_owned(),
        IngressDialect::Jev => "jev_systemone".to_owned(),
        IngressDialect::GeminiDecisions => "gemini_decisions".to_owned(),
    }
}

/// Stable error code the caller received for a non-successful `outcome`.
pub fn error_code(outcome: GatewayCallOutcome) -> Option<String> {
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

#[cfg(any(test, feature = "test-support"))]
pub mod capture_fixtures {
    //! Reusable capture facts and policy builders for outbox tests.

    use std::collections::BTreeSet;
    use std::num::{NonZeroU32, NonZeroU64};

    use chrono::{DateTime, TimeDelta, Utc};
    use serde_json::json;
    use wyrd_gateway::{AttemptRecord, AttemptUsage, IngressDialect};
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::{Attribution, PrincipalId};
    use wyrd_spec::gateway::{
        GatewayCallId, GatewayCallOutcome, GatewayCallTimingV1, GatewayCaptureMode,
        GatewayCapturePolicy, GatewayOperation, GatewayPayloadField, ModelRef,
    };
    use wyrd_spec::ids::ProviderDeploymentName;

    use super::{CallFacts, PayloadObjects};

    /// Secret planted under credential-shaped keys; must never be persisted.
    pub const CANARY: &str = "sk-capture-canary-7f3a";

    /// Base64 image content that must become a reference.
    pub const IMAGE_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

    /// Capture policy of `mode` selecting `fields`.
    ///
    /// # Panics
    /// Never panics: policy version `3` is non-zero.
    #[must_use]
    pub fn policy(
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
    #[must_use]
    pub fn facts(policy: GatewayCapturePolicy) -> CallFacts {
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

    /// Terminal facts of one payload-free call for `requested` that `tenant`
    /// was refused at `started_at`, for reads over past hours.
    ///
    /// # Panics
    /// Panics when a static fixture value is invalid.
    #[must_use]
    pub fn refused_facts(
        tenant: DataTenantId,
        requested: ModelRef,
        started_at: DateTime<Utc>,
    ) -> CallFacts {
        CallFacts {
            tenant,
            requested,
            resolved: None,
            started_at,
            terminal_at: started_at + TimeDelta::milliseconds(250),
            outcome: GatewayCallOutcome::Failed,
            error_code: Some("WYRD_GATEWAY_429_LIMIT_EXCEEDED".to_owned()),
            refused: true,
            attempts: Vec::new(),
            request: None,
            response: Ok(None),
            ..facts(policy(GatewayCaptureMode::Metadata, &[]))
        }
    }
}

#[cfg(test)]
pub mod tests {
    use std::num::NonZeroU32;

    use arrow::array::{Array, AsArray as _};
    use bifrost_oracle::tables::gateway::{REQUEST_PAYLOAD, RESPONSE_PAYLOAD};
    use serde_json::json;
    use wyrd_gateway::{AttemptRecord, MediaRequest, OpenAiMediaRoute, UploadContent, UploadFile};
    use wyrd_queue::variant::variant_cell_to_json;
    use wyrd_server_outbox::ScribeTable;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::gateway::{
        GATEWAY_JSON_MAX_BYTES, GatewayAttemptFailure, GatewayAttemptKind, GatewayCallOutcome,
        GatewayCaptureMode, GatewayPayloadField, ModelRef,
    };
    use wyrd_spec::ids::ProviderDeploymentName;
    use wyrd_tonic::otlp::common::v1::any_value::Value as AnyValueKind;

    use super::capture_fixtures::{CANARY, IMAGE_B64, facts, policy};
    use super::{
        ArrayRef, CallCapture, CaptureDrop, EncodedVariant, PayloadObjects, REDACTED,
        call_capture_from_facts, request_content,
    };
    use wyrd_server_outbox::capture::object_path;

    /// Proves `Metadata` writes a row with null payload and correlation
    /// columns plus one linked attempt span whose trace id is the call id.
    ///
    /// # Panics
    /// Panics when a fixture fails to build or an assertion fails.
    #[test]
    fn metadata_capture_projects_row_and_linked_spans() {
        let capture = call_capture_from_facts(facts(policy(GatewayCaptureMode::Metadata, &[])))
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
        let single = call_capture_from_facts(facts(policy(GatewayCaptureMode::Metadata, &[])))
            .expect("metadata projects");
        let mut retried = facts(policy(GatewayCaptureMode::Metadata, &[]));
        let template = retried.attempts.remove(0);
        retried.attempts = (1..=3)
            .map(|ordinal| AttemptRecord {
                ordinal: NonZeroU32::new(ordinal).expect("ordinal"),
                ..template.clone()
            })
            .collect();
        let retried = call_capture_from_facts(retried).expect("metadata projects");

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
        let capture = call_capture_from_facts(facts).expect("metadata projects");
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
        let capture = call_capture_from_facts(facts).expect("metadata projects");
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
        let payload = call_capture_from_facts(facts(policy(GatewayCaptureMode::Payload, &both)))
            .expect("payload projects");
        let metadata = call_capture_from_facts(facts(policy(GatewayCaptureMode::Metadata, &[])))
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
        let capture = call_capture_from_facts(facts(policy(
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

    /// Proves a request and a response selected for capture both keep their tool
    /// calls and lose the opaque signatures on them, in the spelling of either
    /// dialect.
    #[test]
    fn payload_capture_redacts_opaque_signatures_in_both_directions() {
        let signed = |signature: &str| {
            json!({
                "tool_calls": [{"id": "g1", "extra_content": {"google": {"thought_signature": signature}}}],
                "parts": [{"functionCall": {"name": "weather"}, "thoughtSignature": signature}],
            })
        };
        let mut facts = facts(policy(
            GatewayCaptureMode::Payload,
            &[GatewayPayloadField::Request, GatewayPayloadField::Response],
        ));
        facts.request = Some(signed(CANARY));
        facts.response = Ok(Some(signed(CANARY)));
        let capture = call_capture_from_facts(facts).expect("payload projects");
        for payload in [&capture.request, &capture.response] {
            let payload = payload.as_ref().expect("selected");
            assert_eq!(
                variant_cell_to_json(payload.as_ref(), 0).expect("the payload renders"),
                signed(REDACTED)
            );
        }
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
        let capture = call_capture_from_facts(facts).expect("metadata is kept");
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
        let capture = call_capture_from_facts(facts).expect("disabled capture keeps metadata");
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
            let kept = call_capture_from_facts(facts).expect("metadata is kept");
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
