//! Server-free local OpenAI-compatible upstream and response fixtures shared
//! by capacity benchmarks and gateway journeys.
//!
//! Every answer an `OpenAI`-compatible upstream gives is built here: the
//! buffered completion ([`completion`], or [`sized_completion`]), and the Chat
//! Completions stream ([`chat_events`]) whose frames [`PacedUpstream`] writes
//! one at a time. [`pick`] reads only the request and answer members a fixture
//! judges or routes by, under a decoded value's rules.

use std::borrow::Cow;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde::Deserialize;
use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Value, json};
use wyrd_benchmark::{Cohort, Observation};

/// Buffered Chat Completions answer the mock upstream returns.
pub fn completion() -> Value {
    json!({
        "id": "chatcmpl-typed",
        "object": "chat.completion",
        "created": 1,
        "model": "gpt-4o",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop", "logprobs": null}],
        "usage": {"prompt_tokens": 11, "completion_tokens": 4, "total_tokens": 15},
    })
}

/// A buffered Chat Completions answer whose message content is
/// `content_bytes` bytes of [`prose`], for answers of a chosen size.
pub fn sized_completion(content_bytes: usize) -> Value {
    let mut completion = completion();
    completion["choices"][0]["message"]["content"] = json!(prose(content_bytes));
    completion
}

/// A buffered Chat Completions answer whose message content is a passing
/// Verdict citing the whole of slot `slot`, with the fixed usage of
/// [`completion`], for an Agent check that answers in the plain
/// `verdict` format.
pub fn verdict_completion(slot: &str) -> Value {
    let mut completion = completion();
    completion["choices"][0]["message"]["content"] = json!(
        json!({
            "outcome": "passed",
            "reason": "the fixture judges every answer acceptable",
            "citations": [{"slot": slot, "locator": {"json_pointer": ""}, "quote": null}],
        })
        .to_string()
    );
    completion
}

/// Exactly `bytes` bytes of ASCII English-like text, identical on every
/// call, so sized messages compress like chat rather than like one
/// repeated byte.
pub fn prose(bytes: usize) -> String {
    const WORDS: [&str; 64] = [
        "the",
        "model",
        "returns",
        "a",
        "summary",
        "of",
        "each",
        "request",
        "and",
        "its",
        "context",
        "when",
        "users",
        "ask",
        "about",
        "billing",
        "orders",
        "shipping",
        "we",
        "should",
        "check",
        "account",
        "status",
        "before",
        "answering",
        "please",
        "confirm",
        "your",
        "email",
        "address",
        "so",
        "that",
        "I",
        "can",
        "look",
        "up",
        "recent",
        "invoices",
        "refund",
        "policy",
        "allows",
        "returns",
        "within",
        "thirty",
        "days",
        "after",
        "delivery",
        "if",
        "item",
        "is",
        "unused",
        "otherwise",
        "contact",
        "support",
        "team",
        "for",
        "help",
        "with",
        "this",
        "issue",
        "today",
        "thanks",
        "again",
        "next",
    ];
    let mut text = String::with_capacity(bytes + 16);
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut sentence = 0;
    while text.len() < bytes {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        // The modulus keeps the index below `WORDS.len()`.
        let word = WORDS[usize::try_from(state % 64).unwrap_or_default()];
        text.push_str(word);
        sentence += 1;
        text.push_str(if sentence % 12 == 0 { ". " } else { " " });
    }
    text.truncate(bytes);
    text
}

