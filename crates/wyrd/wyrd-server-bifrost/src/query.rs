//! Already-authorized query execution, stream settlement, profile recording,
//! and shared table-absence/decode helpers.
//!
//! Public query admission (`ScheduledQueryCaller::authenticated`, HTTP/MCP/gRPC
//! query routes, `BoundedQuery`) remains above this crate and drives streams
//! through the one dispatch and settlement path here.

use std::future::Future;
use std::pin::{Pin, pin};
use std::sync::Arc;

use arrow::datatypes::{Field, SchemaRef};
use arrow::record_batch::RecordBatch;
use bifrost_oracle::catalog::{CompactionRegistration, TableRef};
use bifrost_oracle::namespaces::BifrostNamespace;
use bifrost_oracle::oracle::{
    AuthorizedQueryContext, OracleQueryStream, QueryIpcDecodeError, QueryIpcDecoder,
    QueryProfileRecorder,
};
use futures_util::StreamExt as _;
use tokio_util::sync::CancellationToken;
use wyrd_runtime::{Permission, delegated_attribution};
use wyrd_server_outbox::{ScribeOutbox, ScribeWrite, audit_event_from_fields};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Attribution;
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::vala::api::{
    AuditOutcome, BifrostQueryRequest, QueryStreamFrame, QueryTerminalFrame, QueryTerminalOutcome,
    RegisterTableRequest, RegisterTableResponse,
};
use wyrd_spec::vala::error::BifrostError;
use wyrd_types::spec_to_field;

use crate::oracle::RunningQueryControls;
use crate::state::Bifrost;
#[cfg(any(test, feature = "test-support"))]
use crate::state::QueryStreamFaultController;

/// Stable error code returned when a Bifrost table has not yet been created for
/// a tenant.
pub const TABLE_NOT_FOUND: &str = "WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND";

/// Quote `value` as a SQL single-quoted string literal (`'...'` with interior
/// single quotes doubled).
#[must_use]
pub fn sql_quote_text(value: &str) -> String {
    datafusion::sql::sqlparser::ast::Value::SingleQuotedString(value.to_owned()).to_string()
}

/// Resolve a wire namespace string (e.g. `"bifrost.datasets"`) to its engine
/// [`BifrostNamespace`].
///
/// # Errors
/// Returns [`WyrdError::Validation`] for an unknown namespace.
pub fn namespace_from_wire(namespace: &str) -> Result<BifrostNamespace, WyrdError> {
    BifrostNamespace::from_wire(namespace).ok_or_else(|| WyrdError::Validation {
        message: format!("unknown Bifrost namespace: {namespace}"),
        details: serde_json::json!({ "namespace": namespace }),
    })
}

/// Register an already-authorized caller-owned dataset table in `bifrost`'s
/// Redux catalog.
///
/// Callers must evaluate and audit `bifrost_table:write` before invoking this
/// function.
///
/// # Errors
/// Returns a validation error for a non-dataset namespace,
/// [`BifrostError::UnsupportedType`] for unsupported field types,
/// [`BifrostError::ScribeRoleUnavailable`] when this process carries no
/// catalog, or the mapped catalog error.
pub async fn register_dataset_table(
    bifrost: &Bifrost,
    tenant_id: DataTenantId,
    attribution: Attribution,
    body: RegisterTableRequest,
) -> Result<RegisterTableResponse, WyrdError> {
    let fqn_for_audit = format!("{}.{}", body.namespace, body.name);
    let ns = namespace_from_wire(&body.namespace)?;
    if ns != BifrostNamespace::Datasets {
        return Err(WyrdError::Validation {
            message: "only bifrost.datasets registrations are caller-owned".to_owned(),
            details: serde_json::json!({ "table": fqn_for_audit }),
        });
    }
    wyrd_types::schema::check_supported(&body.fields)?;
    let user_fields: Vec<Field> = body
        .fields
        .iter()
        .map(|spec| spec_to_field(spec, true))
        .collect();
    let table = TableRef::new(ns, body.name);
    let catalog = bifrost
        .catalog()
        .ok_or(BifrostError::ScribeRoleUnavailable)?;
    catalog
        .register_dataset(
            tenant_id,
            attribution,
            table,
            user_fields,
            body.physical_layout,
            CompactionRegistration {
                target_file_size_bytes: body.compaction_target_file_size_bytes,
                compaction_type: body.compaction_type.map(Into::into),
            },
        )
        .await
        .map_err(|error| error.into_public().into())
}

