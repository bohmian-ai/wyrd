use std::sync::{Arc, LazyLock};

use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::error::ArrowError;
use chrono::{DateTime, Utc};
use wyrd_spec::auth::Attribution;
use wyrd_spec::vala::api::PhysicalLayoutWire;
use wyrd_spec::vala::expiration::{ExpirationDeclaration, ExpirationHorizon};
use wyrd_spec::vala::managed_columns::{ACT_PRINCIPAL_ID, SUB_PRINCIPAL_ID, WYRD_REQUEST_ID};
use wyrd_spec::vala::query_profile::QueryExecutionProfile;

use crate::catalog::TableRef;
use crate::namespaces::BifrostNamespace;
use crate::tables::fields::{ts_us_utc, utf8};
use crate::tables::staged::{Cell, StagedRow};
use crate::tables::{
    DomainTable, PayloadClass, SHARED_DIMENSIONS, daily_layout, sort_desc, with_shared_dimensions,
};

/// `bifrost.system.query_profiles` — one executed profile per profiled
/// query, written asynchronously through the Scribe outbox.
///
/// The row holds the redacted `QueryExecutionProfile` JSON document; it never
/// holds SQL, binds, result rows, or the plan. The envelope's
/// `wyrd_request_id` is the profiled request a reopen looks up, and its
/// `sub_principal_id` is the query's creator. Only the server's SYSTEM read
/// reaches the table: a tenant principal's SQL over it is refused, so every
/// history read passes the creator-or-history-authority and current
/// source-permission checks.
///
/// Retention is a read-time visibility bound: a profile recorded before the
/// deployment's configured window is not returned. The table is
/// deployment-owned for physical expiry: Forge removes whole days older than
/// the same configured window (`ForgeConfig::query_profile_horizon`), and
/// tenants cannot set its horizon.
pub struct QueryProfilesTable;

/// The query-history window when the deployment configures none: seven days.
pub const QUERY_PROFILE_DEFAULT_HORIZON: ExpirationHorizon = ExpirationHorizon::days(7);

impl QueryProfilesTable {
    /// Whether `table` is `bifrost.system.query_profiles`.
    #[must_use]
    pub fn is(table: &TableRef) -> bool {
        table.namespace == BifrostNamespace::Audit && table.name == Self::NAME
    }
}

/// The content column holding the profile document as JSON.
pub const PROFILE_JSON: &str = "profile_json";

/// The content column holding the terminal instant, and the table's time
/// column.
pub const RECORDED_AT: &str = "recorded_at";

impl DomainTable for QueryProfilesTable {
    const NAMESPACE: &'static str = "system";
    const NAME: &'static str = "query_profiles";
    const PAYLOAD_CLASS: PayloadClass = PayloadClass::Standard;
    const EXPIRATION: ExpirationDeclaration = ExpirationDeclaration::Deployment {
        horizon: QUERY_PROFILE_DEFAULT_HORIZON,
    };

    /// The profile document and its terminal instant, then the shared
    /// dimensions.
    fn arrow_fields() -> Vec<Field> {
        with_shared_dimensions(vec![
            utf8(PROFILE_JSON, false),
            ts_us_utc(RECORDED_AT, false),
        ])
    }

    /// Daily partitions on `recorded_at`, newest first, Bloom-pruned on the
    /// request every reopen looks up.
    fn physical_layout() -> PhysicalLayoutWire {
        daily_layout(
            RECORDED_AT,
            vec![sort_desc(RECORDED_AT)],
            &[WYRD_REQUEST_ID],
        )
    }
}

/// The `query_profiles` content schema followed by the carried pair and
/// request, built once and shared by every staged row.
static QUERY_PROFILE_SCHEMA: LazyLock<SchemaRef> = LazyLock::new(|| {
    let mut fields = QueryProfilesTable::arrow_fields();
    fields.extend(
        [SUB_PRINCIPAL_ID, ACT_PRINCIPAL_ID, WYRD_REQUEST_ID]
            .map(|name| Field::new(name, DataType::Utf8, false)),
    );
    Arc::new(Schema::new(fields))
});

/// Stages `profile`, run under `attribution` and finished at `recorded_at`,
/// as one `query_profiles` row.
///
/// Cell order follows [`QueryProfilesTable::arrow_fields`], whose shared
/// dimensions are null, then the pair and the profiled request, which Scribe
/// carries into the managed envelope of a row-attributed frame.
///
/// # Errors
///
/// Returns an Arrow error only when the cells do not fill the schema, which
/// only drift between this projection and the table declaration causes.
pub fn stage_query_profile(
    profile: &QueryExecutionProfile,
    attribution: Attribution,
    recorded_at: DateTime<Utc>,
) -> Result<StagedRow, ArrowError> {
    let document = serde_json::to_string(profile)
        .map_err(|error| ArrowError::ExternalError(Box::new(error)))?;
    let mut cells = vec![
        Cell::text(Some(document)),
        Cell::Micros(Some(recorded_at.timestamp_micros())),
    ];
    cells.extend(SHARED_DIMENSIONS.map(|_| Cell::Text(None)));
    cells.extend([
        Cell::text(Some(attribution.sub_principal_id.to_string())),
        Cell::text(Some(attribution.act_principal_id.to_string())),
        Cell::text(Some(profile.request_id.as_str())),
    ]);
    StagedRow::new(Arc::clone(&QUERY_PROFILE_SCHEMA), cells)
}
