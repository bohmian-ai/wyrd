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
