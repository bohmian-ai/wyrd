//! `bifrost.rum.events` — one row per accepted browser RUM event.
//!
//! The server stamps every column but the collected event: tenant,
//! application, release, environment, and ingestion time come from the
//! authenticated relay credential and the stored application, never from the
//! browser. The shared `subject_card_uid` is the exact Service Card version
//! the batch's release names. `event` is the full collected event as a
//! Variant, its raw minified error stack included; the flat columns are the
//! fields RUM analysis filters and aggregates by; `vital_support` lists the
//! vitals (`LCP,INP,CLS`) a view's browser can measure. Only the server writes the
//! table; Gate refuses public appends. Rows follow the Bifrost default
//! retention: there is no RUM-specific expiry.

use arrow::datatypes::Field;

use wyrd_types::variant::variant_field;

use crate::tables::fields::{float64, int64, ts_us_utc, utf8};
use crate::tables::{
    DomainTable, ExpirationDeclaration, attributed_layout, hourly_layout, with_shared_dimensions,
};
use wyrd_spec::vala::api::PhysicalLayoutWire;

/// `bifrost.rum.events`.
pub struct EventsTable;

impl DomainTable for EventsTable {
    /// Lives in `bifrost.rum`.
    const NAMESPACE: &'static str = "rum";
    /// Table segment of the fixed `bifrost.rum.events` FQN.
    const NAME: &'static str = "events";
    /// Browser event retention is customer policy: a tenant administrator may
    /// set any horizon, and a tenant without one retains every event.
    const EXPIRATION: ExpirationDeclaration = ExpirationDeclaration::TENANT;

    /// Authored columns in order; managed correlation and system columns are appended by the catalog.
    fn arrow_fields() -> Vec<Field> {
        with_shared_dimensions(vec![
            utf8("application", false),
            utf8("application_id", false),
            utf8("event_id", false),
            utf8("batch_id", false),
            utf8("session_id", false),
            utf8("view_id", true),
            int64("sequence", false),
            utf8("kind", false),
            ts_us_utc("client_time", false),
            ts_us_utc("ingested_at", false),
            utf8("release", false),
            utf8("environment", false),
            float64("sample_rate", false),
            utf8("user_id", true),
            utf8("name", true),
            utf8("method", true),
            int64("status_code", true),
            float64("duration_ms", true),
            utf8("outcome", true),
            utf8("trace_id", true),
            utf8("span_id", true),
            utf8("error_type", true),
            utf8("message", true),
            float64("value", true),
            utf8("vital_support", true),
            variant_field("event", false),
        ])
    }

    /// Hourly partitions on `ingested_at`, attribution-sorted, Bloom-pruned on
    /// the shared attribution set and the session, event, and trace ids a
    /// timeline, error detail, or trace link selects by.
    fn physical_layout() -> PhysicalLayoutWire {
        attributed_layout(
            hourly_layout,
            "ingested_at",
            &["application_id", "session_id", "event_id", "trace_id"],
        )
    }
}