/// The frames of one Chat Completions stream with id `id`, each one
/// complete server-sent event: `chunks` data events of one content
/// character each (the first naming the assistant role, the last
/// finishing with `stop`), then a usage event and the `[DONE]` sentinel.
pub fn chat_event_frames(id: &str, chunks: usize) -> Vec<String> {
    let mut frames: Vec<String> = (0..chunks)
        .map(|index| {
            let delta = if index == 0 {
                json!({"role": "assistant", "content": "x"})
            } else {
                json!({"content": "x"})
            };
            let finish = (index + 1 == chunks).then_some("stop");
            let chunk = json!({
                "id": id,
                "object": "chat.completion.chunk",
                "created": 1,
                "model": "gpt-4o",
                "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
            });
            format!("data: {chunk}\n\n")
        })
        .collect();
    let usage = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "gpt-4o",
        "choices": [],
        "usage": {"prompt_tokens": 11, "completion_tokens": 4, "total_tokens": 15},
    });
    frames.push(format!("data: {usage}\n\n"));
    frames.push("data: [DONE]\n\n".to_owned());
    frames
}

/// One whole Chat Completions stream: [`chat_event_frames`] joined.
pub fn chat_events(id: &str, chunks: usize) -> String {
    chat_event_frames(id, chunks).concat()
}

/// How [`PacedUpstream`] answers: each answer's delays and stream length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pacing {
    /// Wait before a buffered answer's headers and body.
    pub buffered_delay: Duration,
    /// Content bytes of a buffered answer.
    pub buffered_bytes: usize,
    /// Wait before a stream's headers and first data event.
    pub stream_delay: Duration,
    /// Data events of a stream.
    pub chunks: usize,
    /// Wait between consecutive data events of a stream.
    pub chunk_interval: Duration,
}

/// Monotonic send times [`PacedUpstream`] recorded, by call marker.
type Sends = Arc<Mutex<HashMap<String, Vec<Instant>>>>;

/// The buffered answer [`PacedUpstream::replying`] builds from one request
/// body, or `None` to refuse it.
pub type Reply = Arc<dyn Fn(&[u8]) -> Option<Bytes> + Send + Sync>;

/// What every [`PacedUpstream`] connection shares.
#[derive(Clone)]
struct Paced {
    /// The answer shape.
    pacing: Pacing,
    /// The buffered answer's body, built once.
    buffered: Bytes,
    /// Where a sized answer's content starts in `buffered`, which each call
    /// overwrites with its marker ([`Self::marked`]); `None` for a fixed
    /// answer.
    content: Option<usize>,
    /// Builds each buffered answer from its request instead, when set.
    reply: Option<Reply>,
    /// Frame send times of calls not yet taken.
    sends: Sends,
    /// Calls whose send times may be held at once; a later call is answered
    /// but not recorded.
    bound: usize,
}

/// A bounded local `OpenAI`-compatible provider that actually delays its
/// headers and paces its stream body, one data event per write.
///
/// It serves `POST /v1/chat/completions` under any path prefix. The call's
/// marker is its first message's content, which the caller makes unique. A
/// buffered call waits [`Pacing::buffered_delay`] and answers a sized
/// completion whose content starts with the marker, so two calls never share
/// an answer though every answer has the same size, or what its [`Reply`]
/// builds from the request; a `stream: true` call waits [`Pacing::stream_delay`], then
/// writes [`chat_event_frames`] with the marker as its id,
/// [`Pacing::chunk_interval`] apart. Just before handing each data event (or
/// the buffered body) to the connection it records [`Instant::now`] under
/// the marker; a handed frame is not proof of receipt. Nothing else is
/// recorded, and at most `bound` calls' times are held until
/// [`Self::take`] removes them. Dropping it stops serving.
///
/// In a benchmark process each answer is one [`FIXTURE_ROOT`] observation,
/// classified by the benchmark metadata the Gateway forwarded, from the
/// request's arrival to its answer's headers, with the paced delay excluded
/// and its `parse` and `answer` components; a stream's paced body is not
/// part of it.
pub struct PacedUpstream {
    /// The bound address.
    address: SocketAddr,
    /// Recorded send times.
    sends: Sends,
    /// The serving task.
    serving: tokio::task::JoinHandle<()>,
}

