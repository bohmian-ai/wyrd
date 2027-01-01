//! Shared entry points of one provider attempt.
//!
//! [`check`] judges whether a deployment can represent a caller body,
//! [`prepare`] builds the request it sends, and [`complete`] maps the answer
//! back to the ingress dialect with its usage. [`HttpProviderDispatch`] sends
//! the prepared request, and streamed answers relay through [`stream::relay`].
//!
//! A body already in the deployment's dialect passes through with only its
//! model rewritten to the native identifier. `OpenAI` Chat Completions
//! translates to Anthropic Messages or Google `GenerateContent`, or carries a
//! typed Jev request in its last user message. Stateless `OpenAI` Responses
//! translates to Anthropic Messages. Anything the target cannot
//! represent faithfully is rejected before dispatch rather than dropped.
//!
//! Nothing here reads a wire format: [`crate::protocols`] owns every check
//! and conversion. A deployment reaches a protocol through its provider
//! binding, whose [`Provider::protocol`](crate::providers::Provider::protocol)
//! picks the [`Wire`] each operation speaks; [`check`] then picks the request
//! form from that protocol and the ingress dialect. A rule only one provider
//! needs belongs in its binding, which this module consults; the shared
//! protocol module and its other providers stay unchanged. Streamed and
//! buffered answers both read their protocol from [`Wire`] alone.

mod http;
mod stream;

use base64::Engine as _;
use serde::Serialize;
use serde_json::Value;
use serde_json::value::{RawValue, to_raw_value};
use skald_providers::RequestBody;
use skald_spec::wire::anthropic_messages::AnthropicMessagesRequest;
use skald_spec::wire::google_generate::GoogleGenerateContentRequest;
use skald_spec::wire::jev::JevRequest;
use wyrd_spec::gateway::{GatewayOperation, VerifiedCombination};
use wyrd_spec::ids::ModelId;

use crate::credential::ProviderSecret;
use crate::engine::{AttemptUsage, JsonAnswer};
use crate::protocols::openai::media::{self, MediaRequest};
use crate::protocols::openai::{ResponseWriter, chat, responses};
use crate::protocols::usage::{TokenCounts, accounted, reported, usage_member};
use crate::protocols::{IngressDialect, UnsupportedRequest, Wire, anthropic, google, jev, openai};
use crate::request::RequestJson;
use crate::snapshot::PreparedDeployment;

pub use http::HttpProviderDispatch;

/// Request ready for one deployment.
///
/// A native request borrows the caller's body, so planning and dispatch never
/// copy it; translated requests own their typed target bodies.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Prepared<'a> {
    /// A body already in the deployment's dialect, sent unchanged except for
    /// its model; the answer returns unchanged.
    Native(NativeBody<'a>),
    /// Chat Completions or Responses translated to Anthropic Messages; the
    /// answer translates back. Boxed so the variant does not inflate every `Native`.
    Anthropic(Box<AnthropicMessagesRequest>),
    /// Chat Completions translated to Google `GenerateContent`; the answer
    /// translates back. Boxed so the variant does not inflate every `Native`.
    Google(Box<GoogleGenerateContentRequest>),
    /// A typed Jev question request with the deployment's model; the typed
    /// answer returns as Jev's own response. Boxed so the variant does not
    /// inflate every `Native`.
    Jev(Box<JevRequest>),
}

impl Prepared<'_> {
    /// The request body as compact JSON bytes.
    ///
    /// # Errors
    ///
    /// Returns the serialization error of a member serde cannot write.
    fn to_json(&self) -> serde_json::Result<Vec<u8>> {
        match self {
            Self::Native(body) => body.to_json(),
            Self::Anthropic(request) => serde_json::to_vec(request),
            Self::Google(request) => serde_json::to_vec(request),
            Self::Jev(request) => serde_json::to_vec(request),
        }
    }
}

/// A caller's native JSON object with the deployment's model applied on the wire.
///
/// The override is applied as the body serializes, never by copying it: a
/// present `model` member keeps its position with the new value, and an
/// absent one follows the caller's members. A `withheld` member is skipped, and
/// every other member serializes exactly as submitted.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct NativeBody<'a> {
    /// The caller's object body, shared by every attempt of the call.
    pub(crate) body: &'a RequestJson,
    /// The deployment's native model, when the dialect carries it in the body.
    pub(crate) model: Option<&'a str>,
    /// The top-level member the provider must not receive, as its binding
    /// decided.
    pub(crate) withheld: Option<&'static str>,
}

