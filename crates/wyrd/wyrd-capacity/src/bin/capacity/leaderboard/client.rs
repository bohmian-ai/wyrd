//! The client side of a load: the same scheduled sequence of calls sent to
//! any path, each answer checked to its end.
//!
//! Every time runs from the call's scheduled send, so a driver or gateway
//! that falls behind pays for it. An answer is usable only when its text,
//! single `stop`, usage and, for a stream, final `[DONE]` are all exact.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use futures_util::StreamExt as _;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::Instant;
use uuid::Uuid;

use crate::gateway::run::micros;
use crate::gateway::schedule::{Driven, Schedule, open_loop};
use crate::leaderboard::corpus::{ANSWER_TOKENS, Corpus, INPUT_TOKENS};
use crate::leaderboard::record::{Call, Workload};
use crate::leaderboard::{Mode, Result};

/// Calls that may be in flight at once: over four times the 236 a 200/s
/// load holds open, so the schedule is never throttled by its answers.
pub const IN_FLIGHT: usize = 1_024;

/// Longest one call may take.
const TIMEOUT: Duration = Duration::from_secs(30);

/// Where a path takes calls, and who may make them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Endpoint {
    /// Port it listens on.
    pub port: u16,
    /// Header a caller's key goes in.
    pub key_header: String,
    /// What precedes the key in that header.
    pub key_prefix: String,
    /// Header the request id goes in.
    pub id_header: String,
    /// The model name callers address.
    pub model: String,
    /// Each permitted caller's key.
    pub callers: Vec<String>,
    /// A working key with no access to the model.
    pub outsider: String,
}

/// Sends calls to one path over kept-alive connections.
#[derive(Clone)]
pub struct Client {
    /// The connection pool.
    http: reqwest::Client,
    /// The path's chat completions URL.
    url: reqwest::Url,
    /// Where keys and ids go.
    endpoint: Arc<Endpoint>,
    /// The questions.
    corpus: Arc<Corpus>,
}

/// The time an answer's first content arrived and the time it completed,
/// or why it was not usable.
type Answered = std::result::Result<[Instant; 2], String>;

