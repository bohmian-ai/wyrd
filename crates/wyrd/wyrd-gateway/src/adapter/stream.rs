//! Incremental relay of provider server-sent event answers.
//!
//! [`relay`] reads one upstream stream in a spawned task and hands frames to
//! the caller through a bounded channel: a full channel pauses upstream reads,
//! and a dropped receiver, the deadline, or cancellation drops the upstream
//! response, which aborts the request. Native frames relay byte for byte;
//! translated events become `OpenAI` chat completion chunks or Responses
//! events. What an
//! event means (terminator, content, usage, chunks, terminal error) is asked
//! of its [`Wire`], whose protocol module interprets it; the relay itself
//! reads no provider event.
//! Every event is parsed from a bounded copy for usage. The relay always ends
//! by sending one [`StreamEnd`] carrying the terminal outcome, usage, and,
//! only when response capture was selected, the bounded credential-scrubbed
//! relayed content.
//!
//! Success requires the upstream protocol's terminator. Truncation, transport
//! failure, an oversized or untranslatable event, the deadline, and
//! cancellation or drain end the stream with the ingress protocol's terminal
//! error when it can be appended at an event boundary, and otherwise leave it
//! unterminated so the caller aborts its transport. Either way usage stays unknown. A terminator may itself report
//! a failed answer, which leaves the stream terminated but failed.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::Utc;
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Map, Value, json};
use skald_providers::stream::SseDecoder;
use skald_providers::{MediaAnswer, ProviderByteStream};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use wyrd_spec::error::WyrdError;
use wyrd_spec::gateway::{GATEWAY_JSON_MAX_BYTES, GatewayCallOutcome};

use crate::credential::ProviderSecret;
use crate::engine::{
    AttemptUsage, EventStream, Frame, ProviderAttempt, ResponseCapture, StreamEnd,
};
use crate::protocols::openai::DONE_FRAME;
use crate::protocols::usage::accounted;
use crate::protocols::{Retained, Translated, Translation, Untranslated, Wire};
use wyrd_runtime::resources::{ByteCharge, Inherited};

/// Frames buffered between the upstream reader and the caller; once full,
/// upstream reads wait for the caller.
pub(crate) const FRAME_BUFFER: usize = 16;

/// Largest frame the relay retains; a longer upstream chunk is relayed as
/// several frames, so the frames a slow caller leaves queued hold at most
/// [`FRAME_BUFFER`] times this many bytes.
pub(crate) const FRAME_BYTES: usize = 64 * 1024;

/// Longest wait to hand a terminal error frame to a caller that is not
/// reading; past it the stream stays unterminated and the caller aborts.
const TERMINAL_GRACE: Duration = Duration::from_secs(5);

/// Conversion applied to upstream events.
pub(crate) enum Frames {
    /// Native passthrough: upstream bytes relay unchanged.
    Native,
    /// The caller's events translated from another protocol's.
    Translated(Translation),
}

/// Why a stream stopped before its protocol's success terminator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// Truncation, transport failure, or an oversized, undecodable, or
    /// untranslatable event.
    Upstream,
    /// The caller deadline passed.
    Timeout,
    /// The caller cancelled or the server is draining.
    Cancelled,
    /// Process memory could not hold the next frame.
    Memory,
}

impl From<Untranslated> for Stop {
    /// An event that cannot be translated is an upstream failure; one whose
    /// state memory cannot hold is a capacity failure.
    fn from(error: Untranslated) -> Self {
        match error {
            Untranslated::Event => Self::Upstream,
            Untranslated::Memory => Self::Memory,
        }
    }
}

impl Stop {
    /// Human-readable reason reported in the terminal frame.
    const fn message(self) -> &'static str {
        match self {
            Self::Upstream => "the provider stream ended before completing",
            Self::Timeout => "the gateway call exceeded its deadline",
            Self::Cancelled => "the gateway stream was cancelled",
            Self::Memory => "process memory cannot hold the gateway stream now",
        }
    }

    /// Terminal call outcome of this stop.
    const fn outcome(self) -> GatewayCallOutcome {
        match self {
            Self::Upstream | Self::Memory => GatewayCallOutcome::Failed,
            Self::Timeout => GatewayCallOutcome::TimedOut,
            Self::Cancelled => GatewayCallOutcome::Cancelled,
        }
    }

    /// Stable gateway error whose code and status the terminal frame carries.
    fn error(self) -> WyrdError {
        let message = self.message().to_owned();
        let details = json!({});
        match self {
            Self::Upstream => WyrdError::GatewayUpstreamUnavailable { message, details },
            Self::Timeout => WyrdError::GatewayDeadlineExceeded { message, details },
            Self::Cancelled | Self::Memory => WyrdError::ServiceUnavailable { message, details },
        }
    }
}

/// Relayed content of one stream whose response capture was selected, kept
/// within [`GATEWAY_JSON_MAX_BYTES`] and scrubbed of the attempt's credential
/// as each event is kept.
pub(crate) struct StreamCapture {
    /// Credential removed from every kept event, when the attempt had one;
    /// dropped with the relay.
    secret: Option<SecretString>,
    /// Kept events in delivery order; `None` once the relayed content exceeded
    /// the ceiling or an event had no JSON form, which drops capture.
    events: Option<Vec<Value>>,
    /// Relayed event bytes counted so far.
    bytes: usize,
    /// Process memory charged for the kept events, by their relayed size; a
    /// sibling of the call's charge, returned when the capture drops.
    charge: ByteCharge,
}

