//! Concrete unary Bifrost ingest transport.

use std::time::Duration;

use crate::WyrdClient;
use crate::auth::AuthError;
use crate::error::{WyrdClientError, from_grpc_status};
use crate::transport::GrpcConnection;
use async_trait::async_trait;
use bytes::Bytes;
use uuid::{Uuid, Version};
use wyrd_spec::error::WyrdError;
use wyrd_spec::request_id::RequestId;
use wyrd_spec::trace::TraceContext;
use wyrd_spec::vala::ids::TableVersion;
use wyrd_tonic::tonic::{Code, Request, Status, metadata::MetadataValue};
use wyrd_tonic::wyrd::v1::bifrost_ingest_service_client::BifrostIngestServiceClient;
use wyrd_tonic::wyrd::v1::{InsertBatchRequest, ProducerTraceContext};

use crate::bifrost::sink::IngestTransport;
use wyrd_queue::{ClientByteGuard, DurableBatchAck, SealedBatch, SinkError};

/// Maximum number of reconnect retries for one unacknowledged batch.
#[cfg(feature = "test-support")]
pub const MAX_FRAME_RETRIES: u32 = 8;

const RETRY_BACKOFF_MS: [u64; 3] = [100, 1_000, 5_000];

/// Bifrost transport retry configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BifrostTransportConfig {
    /// Number of reconnect attempts after the initial batch attempt.
    pub max_frame_retries: u32,
}

impl Default for BifrostTransportConfig {
    fn default() -> Self {
        Self {
            max_frame_retries: 3,
        }
    }
}

impl BifrostTransportConfig {
    /// Build configuration with a bounded retry budget.
    ///
    /// # Arguments
    /// * `max_frame_retries` - Reconnect attempts after the initial batch
    ///   attempt; clamped to the transport's ceiling.
    #[must_use]
    #[cfg(feature = "test-support")]
    pub fn with_max_frame_retries(max_frame_retries: u32) -> Self {
        Self {
            max_frame_retries: max_frame_retries.min(MAX_FRAME_RETRIES),
        }
    }
}

/// Authenticated unary gRPC producer for Bifrost batches.
#[derive(Clone)]
pub struct BifrostGrpcTransport {
    connection: GrpcConnection,
    config: BifrostTransportConfig,
}

impl std::fmt::Debug for BifrostGrpcTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BifrostGrpcTransport")
            .field("connection", &self.connection)
            .field("config", &self.config)
            .finish()
    }
}

impl BifrostGrpcTransport {
    /// Connect through the shared Wyrd client authentication path.
    ///
    /// # Arguments
    /// * `client` - The authenticated client whose gRPC channel and token cache
    ///   the transport shares.
    ///
    /// # Errors
    ///
    /// Returns `WyrdClientError::TransportDown` when the gRPC endpoint URI is
    /// invalid or the dial fails on all attempts.
    pub async fn connect(client: &WyrdClient) -> Result<Self, WyrdClientError> {
        Self::connect_with_config(client, BifrostTransportConfig::default()).await
    }

    /// Connect with an explicit bounded retry budget.
    ///
    /// # Arguments
    /// * `client` - The authenticated client whose gRPC channel and token cache
    ///   the transport shares.
    /// * `config` - The bounded retry budget for each batch.
    ///
    /// # Errors
    ///
    /// Returns `WyrdClientError::TransportDown` when the gRPC endpoint URI is
    /// invalid or the dial fails on all attempts.
    pub async fn connect_with_config(
        client: &WyrdClient,
        config: BifrostTransportConfig,
    ) -> Result<Self, WyrdClientError> {
        let connection =
            GrpcConnection::connect(&client.grpc_config, std::sync::Arc::clone(&client.auth))
                .await?;
        Ok(Self::new(connection, config))
    }

    /// Build a transport over an already connected, authenticated channel.
    ///
    /// # Arguments
    /// * `connection` - An already connected, authenticated gRPC channel.
    /// * `config` - The bounded retry budget for each batch.
    #[must_use]
    pub fn new(connection: GrpcConnection, config: BifrostTransportConfig) -> Self {
        Self { connection, config }
    }

