//! Bounded attempt execution over an admitted call plan.
//!
//! [`GatewayEngine::execute`] walks candidates in plan order, moving a
//! candidate whose deployment is cooling down on this replica behind the
//! healthy ones without ever skipping it. Every attempt
//! resolves its credential first and drops the plaintext when the attempt
//! ends. The caller deadline and
//! cancellation bound the whole call, including credential work.
//!
//! Retry and fallback rules:
//!
//! - a failure before dispatch (credential or connection) moves on and counts
//!   toward the deployment's breaker;
//! - an upstream failure after dispatch moves on only for idempotent
//!   operations, and counts toward the deployment's breaker;
//! - a completed attempt resets the deployment's breaker;
//! - a rejection of the request or a failure after visible output ends the
//!   call without another attempt.

use std::fmt::{self, Debug, Formatter};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use chrono::{DateTime, Utc};
use serde_json::Value;
use serde_json::value::RawValue;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;
use wyrd_runtime::resources::{ByteCharge, LedgerRefusal};
use wyrd_spec::DataTenantId;
use wyrd_spec::error::WyrdError;
use wyrd_spec::gateway::{
    GatewayCallId, GatewayCallOutcome, GatewayOperation, GatewayUsageAmount, ModelRef,
    ProviderDeployment,
};
use wyrd_spec::ids::{ModelId, ProviderDeploymentName};

use skald_providers::MediaAnswer;
use skald_providers::exchange::{self, Exchange, Waits};

use crate::adapter::HttpProviderDispatch;
use crate::credential::{CredentialError, CredentialResolver, ProviderSecret};
use crate::health::DeploymentHealth;
use crate::protocols::IngressDialect;
use crate::protocols::openai::batch::BatchAction;
use crate::protocols::openai::media::MediaRequest;
use crate::request::RequestJson;
use crate::routing::{CallPlan, PlannedCandidate};
#[cfg(any(test, feature = "test-support"))]
use crate::scripted::Scripted;
use crate::snapshot::{GatewayTenantSnapshot, PreparedDeployment};

/// One upstream attempt handed to [`HttpProviderDispatch::dispatch`].
#[derive(Debug)]
pub struct ProviderAttempt<'a> {
    /// Logical call.
    pub call_id: GatewayCallId,
    /// One-based attempt ordinal within the call.
    pub ordinal: NonZeroU32,
    /// Requested operation.
    pub operation: GatewayOperation,
    /// Dialect of `body`.
    pub ingress: IngressDialect,
    /// Deployment to call.
    pub deployment: &'a PreparedDeployment,
    /// Model identifier forwarded to the deployment unchanged.
    pub model: &'a ModelId,
    /// Resolved credential, when the deployment authenticates.
    pub credential: Option<&'a ProviderSecret>,
    /// Operation request body.
    pub body: &'a RequestJson,
    /// Route and uploaded files of an Images or Audio call.
    pub media: Option<&'a MediaRequest>,
    /// Lifecycle action of a Batches call.
    pub batch: Option<&'a BatchAction>,
    /// Whether the caller asked for an incremental server-sent event answer.
    pub stream: bool,
    /// Whether the admitted capture policy selects response content, so the
    /// adapter builds a credential-scrubbed capture projection of the answer.
    pub capture: bool,
    /// Absolute caller deadline.
    pub deadline: Instant,
    /// Caller cancellation or server drain; a relayed stream observes it
    /// after the answer reaches the caller.
    pub cancel: &'a CancellationToken,
    /// An empty process memory charge attributed to the call's operation;
    /// a relayed stream charges each frame it retains as a sibling of it.
    pub memory: &'a ByteCharge,
}

/// One complete JSON value, held as its exact text without surrounding
/// whitespace.
///
/// It is either a [`RawValue`] or answer text the adapter validated in the
/// same pass that read its usage, so every holder carries checked JSON and
/// relays its text unchanged. It keeps the reader's allocation, spare
/// capacity included, rather than shrinking the answer into a copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonAnswer {
    /// The JSON text.
    text: String,
    /// Whether the text is a translated response the provider cut short.
    incomplete: bool,
}

impl JsonAnswer {
    /// Takes answer `text` that a full JSON decode of the adapter accepted,
    /// trimming the surrounding whitespace a [`RawValue`] would not keep.
    pub(crate) fn validated(text: String) -> Self {
        let value = text.trim_matches([' ', '\t', '\n', '\r']);
        let text = if value.len() == text.len() {
            text
        } else {
            value.into()
        };
        Self {
            text,
            incomplete: false,
        }
    }

    /// Marks this translated response as cut short by the provider, at its
    /// output limit or by a refusal. The caller receives it and its usage bills,
    /// yet the attempt and the call are recorded as failed, as the same answer
    /// streamed is. A native answer's own status is not read, so it is never
    /// marked.
    pub(crate) fn cut_short(self) -> Self {
        Self {
            incomplete: true,
            ..self
        }
    }

    /// The JSON text.
    #[must_use]
    pub fn get(&self) -> &str {
        &self.text
    }

    /// The bytes the text's allocation holds, spare capacity included: what
    /// retaining the answer actually costs.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.text.capacity()
    }

    /// Moves the JSON text out.
    #[must_use]
    pub fn into_string(self) -> String {
        self.text
    }
}

impl From<Box<RawValue>> for JsonAnswer {
    /// Takes `raw` unchanged, without copying its text, as a complete answer.
    ///
    /// Raw JSON does not tell whether the provider cut the answer short, and it
    /// is not read to find out. Only the adapter that translated an answer
    /// knows, and it then calls [`JsonAnswer::cut_short`].
    fn from(raw: Box<RawValue>) -> Self {
        Self {
            text: Box::<str>::from(raw).into_string(),
            incomplete: false,
        }
    }
}

/// Successful answer of an attempt, carried to the caller without
/// reserialization.
#[derive(Debug)]
pub enum ResponseBody {
    /// Complete JSON answer: the provider's bytes for native passthrough, or
    /// the single serialization of a translated body.
    Json(JsonAnswer),
    /// Server-sent event frames relayed as they arrive.
    Events(EventStream),
    /// Non-JSON media answer, such as a text transcript, bounded by the
    /// transport's answer limit and returned to the caller unchanged. When
    /// response capture is selected, a separate credential-free
    /// [`ResponseCapture::Media`] copy may be retained as a governed payload
    /// object; this body itself is never retained.
    Media(MediaAnswer),
    /// Media answer relayed chunk by chunk as it arrives, such as generated
    /// speech; it ends unterminated, so the caller aborts, when the answer
    /// exceeds the transport's answer limit or the relay stops early.
    MediaStream {
        /// The provider's `content-type`.
        content_type: String,
        /// Answer bytes in delivery order.
        events: EventStream,
    },
}

impl ResponseBody {
    /// Whether the answer is still being relayed, so its terminal result is
    /// known only once its [`StreamEnd`] arrives.
    #[must_use]
    pub const fn is_stream(&self) -> bool {
        matches!(self, Self::Events(_) | Self::MediaStream { .. })
    }

    /// How the attempt this answers is recorded, as its outcome and failure
    /// class: failed when the answer was [cut short](JsonAnswer::cut_short), and
    /// otherwise successful, provisionally for a stream.
    pub(crate) const fn recorded(&self) -> (GatewayCallOutcome, Option<FailureClass>) {
        if let Self::Json(JsonAnswer {
            incomplete: true, ..
        }) = self
        {
            (GatewayCallOutcome::Failed, Some(FailureClass::AfterOutput))
        } else {
            (GatewayCallOutcome::Succeeded, None)
        }
    }
}

/// One relayed stream frame: a slice of a charged allocation.
///
/// The allocation's process memory charge lives with the allocation, so it
/// returns only when the last frame sliced from it drops, wherever its
/// consumer moves it: a queued frame, one the response body is writing, and
/// one the caller still holds all count.
#[derive(Debug)]
pub struct Frame(Bytes);