impl StreamCapture {
    /// Starts an empty capture scrubbing `credential`, charging what it
    /// keeps as a sibling of the call's `memory`.
    pub(crate) fn new(credential: Option<&ProviderSecret>, memory: &ByteCharge) -> Self {
        Self {
            secret: credential
                .map(ProviderSecret::expose)
                .filter(|secret| !secret.is_empty())
                .map(|secret| SecretString::from(secret.to_owned())),
            events: Some(Vec::new()),
            bytes: 0,
            charge: memory.sibling(),
        }
    }

    /// Keeps `event`, relayed as `bytes` bytes, without the credential,
    /// charging those bytes; an event with no JSON form, one past the
    /// ceiling, one holding the credential as base64, or one process memory
    /// cannot hold drops the capture and frees what was kept.
    fn push(&mut self, event: Option<Value>, bytes: usize) {
        self.bytes = self.bytes.saturating_add(bytes);
        let Some(events) = &mut self.events else {
            return;
        };
        let secret = self.secret.as_ref().map(ExposeSecret::expose_secret);
        if let Some(ResponseCapture::Json(event)) = event
            .filter(|_| self.bytes <= GATEWAY_JSON_MAX_BYTES)
            .filter(|_| {
                self.charge
                    .try_grow(u64::try_from(bytes).unwrap_or(u64::MAX))
                    .is_ok()
            })
            .and_then(|event| ResponseCapture::json(event, secret))
        {
            events.push(event);
        } else {
            self.events = None;
            self.charge.shrink(self.charge.bytes());
        }
    }

    /// Kept events as one JSON array with the charge that still holds them,
    /// or `None` when capture was dropped.
    fn finish(self) -> Option<(ResponseCapture, ByteCharge)> {
        let charge = self.charge;
        self.events
            .map(|events| (ResponseCapture::Json(Value::Array(events)), charge))
    }
}

/// Relayed bytes of one media stream, such as generated speech, whose response
/// capture was selected.
///
/// Bytes are kept as they are delivered, within the relay's own answer bound,
/// and become a capture only once the body ends cleanly without holding the
/// attempt's credential. Nothing is kept when capture is unselected, because
/// no `MediaCapture` exists then.
pub(crate) struct MediaCapture {
    /// Credential the kept bytes must not hold, when the attempt had one;
    /// dropped with the relay.
    secret: Option<SecretString>,
    /// Content type the upstream answer declared.
    content_type: String,
    /// Delivered bytes in order; `None` once process memory could not hold
    /// them, which drops capture.
    bytes: Option<Vec<u8>>,
    /// Process memory charged for `bytes`; a sibling of the call's charge,
    /// returned when the capture drops.
    charge: ByteCharge,
}

impl MediaCapture {
    /// Starts an empty capture of `content_type` bytes judged against
    /// `credential`, charging what it keeps as a sibling of the call's
    /// `memory`.
    pub(crate) fn new(
        credential: Option<&ProviderSecret>,
        content_type: &str,
        memory: &ByteCharge,
    ) -> Self {
        Self {
            secret: credential.map(|secret| SecretString::from(secret.expose().to_owned())),
            content_type: content_type.to_owned(),
            bytes: Some(Vec::new()),
            charge: memory.sibling(),
        }
    }

    /// Keeps delivered `bytes`, charging them; bytes process memory cannot
    /// hold drop the capture and free what was kept.
    fn keep(&mut self, bytes: &[u8]) {
        let Some(kept) = &mut self.bytes else {
            return;
        };
        if self
            .charge
            .try_grow(u64::try_from(bytes.len()).unwrap_or(u64::MAX))
            .is_ok()
        {
            kept.extend_from_slice(bytes);
        } else {
            self.bytes = None;
            self.charge.shrink(self.charge.bytes());
        }
    }

    /// The kept bytes as a media capture with the charge that still holds
    /// them, or `None` when they hold the credential or capture was dropped.
    fn finish(self) -> Option<(ResponseCapture, ByteCharge)> {
        let charge = self.charge;
        ResponseCapture::media(
            MediaAnswer {
                content_type: self.content_type,
                bytes: self.bytes?.into(),
            },
            self.secret.as_ref().map(ExposeSecret::expose_secret),
        )
        .map(|capture| (capture, charge))
    }
}

/// How a pumped stream ended.
enum Ended {
    /// The protocol terminator arrived: `Succeeded`, or `Failed` for a failed
    /// or incomplete Responses stream; carries the stream's usage.
    Terminated {
        /// Outcome the terminator selected.
        outcome: GatewayCallOutcome,
        /// Usage the stream's events carried.
        usage: AttemptUsage,
    },
    /// The stream stopped abnormally; `boundary` tells whether every relayed
    /// byte belongs to a complete event, so a terminal event may follow.
    Failed {
        /// Abnormal stop, which selects the terminal error or the abort.
        stop: Stop,
        /// Whether a terminal event can be appended.
        boundary: bool,
    },
    /// The caller dropped the stream; nobody is left to tell.
    Detached,
}