    /// Returns the longest one batch can spend inside this transport.
    ///
    /// Every permitted attempt — the initial send, each configured retry, and
    /// the one resend after a forced credential refresh — may run to the
    /// channel's per-call deadline, and every retry first waits its backoff.
    /// Authentication may exchange a token twice: once for the first bearer
    /// and once for the forced refresh. [`IngestTransport::insert_batch`]
    /// enforces this bound over the whole operation, so gate waits and token
    /// exchanges spend the same budget rather than extending it.
    fn attempt_budget(&self) -> Duration {
        let attempts = self.config.max_frame_retries.saturating_add(2);
        let backoff = (0..self.config.max_frame_retries)
            .map(retry_delay)
            .fold(Duration::ZERO, Duration::saturating_add);
        self.connection
            .call_timeout()
            .saturating_mul(attempts)
            .saturating_add(backoff)
            .saturating_add(self.connection.auth().exchange_timeout().saturating_mul(2))
    }

    /// Returns the shortest send deadline a caller may put around
    /// [`IngestTransport::insert_batch`] without cancelling this transport.
    ///
    /// The transport resolves every batch within its attempt budget; one more
    /// per-call deadline of slack lets that result, terminal or retained
    /// ambiguity, reach the caller before the caller's own deadline cancels
    /// the transport mid-budget.
    #[must_use]
    pub(crate) fn send_deadline(&self) -> Duration {
        self.attempt_budget()
            .saturating_add(self.connection.call_timeout())
    }

    /// Sends one authenticated ingest attempt and verifies its ACK identity.
    ///
    /// The attempt carries `request_id` when supplied, otherwise a fresh one.
    ///
    /// # Errors
    ///
    /// Returns a terminal attempt error when credentials or metadata cannot be
    /// attached or the ACK names another batch, and the classified gRPC
    /// refusal otherwise.
    async fn send_once(
        &self,
        request: InsertBatchRequest,
        request_id: Option<&RequestId>,
    ) -> Result<(), AttemptError> {
        let expected_batch_id = request.wyrd_batch_id.clone();
        let mut request = Request::new(request);
        self.add_auth_metadata(&mut request, request_id)
            .await
            .map_err(AttemptError::terminal)?;
        // The server owns the configured ingest wire ceiling and refuses a
        // larger frame with its typed payload-too-large error; tonic's default
        // encoding size is unbounded, so the client sends what it was given.
        let mut client = BifrostIngestServiceClient::new(self.connection.channel());
        let response = client
            .insert_batch(request)
            .await
            .map_err(AttemptError::from_status)?
            .into_inner();
        if response.wyrd_batch_id == expected_batch_id {
            Ok(())
        } else {
            Err(AttemptError::terminal(WyrdError::Internal {
                message: "bifrost ACK does not match the submitted batch".to_owned(),
                details: serde_json::json!({
                    "expected_batch_id": hex::encode(&expected_batch_id),
                    "actual_batch_id": hex::encode(&response.wyrd_batch_id),
                }),
            }))
        }
    }

