//! `bifrost.system.storage_hourly` — hourly reconciled physical storage and
//! accrued byte-time by origin.

use arrow::datatypes::{DataType, Field};

use crate::tables::fields::{int64, ts_us_utc, utf8};
use crate::tables::{DomainTable, ExpirationDeclaration, PayloadClass, daily_layout, sort_asc};
use wyrd_spec::usage::DEFAULT_USAGE_RETENTION_MONTHS;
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
/// whole, so only an hour's highest revision, with every origin, counts.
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
