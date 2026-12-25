//! Operator connection persistence: redacted authority plus envelope ciphertext.
//!
//! `wyrd.operator_connections` stores one row per tenant (provider, name). The
//! nonsecret authority is the redacted read shape; the secret is stored only as
//! the [`SealedSecret`] stored-secret envelope the server's facade produced.
//! Every tenant function runs on the caller's [`TenantConn`] under forced RLS
//! and never commits. Writes are fenced on the exact row they were prepared
//! from, so the server seals with no row lock held.
// raw-query grep allowlist: operator connection tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use std::error::Error as StdError;
use std::fmt::{self, Debug, Formatter};

use chrono::{DateTime, Utc};
use sqlx::Error as SqlxError;
use sqlx::types::{Json, Uuid};
use wyrd_runtime::principal::PrincipalId;
use wyrd_spec::auth::Attribution;
use wyrd_spec::ids::{ConnectionName, OperatorConnectionId};
use wyrd_spec::operator_connection::{
    OperatorConnectionConfig, OperatorConnectionStatus, OperatorConnectionView, OperatorProvider,
};

use crate::TenantConn;

/// The redacted view's columns, as a literal for `concat!`.
macro_rules! view_columns {
    () => {
        "connection_id, provider, name, config, status, created_at, updated_at"
    };
}

/// Every column a stored-connection read returns: the view plus the sealed
/// secret, as a literal for `concat!`.
macro_rules! columns {
    () => {
        concat!(view_columns!(), ", secret_ciphertext, secret_version")
    };
}

/// Insert one connection unless its (tenant, provider, name) exists.
const INSERT_SQL: &str = concat!(
    "INSERT INTO wyrd.operator_connections (
         connection_id, data_tenant_id, provider, name, config, status,
         secret_ciphertext, secret_version, sub_principal_id, act_principal_id,
         updated_by, created_at, updated_at
     ) VALUES ($1, wyrd.current_tenant(), $2, $3, $4, 'active', $5, $6, $7, $8, $7,
               statement_timestamp(), statement_timestamp())
     ON CONFLICT (data_tenant_id, provider, name) DO NOTHING
     RETURNING ",
    columns!()
);

/// The tenant's connections in (provider, name) order, resuming after the
/// connection `$1` names and stopping after `$2` rows (all when `NULL`), on
/// the tenant (provider, name) unique index. Connections are never deleted,
/// so a resume key always resolves. Only the redacted view is selected:
/// listing never reads a sealed secret.
const LIST_SQL: &str = concat!(
    "SELECT ",
    view_columns!(),
    " FROM wyrd.operator_connections
      WHERE $1::uuid IS NULL OR (provider, name) > (
                SELECT a.provider, a.name FROM wyrd.operator_connections a
                 WHERE a.connection_id = $1)
      ORDER BY provider, name
      LIMIT $2"
);

/// Read one connection by identity.
const GET_SQL: &str = concat!(
    "SELECT ",
    columns!(),
    " FROM wyrd.operator_connections WHERE connection_id = $1"
);

/// Read one connection by provider and name.
const FIND_SQL: &str = concat!(
    "SELECT ",
    columns!(),
    " FROM wyrd.operator_connections WHERE provider = $1 AND name = $2"
);

/// Read the named connections' redacted views, holding each against change.
/// `$1` and `$2` are aligned provider and name columns.
const FIND_VIEWS_SQL: &str = concat!(
    "SELECT ",
    view_columns!(),
    " FROM wyrd.operator_connections
      WHERE (provider, name) IN (SELECT * FROM UNNEST($1::text[], $2::text[]))
        FOR SHARE"
);

/// Apply one update to the exact row it was prepared from; `NULL` secret
/// parameters keep the stored secret. No row is returned when the stored
/// authority, status, secret version, or envelope changed since that read.
const UPDATE_SQL: &str = concat!(
    "UPDATE wyrd.operator_connections
        SET config = $2, status = $3,
            secret_ciphertext = COALESCE($4, secret_ciphertext),
            secret_version = COALESCE($5, secret_version),
            updated_by = $6, updated_at = statement_timestamp()
      WHERE connection_id = $1
        AND config = $7 AND status = $8
        AND secret_version = $9 AND secret_ciphertext = $10
      RETURNING ",
    columns!()
);

/// The stored-secret envelope of one secret version; never plaintext.
#[derive(Clone, PartialEq, Eq)]
pub struct SealedSecret {
    /// The envelope bytes exactly as stored.
    pub envelope: Vec<u8>,
}

impl Debug for SealedSecret {
    /// Redacting debug: prints only the envelope length.
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("SealedSecret")
            .field("len", &self.envelope.len())
            .finish()
    }
}