impl NativeBody<'_> {
    /// Serializes the body as sent upstream, as compact JSON bytes,
    /// through [`RequestJson::to_json_without`].
    ///
    /// # Errors
    ///
    /// Returns the serialization error of a member serde cannot write.
    pub(crate) fn to_json(self) -> serde_json::Result<Vec<u8>> {
        self.body.to_json_without(self.withheld, self.model)
    }
}

impl<'a> From<NativeBody<'a>> for RequestBody<'a> {
    /// The decoded body as the media encoders take it, its model still
    /// unapplied. No provider withholding a member serves media, so `withheld`
    /// is not carried over.
    fn from(body: NativeBody<'a>) -> Self {
        match body.body.tree() {
            Value::Object(members) => Self::Object {
                members,
                model: body.model,
            },
            other => Self::Json(other),
        }
    }
}

/// The upstream form [`check`] selects for a representable request, before any
/// provider payload is built.
///
/// [`Self::Native`] borrows the caller's body and the other forms carry no
/// input, except [`Self::JevChat`], which owns the decoded questions.
#[derive(Debug)]
pub(crate) enum Target<'a> {
    /// The caller's body, already in the deployment's dialect.
    Native(NativeBody<'a>),
    /// A native Jev `systemone` body for a Jev deployment.
    Jev,
    /// The Jev request carried by a Chat Completions body, decoded from the
    /// last user message's text.
    JevChat(jev::ChatQuestions),
    /// A Chat Completions body for an Anthropic deployment.
    Anthropic,
    /// A stateless Responses body for an Anthropic deployment.
    AnthropicResponses,
    /// A Chat Completions body for a Gemini or Vertex deployment.
    Google,
}

/// Checks that `body` is valid and that `deployment` can represent it for
/// `model`, and selects its upstream form without building it.
///
/// Planning runs it for each candidate before admission, unless it already
/// judged the history for the whole plan and needs only [`represent`], and
/// [`prepare`] runs it again for the dispatched attempt, so both apply one set
/// of rules. [`openai::history`] judges a replayed history before Anthropic or Google
/// translates it; a native provider judges its own.
///
/// # Errors
///
/// Returns what [`openai::history`] and [`represent`] return.
pub(crate) fn check<'a>(
    ingress: IngressDialect,
    operation: GatewayOperation,
    stream: bool,
    body: &'a RequestJson,
    deployment: &PreparedDeployment,
    model: &'a ModelId,
    media: Option<&MediaRequest>,
) -> Result<Target<'a>, UnsupportedRequest> {
    if ingress == IngressDialect::OpenAi
        && deployment.adapter.serves(operation)
        && deployment
            .provider()
            .protocol(operation)
            .translates_history()
    {
        openai::history(operation, body)?;
    }
    represent(ingress, operation, stream, body, deployment, model, media)
}

