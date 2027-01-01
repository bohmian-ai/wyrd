//! Bounded, authorized readback of everything a case owes Bifrost.
//!
//! After a case drained, its owed ids are sorted and read in slices of
//! consecutive ids, [`READERS`] at a time, through the public Bifrost client.
//! The first and last slice are open-ended, so together the slices cover
//! everything the tenant retained and a row nobody owes is found too. Each
//! engine judges its own rows.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use arrow::array::{Array as _, RecordBatch};
use arrow::compute::cast;
use arrow::datatypes::DataType;
use tokio::task::JoinSet;
use tokio::time::Instant;
use wyrd_client::Bifrost;

/// Error type of a readback, as every workload step's.
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Slices read at once.
pub const READERS: usize = 8;

/// How long a slice still missing rows is read again, for publication that
/// trails the drained backlog.
pub const VISIBLE_WAIT: Duration = Duration::from_secs(10);

/// Pause between two reads of one slice.
pub const VISIBLE_POLL: Duration = Duration::from_millis(250);

/// Problems a readback names before it only counts.
pub const NAMED_PROBLEMS: usize = 8;

/// Adds `problems` to the named `total` while there is room.
pub fn name(total: &mut Vec<String>, problems: Vec<String>) {
    let room = NAMED_PROBLEMS.saturating_sub(total.len());
    total.extend(problems.into_iter().take(room));
}

/// A reader of one tenant that counts its statements and encoded bytes.
pub struct Reader {
    /// The tenant's query client.
    bifrost: Bifrost,
    /// Bytes read so far, kept when time runs out inside a slice.
    bytes: AtomicU64,
    /// Statements run so far.
    statements: AtomicU64,
}

impl Reader {
    /// A reader through `bifrost` that has read nothing.
    pub fn new(bifrost: Bifrost) -> Self {
        Self {
            bifrost,
            bytes: AtomicU64::new(0),
            statements: AtomicU64::new(0),
        }
    }

    /// Encoded response bytes read so far.
    pub fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    /// Statements run so far.
    pub fn statements(&self) -> u64 {
        self.statements.load(Ordering::Relaxed)
    }

    /// Runs `sql` and hands every row's columns, cast to text, to `row`.
    ///
    /// # Errors
    ///
    /// Returns a refused or broken query, or a column that is not text.
    pub async fn rows(&self, sql: &str, mut row: impl FnMut(&[&str])) -> Result<()> {
        self.statements.fetch_add(1, Ordering::Relaxed);
        let mut stream = self.bifrost.stream(sql, &[], None).await?;
        let mut read = 0;
        while let Some(batch) = stream.next_batch().await? {
            let bytes = stream.encoded_bytes();
            self.bytes
                .fetch_add((bytes - read) as u64, Ordering::Relaxed);
            read = bytes;
            each(&batch, &mut row)?;
        }
        Ok(())
    }
}

/// Hands each row of `batch` to `row` as text; a null is empty.
///
/// # Errors
///
/// Returns the cast failure of a column that is not text.
fn each(batch: &RecordBatch, row: &mut impl FnMut(&[&str])) -> Result<()> {
    let columns = batch
        .columns()
        .iter()
        .map(|column| cast(column, &DataType::LargeUtf8))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let columns: Vec<_> = columns
        .iter()
        .map(arrow::array::AsArray::as_string::<i64>)
        .collect();
    let mut texts = Vec::with_capacity(columns.len());
    for index in 0..batch.num_rows() {
        texts.clear();
        texts.extend(columns.iter().map(|column| {
            if column.is_null(index) {
                ""
            } else {
                column.value(index)
            }
        }));
        row(&texts);
    }
    Ok(())
}

/// The predicate selecting `owed[from..to]` by `column`, whose ids `id`
/// reads from the sorted `owed`; the first slice has no lower bound and the
/// last no upper one.
///
/// # Panics
///
/// Panics when `from` is positive and not below `owed.len()`.
pub fn range<T>(
    column: &str,
    owed: &[T],
    from: usize,
    to: usize,
    id: impl Fn(&T) -> String,
) -> String {
    let lower = match from {
        0 => String::new(),
        _ => format!(" AND {column} >= '{}'", id(&owed[from])),
    };
    let upper = owed.get(to).map_or_else(String::new, |following| {
        format!(" AND {column} < '{}'", id(following))
    });
    format!("TRUE{lower}{upper}")
}

/// Runs `read` for the start of every `slice`-long slice of `total` owed
/// ids, [`READERS`] at a time, until all are read or `deadline`, and returns
/// why any was not; an empty answer means every slice was read.
pub async fn sliced<F, Fut>(total: usize, slice: usize, deadline: Instant, read: F) -> Vec<String>
where
    F: Fn(usize) -> Fut + Clone + Send + 'static,
    Fut: Future<Output = Result<()>> + Send,
{
    let next = Arc::new(AtomicUsize::new(0));
    let mut readers = JoinSet::new();
    for _ in 0..READERS {
        let (next, read) = (Arc::clone(&next), read.clone());
        readers.spawn(async move {
            loop {
                let from = next.fetch_add(slice, Ordering::Relaxed);
                if from >= total {
                    return Ok(());
                }
                read(from).await.map_err(|error| error.to_string())?;
            }
        });
    }
    let mut unread = Vec::new();
    let finished = tokio::time::timeout_at(deadline, async {
        while let Some(joined) = readers.join_next().await {
            if let Err(error) = joined.unwrap_or_else(|error| Err(error.to_string())) {
                unread.push(format!("a slice could not be read: {error}"));
            }
        }
    })
    .await;
    readers.shutdown().await;
    if finished.is_err() {
        unread
            .push("the drain and capture allowance ran out before every slice was read".to_owned());
    }
    unread
}