/// An allocation together with the charge of its capacity, the owner behind
/// every [`Frame`] sliced from it.
struct Charged {
    /// The allocation's bytes.
    bytes: Vec<u8>,
    /// The charge of `bytes`' capacity, a sibling of the call's.
    _charge: ByteCharge,
}

impl AsRef<[u8]> for Charged {
    /// The allocation's bytes.
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Frame {
    /// Charges `bytes`' allocation once as a sibling of the call's `memory`
    /// and yields it as frames of at most `piece` bytes, sharing the
    /// allocation without copying; empty `bytes` yields nothing.
    ///
    /// # Errors
    /// Returns [`LedgerRefusal`] when process memory cannot hold the
    /// allocation; the caller discards it before any frame exists.
    pub(crate) fn split(
        bytes: Vec<u8>,
        piece: usize,
        memory: &ByteCharge,
    ) -> Result<impl Iterator<Item = Self>, LedgerRefusal> {
        let mut charge = memory.sibling();
        charge.try_grow(u64::try_from(bytes.capacity()).unwrap_or(u64::MAX))?;
        let shared = Bytes::from_owner(Charged {
            bytes,
            _charge: charge,
        });
        let len = shared.len();
        Ok((0..len)
            .step_by(piece.max(1))
            .map(move |start| Self(shared.slice(start..len.min(start + piece.max(1))))))
    }

    /// Charges a small terminal frame the stream must still deliver, even
    /// past the limit.
    pub(crate) fn mandatory(bytes: Vec<u8>, memory: &ByteCharge) -> Self {
        let mut charge = memory.sibling();
        charge.grow_infallible(u64::try_from(bytes.capacity()).unwrap_or(u64::MAX));
        Self(Bytes::from_owner(Charged {
            bytes,
            _charge: charge,
        }))
    }
}

impl std::ops::Deref for Frame {
    type Target = [u8];

    /// The frame's bytes.
    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl From<Frame> for Bytes {
    /// The frame's bytes, still holding its allocation's charge.
    fn from(frame: Frame) -> Self {
        frame.0
    }
}

/// Incremental answer relayed from one upstream stream.
///
/// The frame channel is bounded, so a slow caller stops upstream reads, and
/// dropping the stream aborts the upstream request. [`Self::recv`] never lets
/// an incomplete stream look complete: the relay marks the stream terminated
/// only after the protocol's success terminator or a delivered terminal error
/// frame, and a stream that closes otherwise ends in [`StreamAborted`].
#[derive(Debug)]
pub struct EventStream {
    /// Server-sent event bytes in delivery order; closes when the relay ends.
    pub(crate) frames: mpsc::Receiver<Frame>,
    /// Set by the relay, before it closes `frames`, once the stream ended
    /// explicitly with success or a delivered terminal error.
    terminated: Arc<AtomicBool>,
    /// Whether [`Self::recv`] already reported the abort.
    aborted: bool,
    /// Terminal result the relay always sends once the stream ends; closes
    /// without a value only when the relay task itself was dropped, which the
    /// owner treats as cancellation. Taken by the owner that accounts the call.
    pub end: Option<oneshot::Receiver<StreamEnd>>,
    /// When [`Self::recv`] last handed a frame to the response-body consumer.
    handed: Option<std::time::Instant>,
    /// Reports `handed` once the consumer drops this stream.
    handoff: Option<oneshot::Sender<Option<std::time::Instant>>>,
    /// The instant the consumer took the stream's final frame, sent when it
    /// drops the stream: `None` when no frame was taken. Taken by the owner
    /// that reports the call's end; a closed channel means the stream was
    /// dropped before any report could be sent.
    pub handed_off: Option<oneshot::Receiver<Option<std::time::Instant>>>,
}

/// Terminal result of one relayed stream, which settles the provisional
/// success recorded when the stream opened.
#[derive(Debug)]
pub struct StreamEnd {
    /// `Succeeded` only after the protocol's success terminator or a clean
    /// media end; `Failed` for upstream or protocol failure, a failed or
    /// incomplete Responses stream, and an oversized answer; `TimedOut` at the
    /// deadline; `Cancelled` on cancellation, drain, or caller detachment.
    pub outcome: GatewayCallOutcome,
    /// When the relay stopped.
    pub terminal_at: DateTime<Utc>,
    /// Usage the stream reported; unknown unless its terminator arrived.
    pub usage: AttemptUsage,
    /// Relayed content free of the attempt's credential, only when response
    /// capture was selected; `None` when unselected, when the content exceeded
    /// the capture ceiling, had no JSON form, or held the credential, or when
    /// a media stream did not end cleanly.
    pub capture: Option<ResponseCapture>,
    /// The process memory charge still holding `capture`'s content, a
    /// sibling of the call's; whoever takes `capture` keeps it until that
    /// content drops or the outbox takes its custody over.
    pub custody: Option<ByteCharge>,
    /// When the relay received the last upstream body byte; `None` when no
    /// body byte arrived. Transient, for telemetry only.
    pub last_byte: Option<std::time::Instant>,
    /// When the relay received the first upstream chunk carrying answer
    /// content, such as a text, tool-call, or media delta; `None` when none
    /// arrived. Transient, for telemetry and call timing only.
    pub first_content: Option<std::time::Instant>,
    /// Time the relay spent decoding, translating, and framing upstream
    /// chunks, excluding waits on the provider and on the caller.
    /// Transient, for telemetry only.
    pub relay: Duration,
}

/// Abnormal end of a stream that could not carry an in-band terminal error;
/// the caller's transport must abort instead of closing cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the gateway stream ended without a terminal event")]
pub struct StreamAborted;

impl EventStream {
    /// Wraps a relay's `frames`, its `terminated` flag, and its `end`.
    pub(crate) fn new(
        frames: mpsc::Receiver<Frame>,
        terminated: Arc<AtomicBool>,
        end: oneshot::Receiver<StreamEnd>,
    ) -> Self {
        let (handoff, handed_off) = oneshot::channel();
        Self {
            frames,
            terminated,
            aborted: false,
            end: Some(end),
            handed: None,
            handoff: Some(handoff),
            handed_off: Some(handed_off),
        }
    }

    /// Waits for the next frame.
    ///
    /// Returns `None` once a terminated stream has delivered every frame.
    ///
    /// # Errors
    ///
    /// Yields [`StreamAborted`] once, after the last frame, when the relay
    /// closed without terminating the stream; the caller must abort its
    /// transport rather than end the response cleanly.
    ///
    /// Each frame's handoff instant is kept, so the stream's drop reports
    /// when the consumer took the final one.
    pub async fn recv(&mut self) -> Option<Result<Frame, StreamAborted>> {
        if let Some(frame) = self.frames.recv().await {
            self.handed = Some(std::time::Instant::now());
            return Some(Ok(frame));
        }
        if self.aborted || self.terminated.load(Ordering::Acquire) {
            return None;
        }
        self.aborted = true;
        Some(Err(StreamAborted))
    }
}

impl Drop for EventStream {
    /// Reports when the consumer took the final frame to whoever holds
    /// [`EventStream::handed_off`]; nobody listening is not an error.
    fn drop(&mut self) {
        if let Some(handoff) = self.handoff.take() {
            handoff.send(self.handed).ok();
        }
    }
}

/// Usage evidence one attempt produced; `None` fields are unknown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttemptUsage {
    /// Canonical bounded provider-native usage JSON.
    pub provider_usage_json: Option<String>,
    /// Normalized usage amounts.
    pub normalized: Option<Vec<GatewayUsageAmount>>,
}

/// Why an attempt failed, which decides retry and health.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureClass {
    /// The provider never received the request.
    BeforeDispatch,
    /// The provider may have received the request and failed retryably.
    Upstream,
    /// The provider rejected the request; another attempt would too.
    Rejected,
    /// The caller has response content: a stream that ended without success, or
    /// an answer the provider cut short.
    AfterOutput,
    /// The provider never received the request because the deployment's
    /// managed secret awaits background preparation after a key-service
    /// outage. It is not the deployment's fault, so it does not count
    /// toward the deployment's breaker.
    CredentialPending,
}

