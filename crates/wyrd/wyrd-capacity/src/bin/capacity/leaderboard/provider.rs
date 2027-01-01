//! The simulated provider every gateway calls: an OpenAI-compatible Chat
//! Completions endpoint that answers each question on a fixed clock.
//!
//! A buffered answer is released whole [`COMPLETE`] after the request
//! arrived. A stream releases its first content at [`FIRST`] and 49 more
//! chunks [`GAP`] apart, so its last content lands at [`COMPLETE`] too, then
//! finishes with its usage and `[DONE]`. Every release is a deadline from
//! the request's arrival, so one late chunk never delays the next. The
//! provider also keeps a [`Receipt`] of every call it is sent, whatever is
//! wrong with it.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use axum::serve::ListenerExt as _;
use axum::{Json, Router};
use bytes::Bytes;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::leaderboard::corpus::{ANSWER_TOKENS, CHUNKS, Corpus, INPUT_TOKENS};
use crate::leaderboard::record::Receipt;
use crate::leaderboard::{Mode, Result};

/// The model every permitted call names.
pub const MODEL: &str = "doc-model";

/// When a stream's first content is released.
pub const FIRST: Duration = Duration::from_millis(200);

/// Time between two content chunks of a stream.
pub const GAP: Duration = Duration::from_millis(20);

/// When a buffered answer, and a stream's last content, is released.
pub const COMPLETE: Duration = Duration::from_millis(1_180);

/// What each request is judged against, and the receipts it leaves.
struct Ledger {
    /// The questions it may be asked.
    corpus: Arc<Corpus>,
    /// The `Authorization` header a gateway must present.
    authorization: String,
    /// The callers' keys, which must never arrive.
    secrets: RwLock<Vec<String>>,
    /// Every call received since the last [`Provider::receipts`].
    received: Mutex<Vec<Arc<Received>>>,
}

/// One received call and how late its answer has been released so far.
struct Received {
    /// The receipt, its lateness still zero.
    receipt: Receipt,
    /// Most any part was released late, microseconds.
    late_us: AtomicU64,
}

impl Received {
    /// Waits for `deadline`, then notes how late it was met.
    async fn release_at(&self, deadline: Instant) {
        tokio::time::sleep_until(deadline).await;
        let late = Instant::now().saturating_duration_since(deadline);
        let late = u64::try_from(late.as_micros()).unwrap_or(u64::MAX);
        self.late_us.fetch_max(late, Ordering::Relaxed);
    }
}

/// A serving provider; dropping it stops it.
pub struct Provider {
    /// What its handlers share.
    ledger: Arc<Ledger>,
    /// The address it listens on.
    address: SocketAddr,
    /// The serving task.
    serving: JoinHandle<()>,
}

impl Drop for Provider {
    /// Stops accepting and answering calls.
    fn drop(&mut self) {
        self.serving.abort();
    }
}

impl Provider {
    /// Serves `corpus` on `bind` to callers presenting `credential`.
    ///
    /// # Errors
    ///
    /// Returns an error when the address cannot be bound.
    pub async fn serve(corpus: Arc<Corpus>, bind: &str, credential: &str) -> Result<Self> {
        let ledger = Arc::new(Ledger {
            corpus,
            authorization: format!("Bearer {credential}"),
            secrets: RwLock::default(),
            received: Mutex::default(),
        });
        let router = Router::new()
            .route("/v1/models", get(models))
            .route("/v1/chat/completions", post(complete))
            .with_state(Arc::clone(&ledger));
        let listener = TcpListener::bind(bind).await?;
        let address = listener.local_addr()?;
        let listener = listener.tap_io(|stream| {
            if let Err(error) = stream.set_nodelay(true) {
                tracing::warn!(%error, "the provider's socket keeps Nagle's delay");
            }
        });
        let serving = tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, router).await {
                tracing::error!(%error, "the simulated provider stopped");
            }
        });
        Ok(Self {
            ledger,
            address,
            serving,
        })
    }

    /// The address it listens on.
    pub const fn address(&self) -> SocketAddr {
        self.address
    }

    /// Starts a path: forgets earlier receipts and watches for `secrets`.
    pub fn watch(&self, secrets: Vec<String>) {
        *self
            .ledger
            .secrets
            .write()
            .unwrap_or_else(PoisonError::into_inner) = secrets;
        self.receipts();
    }

    /// Takes the receipt of every call received since the last take.
    pub fn receipts(&self) -> Vec<Receipt> {
        let received = std::mem::take(
            &mut *self
                .ledger
                .received
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        received
            .iter()
            .map(|call| Receipt {
                late_us: call.late_us.load(Ordering::Relaxed),
                ..call.receipt.clone()
            })
            .collect()
    }
}