/// One stored connection: its redacted view and its sealed secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredConnection {
    /// The redacted read shape.
    pub view: OperatorConnectionView,
    /// The sealed current secret version.
    pub sealed: SealedSecret,
    /// Current secret version; part of the authenticated context.
    pub secret_version: i32,
}

/// A connection to insert.
#[derive(Debug)]
pub struct NewConnection<'a> {
    /// Server-minted identity.
    pub connection_id: OperatorConnectionId,
    /// Immutable name.
    pub name: &'a ConnectionName,
    /// Provider and nonsecret authority.
    pub config: &'a OperatorConnectionConfig,
    /// Sealed first secret version.
    pub sealed: &'a SealedSecret,
    /// First secret version; the sealed context used it.
    pub secret_version: i32,
    /// Verified subject and actor creating the connection; later updates
    /// keep it and record only `updated_by`.
    pub attribution: Attribution,
}

/// A connection update to apply.
#[derive(Debug)]
pub struct ConnectionChange<'a> {
    /// Authority to store.
    pub config: &'a OperatorConnectionConfig,
    /// Status to store.
    pub status: OperatorConnectionStatus,
    /// Replacement secret and its new secret version, when rotated.
    pub secret: Option<(&'a SealedSecret, i32)>,
    /// Updating principal.
    pub principal: PrincipalId,
}