impl FailureClass {
    /// Closed metric label of this class.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::BeforeDispatch => "before_dispatch",
            Self::Upstream => "upstream",
            Self::Rejected => "rejected",
            Self::AfterOutput => "after_output",
            Self::CredentialPending => "credential_pending",
        }
    }
}

/// Capture projection of an answer whose response capture was selected.
///
/// The adapter builds it beside the caller's unchanged answer, so content is
/// judged against the attempt's resolved credential before it can reach
/// capture, and the credential itself never leaves the adapter.
#[derive(Debug, PartialEq)]
pub enum ResponseCapture {
    /// JSON content with every exact occurrence of the credential removed and
    /// no string whose base64 content decodes to it.
    Json(Value),
    /// Raw media bytes, such as generated speech, that hold no exact
    /// occurrence of the credential. Binary content cannot be scrubbed without
    /// changing it, so bytes holding the credential are never projected.
    Media(MediaAnswer),
}

impl ResponseCapture {
    /// JSON projection of `value` with every exact occurrence of the
    /// non-empty `secret` removed, or `None` when a string still decodes, as
    /// base64 or a base64 `data:` URL, to bytes holding it.
    ///
    /// Capture persists decoded inline binary content as governed objects, so
    /// an encoded credential drops the whole projection rather than one value.
    pub(crate) fn json(value: Value, secret: Option<&str>) -> Option<Self> {
        let Some(secret) = secret.filter(|secret| !secret.is_empty()) else {
            return Some(Self::Json(value));
        };
        let value = crate::adapter::without_secret(value, secret);
        (!crate::adapter::holds_encoded_secret(&value, secret)).then_some(Self::Json(value))
    }

    /// Media projection of `answer`, or `None` when its bytes hold an exact
    /// occurrence of the non-empty `secret`.
    pub(crate) fn media(answer: MediaAnswer, secret: Option<&str>) -> Option<Self> {
        let leaked = secret
            .filter(|secret| !secret.is_empty())
            .is_some_and(|secret| {
                answer
                    .bytes
                    .windows(secret.len())
                    .any(|window| window == secret.as_bytes())
            });
        (!leaked).then_some(Self::Media(answer))
    }
}

/// Terminal result of one attempt reported by its dispatch.
#[derive(Debug)]
pub enum AttemptResult {
    /// The provider completed the operation or began streaming it.
    Completed {
        /// Operation response body.
        body: ResponseBody,
        /// Usage evidence known when the answer began; a stream reports its
        /// usage through [`EventStream::end`].
        usage: AttemptUsage,
        /// Credential-free projection of a buffered answer, present only when
        /// the attempt selected capture and a projection could be made; a
        /// stream reports its content through [`EventStream::end`].
        capture: Option<ResponseCapture>,
    },
    /// The attempt failed.
    Failed {
        /// Retry and health class.
        class: FailureClass,
        /// Usage evidence, possibly partial.
        usage: AttemptUsage,
    },
    /// The provider answered with a non-success status.
    Refused {
        /// Retry and health class.
        class: FailureClass,
        /// Provider HTTP status.
        status: u16,
        /// Answer rendered in the caller's dialect.
        body: Value,
        /// Usage evidence, possibly partial.
        usage: AttemptUsage,
    },
}

/// Provider refusal that ended a call, returned to the caller with the
/// provider's status.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderRefusal {
    /// Provider HTTP status.
    pub status: u16,
    /// Answer rendered in the caller's dialect.
    pub body: Value,
}

/// Attributable evidence of one attempt for accounting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptRecord {
    /// One-based ordinal.
    pub ordinal: NonZeroU32,
    /// Deployment attempted.
    pub deployment: ProviderDeploymentName,
    /// Model attempted.
    pub model: ModelRef,
    /// GenAI provider of the deployment's admitted adapter, fixed at dispatch;
    /// the same `gen_ai.provider.name` the live `gateway.attempt` span records.
    pub provider: &'static str,
    /// Attempt outcome.
    pub outcome: GatewayCallOutcome,
    /// Why a failed attempt failed; `None` when it succeeded or the call was
    /// cancelled or timed out during it.
    pub failure: Option<FailureClass>,
    /// Whether the provider may have received the request and may bill it.
    pub billable: bool,
    /// Usage evidence.
    pub usage: AttemptUsage,
    /// When the attempt began, before credential resolution.
    pub started_at: DateTime<Utc>,
    /// When the attempt reached its terminal result.
    pub terminal_at: DateTime<Utc>,
}

/// Terminal result of one logical call.
#[derive(Debug)]
pub struct CallExecution {
    /// Call outcome.
    pub outcome: GatewayCallOutcome,
    /// Response of the completing attempt. A `Failed` call has one when the
    /// provider cut that answer short.
    pub response: Option<ResponseBody>,
    /// Model that produced the response.
    pub resolved: Option<ModelRef>,
    /// Every attempt in ordinal order.
    pub attempts: Vec<AttemptRecord>,
    /// Refusal of the last attempt when the call failed on it.
    pub refusal: Option<ProviderRefusal>,
    /// Credential-free capture projection of the completing attempt's
    /// buffered answer, when capture was selected and could be made.
    pub capture: Option<ResponseCapture>,
    /// `gateway.attempt` span of the completing attempt. A stream's outcome is
    /// provisional until its [`StreamEnd`], so the span stays open and
    /// unrecorded for the owner to record; otherwise it is already recorded.
    pub attempt_span: tracing::Span,
    /// Monotonic credential, adapter, and provider-wait time of every
    /// attempt, for telemetry only.
    pub timing: ExecutionTiming,
    /// Whether the call failed with no attempt reaching a provider and at
    /// least one deployment's managed secret awaiting preparation, so the
    /// caller should retry rather than treat the upstream as unavailable.
    pub credential_pending: bool,
}

/// Transient monotonic timing of one call's execution, read by telemetry and
/// never accounted, persisted, or sent on the wire.
///
/// Provider wait comes from the HTTP exchanges Skald logs inside
/// [`GatewayEngine::execute`]'s [`exchange::scope`]: everything else an
/// attempt spends inside its dispatch is adapter work (request preparation,
/// translation, client setup, and response decode), so neither is mistaken
/// for the other however slow the provider is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExecutionTiming {
    /// Credential resolution, summed across attempts.
    pub credential: Duration,
    /// Dispatch time outside every provider exchange, summed across attempts.
    pub translate: Duration,
    /// Send to fully-read body, or to failure, of every ended exchange: the
    /// union of each attempt's retries, summed across sequential attempts.
    pub upstream: Duration,
    /// The part of [`Self::upstream`] some ended exchange spent waiting for
    /// its headers, or for its failure when none arrived; the rest is body
    /// receipt ([`Self::body`]). It includes local pool, connect, and
    /// runtime work, so it is not remote compute alone.
    pub headers: Duration,
    /// Send and header instants of the opened stream's exchange, whose body
    /// the relay reads; `None` for a buffered call.
    pub open: Option<(std::time::Instant, std::time::Instant)>,
}

impl ExecutionTiming {
    /// Folds one attempt whose dispatch took `dispatch` and sent `exchanges`.
    ///
    /// Ended exchanges add the union of their send-to-end intervals to
    /// [`Self::upstream`], so retries that overlap are waited once; an open
    /// one becomes [`Self::open`] and counts as waited only until its
    /// headers. Dispatch time outside that union is adapter work. Attempts
    /// run one after another, so summing them keeps the call's union.
    fn attempt(&mut self, dispatch: Duration, exchanges: &[Exchange]) {
        let waits = Waits::of(exchanges);
        self.upstream += waits.ended;
        self.headers += waits.headers;
        self.open = waits.open.or(self.open);
        self.translate += dispatch.saturating_sub(waits.waited);
    }