/// Relays a raw media answer, such as generated speech, chunk by chunk from a
/// spawned task.
///
/// Chunks pass unchanged through the bounded frame channel, so a slow caller
/// pauses upstream reads, and the task ends when the upstream body ends or
/// fails, once more than `limit` bytes arrived, at `deadline`, on `cancel`,
/// or when the caller drops the stream; dropping the upstream answer aborts
/// the request. Raw media has no in-band error, so only a body that ends
/// within `limit` marks the stream terminated; every other end leaves it
/// unterminated so the caller aborts its transport. Either way one
/// [`StreamEnd`] reports the outcome with empty usage; it carries `capture`'s
/// bytes only when capture was selected and the body ended cleanly.
pub(crate) fn relay_media(
    upstream: ProviderByteStream,
    limit: usize,
    deadline: Instant,
    cancel: CancellationToken,
    capture: Option<MediaCapture>,
    memory: ByteCharge,
) -> EventStream {
    let (sender, receiver) = mpsc::channel(FRAME_BUFFER);
    let (end_sender, end) = oneshot::channel();
    let terminated = Arc::new(AtomicBool::new(false));
    let relay = MediaRelay {
        limit,
        deadline,
        cancel,
        sender,
        memory,
        capture,
        last_byte: None,
        first_content: None,
    };
    spawn_inherited(relay.run(upstream, end_sender, Arc::clone(&terminated)));
    EventStream::new(receiver, terminated, end)
}

/// Spawns a relay so each of its polls, where it decodes, translates and
/// frames, runs on the spawning call's CPU lanes as that call's work; a poll
/// that waits on the upstream or the caller returns its lane. Spawned from no
/// laned work, the relay runs as is.
fn spawn_inherited(relay: impl Future<Output = ()> + Send + 'static) {
    match Inherited::current() {
        Some(call) => tokio::spawn(call.laned(relay)),
        None => tokio::spawn(relay),
    };
}

/// One raw media relay: the caller's chunk channel plus the total answer bound
/// and the stop signals every read and delivery honours.
struct MediaRelay {
    /// Largest total answer, in bytes.
    limit: usize,
    /// Instant after which the relay stops.
    deadline: Instant,
    /// Call cancellation, which stops the relay.
    cancel: CancellationToken,
    /// Bounded channel to the caller's stream.
    sender: mpsc::Sender<Frame>,
    /// The call's empty memory charge; each frame is charged as a sibling.
    memory: ByteCharge,
    /// Selected response bytes kept for capture; `None` keeps nothing.
    capture: Option<MediaCapture>,
    /// When the last upstream body chunk arrived.
    last_byte: Option<std::time::Instant>,
    /// When the first upstream chunk carrying answer content arrived.
    first_content: Option<std::time::Instant>,
}

impl MediaRelay {
    /// Relays `upstream`, stores `terminated` when the body ended cleanly, and
    /// then sends the [`StreamEnd`] on `end` while the chunk channel is still
    /// open.
    async fn run(
        mut self,
        upstream: ProviderByteStream,
        end: oneshot::Sender<StreamEnd>,
        terminated: Arc<AtomicBool>,
    ) {
        let outcome = self.pump(upstream).await;
        if outcome == GatewayCallOutcome::Succeeded {
            terminated.store(true, Ordering::Release);
        }
        let (capture, custody) = self
            .capture
            .take()
            .filter(|_| outcome == GatewayCallOutcome::Succeeded)
            .and_then(MediaCapture::finish)
            .unzip();
        // A caller that stopped accounting has nothing left to record.
        end.send(StreamEnd {
            outcome,
            terminal_at: Utc::now(),
            usage: AttemptUsage::default(),
            capture,
            custody,
            last_byte: self.last_byte,
            first_content: self.first_content,
            relay: Duration::ZERO,
        })
        .ok();
    }

    /// Moves `upstream` chunks to the caller until the body ends, keeping a
    /// copy of each delivered chunk when capture was selected.
    ///
    /// Returns `Succeeded` at a clean end within `limit`, `Failed` on an
    /// upstream error or an oversized answer, `TimedOut` at the deadline, and
    /// `Cancelled` on cancellation or when the caller dropped the stream.
    async fn pump(&mut self, mut upstream: ProviderByteStream) -> GatewayCallOutcome {
        let mut relayed = 0_usize;
        loop {
            let chunk = tokio::select! {
                biased;
                () = self.sender.closed() => return GatewayCallOutcome::Cancelled,
                () = self.cancel.cancelled() => return GatewayCallOutcome::Cancelled,
                () = tokio::time::sleep_until(self.deadline) => return GatewayCallOutcome::TimedOut,
                chunk = upstream.chunk() => chunk,
            };
            let bytes = match chunk {
                Ok(Some(bytes)) => bytes,
                Ok(None) => return GatewayCallOutcome::Succeeded,
                Err(_) => return GatewayCallOutcome::Failed,
            };
            let now = std::time::Instant::now();
            self.last_byte = Some(now);
            self.first_content.get_or_insert(now);
            relayed = relayed.saturating_add(bytes.len());
            if relayed > self.limit {
                return GatewayCallOutcome::Failed;
            }
            if let Some(capture) = &mut self.capture {
                capture.keep(&bytes);
            }
            // Raw media has no in-band error: a refused chunk fails the
            // stream, which the caller aborts.
            let Ok(frames) = Frame::split(bytes, FRAME_BYTES, &self.memory) else {
                return GatewayCallOutcome::Failed;
            };
            for frame in frames {
                let sent = tokio::select! {
                    biased;
                    () = self.cancel.cancelled() => return GatewayCallOutcome::Cancelled,
                    () = tokio::time::sleep_until(self.deadline) => return GatewayCallOutcome::TimedOut,
                    sent = self.sender.send(frame) => sent,
                };
                if sent.is_err() {
                    return GatewayCallOutcome::Cancelled;
                }
            }
        }
    }
}

