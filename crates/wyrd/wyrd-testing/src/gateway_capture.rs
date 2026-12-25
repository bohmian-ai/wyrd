//! A bound server whose gateway captures calls answered by a mock upstream,
//! and the upstream answers gateway journeys and capacity benchmarks share.
//!
//! `bifrost.gateway.calls` accepts only the reserved gateway capture principal,
//! so a journey that needs real call rows drives a real chat completion
//! through the gateway against a local `wiremock` provider.
//!
//! Server-free upstream builders and [`PacedUpstream`] live in
//! [`wyrd_dev_fixtures::gateway_upstream`] and are re-exported here.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use url::Url;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
pub use wyrd_dev_fixtures::gateway_upstream::{
    FIXTURE_ROOT, Leaf, PacedUpstream, Pacing, Reply, Step, pick,
};
use wyrd_runtime::Permission;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::GatewayAccess;

use crate::{Bootstrap, WyrdTestServer};

/// Error returned by the gateway capture fixture.
pub type GatewayCaptureError = Box<dyn std::error::Error + Send + Sync>;

/// The captured gateway calls and the JSON the resolved one sent and received.
pub struct CapturedCall {
    /// Request id the gateway answered with, which the captured row carries
    /// in its payload `request_id` column.
    pub request_id: String,
    /// Request id of a second call the upstream refused, so its captured row
    /// has no resolved model.
    pub unresolved_request_id: String,
    /// Body the caller sent.
    pub request: Value,
    /// Body the upstream provider answered with.
    pub response: Value,
}

/// One bound server with a mock gateway upstream, and its default tenant.
pub struct GatewayCapture {
    /// Bound server whose gateway adapters target `upstream`.
    pub server: WyrdTestServer,
    /// Mock `OpenAI` provider answering the captured call.
    pub upstream: MockServer,
    /// Tenant every captured row belongs to.
    pub tenant: DataTenantId,
}

impl GatewayCapture {
    /// Buffered Chat Completions answer the mock upstream returns.
    pub fn completion() -> Value {
        wyrd_dev_fixtures::gateway_upstream::completion()
    }

    /// A buffered Chat Completions answer whose message content is
    /// `content_bytes` bytes of [`Self::prose`], for answers of a chosen size.
    pub fn sized_completion(content_bytes: usize) -> Value {
        wyrd_dev_fixtures::gateway_upstream::sized_completion(content_bytes)
    }

    /// A buffered Chat Completions answer whose message content is a passing
    /// Verdict citing the whole of slot `slot`, with the fixed usage of
    /// [`Self::completion`], for an Agent check that answers in the plain
    /// `verdict` format.
    pub fn verdict_completion(slot: &str) -> Value {
        wyrd_dev_fixtures::gateway_upstream::verdict_completion(slot)
    }

    /// Exactly `bytes` bytes of ASCII English-like text, identical on every
    /// call, so sized messages compress like chat rather than like one
    /// repeated byte.
    pub fn prose(bytes: usize) -> String {
        wyrd_dev_fixtures::gateway_upstream::prose(bytes)
    }

    /// The frames of one Chat Completions stream with id `id`, each one
    /// complete server-sent event: `chunks` data events of one content
    /// character each (the first naming the assistant role, the last
    /// finishing with `stop`), then a usage event and the `[DONE]` sentinel.
    pub fn chat_event_frames(id: &str, chunks: usize) -> Vec<String> {
        wyrd_dev_fixtures::gateway_upstream::chat_event_frames(id, chunks)
    }

    /// One whole Chat Completions stream: [`Self::chat_event_frames`] joined.
    pub fn chat_events(id: &str, chunks: usize) -> String {
        wyrd_dev_fixtures::gateway_upstream::chat_events(id, chunks)
    }

    /// Start a bound server whose gateway providers resolve to a mock
    /// upstream that answers every chat completion, except that one asking
    /// for a single completion token is refused, so no model resolves it.
    ///
    /// # Errors
    /// Returns a mock URL or server start error.
    pub async fn start() -> Result<Self, GatewayCaptureError> {
        Self::start_with(WyrdTestServer::builder()).await
    }