/// Maps an Arrow IPC decode failure from Oracle's stream into a typed server
/// [`WyrdError::Internal`] error.
#[must_use]
pub fn arrow_decode_error(error: QueryIpcDecodeError) -> WyrdError {
    WyrdError::Internal {
        message: "failed to decode Oracle Arrow batch".to_owned(),
        details: serde_json::json!({ "detail": error.to_string() }),
    }
}

/// Rebuilds the catalog error a failed query terminal carries.
#[must_use]
pub fn terminal_error(problem: Option<&WyrdProblem>) -> WyrdError {
    problem.map_or_else(
        || BifrostError::QueryExecutionFailed.into(),
        wyrd_client::error::from_problem,
    )
}

/// The history recorder Oracle finishes every requested profile through:
/// stages the compact document on the process Scribe outbox for the query's
/// tenant and returns immediately so recording never delays or fails a query.
#[must_use]
pub fn query_profile_recorder(outbox: Arc<ScribeOutbox>) -> QueryProfileRecorder {
    Arc::new(move |tenant, attribution, profile| {
        let row = bifrost_oracle::tables::audit::stage_query_profile(
            profile,
            attribution,
            chrono::Utc::now(),
        )
        .inspect_err(|error| {
            tracing::error!(%error, request_id = %profile.request_id, "an executed query profile cannot be staged");
        })
        .ok();
        outbox.stage(tenant, ScribeWrite::QueryProfile(row));
    })
}

/// One settled query execution's result.
#[derive(Debug)]
pub struct ScheduledQueryOutcome {
    /// Rows the caller decoded before the terminal frame.
    pub rows: u64,
    /// The result's Arrow schema, which an empty result still carries.
    pub schema: SchemaRef,
    /// The server's own terminal, carrying the path it selected.
    pub terminal: QueryTerminalFrame,
}

/// Dispatches an already-authorized SQL query through [`Bifrost::query_sql`]
/// and stages one audited denial decision on the process Scribe outbox when
/// Oracle refuses an ungranted table with [`BifrostError::QueryForbidden`].
///
/// Both [`AuthorizedQueryRunner`] and public admitted query dispatch share
/// this single entry so every Oracle object denial records the exact typed
/// [`Permission::bifrost_query_read()`] identity (`bifrost_query:read`),
/// tenant, request spine, delegation chain, and executor attribution without
/// awaiting audit retention or exposing SQL, table identity, or credentials.
///
/// # Errors
/// Returns Oracle role unavailability or the stable pre-stream Oracle query
/// error (staging one denied audit row first on `QueryForbidden`).
pub async fn dispatch_authorized_query(
    bifrost: &Bifrost,
    context: &AuthorizedQueryContext,
    request: BifrostQueryRequest,
) -> Result<OracleQueryStream, WyrdError> {
    match bifrost.query_sql(context.clone(), request).await {
        Ok(stream) => Ok(stream),
        Err(denial @ BifrostError::QueryForbidden) => {
            Err(stage_object_denial(bifrost, context, denial.into()))
        }
        Err(error) => Err(error.into()),
    }
}

/// Stages Oracle's object denial on the process Scribe outbox using the
/// authorized context's explicit attribution fields and returns `denial`
/// unchanged.
fn stage_object_denial(
    bifrost: &Bifrost,
    context: &AuthorizedQueryContext,
    denial: WyrdError,
) -> WyrdError {
    let verified = delegated_attribution(&context.principal, &context.delegation_chain);
    let attribution = context
        .executed_by
        .map_or(verified, |actor| verified.executed_by(actor));
    let permission = Permission::bifrost_query_read().to_string();
    let event = audit_event_from_fields(
        context.request_id.clone(),
        attribution,
        context.principal.kind.tag(),
        context.principal.credential_id,
        &context.delegation_chain,
        "vala.query.sync",
        "vala.query",
        &permission,
        AuditOutcome::Denied,
    );
    bifrost.scribe_outbox().stage(context.data_tenant_id, event);
    denial
}

/// Executes and settles an already-authorized query statement against
/// [`Bifrost`] without requiring server auth or HTTP owners.
#[derive(Clone)]
pub struct AuthorizedQueryRunner {
    /// Shared Bifrost runtime owning Gate, Oracle, controls, and outbox.
    bifrost: Arc<Bifrost>,
    /// Context the caller already authorized once.
    context: AuthorizedQueryContext,
    /// Token whose cancellation settles the stream before its own deadline.
    cancellation: CancellationToken,
}