    /// Retries an internally owned frame without copying its payload bytes.
    ///
    /// Transport loss and stable ingest-busy retry within the bounded budget.
    /// An `Unauthenticated` refusal forces one credential refresh through the
    /// shared [`crate::auth::AuthMiddleware`] and resends the same batch once,
    /// so an expired or revoked cached token recovers without a second refresh
    /// owner; a repeated refusal is terminal. Every attempt carries the same
    /// `request_id` and producer trace contexts when supplied.
    ///
    /// # Errors
    ///
    /// Returns [`SinkError::Retryable`] when the attempts end on an ambiguous
    /// or busy refusal, or after any earlier attempt was ambiguous, because
    /// the server may then hold the batch and only a resend of the same
    /// identity can tell. Returns [`SinkError::Terminal`] for a definite
    /// refusal with no earlier ambiguity, including a failed forced refresh.
    async fn send_owned_bytes(
        &self,
        table: &str,
        table_version: TableVersion,
        batch_id: [u8; 16],
        request_id: Option<&RequestId>,
        arrow_ipc: Bytes,
        producer_trace_contexts: &[ProducerTraceContext],
    ) -> Result<(), SinkError> {
        let mut retry_number = 0_u32;
        let mut refreshed = false;
        let mut uncertain = false;
        let settle = |error: WyrdError, retryable: bool| {
            if retryable {
                SinkError::Retryable(error)
            } else {
                SinkError::Terminal(error)
            }
        };
        loop {
            let request = InsertBatchRequest {
                table: table.to_owned(),
                arrow_ipc: arrow_ipc.clone(),
                wyrd_batch_id: Bytes::copy_from_slice(&batch_id),
                producer_trace_contexts: producer_trace_contexts.to_vec(),
                table_version: table_version.get(),
            };
            match self.send_once(request, request_id).await {
                Ok(()) => return Ok(()),
                Err(error) if error.unauthenticated && !refreshed => {
                    refreshed = true;
                    self.connection
                        .auth()
                        .force_refresh()
                        .await
                        .map_err(|error| settle(auth_error_to_wyrd(error), uncertain))?;
                }
                Err(error) if error.retryable && retry_number < self.config.max_frame_retries => {
                    uncertain = true;
                    tokio::time::sleep(retry_delay(retry_number)).await;
                    retry_number = retry_number.saturating_add(1);
                }
                Err(error) => return Err(settle(error.error, error.retryable || uncertain)),
            }
        }
    }

    /// Attaches the bearer token, the middleware's workload root when it has
    /// one, the explicitly selected tenant route key when there is one,
    /// `wyrd-request-id`, and the caller's W3C trace context to one attempt.
    ///
    /// A supplied `request_id` is forwarded unchanged through the shared
    /// [`crate::auth::AuthMiddleware::request_id`]; otherwise one is minted.
    /// The trace context is the shared transport's outbound context, sent as
    /// `traceparent` and, when non-empty, `tracestate` metadata.
    ///
    /// # Errors
    ///
    /// Returns the mapped authentication failure when no bearer is available,
    /// and [`WyrdError::Internal`] when a value cannot be gRPC metadata.
    async fn add_auth_metadata<T>(
        &self,
        request: &mut Request<T>,
        request_id: Option<&RequestId>,
    ) -> Result<(), WyrdError> {
        let bearer = self
            .connection
            .auth()
            .bearer()
            .await
            .map_err(auth_error_to_wyrd)?;
        let access_token = format!("Bearer {}", bearer.expose());
        let access_token =
            MetadataValue::try_from(access_token.as_str()).map_err(|_| WyrdError::Internal {
                message: "bifrost access token cannot be represented as gRPC metadata".to_owned(),
                details: serde_json::json!({}),
            })?;
        request
            .metadata_mut()
            .insert("x-wyrd-access-token", access_token);
        if let Some(uid) = self.connection.auth().workload_uid() {
            let uid = MetadataValue::try_from(uid.as_str()).map_err(|_| WyrdError::Internal {
                message: "bifrost workload UID cannot be represented as gRPC metadata".to_owned(),
                details: serde_json::json!({}),
            })?;
            request
                .metadata_mut()
                .insert(wyrd_spec::auth::WORKLOAD_UID_HEADER, uid);
        }
        if let Some(route) = self.connection.auth().selected_route() {
            let route =
                MetadataValue::try_from(route.as_str()).map_err(|_| WyrdError::Internal {
                    message: "bifrost tenant route key cannot be represented as gRPC metadata"
                        .to_owned(),
                    details: serde_json::json!({}),
                })?;
            request
                .metadata_mut()
                .insert(wyrd_spec::auth::TENANT_ROUTE_HEADER, route);
        }
        if let Some(environment) = self.connection.auth().deployment_environment() {
            let environment =
                MetadataValue::try_from(environment).map_err(|_| WyrdError::Internal {
                    message:
                        "bifrost deployment environment cannot be represented as gRPC metadata"
                            .to_owned(),
                    details: serde_json::json!({}),
                })?;
            request
                .metadata_mut()
                .insert(wyrd_spec::auth::DEPLOYMENT_ENVIRONMENT_HEADER, environment);
        }

        let request_id = self
            .connection
            .auth()
            .request_id(request_id.map(RequestId::as_str));
        let request_id =
            MetadataValue::try_from(request_id.as_str()).map_err(|_| WyrdError::Internal {
                message: "bifrost request ID cannot be represented as gRPC metadata".to_owned(),
                details: serde_json::json!({}),
            })?;
        request.metadata_mut().insert("wyrd-request-id", request_id);
        for (name, value) in crate::transport::trace::headers() {
            let value =
                MetadataValue::try_from(value.as_str()).map_err(|_| WyrdError::Internal {
                    message: "trace context cannot be represented as gRPC metadata".to_owned(),
                    details: serde_json::json!({}),
                })?;
            request.metadata_mut().insert(name, value);
        }
        Ok(())
    }
}