    /// The part of [`Self::upstream`] spent receiving bodies while no ended
    /// exchange waited for headers.
    #[must_use]
    pub fn body(&self) -> Duration {
        self.upstream.saturating_sub(self.headers)
    }

    /// Provider wait until the call's answer head: every ended exchange plus
    /// the open stream's send to headers.
    #[must_use]
    pub fn until_headers(&self) -> Duration {
        self.upstream
            + self.open.map_or(Duration::ZERO, |(sent, headers)| {
                headers.saturating_duration_since(sent)
            })
    }

    /// Provider wait until an open stream's `last_byte`: every ended exchange
    /// plus the stream's send to its last byte, or to its headers when no
    /// body byte arrived.
    #[must_use]
    pub fn until_last_byte(&self, last_byte: Option<std::time::Instant>) -> Duration {
        self.upstream
            + self.open.map_or(Duration::ZERO, |(sent, headers)| {
                last_byte.unwrap_or(headers).saturating_duration_since(sent)
            })
    }
}

/// Inputs of one admitted call.
#[derive(Debug, Clone, Copy)]
pub struct CallInput<'a> {
    /// Verified tenant.
    pub tenant: DataTenantId,
    /// Admitted configuration.
    pub snapshot: &'a GatewayTenantSnapshot,
    /// Admitted candidates.
    pub plan: &'a CallPlan,
    /// Operation request body.
    pub body: &'a RequestJson,
    /// Dialect of `body`.
    pub ingress: IngressDialect,
    /// Route and uploaded files of an Images or Audio call.
    pub media: Option<&'a MediaRequest>,
    /// Lifecycle action of a Batches call.
    pub batch: Option<&'a BatchAction>,
    /// Whether the caller asked for an incremental server-sent event answer.
    pub stream: bool,
    /// Whether the admitted capture policy selects response content.
    pub capture: bool,
    /// Absolute caller deadline.
    pub deadline: Instant,
    /// Caller cancellation or server drain.
    pub cancel: &'a CancellationToken,
    /// An empty process memory charge attributed to the call's operation;
    /// a relayed stream charges each frame it retains as a sibling of it.
    pub memory: &'a ByteCharge,
}

/// Dependency-owning gateway execution component.
///
/// It owns attempt ordering, retry, deadline, and credential lifetime around
/// the one HTTP dispatcher that performs each attempt.
pub struct GatewayEngine {
    /// Per-attempt credential resolver.
    resolver: CredentialResolver,
    /// Replica-local deployment health.
    health: DeploymentHealth,
    /// HTTP dispatch performing every attempt.
    dispatch: HttpProviderDispatch,
    /// Test script that performs every attempt in place of `dispatch`.
    #[cfg(any(test, feature = "test-support"))]
    script: Option<Arc<Scripted>>,
}

impl Debug for GatewayEngine {
    /// Formats the engine with its health map; the resolver and dispatcher
    /// carry no displayable state and are elided.
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("GatewayEngine")
            .field("health", &self.health)
            .finish_non_exhaustive()
    }
}

/// Step taken after one attempt finishes.
enum Next {
    /// Try the next deployment or candidate.
    Continue,
    /// End the call with this outcome.
    Stop(GatewayCallOutcome),
}

impl GatewayEngine {
    /// Replica-local deployment health, whose cooldown status reports.
    #[must_use]
    pub const fn health(&self) -> &DeploymentHealth {
        &self.health
    }

    /// Composes the engine from its resolver, health map, and HTTP dispatcher.
    #[must_use]
    pub fn new(
        resolver: CredentialResolver,
        health: DeploymentHealth,
        dispatch: HttpProviderDispatch,
    ) -> Self {
        Self {
            resolver,
            health,
            dispatch,
            #[cfg(any(test, feature = "test-support"))]
            script: None,
        }
    }

