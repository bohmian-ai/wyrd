//! Gemini Decisions request bounds and usage.
//!
//! Decisions bodies and answers pass through natively and never stream.

use serde_json::Value;
use skald_spec::wire::google_decisions::{GoogleDecisionsRequestView, GoogleDecisionsUsage};

use crate::protocols::UnsupportedRequest;
use crate::protocols::usage::{TokenCounts, TokenSubsets, typed};
use crate::request::RequestJson;

/// Checks a native Decisions `body` on its borrowed projection, applying the
/// documented Google bounds with the deployment's native `model`; the body
/// itself then forwards natively, never decoded into an owned request.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming `body` when it is not a Decisions
/// request (unknown members, generation options and tools included), or the
/// member that breaks a documented bound.
pub(crate) fn check(body: &RequestJson, model: &str) -> Result<(), UnsupportedRequest> {
    let mut request = body.view::<GoogleDecisionsRequestView>().map_err(|error| {
        UnsupportedRequest::new("body", format!("is not a valid Decisions request: {error}"))
    })?;
    request.model = model;
    request
        .validate()
        .map_err(|error| UnsupportedRequest::new(error.field, error.reason))
}

/// Token counts of a Decisions usage `object`, or `None` when it does not
/// decode, overflows, or reports a total other than its input plus output. A
/// total Google leaves out contradicts nothing.
pub(crate) fn counts(object: &Value) -> Option<TokenCounts> {
    let (usage, json) = typed::<GoogleDecisionsUsage>(object)?;
    TokenCounts::new(
        usage.total_input_tokens,
        Some(usage.total_output_tokens),
        usage.total_tokens,
        TokenSubsets::default(),
        json,
    )
}
