//! Workspace notification destination persistence.
//!
//! `wyrd.destinations` stores one row per tenant and name: the non-secret
//! [`NotifyChannel`] delivery sends, its status, and a revision that advances
//! on every change. Card versions reference a destination by identity, so a
//! referenced one cannot be removed, and settlement copies the channel onto
//! each dispatch, so an edit reaches only dispatches created after it. Every
//! function runs on the caller's [`TenantConn`] under forced RLS and never
//! commits.
// raw-query grep allowlist: destination tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use sqlx::Error as SqlxError;
use sqlx::types::{Json, Uuid};
use wyrd_runtime::principal::PrincipalId;
use wyrd_spec::auth::Attribution;
use wyrd_spec::card::operator::NotifyChannel;
use wyrd_spec::destination::DestinationView;
use wyrd_spec::ids::{DestinationId, DestinationName};
use wyrd_spec::operator_connection::OperatorConnectionStatus;

use crate::TenantConn;

/// Every column a destination read returns, as a literal for `concat!`.
macro_rules! columns {
    () => {
        "destination_id, name, channel, status, revision"
    };
}

/// Insert one destination unless its (tenant, name) exists.
const INSERT_SQL: &str = concat!(
    "INSERT INTO wyrd.destinations (
         data_tenant_id, destination_id, name, provider, connection_name, channel,
         sub_principal_id, act_principal_id, updated_by, created_at, updated_at
     ) VALUES (wyrd.current_tenant(), $1, $2, $3, $4, $5, $6, $7, $6,
               statement_timestamp(), statement_timestamp())
     ON CONFLICT (data_tenant_id, name) DO NOTHING
     RETURNING ",
    columns!()
);

/// Read the named destinations, holding each against change and removal.
const FIND_SQL: &str = concat!(
    "SELECT ",
    columns!(),
    " FROM wyrd.destinations WHERE name = ANY($1) FOR SHARE"
);

/// Read one destination by identity.
const GET_SQL: &str = concat!(
    "SELECT ",
    columns!(),
    " FROM wyrd.destinations WHERE destination_id = $1"
);

/// The tenant's destinations in name order, resuming after the name `$1` and
/// stopping after `$2` rows (all when `NULL`), on the tenant name unique
/// index. The name itself resumes, so removing that destination between pages
/// skips nothing.
const LIST_SQL: &str = concat!(
    "SELECT ",
    columns!(),
    " FROM wyrd.destinations
      WHERE $1::text IS NULL OR name > $1
      ORDER BY name
      LIMIT $2"
);

/// Remove one destination no Card version references.
const DELETE_SQL: &str = "DELETE FROM wyrd.destinations WHERE destination_id = $1";

/// Replace one destination's channel and status at the exact revision read.
const UPDATE_SQL: &str = concat!(
    "UPDATE wyrd.destinations
        SET provider = $3, connection_name = $4, channel = $5, status = $6,
            revision = revision + 1, updated_by = $7, updated_at = statement_timestamp()
      WHERE destination_id = $1 AND revision = $2
      RETURNING ",
    columns!()
);

/// One stored workspace destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredDestination {
    /// Server-minted identity, kept across every edit.
    pub destination_id: DestinationId,
    /// Immutable name bindings declare.
    pub name: DestinationName,
    /// Connection, routing, and default message templates.
    pub channel: NotifyChannel,
    /// Whether declaration and delivery may use it.
    pub status: OperatorConnectionStatus,
    /// Advances by one on every change.
    pub revision: i64,
}

impl From<StoredDestination> for DestinationView {
    /// The destination as management returns it; every stored field is
    /// non-secret.
    fn from(stored: StoredDestination) -> Self {
        Self {
            destination_id: stored.destination_id,
            name: stored.name,
            channel: stored.channel,
            status: stored.status,
            revision: stored.revision,
        }
    }
}

