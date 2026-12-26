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

use sqlx::types::{Json, Uuid};
use sqlx::{Error as SqlxError, Postgres, QueryBuilder};
use wyrd_runtime::principal::PrincipalId;
use wyrd_spec::auth::{Attribution, CardPermissionScope};
use wyrd_spec::card::operator::NotifyChannel;
use wyrd_spec::destination::{DestinationReference, DestinationView, MessageSource};
use wyrd_spec::envelope::CardKind;
use wyrd_spec::ids::{CardName, CardUid, DestinationId, DestinationName};
use wyrd_spec::operator_connection::OperatorConnectionStatus;
use wyrd_spec::reference::CardRef;

use crate::TenantConn;
use crate::queries::cards::push_visible_as;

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

/// One Card version's authored reaction that sends to a destination, and its
/// place in the listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredReference {
    /// The Card version and whose message it sends.
    pub reference: DestinationReference,
    /// Digest of the authored reaction, unique within the Card version.
    pub reaction_digest: String,
}

/// List what references one destination, the newest registered Card version
/// first, in one statement: at most `limit` rows after the position `after`.
///
/// Only live Cards inside `visible` (every Card when `None`) are listed. The
/// read walks `card_destination_references_by_destination` in listing order and
/// reads each reference's Card by key until the page is full, so it never
/// sorts. A reader who may see few of the Cards walks further to fill a page,
/// at most the destination's own references.
///
/// # Errors
/// Returns the database error when the read fails, or a decode error when a
/// stored Card identity is malformed.
pub async fn list_destination_references(
    conn: &mut TenantConn<'_>,
    destination_id: DestinationId,
    visible: Option<&[CardPermissionScope]>,
    after: Option<(&CardUid, &str)>,
    limit: i64,
) -> Result<Vec<StoredReference>, SqlxError> {
    let rows: Vec<ReferenceRow> = references_statement("", destination_id, visible, after, limit)
        .build_query_as()
        .fetch_all(&mut **conn.transaction())
        .await?;
    rows.into_iter().map(ReferenceRow::into_stored).collect()
}

