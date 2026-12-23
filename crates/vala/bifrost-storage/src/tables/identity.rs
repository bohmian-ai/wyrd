//! Logical Arrow row identity: what a batch of accepted rows *is*.
//!
//! Ingest derives content batch ids from this identity and Scribe binds it
//! into every WAL COMMIT so an honest client retry is recognised as the same
//! batch. It is defined over the managed-column declaration this module's
//! parent owns, so the identity and the columns it excludes cannot drift
//! apart.

use arrow::array::{Array, ArrayData};
use arrow::record_batch::RecordBatch;

use crate::contracts::ScribeError;

/// Byte width of every Scribe content digest.
pub const DIGEST_BYTES: usize = 16;

/// An XXH3-128 content digest: a logical batch or slice identity, or a WAL
/// payload digest.
///
/// These digests detect accidental mismatch inside one tenant's own table,
/// never adversarial collision; CRC32C still frames every WAL record.
pub type ContentDigest = [u8; DIGEST_BYTES];

/// Streaming XXH3-128 over the parts of one digested value, in order.
///
/// It is the one place Scribe fixes its digest algorithm and byte order, so
/// the live path, the COMMIT binding, and replay cannot disagree.
pub struct ContentHasher(twox_hash::XxHash3_128);

impl ContentHasher {
    /// Starts an empty digest.
    #[must_use]
    pub fn new() -> Self {
        Self(twox_hash::XxHash3_128::new())
    }

    /// Folds `bytes` in after everything already written.
    pub fn update(&mut self, bytes: impl AsRef<[u8]>) {
        self.0.write(bytes.as_ref());
    }

    /// Returns the digest of everything written, little-endian.
    #[must_use]
    pub fn finish(&self) -> ContentDigest {
        self.0.finish_128().to_le_bytes()
    }

    /// Digests one contiguous value.
    #[must_use]
    pub fn digest(bytes: impl AsRef<[u8]>) -> ContentDigest {
        twox_hash::XxHash3_128::oneshot(bytes.as_ref()).to_le_bytes()
    }
}

impl Default for ContentHasher {
    /// Starts an empty digest, identical to [`ContentHasher::new`].
    fn default() -> Self {
        Self::new()
    }
}

/// Folds one Arrow array's logical bytes into `digest` and its length.
///
/// The walk is deliberately buffer-level rather than value-level: it covers
/// length, offset, the validity bitmap, every data buffer, and every child
/// recursively, so two batches agree only when their Arrow representation
/// agrees byte-for-byte. `bytes` accumulates the contributed buffer length the
/// WAL-v8 metadata records alongside the digest.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the accumulated buffer length
/// overflows its `usize` accumulator.
fn digest_array_data(
    data: &ArrayData,
    digest: &mut ContentHasher,
    bytes: &mut usize,
) -> Result<(), ScribeError> {
    digest.update(data.len().to_le_bytes());
    digest.update(data.offset().to_le_bytes());
    if let Some(nulls) = data.nulls() {
        let buffer = nulls.buffer().as_slice();
        digest.update(buffer);
        *bytes = bytes
            .checked_add(buffer.len())
            .ok_or_else(|| ScribeError::Internal {
                detail: "logical Arrow identity length overflow".to_owned(),
            })?;
    }
    for buffer in data.buffers() {
        let buffer = buffer.as_slice();
        digest.update(buffer);
        *bytes = bytes
            .checked_add(buffer.len())
            .ok_or_else(|| ScribeError::Internal {
                detail: "logical Arrow identity length overflow".to_owned(),
            })?;
    }
    for child in data.child_data() {
        digest_array_data(child, digest, bytes)?;
    }
    Ok(())
}

/// Reports whether `name` is a managed column a legitimate retry restamps
/// with a fresh value: the request and ingestion-time columns.
///
/// The managed correlation columns are not volatile: an honest retry of one
/// accepted batch carries the same workload, subject, Run, and account pair,
/// so they belong to what the rows are.
fn is_volatile_column(name: &str) -> bool {
    super::managed_columns::is_managed_column(name)
        && !super::managed_columns::is_correlation_column(name)
}

/// Computes the stable logical Arrow identity used only for retained retries.
///
/// Server-generated request and time columns change across a legitimate client
/// retry, so they are excluded. The managed correlation columns are bound, so
/// a batch id replayed under another workload, subject, Run, or account pair
/// is a different batch rather than a retry. Schema identity remains an
/// independent retained fact, while every other Arrow buffer participates
/// byte-for-byte.
///
/// # Errors
///
/// Returns an internal error when the stable buffer length exceeds its WAL-v8
/// metadata representation.
pub fn logical_data_identity(rows: &RecordBatch) -> Result<(ContentDigest, u32), ScribeError> {
    let mut digest = ContentHasher::new();
    let mut bytes = 0_usize;
    for (field, column) in rows.schema().fields().iter().zip(rows.columns()) {
        // The request and time columns describe *which* attempt carried the
        // rows, not what they are: they are stamped fresh on every attempt, so
        // binding them would make an honest client retry of the same batch
        // look like a different batch. The set is the managed-column
        // declaration itself, so a newly managed column enters this identity
        // unless it is declared request- or time-scoped.
        if is_volatile_column(field.name()) {
            continue;
        }
        digest.update(field.name().as_bytes());
        let before = bytes;
        digest_array_data(&column.to_data(), &mut digest, &mut bytes)?;
        if tracing::enabled!(tracing::Level::DEBUG) {
            let mut column_digest = ContentHasher::new();
            let mut column_bytes = 0_usize;
            digest_array_data(&column.to_data(), &mut column_digest, &mut column_bytes)?;
            tracing::debug!(
                column = field.name().as_str(),
                digest = %hex_digest(&column_digest.finish()),
                bytes = bytes.saturating_sub(before),
                "logical batch identity column contribution"
            );
        }
    }
    let bytes = u32::try_from(bytes).map_err(|_| ScribeError::Internal {
        detail: "logical Arrow identity exceeds its u32 bound".to_owned(),
    })?;
    Ok((digest.finish(), bytes))
}

/// Renders a digest as lowercase hex for a diagnostic field.
///
/// Only diagnostics use this: the durable identity always compares raw bytes.
#[must_use]
pub fn hex_digest(digest: &ContentDigest) -> String {
    use std::fmt::Write as _;
    digest
        .iter()
        .fold(String::with_capacity(64), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}