    /// [`Self::start`] with a server `builder` already carrying other options.
    ///
    /// # Errors
    /// Returns a mock URL or server start error.
    pub async fn start_with(
        builder: crate::WyrdTestServerBuilder,
    ) -> Result<Self, GatewayCaptureError> {
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_partial_json(json!({"max_completion_tokens": 1})))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": {"message": "refused", "type": "invalid_request_error"},
            })))
            .with_priority(1)
            .mount(&upstream)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(Self::completion()))
            .mount(&upstream)
            .await;
        let server = Box::pin(
            builder
                .with_gateway_provider_root_for_test(Url::parse(&upstream.uri())?)
                .start_bound(),
        )
        .await?;
        let tenant = server.data_tenant_id();
        Ok(Self {
            server,
            upstream,
            tenant,
        })
    }

    /// Configure a provider and a request-and-response payload capture
    /// policy, then invoke one chat completion as an ordinary caller.
    ///
    /// # Errors
    /// Returns a seeding, exchange, administration, or call error.
    pub async fn capture_call(&self) -> Result<CapturedCall, GatewayCaptureError> {
        self.server
            .seed_role(
                "typed_invoker",
                &[Permission::gateway_invoke(GatewayAccess::Deployment {
                    deployment: "openai".parse()?,
                })],
            )
            .await?;
        let admin = self.exchange("typed_gateway_admin", &["admin"]).await?;
        let caller = self
            .exchange("typed_gateway_caller", &["typed_invoker"])
            .await?;
        let http = reqwest::Client::new();
        let base = self.server.base_url().ok_or("the server is not bound")?;
        for (route, body) in [
            (
                "provider-credentials/openai-key",
                json!({
                    "name": "openai-key",
                    "provider": "openai",
                    "source": {"managed_secret": {"secret": "sk-typed-upstream"}},
                }),
            ),
            (
                "provider-deployments/openai",
                json!({
                    "name": "openai",
                    "adapter": "openai",
                    "auth": {"bearer": {"credential": "openai-key"}},
                    "capabilities": ["chat_completions"],
                }),
            ),
            (
                "capture-policy",
                json!({"mode": "payload", "payload_fields": ["request", "response"]}),
            ),
        ] {
            let response = http
                .put(format!(
                    "{base}/v1/tenants/{}/admin/gateway/{route}",
                    self.server.pg_fixture().tenant_slug()
                ))
                .header("x-wyrd-access-token", format!("Bearer {admin}"))
                .json(&body)
                .send()
                .await?;
            if !response.status().is_success() {
                return Err(
                    format!("{route}: {} {}", response.status(), response.text().await?).into(),
                );
            }
        }
        let request = json!({
            "model": "openai/gpt-4o",
            "max_completion_tokens": 16,
            "messages": [
                {"role": "system", "content": "be brief"},
                {"role": "user", "content": "hi"},
            ],
        });
        let answer = http
            .post(format!("{base}/v1/chat/completions"))
            .header("authorization", format!("Bearer {caller}"))
            .json(&request)
            .send()
            .await?;
        if answer.status().as_u16() != 200 {
            return Err(format!(
                "the call failed: {} {}",
                answer.status(),
                answer.text().await?
            )
            .into());
        }
        let request_id = answer
            .headers()
            .get("wyrd-request-id")
            .and_then(|value| value.to_str().ok())
            .ok_or("the answer carries no request id")?
            .to_owned();
        if self
            .upstream
            .received_requests()
            .await
            .is_none_or(|calls| calls.is_empty())
        {
            return Err("the call never reached the mock upstream".into());
        }
        let refused = http
            .post(format!("{base}/v1/chat/completions"))
            .header("authorization", format!("Bearer {caller}"))
            .json(&json!({
                "model": "openai/gpt-4o",
                "max_completion_tokens": 1,
                "messages": [{"role": "user", "content": "hi"}],
            }))
            .send()
            .await?;
        if refused.status().is_success() {
            return Err("the upstream refusal reached the caller as a success".into());
        }
        let unresolved_request_id = refused
            .headers()
            .get("wyrd-request-id")
            .and_then(|value| value.to_str().ok())
            .ok_or("the refused answer carries no request id")?
            .to_owned();
        Ok(CapturedCall {
            request_id,
            unresolved_request_id,
            request,
            response: Self::completion(),
        })
    }

    /// Bootstrap a service holding `roles` and exchange its key for a token.
    ///
    /// # Errors
    /// Returns the bootstrap or exchange error, or a user bootstrap.
    pub async fn exchange(
        &self,
        name: &str,
        roles: &[&str],
    ) -> Result<String, GatewayCaptureError> {
        let Bootstrap::Machine { api_key, .. } = self.server.bootstrap_service(name, roles).await?
        else {
            return Err("a service bootstrap returned a user".into());
        };
        Ok(self.server.exchange_api_key(&api_key).await?)
    }
}