#[async_trait]
impl IngestTransport<ClientByteGuard> for BifrostGrpcTransport {
    /// Borrows a sealed owner and shares its frame with gRPC without copying.
    ///
    /// The queue's `Arc<Vec<u8>>` shell becomes an owned [`Bytes`] transport
    /// frame through `Bytes::from_owner` without copying. The queue keeps its
    /// guard and stable UUIDv7 while this cancellable borrowed attempt runs.
    ///
    /// # Errors
    ///
    /// Returns [`SinkError::Terminal`] for frame validation and every definite
    /// server refusal. Returns [`SinkError::Retryable`] with the last ambiguous
    /// unavailability or stable `WYRD_VALA_429_INGEST_BUSY` once this
    /// transport's bounded retry budget is exhausted with the same UUID and
    /// bytes, and when the whole operation, including authentication waits
    /// and refresh, outlives that budget: the outcome is then unknown, so the
    /// queue retains the batch and resends the same identity later rather
    /// than counting a possibly durable batch as lost. Cancellation before an
    /// ACK likewise leaves the queue's borrowed UUID, bytes, and permit intact
    /// for retry resolution.
    async fn insert_batch(
        &self,
        batch: &SealedBatch<ClientByteGuard>,
    ) -> Result<DurableBatchAck, SinkError> {
        if let Err(error) =
            validate_table(&batch.table).and_then(|()| validate_batch_id(batch.batch_id))
        {
            return Err(SinkError::Terminal(error));
        }
        let bytes = Bytes::from_owner(batch.frame.shared_bytes());
        let producers: Vec<_> = batch
            .producer_traces
            .iter()
            .filter_map(|trace| producer_trace_context(trace.context()))
            .collect();
        let send = self.send_owned_bytes(
            &batch.table,
            batch.table_version,
            batch.batch_id,
            batch.request_id.as_ref(),
            bytes,
            &producers,
        );
        tokio::time::timeout(self.attempt_budget(), send)
            .await
            .unwrap_or_else(|_| {
                Err(SinkError::Retryable(transport_unavailable(
                    "attempt budget exhausted before ACK",
                )))
            })
            .map(|()| DurableBatchAck {
                batch_id: batch.batch_id,
                rows: batch.rows,
            })
    }
}

#[derive(Debug)]
struct AttemptError {
    /// Typed stable error returned to the caller when retries stop.
    error: WyrdError,
    /// Whether this attempt is ambiguous or carries stable ingest-busy identity.
    retryable: bool,
    /// Whether the server refused the attempt's credential, which earns one
    /// forced refresh before the refusal becomes terminal.
    unauthenticated: bool,
}

impl AttemptError {
    /// Wraps a failure that must settle without another transport attempt.
    fn terminal(error: WyrdError) -> Self {
        Self {
            error,
            retryable: false,
            unauthenticated: false,
        }
    }

    /// Classifies a gRPC failure by stable reason before considering transport loss.
    fn from_status(status: Status) -> Self {
        let stable = from_grpc_status(&status);
        if stable.code() == "WYRD_VALA_429_INGEST_BUSY" {
            Self {
                error: stable,
                retryable: true,
                unauthenticated: false,
            }
        } else if retryable_status(&status) {
            Self {
                error: transport_unavailable("unary ingest transport failed before ACK"),
                retryable: true,
                unauthenticated: false,
            }
        } else {
            Self {
                unauthenticated: status.code() == Code::Unauthenticated,
                ..Self::terminal(stable)
            }
        }
    }
}