/// Insert a connection; `Ok(None)` when (tenant, provider, name) already exists.
///
/// # Errors
/// Returns the database error when the insert fails, or a decode error when
/// the returned row is malformed.
pub async fn insert_connection(
    conn: &mut TenantConn<'_>,
    new: &NewConnection<'_>,
) -> Result<Option<StoredConnection>, SqlxError> {
    let row: Option<ConnectionRow> = sqlx::query_as(INSERT_SQL)
        .bind(new.connection_id.as_uuid())
        .bind(<&'static str>::from(new.config.provider()))
        .bind(new.name.as_str())
        .bind(Json(new.config))
        .bind(&new.sealed.envelope)
        .bind(new.secret_version)
        .bind(new.attribution.sub_principal_id.as_uuid())
        .bind(new.attribution.act_principal_id.as_uuid())
        .fetch_optional(&mut **conn.transaction())
        .await?;
    row.map(ConnectionRow::into_stored).transpose()
}

/// List the tenant's connections in (provider, name) order as redacted
/// views, after the connection `after` names, up to `limit` rows or all of
/// them when `None`. The sealed secret is never read.
///
/// # Errors
/// Returns the database error when the read fails, or a decode error.
pub async fn list_connections(
    conn: &mut TenantConn<'_>,
    after: Option<OperatorConnectionId>,
    limit: Option<i64>,
) -> Result<Vec<OperatorConnectionView>, SqlxError> {
    let rows: Vec<ViewRow> = sqlx::query_as(LIST_SQL)
        .bind(after.map(|id| id.as_uuid()))
        .bind(limit)
        .fetch_all(&mut **conn.transaction())
        .await?;
    rows.into_iter().map(ViewRow::into_view).collect()
}

/// Read one connection by identity.
///
/// An unknown or other-tenant identity is `Ok(None)`.
///
/// # Errors
/// Returns the database error when the read fails, or a decode error.
pub async fn get_connection(
    conn: &mut TenantConn<'_>,
    connection_id: OperatorConnectionId,
) -> Result<Option<StoredConnection>, SqlxError> {
    let row: Option<ConnectionRow> = sqlx::query_as(GET_SQL)
        .bind(connection_id.as_uuid())
        .fetch_optional(&mut **conn.transaction())
        .await?;
    row.map(ConnectionRow::into_stored).transpose()
}

/// Read one connection by its tenant-unique (provider, name).
///
/// Delivery uses it to open the sealed secret; registration reads only views,
/// through [`find_connection_views`]. Missing and other-tenant connections are both `Ok(None)`.
///
/// # Errors
/// Returns the database error when the read fails, or a decode error.
pub async fn find_connection(
    conn: &mut TenantConn<'_>,
    provider: OperatorProvider,
    name: &ConnectionName,
) -> Result<Option<StoredConnection>, SqlxError> {
    let row: Option<ConnectionRow> = sqlx::query_as(FIND_SQL)
        .bind(<&'static str>::from(provider))
        .bind(name.as_str())
        .fetch_optional(&mut **conn.transaction())
        .await?;
    row.map(ConnectionRow::into_stored).transpose()
}

/// Read the redacted views of these (provider, name) connections, in no
/// order, in one statement however many are named.
///
/// The sealed secret is never read. Missing and other-tenant connections are
/// both absent from the answer. Each row stays share-locked until the caller's
/// transaction ends, so what was read cannot change before that commit.
///
/// # Errors
/// Returns the database error when the read fails, or a decode error.
pub async fn find_connection_views<'n>(
    conn: &mut TenantConn<'_>,
    named: impl IntoIterator<Item = (OperatorProvider, &'n ConnectionName)>,
) -> Result<Vec<OperatorConnectionView>, SqlxError> {
    let (providers, names): (Vec<&'static str>, Vec<&str>) = named
        .into_iter()
        .map(|(provider, name)| (<&'static str>::from(provider), name.as_str()))
        .unzip();
    let rows: Vec<ViewRow> = sqlx::query_as(FIND_VIEWS_SQL)
        .bind(providers)
        .bind(names)
        .fetch_all(&mut **conn.transaction())
        .await?;
    rows.into_iter().map(ViewRow::into_view).collect()
}

/// Apply one update to the connection exactly as `observed` was read.
///
/// A rotated secret replaces the envelope and secret version together;
/// otherwise they are untouched. `Ok(None)` means the row's authority,
/// status, secret version, or envelope changed after `observed` was read: a
/// concurrent write won and this one changed nothing.
///
/// # Errors
/// Returns the database error when the update fails, or a decode error.
pub async fn update_connection(
    conn: &mut TenantConn<'_>,
    observed: &StoredConnection,
    change: &ConnectionChange<'_>,
) -> Result<Option<StoredConnection>, SqlxError> {
    let row: Option<ConnectionRow> = sqlx::query_as(UPDATE_SQL)
        .bind(observed.view.connection_id.as_uuid())
        .bind(Json(change.config))
        .bind(<&'static str>::from(change.status))
        .bind(change.secret.map(|(sealed, _)| sealed.envelope.as_slice()))
        .bind(change.secret.map(|(_, version)| version))
        .bind(change.principal.as_uuid())
        .bind(Json(&observed.view.config))
        .bind(<&'static str>::from(observed.view.status))
        .bind(observed.secret_version)
        .bind(&observed.sealed.envelope)
        .fetch_optional(&mut **conn.transaction())
        .await?;
    row.map(ConnectionRow::into_stored).transpose()
}

/// The redacted columns of one `wyrd.operator_connections` row.
#[derive(sqlx::FromRow)]
struct ViewRow {
    /// Identity.
    connection_id: Uuid,
    /// Stored provider name.
    provider: String,
    /// Stored name.
    name: String,
    /// Stored authority.
    config: Json<OperatorConnectionConfig>,
    /// Stored status name.
    status: String,
    /// Creation time.
    created_at: DateTime<Utc>,
    /// Update time.
    updated_at: DateTime<Utc>,
}

impl ViewRow {
    /// Decode the row into the redacted view.
    ///
    /// # Errors
    /// Returns [`SqlxError::Decode`] for a malformed identity, name, status,
    /// or a provider that disagrees with the stored authority.
    fn into_view(self) -> Result<OperatorConnectionView, SqlxError> {
        let provider: OperatorProvider = stored(self.provider.parse())?;
        let Json(config) = self.config;
        if config.provider() != provider {
            return Err(SqlxError::Decode(
                "operator connection provider disagrees with its config".into(),
            ));
        }
        Ok(OperatorConnectionView {
            connection_id: stored(OperatorConnectionId::new(self.connection_id))?,
            name: stored(ConnectionName::new(self.name))?,
            config,
            status: stored(self.status.parse())?,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

/// One full `wyrd.operator_connections` row: the view plus the sealed secret.
#[derive(sqlx::FromRow)]
struct ConnectionRow {
    /// The redacted columns.
    #[sqlx(flatten)]
    view: ViewRow,
    /// Secret envelope.
    secret_ciphertext: Vec<u8>,
    /// Secret version.
    secret_version: i32,
}

impl ConnectionRow {
    /// Decode the row into typed values.
    ///
    /// # Errors
    /// Returns [`SqlxError::Decode`] when the view columns are malformed.
    fn into_stored(self) -> Result<StoredConnection, SqlxError> {
        Ok(StoredConnection {
            view: self.view.into_view()?,
            sealed: SealedSecret {
                envelope: self.secret_ciphertext,
            },
            secret_version: self.secret_version,
        })
    }
}

/// Map a stored-value parse failure to a decode error.
fn stored<T, E>(value: Result<T, E>) -> Result<T, SqlxError>
where
    E: StdError + Send + Sync + 'static,
{
    value.map_err(|error| SqlxError::Decode(Box::new(error)))
}

#[cfg(test)]
pub(in crate::queries) mod pg_tests {
    use serde_json::Value;
    use sqlx::AssertSqlSafe;
    use sqlx::types::{Json, Uuid};
    use wyrd_dev_fixtures::pg::PgFixture;

    use super::{FIND_VIEWS_SQL, LIST_SQL};

    /// The node types of `plan` and every relation it scans sequentially.
    fn shape(plan: &Value) -> (Vec<Value>, Vec<Value>) {
        let (mut types, mut scans) = (Vec::new(), Vec::new());
        let mut nodes = vec![&plan[0]["Plan"]];
        while let Some(node) = nodes.pop() {
            types.push(node["Node Type"].clone());
            if node["Node Type"] == "Seq Scan" {
                scans.push(node["Relation Name"].clone());
            }
            nodes.extend(node["Plans"].as_array().into_iter().flatten());
        }
        (types, scans)
    }

    /// Assert `plan` reads its table only by seeking `index` on `name`, with
    /// no sequential scan and no sort anywhere.
    ///
    /// # Panics
    /// Panics when the plan scans, sorts, reads another index, or uses the
    /// index without the name.
    pub(in crate::queries) fn assert_seeks_names(plan: &Value, index: &str) {
        let (types, scans) = shape(plan);
        assert!(scans.is_empty(), "{plan}");
        assert!(
            !types
                .iter()
                .any(|kind| kind == "Sort" || kind == "Incremental Sort"),
            "{plan}"
        );
        let mut seeks = Vec::new();
        let mut nodes = vec![&plan[0]["Plan"]];
        while let Some(node) = nodes.pop() {
            if let Some(used) = node["Index Name"].as_str() {
                let on = node["Index Cond"].as_str().unwrap_or_default();
                seeks.push((used, on.contains("(name = ")));
            }
            nodes.extend(node["Plans"].as_array().into_iter().flatten());
        }
        assert!(
            !seeks.is_empty() && seeks.iter().all(|seek| *seek == (index, true)),
            "{plan}"
        );
    }

    /// Under the tenant policy, with 20,000 analyzed connections of another
    /// tenant and 300 of this one, a connection page, first or continued,
    /// reads connections on the tenant (provider, name) key in order, and the
    /// resume key by its primary key: no sequential scan and no sort. Reading
    /// one or fifty connections by name seeks the same key once per name.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, seeding or `EXPLAIN` fails, or a
    /// plan scans or sorts the connections.
    #[tokio::test]
    async fn connection_pages_read_the_tenant_connections_in_key_order() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let neighbor = fixture
            .seed_additional_tenant("operator-plan-neighbor")
            .await
            .expect("neighbor tenant");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let mut seed = superuser.acquire().await.expect("seed connection");
        let mut resume = Uuid::nil();
        for (tenant, count) in [
            (neighbor.as_uuid(), 20_000),
            (fixture.data_tenant_id().as_uuid(), 300),
        ] {
            let ids: Vec<Uuid> = sqlx::query_scalar(
                "INSERT INTO wyrd.operator_connections
                     (connection_id, data_tenant_id, provider, name, config, secret_ciphertext,
                      secret_version, sub_principal_id, act_principal_id, updated_by,
                      created_at, updated_at)
                 SELECT gen_random_uuid(), $1, 'slack', format('ops-%s', g),
                        '{\"provider\":\"slack\",\"workspace_id\":\"T1\"}', '\\x07', 1,
                        gen_random_uuid(), gen_random_uuid(), gen_random_uuid(), now(), now()
                   FROM generate_series(1, $2) AS g
                 RETURNING connection_id",
            )
            .bind(tenant)
            .bind(count)
            .fetch_all(&mut *seed)
            .await
            .expect("connections seed");
            resume = ids[ids.len() / 2];
        }
        sqlx::query("ANALYZE wyrd.operator_connections")
            .execute(&mut *seed)
            .await
            .expect("analyze");

        let mut conn = fixture.tenant_conn().await.expect("tenant conn");
        for after in [None, Some(resume)] {
            let (Json(plan),): (Json<Value>,) =
                sqlx::query_as(AssertSqlSafe(format!("EXPLAIN (FORMAT JSON) {LIST_SQL}")))
                    .bind(after)
                    .bind(101_i64)
                    .fetch_one(&mut **conn.transaction())
                    .await
                    .expect("connection page explains");
            let (types, scans) = shape(&plan);
            assert!(scans.is_empty(), "{plan}");
            assert!(!types.contains(&Value::from("Sort")), "{plan}");
        }
        for count in [1, 50] {
            let names: Vec<String> = (1..=count).map(|n| format!("ops-{n}")).collect();
            let (Json(plan),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
                "EXPLAIN (FORMAT JSON) {FIND_VIEWS_SQL}"
            )))
            .bind(vec!["slack"; names.len()])
            .bind(&names)
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("named read explains");
            assert_seeks_names(
                &plan,
                "operator_connections_data_tenant_id_provider_name_key",
            );
        }
    }
}