/// Relays `upstream` to a bounded frame channel from a spawned task.
///
/// `limit` bounds each buffered event. The task ends when the upstream
/// terminates or fails, at `deadline`, on `cancel`, or when the caller drops
/// the stream; dropping the upstream answer aborts the request. A stream whose
/// terminator arrived marks itself terminated and reports usage. An abnormal
/// stop at an event boundary appends the ingress protocol's terminal error,
/// waiting at most [`TERMINAL_GRACE`] for the caller to accept it, and marks
/// the stream terminated once delivered; otherwise the stream stays
/// unterminated so the caller aborts. Every end sends one [`StreamEnd`],
/// carrying the relayed content when `attempt` selected response capture.
/// Deadline, cancellation, credential, and the memory charged for retained
/// frames and capture all come from `attempt`.
///
/// # Panics
///
/// Panics when called outside a Tokio runtime. The spawned relay itself
/// panics on a runtime without time enabled.
pub(crate) fn relay(
    upstream: ProviderByteStream,
    wire: Wire,
    frames: Frames,
    limit: usize,
    attempt: &ProviderAttempt<'_>,
) -> EventStream {
    let deadline = attempt.deadline;
    let cancel = attempt.cancel.clone();
    let capture = attempt
        .capture
        .then(|| StreamCapture::new(attempt.credential, attempt.memory));
    let memory = attempt.memory.sibling();
    let (sender, receiver) = mpsc::channel(FRAME_BUFFER);
    let (end_sender, end) = oneshot::channel();
    let terminated = Arc::new(AtomicBool::new(false));
    let relay = Relay {
        wire,
        frames,
        limit,
        deadline,
        cancel,
        sender,
        kept: Retained::new(memory.sibling(), limit),
        memory,
        capture,
        answer_failed: false,
        last_byte: None,
        first_content: None,
        busy: Duration::ZERO,
    };
    spawn_inherited(relay.run(upstream, end_sender, Arc::clone(&terminated)));
    EventStream::new(receiver, terminated, end)
}

/// One stream relay: the caller's frame channel plus the bounds and stop
/// signals every delivery honours.
///
/// It owns the invariants shared by every step of a relay: each buffered event,
/// and separately everything a translation keeps between events, stays within
/// `limit`; a translated chunk is delivered before the next event is read, and
/// a closing one before the next is built; and every wait ends at `deadline`,
/// on `cancel`, or when the caller drops `sender`.
struct Relay {
    /// Upstream wire protocol, which selects usage parsing and terminators.
    wire: Wire,
    /// Native passthrough or translation state.
    frames: Frames,
    /// Largest buffered upstream event, in bytes.
    limit: usize,
    /// Instant after which the relay stops with a timeout.
    deadline: Instant,
    /// Call cancellation, which stops the relay.
    cancel: CancellationToken,
    /// Bounded channel to the caller's stream.
    sender: mpsc::Sender<Frame>,
    /// The call's empty memory charge; each frame is charged as a sibling.
    memory: ByteCharge,
    /// Bound and process memory charge of what `frames` keeps until the stream
    /// ends.
    kept: Retained,
    /// Selected response content kept for capture; `None` keeps nothing.
    capture: Option<StreamCapture>,
    /// Whether an event told that the answer [failed](Wire::failed); the stream
    /// then ends failed whatever its terminator says, keeping its usage.
    answer_failed: bool,
    /// When the last upstream body chunk arrived.
    last_byte: Option<std::time::Instant>,
    /// When the first upstream chunk carrying answer content arrived.
    first_content: Option<std::time::Instant>,
    /// Time spent decoding, translating, and framing chunks, excluding waits
    /// on the provider and on the caller.
    busy: Duration,
}