    /// Plays every attempt from `script` instead of sending it over HTTP.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_script(mut self, script: Arc<Scripted>) -> Self {
        self.script = Some(script);
        self
    }

    /// Executes an admitted call and returns its attempt evidence.
    ///
    /// Never fails: every terminal path, including an empty plan, deadline
    /// expiry, and cancellation, is an outcome. A plan whose deployments are
    /// all cooling down is still attempted in plan order.
    /// A cancelled or timed-out in-flight attempt is recorded with unknown
    /// usage and is billable only if dispatch had begun. A failed call whose
    /// last attempt the provider refused carries that refusal.
    ///
    /// Each attempt runs in a `gateway.attempt` span that records its closed
    /// `outcome` and, when it failed, its `failure_class`, or when it timed out
    /// or was cancelled in flight, its stable `error.code`. A stream that
    /// opened is recorded `Succeeded` provisionally and its span is left for
    /// the owner to record from the stream's [`StreamEnd`].
    ///
    /// Attempts run inside one [`exchange::scope`], so the returned
    /// [`ExecutionTiming`] separates credential, adapter, and provider time.
    /// In a benchmark process every provider exchange forwards the closed
    /// classification of the request that admitted the call, so a local
    /// provider keeps a late call in its cohort; it carries no authority.
    ///
    /// # Panics
    /// Panics when polled outside a Tokio runtime with IO and time enabled,
    /// which the deadline and [`HttpProviderDispatch::dispatch`] need.
    pub async fn execute(&self, input: CallInput<'_>) -> CallExecution {
        let mut timing = ExecutionTiming::default();
        let forwarded = if wyrd_benchmark::enabled() {
            wyrd_benchmark::Cohort::of_span(&tracing::Span::current()).headers()
        } else {
            reqwest::header::HeaderMap::new()
        };
        let mut execution = exchange::scope(forwarded, self.walk(&input, &mut timing)).await;
        execution.timing = timing;
        execution
    }

    /// Walks the plan's candidates as [`Self::execute`] describes, folding
    /// each attempt's timing into `timing`.
    ///
    /// Healthy candidates run first in plan order, then cooling ones in plan
    /// order, so a breaker only reorders attempts and each candidate runs at
    /// most once.
    ///
    /// # Panics
    ///
    /// Panics when polled outside a Tokio runtime with IO and time enabled: the
    /// deadline timer of each attempt and [`HttpProviderDispatch::dispatch`]
    /// need both.
    async fn walk(&self, input: &CallInput<'_>, timing: &mut ExecutionTiming) -> CallExecution {
        let mut attempts: Vec<AttemptRecord> = Vec::new();
        let mut refusal = None;
        let mut pending = false;
        let retry_safe = retry_safe(input.plan.operation);
        for candidate in self.ordered(input) {
            let deployment = &candidate.deployment;
            if let Some(outcome) = ended(input) {
                return finish(outcome, attempts, None, None, None);
            }
            let ordinal = NonZeroU32::new(u32::try_from(attempts.len() + 1).unwrap_or(u32::MAX))
                .unwrap_or(NonZeroU32::MIN);
            let dispatched = AtomicBool::new(false);
            let started_at = Utc::now();
            let span = attempt_span(ordinal, candidate);
            let result = tokio::select! {
                biased;
                () = input.cancel.cancelled() => Err(GatewayCallOutcome::Cancelled),
                () = tokio::time::sleep_until(input.deadline) => Err(GatewayCallOutcome::TimedOut),
                result = self
                    .attempt(input, candidate, ordinal, &dispatched, &mut *timing)
                    .instrument(span.clone()) => Ok(result),
            };
            let record = |outcome, failure, billable, usage| AttemptRecord {
                ordinal,
                deployment: deployment.name.clone(),
                model: candidate.model.clone(),
                provider: candidate.deployment.provider_name(),
                outcome,
                failure,
                billable,
                usage,
                started_at,
                terminal_at: Utc::now(),
            };
            let (class, usage) = match result {
                Err(outcome) => {
                    record_interrupted(&span, outcome);
                    attempts.push(record(
                        outcome,
                        None,
                        dispatched.load(Ordering::Relaxed),
                        AttemptUsage::default(),
                    ));
                    return finish(outcome, attempts, None, None, None);
                }
                Ok(AttemptResult::Completed {
                    body,
                    usage,
                    capture,
                }) => {
                    let (outcome, failure) = record_answer(&span, &body);
                    self.health.record_success(input.tenant, &deployment.name);
                    attempts.push(record(outcome, failure, true, usage));
                    return finish(
                        outcome,
                        attempts,
                        Some((body, candidate.model.clone(), capture)),
                        None,
                        Some(span),
                    );
                }
                Ok(AttemptResult::Failed { class, usage }) => {
                    refusal = None;
                    (class, usage)
                }
                Ok(AttemptResult::Refused {
                    class,
                    status,
                    body,
                    usage,
                }) => {
                    refusal = Some(ProviderRefusal { status, body });
                    (class, usage)
                }
            };
            record_failure(&span, class);
            pending |= class == FailureClass::CredentialPending;
            attempts.push(record(
                GatewayCallOutcome::Failed,
                Some(class),
                !matches!(
                    class,
                    FailureClass::BeforeDispatch | FailureClass::CredentialPending
                ),
                usage,
            ));
            match self.after_failure(input.tenant, deployment, class, retry_safe) {
                Next::Continue => {}
                Next::Stop(outcome) => return finish(outcome, attempts, None, refusal, None),
            }
        }
        let credential_pending = pending && attempts.iter().all(|attempt| !attempt.billable);
        CallExecution {
            credential_pending,
            ..finish(GatewayCallOutcome::Failed, attempts, None, refusal, None)
        }
    }

    /// Candidates of `input`'s plan in attempt order: healthy ones first, then
    /// cooling ones, each group in plan order.
    fn ordered<'a>(
        &self,
        input: &CallInput<'a>,
    ) -> impl Iterator<Item = &'a PlannedCandidate> + use<'a> {
        let (healthy, cooling): (Vec<_>, Vec<_>) =
            input.plan.candidates.iter().partition(|candidate| {
                self.health
                    .is_healthy(input.tenant, &candidate.deployment.name)
            });
        healthy.into_iter().chain(cooling)
    }

    /// Resolves the credential and dispatches one attempt.
    ///
    /// `dispatched` flips just before the provider call so cancellation can
    /// tell a billable in-flight attempt from credential work. A credential
    /// failure is reported as a before-dispatch failure with unknown usage,
    /// or as [`FailureClass::CredentialPending`] for a managed secret still
    /// awaiting preparation.
    /// [`Self::execute`] runs it inside the attempt's `gateway.attempt` span
    /// carrying the ordinal, deployment, and `gen_ai` provider and
    /// request-model attributes. Credential and dispatch time fold into
    /// `timing` once each finishes; an attempt interrupted mid-dispatch adds
    /// no dispatch time.
    async fn attempt(
        &self,
        input: &CallInput<'_>,
        candidate: &PlannedCandidate,
        ordinal: NonZeroU32,
        dispatched: &AtomicBool,
        timing: &mut ExecutionTiming,
    ) -> AttemptResult {
        let deployment = &candidate.deployment;
        let resolving = std::time::Instant::now();
        let resolved = self
            .resolver
            .resolve(input.tenant, input.snapshot, deployment)
            .await;
        timing.credential += resolving.elapsed();
        let credential = match resolved {
            Ok(credential) => credential,
            Err(error) => {
                metrics::counter!("wyrd_gateway_secret_resolution_failures_total").increment(1);
                tracing::warn!(
                    deployment = deployment.name.as_str(),
                    %error,
                    "gateway credential resolution failed; deployment unavailable"
                );
                return AttemptResult::Failed {
                    class: if error == CredentialError::Pending {
                        FailureClass::CredentialPending
                    } else {
                        FailureClass::BeforeDispatch
                    },
                    usage: AttemptUsage::default(),
                };
            }
        };
        dispatched.store(true, Ordering::Relaxed);
        drop(exchange::take());
        let dispatching = std::time::Instant::now();
        let attempt = ProviderAttempt {
            call_id: input.plan.call_id,
            ordinal,
            operation: input.plan.operation,
            ingress: input.ingress,
            deployment,
            model: &candidate.model.model,
            credential: credential.as_ref(),
            body: input.body,
            media: input.media,
            batch: input.batch,
            stream: input.stream,
            capture: input.capture,
            deadline: input.deadline,
            cancel: input.cancel,
            memory: input.memory,
        };
        #[cfg(not(any(test, feature = "test-support")))]
        let result = self.dispatch.dispatch(attempt).await;
        #[cfg(any(test, feature = "test-support"))]
        let result = match &self.script {
            Some(script) => script.dispatch(attempt).await,
            None => self.dispatch.dispatch(attempt).await,
        };
        timing.attempt(dispatching.elapsed(), &exchange::take());
        result
    }

    /// Counts one failed attempt toward its deployment's breaker and applies
    /// the retry rules.
    fn after_failure(
        &self,
        tenant: DataTenantId,
        deployment: &ProviderDeployment,
        class: FailureClass,
        retry_safe: bool,
    ) -> Next {
        match class {
            FailureClass::BeforeDispatch => {
                self.health.record_failure(tenant, &deployment.name);
                Next::Continue
            }
            FailureClass::CredentialPending => Next::Continue,
            FailureClass::Upstream => {
                self.health.record_failure(tenant, &deployment.name);
                if retry_safe {
                    Next::Continue
                } else {
                    Next::Stop(GatewayCallOutcome::Failed)
                }
            }
            FailureClass::Rejected | FailureClass::AfterOutput => {
                Next::Stop(GatewayCallOutcome::Failed)
            }
        }
    }
}

/// Whether a failed `operation` may run again without repeating a side effect.
const fn retry_safe(operation: GatewayOperation) -> bool {
    matches!(
        operation,
        GatewayOperation::ChatCompletions
            | GatewayOperation::Responses
            | GatewayOperation::Embeddings
    )
}

/// The outcome of a call that may start no further attempt: timed out past
/// its deadline, else cancelled when its token is. `None` while it may.
fn ended(input: &CallInput<'_>) -> Option<GatewayCallOutcome> {
    if Instant::now() >= input.deadline {
        Some(GatewayCallOutcome::TimedOut)
    } else if input.cancel.is_cancelled() {
        Some(GatewayCallOutcome::Cancelled)
    } else {
        None
    }
}

/// Builds the call result from the completing attempt's body, model, and
/// capture projection, and its `gateway.attempt` span when one completed.
fn finish(
    outcome: GatewayCallOutcome,
    attempts: Vec<AttemptRecord>,
    completed: Option<(ResponseBody, ModelRef, Option<ResponseCapture>)>,
    refusal: Option<ProviderRefusal>,
    attempt_span: Option<tracing::Span>,
) -> CallExecution {
    let (response, resolved, capture) = match completed {
        Some((body, model, capture)) => (Some(body), Some(model), capture),
        None => (None, None, None),
    };
    CallExecution {
        outcome,
        response,
        resolved,
        attempts,
        refusal,
        capture,
        attempt_span: attempt_span.unwrap_or_else(tracing::Span::none),
        timing: ExecutionTiming::default(),
        credential_pending: false,
    }
}

/// Opens the `gateway.attempt` span of attempt `ordinal` on `candidate`.
///
/// Its `outcome`, `failure_class`, and `error.code` fields start empty and are
/// recorded once the attempt, or for streams its relay, reaches a terminal
/// result.
fn attempt_span(ordinal: NonZeroU32, candidate: &PlannedCandidate) -> tracing::Span {
    let deployment = &candidate.deployment;
    tracing::info_span!(
        "gateway.attempt",
        attempt_ordinal = ordinal.get(),
        deployment = deployment.name.as_str(),
        gen_ai.provider.name = candidate.deployment.provider_name(),
        gen_ai.request.model = candidate.model.model.as_str(),
        outcome = tracing::field::Empty,
        failure_class = tracing::field::Empty,
        error.code = tracing::field::Empty,
    )
}

