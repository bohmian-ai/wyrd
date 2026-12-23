//! Private tonic adapter for server-internal writes submitted by a pod without
//! Scribe: audit decisions, gateway capture, Verifier results, tenant
//! copies of server spans, and storage object inventory facts.
//!
//! Mounted only on the mutually authenticated peer listener of a pod that runs
//! Scribe, so every caller already presented the cluster `wyrd-peer`
//! certificate. That admits a trusted cluster process, not a tenant: the
//! request names its tenant and destination explicitly and carries no token.
//! The service accepts only the audit log, the two capture destinations, and
//! the Verifier result and execution input tables, and the storage object
//! inventory, whose rows carry the subject and actor
//! Scribe stamps, and the reserved system tenant only for audit history and
//! for server diagnostic spans whose every row is inside the closed
//! diagnostic projection, then submits through the same frame the in-process Scribe outbox route
//! uses.

use std::sync::Arc;

use bifrost_oracle::contracts::Scribe;
use bifrost_oracle::gate::IngestError;
use bifrost_oracle::gate::attribution::CardRegistry;
use wyrd_spec::DataTenantId;
use wyrd_spec::request_id::RequestId;
use wyrd_tonic::tonic::{Request, Response, Status};
use wyrd_tonic::wyrd::v1::scribe_capture_peer_service_server::{
    ScribeCapturePeerService, ScribeCapturePeerServiceServer,
};
use wyrd_tonic::wyrd::v1::{IngestCaptureRequest, IngestCaptureResponse};

use wyrd_server_outbox::scribe_outbox::{FramePayload, ScribeBatch, ScribeTable};
use wyrd_server_platform::platform::telemetry::admits_diagnostic_frame;

/// Private gRPC adapter writing peer-submitted capture into this pod's Scribe.
pub struct ScribeCapturePeerGrpc {
    /// This pod's Scribe.
    scribe: Arc<dyn Scribe>,
    /// The tenant registry each frame's Cards are described from; `None`
    /// stamps no shared dimension.
    cards: Option<CardRegistry>,
}

impl ScribeCapturePeerGrpc {
    /// Creates the adapter around this pod's Scribe, describing frames from
    /// `cards` when given.
    #[must_use]
    pub fn new(scribe: Arc<dyn Scribe>, cards: Option<CardRegistry>) -> Self {
        Self { scribe, cards }
    }

    /// Returns the generated service wrapper for peer-router mounting.
    #[must_use]
    pub fn into_server(self) -> ScribeCapturePeerServiceServer<Self> {
        ScribeCapturePeerServiceServer::new(self)
    }

    /// Validates one request into the batch the in-process writer would build.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArgument` for a malformed tenant, batch, or request id,
    /// and `PermissionDenied` for the reserved system tenant outside audit
    /// history and projected server diagnostics, or any table other than the seven
    /// server-internal destinations.
    fn batch(request: IngestCaptureRequest) -> Result<ScribeBatch, Status> {
        let tenant = request
            .tenant_id
            .parse::<DataTenantId>()
            .map_err(|_| Status::invalid_argument("capture tenant_id is not a tenant id"))?;
        let table = ScribeTable::from_fqn(&request.table).ok_or_else(|| {
            Status::permission_denied(format!(
                "the peer writer accepts only the audit, gateway capture, Verifier result and input, and storage object tables, not {}",
                request.table
            ))
        })?;
        if tenant == DataTenantId::SYSTEM_OWNER {
            match table {
                ScribeTable::AuditLog => {}
                ScribeTable::Spans if admits_diagnostic_frame(&request.arrow_ipc) => {}
                ScribeTable::Spans => {
                    return Err(Status::permission_denied(
                        "a system-owner span frame holds a span outside the diagnostic projection",
                    ));
                }
                _ => {
                    return Err(Status::permission_denied(
                        "only audit history and server diagnostics write the reserved system tenant",
                    ));
                }
            }
        }
        let batch_id = request
            .batch_id
            .parse::<uuid::Uuid>()
            .map_err(|_| Status::invalid_argument("capture batch_id is not a UUID"))?;
        let request_id = request
            .request_id
            .parse::<RequestId>()
            .map_err(|_| Status::invalid_argument("capture request_id is invalid"))?;
        Ok(ScribeBatch {
            tenant,
            table,
            batch_id,
            request_id,
            payload: FramePayload::Ipc(request.arrow_ipc),
        })
    }
}

