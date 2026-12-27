//! Frames as the leader stream really encodes them: how large they are, what
//! they hold and how a stream of them ends.

use std::time::{Duration, Instant};

use arrow::array::{
    BinaryViewArray, BooleanArray, Float64Array, Int32Array, Int64Array, LargeBinaryArray,
    ListArray, RunArray, StringViewArray, StructArray, UnionArray,
};
use arrow::buffer::OffsetBuffer;
use arrow::compute::concat_batches;
use arrow::datatypes::{Field, UnionFields};
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use futures_util::StreamExt as _;
use tokio_util::sync::CancellationToken;
use wyrd_spec::error::WyrdError;
use wyrd_spec::vala::api::{QueryStreamFrame, QueryTerminalFrame, QueryTerminalOutcome};

use super::*;
use crate::oracle::admission::{active_queries_for_test, admitted_guard_for_test};
use crate::oracle::exec::OracleQueryScanStats;
use crate::oracle::query_stream::{
    OracleQueryStream, QueryIpcDecoder, QueryIpcEncoder, QueryStreamInput,
};
use crate::oracle::{BifrostError, OracleTelemetry, QueryClass};

/// `rows` rows whose bytes are in columns of every shape: fixed values,
/// strings and binaries, views, and views inside a struct and inside a list,
/// some of them null. Each view column shares one buffer across all rows.
///
/// # Panics
/// Panics when the columns do not form a batch.
fn mixed(rows: usize) -> RecordBatch {
    let text = |row: usize| (row % 7 != 3).then(|| format!("{row:0>1500}"));
    let views = || {
        let views: BinaryViewArray = (0..rows).map(text).collect();
        views.gc()
    };
    let strings = || StringViewArray::from_iter((0..rows).map(text)).gc();
    let nested = StructArray::from(vec![(
        Arc::new(Field::new("value", DataType::BinaryView, true)),
        Arc::new(views()) as ArrayRef,
    )]);
    let listed = ListArray::new(
        Arc::new(Field::new("item", DataType::Utf8View, true)),
        OffsetBuffer::from_lengths((0..rows).map(|row| usize::from(row != 0))),
        Arc::new(strings().slice(1, rows - 1)),
        None,
    );
    let number = i64::try_from(rows).expect("a small batch");
    let binary: LargeBinaryArray = (0..rows).map(text).collect();
    RecordBatch::try_from_iter([
        (
            "row",
            Arc::new(Int64Array::from_iter(0..number)) as ArrayRef,
        ),
        (
            "flag",
            Arc::new(BooleanArray::from_iter(
                (0..rows).map(|row| Some(row % 2 == 0)),
            )),
        ),
        ("binary", Arc::new(binary)),
        ("string", Arc::new(strings())),
        ("view", Arc::new(views())),
        ("nested", Arc::new(nested)),
        ("listed", Arc::new(listed)),
    ])
    .expect("a batch")
}

/// `rows` rows of a sparse union whose children are wide binaries, wide views
/// sharing one buffer, and numbers.
///
/// # Panics
/// Panics when the column does not form a batch.
fn sparse_union(rows: usize) -> RecordBatch {
    let text = |row: usize| Some(format!("{row:0>1500}"));
    let binary: LargeBinaryArray = (0..rows).map(text).collect();
    let views: BinaryViewArray = (0..rows).map(text).collect();
    let numbers = Float64Array::from_iter((0..rows).map(|_| Some(1.5)));
    let fields = UnionFields::try_new(
        [0, 1, 2],
        [
            Field::new("binary", DataType::LargeBinary, true),
            Field::new("view", DataType::BinaryView, true),
            Field::new("number", DataType::Float64, true),
        ],
    )
    .expect("the union's fields");
    let kinds: Vec<i8> = [0, 1, 2].into_iter().cycle().take(rows).collect();
    let children: Vec<ArrayRef> = vec![Arc::new(binary), Arc::new(views.gc()), Arc::new(numbers)];
    let values = UnionArray::try_new(fields, kinds.into(), None, children).expect("a union");
    RecordBatch::try_from_iter([("union", Arc::new(values) as ArrayRef)]).expect("a batch")
}