/// Closed snake-case label of `outcome`, shared by spans, metrics, and
/// capture diagnostics.
#[must_use]
pub const fn outcome_name(outcome: GatewayCallOutcome) -> &'static str {
    match outcome {
        GatewayCallOutcome::Succeeded => "succeeded",
        GatewayCallOutcome::Failed => "failed",
        GatewayCallOutcome::Cancelled => "cancelled",
        GatewayCallOutcome::TimedOut => "timed_out",
    }
}

/// Stable Wyrd error code a caller receives for a non-successful `outcome`,
/// shared by spans and capture: upstream unavailability for `Failed`, the
/// exceeded deadline for `TimedOut`, and service unavailability for
/// `Cancelled`; `None` for `Succeeded`.
#[must_use]
pub fn outcome_error_code(outcome: GatewayCallOutcome) -> Option<&'static str> {
    let (message, details) = (String::new(), Value::Null);
    let error = match outcome {
        GatewayCallOutcome::Succeeded => return None,
        GatewayCallOutcome::Failed => WyrdError::GatewayUpstreamUnavailable { message, details },
        GatewayCallOutcome::TimedOut => WyrdError::GatewayDeadlineExceeded { message, details },
        GatewayCallOutcome::Cancelled => WyrdError::ServiceUnavailable { message, details },
    };
    Some(error.code())
}

/// Records an attempt interrupted in flight by the call deadline or
/// cancellation on its `span`: the closed `outcome` and its stable
/// `error.code`.
fn record_interrupted(span: &tracing::Span, outcome: GatewayCallOutcome) {
    span.record("outcome", outcome_name(outcome));
    if let Some(code) = outcome_error_code(outcome) {
        span.record("error.code", code);
    }
}

/// Records on its `span` how an attempt answered with `body` ended, and returns
/// what [`ResponseBody::recorded`] does. A stream's owner records the span once
/// the stream ends.
fn record_answer(
    span: &tracing::Span,
    body: &ResponseBody,
) -> (GatewayCallOutcome, Option<FailureClass>) {
    let (outcome, failure) = body.recorded();
    if !body.is_stream() {
        span.record("outcome", outcome_name(outcome));
    }
    if let Some(class) = failure {
        span.record("failure_class", class.label());
    }
    (outcome, failure)
}

