//! Public native mock provider for runtime and agent tests.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use skald_providers::{ProviderError, ProviderStream};
use skald_spec::wire::openai_chat::OpenAiMessageContent;
use skald_spec::{
    ContextAccountingError, InputTokenCount, NativeCompactionResult, ProviderName, ProviderRequest,
    ProviderResponse,
};

use crate::provider::Provider;

/// One scripted native provider exchange.
#[derive(Debug, Clone, PartialEq)]
pub struct MockExchange {
    /// Expected native request. `None` matches any request.
    pub expected: Option<ProviderRequest>,
    /// Native response or provider error to return.
    pub response: Result<ProviderResponse, ProviderError>,
}

/// Scripted expectation builder returned by [`MockProvider::expect_request`].
pub struct MockExpectation {
    provider: MockProvider,
    expected: ProviderRequest,
}

/// Shared FIFO queue of scripted token-counting outcomes for [`MockProvider`].
type TokenCountQueue = Arc<Mutex<VecDeque<Result<InputTokenCount, ProviderError>>>>;
/// Shared FIFO queue of scripted native-compaction outcomes for [`MockProvider`].
type CompactionQueue = Arc<Mutex<VecDeque<Result<Option<NativeCompactionResult>, ProviderError>>>>;

/// Public provider mock backed by queued native responses, streams,
/// token counts, and native compaction results.
#[derive(Clone)]
pub struct MockProvider {
    name: ProviderName,
    responses: Arc<Mutex<VecDeque<MockExchange>>>,
    streams: Arc<Mutex<VecDeque<Result<ProviderStream, ProviderError>>>>,
    /// Scripted `count_input_tokens` results drained in FIFO order.
    token_counts: TokenCountQueue,
    /// Scripted `compact` results drained in FIFO order.
    compactions: CompactionQueue,
    echo: bool,
}

impl MockProvider {
    /// Creates an empty mock for one provider name.
    pub fn new(name: ProviderName) -> Self {
        Self {
            name,
            responses: Arc::new(Mutex::new(VecDeque::new())),
            streams: Arc::new(Mutex::new(VecDeque::new())),
            token_counts: Arc::new(Mutex::new(VecDeque::new())),
            compactions: Arc::new(Mutex::new(VecDeque::new())),
            echo: false,
        }
    }

    /// Creates a mock provider that echoes the last user message.
    pub fn echo() -> Self {
        Self {
            echo: true,
            ..Self::new(ProviderName::Custom("mock".to_owned()))
        }
    }

    /// Starts an expected-request builder.
    pub fn expect_request(self, expected: ProviderRequest) -> MockExpectation {
        MockExpectation {
            provider: self,
            expected,
        }
    }

    /// Queues a wildcard native response that accepts any request.
    pub fn push_response(&self, response: ProviderResponse) {
        self.push_exchange(MockExchange {
            expected: None,
            response: Ok(response),
        });
    }

    /// Queues a wildcard provider error that accepts any request.
    pub fn push_error(&self, error: ProviderError) {
        self.push_exchange(MockExchange {
            expected: None,
            response: Err(error),
        });
    }

    /// Queues a provider-native stream result.
    pub fn push_stream(&self, stream: ProviderStream) {
        self.stream_queue().push_back(Ok(stream));
    }

    /// Queues a provider-native stream error.
    pub fn push_stream_error(&self, error: ProviderError) {
        self.stream_queue().push_back(Err(error));
    }

    /// Queues a scripted [`InputTokenCount`] result for [`Provider::count_input_tokens`].
    ///
    /// When the queue is empty, [`Provider::count_input_tokens`] falls back to
    /// [`skald_providers::calculate_request_input_tokens`].
    pub fn push_input_token_count(&self, count: InputTokenCount) {
        self.token_count_queue().push_back(Ok(count));
    }

    /// Queues a scripted error for [`Provider::count_input_tokens`].
    pub fn push_input_token_count_error(&self, error: ProviderError) {
        self.token_count_queue().push_back(Err(error));
    }

    /// Queues a scripted native compaction result (`Some(...)` or `None`) for
    /// [`Provider::compact`], including any provider-reported compaction usage.
    pub fn push_compaction(&self, result: Option<NativeCompactionResult>) {
        self.compaction_queue().push_back(Ok(result));
    }