/// The [`list_destination_references`] statement, after `prefix` (empty, or
/// `EXPLAIN`).
///
/// The Card is read in a limited `LATERAL`, which PostgreSQL cannot reorder:
/// joined plainly, a narrow `visible` makes it start from the Cards and sort.
fn references_statement(
    prefix: &str,
    destination_id: DestinationId,
    visible: Option<&[CardPermissionScope]>,
    after: Option<(&CardUid, &str)>,
    limit: i64,
) -> QueryBuilder<Postgres> {
    let mut qb = QueryBuilder::new(format!(
        "{prefix}SELECT r.owner_card_uid, r.reaction_digest, r.message IS NOT NULL AS overrides, \
                card.kind, card.name, card.version \
           FROM wyrd.card_destination_references r \
          CROSS JOIN LATERAL (SELECT kind, name, version FROM wyrd.cards \
                               WHERE card_uid = r.owner_card_uid \
                                 AND status NOT IN ('deleted', 'failed', 'expired')"
    ));
    if let Some(visible) = visible {
        push_visible_as(&mut qb, "", visible);
    }
    qb.push(" LIMIT 1) card WHERE r.destination_id = ")
        .push_bind(destination_id.as_uuid());
    if let Some((card_uid, digest)) = after {
        qb.push(" AND (r.owner_card_uid, r.reaction_digest) < (")
            .push_bind(card_uid.as_uuid())
            .push(", ")
            .push_bind(digest.to_owned())
            .push(")");
    }
    qb.push(" ORDER BY r.owner_card_uid DESC, r.reaction_digest DESC LIMIT ")
        .push_bind(limit);
    qb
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

/// One stored reference beside the Card that owns it.
#[derive(sqlx::FromRow)]
struct ReferenceRow {
    /// The Card version.
    owner_card_uid: Uuid,
    /// Digest of the authored reaction.
    reaction_digest: String,
    /// Whether the reaction carries its own message.
    overrides: bool,
    /// Stored Card kind.
    kind: String,
    /// Stored Card name.
    name: String,
    /// Stored Card version.
    version: String,
}

impl ReferenceRow {
    /// Decode the row into typed values.
    ///
    /// # Errors
    /// Returns [`SqlxError::Decode`] for a malformed Card identity.
    fn into_stored(self) -> Result<StoredReference, SqlxError> {
        let kind = CardKind::from_wire_name(&self.kind)
            .ok_or_else(|| SqlxError::Decode(format!("unknown Card kind {}", self.kind).into()))?;
        Ok(StoredReference {
            reference: DestinationReference {
                card_ref: CardRef {
                    kind,
                    name: CardName::new(self.name)
                        .map_err(|error| SqlxError::Decode(Box::new(error)))?,
                    version: self
                        .version
                        .parse()
                        .map_err(|error| SqlxError::Decode(Box::new(error)))?,
                    uid: Some(
                        CardUid::from_uuid(self.owner_card_uid)
                            .map_err(|error| SqlxError::Decode(Box::new(error)))?,
                    ),
                },
                message_source: if self.overrides {
                    MessageSource::Binding
                } else {
                    MessageSource::Destination
                },
            },
            reaction_digest: self.reaction_digest,
        })
    }
}

#[cfg(test)]
mod pg_tests {
    use serde_json::Value;
    use sqlx::AssertSqlSafe;
    use sqlx::types::Json;
    use wyrd_dev_fixtures::pg::{PgFixture, plan_indexes};
    use wyrd_spec::auth::CardPermissionScope;
    use wyrd_spec::envelope::CardKind;
    use wyrd_spec::ids::{CardUid, DestinationId};

    use super::{FIND_SQL, GET_SQL, LIST_SQL, references_statement};
    use crate::queries::operator_connections::pg_tests::assert_seeks_names;

    /// Under the tenant policy, with 20,000 analyzed destinations of another
    /// tenant and 300 of this one, reading one or fifty destinations by name
    /// seeks the tenant name key, and a page, first or continued, reads it in
    /// order. Reading one by ID seeks the primary key. None scans or sorts.
    /// One destination's references, first page or continued, for a reader of
    /// every Card or of one Card family, are read in order from their
    /// destination index, among 20,000 of the tenant's, with their Cards by key.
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
                 SELECT $1,
                        overlay(overlay(md5($1::text || g) placing '7' from 13) placing '8' from 17)::uuid,
                        format('alerts-%s', g), 'slack', 'ops',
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

        for statement in [
            "INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec, spec_hash,
                                     status, sub_principal_id, act_principal_id)
             SELECT overlay(overlay(md5(g::text) placing '7' from 13) placing '8' from 17)::uuid,
                    $1, 'Service', 'owner-' || g, '1.0.0', '{}', 'h', 'active',
                    gen_random_uuid(), gen_random_uuid()
               FROM generate_series(1, 20000) AS g",
            "INSERT INTO wyrd.card_destination_references
                 (data_tenant_id, owner_card_uid, reaction_digest, destination_id)
             SELECT $1, c.card_uid, 'd', d.destination_id
               FROM (SELECT card_uid, row_number() OVER (ORDER BY card_uid) AS n
                       FROM wyrd.cards WHERE data_tenant_id = $1) c
               JOIN (SELECT destination_id, row_number() OVER (ORDER BY name) AS n
                       FROM wyrd.destinations WHERE data_tenant_id = $1) d
                 ON d.n = 1 + c.n % 300",
        ] {
            sqlx::query(statement)
                .bind(fixture.data_tenant_id().as_uuid())
                .execute(&mut *seed)
                .await
                .expect("references seed");
        }
        for table in ["wyrd.cards", "wyrd.card_destination_references"] {
            sqlx::query(AssertSqlSafe(format!("ANALYZE {table}")))
                .execute(&mut *seed)
                .await
                .expect("analyze");
        }
        let id = DestinationId::new(id).expect("destination ID");
        let last = CardUid::from_uuid(uuid::Uuid::now_v7()).expect("Card UID");
        let scoped = [CardPermissionScope::Family {
            kind: CardKind::Service,
            name: "owner-1".parse().expect("Card name"),
        }];
        for (visible, after) in [
            (None, None),
            (None, Some((&last, "d"))),
            (Some(&scoped[..]), None),
            (Some(&scoped[..]), Some((&last, "d"))),
        ] {
            let (Json(plan),): (Json<Value>,) =
                references_statement("EXPLAIN (FORMAT JSON) ", id, visible, after, 51)
                    .build_query_as()
                    .fetch_one(&mut **conn.transaction())
                    .await
                    .expect("references explain");
            let indexes = plan_indexes(&plan, true);
            assert!(
                indexes.contains(&"card_destination_references_by_destination"),
                "{plan}"
            );
            assert_eq!(indexes.len(), 2, "the other index reads Cards: {plan}");
        }
    }
}
