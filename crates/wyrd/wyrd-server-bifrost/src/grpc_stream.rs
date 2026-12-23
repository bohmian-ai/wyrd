//! Shared gRPC query stream framing and error-to-status mapping.
//!
//! Owned here alongside the Oracle peer service so both private peer forwarding
//! and public gRPC query endpoints share one framing and status contract.

use std::pin::Pin;

use bifrost_oracle::oracle::OracleQueryStream;
use futures_util::Stream;
use wyrd_spec::error::WyrdError;
use wyrd_spec::vala::BifrostError;
use wyrd_tonic::tonic::{Response, Status};
use wyrd_tonic::wyrd::v1 as proto;

/// Owned server-streaming gRPC frame transport returned by query services.
pub type QueryGrpcStream =
    Pin<Box<dyn Stream<Item = Result<proto::QueryStreamFrame, Status>> + Send + 'static>>;

/// Owns one Oracle stream through terminal completion or synchronous transport drop.
struct QueryGrpcStreamOwner {
    /// Oracle stream whose admission and renewal guards must be cancelled.
    query: Option<OracleQueryStream>,
}

impl Stream for QueryGrpcStreamOwner {
    type Item = Result<proto::QueryStreamFrame, Status>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let Some(query) = self.query.as_mut() else {
            return std::task::Poll::Ready(None);
        };
        match query.frames.as_mut().poll_next(context) {
            std::task::Poll::Ready(None) => {
                self.query.take();
                std::task::Poll::Ready(None)
            }
            std::task::Poll::Ready(Some(frame)) => std::task::Poll::Ready(Some(
                frame
                    .map(proto::QueryStreamFrame::from)
                    .map_err(WyrdError::from)
                    .map_err(query_status),
            )),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

/// Converts one Oracle logical stream to the canonical gRPC frame transport.
#[must_use]
pub fn query_stream_response(result: OracleQueryStream) -> Response<QueryGrpcStream> {
    let schema_fingerprint = result.schema_fingerprint.clone();
    let deadline_ms = result.deadline_ms;
    let output = QueryGrpcStreamOwner {
        query: Some(result),
    };
    let mut response = Response::new(Box::pin(output) as QueryGrpcStream);
    if let Ok(value) = schema_fingerprint.parse() {
        response
            .metadata_mut()
            .insert("x-wyrd-schema-fingerprint", value);
    }
    if let Ok(value) = deadline_ms.to_string().parse() {
        response
            .metadata_mut()
            .insert("x-wyrd-query-deadline-ms", value);
    }
    response
}

/// Converts a public Wyrd error to its closest tonic status class.
///
/// `retry-after-ms` rides only on retryable overload (429) and readiness (503)
/// classes. An admitted query that exhausted its execution memory is also 503
/// but carries no hint: retrying it unchanged meets the same limit.
#[must_use]
pub fn query_status(error: WyrdError) -> Status {
    let retryable = match error.status() {
        429 => true,
        503 => error.code() != BifrostError::QueryResourcesExhausted.code(),
        _ => false,
    };
    let mut status = wyrd_tonic::error::wyrd_error_to_status(error, None);
    if retryable {
        status.metadata_mut().insert(
            "retry-after-ms",
            wyrd_tonic::tonic::metadata::MetadataValue::from_static("1000"),
        );
    }
    status
}
