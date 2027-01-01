//! `OpenAI` wire format: Chat Completions, Responses, Embeddings, Images,
//! Audio and Batches.
//!
//! A caller's `OpenAI` body reaches an `OpenAI`-protocol provider unchanged,
//! so this module checks requests and reads answers without rebuilding either.
//! [`chat`] also reads a Chat Completions request for the protocols that
//! translate it, [`schema`] the JSON Schema it carries, and [`ChatChunks`] writes
//! their streams back. [`responses`] reads and writes a Responses request's.

pub(crate) mod batch;
pub(crate) mod chat;
pub(crate) mod embeddings;
pub(crate) mod media;
pub(crate) mod responses;
pub(crate) mod schema;
mod stream;
mod usage;

use serde_json::Value;
use skald_providers::{OpenAiRoute, ProviderError, ProviderResult};
use wyrd_spec::gateway::GatewayOperation;
use wyrd_spec::gateway::openai::{OpenAiError, OpenAiErrorEnvelope};

use super::UnsupportedRequest;
use crate::request::RequestJson;

pub(crate) use responses::ResponseWriter;
pub(crate) use stream::{
    ChatChunks, DONE_FRAME, chat_error_frame, chat_failed, chat_terminal, event_usage, has_content,
    responses_error_frame, responses_terminal,
};
pub(crate) use usage::{
    CHAT_USAGE_MEMBERS, RESPONSES_USAGE_MEMBERS, chat_counts, embedding_counts, responses_counts,
};

/// Checks a native `body` of `operation` before it passes through. Only
/// Embeddings bodies have bounds to check; the provider judges the rest.
///
/// # Errors
///
/// Returns what [`embeddings::check`] returns for an Embeddings body.
pub(crate) fn check(
    operation: GatewayOperation,
    body: &RequestJson,
) -> Result<(), UnsupportedRequest> {
    if operation == GatewayOperation::Embeddings {
        embeddings::check(body)?;
    }
    Ok(())
}

/// Checks the history a translated `body` of `operation` replays: that a caller
/// could have received it, whichever provider serves the call.
///
/// # Errors
///
/// Returns what [`responses::history`] returns for a Responses body, and
/// otherwise what [`chat::history`] returns.
pub(crate) fn history(
    operation: GatewayOperation,
    body: &RequestJson,
) -> Result<(), UnsupportedRequest> {
    if operation == GatewayOperation::Responses {
        responses::history(body)
    } else {
        chat::history(body)
    }
}

/// Whether a body of `operation` names its model. A batch body does not; its
/// input file names the model.
pub(crate) fn carries_model(operation: GatewayOperation) -> bool {
    operation != GatewayOperation::Batches
}

/// `OpenAI` raw route of `operation`.
///
/// # Errors
///
/// Returns [`ProviderError::VariantMismatch`] for an operation without one.
pub(crate) fn route(operation: GatewayOperation) -> ProviderResult<OpenAiRoute> {
    match operation {
        GatewayOperation::ChatCompletions => Ok(OpenAiRoute::ChatCompletions),
        GatewayOperation::Responses => Ok(OpenAiRoute::Responses),
        GatewayOperation::Embeddings => Ok(OpenAiRoute::Embeddings),
        _ => Err(ProviderError::variant_mismatch(
            "openai",
            format!("{operation:?}"),
        )),
    }
}

/// Renders the `OpenAI` error envelope `{"error": {message, type, param, code}}`.
///
/// `type` follows `status` the way `OpenAI` SDKs classify errors. Translated
/// provider refusals carry no code or parameter; gateway-originated errors
/// pass their stable Wyrd code and offending request field.
#[must_use]
pub fn openai_error_body(
    status: u16,
    message: &str,
    code: Option<&str>,
    param: Option<&str>,
) -> Value {
    let kind = match status {
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        429 => "rate_limit_error",
        400..=499 => "invalid_request_error",
        _ => "api_error",
    };
    let envelope = OpenAiErrorEnvelope {
        error: OpenAiError {
            message: message.to_owned(),
            kind: kind.to_owned(),
            param: param.map(str::to_owned),
            code: code.map(str::to_owned),
        },
    };
    serde_json::to_value(envelope).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests;