/// `rows` rows, a multiple of three, of two run-end columns, whose runs of
/// three each hold one wide binary and one wide view of a shared buffer.
///
/// # Panics
/// Panics when the columns do not form a batch.
fn run_ends(rows: usize) -> RecordBatch {
    let runs = rows / 3;
    let text = |run: usize| (run % 7 != 3).then(|| format!("{run:0>1500}"));
    let ends = i32::try_from(runs).expect("a small batch");
    let ends = Int32Array::from_iter_values((1..=ends).map(|run| run * 3));
    let binary: LargeBinaryArray = (0..runs).map(text).collect();
    let views: BinaryViewArray = (0..runs).map(text).collect();
    let binary = RunArray::try_new(&ends, &binary).expect("runs");
    let views = RunArray::try_new(&ends, &views.gc()).expect("runs");
    RecordBatch::try_from_iter([
        ("binary", Arc::new(binary) as ArrayRef),
        ("view", Arc::new(views)),
    ])
    .expect("a batch")
}

/// `rows` rows of many fixed-width columns, none of them variable.
///
/// # Panics
/// Panics when the columns do not form a batch.
fn numeric(rows: usize) -> RecordBatch {
    RecordBatch::try_from_iter((0..48).map(|column| {
        let values = Float64Array::from_iter((0..rows).map(|row| (row % 5 != 0).then_some(1.5)));
        (format!("c{column}"), Arc::new(values) as ArrayRef)
    }))
    .expect("a batch")
}

/// `rows` rows of one binary value each of `length` bytes.
///
/// # Panics
/// Panics when the column does not form a batch.
fn wide(rows: usize, length: usize) -> RecordBatch {
    let values = LargeBinaryArray::from_iter_values(vec![vec![7_u8; length]; rows]);
    RecordBatch::try_from_iter([("data", Arc::new(values) as ArrayRef)]).expect("a batch")
}

/// A production stream over the plan batches `batches`, ending at `deadline`,
/// with the admission it holds and its caller's cancellation.
///
/// # Panics
/// Panics when the schema does not open a stream.
fn stream(
    batches: Vec<RecordBatch>,
    deadline: Instant,
) -> (OracleQueryStream, impl Fn() -> u64, CancellationToken) {
    let (admitted, shared, cancellation) = admitted_guard_for_test();
    let schema = batches[0].schema();
    let (ipc, schema_frame) = QueryIpcEncoder::new(&schema).expect("a schema");
    let plan = futures_util::stream::iter(batches.into_iter().map(Ok));
    let stream = OracleQueryStream::new(QueryStreamInput {
        query_class: QueryClass::Interactive,
        schema_frame,
        ipc,
        batches: Box::pin(RecordBatchStreamAdapter::new(schema, plan)),
        first: None,
        admitted,
        deadline,
        deadline_ms: 0,
        degraded_sources: Arc::default(),
        query_telemetry: OracleTelemetry::start_query(QueryClass::Interactive),
        scan_stats: OracleQueryScanStats::default(),
        gate_lifecycle: None,
        running_query: None,
        profile: None,
    });
    (
        stream,
        move || active_queries_for_test(&shared),
        cancellation,
    )
}

/// What a consumer received of one stream.
struct Received {
    /// Every decoded frame, in order, with its encoded length.
    frames: Vec<(RecordBatch, usize)>,
    /// The one terminal frame, after which the stream ended.
    terminal: QueryTerminalFrame,
}

/// Consume `stream` as a client does, calling `after_first` once the first
/// batch was taken.
///
/// # Panics
/// Panics when a frame does not decode, or the stream does not end with
/// exactly one valid terminal that counts the rows received.
async fn consume(mut stream: OracleQueryStream, after_first: impl AsyncFn()) -> Received {
    let mut decoder = QueryIpcDecoder::new();
    let mut frames = Vec::new();
    let terminal = loop {
        match stream
            .frames
            .next()
            .await
            .expect("no terminal")
            .expect("a frame")
        {
            QueryStreamFrame::Schema(schema) => {
                decoder
                    .accept_schema(&schema.arrow_ipc_schema)
                    .expect("a schema");
            }
            QueryStreamFrame::Batch(batch) => {
                let decoded = decoder
                    .accept_batch(&batch.arrow_ipc_batch)
                    .expect("a batch");
                frames.push((decoded, batch.arrow_ipc_batch.len()));
                if frames.len() == 1 {
                    after_first().await;
                }
            }
            QueryStreamFrame::Terminal(terminal) => break terminal,
        }
    };
    assert!(
        stream.frames.next().await.is_none(),
        "it follows its terminal"
    );
    terminal.validate().expect("a valid terminal");
    let rows = frames
        .iter()
        .map(|(batch, _)| batch.num_rows() as u64)
        .sum();
    terminal
        .validate_emitted_rows(rows)
        .expect("it counts the rows received");
    Received { frames, terminal }
}