/// Checks that `deployment` can represent `body`, whose history is valid,
/// for `model` and selects its upstream form without building it.
///
/// Native bodies are borrowed and translated bodies are checked through their
/// borrowed projections, without building a target payload. Tools stream
/// through a translation only for a model the deployment has
/// [verified](wyrd_spec::gateway::ProviderDeployment::verified) them on, and
/// Responses translates only for a model verified on it. The exception is a
/// Chat Completions body for Jev: its last user message's text, joined first
/// when split across parts, is decoded into owned [`jev::ChatQuestions`].
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] for an operation the adapter does not carry,
/// a native body sent to a different dialect, streaming of an operation that
/// does not stream, a member the provider [would
/// ignore](crate::providers::Provider::withheld), a `stream` member that disagrees with `stream`, a `media`
/// route or file set [`media::validate`] rejects, or any translated feature
/// without a faithful target representation. Images and Audio pass through
/// only to `OpenAI`-protocol adapters, as do Batches lifecycle bodies. Jev
/// `systemone` bodies reach only Jev deployments; a Chat Completions body
/// reaches Jev only as the typed Jev request in its last user message.
pub(crate) fn represent<'a>(
    ingress: IngressDialect,
    operation: GatewayOperation,
    stream: bool,
    body: &'a RequestJson,
    deployment: &PreparedDeployment,
    model: &'a ModelId,
    media: Option<&MediaRequest>,
) -> Result<Target<'a>, UnsupportedRequest> {
    let verified = |combination| deployment.verified(model, combination);
    let tool_stream = verified(VerifiedCombination::StreamedChatTools);
    let parallel_tool_stream = verified(VerifiedCombination::StreamedParallelChatTools);
    let stateless = verified(VerifiedCombination::StatelessResponses);
    let model = model.as_str();
    media::validate(operation, media, body)?;
    if stream {
        streams(operation)?;
    }
    if ingress.streams_in_body()
        && body
            .member("stream")
            .and_then(|member| member.as_bool())
            .unwrap_or(false)
            != stream
    {
        return Err(UnsupportedRequest::new(
            "stream",
            "must match the call's streaming mode",
        ));
    }
    let provider = deployment.provider();
    let accepted = deployment
        .adapter
        .serves(operation)
        .then(|| provider.protocol(operation))
        .filter(|wire| wire.dialects(operation).contains(&ingress.public()))
        .filter(|_| !provider.refuses(ingress));
    let Some(wire) = accepted else {
        return Err(refused_dialect(ingress, operation, deployment));
    };
    let translated = ingress == IngressDialect::OpenAi;
    match wire {
        Wire::OpenAi | Wire::OpenAiResponses | Wire::OpenAiEmbeddings | Wire::OpenAiMedia => {
            openai::check(operation, body)?;
            let model = openai::carries_model(operation).then_some(model);
            let native = native(body, model)?;
            Ok(Target::Native(NativeBody {
                withheld: provider.withheld(operation, body)?,
                ..native
            }))
        }
        Wire::Jev if translated => Ok(Target::JevChat(jev::chat_questions(&chat::view(body)?)?)),
        Wire::Jev => {
            jev::check(body, model)?;
            Ok(Target::Jev)
        }
        Wire::GoogleDecisions => {
            google::decisions::check(body, model)?;
            Ok(Target::Native(native(body, Some(model))?))
        }
        Wire::Anthropic if translated && operation == GatewayOperation::Responses => {
            anthropic::responses::check(body, stateless)?;
            Ok(Target::AnthropicResponses)
        }
        Wire::Anthropic if translated => {
            anthropic::check(body, tool_stream)?;
            Ok(Target::Anthropic)
        }
        Wire::Anthropic => Ok(Target::Native(native(body, Some(model))?)),
        Wire::Google if translated => {
            google::check(body, parallel_tool_stream)?;
            Ok(Target::Google)
        }
        Wire::Google => Ok(Target::Native(native(body, None)?)),
    }
}

/// The rejection of an `ingress` body that `deployment` does not accept for
/// `operation`: the operation itself for the `OpenAI` dialect, whose routes
/// reach every adapter, else the native body.
fn refused_dialect(
    ingress: IngressDialect,
    operation: GatewayOperation,
    deployment: &PreparedDeployment,
) -> UnsupportedRequest {
    if ingress == IngressDialect::OpenAi {
        return unsupported_operation(operation, deployment);
    }
    UnsupportedRequest::new(
        "body",
        format!(
            "a native {} request cannot be sent to the {} adapter",
            ingress.name(),
            deployment.provider_name()
        ),
    )
}

/// Checks that `operation` may answer as a stream.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming `stream` when it always answers whole.
pub(crate) fn streams(operation: GatewayOperation) -> Result<(), UnsupportedRequest> {
    if operation.streams() {
        Ok(())
    } else {
        Err(UnsupportedRequest::new(
            "stream",
            format!("{operation:?} does not stream"),
        ))
    }
}