impl Client {
    /// A client of `endpoint` on `host`.
    ///
    /// # Errors
    ///
    /// Returns an error when the URL or connection pool cannot be built.
    pub fn new(host: &str, endpoint: Endpoint, corpus: Arc<Corpus>) -> Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .http1_only()
                .timeout(TIMEOUT)
                .pool_idle_timeout(None)
                .build()?,
            url: format!("http://{host}:{}/v1/chat/completions", endpoint.port).parse()?,
            endpoint: Arc::new(endpoint),
            corpus,
        })
    }

    /// The request asking `question` as `id` with `key`.
    ///
    /// # Errors
    ///
    /// Returns an error when a key or header name cannot be sent.
    fn request(
        &self,
        mode: Mode,
        question: usize,
        id: Uuid,
        key: &str,
    ) -> Result<reqwest::RequestBuilder> {
        let mut body = json!({
            "model": self.endpoint.model,
            "messages": self.corpus.messages(question, id),
        });
        if mode == Mode::Streaming {
            body["stream"] = json!(true);
            body["stream_options"] = json!({"include_usage": true});
        }
        let mut headers = HeaderMap::with_capacity(3);
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let mut secret = HeaderValue::try_from(format!("{}{key}", self.endpoint.key_prefix))?;
        secret.set_sensitive(true);
        headers.insert(HeaderName::try_from(&self.endpoint.key_header)?, secret);
        headers.insert(
            HeaderName::try_from(&self.endpoint.id_header)?,
            HeaderValue::try_from(id.to_string())?,
        );
        Ok(self
            .http
            .post(self.url.clone())
            .headers(headers)
            .body(body.to_string()))
    }

    /// The status one buffered call with `key` is answered with.
    ///
    /// # Errors
    ///
    /// Returns an error when no answer arrives.
    pub async fn status(&self, key: &str) -> Result<u16> {
        let request = self.request(Mode::Buffered, 0, Uuid::new_v4(), key)?;
        Ok(request.send().await?.status().as_u16())
    }

    /// Offers `workload` in `mode`, calling `measuring` as the measured
    /// window opens, and returns what the driver did and every sent call.
    /// Returns once every call ended.
    ///
    /// # Panics
    ///
    /// Panics when the endpoint holds fewer keys than the corpus has callers.
    pub async fn load(
        &self,
        mode: Mode,
        workload: &Workload,
        measuring: impl Future<Output = ()>,
    ) -> (Driven, Vec<Call>) {
        let schedule = Schedule::new(
            [workload.warmup_seconds, workload.measured_seconds]
                .map(|seconds| (workload.rate, Duration::from_secs(seconds)))
                .to_vec(),
        );
        let start = Instant::now() + Duration::from_millis(50);
        let warmup = Duration::from_secs(workload.warmup_seconds);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let tasks = Mutex::new(JoinSet::new());
        let loading = open_loop(
            &schedule,
            start,
            Arc::new(Semaphore::new(IN_FLIGHT)),
            IN_FLIGHT,
            &tasks,
            |planned| {
                let (question, caller) = Corpus::sequence(planned.index);
                let (client, calls) = (self.clone(), Arc::clone(&calls));
                let (scheduled, warmup) = (start + planned.offset, planned.offset < warmup);
                async move {
                    // Wyrd replaces a request id that is not version 7.
                    let id = Uuid::now_v7();
                    let key = &client.endpoint.callers[caller];
                    let request = client.request(mode, question, id, key).ok()?;
                    let sent = Instant::now();
                    let answered = client.answer(mode, question, request).await;
                    let after = |at: Instant| micros(at.saturating_duration_since(scheduled));
                    let ended = Instant::now();
                    let ([first, done], error) = match answered {
                        Ok(times) => (times, None),
                        Err(error) => ([ended; 2], Some(error)),
                    };
                    calls
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(Call {
                            id,
                            caller,
                            warmup,
                            late_us: after(sent),
                            first_us: after(first),
                            done_us: after(done),
                            error,
                        });
                    Some(sent)
                }
            },
        );
        let observing = async {
            tokio::time::sleep_until(start + warmup).await;
            measuring.await;
        };
        // An arrival due as the window opens is launched before it is observed.
        let (driven, ()) = tokio::join!(biased; loading, observing);
        let calls = std::mem::take(&mut *calls.lock().unwrap_or_else(PoisonError::into_inner));
        (driven, calls)
    }

    /// Sends `request` and reads its whole answer to `question`.
    ///
    /// # Errors
    ///
    /// Returns what made the answer unusable.
    async fn answer(
        &self,
        mode: Mode,
        question: usize,
        request: reqwest::RequestBuilder,
    ) -> Answered {
        let expected = self.corpus.answer(question).concat();
        let response = request.send().await.map_err(describe)?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("status {}", status.as_u16()));
        }
        if mode == Mode::Buffered {
            let body = response.bytes().await.map_err(describe)?;
            let done = Instant::now();
            complete(&body, &expected)?;
            return Ok([done; 2]);
        }
        let mut events = Events::default();
        let mut first = None;
        let mut body = response.bytes_stream();
        while let Some(part) = body.next().await {
            let part = part.map_err(describe)?;
            let arrived = Instant::now();
            if events.read(&part)? {
                first.get_or_insert(arrived);
            }
        }
        let done = Instant::now();
        events.finish(&expected)?;
        first
            .map(|first| [first, done])
            .ok_or_else(|| "no content arrived".to_owned())
    }
}

/// A transport failure without its URL.
fn describe(error: reqwest::Error) -> String {
    if error.is_timeout() {
        return "timed out".to_owned();
    }
    error.without_url().to_string()
}

