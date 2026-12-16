//! Google AI Studio GenerateContent, Decisions, and embeddings client.

use async_trait::async_trait;
use serde_json::value::RawValue;
use skald_spec::{ProviderRequest, ProviderResponse};

use crate::auth::GoogleApiKeyAuth;
use crate::error::{ProviderError, ProviderResult};
use crate::raw;
use crate::retry::RetryPolicy;
use crate::stream::decode_jsonl_events;
use crate::trait_::{ProviderClient, ProviderStream};
use crate::transport::{HttpTransport, TransportConfig};

/// Google AI Studio provider client.
#[derive(Debug, Clone)]
pub struct GoogleClient {
    auth: GoogleApiKeyAuth,
    transport: HttpTransport,
    retry: RetryPolicy,
    model: String,
}

impl GoogleClient {
    /// Creates a Google client from explicit auth and model path component.
    pub fn new(auth: GoogleApiKeyAuth, model: impl Into<String>) -> ProviderResult<Self> {
        Ok(Self::with_transport(
            auth,
            model,
            HttpTransport::new(TransportConfig::default())?,
            RetryPolicy::default(),
        ))
    }

    /// Creates a Google client from environment variables.
    pub fn from_env(model: impl Into<String>) -> ProviderResult<Self> {
        Self::new(GoogleApiKeyAuth::from_env()?, model)
    }

    /// Creates a Google client over a shared transport and retry policy.
    pub fn with_transport(
        auth: GoogleApiKeyAuth,
        model: impl Into<String>,
        transport: HttpTransport,
        retry: RetryPolicy,
    ) -> Self {
        Self {
            auth,
            transport,
            retry,
            model: model.into(),
        }
    }

    /// URL of `method` on the client's model; every model request builds its
    /// URL here.
    fn model_url(&self, method: &str) -> String {
        self.auth.url(&format!(
            "/v1beta/models/{}:{method}",
            urlencoding::encode(&self.model)
        ))
    }

    /// Posts a caller-built `GenerateContent` `body` for the client's model and
    /// returns the provider's answer bytes unchanged.
    ///
    /// Uses the same URL, auth headers, transport, retry policy, bounded read,
    /// and status errors as typed requests, but skips (de)serialization, so
    /// provider members the Skald wire types do not model survive unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError::Status`] for a non-success answer,
    /// [`ProviderError::Decode`] when the answer is not JSON or the auth
    /// headers are invalid, and [`ProviderError::Connect`],
    /// [`ProviderError::Timeout`], or [`ProviderError::Upstream`] when the
    /// exchange fails.
    pub async fn send_raw(&self, body: Vec<u8>) -> ProviderResult<Box<RawValue>> {
        let answer = self.send_raw_text(body).await?;
        raw::answer_json("google", answer)
    }

    /// Posts a caller-built body exactly as [`Self::send_raw`] does and
    /// returns the successful answer as text without validating it as JSON,
    /// for a caller that validates it in its own single pass.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::send_raw`] other than the answer's JSON
    /// [`ProviderError::Decode`].
    pub async fn send_raw_text(&self, body: Vec<u8>) -> ProviderResult<String> {
        raw::send_raw_text(
            &self.transport,
            "google",
            &self.model_url("generateContent"),
            self.auth.headers()?,
            body,
            &self.retry,
        )
        .await
    }

    /// Posts a caller-built Decisions `body` to `/v1beta/decisions` exactly as
    /// [`Self::send_raw_text`] posts GenerateContent, and returns the
    /// successful answer as text. Decisions names its model in the body, so
    /// the URL carries none.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::send_raw_text`].
    pub async fn send_decisions_text(&self, body: Vec<u8>) -> ProviderResult<String> {
        raw::send_raw_text(
            &self.transport,
            "google",
            &self.decisions_url(),
            self.auth.headers()?,
            body,
            &self.retry,
        )
        .await
    }

    /// URL of the Decisions method, which is not under a model path.
    fn decisions_url(&self) -> String {
        self.auth.url("/v1beta/decisions")
    }

    /// Posts a caller-built `GenerateContent` `body` to the client's model as
    /// a server-sent event stream and returns the answer for incremental
    /// reading, its bytes unchanged.
    ///
    /// Uses `streamGenerateContent?alt=sse` with the same auth headers as
    /// [`Self::send_raw`] but never retries.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`super::open_stream`], or
    /// [`ProviderError::Decode`] when the auth headers are invalid.
    pub async fn stream_raw(&self, body: Vec<u8>) -> ProviderResult<super::ProviderByteStream> {
        super::open_stream(
            &self.transport,
            "google",
            &self.model_url("streamGenerateContent?alt=sse"),
            self.auth.headers()?,
            body,
        )
        .await
    }