/// A local provider in front of a scripted `wiremock` upstream that holds
/// chosen answers until the test releases them.
///
/// Every request is forwarded to the upstream as it arrives, so the
/// upstream records it and scripts its answer; that answer is handed back
/// only once no hold matches the request's body; a hold matches a body
/// containing every one of its fragments. `wiremock`
/// answers on one thread after a fixed delay, so it cannot wait for a test
/// event; this provider orders a race by the test's own observations rather
/// than by elapsed time. A forward the upstream refuses answers `502`.
/// Dropping it stops serving; a held caller then sees its connection close.
pub struct HeldUpstream {
    /// The bound address.
    address: SocketAddr,
    /// The fragment sets whose answers are held.
    held: Arc<tokio::sync::watch::Sender<Vec<Vec<String>>>>,
    /// The serving task.
    serving: tokio::task::JoinHandle<()>,
}

/// What every [`HeldUpstream`] connection shares.
#[derive(Clone)]
struct Holding {
    /// The scripted upstream's base URL.
    upstream: String,
    /// The forwarding client.
    client: reqwest::Client,
    /// The fragment sets whose answers are held.
    held: Arc<tokio::sync::watch::Sender<Vec<Vec<String>>>>,
}

impl HeldUpstream {
    /// Binds a loopback port and forwards every request to `upstream`,
    /// holding none yet.
    ///
    /// # Errors
    /// Returns the bind failure.
    pub async fn start(upstream: &MockServer) -> std::io::Result<Self> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let address = listener.local_addr()?;
        let held = Arc::new(tokio::sync::watch::Sender::new(Vec::new()));
        let router = Router::new().fallback(forward).with_state(Holding {
            upstream: upstream.uri(),
            client: reqwest::Client::new(),
            held: Arc::clone(&held),
        });
        let serving = tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, router).await {
                tracing::error!(%error, "the held upstream stopped serving");
            }
        });
        Ok(Self {
            address,
            held,
            serving,
        })
    }

    /// The base URL every path prefix hangs off.
    pub fn uri(&self) -> String {
        format!("http://{}", self.address)
    }

    /// Holds the answer to every request whose body contains each of
    /// `fragments`, including one already waiting, until [`Self::release`].
    pub fn hold(&self, fragments: &[&str]) {
        let hold = fragments
            .iter()
            .map(|&fragment| fragment.to_owned())
            .collect();
        self.held.send_modify(|held| held.push(hold));
    }

    /// Hands back every answer the hold on `fragments` held, and answers
    /// its later requests at once.
    pub fn release(&self, fragments: &[&str]) {
        self.held
            .send_modify(|held| held.retain(|hold| hold.as_slice() != fragments));
    }
}

impl Drop for HeldUpstream {
    /// Stops serving.
    fn drop(&mut self) {
        self.serving.abort();
    }
}

/// Forwards one request to the scripted upstream, then hands back its
/// answer once no hold matches the request's body; an
/// unreadable request body answers `400`, and a refused forward `502`.
async fn forward(State(holding): State<Holding>, request: axum::extract::Request) -> Response {
    let (parts, body) = request.into_parts();
    let Ok(body) = axum::body::to_bytes(body, usize::MAX).await else {
        return (axum::http::StatusCode::BAD_REQUEST, "unreadable body").into_response();
    };
    let target = format!(
        "{}{}",
        holding.upstream,
        parts
            .uri
            .path_and_query()
            .map_or("/", axum::http::uri::PathAndQuery::as_str)
    );
    let mut headers = parts.headers;
    headers.remove(axum::http::header::HOST);
    let answered = holding
        .client
        .request(parts.method, target)
        .headers(headers)
        .body(body.clone())
        .send()
        .await;
    let (status, content_type, answer) = match answered {
        Ok(answered) => (
            answered.status(),
            answered.headers().get(CONTENT_TYPE).cloned(),
            answered.bytes().await,
        ),
        Err(error) => {
            return (axum::http::StatusCode::BAD_GATEWAY, error.to_string()).into_response();
        }
    };
    let Ok(answer) = answer else {
        return (axum::http::StatusCode::BAD_GATEWAY, "unreadable answer").into_response();
    };
    let text = String::from_utf8_lossy(&body).into_owned();
    // The sender lives as long as the serving task, so the wait ends only
    // when the request is no longer held.
    let mut held = holding.held.subscribe();
    let _released = held
        .wait_for(|held| {
            !held
                .iter()
                .any(|hold| hold.iter().all(|fragment| text.contains(fragment.as_str())))
        })
        .await;
    let mut response = (status, answer).into_response();
    if let Some(content_type) = content_type {
        response.headers_mut().insert(CONTENT_TYPE, content_type);
    }
    response
}
