//! Decoding of the two stored tables an execution is kept in.
//!
//! Every reader of `execution_history` and `executions` decodes a row here,
//! so none disagrees about which rows a writer could have stored. Nothing
//! here selects a revision or a version; `vala-verify-history` does.

use std::borrow::Cow;

use arrow::array::{Array as _, ArrayRef, AsArray as _, Int64Array, RecordBatch, StringArray};
use arrow::compute::cast;
use arrow::datatypes::{DataType, Int64Type, TimeUnit, TimestampMicrosecondType};
use arrow::error::ArrowError;
use chrono::{DateTime, Utc};
use vala_verify_history::{
    Disposition, Frame, Header, HistoryKey, Lifecycle, Parent, Pointer, Terminal, Won,
};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::ids::ExecutionId;
use wyrd_spec::vala::managed_columns::{SUBJECT_CARD_UID, SUBJECT_KIND, SUBJECT_NAME};
use wyrd_spec::verification::VerificationError;

use crate::tables::verification::DATA;

/// The columns [`FrameRows`] decodes, under their stored names.
pub(super) const FRAME_COLUMNS: [&str; 12] = [
    "execution_id",
    "admission_at",
    "kind",
    "format",
    "sequence",
    "digest",
    "predecessor_digest",
    "input_digest",
    "facts",
    "ordinal",
    "frames",
    DATA,
];

/// The column `name` of `batch` as `kind`.
///
/// # Errors
/// Returns [`ArrowError`] when the column is absent or does not convert.
fn typed(batch: &RecordBatch, name: &str, kind: &DataType) -> Result<ArrayRef, ArrowError> {
    let column = batch.column_by_name(name);
    cast(
        column.ok_or_else(|| ArrowError::SchemaError(format!("no {name} column")))?,
        kind,
    )
}

/// The text column `name` of `batch`.
///
/// # Errors
/// As [`typed`].
fn text(batch: &RecordBatch, name: &str) -> Result<StringArray, ArrowError> {
    Ok(typed(batch, name, &DataType::Utf8)?
        .as_string::<i32>()
        .clone())
}

/// The integer column `name` of `batch`.
///
/// # Errors
/// As [`typed`].
fn int(batch: &RecordBatch, name: &str) -> Result<Int64Array, ArrowError> {
    Ok(typed(batch, name, &DataType::Int64)?
        .as_primitive::<Int64Type>()
        .clone())
}

/// The instant column `name` of `batch`, as stored microseconds.
///
/// # Errors
/// As [`typed`].
fn instants(batch: &RecordBatch, name: &str) -> Result<Int64Array, ArrowError> {
    let kind = DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into()));
    Ok(typed(batch, name, &kind)?
        .as_primitive::<TimestampMicrosecondType>()
        .reinterpret_cast())
}

/// The value of `column` at `row`, unless null.
fn at(column: &StringArray, row: usize) -> Option<&str> {
    column.is_valid(row).then(|| column.value(row))
}

/// The value of `column` at `row`, unless null.
fn number(column: &Int64Array, row: usize) -> Option<i64> {
    column.is_valid(row).then(|| column.value(row))
}

/// The digest `column` holds at `row`, unless null.
///
/// # Errors
/// Returns the decode failure of one no writer stores.
fn digest(column: &StringArray, row: usize) -> Result<Option<Sha256Hex>, hex::FromHexError> {
    let Some(stored) = at(column, row) else {
        return Ok(None);
    };
    let mut digest = [0; 32];
    hex::decode_to_slice(stored, &mut digest)?;
    Ok(Some(Sha256Hex::from(digest)))
}

/// The instant `column` holds at `row`, unless null or out of range.
fn instant(column: &Int64Array, row: usize) -> Option<DateTime<Utc>> {
    number(column, row).and_then(DateTime::from_timestamp_micros)
}

/// One batch of `bifrost.verification.execution_history` rows.
pub struct FrameRows {
    /// Execution identities.
    execution: StringArray,
    /// Admission instants.
    admission: Int64Array,
    /// Record kinds.
    kind: StringArray,
    /// History formats.
    format: Int64Array,
    /// Revisions.
    sequence: Int64Array,
    /// Claimed digests.
    digest: StringArray,
    /// Digests of the revisions before them.
    predecessor: StringArray,
    /// Digests of the admitted inputs.
    input: StringArray,
    /// Fact counts.
    facts: Int64Array,
    /// Places among each revision's frames.
    ordinal: Int64Array,
    /// Frame counts.
    frames: Int64Array,
    /// Payload parts, left in the encoding they were read in.
    data: ArrayRef,
}

