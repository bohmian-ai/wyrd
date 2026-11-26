//! Validated conversions between protobuf and pure Bifrost query contracts.

use wyrd_spec::error::WyrdProblem;
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::api as domain;

use crate::wyrd::v1 as proto;

/// Error returned when a protobuf message violates the logical query contract.
#[derive(Debug, thiserror::Error)]
pub enum QueryConversionError {
    /// A required enum used its protobuf `UNSPECIFIED` value.
    #[error("required protobuf enum `{0}` is unspecified or unknown")]
    RequiredEnum(&'static str),
    /// A required oneof frame was absent.
    #[error("query stream frame is missing its frame payload")]
    MissingFrame,
    /// A batch frame did not include its decoded row count.
    #[error("query batch frame is missing its decoded row count")]
    MissingBatchRowCount,
    /// A non-batch frame incorrectly supplied a batch row count.
    #[error("query non-batch frame supplied a batch row count")]
    UnexpectedBatchRowCount,
    /// Row accumulation overflowed the public terminal counter.
    #[error("query stream row count overflow")]
    RowCountOverflow,
    /// A frame arrived after the required terminal frame.
    #[error("query stream frame arrived after terminal")]
    FrameAfterTerminal,
    /// A schema, batch, or terminal violated the required stream order.
    #[error("query stream frame violates schema/batch/terminal order")]
    InvalidFrameOrder,
    /// Pure contract validation failed.
    #[error("invalid query contract: {0}")]
    Contract(#[from] domain::QueryContractError),
    /// A public request identity did not satisfy the UUIDv7 contract.
    #[error("running query request identity is invalid")]
    RequestId,
    /// A required nested lifecycle message was absent.
    #[error("running query field `{0}` is missing")]
    Missing(&'static str),
    /// A lifecycle timestamp was outside Chrono's supported range.
    #[error("running query timestamp `{0}` is invalid")]
    Timestamp(&'static str),
    /// A terminal's error bytes were not a Wyrd problem document.
    #[error("query terminal error is not a Wyrd problem document")]
    ErrorProblem,
    /// A terminal's profile bytes were not a valid execution profile.
    #[error("query terminal profile is not a valid execution profile")]
    Profile,
}

impl TryFrom<proto::RunningQuerySummary> for domain::RunningQuerySummary {
    type Error = QueryConversionError;

    /// Decodes a SQL-free public running-query summary.
    ///
    /// # Errors
    /// Returns [`QueryConversionError`] for malformed request identities,
    /// unknown enums, missing progress, or invalid timestamps.
    fn try_from(value: proto::RunningQuerySummary) -> Result<Self, Self::Error> {
        Ok(Self {
            request_id: RequestId::parse(&value.request_id)
                .map_err(|_| QueryConversionError::RequestId)?,
            query_class: query_class(value.query_class)?,
            started_at: timestamp(value.started_at_unix_ms, "started_at_unix_ms")?,
            deadline: timestamp(value.deadline_unix_ms, "deadline_unix_ms")?,
            state: running_query_state(value.state)?,
            progress: value
                .progress
                .ok_or(QueryConversionError::Missing("progress"))?
                .into(),
            cancellation_requested: value.cancellation_requested,
        })
    }
}

impl From<domain::RunningQuerySummary> for proto::RunningQuerySummary {
    /// Encodes a SQL-free public running-query summary.
    fn from(value: domain::RunningQuerySummary) -> Self {
        Self {
            request_id: value.request_id.to_string(),
            query_class: match value.query_class {
                domain::QueryClass::Interactive => proto::QueryClass::Interactive as i32,
                domain::QueryClass::Analytical => proto::QueryClass::Analytical as i32,
            },
            started_at_unix_ms: unix_millis(value.started_at),
            deadline_unix_ms: unix_millis(value.deadline),
            state: match value.state {
                domain::RunningQueryLifecycleState::Admitted => {
                    proto::RunningQueryLifecycleState::Admitted as i32
                }
                domain::RunningQueryLifecycleState::Running => {
                    proto::RunningQueryLifecycleState::Running as i32
                }
                domain::RunningQueryLifecycleState::Cancelling => {
                    proto::RunningQueryLifecycleState::Cancelling as i32
                }
            },
            progress: Some(value.progress.into()),
            cancellation_requested: value.cancellation_requested,
        }
    }
}

impl From<domain::RunningQueryProgress> for proto::RunningQueryProgress {
    /// Encodes aggregate progress from the immutable participant cut.
    fn from(value: domain::RunningQueryProgress) -> Self {
        Self {
            completed_participants: value.completed_participants,
            total_participants: value.total_participants,
        }
    }
}

impl From<proto::RunningQueryProgress> for domain::RunningQueryProgress {
    /// Decodes aggregate progress from the immutable participant cut.
    fn from(value: proto::RunningQueryProgress) -> Self {
        Self {
            completed_participants: value.completed_participants,
            total_participants: value.total_participants,
        }
    }
}

impl TryFrom<proto::ListRunningQueriesResponse> for domain::ListRunningQueriesResponse {
    type Error = QueryConversionError;

    /// Decodes all tenant-visible running-query summaries.
    ///
    /// # Errors
    /// Returns [`QueryConversionError`] when any contained summary is invalid.
    fn try_from(value: proto::ListRunningQueriesResponse) -> Result<Self, Self::Error> {
        Ok(Self {
            queries: value
                .queries
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
        })
    }
}

impl From<domain::ListRunningQueriesResponse> for proto::ListRunningQueriesResponse {
    /// Encodes all tenant-visible running-query summaries.
    fn from(value: domain::ListRunningQueriesResponse) -> Self {
        Self {
            queries: value.queries.into_iter().map(Into::into).collect(),
        }
    }
}

impl TryFrom<proto::GetRunningQueryRequest> for domain::GetRunningQueryRequest {
    type Error = QueryConversionError;

    /// Decodes the sole public identifier accepted by a status control.
    ///
    /// # Errors
    /// Returns [`QueryConversionError::RequestId`] for non-UUIDv7 values.
    fn try_from(value: proto::GetRunningQueryRequest) -> Result<Self, Self::Error> {
        Ok(Self {
            request_id: RequestId::parse(&value.request_id)
                .map_err(|_| QueryConversionError::RequestId)?,
        })
    }
}

impl From<domain::GetRunningQueryRequest> for proto::GetRunningQueryRequest {
    /// Encodes the sole public identifier accepted by a status control.
    fn from(value: domain::GetRunningQueryRequest) -> Self {
        Self {
            request_id: value.request_id.to_string(),
        }
    }
}

impl TryFrom<proto::CancelRunningQueryRequest> for domain::CancelRunningQueryRequest {
    type Error = QueryConversionError;

    /// Decodes the sole public identifier accepted by a cancellation control.
    ///
    /// # Errors
    /// Returns [`QueryConversionError::RequestId`] for non-UUIDv7 values.
    fn try_from(value: proto::CancelRunningQueryRequest) -> Result<Self, Self::Error> {
        Ok(Self {
            request_id: RequestId::parse(&value.request_id)
                .map_err(|_| QueryConversionError::RequestId)?,
        })
    }
}

impl From<domain::CancelRunningQueryRequest> for proto::CancelRunningQueryRequest {
    /// Encodes the sole public identifier accepted by a cancellation control.
    fn from(value: domain::CancelRunningQueryRequest) -> Self {
        Self {
            request_id: value.request_id.to_string(),
        }
    }
}

impl TryFrom<proto::CancelRunningQueryResponse> for domain::CancelRunningQueryResponse {
    type Error = QueryConversionError;

    /// Decodes an idempotent cancellation response.
    ///
    /// # Errors
    /// Returns [`QueryConversionError::RequestId`] for non-UUIDv7 values.
    fn try_from(value: proto::CancelRunningQueryResponse) -> Result<Self, Self::Error> {
        Ok(Self {
            request_id: RequestId::parse(&value.request_id)
                .map_err(|_| QueryConversionError::RequestId)?,
            cancellation_started: value.cancellation_started,
        })
    }
}

impl From<domain::CancelRunningQueryResponse> for proto::CancelRunningQueryResponse {
    /// Encodes an idempotent cancellation response.
    fn from(value: domain::CancelRunningQueryResponse) -> Self {
        Self {
            request_id: value.request_id.to_string(),
            cancellation_started: value.cancellation_started,
        }
    }
}

impl TryFrom<proto::BifrostQueryRequest> for domain::BifrostQueryRequest {
    type Error = QueryConversionError;

    /// Validates and converts a public protobuf query request into its pure contract.
    ///
    /// # Errors
    /// Returns [`QueryConversionError`] when an enum is unspecified or the
    /// resulting request violates a query-contract invariant.
    fn try_from(value: proto::BifrostQueryRequest) -> Result<Self, Self::Error> {
        let request = Self {
            sql: value.sql,
            params: value
                .params
                .into_iter()
                .map(domain::QueryParam::try_from)
                .collect::<Result<_, _>>()?,
            // Above-`i64` wire values stay out of range so validation rejects them.
            deadline_ms: value
                .deadline_ms
                .map(|deadline| i64::try_from(deadline).unwrap_or(i64::MAX)),
            profile: value.profile,
            row_limit: value.row_limit,
        };
        request.validate()?;
        Ok(request)
    }
}

impl From<domain::BifrostQueryRequest> for proto::BifrostQueryRequest {
    /// Projects a validated pure query request onto its protobuf wire shape.
    fn from(value: domain::BifrostQueryRequest) -> Self {
        Self {
            sql: value.sql,
            params: value.params.into_iter().map(Into::into).collect(),
            // Negative contract values stay out of range as zero on the unsigned wire.
            deadline_ms: value
                .deadline_ms
                .map(|deadline| u64::try_from(deadline).unwrap_or(0)),
            profile: value.profile,
            row_limit: value.row_limit,
        }
    }
}

impl TryFrom<proto::QueryParam> for domain::QueryParam {
    type Error = QueryConversionError;

    /// Decodes one positional bind value from its protobuf oneof.
    ///
    /// # Errors
    /// Returns [`QueryConversionError::Missing`] when the oneof is unset.
    fn try_from(value: proto::QueryParam) -> Result<Self, Self::Error> {
        use proto::query_param::Value;
        Ok(
            match value
                .value
                .ok_or(QueryConversionError::Missing("params.value"))?
            {
                Value::NullValue(_) => Self::Null,
                Value::BoolValue(value) => Self::Bool(value),
                Value::IntValue(value) => Self::Int(value),
                Value::FloatValue(value) => Self::Float(value),
                Value::StringValue(value) => Self::String(value),
            },
        )
    }
}

impl From<domain::QueryParam> for proto::QueryParam {
    /// Encodes one positional bind value as its protobuf oneof.
    fn from(value: domain::QueryParam) -> Self {
        use proto::query_param::Value;
        Self {
            value: Some(match value {
                domain::QueryParam::Null => Value::NullValue(true),
                domain::QueryParam::Bool(value) => Value::BoolValue(value),
                domain::QueryParam::Int(value) => Value::IntValue(value),
                domain::QueryParam::Float(value) => Value::FloatValue(value),
                domain::QueryParam::String(value) => Value::StringValue(value),
            }),
        }
    }
}

impl From<domain::QueryStreamFrame> for proto::QueryStreamFrame {
    /// Encodes one validated query-stream frame into the corresponding wire oneof.
    fn from(value: domain::QueryStreamFrame) -> Self {
        use proto::query_stream_frame::Frame;
        let frame = match value {
            domain::QueryStreamFrame::Schema(value) => Frame::Schema(proto::QuerySchemaFrame {
                schema_fingerprint: value.schema_fingerprint,
                arrow_ipc_schema: value.arrow_ipc_schema,
            }),
            domain::QueryStreamFrame::Batch(value) => Frame::Batch(proto::QueryBatchFrame {
                arrow_ipc_batch: value.arrow_ipc_batch,
            }),
            domain::QueryStreamFrame::Terminal(value) => {
                Frame::Terminal(proto::QueryTerminalFrame {
                    outcome: match value.outcome {
                        domain::QueryTerminalOutcome::Success => {
                            proto::QueryTerminalOutcome::Success as i32
                        }
                        domain::QueryTerminalOutcome::Degraded => {
                            proto::QueryTerminalOutcome::Degraded as i32
                        }
                        domain::QueryTerminalOutcome::Failed => {
                            proto::QueryTerminalOutcome::Failed as i32
                        }
                    },
                    row_count: value.row_count,
                    warnings: value.warnings.into_iter().map(proto_warning).collect(),
                    source_completion: value
                        .source_completion
                        .into_iter()
                        .map(proto_source_completion)
                        .collect(),
                    // A problem is plain strings, a status, and JSON details,
                    // so serializing it cannot fail.
                    error_problem_json: value
                        .error
                        .and_then(|problem| serde_json::to_vec(&problem).ok())
                        .unwrap_or_default(),
                    arrow_ipc_eos: value.arrow_ipc_eos,
                    // A profile is plain strings and integers, so serializing
                    // it cannot fail.
                    profile_json: value
                        .profile
                        .and_then(|profile| serde_json::to_vec(&profile).ok())
                        .unwrap_or_default(),
                    query_class: match value.query_class {
                        domain::QueryClass::Interactive => proto::QueryClass::Interactive as i32,
                        domain::QueryClass::Analytical => proto::QueryClass::Analytical as i32,
                    },
                })
            }
        };
        Self { frame: Some(frame) }
    }
}

/// Request-scoped converter for one public query response stream.
#[derive(Debug, Default)]
pub struct QueryStreamConverter {
    /// Rows decoded from every accepted batch frame.
    emitted_rows: u64,
    /// Whether the unique initial schema has been accepted.
    schema_seen: bool,
    /// Whether the unique terminal has closed the stream.
    terminal_seen: bool,
}

impl QueryStreamConverter {
    /// Constructs conversion state for one stream that has emitted nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Converts one ordered frame and validates terminal source/row invariants.
    ///
    /// `batch_row_count` is required exactly for batch frames and comes from
    /// the Arrow decoder that already validates the batch payload.
    ///
    /// # Errors
    /// Returns [`QueryConversionError`] for malformed frames, missing or
    /// unexpected batch row counts, overflow, frames after terminal, or a
    /// terminal inconsistent with the admitted request and emitted batches.
    pub fn convert(
        &mut self,
        value: proto::QueryStreamFrame,
        batch_row_count: Option<u64>,
    ) -> Result<domain::QueryStreamFrame, QueryConversionError> {
        if self.terminal_seen {
            return Err(QueryConversionError::FrameAfterTerminal);
        }
        match value.frame.ok_or(QueryConversionError::MissingFrame)? {
            proto::query_stream_frame::Frame::Schema(frame) => {
                reject_batch_rows(batch_row_count)?;
                if self.schema_seen {
                    return Err(QueryConversionError::InvalidFrameOrder);
                }
                self.schema_seen = true;
                Ok(domain::QueryStreamFrame::Schema(domain::QuerySchemaFrame {
                    schema_fingerprint: frame.schema_fingerprint,
                    arrow_ipc_schema: frame.arrow_ipc_schema,
                }))
            }
            proto::query_stream_frame::Frame::Batch(frame) => {
                if !self.schema_seen {
                    return Err(QueryConversionError::InvalidFrameOrder);
                }
                let rows = batch_row_count.ok_or(QueryConversionError::MissingBatchRowCount)?;
                self.emitted_rows = self
                    .emitted_rows
                    .checked_add(rows)
                    .ok_or(QueryConversionError::RowCountOverflow)?;
                Ok(domain::QueryStreamFrame::Batch(domain::QueryBatchFrame {
                    arrow_ipc_batch: frame.arrow_ipc_batch,
                }))
            }
            proto::query_stream_frame::Frame::Terminal(frame) => {
                reject_batch_rows(batch_row_count)?;
                if !self.schema_seen {
                    return Err(QueryConversionError::InvalidFrameOrder);
                }
                let terminal = terminal(frame, self.emitted_rows)?;
                self.terminal_seen = true;
                Ok(domain::QueryStreamFrame::Terminal(terminal))
            }
        }
    }
}

/// Decodes a server-derived query class without accepting protobuf's zero value.
///
/// # Errors
/// Returns [`QueryConversionError::RequiredEnum`] for unknown or unspecified classes.
fn query_class(value: i32) -> Result<domain::QueryClass, QueryConversionError> {
    match proto::QueryClass::try_from(value)
        .map_err(|_| QueryConversionError::RequiredEnum("query_class"))?
    {
        proto::QueryClass::Interactive => Ok(domain::QueryClass::Interactive),
        proto::QueryClass::Analytical => Ok(domain::QueryClass::Analytical),
        proto::QueryClass::Unspecified => Err(QueryConversionError::RequiredEnum("query_class")),
    }
}

/// Decodes a public live lifecycle state without accepting protobuf's zero value.
///
/// # Errors
/// Returns [`QueryConversionError::RequiredEnum`] for unknown or unspecified states.
fn running_query_state(
    value: i32,
) -> Result<domain::RunningQueryLifecycleState, QueryConversionError> {
    match proto::RunningQueryLifecycleState::try_from(value)
        .map_err(|_| QueryConversionError::RequiredEnum("state"))?
    {
        proto::RunningQueryLifecycleState::Admitted => {
            Ok(domain::RunningQueryLifecycleState::Admitted)
        }
        proto::RunningQueryLifecycleState::Running => {
            Ok(domain::RunningQueryLifecycleState::Running)
        }
        proto::RunningQueryLifecycleState::Cancelling => {
            Ok(domain::RunningQueryLifecycleState::Cancelling)
        }
        proto::RunningQueryLifecycleState::Unspecified => {
            Err(QueryConversionError::RequiredEnum("state"))
        }
    }
}

/// Converts a non-negative Unix-millisecond timestamp into UTC.
///
/// # Errors
/// Returns [`QueryConversionError::Timestamp`] when the protobuf value does not
/// fit Chrono's supported timestamp range.
fn timestamp(
    value: u64,
    field: &'static str,
) -> Result<chrono::DateTime<chrono::Utc>, QueryConversionError> {
    let value = i64::try_from(value).map_err(|_| QueryConversionError::Timestamp(field))?;
    chrono::DateTime::from_timestamp_millis(value).ok_or(QueryConversionError::Timestamp(field))
}

/// Converts a UTC timestamp into the non-negative Unix-millisecond wire form.
///
/// # Panics
///
/// Panics when a server-generated public lifecycle timestamp predates the Unix
/// epoch, which is outside this protobuf contract's representable range.
fn unix_millis(value: chrono::DateTime<chrono::Utc>) -> u64 {
    u64::try_from(value.timestamp_millis())
        .expect("invariant: public lifecycle timestamps are after the Unix epoch")
}

/// Rejects row metadata supplied for a non-batch frame.
///
/// # Errors
/// Returns [`QueryConversionError::UnexpectedBatchRowCount`] when present.
fn reject_batch_rows(value: Option<u64>) -> Result<(), QueryConversionError> {
    if value.is_some() {
        Err(QueryConversionError::UnexpectedBatchRowCount)
    } else {
        Ok(())
    }
}

/// Converts a terminal with authoritative request and accumulated-row context.
///
/// # Errors
/// Returns [`QueryConversionError`] for unknown enums, invalid closed terminal
/// combinations, or a row count unequal to preceding decoded batches.
fn terminal(
    value: proto::QueryTerminalFrame,
    emitted_rows: u64,
) -> Result<domain::QueryTerminalFrame, QueryConversionError> {
    let terminal = domain::QueryTerminalFrame {
        outcome: match proto::QueryTerminalOutcome::try_from(value.outcome)
            .map_err(|_| QueryConversionError::RequiredEnum("outcome"))?
        {
            proto::QueryTerminalOutcome::Success => domain::QueryTerminalOutcome::Success,
            proto::QueryTerminalOutcome::Degraded => domain::QueryTerminalOutcome::Degraded,
            proto::QueryTerminalOutcome::Failed => domain::QueryTerminalOutcome::Failed,
            proto::QueryTerminalOutcome::Unspecified => {
                return Err(QueryConversionError::RequiredEnum("outcome"));
            }
        },
        row_count: value.row_count,
        warnings: value
            .warnings
            .into_iter()
            .map(warning)
            .collect::<Result<_, _>>()?,
        source_completion: value
            .source_completion
            .into_iter()
            .map(source_completion)
            .collect::<Result<_, _>>()?,
        error: terminal_error(&value.error_problem_json)?,
        profile: terminal_profile(&value.profile_json)?,
        arrow_ipc_eos: value.arrow_ipc_eos,
        query_class: match proto::QueryClass::try_from(value.query_class)
            .map_err(|_| QueryConversionError::RequiredEnum("query_class"))?
        {
            proto::QueryClass::Interactive => domain::QueryClass::Interactive,
            proto::QueryClass::Analytical => domain::QueryClass::Analytical,
            proto::QueryClass::Unspecified => {
                return Err(QueryConversionError::RequiredEnum("query_class"));
            }
        },
    };
    terminal.validate()?;
    terminal.validate_emitted_rows(emitted_rows)?;
    Ok(terminal)
}

/// Decodes and validates a terminal's optional profile document.
///
/// # Errors
/// Returns [`QueryConversionError::Profile`] when non-empty bytes are not a
/// valid [`QueryExecutionProfile`](wyrd_spec::vala::query_profile::QueryExecutionProfile).
fn terminal_profile(
    bytes: &[u8],
) -> Result<Option<Box<wyrd_spec::vala::query_profile::QueryExecutionProfile>>, QueryConversionError>
{
    if bytes.is_empty() {
        return Ok(None);
    }
    let profile: wyrd_spec::vala::query_profile::QueryExecutionProfile =
        serde_json::from_slice(bytes).map_err(|_| QueryConversionError::Profile)?;
    profile
        .validate()
        .map_err(|_| QueryConversionError::Profile)?;
    Ok(Some(Box::new(profile)))
}

/// Maps one closed domain warning to its protobuf discriminant.
fn proto_warning(value: domain::QueryWarning) -> i32 {
    match value {
        domain::QueryWarning::LiveTailUnavailable => {
            proto::QueryWarning::LiveTailUnavailable as i32
        }
        domain::QueryWarning::StaleCutReplanned => proto::QueryWarning::StaleCutReplanned as i32,
    }
}

/// Maps one closed domain source completion to protobuf.
fn proto_source_completion(value: domain::SourceCompletion) -> proto::SourceCompletion {
    proto::SourceCompletion {
        source: match value.source {
            domain::QuerySource::Iceberg => proto::QuerySource::Iceberg as i32,
            domain::QuerySource::HotSealed => proto::QuerySource::HotSealed as i32,
            domain::QuerySource::LiveTail => proto::QuerySource::LiveTail as i32,
        },
        outcome: match value.outcome {
            domain::SourceCompletionOutcome::Complete => {
                proto::SourceCompletionOutcome::Complete as i32
            }
            domain::SourceCompletionOutcome::Unavailable => {
                proto::SourceCompletionOutcome::Unavailable as i32
            }
        },
    }
}

/// Decodes one required warning discriminant.
///
/// # Errors
/// Returns [`QueryConversionError::RequiredEnum`] for zero or unknown values.
fn warning(value: i32) -> Result<domain::QueryWarning, QueryConversionError> {
    match proto::QueryWarning::try_from(value)
        .map_err(|_| QueryConversionError::RequiredEnum("warning"))?
    {
        proto::QueryWarning::LiveTailUnavailable => Ok(domain::QueryWarning::LiveTailUnavailable),
        proto::QueryWarning::StaleCutReplanned => Ok(domain::QueryWarning::StaleCutReplanned),
        proto::QueryWarning::Unspecified => Err(QueryConversionError::RequiredEnum("warning")),
    }
}

/// Decodes one required source-completion pair.
///
/// # Errors
/// Returns [`QueryConversionError::RequiredEnum`] for zero or unknown fields.
fn source_completion(
    value: proto::SourceCompletion,
) -> Result<domain::SourceCompletion, QueryConversionError> {
    let source = match proto::QuerySource::try_from(value.source)
        .map_err(|_| QueryConversionError::RequiredEnum("source"))?
    {
        proto::QuerySource::Iceberg => domain::QuerySource::Iceberg,
        proto::QuerySource::HotSealed => domain::QuerySource::HotSealed,
        proto::QuerySource::LiveTail => domain::QuerySource::LiveTail,
        proto::QuerySource::Unspecified => {
            return Err(QueryConversionError::RequiredEnum("source"));
        }
    };
    let outcome = match proto::SourceCompletionOutcome::try_from(value.outcome)
        .map_err(|_| QueryConversionError::RequiredEnum("source_outcome"))?
    {
        proto::SourceCompletionOutcome::Complete => domain::SourceCompletionOutcome::Complete,
        proto::SourceCompletionOutcome::Unavailable => domain::SourceCompletionOutcome::Unavailable,
        proto::SourceCompletionOutcome::Unspecified => {
            return Err(QueryConversionError::RequiredEnum("source_outcome"));
        }
    };
    Ok(domain::SourceCompletion { source, outcome })
}

/// Decodes a terminal's problem+json error bytes; empty bytes mean no error.
///
/// # Errors
/// Returns [`QueryConversionError::ErrorProblem`] when non-empty bytes are not
/// a Wyrd problem document.
fn terminal_error(bytes: &[u8]) -> Result<Option<Box<WyrdProblem>>, QueryConversionError> {
    if bytes.is_empty() {
        return Ok(None);
    }
    serde_json::from_slice(bytes)
        .map(|problem| Some(Box::new(problem)))
        .map_err(|_| QueryConversionError::ErrorProblem)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exact `StreamWriter::finish` delta: continuation token, zero length.
    const EOS: [u8; 8] = [0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0];

    /// The terminal's Arrow IPC end-of-stream survives the wire and stays closed.
    ///
    /// Field 7 is new and every other terminal tag is unchanged, so this pins
    /// both halves of the contract: the bytes round-trip through the protobuf
    /// oneof unmodified, and the converter — which is the only decoder Wyrd's
    /// own transports use — refuses a success terminal that omits them and a
    /// failure that supplies them, rather than deferring that to a later
    /// Arrow-level decode.
    #[test]
    fn query_stream_eos_contract() {
        let mut converter = QueryStreamConverter::new();
        prime_schema(&mut converter);
        let domain::QueryStreamFrame::Terminal(decoded) = converter
            .convert(valid_terminal(0), None)
            .expect("a success terminal with its end-of-stream converts")
        else {
            panic!("terminal frame must decode as a terminal");
        };
        assert_eq!(decoded.arrow_ipc_eos, EOS.to_vec());

        // Field numbers are the contract: re-encoding the decoded terminal and
        // decoding it again must reproduce it byte for byte.
        let reencoded =
            proto::QueryStreamFrame::from(domain::QueryStreamFrame::Terminal(decoded.clone()));
        let mut roundtrip = QueryStreamConverter::new();
        prime_schema(&mut roundtrip);
        assert_eq!(
            roundtrip.convert(reencoded, None).expect("round trip"),
            domain::QueryStreamFrame::Terminal(decoded)
        );

        let mut missing = valid_terminal(0);
        if let Some(proto::query_stream_frame::Frame::Terminal(terminal)) = missing.frame.as_mut() {
            terminal.arrow_ipc_eos.clear();
        }
        let mut converter = QueryStreamConverter::new();
        prime_schema(&mut converter);
        assert!(matches!(
            converter.convert(missing, None),
            Err(QueryConversionError::Contract(_))
        ));

        let mut failed_with_eos = valid_terminal(0);
        if let Some(proto::query_stream_frame::Frame::Terminal(terminal)) =
            failed_with_eos.frame.as_mut()
        {
            terminal.outcome = proto::QueryTerminalOutcome::Failed as i32;
            terminal.error_problem_json = execution_failed_problem();
        }
        let mut converter = QueryStreamConverter::new();
        prime_schema(&mut converter);
        assert!(matches!(
            converter.convert(failed_with_eos, None),
            Err(QueryConversionError::Contract(_))
        ));
    }

    /// A failed terminal carries its catalog error's problem unchanged, and
    /// error bytes that are not a problem document are refused.
    #[test]
    fn failed_terminal_problem_round_trips() {
        let problem = wyrd_spec::error::WyrdError::from(
            wyrd_spec::vala::error::BifrostError::VariantInvalidJson {
                field: "parse_json".to_owned(),
                row: 3,
                path: "/a".to_owned(),
            },
        )
        .problem();
        let mut failed = valid_terminal(0);
        if let Some(proto::query_stream_frame::Frame::Terminal(terminal)) = failed.frame.as_mut() {
            terminal.outcome = proto::QueryTerminalOutcome::Failed as i32;
            terminal.arrow_ipc_eos.clear();
            terminal.error_problem_json = serde_json::to_vec(&problem).expect("problem encodes");
        }
        let mut converter = QueryStreamConverter::new();
        prime_schema(&mut converter);
        let domain::QueryStreamFrame::Terminal(decoded) =
            converter.convert(failed.clone(), None).expect("converts")
        else {
            panic!("terminal frame must decode as a terminal");
        };
        assert_eq!(decoded.error, Some(Box::new(problem)));
        let mut roundtrip = QueryStreamConverter::new();
        prime_schema(&mut roundtrip);
        assert_eq!(
            roundtrip
                .convert(
                    proto::QueryStreamFrame::from(domain::QueryStreamFrame::Terminal(
                        decoded.clone()
                    )),
                    None
                )
                .expect("round trip"),
            domain::QueryStreamFrame::Terminal(decoded)
        );

        if let Some(proto::query_stream_frame::Frame::Terminal(terminal)) = failed.frame.as_mut() {
            terminal.error_problem_json = b"not a problem".to_vec();
        }
        let mut converter = QueryStreamConverter::new();
        prime_schema(&mut converter);
        assert!(matches!(
            converter.convert(failed, None),
            Err(QueryConversionError::ErrorProblem)
        ));
    }

    /// Missing frame oneofs are rejected.
    #[test]
    fn missing_stream_frame_is_rejected() {
        let mut converter = QueryStreamConverter::new();
        assert!(matches!(
            converter.convert(proto::QueryStreamFrame { frame: None }, None),
            Err(QueryConversionError::MissingFrame)
        ));
    }

    /// Unspecified nested enums are rejected.
    #[test]
    fn unspecified_terminal_enum_is_rejected() {
        let frame = proto::QueryStreamFrame {
            frame: Some(proto::query_stream_frame::Frame::Terminal(
                proto::QueryTerminalFrame {
                    query_class: proto::QueryClass::Interactive as i32,
                    outcome: 0,
                    row_count: 0,
                    warnings: vec![],
                    source_completion: vec![],
                    error_problem_json: Vec::new(),
                    arrow_ipc_eos: EOS.to_vec(),
                    profile_json: Vec::new(),
                },
            )),
        };
        let mut converter = QueryStreamConverter::new();
        prime_schema(&mut converter);
        assert!(matches!(
            converter.convert(frame, None),
            Err(QueryConversionError::RequiredEnum("outcome"))
        ));
    }

    /// Public requests and frames round-trip their closed wire representation.
    #[test]
    fn public_query_messages_round_trip() {
        let request = domain::BifrostQueryRequest {
            params: vec![
                domain::QueryParam::Null,
                domain::QueryParam::Bool(false),
                domain::QueryParam::Int(-7),
                domain::QueryParam::Float(2.5),
                domain::QueryParam::String("$1".into()),
            ],
            sql: "SELECT 1".into(),
            deadline_ms: Some(100),
            profile: false,
            row_limit: None,
        };
        assert_eq!(
            domain::BifrostQueryRequest::try_from(proto::BifrostQueryRequest::from(
                request.clone()
            ))
            .expect("request round-trips"),
            request
        );
        let frame = domain::QueryStreamFrame::Schema(domain::QuerySchemaFrame {
            schema_fingerprint: "schema-1".into(),
            arrow_ipc_schema: vec![1, 2, 3],
        });
        let mut converter = QueryStreamConverter::new();
        assert_eq!(
            converter
                .convert(proto::QueryStreamFrame::from(frame.clone()), None)
                .expect("frame round-trips"),
            frame
        );
    }

    /// Invalid terminal combinations fail at the protobuf boundary.
    #[test]
    fn invalid_terminal_matrix_is_rejected() {
        let sealed = vec![
            proto::SourceCompletion {
                source: proto::QuerySource::Iceberg as i32,
                outcome: proto::SourceCompletionOutcome::Complete as i32,
            },
            proto::SourceCompletion {
                source: proto::QuerySource::HotSealed as i32,
                outcome: proto::SourceCompletionOutcome::Complete as i32,
            },
            proto::SourceCompletion {
                source: proto::QuerySource::LiveTail as i32,
                outcome: proto::SourceCompletionOutcome::Complete as i32,
            },
        ];
        let mut unavailable_live = sealed.clone();
        unavailable_live[2].outcome = proto::SourceCompletionOutcome::Unavailable as i32;
        for terminal in [
            proto::QueryTerminalFrame {
                query_class: proto::QueryClass::Interactive as i32,
                outcome: proto::QueryTerminalOutcome::Failed as i32,
                row_count: 0,
                warnings: vec![],
                source_completion: sealed.clone(),
                error_problem_json: Vec::new(),
                arrow_ipc_eos: Vec::new(),
                profile_json: Vec::new(),
            },
            proto::QueryTerminalFrame {
                query_class: proto::QueryClass::Interactive as i32,
                outcome: proto::QueryTerminalOutcome::Success as i32,
                row_count: 0,
                warnings: vec![proto::QueryWarning::LiveTailUnavailable as i32],
                source_completion: unavailable_live,
                error_problem_json: Vec::new(),
                arrow_ipc_eos: Vec::new(),
                profile_json: Vec::new(),
            },
            proto::QueryTerminalFrame {
                query_class: proto::QueryClass::Interactive as i32,
                outcome: proto::QueryTerminalOutcome::Success as i32,
                row_count: 0,
                warnings: vec![proto::QueryWarning::LiveTailUnavailable as i32],
                source_completion: sealed.clone(),
                error_problem_json: Vec::new(),
                arrow_ipc_eos: Vec::new(),
                profile_json: Vec::new(),
            },
        ] {
            let frame = proto::QueryStreamFrame {
                frame: Some(proto::query_stream_frame::Frame::Terminal(terminal)),
            };
            let mut converter = QueryStreamConverter::new();
            prime_schema(&mut converter);
            assert!(matches!(
                converter.convert(frame, None),
                Err(QueryConversionError::Contract(_))
            ));
        }
    }

    /// A terminal that omits the live source tier is rejected: every query
    /// reads the same three tiers, so a two-tier terminal is truncated.
    #[test]
    fn terminal_requires_every_source_tier() {
        let mut terminal = valid_terminal(0);
        if let Some(proto::query_stream_frame::Frame::Terminal(frame)) = terminal.frame.as_mut() {
            frame.source_completion.pop();
        }
        let mut converter = QueryStreamConverter::new();
        prime_schema(&mut converter);
        assert!(matches!(
            converter.convert(terminal, None),
            Err(QueryConversionError::Contract(_))
        ));
    }

    /// Terminal row count must equal accumulated decoded batch rows.
    #[test]
    fn terminal_rejects_mismatched_accumulated_rows() {
        let batch = proto::QueryStreamFrame {
            frame: Some(proto::query_stream_frame::Frame::Batch(
                proto::QueryBatchFrame {
                    arrow_ipc_batch: vec![1],
                },
            )),
        };
        let mut converter = QueryStreamConverter::new();
        prime_schema(&mut converter);
        converter.convert(batch, Some(2)).expect("batch converts");
        assert!(matches!(
            converter.convert(valid_terminal(3), None),
            Err(QueryConversionError::Contract(_))
        ));
    }

    /// Builds a valid success terminal naming every source tier.
    fn valid_terminal(row_count: u64) -> proto::QueryStreamFrame {
        let source_completion = vec![
            proto::SourceCompletion {
                source: proto::QuerySource::Iceberg as i32,
                outcome: proto::SourceCompletionOutcome::Complete as i32,
            },
            proto::SourceCompletion {
                source: proto::QuerySource::HotSealed as i32,
                outcome: proto::SourceCompletionOutcome::Complete as i32,
            },
            proto::SourceCompletion {
                source: proto::QuerySource::LiveTail as i32,
                outcome: proto::SourceCompletionOutcome::Complete as i32,
            },
        ];
        proto::QueryStreamFrame {
            frame: Some(proto::query_stream_frame::Frame::Terminal(
                proto::QueryTerminalFrame {
                    query_class: proto::QueryClass::Interactive as i32,
                    outcome: proto::QueryTerminalOutcome::Success as i32,
                    row_count,
                    warnings: vec![],
                    source_completion,
                    error_problem_json: Vec::new(),
                    arrow_ipc_eos: EOS.to_vec(),
                    profile_json: Vec::new(),
                },
            )),
        }
    }

    /// Encodes the generic execution failure a failed fixture terminal carries.
    fn execution_failed_problem() -> Vec<u8> {
        serde_json::to_vec(
            &wyrd_spec::error::WyrdError::from(
                wyrd_spec::vala::error::BifrostError::QueryExecutionFailed,
            )
            .problem(),
        )
        .expect("problem encodes")
    }

    /// Advances one converter through its required initial schema frame.
    fn prime_schema(converter: &mut QueryStreamConverter) {
        converter
            .convert(
                proto::QueryStreamFrame {
                    frame: Some(proto::query_stream_frame::Frame::Schema(
                        proto::QuerySchemaFrame {
                            schema_fingerprint: "schema-1".into(),
                            arrow_ipc_schema: vec![1],
                        },
                    )),
                },
                None,
            )
            .expect("schema converts");
    }

    /// Schema must be first and unique; no frames may follow terminal.
    #[test]
    fn stream_ordering_is_enforced() {
        let batch = || proto::QueryStreamFrame {
            frame: Some(proto::query_stream_frame::Frame::Batch(
                proto::QueryBatchFrame {
                    arrow_ipc_batch: vec![1],
                },
            )),
        };
        let schema = || proto::QueryStreamFrame {
            frame: Some(proto::query_stream_frame::Frame::Schema(
                proto::QuerySchemaFrame {
                    schema_fingerprint: "schema-1".into(),
                    arrow_ipc_schema: vec![1],
                },
            )),
        };
        let mut converter = QueryStreamConverter::new();
        assert!(matches!(
            converter.convert(valid_terminal(0), None),
            Err(QueryConversionError::InvalidFrameOrder)
        ));
        assert!(matches!(
            converter.convert(batch(), Some(1)),
            Err(QueryConversionError::InvalidFrameOrder)
        ));
        converter.convert(schema(), None).expect("first schema");
        assert!(matches!(
            converter.convert(schema(), None),
            Err(QueryConversionError::InvalidFrameOrder)
        ));
        converter
            .convert(valid_terminal(0), None)
            .expect("terminal converts");
        assert!(matches!(
            converter.convert(batch(), Some(1)),
            Err(QueryConversionError::FrameAfterTerminal)
        ));
    }

    /// Public lifecycle summaries and cancellation controls preserve one request ID.
    ///
    /// # Panics
    ///
    /// Panics if the fixed timestamp is invalid, a valid lifecycle value fails its
    /// wire round-trip, or any reconstructed value differs from its source.
    #[test]
    fn running_query_contract_round_trips() {
        let request_id = RequestId::now_v7();
        let started_at = chrono::DateTime::from_timestamp_millis(1_725_000_000_123)
            .expect("fixed running-query timestamp is valid");
        let expected = domain::RunningQuerySummary {
            request_id: request_id.clone(),
            query_class: domain::QueryClass::Interactive,
            started_at,
            deadline: started_at + chrono::Duration::seconds(30),
            state: domain::RunningQueryLifecycleState::Running,
            progress: domain::RunningQueryProgress {
                completed_participants: 1,
                total_participants: 2,
            },
            cancellation_requested: false,
        };
        let actual = domain::RunningQuerySummary::try_from(proto::RunningQuerySummary::from(
            expected.clone(),
        ))
        .expect("valid running-query summary round-trips");
        assert_eq!(actual, expected);
        let list = domain::ListRunningQueriesResponse {
            queries: vec![expected],
        };
        let actual = domain::ListRunningQueriesResponse::try_from(
            proto::ListRunningQueriesResponse::from(list.clone()),
        )
        .expect("valid running-query list round-trips");
        assert_eq!(actual, list);
        let status = domain::GetRunningQueryRequest {
            request_id: request_id.clone(),
        };
        let actual = domain::GetRunningQueryRequest::try_from(proto::GetRunningQueryRequest::from(
            status.clone(),
        ))
        .expect("valid status request round-trips");
        assert_eq!(actual, status);
        let cancellation_request = domain::CancelRunningQueryRequest {
            request_id: request_id.clone(),
        };
        let actual = domain::CancelRunningQueryRequest::try_from(
            proto::CancelRunningQueryRequest::from(cancellation_request.clone()),
        )
        .expect("valid cancellation request round-trips");
        assert_eq!(actual, cancellation_request);
        let cancellation = domain::CancelRunningQueryResponse {
            request_id: request_id.clone(),
            cancellation_started: true,
        };
        let actual = domain::CancelRunningQueryResponse::try_from(
            proto::CancelRunningQueryResponse::from(cancellation.clone()),
        )
        .expect("valid cancellation response round-trips");
        assert_eq!(actual, cancellation);

        let tenant_id = wyrd_spec::DataTenantId::new_v7();
        let private_cancel = domain::CancelOracleLifecycleRequest {
            tenant_id,
            request_id: request_id.clone(),
        };
        let actual = domain::CancelOracleLifecycleRequest::try_from(
            proto::CancelOracleLifecycleRequest::from(private_cancel.clone()),
        )
        .expect("private cancellation round-trips");
        assert_eq!(actual, private_cancel);
        let private_cancel_response = domain::CancelOracleLifecycleResponse {
            request_id,
            cancellation_started: true,
        };
        assert_eq!(
            domain::CancelOracleLifecycleResponse::try_from(
                proto::CancelOracleLifecycleResponse::from(private_cancel_response.clone())
            )
            .expect("private cancellation response round-trips"),
            private_cancel_response
        );
    }
}