/// Checks a buffered answer.
///
/// # Errors
///
/// Returns what is wrong with its text, finish or usage.
fn complete(body: &[u8], expected: &str) -> std::result::Result<(), String> {
    let answer: Value =
        serde_json::from_slice(body).map_err(|_| "the answer is not JSON".to_owned())?;
    let choice = &answer["choices"][0];
    if choice["message"]["content"] != expected {
        return Err("the answer's text is wrong".to_owned());
    }
    if choice["finish_reason"] != "stop" {
        return Err("the answer did not finish with stop".to_owned());
    }
    usage(&answer["usage"])
}

/// Checks an answer's usage.
///
/// # Errors
///
/// Returns an error when a count is missing or wrong.
fn usage(usage: &Value) -> std::result::Result<(), String> {
    let owed = [
        ("prompt_tokens", INPUT_TOKENS),
        ("completion_tokens", ANSWER_TOKENS),
        ("total_tokens", INPUT_TOKENS + ANSWER_TOKENS),
    ];
    if owed.iter().any(|(count, owed)| usage[*count] != *owed) {
        return Err("the answer's usage is wrong".to_owned());
    }
    Ok(())
}

/// A streamed answer read so far, whatever pieces it arrives in. Gateways
/// may merge chunks, add fields and send comments; the text, finish, usage
/// and ending must still be exact.
#[derive(Default)]
struct Events {
    /// Bytes of a line still arriving.
    partial: Vec<u8>,
    /// Content so far.
    text: String,
    /// Whether the answer finished with `stop`.
    stopped: bool,
    /// Whether exact usage arrived.
    accounted: bool,
    /// Whether `[DONE]` arrived.
    done: bool,
}

impl Events {
    /// Reads `bytes` and returns whether they completed any content.
    ///
    /// # Errors
    ///
    /// Returns an error for an event that is not a chat completion chunk,
    /// reports an error, repeats the finish, misstates usage, or follows
    /// the ending.
    fn read(&mut self, bytes: &Bytes) -> std::result::Result<bool, String> {
        let mut content = false;
        for piece in bytes.split_inclusive(|byte| *byte == b'\n') {
            self.partial.extend_from_slice(piece);
            if piece.ends_with(b"\n") {
                let line = std::mem::take(&mut self.partial);
                content |= self.line(line.trim_ascii_end())?;
            }
        }
        Ok(content)
    }

    /// Reads one line and returns whether it held content.
    ///
    /// # Errors
    ///
    /// As [`Self::read`].
    fn line(&mut self, line: &[u8]) -> std::result::Result<bool, String> {
        let Some(data) = line.strip_prefix(b"data:") else {
            return Ok(false);
        };
        if self.done {
            return Err("the stream continued after [DONE]".to_owned());
        }
        let data = data.trim_ascii();
        if data == b"[DONE]" {
            self.done = true;
            return Ok(false);
        }
        let chunk: Value =
            serde_json::from_slice(data).map_err(|_| "a stream event is not JSON".to_owned())?;
        if !chunk["error"].is_null() {
            return Err("the stream reported an error".to_owned());
        }
        if !chunk["usage"].is_null() {
            usage(&chunk["usage"])?;
            self.accounted = true;
        }
        let choice = &chunk["choices"][0];
        let content = choice["delta"]["content"].as_str().unwrap_or_default();
        if !content.is_empty() && self.stopped {
            return Err("content followed the finish".to_owned());
        }
        self.text.push_str(content);
        match choice["finish_reason"].as_str() {
            None => {}
            Some("stop") if !self.stopped => self.stopped = true,
            Some(_) => return Err("the stream finished wrongly".to_owned()),
        }
        Ok(!content.is_empty())
    }

