//! `bifrost.system.storage_hourly` — hourly reconciled physical storage and
//! accrued byte-time by origin.

use arrow::datatypes::{DataType, Field};

use crate::tables::fields::{int64, ts_us_utc, utf8};
use crate::tables::{DomainTable, ExpirationDeclaration, PayloadClass, daily_layout, sort_asc};
use wyrd_spec::storage::ObjectOrigin;
use wyrd_spec::usage::{DEFAULT_USAGE_RETENTION_MONTHS, STORAGE_HOURLY_TABLE};
use wyrd_spec::vala::api::PhysicalLayoutWire;
use wyrd_spec::vala::expiration::ExpirationHorizon;

/// The history a tenant keeps by default and at least: 13 calendar months.
const RETENTION: ExpirationHorizon = ExpirationHorizon::months(DEFAULT_USAGE_RETENTION_MONTHS);

/// UTC start of the storage hour; the partition time column.
pub const HOUR_START: &str = "hour_start";
/// Closed [`wyrd_spec::storage::ObjectOrigin`] spelling.
pub const ORIGIN: &str = "origin";
/// Physical bytes stored when the hour ended.
pub const END_OF_HOUR_BYTES: &str = "end_of_hour_bytes";
/// Byte-microseconds of confirmed object lifetimes that overlap the hour:
/// each stored size times the part of the hour it was stored for. Zero for a
/// Bifrost origin, whose lifetimes are not measured.
pub const BYTE_MICROSECONDS: &str = "byte_microseconds";
/// Physical objects stored when the hour ended.
pub const OBJECT_COUNT: &str = "object_count";
/// Whether every effect of the hour is proven recorded and ordered.
pub const RECONCILED: &str = "reconciled";
/// The publication that wrote the row. Each publication replaces its hours
/// whole; [`StorageHourlyTable::latest_hours_sql`] says when one counts.
pub const REVISION: &str = "revision";

/// `bifrost.system.storage_hourly` — one row per tenant, UTC hour, object
/// origin, and publication revision.
///
/// Written by the server's hourly storage reducer, one batch per revision
/// holding every origin of each of its hours, zeros included. Standalone
/// origins feed monthly storage-time pricing (`storage_period`); Bifrost
/// origins (`bifrost_data`, `bifrost_metadata`) carry the size sampled when
/// the hour was published and are excluded from standalone charges.
pub struct StorageHourlyTable;