impl FrameRows {
    /// The rows of `batch`.
    ///
    /// # Errors
    /// Returns [`ArrowError`] when a column is absent or not of its type.
    pub fn new(batch: &RecordBatch) -> Result<Self, ArrowError> {
        let data = batch
            .column_by_name(DATA)
            .ok_or_else(|| ArrowError::SchemaError(format!("no {DATA} column")))?;
        if !matches!(
            data.data_type(),
            DataType::Binary | DataType::LargeBinary | DataType::BinaryView
        ) {
            return Err(ArrowError::SchemaError(format!(
                "{DATA} is {}",
                data.data_type()
            )));
        }
        Ok(Self {
            execution: text(batch, "execution_id")?,
            admission: instants(batch, "admission_at")?,
            kind: text(batch, "kind")?,
            format: int(batch, "format")?,
            sequence: int(batch, "sequence")?,
            digest: text(batch, "digest")?,
            predecessor: text(batch, "predecessor_digest")?,
            input: text(batch, "input_digest")?,
            facts: int(batch, "facts")?,
            ordinal: int(batch, "ordinal")?,
            frames: int(batch, "frames")?,
            data: ArrayRef::clone(data),
        })
    }

    /// Whether `row` holds a frame at all, which a lifecycle row beside the
    /// frames of one read does not.
    #[must_use]
    pub fn present(&self, row: usize) -> bool {
        self.sequence.is_valid(row)
    }

    /// The execution identity `row` stores, as it is ordered by.
    pub(super) fn identity(&self, row: usize) -> Option<&str> {
        at(&self.execution, row)
    }

    /// The revision `row` stores a part of; `None` when it holds a record of
    /// another kind.
    pub(super) fn revision(&self, row: usize) -> Option<i64> {
        matches!(at(&self.kind, row), Some("input" | "progress"))
            .then(|| number(&self.sequence, row))
            .flatten()
    }

    /// The execution `row` belongs to; `None` for an identity no writer
    /// stores.
    #[must_use]
    pub fn execution(&self, row: usize) -> Option<ExecutionId> {
        at(&self.execution, row)?.parse().ok()
    }

    /// The history of `tenant` that `row` belongs to; `None` for an identity
    /// no writer stores.
    #[must_use]
    pub fn key(&self, tenant: DataTenantId, row: usize) -> Option<HistoryKey> {
        Some(HistoryKey {
            tenant,
            execution: self.execution(row)?,
            admission_at: instant(&self.admission, row)?,
        })
    }

    /// The history frame of `key` that `row` stores, borrowing its bytes;
    /// `None` when `row` holds a record of another kind, or was stored under
    /// another admission than `key` names, which makes it no part of that
    /// history whatever its header says.
    ///
    /// A row whose header no writer could have stored is logged and has none:
    /// it is evidence of nothing, and a revision that needed it stays
    /// incomplete.
    #[must_use]
    pub fn frame(&self, key: HistoryKey, row: usize) -> Option<Frame<'_>> {
        matches!(at(&self.kind, row), Some("input" | "progress"))
            .then(|| self.decode(key, row))
            .flatten()
    }

    /// As [`Self::frame`], for the row of a record of `kind` stored beside
    /// the history of `key` and no part of it.
    #[must_use]
    pub fn beside(&self, kind: &str, key: HistoryKey, row: usize) -> Option<Frame<'_>> {
        (at(&self.kind, row) == Some(kind))
            .then(|| self.decode(key, row))
            .flatten()
    }

    /// The frame of `key` that `row` stores, whatever its kind; `None` for
    /// another admission or a header no writer could have stored.
    fn decode(&self, key: HistoryKey, row: usize) -> Option<Frame<'_>> {
        if number(&self.admission, row) != Some(key.admission_at.timestamp_micros()) {
            return None;
        }
        let small = |column| number(column, row).and_then(|value| u32::try_from(value).ok());
        let frame = (|| {
            let parent = match (
                digest(&self.predecessor, row).ok()?,
                digest(&self.input, row).ok()?,
            ) {
                (None, None) => None,
                (Some(predecessor), Some(input)) => Some(Parent { predecessor, input }),
                _ => return None,
            };
            Some(Frame {
                header: Header {
                    key,
                    format: small(&self.format)?,
                    pointer: Pointer {
                        revision: number(&self.sequence, row)?,
                        digest: digest(&self.digest, row).ok()??,
                    },
                    parent,
                    facts: small(&self.facts)?,
                },
                ordinal: small(&self.ordinal)?,
                frames: small(&self.frames)?,
                bytes: Cow::Borrowed(self.bytes(row)),
            })
        })();
        if frame.is_none() {
            let sequence = number(&self.sequence, row);
            tracing::warn!(execution_id = %key.execution, sequence, "a stored history row has no valid header");
        }
        frame
    }

    /// The payload part `row` stores, not copied.
    fn bytes(&self, row: usize) -> &[u8] {
        match self.data.data_type() {
            DataType::Binary => self.data.as_binary::<i32>().value(row),
            DataType::LargeBinary => self.data.as_binary::<i64>().value(row),
            _ => self.data.as_binary_view().value(row),
        }
    }
}