#[wyrd_tonic::tonic::async_trait]
impl ScribeCapturePeerService for ScribeCapturePeerGrpc {
    /// Submits one capture batch to this pod's Scribe and answers on its ACK.
    ///
    /// Scribe refusals cross through Gate's one ingest status mapping, so the
    /// caller sees saturation as `ResourceExhausted` and a closed writer as
    /// `Unavailable`, exactly as public ingest would report them.
    ///
    /// # Errors
    ///
    /// - A malformed frame is refused before any Scribe work: `InvalidArgument`
    ///   for an unparseable tenant, batch, or request id, and `PermissionDenied`
    ///   for a table outside the server-internal destinations or the reserved
    ///   system tenant outside audit history.
    /// - `Unavailable` when the tenant registry cannot describe the frame's
    ///   Cards, so the peer retries rather than writing unstamped rows.
    /// - A Scribe refusal carries Gate's ingest status with its Wyrd error code:
    ///   `ResourceExhausted` for saturation (with `retry-after-ms`), payload
    ///   limits, or a full WAL disk; `Unavailable` for a closed writer;
    ///   `NotFound` for a missing table; `FailedPrecondition` for a schema
    ///   fingerprint mismatch; `InvalidArgument` for an invalid frame or a
    ///   row contract violation;
    ///   `PermissionDenied` for a Card scope refusal; and `Internal` otherwise.
    async fn ingest_capture(
        &self,
        request: Request<IngestCaptureRequest>,
    ) -> Result<Response<IngestCaptureResponse>, Status> {
        let frame = Self::batch(request.into_inner())?
            .into_frame(self.cards.as_ref())
            .await
            .map_err(|_| Status::unavailable("the tenant registry is unavailable"))?;
        self.scribe
            .ingest_frame(frame)
            .await
            .map_err(|error| IngestError::from_scribe(error).into_status())?;
        Ok(Response::new(IngestCaptureResponse {}))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bifrost_oracle::contracts::ScribeError;
    use bytes::Bytes;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::request_id::RequestId;
    use wyrd_tonic::tonic::{Code, Request};
    use wyrd_tonic::wyrd::v1::IngestCaptureRequest;
    use wyrd_tonic::wyrd::v1::scribe_capture_peer_service_server::ScribeCapturePeerService;

    use super::ScribeCapturePeerGrpc;
    use wyrd_server_outbox::recording::RecordingScribe;

    /// A well-formed request for `tenant` naming `table`.
    fn request(tenant: DataTenantId, table: &str) -> IngestCaptureRequest {
        IngestCaptureRequest {
            tenant_id: tenant.to_string(),
            table: table.to_owned(),
            batch_id: uuid::Uuid::now_v7().to_string(),
            request_id: RequestId::now_v7().as_str().to_owned(),
            arrow_ipc: Bytes::new(),
        }
    }

    /// Proves the peer service accepts exactly the audit log (for a tenant or
    /// the system owner), the two capture destinations, and the Verifier
    /// result and execution input tables, and refuses the reserved system tenant elsewhere, every other
    /// table, and malformed ids, all before any Scribe work.
    ///
    /// # Panics
    ///
    /// Panics when a request validates differently.
    #[test]
    fn requests_are_confined_to_tenant_capture_destinations() {
        let tenant = DataTenantId::new_v7();
        for (tenant, table) in [
            (tenant, "bifrost.system.audit_log"),
            (DataTenantId::SYSTEM_OWNER, "bifrost.system.audit_log"),
            (tenant, "bifrost.gateway.calls"),
            (tenant, "bifrost.traces.spans"),
            (tenant, "bifrost.verification.results"),
            (tenant, "bifrost.verification.execution_outputs"),
            (tenant, "bifrost.verification.execution_inputs"),
        ] {
            let batch = ScribeCapturePeerGrpc::batch(request(tenant, table)).expect("accepted");
            assert_eq!((batch.tenant, batch.table.fqn()), (tenant, table));
        }
        let refusals = [
            (
                request(DataTenantId::SYSTEM_OWNER, "bifrost.gateway.calls"),
                Code::PermissionDenied,
            ),
            (
                request(DataTenantId::SYSTEM_OWNER, "bifrost.verification.results"),
                Code::PermissionDenied,
            ),
            (
                request(tenant, "bifrost.drift.observations"),
                Code::PermissionDenied,
            ),
            (request(tenant, "user.events"), Code::PermissionDenied),
            (
                IngestCaptureRequest {
                    tenant_id: "not-a-tenant".to_owned(),
                    ..request(tenant, "bifrost.gateway.calls")
                },
                Code::InvalidArgument,
            ),
            (
                IngestCaptureRequest {
                    batch_id: "not-a-uuid".to_owned(),
                    ..request(tenant, "bifrost.gateway.calls")
                },
                Code::InvalidArgument,
            ),
        ];
        for (refused, code) in refusals {
            let table = refused.table.clone();
            let status = ScribeCapturePeerGrpc::batch(refused).expect_err("refused");
            assert_eq!(status.code(), code, "{table}: {status}");
        }
    }

    /// One canonical span frame of a single safe `request` span, as the
    /// diagnostic projection writes it, after `change`.
    fn diagnostic_frame(
        change: impl FnOnce(&mut wyrd_tonic::otlp::trace::v1::ResourceSpans),
    ) -> Bytes {
        use wyrd_tonic::otlp::common::v1::{AnyValue, InstrumentationScope, KeyValue, any_value};
        use wyrd_tonic::otlp::resource::v1::Resource;
        use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};
        let text = |key: &str, value: &str| KeyValue {
            key: key.to_owned(),
            value: Some(AnyValue {
                value: Some(any_value::Value::StringValue(value.to_owned())),
            }),
        };
        let attributes = vec![
            KeyValue {
                key: "wyrd.diagnostic.projection_version".to_owned(),
                value: Some(AnyValue {
                    value: Some(any_value::Value::IntValue(1)),
                }),
            },
            text("wyrd.diagnostic.subsystem", "http"),
            text("wyrd.diagnostic.outcome", "ok"),
        ];
        let mut spans = ResourceSpans {
            resource: Some(Resource {
                attributes: vec![
                    text("service.name", "wyrd-server"),
                    text("service.version", "0.1.0"),
                    text(
                        "service.instance.id",
                        "0196a1b2-0000-7000-8000-000000000001",
                    ),
                    text("wyrd.server.role", "combined"),
                ],
                ..Resource::default()
            }),
            scope_spans: vec![ScopeSpans {
                scope: Some(InstrumentationScope {
                    name: "wyrd.server.diagnostics".to_owned(),
                    ..InstrumentationScope::default()
                }),
                spans: vec![Span {
                    trace_id: vec![7; 16],
                    span_id: vec![9; 8],
                    name: "request".to_owned(),
                    kind: 2,
                    start_time_unix_nano: 1_700_000_000_000_000_000,
                    end_time_unix_nano: 1_700_000_000_100_000_000,
                    attributes,
                    ..Span::default()
                }],
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        };
        change(&mut spans);
        ipc(&wyrd_server_outbox::scribe_outbox::project_spans(&spans).expect("the span projects"))
    }

    /// `batch` as one Arrow IPC stream.
    fn ipc(batch: &arrow::record_batch::RecordBatch) -> Bytes {
        let mut writer = arrow::ipc::writer::StreamWriter::try_new(Vec::new(), &batch.schema())
            .expect("the stream opens");
        writer.write(batch).expect("the batch writes");
        Bytes::from(writer.into_inner().expect("the stream closes"))
    }

    /// The safe frame with a promoted column past the per-record ceiling,
    /// which only a hand-built peer frame can carry.
    fn oversized() -> Bytes {
        let mut frame = arrow::ipc::reader::StreamReader::try_new(
            std::io::Cursor::new(diagnostic_frame(|_| {})),
            None,
        )
        .expect("the stream opens");
        let batch = frame.next().expect("one batch").expect("the batch reads");
        let (index, _) = batch
            .schema()
            .column_with_name("exception_stacktrace")
            .expect("the canonical column");
        let mut columns = batch.columns().to_vec();
        columns[index] = std::sync::Arc::new(arrow::array::StringArray::from(vec![
            "x".repeat(wyrd_spec::platform_telemetry::RECORD_BYTES),
        ]));
        ipc(
            &arrow::record_batch::RecordBatch::try_new(batch.schema(), columns)
                .expect("the batch builds"),
        )
    }

    /// Proves the system owner's span frames are admitted only when every
    /// row is inside the closed diagnostic projection: customer content in
    /// span, scope or resource metadata, a missing projection marker and a
    /// record over the per-record ceiling are each refused before Scribe.
    ///
    /// # Panics
    ///
    /// Panics when a safe frame is refused or an unsafe or empty one admitted.
    #[test]
    fn system_owner_spans_are_admitted_only_inside_the_projection() {
        use wyrd_tonic::otlp::common::v1::{AnyValue, EntityRef, KeyValue, any_value};
        use wyrd_tonic::otlp::trace::v1::{ResourceSpans, Span};
        type Change = Box<dyn FnOnce(&mut ResourceSpans)>;
        fn span(spans: &mut ResourceSpans) -> &mut Span {
            &mut spans.scope_spans[0].spans[0]
        }
        fn secret() -> KeyValue {
            KeyValue {
                key: "customer.secret".to_owned(),
                value: Some(AnyValue {
                    value: Some(any_value::Value::StringValue(
                        "SELECT secret FROM tenant".to_owned(),
                    )),
                }),
            }
        }
        let owner = DataTenantId::SYSTEM_OWNER;
        let safe = IngestCaptureRequest {
            arrow_ipc: diagnostic_frame(|_| {}),
            ..request(owner, "bifrost.traces.spans")
        };
        let batch = ScribeCapturePeerGrpc::batch(safe).expect("a projected diagnostic is admitted");
        assert_eq!(batch.tenant, owner);
        let changes: Vec<(&str, Change)> = vec![
            (
                "span attribute",
                Box::new(|spans| span(spans).attributes.push(secret())),
            ),
            (
                "error code",
                Box::new(|spans| {
                    span(spans).attributes.push(KeyValue {
                        key: "error.type".to_owned(),
                        value: Some(AnyValue {
                            value: Some(any_value::Value::StringValue("sk-live-secret".to_owned())),
                        }),
                    });
                }),
            ),
            (
                "scope attribute",
                Box::new(|spans| {
                    let scope = spans.scope_spans[0].scope.as_mut().expect("a scope");
                    scope.attributes.push(secret());
                }),
            ),
            (
                "scope name",
                Box::new(|spans| {
                    spans.scope_spans[0].scope.as_mut().expect("a scope").name =
                        "acme.prompts".to_owned();
                }),
            ),
            (
                "scope version",
                Box::new(|spans| {
                    spans.scope_spans[0]
                        .scope
                        .as_mut()
                        .expect("a scope")
                        .version = "customer text".to_owned();
                }),
            ),
            (
                "scope schema url",
                Box::new(|spans| {
                    spans.scope_spans[0].schema_url = "https://acme.example/secret".to_owned();
                }),
            ),
            (
                "resource schema url",
                Box::new(|spans| spans.schema_url = "https://acme.example/secret".to_owned()),
            ),
            (
                "resource entity",
                Box::new(|spans| {
                    spans
                        .resource
                        .as_mut()
                        .expect("a resource")
                        .entity_refs
                        .push(EntityRef {
                            r#type: "acme.customer".to_owned(),
                            ..EntityRef::default()
                        });
                }),
            ),
            (
                "projection marker",
                Box::new(|spans| {
                    span(spans)
                        .attributes
                        .retain(|kv| kv.key != "wyrd.diagnostic.projection_version");
                }),
            ),
        ];
        let mut frames: Vec<(&str, Bytes)> = changes
            .into_iter()
            .map(|(what, change)| (what, diagnostic_frame(change)))
            .collect();
        frames.push(("record size", oversized()));
        frames.push(("empty frame", Bytes::new()));
        for (what, frame) in frames {
            let status = ScribeCapturePeerGrpc::batch(IngestCaptureRequest {
                arrow_ipc: frame,
                ..request(owner, "bifrost.traces.spans")
            })
            .expect_err(what);
            assert_eq!(status.code(), Code::PermissionDenied, "{what}: {status}");
        }
    }

    /// Proves a Scribe refusal crosses the peer plane through Gate's ingest
    /// status mapping, so saturation reaches the writer as retryable.
    ///
    /// # Panics
    ///
    /// Panics when the refusal maps to another status.
    #[tokio::test]
    async fn scribe_saturation_answers_resource_exhausted() {
        let scribe = Arc::new(RecordingScribe::default());
        scribe.refuse_next(ScribeError::IngestBusy {
            table: "bifrost.gateway.calls".to_owned(),
        });
        let service = ScribeCapturePeerGrpc::new(Arc::clone(&scribe) as _, None);
        let status = service
            .ingest_capture(Request::new(request(
                DataTenantId::new_v7(),
                "bifrost.gateway.calls",
            )))
            .await
            .expect_err("saturated");
        assert_eq!(status.code(), Code::ResourceExhausted, "{status}");
        assert_eq!(scribe.attempts(), 1);
    }
}