impl Relay {
    /// Pumps `upstream` to the caller, then settles the stream.
    ///
    /// A terminator stores `terminated`. An abnormal stop at an event boundary
    /// sends the ingress terminal error within [`TERMINAL_GRACE`] and stores
    /// `terminated` once it is accepted; every other end leaves the stream
    /// unterminated so the caller aborts. Every end then sends the
    /// [`StreamEnd`] on `end` while the frame channel is still open: the
    /// terminator's outcome and usage, the stop's outcome with unknown usage,
    /// or `Cancelled` when the caller detached.
    ///
    /// # Panics
    ///
    /// Panics when polled outside a Tokio runtime with time enabled.
    async fn run(
        mut self,
        upstream: ProviderByteStream,
        end: oneshot::Sender<StreamEnd>,
        terminated: Arc<AtomicBool>,
    ) {
        let (outcome, usage) = match self.pump(upstream).await {
            Ended::Terminated { outcome, usage } => {
                terminated.store(true, Ordering::Release);
                (outcome, usage)
            }
            Ended::Failed { stop, boundary } => {
                if let Some(frame) = boundary.then(|| self.error_frame(stop)).flatten()
                    && let Ok(Ok(())) = tokio::time::timeout(
                        TERMINAL_GRACE,
                        self.sender.send(Frame::mandatory(frame, &self.memory)),
                    )
                    .await
                {
                    terminated.store(true, Ordering::Release);
                }
                (stop.outcome(), AttemptUsage::default())
            }
            Ended::Detached => (GatewayCallOutcome::Cancelled, AttemptUsage::default()),
        };
        let (capture, custody) = self.capture.take().and_then(StreamCapture::finish).unzip();
        // A caller that stopped accounting has nothing left to record.
        end.send(StreamEnd {
            outcome,
            terminal_at: Utc::now(),
            usage,
            capture,
            custody,
            last_byte: self.last_byte,
            first_content: self.first_content,
            relay: self.busy,
        })
        .ok();
    }

    /// Terminal frame telling the caller why the stream stopped, in the
    /// protocol the caller reads: its own for a translated stream, the
    /// upstream's otherwise. `None` when it has no in-band error.
    fn error_frame(&self, stop: Stop) -> Option<Vec<u8>> {
        let caller = match &self.frames {
            Frames::Translated(translation) => translation.caller(),
            Frames::Native => self.wire,
        };
        caller.error_frame(&stop.error(), stop.message())
    }

    /// Charges `frame` and sends it as pieces of at most [`FRAME_BYTES`]
    /// unless process memory cannot hold it, which discards it, the caller
    /// is gone, the deadline passes, or cancellation fires.
    ///
    /// # Errors
    ///
    /// Returns the [`Ended`] state the interruption implies. It is at an
    /// event boundary only when no piece of `frame` was sent yet.
    async fn deliver(&self, frame: Vec<u8>) -> Result<(), Ended> {
        let Ok(pieces) = Frame::split(frame, FRAME_BYTES, &self.memory) else {
            return Err(Ended::Failed {
                stop: Stop::Memory,
                boundary: true,
            });
        };
        for (sent, piece) in pieces.enumerate() {
            let boundary = sent == 0;
            let stop = |stop| Ended::Failed { stop, boundary };
            tokio::select! {
                biased;
                () = self.cancel.cancelled() => return Err(stop(Stop::Cancelled)),
                () = tokio::time::sleep_until(self.deadline) => return Err(stop(Stop::Timeout)),
                sent = self.sender.send(piece) => sent.map_err(|_| Ended::Detached)?,
            }
        }
        Ok(())
    }

    /// Moves upstream events to the caller until the upstream ends.
    ///
    /// Each chunk is decoded one line at a time, so the relay knows exactly
    /// which byte completes the terminator. Native chunks forward unchanged
    /// through that byte after their events are read for usage and the
    /// terminator; each translated event's own events are sent as frames
    /// before the next event is read, followed at the end by what
    /// [`Self::settle`] sends. Once the terminator
    /// is delivered the stream settles immediately: the unread upstream body,
    /// including any later bytes, is dropped rather than awaited. When capture
    /// is selected, each native JSON or translated event is kept as it
    /// is relayed; a native non-JSON event other than a terminator drops the
    /// capture. Slices stay in bounds because each line ends at a newline found
    /// inside the chunk, or at the chunk's end.
    ///
    /// Returns [`Ended::Terminated`] with the stream's usage once the
    /// terminator is delivered, [`Ended::Detached`] when the caller left, and
    /// otherwise [`Ended::Failed`], whose boundary is the decoder's idle state
    /// for native streams and always true for translated ones.
    ///
    /// # Panics
    ///
    /// Panics when polled outside a Tokio runtime with time enabled.
    async fn pump(&mut self, mut upstream: ProviderByteStream) -> Ended {
        let mut decoder = SseDecoder::default();
        let mut merged = Map::new();
        let mut finished = None;
        let wire = self.wire;
        loop {
            let failed = |stop, decoder: &SseDecoder, frames: &Frames| Ended::Failed {
                stop,
                boundary: matches!(frames, Frames::Translated(_)) || decoder.is_idle(),
            };
            let chunk = tokio::select! {
                biased;
                () = self.sender.closed() => return Ended::Detached,
                () = self.cancel.cancelled() => return failed(Stop::Cancelled, &decoder, &self.frames),
                () = tokio::time::sleep_until(self.deadline) => return failed(Stop::Timeout, &decoder, &self.frames),
                chunk = upstream.chunk() => chunk,
            };
            let mut bytes = match chunk {
                Ok(Some(bytes)) => bytes,
                Ok(None) => break,
                Err(_) => return failed(Stop::Upstream, &decoder, &self.frames),
            };
            let received = std::time::Instant::now();
            let mut working = received;
            self.last_byte = Some(received);
            let mut read = 0;
            while read < bytes.len() && finished.is_none() {
                let line = bytes[read..]
                    .iter()
                    .position(|byte| *byte == b'\n')
                    .map_or(bytes.len(), |end| read + end + 1);
                let Ok(events) = decoder.push("gateway", &bytes[read..line], self.limit) else {
                    return failed(Stop::Upstream, &decoder, &self.frames);
                };
                read = line;
                for data in events {
                    let event = serde_json::from_str::<Value>(&data).ok();
                    if self.first_content.is_none()
                        && event.as_ref().is_some_and(|event| wire.has_content(event))
                    {
                        self.first_content = Some(received);
                    }
                    if finished.is_none() {
                        finished = wire.terminal(&data, event.as_ref());
                    }
                    let frames = match self.relay_event(&data, event, &mut merged) {
                        Ok(frames) => frames,
                        Err(stop) => return failed(stop, &decoder, &self.frames),
                    };
                    for frame in frames {
                        self.busy += working.elapsed();
                        if let Err(ended) = self.deliver(frame).await {
                            return ended;
                        }
                        working = std::time::Instant::now();
                    }
                }
            }
            self.busy += working.elapsed();
            if matches!(self.frames, Frames::Native) {
                bytes.truncate(read);
                if let Err(ended) = self.deliver(bytes).await {
                    return match ended {
                        Ended::Failed {
                            stop,
                            boundary: true,
                        } => failed(stop, &decoder, &self.frames),
                        other => other,
                    };
                }
            }
            if finished.is_some() {
                break;
            }
        }
        drop(upstream);
        let Some(outcome) = finished else {
            return Ended::Failed {
                stop: Stop::Upstream,
                boundary: matches!(self.frames, Frames::Translated(_)) || decoder.is_idle(),
            };
        };
        self.settle(merged, outcome).await
    }