    /// Sends a native Google request.
    ///
    /// # Errors
    /// Returns [`ProviderError::VariantMismatch`] for a request this client
    /// does not serve, [`ProviderError::Auth`] when its credentials cannot be
    /// presented, [`ProviderError::Status`] for a non-success answer,
    /// [`ProviderError::Connect`], [`ProviderError::Upstream`], or
    /// [`ProviderError::Timeout`] when the exchange fails, and
    /// [`ProviderError::Decode`] when the body cannot be encoded or the answer
    /// decoded.
    pub async fn send_native(&self, request: &ProviderRequest) -> ProviderResult<ProviderResponse> {
        match request {
            ProviderRequest::GeminiGenerateContent(request) => {
                let response = super::send_json_with_retry(
                    &self.transport,
                    "google",
                    &self.model_url("generateContent"),
                    self.auth.headers()?,
                    &request,
                    &self.retry,
                )
                .await?;
                Ok(ProviderResponse::GeminiGenerateContent(response))
            }
            ProviderRequest::GoogleBatchEmbed(request) => {
                let response = super::send_json_with_retry(
                    &self.transport,
                    "google",
                    &self.model_url("batchEmbedContents"),
                    self.auth.headers()?,
                    &request,
                    &self.retry,
                )
                .await?;
                Ok(ProviderResponse::GoogleBatchEmbed(response))
            }
            ProviderRequest::GeminiDecisions(request) => {
                let response = super::send_json_with_retry(
                    &self.transport,
                    "google",
                    &self.decisions_url(),
                    self.auth.headers()?,
                    &request,
                    &self.retry,
                )
                .await?;
                Ok(ProviderResponse::GeminiDecisions(response))
            }
            ProviderRequest::RawV1 { body, .. } => {
                let body = serde_json::to_vec(&body)
                    .map_err(|error| ProviderError::decode("google", error))?;
                let response = raw::send_raw(
                    &self.transport,
                    "google",
                    &self.auth.url("/raw"),
                    self.auth.headers()?,
                    body,
                    &self.retry,
                )
                .await?;
                Ok(ProviderResponse::RawV1(response))
            }
            other => Err(ProviderError::variant_mismatch(
                "google",
                super::request_variant_label(other),
            )),
        }
    }
}

#[async_trait]
impl ProviderClient for GoogleClient {
    async fn send(&self, request: &ProviderRequest) -> ProviderResult<ProviderResponse> {
        self.send_native(request).await
    }

    async fn stream(&self, request: &ProviderRequest) -> ProviderResult<ProviderStream> {
        match request {
            ProviderRequest::GeminiGenerateContent(request) => {
                let body = serde_json::to_vec(&request)
                    .map_err(|error| ProviderError::decode("google", error))?;
                let answer = super::send_bytes_with_retry(
                    &self.transport,
                    "google",
                    reqwest::Method::POST,
                    &self.model_url("streamGenerateContent"),
                    self.auth.headers()?,
                    body,
                    &self.retry,
                )
                .await?;
                let events =
                    decode_jsonl_events("google", String::from_utf8_lossy(&answer).as_bytes())?;
                Ok(ProviderStream::Google(events))
            }
            other => Err(ProviderError::variant_mismatch(
                "google",
                super::request_variant_label(other),
            )),
        }
    }
}

#[cfg(test)]
mod google_embed {
    use crate::ProviderClient;
    use crate::common;
    use skald_spec::{GoogleBatchEmbedRequest, ProviderRequest, ProviderResponse};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn google_embeddings_request_body_matches_fixture_and_response_parses() {
        let server = MockServer::start().await;
        let request_body = common::fixture("google/batch_embed_request.json");
        let response_body = common::fixture("google/batch_embed_response.json");
        Mock::given(method("POST"))
            .and(path("/v1beta/models/text-embedding-004:batchEmbedContents"))
            .and(header("x-goog-api-key", "google-test"))
            .respond_with(ResponseTemplate::new(200).set_body_string(response_body))
            .mount(&server)
            .await;

        let request: GoogleBatchEmbedRequest =
            serde_json::from_str(&request_body).expect("fixture parses");
        let response = common::google_client(&server.uri(), "text-embedding-004")
            .send(&ProviderRequest::GoogleBatchEmbed(request))
            .await
            .expect("request succeeds");

        assert!(matches!(response, ProviderResponse::GoogleBatchEmbed(_)));
        common::assert_received_body(&server, &request_body).await;
    }
}

