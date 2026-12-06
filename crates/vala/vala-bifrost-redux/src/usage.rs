//! The ingress meter: logical bytes of accepted rows, by ingestion hour and
//! source.
//!
//! Scribe calls [`meter_rows`] on its persistence CPU lane for each frozen
//! memtable generation it stages, never on the append path. The resulting
//! [`UsageSummary`] travels with the staged member record, the claim's
//! publication manifest, and the durable publication contribution, so a crash
//! at any of those boundaries recovers the summary rather than recounting or
//! losing it.
//!
//! Meter version 1 ([`USAGE_METER_VERSION`]) counts non-null logical values.
//! Fixed-width scalars count their declared width (Boolean one byte);
//! UTF-8 and binary values their content length; lists, structs, and maps
//! recurse over the values and keys they make visible; dictionary and
//! run-end-encoded arrays count their expanded logical values; a Variant
//! counts the length of its compact canonical JSON, shredded or not. Nulls, server-managed
//! bookkeeping columns, and transport or storage framing count zero. A type
//! the meter has no rule for is refused, never approximated by its physical
//! allocation.

use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, AsArray as _, GenericListArray, OffsetSizeTrait, RecordBatch, RunArray,
};
use arrow::datatypes::{
    DataType, Field, Int16Type, Int32Type, Int64Type, RunEndIndexType, TimeUnit,
};
use serde::{Deserialize, Serialize};
use wyrd_spec::DataTenantId;
use wyrd_spec::usage::{USAGE_METER_VERSION, UsageSource};
use wyrd_spec::vala::WYRD_INGESTED_AT;

use crate::catalog::TableRef;
use crate::namespaces::BifrostNamespace;
use crate::tables::DomainTable as _;
use crate::tables::managed_columns::MANAGED_COLUMNS;
use crate::tables::storage::ObjectsTable;
use crate::tables::{StorageHourlyTable, UsageHourlyTable};

/// Namespace UUID for deterministic `bifrost.system.usage_hourly` delivery ids
/// derived from `(tenant, node_id, writer_epoch, wal_lsn_min, wal_lsn_max)`.
const USAGE_DELIVERY_NAMESPACE: uuid::Uuid =
    uuid::Uuid::from_u128(0x019a_7c2e_4f81_7b00_9c3d_6e2a_1f84_0b51);

/// Deterministic delivery identity for one published claim's usage summary.
///
/// Replaying or recovering the same published claim produces the identical id
/// so Scribe's existing batch-id fence deduplicates retries.
#[must_use]
pub fn usage_delivery_id(
    tenant: DataTenantId,
    node_id: uuid::Uuid,
    writer_epoch: i64,
    wal_lsn_min: i64,
    wal_lsn_max: i64,
) -> uuid::Uuid {
    let mut name = Vec::with_capacity(56);
    name.extend_from_slice(tenant.as_uuid().as_bytes());
    name.extend_from_slice(node_id.as_bytes());
    name.extend_from_slice(&writer_epoch.to_be_bytes());
    name.extend_from_slice(&wal_lsn_min.to_be_bytes());
    name.extend_from_slice(&wal_lsn_max.to_be_bytes());
    uuid::Uuid::new_v5(&USAGE_DELIVERY_NAMESPACE, &name)
}

/// Sink that durably writes one published claim's metered [`UsageSummary`] to
/// `bifrost.system.usage_hourly` under `delivery_id` and awaits Scribe's
/// group-commit acknowledgement.
#[async_trait::async_trait]
pub trait UsageEmitter: Send + Sync {
    /// Emits `summary` for `tenant` under `delivery_id`, returning `Ok(())`
    /// only after Scribe acknowledges durable acceptance.
    ///
    /// # Errors
    /// Returns a diagnostic string when Scribe refuses or times out the write.
    async fn emit(
        &self,
        tenant: DataTenantId,
        delivery_id: uuid::Uuid,
        summary: &UsageSummary,
    ) -> Result<(), String>;
}