impl AuthorizedQueryRunner {
    /// Binds an already-authorized context and cancellation token to `bifrost`.
    #[must_use]
    pub fn new(
        bifrost: Arc<Bifrost>,
        context: AuthorizedQueryContext,
        cancellation: CancellationToken,
    ) -> Self {
        Self {
            bifrost,
            context,
            cancellation,
        }
    }

    /// Runs and settles one statement, discarding batch payloads.
    ///
    /// # Errors
    /// Returns role-unavailable, object-denial (audited first), decode, or
    /// terminal errors.
    pub async fn run(
        &self,
        request: BifrostQueryRequest,
    ) -> Result<ScheduledQueryOutcome, WyrdError> {
        self.run_with(request, |_| Ok(())).await
    }

    /// Runs and settles one statement, passing each decoded batch to `on_batch`.
    ///
    /// # Errors
    /// Returns role-unavailable, object-denial (audited first), decode,
    /// terminal, or `on_batch` errors.
    pub async fn run_with<F>(
        &self,
        request: BifrostQueryRequest,
        mut on_batch: F,
    ) -> Result<ScheduledQueryOutcome, WyrdError>
    where
        F: FnMut(RecordBatch) -> Result<(), WyrdError>,
    {
        let on_batch = |batch| std::future::ready(on_batch(batch));
        self.run_paced(request, |_| Ok(()), on_batch).await
    }

    /// Runs and settles one statement as [`Self::run_with`] does, taking the
    /// next frame of the stream only once `on_batch` has resolved, so a slow
    /// consumer holds one batch rather than the result.
    ///
    /// `on_frame` is told the encoded length of each batch before it is
    /// decoded, so a consumer bounding its memory can refuse the copy.
    ///
    /// # Errors
    /// As [`Self::run_with`], or the refusal of `on_frame`; the deadline and
    /// cancellation also end a wait on `on_batch`.
    pub async fn run_paced<F>(
        &self,
        request: BifrostQueryRequest,
        on_frame: impl FnMut(usize) -> Result<(), WyrdError>,
        on_batch: impl FnMut(RecordBatch) -> F,
    ) -> Result<ScheduledQueryOutcome, WyrdError>
    where
        F: Future<Output = Result<(), WyrdError>>,
    {
        let requested_deadline_ms = request.deadline_ms;
        let open = pin!(dispatch_authorized_query(
            &self.bifrost,
            &self.context,
            request
        ));
        self.open_and_settle(requested_deadline_ms, open, on_frame, on_batch)
            .await
    }

    /// Opens an already-pinned query future under this runner's cancellation
    /// and deadline controls, then settles the returned stream to a validated
    /// terminal frame followed by clean EOF.
    ///
    /// Shared by [`Self::run_paced`] and authenticated scheduled callers so
    /// every scheduled execution uses one cancellable-open, fault-injection,
    /// decode, and settlement sequence.
    ///
    /// # Errors
    /// Returns `RunningQueryControlUnavailable` when this process carries no
    /// query controls, any error from `open`, stream decode/protocol/terminal
    /// errors, or any error returned by `on_frame` or `on_batch`.
    pub async fn open_and_settle<F, B, P>(
        &self,
        requested_deadline_ms: Option<i64>,
        open: Pin<&mut F>,
        on_frame: impl FnMut(usize) -> Result<(), WyrdError>,
        on_batch: B,
    ) -> Result<ScheduledQueryOutcome, WyrdError>
    where
        F: Future<Output = Result<OracleQueryStream, WyrdError>>,
        B: FnMut(RecordBatch) -> P,
        P: Future<Output = Result<(), WyrdError>>,
    {
        let controls = self
            .bifrost
            .query_controls()
            .ok_or(BifrostError::RunningQueryControlUnavailable)?;
        let stream = controls
            .open_cancellable(
                open,
                self.context.data_tenant_id,
                &self.context.request_id,
                requested_deadline_ms,
                &self.cancellation,
            )
            .await?;
        settle_query_stream(
            controls,
            &self.context,
            stream,
            &self.cancellation,
            #[cfg(any(test, feature = "test-support"))]
            self.bifrost.query_stream_fault(),
            on_frame,
            on_batch,
        )
        .await
    }
}