/// Records a failed attempt of `class`: one provider-failure metric and the
/// `Failed` outcome with its failure class on `span`.
fn record_failure(span: &tracing::Span, class: FailureClass) {
    metrics::counter!("wyrd_gateway_provider_failures_total", "class" => class.label())
        .increment(1);
    span.record("outcome", outcome_name(GatewayCallOutcome::Failed));
    span.record("failure_class", class.label());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scripted::Step;
    use crate::snapshot::{
        CredentialAssignment, GatewayCredentialSnapshot, GatewayCredentialSource,
    };
    use serde_json::json;
    use wyrd_spec::gateway::{GatewayCapturePolicy, ProviderCredentialState};
    use wyrd_spec::ids::{CredentialBindingName, ProviderCredentialName, ProviderId};
    use wyrd_spec::security::SecretRef;

    /// Builds a script playing `steps` in order, then hanging.
    fn playing(steps: Vec<Step>) -> Arc<Scripted> {
        let script = Scripted::shared();
        for step in steps {
            script.push(step);
        }
        script
    }

    /// Completed result with provider-native usage.
    fn completed() -> AttemptResult {
        AttemptResult::Completed {
            body: ResponseBody::Json(
                RawValue::from_string(r#"{"ok":true}"#.to_owned())
                    .expect("json")
                    .into(),
            ),
            usage: AttemptUsage {
                provider_usage_json: Some(r#"{"total_tokens":3}"#.to_owned()),
                normalized: None,
            },
            capture: None,
        }
    }

    /// Failed result of `class` with unknown usage.
    fn failed(class: FailureClass) -> AttemptResult {
        AttemptResult::Failed {
            class,
            usage: AttemptUsage::default(),
        }
    }

    /// Deployment `name` authenticating with `credential`.
    ///
    /// # Panics
    /// Panics when the fixture is not a valid deployment.
    fn deployment(name: &str, credential: Option<&str>) -> PreparedDeployment {
        let auth = credential.map_or(json!("none"), |c| json!({"bearer": {"credential": c}}));
        serde_json::from_value(json!({
            "name": name,
            "adapter": {"openai_compatible": {"base_url": "https://acme.example/v1"}},
            "auth": auth,
            "capabilities": ["chat_completions", "images"],
        }))
        .expect("deployment")
    }

    /// Snapshot with unauthenticated deployments `dep-a1` and `dep-a2` and
    /// `dep-b1`, which uses the `bound` credential assigned to the system
    /// tenant and `acme.example`; `dep-a1/a` falls back globally to
    /// `dep-a2/a` then `dep-b1/b`.
    ///
    /// The binding reads `CARGO_PKG_NAME`, which the test runner always sets,
    /// so the resolved plaintext is `wyrd-gateway` without mutating the
    /// process environment.
    ///
    /// # Panics
    /// Panics when a static identifier, deployment, or policy is invalid.
    fn snapshot() -> GatewayTenantSnapshot {
        let acme = ProviderId::new("acme").expect("provider");
        GatewayTenantSnapshot {
            deployments: vec![
                deployment("dep-a1", None),
                deployment("dep-a2", None),
                deployment("dep-b1", Some("bound")),
            ],
            credentials: vec![GatewayCredentialSnapshot {
                name: ProviderCredentialName::new("bound").expect("name"),
                provider: acme.clone(),
                state: ProviderCredentialState::Active,
                source: GatewayCredentialSource::Environment {
                    binding: CredentialBindingName::new("acme-env").expect("binding"),
                    secret: Some(SecretRef::Env {
                        name: "CARGO_PKG_NAME".to_owned(),
                    }),
                },
                assignment: Some(CredentialAssignment {
                    tenant: DataTenantId::SYSTEM_OWNER,
                    provider: acme,
                    host: Some("acme.example".to_owned()),
                }),
            }],
            fallback: serde_json::from_value(json!({"rules": [{"scope": "global", "candidates": [
                ModelRef::from_projection("dep-a2/a").expect("model"),
                ModelRef::from_projection("dep-b1/b").expect("model"),
            ]}]}))
            .expect("fallback"),
            governance: wyrd_spec::gateway::GatewayGovernancePolicy::default(),
            capture: serde_json::from_value::<GatewayCapturePolicy>(
                json!({"mode": "disabled", "payload_fields": [], "version": 1}),
            )
            .expect("capture"),
            enforcement_prices: None,
        }
    }

    /// Engine over `dispatch` with no Vault backends.
    fn engine(dispatch: Arc<Scripted>) -> GatewayEngine {
        GatewayEngine::from(dispatch)
    }

    /// Engine over `dispatch` whose breaker trips on the first failure.
    fn tripping_engine(dispatch: Arc<Scripted>) -> GatewayEngine {
        GatewayEngine {
            health: DeploymentHealth::new(1, Duration::from_secs(30)),
            ..GatewayEngine::from(dispatch)
        }
    }

    /// Plans `operation` for `dep-a1/a` over `snap` with its fallbacks.
    ///
    /// # Panics
    /// Panics when the static address is invalid.
    fn plan(snap: &GatewayTenantSnapshot, operation: GatewayOperation) -> CallPlan {
        CallPlan::new(
            snap,
            GatewayCallId::from_uuid(uuid::Uuid::from_u128(7_u128 << 76)),
            operation,
            ModelRef::from_projection("dep-a1/a").expect("model"),
            None,
        )
    }

    /// Runs `operation` for `dep-a1/a` against `snap`.
    async fn run(
        engine: &GatewayEngine,
        snap: &GatewayTenantSnapshot,
        operation: GatewayOperation,
        deadline: Duration,
        cancel: &CancellationToken,
    ) -> CallExecution {
        run_plan(engine, snap, &plan(snap, operation), deadline, cancel).await
    }

    /// Runs `plan` against `snap`.
    async fn run_plan(
        engine: &GatewayEngine,
        snap: &GatewayTenantSnapshot,
        plan: &CallPlan,
        deadline: Duration,
        cancel: &CancellationToken,
    ) -> CallExecution {
        engine
            .execute(CallInput {
                tenant: DataTenantId::SYSTEM_OWNER,
                snapshot: snap,
                plan,
                body: &RequestJson::from(json!({})),
                ingress: IngressDialect::OpenAi,
                batch: None,
                media: None,
                stream: false,
                capture: false,
                deadline: Instant::now() + deadline,
                cancel,
                memory: &wyrd_runtime::resources::ByteLedger::new(u64::MAX).empty_charge(),
            })
            .await
    }

    /// Outcomes and billability per attempt.
    fn attempt_outcomes(execution: &CallExecution) -> Vec<(String, GatewayCallOutcome, bool)> {
        execution
            .attempts
            .iter()
            .map(|a| (a.deployment.as_str().to_owned(), a.outcome, a.billable))
            .collect()
    }

    /// An incomplete answer ends the call as failed without another attempt, and
    /// still reaches the caller with its usage billed and its deployment healthy.
    ///
    /// # Panics
    /// Panics when the call is recorded, answered or retried otherwise.
    #[tokio::test]
    async fn an_incomplete_answer_is_returned_and_recorded_as_failed() {
        let AttemptResult::Completed {
            body: ResponseBody::Json(body),
            usage: billed,
            capture,
        } = completed()
        else {
            unreachable!("the fixture completes with JSON");
        };
        let answer = AttemptResult::Completed {
            body: ResponseBody::Json(body.cut_short()),
            usage: billed.clone(),
            capture,
        };
        let dispatch = playing(vec![Step::Return(answer), Step::Return(completed())]);
        let engine = engine(dispatch);

        let execution = run(
            &engine,
            &snapshot(),
            GatewayOperation::ChatCompletions,
            Duration::from_secs(5),
            &CancellationToken::new(),
        )
        .await;

        assert_eq!(execution.outcome, GatewayCallOutcome::Failed);
        assert!(execution.response.is_some() && execution.resolved.is_some());
        let [attempt] = &execution.attempts[..] else {
            panic!("one attempt expected: {:?}", execution.attempts);
        };
        assert_eq!(attempt.outcome, GatewayCallOutcome::Failed);
        assert_eq!(attempt.failure, Some(FailureClass::AfterOutput));
        assert_eq!((attempt.billable, &attempt.usage), (true, &billed));
    }

    /// Upstream failures of an idempotent call move through deployments and
    /// then cross to the fallback model with its resolved credential; one
    /// failure below the breaker threshold leaves the deployment first in
    /// plan order for the next call.
    ///
    /// # Panics
    /// Panics when the engine dispatches another sequence of attempts or
    /// returns another outcome.
    #[tokio::test]
    async fn idempotent_failures_fall_back_and_one_failure_keeps_plan_order() {
        let snap = snapshot();
        let dispatch = playing(vec![
            Step::Return(failed(FailureClass::Upstream)),
            Step::Return(failed(FailureClass::BeforeDispatch)),
            Step::Return(completed()),
            Step::Return(completed()),
        ]);
        let engine = engine(Arc::clone(&dispatch));
        let cancel = CancellationToken::new();
        let first = run(
            &engine,
            &snap,
            GatewayOperation::ChatCompletions,
            Duration::from_secs(5),
            &cancel,
        )
        .await;
        assert_eq!(first.outcome, GatewayCallOutcome::Succeeded);
        assert_eq!(first.resolved, ModelRef::from_projection("dep-b1/b").ok());
        assert_eq!(
            attempt_outcomes(&first),
            [
                ("dep-a1".to_owned(), GatewayCallOutcome::Failed, true),
                ("dep-a2".to_owned(), GatewayCallOutcome::Failed, false),
                ("dep-b1".to_owned(), GatewayCallOutcome::Succeeded, true),
            ]
        );
        assert_eq!(
            dispatch.credentials(),
            [None, None, Some("wyrd-gateway".to_owned())],
            "only the bound deployment receives its credential"
        );
        let second = run(
            &engine,
            &snap,
            GatewayOperation::ChatCompletions,
            Duration::from_secs(5),
            &cancel,
        )
        .await;
        assert_eq!(
            attempt_outcomes(&second),
            [("dep-a1".to_owned(), GatewayCallOutcome::Succeeded, true)]
        );
    }

    /// A tripped deployment moves behind healthy candidates, and a plan whose
    /// deployments are all cooling down is still attempted in plan order
    /// rather than refused.
    ///
    /// # Panics
    /// Panics when a cooling deployment is skipped or tried before a healthy
    /// one, or the call does not succeed.
    #[tokio::test]
    async fn cooling_deployments_move_last_and_are_never_skipped() {
        let snap = snapshot();
        let dispatch = playing(vec![
            Step::Return(failed(FailureClass::Upstream)),
            Step::Return(completed()),
            Step::Return(completed()),
            Step::Return(failed(FailureClass::Upstream)),
            Step::Return(failed(FailureClass::Upstream)),
            Step::Return(failed(FailureClass::Upstream)),
            Step::Return(completed()),
        ]);
        let engine = tripping_engine(Arc::clone(&dispatch));
        let cancel = CancellationToken::new();
        for _ in 0..2 {
            let execution = run(
                &engine,
                &snap,
                GatewayOperation::ChatCompletions,
                Duration::from_secs(5),
                &cancel,
            )
            .await;
            assert_eq!(execution.outcome, GatewayCallOutcome::Succeeded);
        }
        assert_eq!(
            dispatch.seen(),
            ["dep-a1", "dep-a2", "dep-a2"],
            "the tripped dep-a1 moves behind dep-a2"
        );
        let both_tripped = run(
            &engine,
            &snap,
            GatewayOperation::ChatCompletions,
            Duration::from_secs(5),
            &cancel,
        )
        .await;
        assert_eq!(both_tripped.outcome, GatewayCallOutcome::Failed);
        let cooling = run(
            &engine,
            &snap,
            GatewayOperation::ChatCompletions,
            Duration::from_secs(5),
            &cancel,
        )
        .await;
        assert_eq!(
            attempt_outcomes(&cooling),
            [("dep-a1".to_owned(), GatewayCallOutcome::Succeeded, true)],
            "every deployment cooling is still attempted in plan order"
        );
    }

    /// A throttled call spends one deadline across its fallbacks, while a
    /// pinned call stays on its deployment: the throttle is its answer, and
    /// neither a healthy sibling nor the pin's own cooldown moves the next one.
    ///
    /// # Panics
    /// Panics when a fallback gets another deadline, or a pinned call reaches
    /// another deployment or loses its refusal.
    #[tokio::test(start_paused = true)]
    async fn a_throttled_pin_never_moves_and_fallbacks_share_the_deadline() {
        let throttled = || AttemptResult::Refused {
            class: FailureClass::Upstream,
            status: 429,
            body: json!({"error": "slow down"}),
            usage: AttemptUsage::default(),
        };
        let snap = snapshot();
        let cancel = CancellationToken::new();
        let limit = Duration::from_secs(5);
        let mut pinned = plan(&snap, GatewayOperation::ChatCompletions);

        let dispatch = playing(vec![Step::Park(throttled()), Step::Return(completed())]);
        let engine = tripping_engine(Arc::clone(&dispatch));
        let began = Instant::now();
        let spent = Duration::from_secs(2);
        let (moved, ()) = tokio::join!(run_plan(&engine, &snap, &pinned, limit, &cancel), async {
            dispatch.entered().await;
            tokio::time::advance(spent).await;
            dispatch.release(1);
        });
        assert!(began.elapsed() >= spent, "the throttle took time");
        assert_eq!(moved.outcome, GatewayCallOutcome::Succeeded);
        assert_eq!(dispatch.seen(), ["dep-a1", "dep-a2"]);
        assert_eq!(
            dispatch.deadlines(),
            [began + limit; 2],
            "the retry keeps the call's deadline"
        );

        pinned.pin(&ProviderDeploymentName::new("dep-a1").expect("name"));
        let dispatch = playing(vec![Step::Return(throttled()), Step::Return(throttled())]);
        let engine = tripping_engine(Arc::clone(&dispatch));
        for _ in 0..2 {
            let execution = run_plan(&engine, &snap, &pinned, limit, &cancel).await;
            assert_eq!(execution.outcome, GatewayCallOutcome::Failed);
            assert_eq!(execution.refusal.map(|refusal| refusal.status), Some(429));
        }
        assert_eq!(dispatch.seen(), ["dep-a1", "dep-a1"]);
    }

    /// A credential failure never dispatches and falls through; non-idempotent
    /// upstream failures, rejections, and post-output failures never retry.
    ///
    /// # Panics
    /// Panics when an unsafe failure retries, a missing credential dispatches,
    /// or the engine returns another outcome.
    #[tokio::test]
    async fn unsafe_failures_never_retry_and_credentials_fail_closed() {
        let mut snap = snapshot();
        snap.deployments[0] = deployment("dep-a1", Some("missing"));
        let dispatch = playing(vec![Step::Return(completed())]);
        let credential = run(
            &engine(Arc::clone(&dispatch)),
            &snap,
            GatewayOperation::ChatCompletions,
            Duration::from_secs(5),
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(dispatch.seen(), ["dep-a2"], "a1 is never dispatched");
        assert_eq!(credential.attempts[0].outcome, GatewayCallOutcome::Failed);
        assert!(!credential.attempts[0].billable);

        for (operation, class) in [
            (GatewayOperation::Images, FailureClass::Upstream),
            (GatewayOperation::ChatCompletions, FailureClass::Rejected),
            (GatewayOperation::ChatCompletions, FailureClass::AfterOutput),
        ] {
            let dispatch = playing(vec![Step::Return(failed(class)), Step::Return(completed())]);
            let execution = run(
                &engine(Arc::clone(&dispatch)),
                &snapshot(),
                operation,
                Duration::from_secs(5),
                &CancellationToken::new(),
            )
            .await;
            assert_eq!(
                execution.outcome,
                GatewayCallOutcome::Failed,
                "{operation:?} {class:?}"
            );
            assert_eq!(dispatch.seen(), ["dep-a1"], "{operation:?} {class:?}");
        }
    }

    /// A provider refusal that ends the call is returned with its status and
    /// body; a later attempt that fails without an answer clears it.
    #[tokio::test]
    async fn terminal_refusals_are_returned_to_the_caller() {
        let refused = |class| {
            Step::Return(AttemptResult::Refused {
                class,
                status: 400,
                body: json!({"error": "bad"}),
                usage: AttemptUsage::default(),
            })
        };
        let execution = run(
            &engine(playing(vec![refused(FailureClass::Rejected)])),
            &snapshot(),
            GatewayOperation::ChatCompletions,
            Duration::from_secs(5),
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(execution.outcome, GatewayCallOutcome::Failed);
        assert_eq!(
            execution.refusal,
            Some(ProviderRefusal {
                status: 400,
                body: json!({"error": "bad"})
            })
        );
        assert!(execution.attempts[0].billable);

        let execution = run(
            &engine(playing(vec![
                refused(FailureClass::Upstream),
                Step::Return(failed(FailureClass::Upstream)),
                Step::Return(failed(FailureClass::Upstream)),
            ])),
            &snapshot(),
            GatewayOperation::ChatCompletions,
            Duration::from_secs(5),
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(execution.attempts.len(), 3);
        assert_eq!(execution.refusal, None);
    }

    /// The deadline and cancellation end an in-flight attempt with an
    /// explicit outcome, unknown usage, and no further attempts.
    #[tokio::test(start_paused = true)]
    async fn deadline_and_cancellation_bound_in_flight_attempts() {
        let slow = engine(playing(vec![Step::Hang]));
        let timed_out = run(
            &slow,
            &snapshot(),
            GatewayOperation::ChatCompletions,
            Duration::from_millis(50),
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(timed_out.outcome, GatewayCallOutcome::TimedOut);
        assert_eq!(
            attempt_outcomes(&timed_out),
            [("dep-a1".to_owned(), GatewayCallOutcome::TimedOut, true)]
        );
        assert_eq!(timed_out.attempts[0].usage, AttemptUsage::default());

        let blocked = engine(playing(vec![Step::Hang]));
        let cancel = CancellationToken::new();
        let snap = snapshot();
        let (execution, ()) = tokio::join!(
            run(
                &blocked,
                &snap,
                GatewayOperation::ChatCompletions,
                Duration::from_mins(1),
                &cancel
            ),
            async {
                tokio::task::yield_now().await;
                cancel.cancel();
            }
        );
        assert_eq!(execution.outcome, GatewayCallOutcome::Cancelled);
        assert_eq!(execution.attempts.len(), 1);
    }

    /// Provider wait is subtracted exchange by exchange: a prior attempt's
    /// whole exchange and an opened stream's send-to-headers, while dispatch
    /// time outside every exchange stays adapter work, and the stream's end
    /// adds its send-to-last-byte. Overlapping retries are waited once, and
    /// ended exchanges split into header wait and body receipt.
    ///
    /// # Panics
    ///
    /// Panics when time is attributed to the wrong owner.
    #[test]
    fn execution_timing_separates_provider_wait_from_adapter_work() {
        let base = std::time::Instant::now();
        let at = |ms: u64| base + Duration::from_millis(ms);
        let mut timing = ExecutionTiming::default();
        timing.attempt(
            Duration::from_millis(40),
            &[Exchange {
                sent: at(5),
                headers: Some(at(25)),
                ended: Some(at(35)),
            }],
        );
        timing.attempt(
            Duration::from_millis(120),
            &[Exchange {
                sent: at(60),
                headers: Some(at(160)),
                ended: None,
            }],
        );
        assert_eq!(timing.upstream, Duration::from_millis(30));
        assert_eq!(
            (timing.headers, timing.body()),
            (Duration::from_millis(20), Duration::from_millis(10)),
            "an opened stream's headers are not an ended exchange's"
        );
        assert_eq!(timing.translate, Duration::from_millis(10 + 20));
        assert_eq!(timing.until_headers(), Duration::from_millis(30 + 100));
        assert_eq!(
            timing.until_last_byte(Some(at(900))),
            Duration::from_millis(30 + 840)
        );
        assert_eq!(timing.until_last_byte(None), timing.until_headers());

        let mut failed = ExecutionTiming::default();
        failed.attempt(
            Duration::from_millis(3),
            &[Exchange {
                sent: at(1),
                headers: None,
                ended: Some(at(3)),
            }],
        );
        assert_eq!(
            (failed.upstream, failed.translate),
            (Duration::from_millis(2), Duration::from_millis(1))
        );
        assert_eq!(failed.open, None);

        let mut retried = ExecutionTiming::default();
        retried.attempt(
            Duration::from_millis(50),
            &[
                Exchange {
                    sent: at(0),
                    headers: Some(at(10)),
                    ended: Some(at(30)),
                },
                Exchange {
                    sent: at(20),
                    headers: Some(at(25)),
                    ended: Some(at(40)),
                },
            ],
        );
        assert_eq!(
            (retried.upstream, retried.translate),
            (Duration::from_millis(40), Duration::from_millis(10))
        );
        assert_eq!(
            (retried.headers, retried.body()),
            (Duration::from_millis(15), Duration::from_millis(25))
        );
    }
}