    /// Reads one decoded event `data`, with its JSON `event` when it parsed,
    /// and returns the frames to deliver for it.
    ///
    /// An event that tells failure is remembered in `answer_failed`. Native
    /// events add their usage to `merged`, are kept for a selected
    /// capture (a native non-JSON event other than a terminator drops it), and
    /// return no frame: the caller forwards their bytes. Translated events add
    /// their usage and return one frame per event of the caller's. What their translation
    /// keeps is charged to `kept` before it is allocated.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Upstream`] when an event is [`Wire::malformed`], whatever
    /// would follow it, and when a translated event is not JSON, does not
    /// translate, yields an event that cannot be framed, or would make the
    /// translation keep more than its bound, and [`Stop::Memory`] when process
    /// memory cannot hold what it keeps.
    fn relay_event(
        &mut self,
        data: &str,
        event: Option<Value>,
        merged: &mut Map<String, Value>,
    ) -> Result<Vec<Vec<u8>>, Stop> {
        let wire = self.wire;
        if event.as_ref().is_some_and(|event| wire.malformed(event)) {
            return Err(Stop::Upstream);
        }
        self.answer_failed |= event.as_ref().is_some_and(|event| wire.failed(event));
        let events = match (&mut self.frames, event) {
            (Frames::Native, event) => {
                if let Some(event) = &event {
                    merge_usage(wire, event, merged);
                }
                if let Some(capture) = &mut self.capture
                    && (event.is_some() || wire.terminal(data, None).is_none())
                {
                    capture.push(event, data.len());
                }
                return Ok(Vec::new());
            }
            (Frames::Translated(translation), Some(event)) => {
                merge_usage(wire, &event, merged);
                translation.event(event, &mut self.kept)?
            }
            (Frames::Translated(_), None) => return Err(Stop::Upstream),
        };
        events.iter().map(|event| self.event_frame(event)).collect()
    }

    /// Frames one translated `event`, keeping it for a selected capture.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Upstream`] when the event cannot be encoded.
    fn event_frame(&mut self, event: &Translated) -> Result<Vec<u8>, Stop> {
        let frame = frame(event).ok_or(Stop::Upstream)?;
        if let Some(capture) = &mut self.capture {
            capture.push(serde_json::to_value(event).ok(), frame.len());
        }
        Ok(frame)
    }

    /// Frames and delivers one closing `event` of a translated stream.
    ///
    /// # Errors
    ///
    /// Returns the [`Ended`] state of an event that could not be encoded or
    /// delivered.
    ///
    /// # Panics
    ///
    /// Panics when polled outside a Tokio runtime with time enabled.
    async fn deliver_event(&mut self, event: &Translated) -> Result<(), Ended> {
        let frame = self.event_frame(event).map_err(|stop| Ended::Failed {
            stop,
            boundary: true,
        })?;
        self.deliver(frame).await
    }