/// One batch of `bifrost.verification.executions` rows.
pub struct LifecycleRows {
    /// Execution identities.
    execution: StringArray,
    /// Admission instants.
    admission: Int64Array,
    /// Published versions.
    version: Int64Array,
    /// Statuses.
    status: StringArray,
    /// Digests of the activated inputs.
    input: StringArray,
    /// Selected revisions.
    revision: Int64Array,
    /// Digests of the selected revisions.
    digest: StringArray,
    /// Terminal dispositions.
    disposition: StringArray,
    /// Terminal error codes.
    code: StringArray,
    /// Terminal error messages.
    message: StringArray,
    /// Winning results.
    result: StringArray,
    /// Winning verdicts.
    verdict: StringArray,
    /// Winning starts.
    started: Int64Array,
    /// Winning ends.
    ended: Int64Array,
    /// The kind, name and UID of the retained authorization parents.
    parent: [StringArray; 3],
}

impl LifecycleRows {
    /// The rows of `batch`.
    ///
    /// # Errors
    /// Returns [`ArrowError`] when a column is absent or not of its type.
    pub fn new(batch: &RecordBatch) -> Result<Self, ArrowError> {
        Ok(Self {
            execution: text(batch, "execution_id")?,
            admission: instants(batch, "admission_at")?,
            version: int(batch, "lifecycle_version")?,
            status: text(batch, "status")?,
            input: text(batch, "input_digest")?,
            revision: int(batch, "accepted_revision")?,
            digest: text(batch, "accepted_digest")?,
            disposition: text(batch, "disposition")?,
            code: text(batch, "error_code")?,
            message: text(batch, "error_message")?,
            result: text(batch, "result_id")?,
            verdict: text(batch, "verdict")?,
            started: instants(batch, "started_at")?,
            ended: instants(batch, "ended_at")?,
            parent: [
                text(batch, SUBJECT_KIND)?,
                text(batch, SUBJECT_NAME)?,
                text(batch, SUBJECT_CARD_UID)?,
            ],
        })
    }

    /// The execution `row` belongs to; `None` for an identity no writer
    /// stores.
    #[must_use]
    pub fn execution(&self, row: usize) -> Option<ExecutionId> {
        at(&self.execution, row)?.parse().ok()
    }

    /// The execution identity `row` stores, as it is ordered by.
    pub(super) fn identity(&self, row: usize) -> Option<&str> {
        at(&self.execution, row)
    }

    /// The kind, name and UID of the authorization parent `row` retains,
    /// which every version of an execution repeats.
    pub(super) fn parent(&self, row: usize) -> [Option<&str>; 3] {
        self.parent.each_ref().map(|column| at(column, row))
    }

    /// The most bytes of text [`Self::lifecycle`] and an owned copy of the
    /// authorization parent copy out of `row`, to be charged before either is.
    #[must_use]
    pub fn copied(&self, row: usize) -> usize {
        let parent = self.parent(row).into_iter();
        let error = [&self.code, &self.message].map(|column| at(column, row));
        parent.chain(error).flatten().map(str::len).sum()
    }

    /// The history of `tenant` that `row` publishes; `None` for an identity
    /// no writer stores.
    #[must_use]
    pub fn key(&self, tenant: DataTenantId, row: usize) -> Option<HistoryKey> {
        Some(HistoryKey {
            tenant,
            execution: self.execution(row)?,
            admission_at: instant(&self.admission, row)?,
        })
    }

    /// The version `row` publishes; `None` when no writer could have stored
    /// it, which makes its execution's records unusable rather than absent.
    #[must_use]
    pub fn lifecycle(&self, row: usize) -> Option<Lifecycle> {
        let selected = match (number(&self.revision, row), digest(&self.digest, row).ok()?) {
            (None, None) => None,
            (Some(revision), Some(digest)) => Some(Pointer { revision, digest }),
            _ => return None,
        };
        let terminal = match (at(&self.disposition, row), at(&self.result, row)) {
            (None, None) if selected.is_none() => None,
            (Some(_), Some(result)) => Some(Terminal {
                selected: Some(selected?),
                disposition: Disposition::Won(Won {
                    result_id: result.parse().ok()?,
                    verdict: at(&self.verdict, row)?.parse().ok()?,
                    started_at: instant(&self.started, row)?,
                    ended_at: instant(&self.ended, row)?,
                }),
            }),
            (Some(_), None) => Some(Terminal {
                selected,
                disposition: Disposition::Stopped(VerificationError {
                    code: at(&self.code, row)?.to_owned(),
                    message: at(&self.message, row)?.to_owned(),
                }),
            }),
            _ => return None,
        };
        Some(Lifecycle {
            execution: self.execution(row)?,
            version: number(&self.version, row)?,
            status: at(&self.status, row)?.parse().ok()?,
            input: digest(&self.input, row).ok()?,
            terminal,
        })
    }
}
