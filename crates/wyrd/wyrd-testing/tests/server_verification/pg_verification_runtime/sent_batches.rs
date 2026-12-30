//! Readers of the batches a runtime submitted to Scribe.

use std::collections::BTreeSet;

use arrow::ipc::reader::StreamReader;
use arrow::record_batch::RecordBatch;
use uuid::Uuid;
use wyrd_server_verification::fault::SentBatch;
use wyrd_spec::ids::ExecutionId;

use super::Harness;

/// One submitted version of an execution's lifecycle.
#[derive(Debug)]
pub(super) struct SentVersion {
    /// The execution.
    pub(super) execution_id: Uuid,
    /// Its version, greater for every later change.
    pub(super) lifecycle_version: i64,
    /// The status it was committed with.
    pub(super) status: String,
    /// The winning result, on a completed execution's end alone.
    pub(super) result_id: Option<Uuid>,
    /// That result's verdict, empty without one.
    pub(super) verdict: String,
}

/// Every version one submitted `executions` batch carries.
///
/// # Panics
/// Panics when the batch is not an Arrow IPC stream of lifecycle versions.
pub(super) fn sent_versions(sent: &SentBatch) -> Vec<SentVersion> {
    let mut versions = Vec::new();
    for batch in batches(sent) {
        for row in 0..batch.num_rows() {
            let text = |column: &str| rendered(&batch, column, row);
            versions.push(SentVersion {
                execution_id: text("execution_id").parse().expect("an execution"),
                lifecycle_version: text("lifecycle_version").parse().expect("a version"),
                status: text("status"),
                result_id: Some(text("result_id"))
                    .filter(|id| !id.is_empty())
                    .map(|id| id.parse().expect("a result")),
                verdict: text("verdict"),
            });
        }
    }
    versions
}

/// The distinct rendered values of `column` across one submitted batch.
///
/// # Panics
/// Panics when the batch is not an Arrow IPC stream with `column`.
pub(super) fn sent_values(sent: &SentBatch, column: &str) -> BTreeSet<String> {
    batches(sent)
        .iter()
        .flat_map(|batch| (0..batch.num_rows()).map(|row| rendered(batch, column, row)))
        .collect()
}

/// The rows of one submitted batch.
///
/// # Panics
/// Panics when it is not an Arrow IPC stream.
fn batches(sent: &SentBatch) -> Vec<RecordBatch> {
    StreamReader::try_new(std::io::Cursor::new(&sent.bytes), None)
        .expect("a sent batch is an Arrow IPC stream")
        .collect::<Result<_, _>>()
        .expect("the stream decodes")
}

/// `column` of `row` as text, empty when null.
///
/// # Panics
/// Panics when `batch` has no such column or its value does not render.
fn rendered(batch: &RecordBatch, column: &str, row: usize) -> String {
    let array = batch
        .column_by_name(column)
        .unwrap_or_else(|| panic!("a {column} column"));
    arrow::util::display::array_value_to_string(array, row).expect("the value renders")
}

impl Harness {
    /// Whether the very version the row of `execution` holds was submitted as
    /// `status`, or the row still owes it. An earlier version submitted with
    /// the same status does not count.
    ///
    /// # Panics
    /// Panics when the row cannot be read.
    pub(super) async fn told_or_owes(&self, execution: ExecutionId, status: &str) -> bool {
        let (version, owed): (i64, bool) = sqlx::query_as(
            "SELECT lifecycle_version, publication_pending \
             FROM wyrd.verification_queue WHERE execution_id = $1",
        )
        .bind(execution.as_uuid())
        .fetch_one(&self.assertion)
        .await
        .expect("the row reads");
        owed || self.versions().await.iter().any(|sent| {
            sent.execution_id == execution.as_uuid()
                && (sent.lifecycle_version, sent.status.as_str()) == (version, status)
        })
    }
}
