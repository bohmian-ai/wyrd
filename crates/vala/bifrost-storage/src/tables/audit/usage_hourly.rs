//! `bifrost.system.usage_hourly` — append-only accepted ingress deltas.

use arrow::datatypes::Field;

use crate::tables::fields::{int32, int64, ts_us_utc, utf8};
use crate::tables::{DomainTable, ExpirationDeclaration, PayloadClass, daily_layout, sort_asc};
use wyrd_spec::usage::DEFAULT_USAGE_RETENTION_MONTHS;
use wyrd_spec::vala::api::PhysicalLayoutWire;
use wyrd_spec::vala::expiration::ExpirationHorizon;

/// The history a tenant keeps by default and at least: 13 calendar months.
const RETENTION: ExpirationHorizon = ExpirationHorizon::months(DEFAULT_USAGE_RETENTION_MONTHS);

/// Stable delivery identity a row was recorded under.
pub const DELIVERY_ID: &str = "delivery_id";
/// Meter version the delta was computed under.
pub const METER_VERSION: &str = "meter_version";
/// The instant Scribe accepted the delta's data; the time column.
pub const ACCEPTED_AT: &str = "accepted_at";
/// Closed [`wyrd_spec::usage::UsageSource`] spelling.
pub const SOURCE: &str = "source";
/// Logical bytes the delta adds.
pub const BYTES_DELTA: &str = "bytes_delta";
/// Rows the delta adds.
pub const ROWS_DELTA: &str = "rows_delta";
/// Opaque objects the delta adds.
pub const OBJECT_COUNT_DELTA: &str = "object_count_delta";

/// `bifrost.system.usage_hourly` — one row per delivered tenant,
/// acceptance instant, source, and meter-version key.
///
/// Rows are deltas, never cumulative snapshots: an hour or day is the sum of
/// every row accepted in it, projected when it is read, and a late delivery
/// adds to its original instant. One
/// delivery holds at most one row per key, and `delivery_id` is the
/// delivery's persisted identity, so a retried or taken-over delivery offers
/// identical rows under its identity and Scribe's batch fence keeps them
/// once; an offer arriving after that fence's receipt is cleaned appends
/// exact duplicates, which reads count once by `delivery_id`. Only the server's background usage projector writes it, as the
/// tenant's internal accounting writer; it lives in the system namespace, so
/// Gate refuses caller appends, and the meter never counts it.
pub struct UsageHourlyTable;

impl DomainTable for UsageHourlyTable {
    const NAMESPACE: &'static str = "system";
    const NAME: &'static str = "usage_hourly";
    const PAYLOAD_CLASS: PayloadClass = PayloadClass::Standard;
    /// Tenant administrators may keep longer history, never shorter than 13
    /// calendar months, which is also what a tenant without a policy keeps;
    /// Forge expires whole daily partitions past it.
    const EXPIRATION: ExpirationDeclaration = ExpirationDeclaration::Tenant {
        minimum: Some(RETENTION),
        default: Some(RETENTION),
    };

    /// Authored columns in order; managed columns are appended by the catalog.
    fn arrow_fields() -> Vec<Field> {
        vec![
            utf8(DELIVERY_ID, false),
            int32(METER_VERSION, false),
            ts_us_utc(ACCEPTED_AT, false),
            utf8(SOURCE, false),
            int64(BYTES_DELTA, false),
            int64(ROWS_DELTA, false),
            int64(OBJECT_COUNT_DELTA, false),
        ]
    }

    /// Daily partitions on `accepted_at`, instant-then-source sorted.
    fn physical_layout() -> PhysicalLayoutWire {
        daily_layout(
            ACCEPTED_AT,
            vec![sort_asc(ACCEPTED_AT), sort_asc(SOURCE)],
            &[DELIVERY_ID],
        )
    }
}