    /// Queues a scripted provider error for [`Provider::compact`].
    pub fn push_compaction_error(&self, error: ProviderError) {
        self.compaction_queue().push_back(Err(error));
    }

    /// Returns the number of pending response exchanges.
    pub fn remaining(&self) -> usize {
        self.response_queue().len()
    }

    fn push_exchange(&self, exchange: MockExchange) {
        self.response_queue().push_back(exchange);
    }

    fn response_queue(&self) -> MutexGuard<'_, VecDeque<MockExchange>> {
        match self.responses.lock() {
            Ok(queue) => queue,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn stream_queue(&self) -> MutexGuard<'_, VecDeque<Result<ProviderStream, ProviderError>>> {
        match self.streams.lock() {
            Ok(queue) => queue,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Acquires the scripted token-count queue, recovering from lock poisoning.
    fn token_count_queue(
        &self,
    ) -> MutexGuard<'_, VecDeque<Result<InputTokenCount, ProviderError>>> {
        match self.token_counts.lock() {
            Ok(queue) => queue,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Acquires the scripted compaction queue, recovering from lock poisoning.
    fn compaction_queue(
        &self,
    ) -> MutexGuard<'_, VecDeque<Result<Option<NativeCompactionResult>, ProviderError>>> {
        match self.compactions.lock() {
            Ok(queue) => queue,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

impl MockExpectation {
    /// Queues the expected request with a canned response.
    pub fn respond_with(self, response: ProviderResponse) -> MockProvider {
        self.provider.push_exchange(MockExchange {
            expected: Some(self.expected),
            response: Ok(response),
        });
        self.provider
    }

    /// Queues the expected request with a provider error.
    pub fn respond_with_error(self, error: ProviderError) -> MockProvider {
        self.provider.push_exchange(MockExchange {
            expected: Some(self.expected),
            response: Err(error),
        });
        self.provider
    }
}

#[async_trait]
impl Provider for MockProvider {
    async fn send(&self, request: &ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        let exchange = self.response_queue().pop_front();
        let Some(exchange) = exchange else {
            return if self.echo {
                Ok(ProviderResponse::text(last_user_text(request)))
            } else {
                Err(ProviderError::bad_request(
                    "mock",
                    "mock response queue is empty",
                ))
            };
        };

        if let Some(expected) = &exchange.expected {
            let expected = serde_json::to_value(expected)
                .map_err(|error| ProviderError::decode("mock", error))?;
            let actual = serde_json::to_value(request)
                .map_err(|error| ProviderError::decode("mock", error))?;
            if expected != actual {
                return Err(ProviderError::bad_request(
                    "mock",
                    format!("mock request mismatch: expected {expected}, got {actual}"),
                ));
            }
        }

        exchange.response
    }

    async fn stream(&self, _request: &ProviderRequest) -> Result<ProviderStream, ProviderError> {
        self.stream_queue()
            .pop_front()
            .ok_or_else(|| ProviderError::bad_request("mock", "mock stream queue is empty"))?
    }

    fn name(&self) -> ProviderName {
        self.name.clone()
    }

    async fn count_input_tokens(
        &self,
        request: &ProviderRequest,
    ) -> Result<InputTokenCount, ProviderError> {
        if let Some(scripted) = self.token_count_queue().pop_front() {
            return scripted;
        }
        skald_providers::calculate_request_input_tokens(request).map_err(
            |ContextAccountingError::Unsupported { dialect, reason }| {
                ProviderError::bad_request(dialect, reason)
            },
        )
    }

    async fn compact(
        &self,
        _request: &ProviderRequest,
    ) -> Result<Option<NativeCompactionResult>, ProviderError> {
        match self.compaction_queue().pop_front() {
            Some(scripted) => scripted,
            None => Ok(None),
        }
    }
}

fn last_user_text(request: &ProviderRequest) -> String {
    let messages = match request {
        ProviderRequest::OpenAiChatCompletion(request) => &request.messages,
        _ => return String::new(),
    };
    messages
        .iter()
        .rev()
        .find(|message| message.role == "user")
        .and_then(|message| message.content.as_ref())
        .map(openai_content_text)
        .unwrap_or_default()
}

fn openai_content_text(content: &OpenAiMessageContent) -> String {
    match content {
        OpenAiMessageContent::Text(text) => text.clone(),
        OpenAiMessageContent::Parts(parts) => parts
            .iter()
            .filter_map(|part| match part {
                skald_spec::wire::openai_chat::OpenAiContentPart::Text { text } => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use skald_providers::{ProviderError, calculate_request_input_tokens};
    use skald_spec::{
        AccountingMethod, InputTokenCount, MessageNum, NativeCompactionResult, OpenAiChatRequest,
        OpenAiResponseItem, OpenAiResponsesRequest, ProviderName, ProviderRequest, TokenUsage,
    };

    use super::MockProvider;
    use crate::{ProviderRegistry, dispatch_compact, dispatch_count_input_tokens};

    /// `MockProvider` supports scripted exact/conservative input counts and
    /// falls back to the local conservative calculator when unscripted.
    #[tokio::test]
    async fn mock_provider_scripts_and_falls_back_for_input_token_counts() {
        let mock = MockProvider::new(ProviderName::OpenAi);
        mock.push_input_token_count(InputTokenCount {
            input_tokens: 4242,
            accounting_method: AccountingMethod::Exact,
        });
        mock.push_input_token_count_error(ProviderError::bad_request(
            "mock",
            "unsupported accounting",
        ));

        let registry = ProviderRegistry::new().with(Arc::new(mock));
        let request = ProviderRequest::OpenAiChatCompletion(
            serde_json::from_value::<OpenAiChatRequest>(json!({
                "model": "gpt-4o",
                "messages": [{"role": "user", "content": "Inspect run A"}]
            }))
            .expect("chat request decodes"),
        );

        let first = dispatch_count_input_tokens(&registry, ProviderName::OpenAi, &request)
            .await
            .expect("scripted exact count succeeds");
        assert_eq!(first.input_tokens, 4242);
        assert_eq!(first.accounting_method, AccountingMethod::Exact);

        let second = dispatch_count_input_tokens(&registry, ProviderName::OpenAi, &request)
            .await
            .expect_err("scripted error surfaces");
        assert!(second.to_string().contains("unsupported accounting"));

        let fallback = dispatch_count_input_tokens(&registry, ProviderName::OpenAi, &request)
            .await
            .expect("unscripted fallback uses local conservative calculator");
        assert_eq!(
            fallback,
            calculate_request_input_tokens(&request).expect("chat request accounts")
        );
    }

    /// `MockProvider` defaults to `Ok(None)` for `compact`, and supports
    /// scripted native compaction results (with charged `TokenUsage`) and errors.
    #[tokio::test]
    async fn mock_provider_scripts_native_compaction_usage_and_errors() {
        let mock = MockProvider::new(ProviderName::OpenAi);
        let expected_result = NativeCompactionResult {
            continuation: vec![MessageNum::OpenAiResponses(vec![
                OpenAiResponseItem::Compaction {
                    id: Some("cmp_mock_1".to_owned()),
                    encrypted_content: "opaque-mock-blob".to_owned(),
                },
            ])],
            usage: Some(TokenUsage {
                input_tokens: 1500,
                output_tokens: 200,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 300,
                reasoning_tokens: 0,
            }),
        };
        mock.push_compaction(Some(expected_result.clone()));
        mock.push_compaction_error(ProviderError::timeout("openai"));

        let registry = ProviderRegistry::new().with(Arc::new(mock));
        let request = ProviderRequest::OpenAiResponses(
            serde_json::from_value::<OpenAiResponsesRequest>(json!({
                "model": "gpt-4o",
                "input": "Inspect run A"
            }))
            .expect("responses request decodes"),
        );

        let compacted = dispatch_compact(&registry, ProviderName::OpenAi, &request, Some("gpt-4o"))
            .await
            .expect("scripted native compaction succeeds")
            .expect("native compaction returned continuation");
        assert_eq!(compacted, expected_result);

        let failed = dispatch_compact(&registry, ProviderName::OpenAi, &request, Some("gpt-4o"))
            .await
            .expect_err("scripted compaction error surfaces");
        assert_eq!(failed.code(), "SKALD_PROVIDERS_408_TIMEOUT");

        let default_none =
            dispatch_compact(&registry, ProviderName::OpenAi, &request, Some("gpt-4o"))
                .await
                .expect("unscripted compact returns Ok(None)");
        assert!(default_none.is_none());
    }
}