impl StorageHourlyTable {
    /// The `WITH` clause every reader of published hours in `[$1, $2)` starts
    /// from, ending in one CTE `hours` with a row per hour that is whole.
    ///
    /// An hour is its highest revision, taken as a unit. It is whole when,
    /// after repeated deliveries collapse, that revision holds exactly one row
    /// for each [`ObjectOrigin::ALL`] variant and no other, no measurement is
    /// negative, and every row agrees on whether the hour is proven. A
    /// revision that disagrees with itself in any column therefore proves
    /// nothing, and the hour never falls back to an older one.
    ///
    /// `hours` has `hour_start`, `reconciled`, the summed
    /// `standalone_byte_microseconds`, and the lists `origins`,
    /// `end_of_hour_bytes`, `object_counts` and `byte_microseconds`, all in
    /// `origin` order. A reader that names no list pays for none.
    #[must_use]
    pub fn latest_hours_sql() -> String {
        let quoted = |bifrost_only: bool| {
            ObjectOrigin::ALL
                .into_iter()
                .filter(|origin| !bifrost_only || origin.is_bifrost())
                .map(|origin| format!("'{}'", origin.as_str()))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let (origins, bifrost) = (quoted(false), quoted(true));
        let count = ObjectOrigin::ALL.len();
        format!(
            "WITH measured AS ( \
                 SELECT DISTINCT hour_start, revision, origin, end_of_hour_bytes, \
                        object_count, byte_microseconds, reconciled \
                   FROM {STORAGE_HOURLY_TABLE} \
                  WHERE hour_start >= $1 AND hour_start < $2), \
             revisions AS ( \
                 SELECT hour_start, revision, \
                        count(*) = {count} AND count(DISTINCT origin) = {count} \
                            AND bool_and(origin IN ({origins})) \
                            AND bool_and(reconciled) = bool_or(reconciled) \
                            AND min(end_of_hour_bytes) >= 0 AND min(object_count) >= 0 \
                            AND min(byte_microseconds) >= 0 AS whole, \
                        bool_and(reconciled) AS reconciled, \
                        sum(byte_microseconds) FILTER (WHERE origin NOT IN ({bifrost})) \
                            AS standalone_byte_microseconds, \
                        array_agg(arrow_cast(origin, 'Utf8') ORDER BY origin) AS origins, \
                        array_agg(end_of_hour_bytes ORDER BY origin) AS end_of_hour_bytes, \
                        array_agg(object_count ORDER BY origin) AS object_counts, \
                        array_agg(byte_microseconds ORDER BY origin) AS byte_microseconds \
                   FROM measured GROUP BY hour_start, revision), \
             ranked AS ( \
                 SELECT *, row_number() OVER ( \
                        PARTITION BY hour_start ORDER BY revision DESC) AS place \
                   FROM revisions), \
             hours AS (SELECT * FROM ranked WHERE place = 1 AND whole)"
        )
    }
}

impl DomainTable for StorageHourlyTable {
    const NAMESPACE: &'static str = "system";
    const NAME: &'static str = "storage_hourly";
    const PAYLOAD_CLASS: PayloadClass = PayloadClass::Standard;
    /// Tenant administrators may keep longer history, never shorter than 13
    /// calendar months; Forge expires whole daily partitions past it.
    const EXPIRATION: ExpirationDeclaration = ExpirationDeclaration::Tenant {
        minimum: Some(RETENTION),
        default: Some(RETENTION),
    };

    /// Authored columns in order; managed columns are appended by the catalog.
    fn arrow_fields() -> Vec<Field> {
        vec![
            ts_us_utc(HOUR_START, false),
            utf8(ORIGIN, false),
            int64(END_OF_HOUR_BYTES, false),
            Field::new(BYTE_MICROSECONDS, DataType::Decimal128(38, 0), false),
            int64(OBJECT_COUNT, false),
            Field::new(RECONCILED, DataType::Boolean, false),
            int64(REVISION, false),
        ]
    }