impl PacedUpstream {
    /// Binds a loopback port and serves `pacing`, holding at most `bound`
    /// calls' send times.
    ///
    /// # Errors
    /// Returns the bind failure.
    pub async fn start(pacing: Pacing, bound: usize) -> std::io::Result<Self> {
        let completion = sized_completion(pacing.buffered_bytes).to_string();
        let content = completion
            .find(CONTENT_MEMBER)
            .map(|at| at + CONTENT_MEMBER.len());
        Self::serve(pacing, bound, Bytes::from(completion), content, None).await
    }

    /// [`Self::start`], answering every buffered call with `completion`
    /// instead of a sized one; [`Pacing::buffered_bytes`] is unused.
    ///
    /// # Errors
    /// Returns the bind failure.
    pub async fn answering(
        pacing: Pacing,
        bound: usize,
        completion: &Value,
    ) -> std::io::Result<Self> {
        Self::serve(
            pacing,
            bound,
            Bytes::from(completion.to_string()),
            None,
            None,
        )
        .await
    }

    /// [`Self::start`], answering every buffered call with what `reply`
    /// builds from its request body, so a scripted conversation answers each
    /// turn from that request's own messages; a request `reply` refuses is
    /// answered `400`. [`Pacing::buffered_bytes`] is unused.
    ///
    /// # Errors
    /// Returns the bind failure.
    pub async fn replying(pacing: Pacing, bound: usize, reply: Reply) -> std::io::Result<Self> {
        Self::serve(pacing, bound, Bytes::new(), None, Some(reply)).await
    }