    /// Checks the ended stream against the `expected` text. Its last line
    /// counts without a newline, as OpenAI's own clients read it: Kong ends
    /// with a bare `data: [DONE]`.
    ///
    /// # Errors
    ///
    /// Returns what the stream lacked.
    fn finish(mut self, expected: &str) -> std::result::Result<(), String> {
        let last = std::mem::take(&mut self.partial);
        self.line(last.trim_ascii_end())?;
        let missing = [
            (self.text == expected, "the answer's text is wrong"),
            (self.stopped, "the stream never finished"),
            (self.accounted, "the stream reported no usage"),
            (self.done, "the stream ended without [DONE]"),
        ];
        match missing.iter().find(|(held, _)| !held) {
            Some((_, problem)) => Err((*problem).to_owned()),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::{Events, complete};

    /// A stream of two content chunks with `usage` and `ending`.
    fn stream(usage: u64, ending: &str) -> String {
        format!(
            concat!(
                ": keep-alive\n\n",
                "data: {{\"choices\":[{{\"delta\":{{\"content\":\"The\"}},\"finish_reason\":null}}]}}\n\n",
                "data: {{\"choices\":[{{\"delta\":{{\"content\":\" plan\"}},\"finish_reason\":null}}]}}\r\n\r\n",
                "data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":",
                "{{\"prompt_tokens\":{},\"completion_tokens\":300,\"total_tokens\":8300}}}}\n\n{}"
            ),
            usage, ending
        )
    }

    /// Reads `text` in `size`-byte pieces and returns the piece that first
    /// completed content, with the verdict.
    fn read(text: &str, size: usize) -> Result<Option<usize>, String> {
        let mut events = Events::default();
        let mut first = None;
        for (index, piece) in text.as_bytes().chunks(size).enumerate() {
            if events.read(&Bytes::copy_from_slice(piece))? {
                first.get_or_insert(index);
            }
        }
        events.finish("The plan").map(|()| first)
    }

    /// Content counts as arrived only once its whole event has, however the
    /// stream is cut, and a merged finish and usage is accepted.
    ///
    /// # Panics
    ///
    /// Panics when a partial frame is misread or timed early.
    #[test]
    fn partial_frames_are_read_whole() {
        let text = stream(8_000, "data: [DONE]\n\n");
        let complete = text.find("null}]}\n").unwrap() + 7;
        for size in [1, 7, 64, text.len()] {
            assert_eq!(read(&text, size), Ok(Some(complete / size)), "{size}");
            assert!(read(text.trim_end(), size).is_ok(), "a bare [DONE]");
        }
    }

    /// A stream with wrong usage, no `[DONE]`, a cut ending, text after its
    /// finish or wrong text is refused, as is a buffered answer whose usage
    /// is wrong.
    ///
    /// # Panics
    ///
    /// Panics when an unusable answer is accepted.
    #[test]
    fn an_unusable_answer_is_refused() {
        let refused = |text: &str| read(text, 16).unwrap_err();
        let done = "data: [DONE]\n\n";
        assert_eq!(refused(&stream(7_999, done)), "the answer's usage is wrong");
        assert_eq!(
            refused(&stream(8_000, "")),
            "the stream ended without [DONE]"
        );
        assert_eq!(
            refused(&stream(8_000, "data: [DON")),
            "a stream event is not JSON"
        );
        assert_eq!(
            refused(&stream(8_000, "data: [DONE]\n\ndata: {}\n\n")),
            "the stream continued after [DONE]"
        );
        assert_eq!(
            refused(&stream(
                8_000,
                "data: {\"choices\":[{\"delta\":{\"content\":\"!\"}}]}\n\n"
            )),
            "content followed the finish"
        );
        assert_eq!(
            refused(&stream(8_000, done).replace(" plan", " plans")),
            "the answer's text is wrong"
        );
        let body = |tokens: u64| {
            serde_json::json!({
                "choices": [{"message": {"content": "The plan"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 8_000, "completion_tokens": tokens, "total_tokens": 8_300},
            })
            .to_string()
        };
        assert_eq!(complete(body(300).as_bytes(), "The plan"), Ok(()));
        assert!(complete(body(299).as_bytes(), "The plan").is_err());
    }
}