/// Builds the upstream request of `body` for `model` on `deployment`, for
/// the attempt being dispatched.
///
/// Pure and deterministic: [`check`] selects the form and applies every
/// representability rule, then only that form is built, and nothing is kept
/// once the attempt ends. A native request only borrows `body`, so it is
/// never copied.
///
/// # Errors
///
/// Returns what [`check`] returns, or names `body` when a checked body does
/// not decode as its owned request.
pub(crate) fn prepare<'a>(
    ingress: IngressDialect,
    operation: GatewayOperation,
    stream: bool,
    body: &'a RequestJson,
    deployment: &PreparedDeployment,
    model: &'a ModelId,
    media: Option<&MediaRequest>,
) -> Result<Prepared<'a>, UnsupportedRequest> {
    Ok(
        match check(ingress, operation, stream, body, deployment, model, media)? {
            Target::Native(native) => Prepared::Native(native),
            Target::Jev => Prepared::Jev(Box::new(jev::request(body, model.as_str())?)),
            Target::JevChat(questions) => {
                Prepared::Jev(Box::new(jev::chat_request(questions, model.as_str())))
            }
            Target::Anthropic => Prepared::Anthropic(Box::new(anthropic::request(
                chat::request(body)?,
                model.as_str(),
            )?)),
            Target::AnthropicResponses => Prepared::Anthropic(Box::new(
                anthropic::responses::request(responses::request(body)?, model.as_str())?,
            )),
            Target::Google => Prepared::Google(Box::new(google::request(chat::request(body)?)?)),
        },
    )
}

/// A successful provider answer as the adapter receives it: text not yet
/// validated as JSON.
#[derive(Debug)]
pub(crate) enum Answer {
    /// Answer of a native passthrough, returned unchanged.
    Native(String),
    /// Answer of a request the adapter built, which its protocol decodes.
    Typed(String),
}

/// The form a caller reads a buffered answer in.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Caller<'a> {
    /// The provider's own.
    Native,
    /// A chat completion translated from the provider's.
    Chat,
    /// A Responses object translated from the provider's, answering this body.
    Responses(&'a RequestJson),
}

/// Why a successful provider answer does not complete the attempt.
#[derive(Debug)]
pub(crate) enum Unmapped {
    /// Native answer text that is not JSON at all, or a typed answer that is
    /// not its protocol's, either of which may succeed at another deployment.
    Undecodable(serde_json::Error),
    /// An answer the ingress dialect cannot represent, with the usage that
    /// could be read.
    Unrepresentable(AttemptUsage),
}

/// Maps a successful provider answer to the ingress dialect and extracts its
/// usage.
///
/// Native answer text is validated in the same single pass that reads its
/// usage, read as `wire`, and its bytes return unchanged. When `capture`
/// selects it, that pass is its whole decode, returned for the capture
/// projection; otherwise only its usage member is decoded, under the same
/// rules. Every other answer returns no decoded copy; its usage is judged
/// before the rest is decoded, so malformed usage leaves usage unknown and the
/// answer intact. Typed Anthropic and Google answers translate to a chat
/// completion, serialized once and named `id` when the provider supplies no
/// usable identifier, or, for a Responses `caller`, an Anthropic answer to the
/// response `id`. A typed Jev answer returns as Jev's own response with its
/// usage, or, for a Chat `caller`, as a
/// chat completion whose content is that answer's JSON.
///
/// # Errors
///
/// Returns [`Unmapped::Undecodable`] for native text that is not one JSON
/// value and for a typed answer that does not decode. Returns
/// [`Unmapped::Unrepresentable`] with the usage that could be read for native
/// JSON a value decode rejects, such as an out-of-range number or excess
/// nesting, when a translated answer carries content, a finish state, or a
/// shape the ingress dialect cannot represent, or when `wire` is one no typed
/// request is built for.
pub(crate) fn complete(
    response: Answer,
    wire: Wire,
    caller: Caller<'_>,
    capture: bool,
    id: &str,
    model: &str,
) -> Result<(JsonAnswer, AttemptUsage, Option<Value>), Unmapped> {
    let text = match response {
        Answer::Native(text) => return native_answer(text, wire, capture),
        Answer::Typed(text) => text,
    };
    let answer: Value = serde_json::from_str(&text).map_err(Unmapped::Undecodable)?;
    let counts = reported(wire, &answer);
    if let (Wire::Anthropic, Caller::Responses(body)) = (wire, caller) {
        let native = anthropic::answer(answer).map_err(Unmapped::Undecodable)?;
        let writer = ResponseWriter::for_body(body, id.to_owned(), model);
        let response = anthropic::responses::response(native, counts.as_ref(), &writer);
        let completed = response
            .as_ref()
            .is_none_or(|response| response["status"] == "completed");
        let (body, usage, decoded) = translated(accounted(counts), response)?;
        let body = if completed { body } else { body.cut_short() };
        return Ok((body, usage, decoded));
    }
    let chat = counts.as_ref().map(TokenCounts::chat);
    let usage = accounted(counts);
    let completion = match wire {
        Wire::Anthropic => {
            anthropic::answer(answer).map(|native| anthropic::response(native, chat, model))
        }
        Wire::Google => {
            google::answer(answer).map(|native| google::response(native, chat, id, model))
        }
        Wire::Jev => {
            let answer = jev::answer(answer, chat.is_some()).map_err(Unmapped::Undecodable)?;
            if !matches!(caller, Caller::Chat) {
                return translated(usage, Some(answer));
            }
            Ok(jev::chat_response(&answer, chat, id))
        }
        Wire::OpenAi
        | Wire::OpenAiResponses
        | Wire::OpenAiEmbeddings
        | Wire::OpenAiMedia
        | Wire::GoogleDecisions => Ok(None),
    }
    .map_err(Unmapped::Undecodable)?;
    translated(usage, completion)
}