/// The models a gateway may list at startup.
async fn models() -> Json<Value> {
    Json(json!({"object": "list", "data": [
        {"id": MODEL, "object": "model", "created": 0, "owned_by": "synthetic"},
        {"id": "other-model", "object": "model", "created": 0, "owned_by": "synthetic"},
    ]}))
}

/// Receipts one call and answers it on the clock its arrival starts.
async fn complete(State(ledger): State<Arc<Ledger>>, headers: HeaderMap, body: Bytes) -> Response {
    let arrived = Instant::now();
    let (received, question, number) = ledger.receive(&headers, &body);
    if !received.receipt.credential {
        return refusal(StatusCode::UNAUTHORIZED, "the provider credential is wrong");
    }
    let Some(question) = question else {
        return refusal(StatusCode::BAD_REQUEST, "the request is not a known one");
    };
    // Unique per received call, as a real provider's is: LiteLLM keys its
    // spend logs on it.
    let id = format!("chatcmpl-{}-{number}", uuid::Uuid::new_v4().simple());
    if received.receipt.mode == Mode::Streaming {
        return stream(ledger, received, question, id, arrived);
    }
    let answer = json!({
        "id": id, "object": "chat.completion", "created": 0, "model": MODEL,
        "choices": [{"index": 0, "finish_reason": "stop", "message":
            {"role": "assistant", "content": ledger.corpus.answer(question).concat()}}],
        "usage": usage(),
    });
    received.release_at(arrived + COMPLETE).await;
    Json(answer).into_response()
}

impl Ledger {
    /// Files the receipt of one call, returning it with the question it
    /// asks, when exact, and its number.
    fn receive(&self, headers: &HeaderMap, body: &[u8]) -> (Arc<Received>, Option<usize>, usize) {
        let request: Value = serde_json::from_slice(body).unwrap_or_default();
        let messages = request["messages"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let (id, question) = self.corpus.recognize(messages);
        let question = question.filter(|_| request["model"] == MODEL);
        let text = String::from_utf8_lossy(body);
        let leaks = |secret: &String| {
            text.contains(secret)
                || headers
                    .values()
                    .any(|value| String::from_utf8_lossy(value.as_bytes()).contains(secret))
        };
        let received = Arc::new(Received {
            receipt: Receipt {
                id,
                mode: if request["stream"] == true {
                    Mode::Streaming
                } else {
                    Mode::Buffered
                },
                credential: headers
                    .get(header::AUTHORIZATION)
                    .is_some_and(|value| value.as_bytes() == self.authorization.as_bytes()),
                caller_secret: self
                    .secrets
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .any(leaks),
                exact: question.is_some(),
                late_us: 0,
            },
            late_us: AtomicU64::new(0),
        });
        let mut all = self.received.lock().unwrap_or_else(PoisonError::into_inner);
        all.push(Arc::clone(&received));
        (received, question, all.len())
    }
}

/// Streams the answer to `question` from `arrived`.
fn stream(
    ledger: Arc<Ledger>,
    received: Arc<Received>,
    question: usize,
    id: String,
    arrived: Instant,
) -> Response {
    let event = move |choices: Value, usage: Value| {
        let chunk = json!({
            "id": id, "object": "chat.completion.chunk", "created": 0, "model": MODEL,
            "choices": choices, "usage": usage,
        });
        Ok::<_, std::convert::Infallible>(Bytes::from(format!("data: {chunk}\n\n")))
    };
    let events = async_stream::stream! {
        let chunks = ledger.corpus.answer(question);
        for (position, chunk) in (0u32..).zip(chunks) {
            received.release_at(arrived + FIRST + GAP * position).await;
            let mut delta = json!({"content": chunk});
            if position == 0 {
                delta["role"] = json!("assistant");
            }
            yield event(json!([{"index": 0, "delta": delta, "finish_reason": null}]), Value::Null);
        }
        yield event(json!([{"index": 0, "delta": {}, "finish_reason": "stop"}]), Value::Null);
        yield event(json!([]), usage());
        yield Ok(Bytes::from_static(b"data: [DONE]\n\n"));
    };
    debug_assert_eq!(
        FIRST + GAP * (u32::try_from(CHUNKS).unwrap_or(u32::MAX) - 1),
        COMPLETE
    );
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        Body::from_stream(events),
    )
        .into_response()
}

/// The usage of every answer.
fn usage() -> Value {
    json!({
        "prompt_tokens": INPUT_TOKENS,
        "completion_tokens": ANSWER_TOKENS,
        "total_tokens": INPUT_TOKENS + ANSWER_TOKENS,
    })
}

/// An OpenAI-shaped refusal.
fn refusal(status: StatusCode, message: &str) -> Response {
    let error = json!({"error": {"message": message, "type": "invalid_request_error"}});
    (status, Json(error)).into_response()
}