    /// Binds a loopback port and serves `pacing` with the buffered answer
    /// `buffered`, marked at `content` when given, or what `reply` builds,
    /// holding at most `bound` calls' send times.
    ///
    /// # Errors
    /// Returns the bind failure.
    async fn serve(
        pacing: Pacing,
        bound: usize,
        buffered: Bytes,
        content: Option<usize>,
        reply: Option<Reply>,
    ) -> std::io::Result<Self> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let address = listener.local_addr()?;
        let sends: Sends = Arc::default();
        let router = Router::new()
            .route("/{*path}", post(answer))
            .with_state(Paced {
                pacing,
                buffered,
                content,
                reply,
                sends: Arc::clone(&sends),
                bound,
            });
        let serving = tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, router).await {
                tracing::error!(%error, "the paced upstream stopped serving");
            }
        });
        Ok(Self {
            address,
            sends,
            serving,
        })
    }

    /// The base URL every path prefix hangs off.
    pub fn uri(&self) -> String {
        format!("http://{}", self.address)
    }

    /// Removes and returns the send times recorded for `marker`: one for a
    /// buffered answer, one per data event for a stream, in send order.
    pub fn take(&self, marker: &str) -> Vec<Instant> {
        self.sends
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(marker)
            .unwrap_or_default()
    }

    /// Calls whose send times are held, for bounding evidence.
    pub fn held(&self) -> usize {
        self.sends
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Drops every held send time, between measured windows.
    pub fn clear(&self) {
        self.sends
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

impl Drop for PacedUpstream {
    /// Stops serving.
    fn drop(&mut self) {
        self.serving.abort();
    }
}

/// What precedes a serialized completion's message content.
const CONTENT_MEMBER: &str = "\"content\":\"";

impl Paced {
    /// The buffered answer of the call `marker`: a sized one with the first
    /// bytes of its content replaced by the marker, at an unchanged size. A
    /// marker that needs JSON escaping or exceeds the content is not echoed.
    fn marked(&self, marker: &str) -> Bytes {
        let plain = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'-';
        match self.content {
            Some(at) if marker.len() <= self.pacing.buffered_bytes && marker.bytes().all(plain) => {
                let mut answer = self.buffered.to_vec();
                answer[at..at + marker.len()].copy_from_slice(marker.as_bytes());
                Bytes::from(answer)
            }
            _ => self.buffered.clone(),
        }
    }

    /// Records one send for `marker` now, unless `bound` calls are held.
    fn record(&self, marker: &str) {
        let mut sends = self.sends.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(times) = sends.get_mut(marker) {
            times.push(Instant::now());
        } else if sends.len() < self.bound {
            sends.insert(marker.to_owned(), vec![Instant::now()]);
        }
    }
}

/// Waits `delay`, or not at all when it is zero, so an instant answer
/// costs no timer tick.
async fn pause(delay: Duration) {
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
}

/// Path of a chat request's marker: its first message's content.
const MARKER: &[Step] = &[Step::Key("messages"), Step::Index(0), Step::Key("content")];

/// Path of a chat request's `stream` member.
const STREAM: &[Step] = &[Step::Key("stream")];

/// The benchmark root of one [`PacedUpstream`] answer, apart from the
/// driver's own client work although both run in the driver process.
pub const FIXTURE_ROOT: &str = "fixture.upstream";

/// Waits `delay` like [`pause`], excluding the wait from `observation`.
async fn paused(delay: Duration, observation: &mut Observation) {
    let started = observation.now();
    pause(delay).await;
    if let Some(started) = started {
        observation.exclude(started.elapsed());
    }
}

/// Answers one chat completion as [`PacedUpstream`] documents; a body that
/// is not a JSON chat request is refused with `400`.
async fn answer(State(paced): State<Paced>, headers: HeaderMap, body: Bytes) -> Response {
    let mut observation = Observation::start(FIXTURE_ROOT, || Cohort::of_headers(&headers));
    let started = observation.now();
    let picked = pick(&body, [MARKER, STREAM]);
    observation.since("parse", started);
    let Ok([marker, stream]) = picked else {
        observation.finish(wyrd_benchmark::ERROR);
        return (axum::http::StatusCode::BAD_REQUEST, "not json").into_response();
    };
    let marker = match marker {
        Some(Leaf::Str(marker)) => marker,
        _ => Cow::Borrowed(""),
    };
    let pacing = paced.pacing;
    if stream != Some(Leaf::Bool(true)) {
        paused(pacing.buffered_delay, &mut observation).await;
        let started = observation.now();
        let buffered = match &paced.reply {
            None => Some(paced.marked(&marker)),
            Some(reply) => reply(&body),
        };
        let Some(buffered) = buffered else {
            observation.finish(wyrd_benchmark::ERROR);
            return (axum::http::StatusCode::BAD_REQUEST, "no scripted answer").into_response();
        };
        paced.record(&marker);
        let answer = ([(CONTENT_TYPE, "application/json")], buffered).into_response();
        observation.since("answer", started);
        observation.finish(wyrd_benchmark::SUCCESS);
        return answer;
    }
    let marker = marker.into_owned();
    paused(pacing.stream_delay, &mut observation).await;
    let started = observation.now();
    let frames = chat_event_frames(&marker, pacing.chunks);
    let events = async_stream::stream! {
        for (index, frame) in frames.into_iter().enumerate() {
            if index > 0 && index < pacing.chunks {
                pause(pacing.chunk_interval).await;
            }
            if index < pacing.chunks {
                paced.record(&marker);
            }
            yield Ok::<Bytes, std::convert::Infallible>(Bytes::from(frame));
        }
    };
    let answer = (
        [(CONTENT_TYPE, "text/event-stream")],
        Body::from_stream(events),
    )
        .into_response();
    observation.since("answer", started);
    observation.finish(wyrd_benchmark::SUCCESS);
    answer
}

/// One step of a [`pick`] path: an object member or an array element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The member of this name.
    Key(&'static str),
    /// The element at this position.
    Index(usize),
}

/// The scalar [`pick`] found at a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Leaf<'a> {
    /// A string, borrowed from the document unless it holds escapes.
    Str(Cow<'a, str>),
    /// An integer a decoded [`Value`] holds as unsigned.
    U64(u64),
    /// A Boolean.
    Bool(bool),
}

/// Reads `json` as a [`Value`] decode reads it, with the same syntax, number,
/// string, nesting, and trailing-input rules and the last of duplicate
/// members winning, but keeps only the scalar at each of `paths`, so no other
/// member is materialized and an unescaped string is borrowed from `json`.
///
/// A path holds `None` where indexing the decoded value along it reaches no
/// string, unsigned integer, or Boolean.
///
/// # Errors
///
/// Returns the JSON error of a document that does not decode as a [`Value`].
///
/// # Panics
///
/// Fails to compile for more than 64 paths.
pub fn pick<'a, const N: usize>(
    json: &'a [u8],
    paths: [&[Step]; N],
) -> serde_json::Result<[Option<Leaf<'a>>; N]> {
    const { assert!(N <= 64, "pick reads at most 64 paths") };
    let mut picked = std::array::from_fn(|_| None);
    let mut deserializer = serde_json::Deserializer::from_slice(json);
    Walk {
        paths: &paths,
        picked: &mut picked,
        matching: (0..N).fold(0, |mask, path| mask | 1 << path),
        depth: 0,
    }
    .deserialize(&mut deserializer)?;
    deserializer.end()?;
    Ok(picked)
}

/// One value of [`pick`]'s document at `depth`, under which the paths of the
/// `matching` mask continue.
struct Walk<'s, 'de> {
    /// Every requested path.
    paths: &'s [&'s [Step]],
    /// The scalar found for each path so far.
    picked: &'s mut [Option<Leaf<'de>>],
    /// Paths this value lies on, one bit per path.
    matching: u64,
    /// Steps from the document to this value.
    depth: usize,
}