    /// Daily partitions on `hour_start`, hour-then-origin sorted.
    fn physical_layout() -> PhysicalLayoutWire {
        daily_layout(
            HOUR_START,
            vec![sort_asc(HOUR_START), sort_asc(ORIGIN)],
            &[ORIGIN],
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{
        ArrayRef, AsArray as _, BooleanArray, Decimal128Array, Int64Array, RecordBatch,
        StringArray, TimestampMicrosecondArray,
    };
    use arrow::datatypes::{Decimal128Type, Schema, TimestampMicrosecondType};
    use datafusion::common::ScalarValue;
    use datafusion::datasource::MemTable;
    use datafusion::prelude::{SessionConfig, SessionContext};

    use wyrd_spec::vala::api::UTC_TIME_ZONE;

    use super::*;

    /// Microseconds in one hour.
    const HOUR: i64 = 3_600_000_000;

    /// `(hour, revision, origin, closing bytes, objects, byte time, proven)`.
    type Row = (i64, i64, &'static str, i64, i64, i128, bool);

    /// Every origin of `hour` at `revision`, each measured as `value`.
    fn whole(hour: i64, revision: i64, value: i64, proven: bool) -> Vec<Row> {
        ObjectOrigin::ALL
            .into_iter()
            .map(|origin| {
                let time = i128::from(value);
                (hour, revision, origin.as_str(), value, value, time, proven)
            })
            .collect()
    }

    /// The `(hour, proven, standalone byte time)` rows
    /// [`StorageHourlyTable::latest_hours_sql`] keeps of `rows`, hour order.
    ///
    /// # Panics
    /// Panics when the fixture cannot be built or the query fails.
    async fn hours(rows: &[Row]) -> Vec<(i64, bool, i128)> {
        let int64 = |value: fn(&Row) -> i64| -> ArrayRef {
            Arc::new(Int64Array::from_iter_values(rows.iter().map(value)))
        };
        let schema = Arc::new(Schema::new(StorageHourlyTable::arrow_fields()));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(
                    TimestampMicrosecondArray::from_iter_values(
                        rows.iter().map(|row| row.0 * HOUR),
                    )
                    .with_timezone(UTC_TIME_ZONE),
                ),
                Arc::new(StringArray::from_iter_values(rows.iter().map(|row| row.2))),
                int64(|row| row.3),
                Arc::new(
                    Decimal128Array::from_iter_values(rows.iter().map(|row| row.5))
                        .with_precision_and_scale(38, 0)
                        .expect("precision"),
                ),
                int64(|row| row.4),
                Arc::new(BooleanArray::from_iter(rows.iter().map(|row| Some(row.6)))),
                int64(|row| row.1),
            ],
        )
        .expect("fixture batch");
        let context = SessionContext::new_with_config(
            SessionConfig::new().with_default_catalog_and_schema("bifrost", "system"),
        );
        context
            .register_table(
                "storage_hourly",
                Arc::new(MemTable::try_new(schema, vec![vec![batch]]).expect("table")),
            )
            .expect("registers");
        let bound = |hour: i64| {
            ScalarValue::TimestampMicrosecond(Some(hour * HOUR), Some(UTC_TIME_ZONE.into()))
        };
        let batches = context
            .sql(&format!(
                "{} SELECT hour_start, reconciled, standalone_byte_microseconds \
                   FROM hours ORDER BY hour_start",
                StorageHourlyTable::latest_hours_sql()
            ))
            .await
            .expect("plans")
            .with_param_values(vec![bound(0), bound(100)])
            .expect("binds")
            .collect()
            .await
            .expect("runs");
        batches
            .iter()
            .flat_map(|batch| {
                let starts = batch.column(0).as_primitive::<TimestampMicrosecondType>();
                let proven = batch.column(1).as_boolean();
                let time = batch.column(2).as_primitive::<Decimal128Type>();
                (0..batch.num_rows())
                    .map(|row| (starts.value(row) / HOUR, proven.value(row), time.value(row)))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// An hour counts only through a highest revision that holds every origin
    /// once and agrees with itself in every column. A conflict in any
    /// measurement, a substituted or missing origin, a negative measurement or
    /// a split proof hides the hour rather than exposing an older revision.
    ///
    /// # Panics
    /// Panics when a broken revision counts, or a whole one does not.
    #[tokio::test]
    async fn an_hour_is_its_highest_revision_only_when_that_is_whole() {
        // Five standalone origins of 7; Bifrost origins are left out.
        let valid = (1, true, 35);
        let conflict = |change: fn(&mut Row)| {
            let mut rows = whole(1, 2, 7, true);
            let mut other = rows[0];
            change(&mut other);
            rows.push(other);
            rows
        };
        let altered = |change: fn(&mut Row)| {
            let mut rows = whole(1, 2, 7, true);
            change(&mut rows[0]);
            rows
        };
        for (case, latest, expected) in [
            ("whole", whole(1, 2, 7, true), Some(valid)),
            ("repeated delivery", conflict(|_| {}), Some(valid)),
            ("unproven", whole(1, 2, 0, false), Some((1, false, 0))),
            ("two closing balances", conflict(|row| row.3 = 8), None),
            ("two object counts", conflict(|row| row.4 = 8), None),
            ("two byte times", conflict(|row| row.5 = 8), None),
            (
                "two proofs of one origin",
                conflict(|row| row.6 = false),
                None,
            ),
            ("a split proof", altered(|row| row.6 = false), None),
            (
                "a substituted origin",
                altered(|row| row.2 = "unknown"),
                None,
            ),
            ("a negative measurement", altered(|row| row.3 = -1), None),
            ("a missing origin", whole(1, 2, 7, true)[1..].to_vec(), None),
        ] {
            let mut rows = whole(1, 1, 3, true);
            rows.extend(latest);
            assert_eq!(
                hours(&rows).await,
                expected.into_iter().collect::<Vec<_>>(),
                "{case}"
            );
        }
    }
}