/// The result of a translated `answer` with its `usage`, serialized once.
///
/// # Errors
///
/// Returns [`Unmapped::Unrepresentable`] with `usage` for an answer that did
/// not translate or cannot be serialized.
fn translated(
    usage: AttemptUsage,
    answer: Option<impl Serialize>,
) -> Result<(JsonAnswer, AttemptUsage, Option<Value>), Unmapped> {
    match answer.and_then(|answer| to_raw_value(&answer).ok()) {
        Some(answer) => Ok((answer.into(), usage, None)),
        None => Err(Unmapped::Unrepresentable(usage)),
    }
}

/// Validates native answer `text` once while reading its `wire` usage: as a
/// whole [`Value`] when `capture` selects it, otherwise through
/// [`usage_member`].
///
/// A value decode accepts only text a [`RawValue`] accepts, so a decoded
/// answer is checked JSON. Only a rejected answer is scanned again, to tell
/// text that is not JSON from JSON a value decode refuses.
///
/// # Errors
///
/// Returns [`Unmapped::Undecodable`] when `text` is not one JSON value, and
/// [`Unmapped::Unrepresentable`] with no usage for JSON a value decode
/// rejects.
fn native_answer(
    text: String,
    wire: Wire,
    capture: bool,
) -> Result<(JsonAnswer, AttemptUsage, Option<Value>), Unmapped> {
    let read = if capture {
        serde_json::from_str::<Value>(&text)
            .map(|body| (accounted(reported(wire, &body)), Some(body)))
    } else {
        usage_member(wire, &text).map(|member| {
            let counts = member.and_then(|member| wire.counts(&member));
            (accounted(counts), None)
        })
    };
    match read {
        Ok((usage, decoded)) => Ok((JsonAnswer::validated(text), usage, decoded)),
        Err(_) => match serde_json::from_str::<&RawValue>(&text) {
            Err(error) => Err(Unmapped::Undecodable(error)),
            Ok(_) => Err(Unmapped::Unrepresentable(AttemptUsage::default())),
        },
    }
}

/// Renders a non-success provider answer for the caller.
///
/// Every exact occurrence of the attempt's resolved `credential` is removed
/// from the raw text and again from every decoded JSON string and key, so a
/// provider echoing it, even behind JSON escapes, never relays it; a body
/// holding it as valid base64, in a JSON string, key, or non-JSON body, relays
/// only its status. Native
/// answers keep the remaining provider body (non-JSON text becomes a JSON
/// string); translated answers become the `OpenAI` error envelope carrying the
/// provider's message, read as the `translated` protocol it answered in.
pub(crate) fn refusal(
    translated: Option<Wire>,
    status: u16,
    body: &str,
    credential: Option<&ProviderSecret>,
) -> Value {
    let secret = credential
        .map(ProviderSecret::expose)
        .filter(|secret| !secret.is_empty());
    let body = secret.map_or_else(|| body.to_owned(), |secret| body.replace(secret, ""));
    let parsed = serde_json::from_str::<Value>(&body)
        .ok()
        .map(|value| match secret {
            Some(secret) => without_secret(value, secret),
            None => value,
        });
    // An encoded credential cannot be removed without guessing at the
    // provider's content, so only the status is relayed.
    if secret.is_some_and(|secret| match &parsed {
        Some(value) => holds_encoded_secret(value, secret),
        None => encodes_secret(&body, secret),
    }) {
        return openai::openai_error_body(
            status,
            &format!("upstream provider answered HTTP {status}"),
            None,
            None,
        );
    }
    let Some(wire) = translated else {
        return parsed.unwrap_or(Value::String(body));
    };
    let message = parsed
        .as_ref()
        .and_then(|value| wire.refusal_message(value))
        .map_or_else(
            || format!("upstream provider answered HTTP {status}"),
            str::to_owned,
        );
    openai::openai_error_body(status, &message, None, None)
}