/// Lock-free in-memory observer invoked on Scribe's first durable commit of a
/// metered tenant batch so real-time `bifrost_ingress` budgets update within
/// seconds without waiting for memtable seals or publication.
pub trait IngressBudgetObserver: Send + Sync {
    /// Records `bytes` accepted for `tenant` at `receipt_micros` (UTC epoch
    /// microseconds). Must perform no IO or blocking.
    fn record(&self, tenant: DataTenantId, receipt_micros: i64, bytes: u64);
}

/// Microseconds in one UTC hour.
const HOUR_MICROS: i64 = 3_600_000_000;

/// Why a generation could not be metered.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UsageMeterError {
    /// A column holds a logical type meter version 1 has no rule for.
    #[error("column `{column}` has type {data_type}, which usage meter version 1 does not count")]
    UnsupportedType {
        /// Top-level column name.
        column: String,
        /// The unsupported Arrow type.
        data_type: String,
    },
    /// A batch lacks its accepted ingestion time, or holds a malformed value.
    #[error("accepted rows are not meterable: {0}")]
    Malformed(String),
}

/// Sums of one tenant's accepted data in one ingestion hour and source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageEntry {
    /// UTC start of the ingestion hour, in microseconds since the epoch.
    pub hour_start_micros: i64,
    /// Closed category of the data.
    pub source: UsageSource,
    /// Logical bytes accepted.
    pub bytes: u64,
    /// Rows accepted.
    pub rows: u64,
    /// Opaque objects accepted.
    pub objects: u64,
}

/// One tenant's metered intake, sorted by hour then source, one entry per key.
///
/// Immutable once computed: its meter version and source categories never
/// change, and merging two summaries only adds matching keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageSummary {
    /// Meter version the entries were computed under.
    pub meter_version: u16,
    /// Sums in `(hour_start_micros, source)` order.
    pub entries: Vec<UsageEntry>,
}

impl UsageSummary {
    /// An empty summary under the current meter version.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            meter_version: USAGE_METER_VERSION,
            entries: Vec::new(),
        }
    }

    /// Whether the summary counts nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Combines summaries into one, adding entries that share a key.
    ///
    /// # Errors
    ///
    /// Returns [`UsageMeterError::Malformed`] when the summaries were computed
    /// under different meter versions, which never combine.
    pub fn combine<'a>(
        summaries: impl IntoIterator<Item = &'a Self>,
    ) -> Result<Self, UsageMeterError> {
        let mut keyed = Keyed::default();
        let mut version = None;
        for summary in summaries {
            if *version.get_or_insert(summary.meter_version) != summary.meter_version {
                return Err(UsageMeterError::Malformed(
                    "summaries of different meter versions cannot combine".to_owned(),
                ));
            }
            for entry in &summary.entries {
                keyed.add(entry.hour_start_micros, entry.source, |sum| {
                    sum.bytes = sum.bytes.saturating_add(entry.bytes);
                    sum.rows = sum.rows.saturating_add(entry.rows);
                    sum.objects = sum.objects.saturating_add(entry.objects);
                });
            }
        }
        Ok(keyed.into_summary(version.unwrap_or(USAGE_METER_VERSION)))
    }
}

/// Running sums keyed by hour and source.
#[derive(Default)]
struct Keyed(BTreeMap<(i64, UsageSource), UsageEntry>);

impl Keyed {
    /// Applies `update` to the entry of `hour` and `source`, creating it empty.
    fn add(&mut self, hour: i64, source: UsageSource, update: impl FnOnce(&mut UsageEntry)) {
        update(self.0.entry((hour, source)).or_insert(UsageEntry {
            hour_start_micros: hour,
            source,
            bytes: 0,
            rows: 0,
            objects: 0,
        }));
    }

    /// The sorted summary of every key.
    fn into_summary(self, meter_version: u16) -> UsageSummary {
        UsageSummary {
            meter_version,
            entries: self.0.into_values().collect(),
        }
    }
}