/// Settles an already-opened [`OracleQueryStream`] to a validated terminal
/// frame followed by clean EOF, cancelling and settling at `controls` on any
/// error, deadline expiry, or token cancellation.
///
/// # Errors
/// Returns stream decode, terminal failure, protocol, `on_frame` or
/// `on_batch` errors.
async fn settle_query_stream<F, P>(
    controls: &RunningQueryControls,
    context: &AuthorizedQueryContext,
    mut stream: OracleQueryStream,
    cancellation: &CancellationToken,
    #[cfg(any(test, feature = "test-support"))] query_stream_fault: &QueryStreamFaultController,
    mut on_frame: impl FnMut(usize) -> Result<(), WyrdError>,
    mut on_batch: F,
) -> Result<ScheduledQueryOutcome, WyrdError>
where
    F: FnMut(RecordBatch) -> P,
    P: Future<Output = Result<(), WyrdError>>,
{
    #[cfg(any(test, feature = "test-support"))]
    if let Some(stall) = query_stream_fault.apply(&mut stream) {
        stall.mark_entered();
        cancellation.cancelled().await;
    }
    let deadline = deadline_instant(stream.deadline_ms);
    let mut terminal = None;
    match consume_to_terminal(
        &mut stream.frames,
        deadline,
        cancellation,
        &mut terminal,
        &mut on_frame,
        &mut on_batch,
    )
    .await
    {
        Ok(outcome) => Ok(outcome),
        Err(error) => {
            controls
                .cancel_and_settle(
                    context.data_tenant_id,
                    context.request_id.clone(),
                    stream,
                    terminal,
                )
                .await?;
            Err(error)
        }
    }
}

/// Consumes one dispatched stream to a valid terminal followed by clean EOF,
/// passing each batch's encoded length to `on_frame` before decoding it and
/// dropping its encoded bytes before `on_batch` is awaited.
///
/// # Errors
/// Returns the mapped terminal error, protocol failure, Arrow decode error,
/// `on_frame` or `on_batch` error, or `QueryStreamIncomplete` on early
/// EOF/deadline/cancel.
async fn consume_to_terminal<S, F, P>(
    frames: &mut S,
    deadline: tokio::time::Instant,
    cancellation: &CancellationToken,
    observed: &mut Option<QueryTerminalFrame>,
    on_frame: &mut impl FnMut(usize) -> Result<(), WyrdError>,
    on_batch: &mut F,
) -> Result<ScheduledQueryOutcome, WyrdError>
where
    S: futures_util::Stream<Item = Result<QueryStreamFrame, BifrostError>> + Unpin,
    F: FnMut(RecordBatch) -> P,
    P: Future<Output = Result<(), WyrdError>>,
{
    let mut decoder = QueryIpcDecoder::new();
    let mut rows = 0_u64;
    let mut accepted: Option<SchemaRef> = None;
    let mut settled: Option<ScheduledQueryOutcome> = None;
    loop {
        let frame = tokio::select! {
            biased;
            () = cancellation.cancelled() => {
                return Err(BifrostError::QueryStreamIncomplete.into());
            }
            () = tokio::time::sleep_until(deadline) => {
                return Err(BifrostError::QueryStreamIncomplete.into());
            }
            frame = frames.next() => frame,
        };
        let Some(frame) = frame else {
            return settled.ok_or_else(|| BifrostError::QueryStreamIncomplete.into());
        };
        let frame = frame.map_err(|error| {
            *observed = None;
            WyrdError::from(error)
        })?;
        if settled.is_some() {
            *observed = None;
            return Err(BifrostError::QueryStreamProtocol.into());
        }
        match frame {
            QueryStreamFrame::Schema(schema) => {
                accepted = Some(
                    decoder
                        .accept_schema(&schema.arrow_ipc_schema)
                        .map_err(|_| WyrdError::from(BifrostError::QueryExecutionFailed))?,
                );
            }
            QueryStreamFrame::Batch(batch) => {
                on_frame(batch.arrow_ipc_batch.len())?;
                let decoded = decoder
                    .accept_batch(&batch.arrow_ipc_batch)
                    .map_err(|_| WyrdError::from(BifrostError::QueryExecutionFailed))?;
                let decoded_rows = u64::try_from(decoded.num_rows())
                    .map_err(|_| WyrdError::from(BifrostError::QueryStreamProtocol))?;
                rows = rows
                    .checked_add(decoded_rows)
                    .ok_or_else(|| WyrdError::from(BifrostError::QueryStreamProtocol))?;
                drop(batch);
                tokio::select! {
                    biased;
                    () = cancellation.cancelled() => {
                        return Err(BifrostError::QueryStreamIncomplete.into());
                    }
                    () = tokio::time::sleep_until(deadline) => {
                        return Err(BifrostError::QueryStreamIncomplete.into());
                    }
                    taken = on_batch(decoded) => taken?,
                }
            }
            QueryStreamFrame::Terminal(terminal) => {
                terminal
                    .validate()
                    .and_then(|()| terminal.validate_emitted_rows(rows))
                    .map_err(|_| WyrdError::from(BifrostError::QueryStreamProtocol))?;
                if terminal.outcome == QueryTerminalOutcome::Failed {
                    *observed = Some(terminal.clone());
                    return Err(terminal_error(terminal.error.as_deref()));
                }
                decoder
                    .accept_eos(&terminal.arrow_ipc_eos)
                    .map_err(arrow_decode_error)?;
                *observed = Some(terminal.clone());
                let schema = accepted
                    .take()
                    .ok_or_else(|| WyrdError::from(BifrostError::QueryStreamProtocol))?;
                settled = Some(ScheduledQueryOutcome {
                    rows,
                    schema,
                    terminal,
                });
            }
        }
    }
}

