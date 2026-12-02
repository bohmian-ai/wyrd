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
/// Reconciled physical bytes retained at the end of the hour.
pub const END_OF_HOUR_BYTES: &str = "end_of_hour_bytes";
/// Accrued byte-microseconds for the hour (`end_of_hour_bytes * 3_600_000_000`).
pub const BYTE_MICROSECONDS: &str = "byte_microseconds";
/// Physical object count retained at the end of the hour.
pub const OBJECT_COUNT: &str = "object_count";
/// Whether the hour's measurement completed physical reconciliation.
pub const RECONCILED: &str = "reconciled";

/// `bifrost.system.storage_hourly` — one reconciled row per tenant, UTC hour,
/// and object origin.
///
/// Written by the server's hourly storage metering and reconciliation pass
/// under a deterministic batch id per `(tenant, hour_start)`. Standalone
/// origins feed monthly storage-time pricing (`storage_period`); Bifrost
/// origins (`bifrost_data`, `bifrost_metadata`) are recorded for operational
/// visibility only and excluded from standalone charges.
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
