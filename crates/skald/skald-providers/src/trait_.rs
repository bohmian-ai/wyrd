//! Async provider trait and native stream carrier.

use async_trait::async_trait;
use skald_spec::{
    AnthropicStreamEvent, ContextAccountingError, InputTokenCount, NativeCompactionResult,
    OpenAiChatStreamChunk, OpenAiResponsesStreamEvent, ProviderRequest, ProviderResponse,
};

use crate::accounting::calculate_request_input_tokens;
use crate::error::{ProviderError, ProviderResult};

/// Native provider stream output variants.
#[derive(Debug, Clone, PartialEq)]
pub enum ProviderStream {
    /// OpenAI Chat Completions stream chunks.
    OpenAiChat(Vec<OpenAiChatStreamChunk>),
    /// OpenAI Responses stream events.
    OpenAiResponses(Vec<OpenAiResponsesStreamEvent>),
    /// Anthropic Messages stream events.
    Anthropic(Vec<AnthropicStreamEvent>),
    /// Google or Vertex JSONL GenerateContent chunks.
    Google(Vec<skald_spec::GoogleGenerateContentResponse>),
}

/// Async client surface over native provider request and response shapes.
#[async_trait]
pub trait ProviderClient: Send + Sync {
    /// Sends one native provider request and returns the native response.
    ///
    /// # Errors
    /// Returns the [`ProviderError`](crate::ProviderError) for a request
    /// variant the client does not serve, unusable credentials, a
    /// non-success answer, a failed exchange, or an undecodable answer.
    async fn send(&self, request: &ProviderRequest) -> ProviderResult<ProviderResponse>;

    /// Sends one streaming request and decodes provider-native stream chunks.
    ///
    /// # Errors
    /// Returns the [`ProviderError`](crate::ProviderError) for a request
    /// variant the client does not serve, unusable credentials, a
    /// non-success answer, a failed exchange, or an undecodable answer.
    async fn stream(&self, request: &ProviderRequest) -> ProviderResult<ProviderStream>;

    /// Calculates the input-token cost of one prepared outgoing request.
    ///
    /// Defaults to the local representation-aware conservative calculator in
    /// [`calculate_request_input_tokens`]. Clients with an exact
    /// provider token-counting endpoint may override this method.
    ///
    /// # Errors
    /// Returns [`ProviderError::BadRequest`] when the request dialect or any of
    /// its media/content shapes cannot be accounted for with a hard bound, or a
    /// transport/status error if a remote counting endpoint is used.
    async fn count_input_tokens(
        &self,
        request: &ProviderRequest,
    ) -> ProviderResult<InputTokenCount> {
        calculate_request_input_tokens(request).map_err(
            |ContextAccountingError::Unsupported { dialect, reason }| {
                ProviderError::bad_request(dialect, reason)
            },
        )
    }

    /// Requests provider-native context compaction for one prepared request.
    ///
    /// Defaults to `Ok(None)` for providers or routes without native compaction
    /// support, allowing the shared Agent loop to fall back to a bounded
    /// same-model summary call.
    ///
    /// # Errors
    /// Returns [`ProviderError`] when a native compaction endpoint is called
    /// and fails with auth, transport, HTTP status, timeout, or decode errors.
    async fn compact(
        &self,
        _request: &ProviderRequest,
    ) -> ProviderResult<Option<NativeCompactionResult>> {
        Ok(None)
    }
}