/// Batches too large for one frame arrive whole and in order as frames that
/// are each within the bound as encoded, whichever columns hold their bytes.
/// Only a single larger row exceeds it, alone.
///
/// # Panics
/// Panics when a value is lost, repeated or changed, or a frame of several rows
/// exceeds the bound.
#[tokio::test]
async fn every_frame_of_several_rows_is_within_the_bound() {
    let quarter = ORACLE_WIRE_BATCH_BYTES / 4;
    for (case, batches) in [
        ("mixed", vec![mixed(2000)]),
        ("a slice", vec![mixed(4000).slice(1990, 900)]),
        ("sparse union", vec![sparse_union(2000)]),
        ("a slice of one", vec![sparse_union(4000).slice(1990, 901)]),
        ("run ends", vec![run_ends(6000)]),
        ("a slice of those", vec![run_ends(9000).slice(1990, 4000)]),
        ("numeric", vec![numeric(8192)]),
        ("wide", vec![wide(37, quarter)]),
        (
            "one larger row",
            vec![wide(1, ORACLE_WIRE_BATCH_BYTES + 1), wide(2, 9)],
        ),
        ("small", vec![mixed(20)]),
    ] {
        let sent = concat_batches(&batches[0].schema(), &batches).expect("one batch");
        let (stream, active, _) = stream(batches, Instant::now() + Duration::from_mins(5));
        let received = consume(stream, async || {}).await;
        assert_eq!(
            received.terminal.outcome,
            QueryTerminalOutcome::Success,
            "{case}"
        );
        assert_eq!(active(), 0, "{case}: it is still admitted");
        for (frame, encoded) in &received.frames {
            assert!(
                *encoded <= ORACLE_WIRE_BATCH_BYTES || frame.num_rows() == 1,
                "{case}: {encoded} bytes hold {} rows",
                frame.num_rows()
            );
        }
        let schema = received.frames[0].0.schema();
        let whole = concat_batches(&schema, received.frames.iter().map(|(frame, _)| frame));
        let whole = whole.expect("the frames join");
        assert_eq!(whole.num_rows(), sent.num_rows(), "{case}");
        for (got, sent) in whole.columns().iter().zip(sent.columns()) {
            let sent = arrow::compute::cast(sent, got.data_type()).expect("a demoted column");
            assert_eq!(got, &sent, "{case}");
        }
    }
}

/// A deadline that expires, or a caller that cancels, while a cut batch still
/// has frames to send ends the stream at once: no other frame leaves, and the
/// failure counts exactly the rows that did.
///
/// # Panics
/// Panics when a frame leaves late, or the terminal has another error, an end
/// of stream or admission still held.
#[tokio::test]
async fn a_cut_batch_stops_at_its_deadline_and_on_cancellation() {
    for (cancelled, expected) in [
        (false, BifrostError::QueryTimeout),
        (true, BifrostError::QueryExecutionFailed),
    ] {
        let batch = mixed(2000);
        let rows = batch.num_rows();
        let limit = Duration::from_secs(if cancelled { 300 } else { 2 });
        let deadline = Instant::now() + limit;
        let (stream, active, cancellation) = stream(vec![batch], deadline);
        let received = consume(stream, async || {
            assert!(Instant::now() < deadline, "the first frame came too late");
            if cancelled {
                cancellation.cancel();
            } else {
                tokio::time::sleep_until(deadline.into()).await;
            }
        })
        .await;
        assert_eq!(received.frames.len(), 1, "{expected:?}: a late frame left");
        assert!(
            received.frames[0].0.num_rows() < rows,
            "the batch was not cut"
        );
        let terminal = received.terminal;
        assert_eq!(terminal.outcome, QueryTerminalOutcome::Failed);
        assert!(
            terminal.arrow_ipc_eos.is_empty(),
            "a failure closes nothing"
        );
        let error = terminal.error.expect("a failure");
        assert_eq!(error.code, WyrdError::from(expected).code());
        assert_eq!(active(), 0, "it is still admitted");
    }
}