    /// Ends a stream whose terminator arrived.
    ///
    /// A translated stream first delivers the events its translation still
    /// owes, each batch built only once the one before it was accepted. Chat
    /// Completions then adds its optional usage chunk and `[DONE]`; the last
    /// Responses event carries both the usage and the end. The stream's usage is
    /// judged once, from `merged`, the counts its events carried: the caller is
    /// told usage only when accounting has it too.
    ///
    /// Returns [`Ended::Terminated`] with that usage and failure when an event
    /// told one, else the outcome the last delivered event tells, else the
    /// terminator's `outcome`; or the [`Ended`] state of a tail frame that could not be encoded or delivered.
    ///
    /// # Panics
    ///
    /// Panics when polled outside a Tokio runtime with time enabled.
    async fn settle(
        &mut self,
        merged: Map<String, Value>,
        mut outcome: GatewayCallOutcome,
    ) -> Ended {
        let counts = self.wire.counts(&Value::Object(merged));
        while let Frames::Translated(translation) = &mut self.frames {
            let events = translation.tail(counts.as_ref());
            if events.is_empty() {
                break;
            }
            for event in events {
                if let Err(ended) = self.deliver_event(&event).await {
                    return ended;
                }
                outcome = event.outcome().unwrap_or(outcome);
            }
        }
        if let Frames::Translated(translation) = &self.frames
            && translation.caller() == Wire::OpenAi
        {
            if let Some(chunk) = counts.as_ref().and_then(|counts| translation.usage(counts))
                && let Err(ended) = self.deliver_event(&chunk).await
            {
                return ended;
            }
            if let Err(ended) = self.deliver(DONE_FRAME.to_vec()).await {
                return ended;
            }
        }
        if self.answer_failed {
            outcome = GatewayCallOutcome::Failed;
        }
        Ended::Terminated {
            outcome,
            usage: accounted(counts),
        }
    }
}

/// Takes the counts of the usage a `wire` `event` reports, if any, into
/// `merged`, leaving out counts the protocol calls provisional.
///
/// A report replaces everything before it, so neither a malformed count nor
/// another spelling of one outlives the event it came in. Only a protocol that
/// [splits its usage](Wire::splits_usage) overlays reports, and even then one
/// with no count at all discards the earlier ones: usage is unknown unless a
/// later event reports it again.
///
/// Only [`Wire::usage_members`] are kept, so a provider's other members neither
/// grow `merged` nor displace a count. A malformed count is kept as sent and
/// fails the final judgment.
fn merge_usage(wire: Wire, event: &Value, merged: &mut Map<String, Value>) {
    let Some(usage) = wire.event_usage(event) else {
        return;
    };
    let counts = || {
        usage
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(member, _)| wire.usage_members().contains(&member.as_str()))
    };
    if !wire.splits_usage() || counts().next().is_none() {
        merged.clear();
    }
    for (member, value) in counts() {
        if !wire.provisional_usage(event, member) {
            merged.insert(member.clone(), value.clone());
        }
    }
}