#[cfg(test)]
mod google_generate {
    use crate::ProviderClient;
    use crate::common;
    use skald_spec::{GoogleGenerateContentRequest, ProviderRequest, ProviderResponse};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// The API key travels only in the `x-goog-api-key` header, never in the
    /// URL where transport errors and access logs would expose it.
    #[tokio::test]
    async fn generate_request_body_matches_fixture_and_response_parses() {
        let server = MockServer::start().await;
        let request_body = common::fixture("google/generate_content_request.json");
        let response_body = common::fixture("google/generate_content_response.json");
        Mock::given(method("POST"))
            .and(path("/v1beta/models/gemini-2.5-flash:generateContent"))
            .and(header("x-goog-api-key", "google-test"))
            .respond_with(ResponseTemplate::new(200).set_body_string(response_body))
            .mount(&server)
            .await;

        let request: GoogleGenerateContentRequest =
            serde_json::from_str(&request_body).expect("fixture parses");
        let response = common::google_client(&server.uri(), "gemini-2.5-flash")
            .send(&ProviderRequest::GeminiGenerateContent(request))
            .await
            .expect("request succeeds");

        assert!(matches!(
            response,
            ProviderResponse::GeminiGenerateContent(_)
        ));
        assert_eq!(response.adapter().tool_calls().len(), 1);
        common::assert_received_body(&server, &request_body).await;
        let requests = server.received_requests().await.expect("recording");
        assert_eq!(requests[0].url.query(), None);
    }
}

#[cfg(test)]
mod google_decisions {
    use crate::common;
    use crate::{ProviderClient, ProviderError};
    use serde_json::json;
    use skald_spec::{ProviderRequest, ProviderResponse};
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A Decisions request posts its body unchanged to `/v1beta/decisions`
    /// with the key in `x-goog-api-key`, and the answer decodes typed; the raw
    /// route reaches the same URL with the caller's bytes.
    #[tokio::test]
    async fn decisions_posts_to_the_decisions_route_and_answers_typed() {
        let server = MockServer::start().await;
        let request = json!({
            "model": "gemini-decision-1",
            "input": "The charge was refunded.",
            "questions": {"billing": {"type": "noul", "instructions": "Is it billing?"}}
        });
        let answer = json!({
            "answers": {"billing": {"type": "noul", "noul": 0.9, "confidence": 0.9}},
            "usage": {"total_input_tokens": 9, "total_output_tokens": 0, "total_tokens": 9}
        });
        Mock::given(method("POST"))
            .and(path("/v1beta/decisions"))
            .and(header("x-goog-api-key", "google-test"))
            .and(body_json(&request))
            .respond_with(ResponseTemplate::new(200).set_body_json(&answer))
            .expect(2)
            .mount(&server)
            .await;
        let client = common::google_client(&server.uri(), "gemini-decision-1");

        let response = client
            .send(&ProviderRequest::GeminiDecisions(
                serde_json::from_value(request.clone()).expect("request decodes"),
            ))
            .await
            .expect("request succeeds");
        let ProviderResponse::GeminiDecisions(response) = response else {
            panic!("expected a Decisions answer, got {response:?}");
        };
        assert_eq!(response.usage.expect("usage").total_input_tokens, 9);

        let raw = client
            .send_decisions_text(serde_json::to_vec(&request).expect("json"))
            .await
            .expect("raw request succeeds");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&raw).unwrap(),
            answer
        );
    }

    /// A Decisions safety refusal is Google's HTTP 400 error body, surfaced
    /// as a status error carrying the body, not retried.
    #[tokio::test]
    async fn decisions_safety_refusal_is_a_status_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1beta/decisions"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": {"code": "safety", "message": "blocked"}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let request = serde_json::from_value(json!({
            "model": "gemini-decision-1",
            "input": "x",
            "questions": {"q": {"type": "noul", "instructions": "x"}}
        }))
        .expect("request decodes");

        let error = common::google_client(&server.uri(), "gemini-decision-1")
            .send(&ProviderRequest::GeminiDecisions(request))
            .await
            .expect_err("refusal fails");
        match error {
            ProviderError::Status { status, body, .. } => {
                assert_eq!(status, 400);
                assert!(body.contains("safety"), "{body}");
            }
            other => panic!("expected a status error, got {other:?}"),
        }
    }
}