/// Insert an active destination; `Ok(None)` when the tenant already has one
/// of that name.
///
/// # Errors
/// Returns the database error when the insert fails, including a foreign-key
/// violation when `channel` names a connection the tenant does not have, or a
/// decode error when the returned row is malformed.
pub async fn insert_destination(
    conn: &mut TenantConn<'_>,
    name: &DestinationName,
    channel: &NotifyChannel,
    attribution: Attribution,
) -> Result<Option<StoredDestination>, SqlxError> {
    let (provider, connection) = channel.connection();
    let row: Option<DestinationRow> = sqlx::query_as(INSERT_SQL)
        .bind(DestinationId::new_v7().as_uuid())
        .bind(name.as_str())
        .bind(<&'static str>::from(provider))
        .bind(connection.as_str())
        .bind(Json(channel))
        .bind(attribution.sub_principal_id.as_uuid())
        .bind(attribution.act_principal_id.as_uuid())
        .fetch_optional(&mut **conn.transaction())
        .await?;
    row.map(DestinationRow::into_stored).transpose()
}

/// Read the destinations of these tenant-unique names, in no order, in one
/// statement however many are named.
///
/// Missing and other-tenant destinations are both absent from the answer.
/// Each row stays share-locked until the caller's transaction ends, so what
/// was read cannot be edited, disabled or removed before that commit.
///
/// # Errors
/// Returns the database error when the read fails, or a decode error.
pub async fn find_destinations(
    conn: &mut TenantConn<'_>,
    names: &[&str],
) -> Result<Vec<StoredDestination>, SqlxError> {
    let rows: Vec<DestinationRow> = sqlx::query_as(FIND_SQL)
        .bind(names)
        .fetch_all(&mut **conn.transaction())
        .await?;
    rows.into_iter().map(DestinationRow::into_stored).collect()
}

/// Read one destination by identity.
///
/// Missing and other-tenant destinations are both `Ok(None)`.
///
/// # Errors
/// Returns the database error when the read fails, or a decode error.
pub async fn get_destination(
    conn: &mut TenantConn<'_>,
    destination_id: DestinationId,
) -> Result<Option<StoredDestination>, SqlxError> {
    let row: Option<DestinationRow> = sqlx::query_as(GET_SQL)
        .bind(destination_id.as_uuid())
        .fetch_optional(&mut **conn.transaction())
        .await?;
    row.map(DestinationRow::into_stored).transpose()
}

/// List the tenant's destinations in name order, resuming after the name
/// `after` and stopping after `limit` rows, or every one without a `limit`.
///
/// # Errors
/// Returns the database error when the read fails, or a decode error.
pub async fn list_destinations(
    conn: &mut TenantConn<'_>,
    after: Option<&DestinationName>,
    limit: Option<i64>,
) -> Result<Vec<StoredDestination>, SqlxError> {
    let rows: Vec<DestinationRow> = sqlx::query_as(LIST_SQL)
        .bind(after.map(DestinationName::as_str))
        .bind(limit)
        .fetch_all(&mut **conn.transaction())
        .await?;
    rows.into_iter().map(DestinationRow::into_stored).collect()
}

/// What removing one destination did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestinationRemoval {
    /// The destination is gone.
    Removed,
    /// The tenant has no such destination.
    Missing,
    /// A Card version still references it. Nothing changed, and the caller's
    /// transaction is aborted and can only roll back.
    Referenced,
}

/// Remove one destination.
///
/// Dispatches keep the target they froze, but a pending one is no longer
/// delivered.
///
/// # Errors
/// Returns the database error when the delete fails for any reason other than
/// a remaining reference.
pub async fn delete_destination(
    conn: &mut TenantConn<'_>,
    destination_id: DestinationId,
) -> Result<DestinationRemoval, SqlxError> {
    match sqlx::query(DELETE_SQL)
        .bind(destination_id.as_uuid())
        .execute(&mut **conn.transaction())
        .await
    {
        Ok(done) if done.rows_affected() == 0 => Ok(DestinationRemoval::Missing),
        Ok(_) => Ok(DestinationRemoval::Removed),
        // PostgreSQL 18 reports a refused RESTRICT as 23001, earlier
        // versions as the general foreign-key violation 23503.
        Err(SqlxError::Database(error))
            if matches!(error.code().as_deref(), Some("23001" | "23503")) =>
        {
            Ok(DestinationRemoval::Referenced)
        }
        Err(error) => Err(error),
    }
}