/// One server-sent event frame carrying `event`, under its name if it has one.
fn frame(event: &Translated) -> Option<Vec<u8>> {
    let mut bytes = event
        .name()
        .map(|name| format!("event: {name}\n").into_bytes())
        .unwrap_or_default();
    bytes.extend_from_slice(b"data: ");
    serde_json::to_writer(&mut bytes, event).ok()?;
    bytes.extend_from_slice(b"\n\n");
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, Value, json};

    use wyrd_runtime::resources::ByteLedger;

    use super::{MediaCapture, StreamCapture, Wire, merge_usage};

    /// A provider's other usage members are never kept, so however many it
    /// sends, they cannot displace a count, in one report or over several.
    #[test]
    fn merged_usage_keeps_only_counts() {
        let crowded = |counts: Value| {
            let mut usage = Map::new();
            for member in 0..1_000 {
                usage.insert(format!("a_member_{member}"), json!(member));
            }
            usage.extend(counts.as_object().expect("object").clone());
            usage
        };
        let counts = json!({"prompt_tokens": 9, "completion_tokens": 1, "total_tokens": 10});
        let mut merged = Map::new();
        let event = json!({"usage": crowded(counts.clone())});
        merge_usage(Wire::OpenAi, &event, &mut merged);
        assert_eq!(Value::Object(merged), counts);

        let mut merged = Map::new();
        let start = crowded(json!({"input_tokens": 9, "output_tokens": 4}));
        let end = crowded(json!({"output_tokens": 1}));
        for event in [
            json!({"type": "message_start", "message": {"usage": start}}),
            json!({"type": "message_delta", "usage": end}),
        ] {
            merge_usage(Wire::Anthropic, &event, &mut merged);
        }
        assert_eq!(
            Value::Object(merged),
            json!({"input_tokens": 9, "output_tokens": 1})
        );
    }

    /// Whether the usage of a `wire` stream of `events` is known at its end.
    fn known(wire: Wire, events: &[Value]) -> bool {
        let mut merged = Map::new();
        for event in events {
            merge_usage(wire, event, &mut merged);
        }
        wire.counts(&Value::Object(merged)).is_some()
    }

    /// The last usage a stream reports decides, whatever came before it and
    /// however that spelled its counts: a valid one is read on its own, and one
    /// that is malformed or counts nothing leaves no earlier count behind.
    #[test]
    fn a_later_usage_report_replaces_earlier_ones() {
        let counted = json!({"promptTokenCount": 3, "candidatesTokenCount": 1});
        let camel = json!({"promptTokenCount": 3, "candidatesTokenCount": 1, "totalTokenCount": 4});
        let snake =
            json!({"prompt_token_count": 3, "candidates_token_count": 1, "total_token_count": 4});
        let reports = |earlier: &Value, last: &Value| {
            [
                json!({"usageMetadata": earlier}),
                json!({"usageMetadata": last}),
            ]
        };
        for (earlier, last) in [
            (json!({"totalTokenCount": null}), &counted),
            (json!({"total_token_count": null}), &counted),
            (json!({"total_token_count": null}), &camel),
            (json!({"totalTokenCount": null}), &snake),
            (json!({"totalTokenCount": 2}), &counted),
            (json!({"trafficType": "ON_DEMAND"}), &counted),
            (camel.clone(), &snake),
        ] {
            let sent = reports(&earlier, last);
            assert!(known(Wire::Google, &sent), "{sent:?}");
        }
        for last in [
            json!({"totalTokenCount": null}),
            json!({"trafficType": "ON_DEMAND"}),
            json!({}),
            json!([3, 1]),
            json!("4"),
            Value::Null,
        ] {
            let sent = reports(&camel, &last);
            assert!(!known(Wire::Google, &sent), "{sent:?}");
        }
    }

    /// `OpenAI` usage is whole in each report, and the `null` it sends before it
    /// has any reports nothing. Anthropic's start and end counts are one report,
    /// lost when a later event garbles it.
    #[test]
    fn each_protocol_reports_usage_its_own_way() {
        let chat = |usage: &Value| json!({"usage": usage});
        let completed = json!({"prompt_tokens": 3, "completion_tokens": 1, "total_tokens": 4});
        let garbled = json!({"prompt_tokens": 3, "completion_tokens_details": [1]});
        let start = json!({"type": "message_start", "message": {"usage": {"input_tokens": 3}}});
        let end = |usage: Value| json!({"type": "message_delta", "usage": usage});
        let answered = end(json!({"output_tokens": 1}));
        for (wire, sent, expected) in [
            (Wire::OpenAi, vec![chat(&garbled), chat(&completed)], true),
            (
                Wire::OpenAi,
                vec![chat(&completed), chat(&Value::Null)],
                true,
            ),
            (Wire::OpenAi, vec![chat(&completed), chat(&garbled)], false),
            (
                Wire::OpenAi,
                vec![chat(&completed), chat(&json!([3, 1, 4]))],
                false,
            ),
            (Wire::Anthropic, vec![start.clone(), answered.clone()], true),
            (
                Wire::Anthropic,
                vec![start, answered, end(json!([1]))],
                false,
            ),
        ] {
            assert_eq!(known(wire, &sent), expected, "{sent:?}");
        }
    }

    /// A stream capture is charged for what it keeps; an event process
    /// memory cannot also hold drops the capture and returns its charge.
    #[test]
    fn a_stream_capture_is_charged_until_memory_refuses_it() {
        let ledger = ByteLedger::new(100);
        let mut capture = StreamCapture::new(None, &ledger.empty_charge());
        capture.push(Some(json!({"n": 1})), 40);
        capture.push(Some(json!({"n": 2})), 40);
        assert_eq!(ledger.used(), 80, "kept events are charged");
        capture.push(Some(json!({"n": 3})), 40);
        assert_eq!(ledger.used(), 0, "a refused event drops the capture");
        assert!(capture.finish().is_none(), "nothing is captured");
    }

    /// A media capture is charged for the bytes it keeps; bytes process
    /// memory cannot also hold drop the capture and return its charge.
    #[test]
    fn a_media_capture_is_charged_until_memory_refuses_it() {
        let ledger = ByteLedger::new(10);
        let mut capture = MediaCapture::new(None, "audio/mpeg", &ledger.empty_charge());
        capture.keep(&[0; 6]);
        assert_eq!(ledger.used(), 6, "kept bytes are charged");
        capture.keep(&[0; 6]);
        assert_eq!(ledger.used(), 0, "refused bytes drop the capture");
        assert!(capture.finish().is_none(), "nothing is captured");
    }

    /// A stream capture that finishes keeps its charge with the finished
    /// content, returning it only once that content drops.
    #[test]
    fn a_finished_stream_capture_stays_charged_while_its_content_lives() {
        let ledger = ByteLedger::new(100);
        let mut capture = StreamCapture::new(None, &ledger.empty_charge());
        capture.push(Some(json!({"n": 1})), 40);
        let finished = capture.finish();
        assert!(finished.is_some(), "the events are captured");
        assert_eq!(ledger.used(), 40, "finished content stays charged");
        drop(finished);
        assert_eq!(ledger.used(), 0, "dropping the content returns its charge");
    }

    /// A media capture that finishes keeps its charge with the finished
    /// bytes, returning it only once they drop.
    #[test]
    fn a_finished_media_capture_stays_charged_while_its_bytes_live() {
        let ledger = ByteLedger::new(10);
        let mut capture = MediaCapture::new(None, "audio/mpeg", &ledger.empty_charge());
        capture.keep(&[0; 6]);
        let finished = capture.finish();
        assert!(finished.is_some(), "the bytes are captured");
        assert_eq!(ledger.used(), 6, "finished bytes stay charged");
        drop(finished);
        assert_eq!(ledger.used(), 0, "dropping the bytes returns their charge");
    }
}
