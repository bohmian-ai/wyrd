//! Readers of the result batches a run submitted to Scribe.

use std::collections::BTreeSet;

use wyrd_server_verification::fault::SentBatch;

/// The `result_id` every row of one submitted result batch carries.
///
/// # Panics
/// Panics when [`sent_values`] does, or the batch's rows name more than one
/// result.
pub(super) fn sent_result_id(sent: &SentBatch) -> String {
    let mut ids = sent_values(sent, "result_id");
    assert_eq!(ids.len(), 1, "one batch names one result: {ids:?}");
    ids.pop_first().expect("one result identity")
}

/// The distinct rendered values of `column` across one submitted batch.
///
/// # Panics
/// Panics when the batch is not an Arrow IPC stream with `column`.
pub(super) fn sent_values(sent: &SentBatch, column: &str) -> BTreeSet<String> {
    let reader = arrow::ipc::reader::StreamReader::try_new(std::io::Cursor::new(&sent.bytes), None)
        .expect("a sent batch is an Arrow IPC stream");
    let mut values = BTreeSet::new();
    for batch in reader {
        let batch = batch.expect("the stream decodes");
        let array = batch
            .column_by_name(column)
            .unwrap_or_else(|| panic!("a {column} column"));
        for row in 0..batch.num_rows() {
            values.insert(
                arrow::util::display::array_value_to_string(array, row).expect("the value renders"),
            );
        }
    }
    values
}