/// The source `table`'s accepted rows count under for `tenant`, or `None` when
/// they are accounting or platform bookkeeping that is never metered.
///
/// The decision reads only the trusted tenant and table identity. The usage
/// table itself is excluded so metering never meters its own output; the
/// object inventory is accounting bookkeeping of storage, which is measured
/// as retained storage rather than ingress; and the system owner's rows are
/// platform bookkeeping, not tenant ingress. The match
/// is exhaustive over [`BifrostNamespace`], so a new namespace cannot compile
/// until it names its category; one outside the closed set's named categories
/// is [`UsageSource::OtherManaged`].
#[must_use]
pub fn usage_source(tenant: DataTenantId, table: &TableRef) -> Option<UsageSource> {
    if tenant == DataTenantId::SYSTEM_OWNER {
        return None;
    }
    Some(match table.namespace {
        BifrostNamespace::Audit
            if table.name == UsageHourlyTable::NAME || table.name == StorageHourlyTable::NAME =>
        {
            return None;
        }
        BifrostNamespace::Storage if table.name == ObjectsTable::NAME => return None,
        BifrostNamespace::Audit
        | BifrostNamespace::Bifrost
        | BifrostNamespace::Storage
        | BifrostNamespace::Rum
        | BifrostNamespace::Github => UsageSource::OtherManaged,
        BifrostNamespace::Traces => UsageSource::Traces,
        BifrostNamespace::Metrics => UsageSource::Metrics,
        BifrostNamespace::Logs => UsageSource::Logs,
        BifrostNamespace::Drift | BifrostNamespace::Verification => UsageSource::Verification,
        BifrostNamespace::Gateway => UsageSource::Gateway,
        BifrostNamespace::Datasets => UsageSource::CustomData,
    })
}

/// Meters one tenant table's accepted rows by ingestion hour and source.
///
/// `batches` are the rows exactly as accepted, carrying the managed
/// `wyrd_ingested_at` column the hour is read from. Each row's logical bytes
/// are the sum of its authored columns' values; managed columns count zero.
/// Standalone object content never enters this meter: it is measured as
/// retained storage from the object inventory, which [`usage_source`]
/// excludes. Returns `None` for a table [`usage_source`] excludes.
///
/// # Errors
///
/// Returns [`UsageMeterError::UnsupportedType`] for a column type the meter
/// has no rule for, and [`UsageMeterError::Malformed`] when a batch lacks its
/// ingestion time.
pub fn meter_rows(
    tenant: DataTenantId,
    table: &TableRef,
    batches: &[RecordBatch],
) -> Result<Option<UsageSummary>, UsageMeterError> {
    let Some(source) = usage_source(tenant, table) else {
        return Ok(None);
    };
    let mut keyed = Keyed::default();
    for batch in batches {
        let hours = ingestion_hours(batch)?;
        let mut sizes = vec![0_u64; batch.num_rows()];
        for (field, column) in batch.schema_ref().fields().iter().zip(batch.columns()) {
            if MANAGED_COLUMNS
                .iter()
                .any(|managed| managed.field.name == field.name())
            {
                continue;
            }
            add_sizes(field, column, &mut sizes).map_err(|data_type| {
                UsageMeterError::UnsupportedType {
                    column: field.name().clone(),
                    data_type,
                }
            })?;
        }
        for (&hour, &bytes) in hours.iter().zip(&sizes) {
            keyed.add(hour, source, |sum| {
                sum.bytes = sum.bytes.saturating_add(bytes);
                sum.rows = sum.rows.saturating_add(1);
            });
        }
    }
    Ok(Some(keyed.into_summary(USAGE_METER_VERSION)))
}