/// Removes every exact occurrence of `secret` from the decoded strings and
/// object keys of `value`.
///
/// The value is edited in place: only a string or an object's keys holding
/// `secret` are rebuilt, so secret-free content keeps its allocations.
pub(crate) fn without_secret(mut value: Value, secret: &str) -> Value {
    remove_secret(&mut value, secret);
    value
}

/// Removes `secret` from `value` in place, as [`without_secret`] does.
fn remove_secret(value: &mut Value, secret: &str) {
    match value {
        Value::String(text) if text.contains(secret) => *text = text.replace(secret, ""),
        Value::Array(items) => {
            for item in items {
                remove_secret(item, secret);
            }
        }
        Value::Object(object) => {
            if object.keys().any(|key| key.contains(secret)) {
                *object = std::mem::take(object)
                    .into_iter()
                    .map(|(key, item)| (key.replace(secret, ""), item))
                    .collect();
            }
            for item in object.values_mut() {
                remove_secret(item, secret);
            }
        }
        _ => {}
    }
}

/// Whether any string or object key in `value`, read as standard base64 or
/// as the content of a base64 `data:` URL, decodes to bytes holding the
/// non-empty `secret`.
///
/// Selected capture decodes inline binary content into governed objects and
/// retains member names in canonical JSON, so a credential encoded as valid
/// base64 survives [`without_secret`]. Every string and key is judged, a
/// superset of capture's inline binary shapes, so a new shape there cannot
/// silently escape this judgment.
pub(crate) fn holds_encoded_secret(value: &Value, secret: &str) -> bool {
    match value {
        Value::String(text) => encodes_secret(text, secret),
        Value::Array(items) => items.iter().any(|item| holds_encoded_secret(item, secret)),
        Value::Object(object) => object
            .iter()
            .any(|(key, item)| encodes_secret(key, secret) || holds_encoded_secret(item, secret)),
        _ => false,
    }
}

/// Whether `text`, read as standard base64 or as the content of a base64
/// `data:` URL, decodes to bytes holding the non-empty `secret`.
fn encodes_secret(text: &str, secret: &str) -> bool {
    if secret.is_empty() {
        return false;
    }
    let encoded = text
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(";base64,"))
        .map_or(text, |(_, encoded)| encoded);
    // Base64 decodes at most three bytes per four characters, so text too
    // short to hold the secret is judged without decoding it.
    if encoded.len().saturating_mul(3) < secret.len().saturating_mul(4) {
        return false;
    }
    base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .is_ok_and(|bytes| {
            bytes
                .windows(secret.len())
                .any(|window| window == secret.as_bytes())
        })
}

/// Rejection of `operation` on `deployment`.
fn unsupported_operation(
    operation: GatewayOperation,
    deployment: &PreparedDeployment,
) -> UnsupportedRequest {
    UnsupportedRequest::new(
        "operation",
        format!(
            "{operation:?} is not supported by the {} adapter",
            deployment.provider_name()
        ),
    )
}

/// Borrows a native body, applying `model` when the dialect carries it in the
/// body.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] for a non-object body.
fn native<'a>(
    body: &'a RequestJson,
    model: Option<&'a str>,
) -> Result<NativeBody<'a>, UnsupportedRequest> {
    if !body.is_object() {
        return Err(UnsupportedRequest::new("body", "must be a JSON object"));
    }
    Ok(NativeBody {
        body,
        model,
        withheld: None,
    })
}

#[cfg(test)]
pub(crate) mod tests;
