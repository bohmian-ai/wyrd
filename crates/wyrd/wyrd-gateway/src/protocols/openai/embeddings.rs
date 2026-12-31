//! `OpenAI` Embeddings request bounds and answer fidelity.
//!
//! Embeddings bodies and answers pass through natively, so this module only
//! checks the request before it is sent and the answer against that request.

use base64::Engine as _;
use serde_json::Value;
use skald_spec::wire::openai_embeddings::{OpenAiEmbeddingsInputView, OpenAiEmbeddingsRequestView};

use crate::protocols::UnsupportedRequest;
use crate::request::RequestJson;

/// Largest number of inputs one embeddings request may carry: the `OpenAI`
/// per-request maximum, so a compatible provider never receives a batch the
/// protocol does not define.
const MAX_EMBEDDING_INPUTS: usize = 2048;

/// Validates an `OpenAI` embeddings body before it passes through unchanged.
///
/// The body decodes through the borrowed projection of the typed Skald
/// request, so input is a string, a token array, or a batch of either, and no
/// input text is copied; a batch keeps its order because the body
/// is forwarded as submitted and the provider answers per index.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming `body` when it is not an embeddings
/// request, `input` when it is empty, carries an empty item, or exceeds
/// [`MAX_EMBEDDING_INPUTS`], `dimensions` when it is zero, and
/// `encoding_format` for a format other than `float` or `base64`.
pub(crate) fn check(body: &RequestJson) -> Result<(), UnsupportedRequest> {
    let request = body
        .view::<OpenAiEmbeddingsRequestView>()
        .map_err(|error| {
            UnsupportedRequest::new(
                "body",
                format!("is not a valid embeddings request: {error}"),
            )
        })?;
    let (count, empty_item) = inputs(&request.input);
    if count == 0 || empty_item {
        return Err(UnsupportedRequest::new(
            "input",
            "must carry at least one non-empty item",
        ));
    }
    if count > MAX_EMBEDDING_INPUTS {
        return Err(UnsupportedRequest::new(
            "input",
            format!("must carry at most {MAX_EMBEDDING_INPUTS} items"),
        ));
    }
    if request.dimensions == Some(0) {
        return Err(UnsupportedRequest::new("dimensions", "must be positive"));
    }
    if request
        .encoding_format
        .is_some_and(|format| !matches!(format, "float" | "base64"))
    {
        return Err(UnsupportedRequest::new(
            "encoding_format",
            "must be float or base64",
        ));
    }
    Ok(())
}

/// Counts the items of an embeddings `input` and reports whether any is empty.
fn inputs(input: &OpenAiEmbeddingsInputView<'_>) -> (usize, bool) {
    match input {
        OpenAiEmbeddingsInputView::One(text) => (1, text.is_empty()),
        OpenAiEmbeddingsInputView::Tokens(tokens) => (1, tokens.is_empty()),
        OpenAiEmbeddingsInputView::Many(items) => {
            (items.len(), items.iter().any(|item| item.is_empty()))
        }
        OpenAiEmbeddingsInputView::TokenBatches(items) => {
            (items.len(), items.iter().any(Vec::is_empty))
        }
    }
}

/// True when a successful embeddings `answer` honors its `request`, read
/// through the request's borrowed projection.
///
/// The answer must carry one item per input in input order (`data[i].index ==
/// i`). Every vector must use the requested representation: an array of
/// numbers when `encoding_format` is omitted or `float`, a base64 string when
/// it is `base64`. A base64 vector must decode under the standard padded
/// alphabet to a whole number of `f32` values. When `dimensions` was requested
/// every vector must have exactly that many values. A provider silently
/// ignoring any of these would weaken the request, so the attempt fails
/// instead of returning the answer.
pub(crate) fn faithful(request: &RequestJson, answer: &str) -> bool {
    let (Ok(request), Ok(answer)) = (
        request.view::<OpenAiEmbeddingsRequestView>(),
        serde_json::from_str::<Value>(answer),
    ) else {
        return false;
    };
    let (count, _) = inputs(&request.input);
    let Some(data) = answer.get("data").and_then(Value::as_array) else {
        return false;
    };
    let base64 = request.encoding_format == Some("base64");
    data.len() == count
        && data.iter().enumerate().all(|(position, item)| {
            let ordered = item
                .get("index")
                .and_then(Value::as_u64)
                .is_some_and(|index| usize::try_from(index).ok() == Some(position));
            let length = match (base64, item.get("embedding")) {
                (false, Some(Value::Array(vector))) => {
                    vector.iter().all(Value::is_number).then_some(vector.len())
                }
                (true, Some(Value::String(encoded))) => base64_floats(encoded),
                _ => None,
            };
            ordered
                && length.is_some_and(|length| {
                    request
                        .dimensions
                        .is_none_or(|dimensions| usize::try_from(dimensions).ok() == Some(length))
                })
        })
}

/// Number of little-endian `f32` values a standard padded base64 string
/// decodes to, or `None` when it does not decode or its bytes are not a whole
/// number of values.
fn base64_floats(encoded: &str) -> Option<usize> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    bytes.len().is_multiple_of(4).then_some(bytes.len() / 4)
}