/// The UTC hour start of every row's accepted ingestion time, index-aligned
/// with the batch's rows.
///
/// # Errors
///
/// Returns [`UsageMeterError::Malformed`] when the batch has no
/// `wyrd_ingested_at` column, it is not a microsecond timestamp, or it holds
/// a null.
fn ingestion_hours(batch: &RecordBatch) -> Result<Vec<i64>, UsageMeterError> {
    let column = batch.column_by_name(WYRD_INGESTED_AT).ok_or_else(|| {
        UsageMeterError::Malformed(format!("a batch has no `{WYRD_INGESTED_AT}` column"))
    })?;
    let DataType::Timestamp(TimeUnit::Microsecond, _) = column.data_type() else {
        return Err(UsageMeterError::Malformed(format!(
            "`{WYRD_INGESTED_AT}` is {}, not a microsecond timestamp",
            column.data_type()
        )));
    };
    let times = column.as_primitive::<arrow::datatypes::TimestampMicrosecondType>();
    if times.null_count() != 0 {
        return Err(UsageMeterError::Malformed(format!(
            "`{WYRD_INGESTED_AT}` holds a null"
        )));
    }
    Ok(times
        .values()
        .iter()
        .map(|micros| micros.div_euclid(HOUR_MICROS) * HOUR_MICROS)
        .collect())
}

/// Adds every row's logical bytes in `array` to `out`, which is index-aligned
/// with it.
///
/// # Errors
///
/// Returns the unsupported type's name.
fn add_sizes(field: &Field, array: &ArrayRef, out: &mut [u64]) -> Result<(), String> {
    if wyrd_types::variant::is_variant(field) {
        // A shredded Variant measures as the value it reconstructs, so
        // shredding never changes the count.
        let variant = parquet_variant_compute::VariantArray::try_new(array.as_ref())
            .map_err(|error| error.to_string())?;
        let logical: ArrayRef = if variant.typed_value_column().is_some() {
            parquet_variant_compute::unshred_variant(&variant)
                .map_err(|error| error.to_string())?
                .into()
        } else {
            Arc::clone(array)
        };
        let json = parquet_variant_compute::variant_to_json(&logical)
            .map_err(|error| error.to_string())?;
        for (row, size) in out.iter_mut().enumerate() {
            if json.is_valid(row) {
                *size += json.value(row).len() as u64;
            }
        }
        return Ok(());
    }
    let valid = |row: usize| array.is_valid(row);
    match array.data_type() {
        DataType::Null => {}
        DataType::Boolean => add_fixed(array, 1, out),
        DataType::Utf8 => add_lengths(out, valid, |row| array.as_string::<i32>().value(row).len()),
        DataType::LargeUtf8 => {
            add_lengths(out, valid, |row| array.as_string::<i64>().value(row).len());
        }
        DataType::Utf8View => {
            add_lengths(out, valid, |row| array.as_string_view().value(row).len());
        }
        DataType::Binary => {
            add_lengths(out, valid, |row| array.as_binary::<i32>().value(row).len());
        }
        DataType::LargeBinary => {
            add_lengths(out, valid, |row| array.as_binary::<i64>().value(row).len());
        }
        DataType::BinaryView => {
            add_lengths(out, valid, |row| array.as_binary_view().value(row).len());
        }
        DataType::FixedSizeBinary(width) => {
            add_fixed(
                array,
                u64::try_from(*width).map_err(|error| error.to_string())?,
                out,
            );
        }
        DataType::List(child) => add_list(array.as_list::<i32>(), child, out)?,
        DataType::LargeList(child) => add_list(array.as_list::<i64>(), child, out)?,
        DataType::FixedSizeList(child, width) => {
            let list = array.as_fixed_size_list();
            let values = child_sizes(child, list.values())?;
            let width = usize::try_from(*width).map_err(|error| error.to_string())?;
            for (row, size) in out.iter_mut().enumerate() {
                if list.is_valid(row) {
                    let start = usize::try_from(list.value_offset_at(row))
                        .map_err(|error| error.to_string())?;
                    *size += values[start..start + width].iter().sum::<u64>();
                }
            }
        }
        DataType::Struct(fields) => {
            let structs = array.as_struct();
            for (child, column) in fields.iter().zip(structs.columns()) {
                let sizes = child_sizes(child, column)?;
                for (row, size) in out.iter_mut().enumerate() {
                    if structs.is_valid(row) {
                        *size += sizes[row];
                    }
                }
            }
        }
        DataType::Map(entries, _) => {
            let map = array.as_map();
            let values = child_sizes(
                entries,
                &(std::sync::Arc::new(map.entries().clone()) as ArrayRef),
            )?;
            let offsets = map.value_offsets();
            for (row, size) in out.iter_mut().enumerate() {
                if map.is_valid(row) {
                    let start = usize::try_from(offsets[row]).map_err(|error| error.to_string())?;
                    let end =
                        usize::try_from(offsets[row + 1]).map_err(|error| error.to_string())?;
                    *size += values[start..end].iter().sum::<u64>();
                }
            }
        }
        DataType::Dictionary(_, value_type) => {
            let dictionary = array.as_any_dictionary();
            let value_field = Field::new("value", value_type.as_ref().clone(), true)
                .with_metadata(field.metadata().clone());
            let values = child_sizes(&value_field, dictionary.values())?;
            let keys = dictionary.normalized_keys();
            for (row, size) in out.iter_mut().enumerate() {
                if dictionary.keys().is_valid(row) {
                    *size += values[keys[row]];
                }
            }
        }
        DataType::RunEndEncoded(run_ends, values) => {
            let value_field = values
                .as_ref()
                .clone()
                .with_metadata(field.metadata().clone());
            match run_ends.data_type() {
                DataType::Int16 => add_runs(array.as_run::<Int16Type>(), &value_field, out)?,
                DataType::Int32 => add_runs(array.as_run::<Int32Type>(), &value_field, out)?,
                DataType::Int64 => add_runs(array.as_run::<Int64Type>(), &value_field, out)?,
                other => return Err(other.to_string()),
            }
        }
        DataType::Union(_, _) | DataType::ListView(_) | DataType::LargeListView(_) => {
            return Err(array.data_type().to_string());
        }
        fixed => {
            let width = fixed.primitive_width().ok_or_else(|| fixed.to_string())?;
            add_fixed(array, width as u64, out);
        }
    }
    Ok(())
}