/// Converts one absolute epoch-millisecond deadline into a fixed monotonic instant.
fn deadline_instant(deadline_ms: i64) -> tokio::time::Instant {
    let now = std::time::SystemTime::UNIX_EPOCH
        .elapsed()
        .map_or(i64::MAX, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        });
    let remaining = u64::try_from(deadline_ms.saturating_sub(now)).unwrap_or(0);
    tokio::time::Instant::now() + std::time::Duration::from_millis(remaining)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use arrow::array::Int64Array;
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use wyrd_spec::vala::api::{
        DataTypeSpec, FieldSpec, PARQUET_FIELD_ID_KEY, QueryBatchFrame, QuerySchemaFrame,
        QuerySource, QueryStreamFrame, QueryTerminalFrame, QueryTerminalOutcome, SourceCompletion,
        SourceCompletionOutcome,
    };
    use wyrd_types::{field_to_spec, spec_to_field};

    use super::*;

    /// Encodes one split query IPC stream exactly as the Oracle encoder does.
    ///
    /// Returns the schema fragment, one bare fragment per written batch, and the
    /// end-of-stream fragment a successful terminal must carry.
    ///
    /// # Panics
    ///
    /// Panics when the fixture batches cannot be encoded.
    fn split_ipc_stream(batches: &[&[i64]]) -> (Vec<u8>, Vec<Vec<u8>>, Vec<u8>) {
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let mut writer = arrow::ipc::writer::StreamWriter::try_new(Vec::new(), schema.as_ref())
            .expect("schema writer starts");
        let prefix = std::mem::take(writer.get_mut());
        let fragments = batches
            .iter()
            .map(|values| {
                let batch = RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![Arc::new(Int64Array::from(values.to_vec()))],
                )
                .expect("fixture batch is valid");
                writer.write(&batch).expect("fixture batch writes");
                std::mem::take(writer.get_mut())
            })
            .collect();
        writer.finish().expect("fixture writer finishes");
        (prefix, fragments, std::mem::take(writer.get_mut()))
    }

    /// Builds a valid published-only terminal claiming `row_count` rows.
    /// Both persisted source classes are complete, matching the Oracle contract.
    fn success_terminal(row_count: u64, arrow_ipc_eos: Vec<u8>) -> QueryTerminalFrame {
        QueryTerminalFrame {
            outcome: QueryTerminalOutcome::Success,
            query_class: wyrd_spec::vala::api::QueryClass::Interactive,
            row_count,
            warnings: Vec::new(),
            source_completion: vec![
                SourceCompletion {
                    source: QuerySource::Iceberg,
                    outcome: SourceCompletionOutcome::Complete,
                },
                SourceCompletion {
                    source: QuerySource::HotSealed,
                    outcome: SourceCompletionOutcome::Complete,
                },
                SourceCompletion {
                    source: QuerySource::LiveTail,
                    outcome: SourceCompletionOutcome::Complete,
                },
            ],
            error: None,
            arrow_ipc_eos,
            profile: None,
        }
    }

    /// Returns an absolute epoch-millisecond deadline `millis` from now.
    ///
    /// # Panics
    ///
    /// Panics when the test clock predates the Unix epoch.
    fn deadline_in(millis: i64) -> i64 {
        let now = i64::try_from(
            std::time::SystemTime::UNIX_EPOCH
                .elapsed()
                .expect("the test clock is after the epoch")
                .as_millis(),
        )
        .expect("the epoch millisecond fits an i64");
        now + millis
    }

    /// A scheduled outcome requires one valid terminal followed by clean EOF.
    ///
    /// The cases run against the same production consumption helper the public
    /// entry uses, because the property under test is exactly that a scheduled
    /// caller has no weaker acceptance path than any other consumer: a failed
    /// terminal, a row-count mismatch, a malformed end-of-stream, a second
    /// terminal, and any frame after the terminal each return a stable query
    /// error and no outcome.
    ///
    /// # Panics
    /// Panics if malformed completion is accepted, valid completion is lost,
    /// or the canonical refusal differs from the forced failure.
    #[tokio::test]
    async fn scheduled_terminal_requires_clean_eof() {
        let (prefix, fragments, eos) = split_ipc_stream(&[&[1, 2, 3]]);
        let schema_frame = QueryStreamFrame::Schema(QuerySchemaFrame {
            schema_fingerprint: "test".to_owned(),
            arrow_ipc_schema: prefix.clone(),
        });
        let batch_frame = QueryStreamFrame::Batch(QueryBatchFrame {
            arrow_ipc_batch: fragments[0].clone(),
        });
        let head = vec![schema_frame.clone(), batch_frame.clone()];
        let with_head = |mut tail: Vec<QueryStreamFrame>| {
            let mut frames = head.clone();
            frames.append(&mut tail);
            frames
        };

        let failed = QueryTerminalFrame {
            outcome: QueryTerminalOutcome::Failed,
            error: Some(Box::new(
                WyrdError::from(BifrostError::QueryTimeout).problem(),
            )),
            ..success_terminal(3, Vec::new())
        };

        let cases: Vec<(&str, Vec<QueryStreamFrame>, BifrostError)> = vec![
            (
                "a failed terminal is never an outcome",
                with_head(vec![QueryStreamFrame::Terminal(failed)]),
                BifrostError::QueryTimeout,
            ),
            (
                "a terminal claiming rows the stream did not emit is refused",
                with_head(vec![QueryStreamFrame::Terminal(success_terminal(
                    4,
                    eos.clone(),
                ))]),
                BifrostError::QueryStreamProtocol,
            ),
            (
                "a second terminal after a valid one is refused",
                with_head(vec![
                    QueryStreamFrame::Terminal(success_terminal(3, eos.clone())),
                    QueryStreamFrame::Terminal(success_terminal(3, eos.clone())),
                ]),
                BifrostError::QueryStreamProtocol,
            ),
            (
                "a schema after a valid terminal is refused",
                with_head(vec![
                    QueryStreamFrame::Terminal(success_terminal(3, eos.clone())),
                    schema_frame,
                ]),
                BifrostError::QueryStreamProtocol,
            ),
            (
                "a batch after a valid terminal is refused",
                with_head(vec![
                    QueryStreamFrame::Terminal(success_terminal(3, eos.clone())),
                    batch_frame,
                ]),
                BifrostError::QueryStreamProtocol,
            ),
            (
                "a stream that ends before its terminal is incomplete",
                head.clone(),
                BifrostError::QueryStreamIncomplete,
            ),
        ];

        for (label, frames, expected) in cases {
            let mut stream = futures_util::stream::iter(
                frames
                    .into_iter()
                    .map(Ok::<_, BifrostError>)
                    .collect::<Vec<_>>(),
            );
            let error = consume_to_terminal(
                &mut stream,
                deadline_instant(deadline_in(30_000)),
                &CancellationToken::new(),
                &mut None,
                &mut |_| Ok(()),
                &mut |_| std::future::ready(Ok(())),
            )
            .await
            .expect_err(label);
            assert_eq!(
                error.code(),
                WyrdError::from(expected).code(),
                "{label}: {error:?}"
            );
        }

        // A malformed end-of-stream is refused through the service Arrow
        // projection rather than becoming a result.
        let mut stream = futures_util::stream::iter(
            with_head(vec![QueryStreamFrame::Terminal(success_terminal(
                3,
                vec![0xff, 0xff, 0xff, 0xff],
            ))])
            .into_iter()
            .map(Ok::<_, BifrostError>)
            .collect::<Vec<_>>(),
        );
        let error = consume_to_terminal(
            &mut stream,
            deadline_instant(deadline_in(30_000)),
            &CancellationToken::new(),
            &mut None,
            &mut |_| Ok(()),
            &mut |_| std::future::ready(Ok(())),
        )
        .await
        .expect_err("a malformed end-of-stream is refused");
        assert!(
            matches!(error, WyrdError::Internal { .. }),
            "a malformed end-of-stream keeps the service Arrow projection: {error:?}"
        );

        // A valid terminal followed by clean EOF is the only success.
        let mut stream = futures_util::stream::iter(
            with_head(vec![QueryStreamFrame::Terminal(success_terminal(3, eos))])
                .into_iter()
                .map(Ok::<_, BifrostError>)
                .collect::<Vec<_>>(),
        );
        let outcome = consume_to_terminal(
            &mut stream,
            deadline_instant(deadline_in(30_000)),
            &CancellationToken::new(),
            &mut None,
            &mut |_| Ok(()),
            &mut |_| std::future::ready(Ok(())),
        )
        .await
        .expect("a valid terminal followed by clean EOF settles");
        assert_eq!(outcome.rows, 3);
        assert_eq!(outcome.terminal.outcome, QueryTerminalOutcome::Success);

        // An elapsed deadline never waits and never invents an outcome.
        let mut stream = futures_util::stream::iter(Vec::<Result<_, BifrostError>>::new());
        let error = consume_to_terminal(
            &mut stream,
            deadline_instant(deadline_in(-1)),
            &CancellationToken::new(),
            &mut None,
            &mut |_| Ok(()),
            &mut |_| std::future::ready(Ok(())),
        )
        .await
        .expect_err("an elapsed deadline is incomplete");
        assert_eq!(
            error.code(),
            WyrdError::from(BifrostError::QueryStreamIncomplete).code()
        );
    }

    /// A consumer refuses a batch by its encoded length before it is decoded.
    ///
    /// The batch is not Arrow, so decoding it first would end the stream with
    /// another error.
    ///
    /// # Panics
    /// Panics if the batch is decoded or handed over, or the length differs.
    #[tokio::test]
    async fn a_batch_is_refused_by_its_length_before_it_is_decoded() {
        let (prefix, ..) = split_ipc_stream(&[&[1]]);
        let frames = [
            QueryStreamFrame::Schema(QuerySchemaFrame {
                schema_fingerprint: "test".to_owned(),
                arrow_ipc_schema: prefix,
            }),
            QueryStreamFrame::Batch(QueryBatchFrame {
                arrow_ipc_batch: vec![0xff; 77],
            }),
        ];
        let mut lengths = Vec::new();
        let error = consume_to_terminal(
            &mut futures_util::stream::iter(frames.map(Ok::<_, BifrostError>)),
            deadline_instant(deadline_in(30_000)),
            &CancellationToken::new(),
            &mut None,
            &mut |length| {
                lengths.push(length);
                Err(BifrostError::QueryTimeout.into())
            },
            &mut |_| -> std::future::Ready<Result<(), WyrdError>> {
                panic!("a refused batch is never handed over")
            },
        )
        .await
        .expect_err("the refusal ends the stream");
        assert_eq!(
            error.code(),
            WyrdError::from(BifrostError::QueryTimeout).code()
        );
        assert_eq!(lengths, [77]);
    }

    /// Decoded batches reach the caller's sink in stream order, a sink refusal
    /// ends consumption with the sink's error and no outcome, and a cancelled
    /// token settles as incomplete even with frames ready.
    ///
    /// # Panics
    /// Panics if a batch is lost, reordered, or retained after refusal, or if
    /// cancellation yields an outcome.
    #[tokio::test]
    async fn scheduled_sink_folds_batches_and_refusal_ends_the_stream() {
        /// Consumes `stream` into `sink` under `cancellation` and a live deadline.
        async fn consume<S, F>(
            mut stream: S,
            cancellation: CancellationToken,
            mut sink: F,
        ) -> Result<ScheduledQueryOutcome, WyrdError>
        where
            S: futures_util::Stream<Item = Result<QueryStreamFrame, BifrostError>> + Unpin,
            F: FnMut(RecordBatch) -> Result<(), WyrdError>,
        {
            consume_to_terminal(
                &mut stream,
                deadline_instant(deadline_in(30_000)),
                &cancellation,
                &mut None,
                &mut |_| Ok(()),
                &mut |batch| std::future::ready(sink(batch)),
            )
            .await
        }
        let (prefix, fragments, eos) = split_ipc_stream(&[&[1, 2], &[3]]);
        let frames = || {
            let mut frames = vec![QueryStreamFrame::Schema(QuerySchemaFrame {
                schema_fingerprint: "test".to_owned(),
                arrow_ipc_schema: prefix.clone(),
            })];
            frames.extend(fragments.iter().map(|fragment| {
                QueryStreamFrame::Batch(QueryBatchFrame {
                    arrow_ipc_batch: fragment.clone(),
                })
            }));
            frames.push(QueryStreamFrame::Terminal(success_terminal(3, eos.clone())));
            futures_util::stream::iter(frames.into_iter().map(Ok::<_, BifrostError>))
        };

        let mut seen = Vec::new();
        let outcome = consume(frames(), CancellationToken::new(), |batch: RecordBatch| {
            let ids = batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("fixture column is Int64");
            seen.extend(ids.values().iter().copied());
            Ok(())
        })
        .await
        .expect("a valid stream settles");
        assert_eq!(outcome.rows, 3);
        assert_eq!(seen, vec![1, 2, 3]);

        let mut calls = 0;
        let error = consume(frames(), CancellationToken::new(), |_| {
            calls += 1;
            Err(BifrostError::QueryStreamProtocol.into())
        })
        .await
        .expect_err("a refused batch ends consumption");
        assert_eq!(calls, 1, "no batch is handed over after a refusal");
        assert_eq!(
            error.code(),
            WyrdError::from(BifrostError::QueryStreamProtocol).code()
        );

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let error = consume(frames(), cancelled, |_| Ok(()))
            .await
            .expect_err("a cancelled caller never settles an outcome");
        assert_eq!(
            error.code(),
            WyrdError::from(BifrostError::QueryStreamIncomplete).code()
        );
    }

    /// Proves a known wire namespace resolves to its engine enum and an unknown
    /// one is a 400 validation error rather than a silent default.
    ///
    /// # Panics
    ///
    /// Panics when `bifrost.bifrost` does not resolve to `BifrostNamespace::Bifrost`,
    /// or `public` resolves or fails with a status other than 400.
    #[test]
    fn bifrost_tables_namespace_parse_rejects_unknown() {
        assert_eq!(
            namespace_from_wire("bifrost.bifrost").expect("known"),
            BifrostNamespace::Bifrost
        );
        let err = namespace_from_wire("public").expect_err("unknown namespace rejected");
        assert_eq!(err.status(), 400);
    }

    /// A nested description keeps every child's identity through Arrow.
    ///
    /// The list child is a full declaration, not a synthesized nullable
    /// `item`, and both it and a struct child carry their stable
    /// `PARQUET:field_id` in each direction. A client that rebuilds an Arrow
    /// schema from a description therefore reproduces the stored physical
    /// schema rather than an approximation of it.
    ///
    /// # Panics
    ///
    /// Panics when the Arrow projection or reverse spec mapping loses any
    /// nested child name, nullability, or `PARQUET:field_id` metadata.
    #[test]
    fn nested_field_description_preserves_identity_and_metadata() {
        let id =
            |value: i32| BTreeMap::from([(PARQUET_FIELD_ID_KEY.to_owned(), value.to_string())]);
        let spec = FieldSpec {
            name: "events".to_owned(),
            data_type: DataTypeSpec::List(Box::new(FieldSpec {
                name: "event".to_owned(),
                data_type: DataTypeSpec::Struct(vec![FieldSpec {
                    name: "attributes".to_owned(),
                    data_type: DataTypeSpec::Binary,
                    nullable: false,
                    metadata: id(20),
                }]),
                nullable: false,
                metadata: id(17),
            })),
            nullable: false,
            metadata: id(16),
        };

        let arrow = spec_to_field(&spec, true);
        assert_eq!(
            arrow.metadata().get(PARQUET_FIELD_ID_KEY),
            Some(&"16".to_owned())
        );
        let DataType::List(element) = arrow.data_type() else {
            panic!("a list declaration must project an Arrow list");
        };
        assert_eq!(element.name(), "event");
        assert!(!element.is_nullable());
        assert_eq!(
            element.metadata().get(PARQUET_FIELD_ID_KEY),
            Some(&"17".to_owned())
        );
        let DataType::Struct(children) = element.data_type() else {
            panic!("the list element must project its declared struct");
        };
        assert_eq!(
            children[0].metadata().get(PARQUET_FIELD_ID_KEY),
            Some(&"20".to_owned())
        );

        assert_eq!(
            field_to_spec(&arrow).expect("the Arrow field maps back to its declaration"),
            spec,
            "every nested name, nullability, and field id survives both directions"
        );
    }
}