impl<'de> Walk<'_, 'de> {
    /// The matching paths that `keep` accepts.
    fn select(&self, keep: impl Fn(&[Step]) -> bool) -> u64 {
        (0..self.paths.len())
            .filter(|&index| self.matching & 1 << index != 0 && keep(self.paths[index]))
            .fold(0, |mask, index| mask | 1 << index)
    }

    /// A walk of this value's child on the paths of `matching`.
    fn child(&mut self, matching: u64) -> Walk<'_, 'de> {
        Walk {
            paths: self.paths,
            picked: &mut *self.picked,
            matching,
            depth: self.depth + 1,
        }
    }

    /// Stores the scalar `leaf` makes for every path ending at this value.
    fn leaf(self, leaf: impl FnOnce() -> Option<Leaf<'de>>) {
        let ending = self.select(|path| path.len() == self.depth);
        if ending != 0 {
            let leaf = leaf();
            for (index, picked) in self.picked.iter_mut().enumerate() {
                if ending & 1 << index != 0 {
                    picked.clone_from(&leaf);
                }
            }
        }
    }
}

impl<'de> DeserializeSeed<'de> for Walk<'_, 'de> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Walk<'_, 'de> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<(), E> {
        self.leaf(|| Some(Leaf::Bool(value)));
        Ok(())
    }

    fn visit_i64<E>(self, value: i64) -> Result<(), E> {
        self.leaf(|| u64::try_from(value).ok().map(Leaf::U64));
        Ok(())
    }

    fn visit_u64<E>(self, value: u64) -> Result<(), E> {
        self.leaf(|| Some(Leaf::U64(value)));
        Ok(())
    }

    fn visit_f64<E>(self, _: f64) -> Result<(), E> {
        self.leaf(|| None);
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<(), E> {
        self.leaf(|| None);
        Ok(())
    }

    fn visit_borrowed_str<E>(self, value: &'de str) -> Result<(), E> {
        self.leaf(|| Some(Leaf::Str(Cow::Borrowed(value))));
        Ok(())
    }

    fn visit_str<E>(self, value: &str) -> Result<(), E> {
        self.leaf(|| Some(Leaf::Str(Cow::Owned(value.to_owned()))));
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> Result<(), A::Error> {
        let mut index = 0;
        loop {
            let under = self.select(|path| path.get(self.depth) == Some(&Step::Index(index)));
            if seq.next_element_seed(self.child(under))?.is_none() {
                return Ok(());
            }
            index += 1;
        }
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<(), A::Error> {
        while let Some(Name(name)) = map.next_key()? {
            let under = self.select(
                |path| matches!(path.get(self.depth), Some(Step::Key(key)) if *key == name),
            );
            // A later duplicate replaces the earlier value whole.
            for (index, picked) in self.picked.iter_mut().enumerate() {
                if under & 1 << index != 0 {
                    *picked = None;
                }
            }
            map.next_value_seed(self.child(under))?;
        }
        Ok(())
    }
}

/// An object member name, borrowed from the document unless it holds escapes.
#[derive(Deserialize)]
#[serde(transparent)]
struct Name<'a>(#[serde(borrow)] Cow<'a, str>);

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::time::Duration;

    use serde_json::Value;

    use super::{
        Leaf, MARKER, PacedUpstream, Pacing, STREAM, chat_events, pick, prose, sized_completion,
    };

    /// The upstream's former projection of `body`: its marker and whether it
    /// streams, from a decoded value.
    fn decoded(body: &[u8]) -> Option<(String, bool)> {
        let request = serde_json::from_slice::<Value>(body).ok()?;
        let marker = request["messages"][0]["content"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        Some((marker, request["stream"] == Value::Bool(true)))
    }

    /// The upstream's projection of `body` through [`pick`].
    fn picked(body: &[u8]) -> Option<(Cow<'_, str>, bool)> {
        let [marker, stream] = pick(body, [MARKER, STREAM]).ok()?;
        let marker = match marker {
            Some(Leaf::Str(marker)) => marker,
            _ => Cow::Borrowed(""),
        };
        Some((marker, stream == Some(Leaf::Bool(true))))
    }

    /// The paced upstream reads a request's marker and stream flag exactly
    /// as its decoded-value projection did, over escaped, duplicate,
    /// mistyped, numeric, deep, and malformed bodies, borrowing an unescaped
    /// marker from the body; served, a non-JSON body is refused, a buffered
    /// call is answered and recorded under its marker, and only `stream:
    /// true` streams.
    ///
    /// # Panics
    ///
    /// Panics when a projection or an answer differs.
    #[tokio::test]
    async fn paced_request_projection_preserves_validation_and_routing() {
        wyrd_tls::install_crypto_provider().expect("install rustls crypto provider");
        let deep = |depth: usize| {
            format!(
                r#"{{"messages":[{{"content":"m"}}],"x":{}{}}}"#,
                "[".repeat(depth),
                "]".repeat(depth)
            )
        };
        let mut cases: Vec<String> = [
            r#"{"model":"m","messages":[{"role":"system","content":"plain"},{"content":"x"}]}"#,
            r#"{"messages":[{"content":"plain"}],"stream":true}"#,
            r#"{"messages":[{"content":"plain"}],"stream":false}"#,
            r#"{"messages":[{"content":"plain"}],"stream":"true"}"#,
            r#"{"messages":[{"content":"plain"}],"stream":1}"#,
            r#"{"messages":[{"content":"plain"}],"stream":null}"#,
            r#"{"messages":[{"content":"q\"é\n"}]}"#,
            r#"{"messages":[{"content":"a"}],"messages":[{"content":"b"}]}"#,
            r#"{"messages":[{"content":"a"}],"messages":[]}"#,
            r#"{"messages":[{"content":"a","content":7}]}"#,
            r#"{"stream":true,"stream":false,"messages":[{"content":"a"}]}"#,
            r#"{"stream":false,"stream":true,"messages":[{"content":"a"}]}"#,
            r#"{"messages":[{"content":"escaped name"}],"stream":true}"#,
            r#"{"messages":{"0":{"content":"object"}}}"#,
            r#"{"messages":[["content"]]}"#,
            r#"{"messages":[{"content":["a"]}]}"#,
            r#"{"messages":[{"content":{"text":"a"}}]}"#,
            r#"[{"messages":[{"content":"a"}]}]"#,
            r#""messages""#,
            "{}",
            r#"{"messages":[{"content":"a"}],"n":1e400}"#,
            r#"{"messages":[{"content":"a"}],"n":-0,"f":1.5,"i":-7}"#,
            r#"{"messages":[{"content":"\ud800"}]}"#,
            r#"{"messages":[{"content":"🦀"}]}"#,
            r#"{"messages":[{"content":"a"}]} "#,
            r#"{"messages":[{"content":"a"}]}x"#,
            r#"{"messages":[{"content":"a"}"#,
            "",
        ]
        .map(str::to_owned)
        .into();
        cases.extend([deep(100), deep(126), deep(127), deep(400)]);
        let mut decodable = 0;
        for case in &cases {
            let expected = decoded(case.as_bytes());
            let got = picked(case.as_bytes());
            assert_eq!(
                got.as_ref()
                    .map(|(marker, stream)| (marker.as_ref(), *stream)),
                expected
                    .as_ref()
                    .map(|(marker, stream)| (marker.as_str(), *stream)),
                "{case}"
            );
            decodable += usize::from(expected.is_some());
        }
        assert_eq!(decodable, 25, "decodable bodies");

        let body = format!(
            r#"{{"messages":[{{"content":"marker-1"}},{{"content":"{}"}}]}}"#,
            prose(65_536)
        );
        let (marker, _) = picked(body.as_bytes()).expect("decodes");
        let Cow::Borrowed(marker) = marker else {
            panic!("an unescaped marker is borrowed");
        };
        assert!(body.as_bytes().as_ptr_range().contains(&marker.as_ptr()));
        assert!(matches!(
            picked(br#"{"messages":[{"content":"a\nb"}]}"#),
            Some((Cow::Owned(_), false))
        ));

        let upstream = PacedUpstream::start(
            Pacing {
                buffered_delay: Duration::ZERO,
                buffered_bytes: 16,
                stream_delay: Duration::ZERO,
                chunks: 3,
                chunk_interval: Duration::ZERO,
            },
            8,
        )
        .await
        .expect("upstream starts");
        let http = reqwest::Client::new();
        let send = |body: String| {
            http.post(format!("{}/chat/v1/chat/completions", upstream.uri()))
                .header("content-type", "application/json")
                .body(body)
                .send()
        };
        let refused = send("not json".to_owned()).await.expect("answers");
        assert_eq!(refused.status(), 400);
        let buffered = send(body.clone()).await.expect("answers");
        assert_eq!(buffered.status(), 200);
        let answer: Value = buffered.json().await.expect("json answer");
        let mut marked = sized_completion(16);
        marked["choices"][0]["message"]["content"] =
            Value::from(format!("marker-1{}", &prose(16)[8..]));
        assert_eq!(answer, marked, "the answer names its call at the same size");
        assert_eq!(upstream.take("marker-1").len(), 1, "one buffered send");
        let streamed = send(r#"{"messages":[{"content":"q\"m"}],"stream":true}"#.to_owned())
            .await
            .expect("answers")
            .text()
            .await
            .expect("stream body");
        assert_eq!(streamed, chat_events("q\"m", 3));
        assert_eq!(upstream.take("q\"m").len(), 3, "one send per data event");
        let unstreamed = send(r#"{"messages":[{"content":"s"}],"stream":"true"}"#.to_owned())
            .await
            .expect("answers");
        assert_eq!(
            unstreamed.headers()["content-type"],
            "application/json",
            "only a Boolean true streams"
        );
    }
}