/// Every row's logical bytes in `array`, a child of `field`, index-aligned
/// with its rows.
///
/// # Errors
///
/// Returns the name of a type the meter has no rule for.
fn child_sizes(field: &Field, array: &ArrayRef) -> Result<Vec<u64>, String> {
    let mut sizes = vec![0_u64; array.len()];
    add_sizes(field, array, &mut sizes)?;
    Ok(sizes)
}

/// Adds `width` to every valid row.
fn add_fixed(array: &ArrayRef, width: u64, out: &mut [u64]) {
    for (row, size) in out.iter_mut().enumerate() {
        if array.is_valid(row) {
            *size += width;
        }
    }
}

/// Adds each valid row's content length.
fn add_lengths(out: &mut [u64], valid: impl Fn(usize) -> bool, length: impl Fn(usize) -> usize) {
    for (row, size) in out.iter_mut().enumerate() {
        if valid(row) {
            *size += length(row) as u64;
        }
    }
}

/// Adds each valid list row's visible element bytes; elements outside the
/// row's offsets count zero.
///
/// # Errors
///
/// Returns the name of an element type the meter has no rule for.
fn add_list<O: OffsetSizeTrait>(
    list: &GenericListArray<O>,
    child: &Field,
    out: &mut [u64],
) -> Result<(), String> {
    let values = child_sizes(child, list.values())?;
    let offsets = list.value_offsets();
    for (row, size) in out.iter_mut().enumerate() {
        if list.is_valid(row) {
            let range = offsets[row].as_usize()..offsets[row + 1].as_usize();
            *size += values[range].iter().sum::<u64>();
        }
    }
    Ok(())
}

/// Adds each logical row's expanded run value bytes, so a run counts once
/// per row it covers.
///
/// # Errors
///
/// Returns the name of a value type the meter has no rule for.
fn add_runs<R: RunEndIndexType>(
    runs: &RunArray<R>,
    value_field: &Field,
    out: &mut [u64],
) -> Result<(), String> {
    let values = child_sizes(value_field, runs.values())?;
    for (row, size) in out.iter_mut().enumerate() {
        *size += values[runs.get_physical_index(row)];
    }
    Ok(())
}

#[cfg(test)]
mod tests;