/// Refuses a batch that names no table before it reaches the transport.
///
/// Frame size is deliberately not checked here: the ingest wire ceiling is an
/// operator-configured server setting, and the server refuses a larger frame
/// with its typed payload-too-large error.
///
/// # Errors
///
/// Returns [`WyrdError::Validation`] when `table` is empty.
fn validate_table(table: &str) -> Result<(), WyrdError> {
    if table.is_empty() {
        return Err(WyrdError::Validation {
            message: "bifrost batch table must not be empty".to_owned(),
            details: serde_json::json!({ "field": "table" }),
        });
    }
    Ok(())
}

/// Refuses a queue-owned frame identity that is not a `UUIDv7`.
///
/// The identity is supplied by the producer that sealed the frame, so the
/// transport verifies it rather than trusting the queue's caller.
///
/// # Errors
///
/// Returns [`WyrdError::Validation`] when `batch_id` is not a `UUIDv7`.
fn validate_batch_id(batch_id: [u8; 16]) -> Result<(), WyrdError> {
    if Uuid::from_bytes(batch_id).get_version() != Some(Version::SortRand) {
        return Err(WyrdError::Validation {
            message: "bifrost batch_id must be UUIDv7".to_owned(),
            details: serde_json::json!({ "field": "wyrd_batch_id" }),
        });
    }
    Ok(())
}

/// Returns whether a status represents ambiguous transport loss before ACK.
fn retryable_status(status: &Status) -> bool {
    matches!(
        status.code(),
        Code::Cancelled | Code::DeadlineExceeded | Code::Unavailable | Code::Unknown
    )
}

fn retry_delay(retry_number: u32) -> Duration {
    Duration::from_millis(
        RETRY_BACKOFF_MS
            .get(retry_number as usize)
            .copied()
            .unwrap_or(5_000),
    )
}

fn transport_unavailable(stage: &str) -> WyrdError {
    WyrdError::ServiceUnavailable {
        message: "bifrost ingest transport unavailable before batch ACK".to_owned(),
        details: serde_json::json!({ "stage": stage }),
    }
}

fn auth_error_to_wyrd(error: AuthError) -> WyrdError {
    match error {
        AuthError::Server(error) => error,
        AuthError::Client(error) => {
            tracing::warn!(error = %error, "bifrost gRPC authentication transport unavailable");
            transport_unavailable("authentication")
        }
    }
}

/// Encode one producer's span context as the binary ids the ingest wire
/// carries, or `None` when either hex id does not decode.
fn producer_trace_context(trace: &TraceContext) -> Option<ProducerTraceContext> {
    Some(ProducerTraceContext {
        trace_id: hex::decode(&trace.trace_id).ok()?,
        span_id: hex::decode(&trace.span_id).ok()?,
        trace_flags: u32::from(trace.trace_flags),
        trace_state: trace.trace_state.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wyrd_spec::vala::error::BifrostError;
    use wyrd_tonic::error::wyrd_error_to_status;

    fn refusal(error: BifrostError) -> Status {
        wyrd_error_to_status(WyrdError::from(error), None)
    }

    #[test]
    fn invalid_batch_id_is_rejected_before_transport() {
        let error = validate_batch_id([0; 16]).expect_err("non-v7 ID must fail");
        assert_eq!(error.code(), "WYRD_SPEC_400_VALIDATION");
    }

    #[test]
    fn only_transport_loss_statuses_are_retryable() {
        assert!(retryable_status(&Status::new(Code::Unavailable, "down")));
        assert!(!retryable_status(&Status::new(
            Code::InvalidArgument,
            "bad batch"
        )));
    }

    #[test]
    fn attempt_error_classifies_busy_vs_permanent_capacity_statuses() {
        let busy = refusal(BifrostError::IngestBusy {
            table: "events".to_owned(),
        });
        assert!(AttemptError::from_status(busy).retryable);

        for permanent in [
            BifrostError::PayloadTooLarge { bytes: 2, limit: 1 },
            BifrostError::WalDiskFull,
        ] {
            let status = refusal(permanent);
            assert_eq!(status.code(), Code::ResourceExhausted);
            assert!(!AttemptError::from_status(status).retryable);
        }
    }
}