/// Replace `observed`'s channel and status, advancing its revision.
///
/// Dispatches that already exist keep the target they froze. `Ok(None)` means
/// the destination changed or was removed after `observed` was read, and this
/// call changed nothing.
///
/// # Errors
/// Returns the database error when the update fails, including a foreign-key
/// violation when `channel` names a connection the tenant does not have, or a
/// decode error.
pub async fn update_destination(
    conn: &mut TenantConn<'_>,
    observed: &StoredDestination,
    channel: &NotifyChannel,
    status: OperatorConnectionStatus,
    principal: PrincipalId,
) -> Result<Option<StoredDestination>, SqlxError> {
    let (provider, connection) = channel.connection();
    let row: Option<DestinationRow> = sqlx::query_as(UPDATE_SQL)
        .bind(observed.destination_id.as_uuid())
        .bind(observed.revision)
        .bind(<&'static str>::from(provider))
        .bind(connection.as_str())
        .bind(Json(channel))
        .bind(<&'static str>::from(status))
        .bind(principal.as_uuid())
        .fetch_optional(&mut **conn.transaction())
        .await?;
    row.map(DestinationRow::into_stored).transpose()
}

/// One stored `wyrd.destinations` row.
#[derive(sqlx::FromRow)]
struct DestinationRow {
    /// Identity.
    destination_id: Uuid,
    /// Stored name.
    name: String,
    /// Stored channel.
    channel: Json<NotifyChannel>,
    /// Stored status name.
    status: String,
    /// Stored revision.
    revision: i64,
}

impl DestinationRow {
    /// Decode the row into typed values.
    ///
    /// # Errors
    /// Returns [`SqlxError::Decode`] for a malformed identity, name, or status.
    fn into_stored(self) -> Result<StoredDestination, SqlxError> {
        Ok(StoredDestination {
            destination_id: DestinationId::new(self.destination_id)
                .map_err(|error| SqlxError::Decode(Box::new(error)))?,
            name: DestinationName::new(self.name)
                .map_err(|error| SqlxError::Decode(Box::new(error)))?,
            channel: self.channel.0,
            status: self
                .status
                .parse()
                .map_err(|error| SqlxError::Decode(Box::new(error)))?,
            revision: self.revision,
        })
    }
}

#[cfg(test)]
mod pg_tests {
    use serde_json::Value;
    use sqlx::AssertSqlSafe;
    use sqlx::types::Json;
    use wyrd_dev_fixtures::pg::{PgFixture, plan_indexes};

    use super::{FIND_SQL, GET_SQL, LIST_SQL};
    use crate::queries::operator_connections::pg_tests::assert_seeks_names;

    /// Under the tenant policy, with 20,000 analyzed destinations of another
    /// tenant and 300 of this one, reading one or fifty destinations by name
    /// seeks the tenant name key, and a page, first or continued, reads it in
    /// order. Reading one by ID seeks the primary key. None scans or sorts.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, seeding or `EXPLAIN` fails, or a
    /// plan scans or sorts the destinations.
    #[tokio::test]
    async fn destination_reads_seek_a_tenant_key() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let neighbor = fixture
            .seed_additional_tenant("destination-plan-neighbor")
            .await
            .expect("neighbor tenant");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let mut seed = superuser.acquire().await.expect("seed connection");
        for (tenant, count) in [
            (neighbor.as_uuid(), 20_000),
            (fixture.data_tenant_id().as_uuid(), 300),
        ] {
            sqlx::query(
                "INSERT INTO wyrd.operator_connections
                     (connection_id, data_tenant_id, provider, name, config, secret_ciphertext,
                      secret_version, sub_principal_id, act_principal_id, updated_by,
                      created_at, updated_at)
                 VALUES (gen_random_uuid(), $1, 'slack', 'ops',
                         '{\"provider\":\"slack\",\"workspace_id\":\"T1\"}', '\\x07', 1,
                         gen_random_uuid(), gen_random_uuid(), gen_random_uuid(), now(), now())",
            )
            .bind(tenant)
            .execute(&mut *seed)
            .await
            .expect("connection seeds");
            sqlx::query(
                "INSERT INTO wyrd.destinations
                     (data_tenant_id, destination_id, name, provider, connection_name, channel,
                      sub_principal_id, act_principal_id, updated_by, created_at, updated_at)
                 SELECT $1, gen_random_uuid(), format('alerts-%s', g), 'slack', 'ops',
                        '{\"kind\":\"slack\",\"connection\":\"ops\",\"channel_id\":\"C1\",\"text\":\"t\"}',
                        gen_random_uuid(), gen_random_uuid(), gen_random_uuid(), now(), now()
                   FROM generate_series(1, $2) AS g",
            )
            .bind(tenant)
            .bind(count)
            .execute(&mut *seed)
            .await
            .expect("destinations seed");
        }
        sqlx::query("ANALYZE wyrd.destinations")
            .execute(&mut *seed)
            .await
            .expect("analyze");

        let mut conn = fixture.tenant_conn().await.expect("tenant conn");
        for count in [1, 50] {
            let names: Vec<String> = (1..=count).map(|n| format!("alerts-{n}")).collect();
            let (Json(plan),): (Json<Value>,) =
                sqlx::query_as(AssertSqlSafe(format!("EXPLAIN (FORMAT JSON) {FIND_SQL}")))
                    .bind(&names)
                    .fetch_one(&mut **conn.transaction())
                    .await
                    .expect("named read explains");
            assert_seeks_names(&plan, "destinations_data_tenant_id_name_key");
        }
        let (id,): (uuid::Uuid,) =
            sqlx::query_as("SELECT destination_id FROM wyrd.destinations WHERE name = 'alerts-1'")
                .fetch_one(&mut **conn.transaction())
                .await
                .expect("a seeded destination");
        let (Json(plan),): (Json<Value>,) =
            sqlx::query_as(AssertSqlSafe(format!("EXPLAIN (FORMAT JSON) {GET_SQL}")))
                .bind(id)
                .fetch_one(&mut **conn.transaction())
                .await
                .expect("destination read explains");
        assert_eq!(plan_indexes(&plan, true), ["destinations_pkey"], "{plan}");
        for after in [None, Some("alerts-200")] {
            let (Json(plan),): (Json<Value>,) =
                sqlx::query_as(AssertSqlSafe(format!("EXPLAIN (FORMAT JSON) {LIST_SQL}")))
                    .bind(after)
                    .bind(101_i64)
                    .fetch_one(&mut **conn.transaction())
                    .await
                    .expect("destination page explains");
            assert_eq!(
                plan_indexes(&plan, true),
                ["destinations_data_tenant_id_name_key"],
                "{plan}"
            );
        }
    }
}
