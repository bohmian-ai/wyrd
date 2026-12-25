//! Operator connection management shared by HTTP and MCP.
//!
//! [`OperatorConnectionControl`] is the one owner of create, list, get,
//! update, disable, and encryption renewal. A create and a list are decided at
//! workspace scope, `connections:write` and `connections:read`; an operation
//! on one connection is decided on that connection. Each decision is staged on the process audit outbox
//! before the operation runs. Secrets are sealed by [`OperatorSecrets`] before
//! any transaction opens, writes are fenced on the exact row they were
//! prepared from, and no operation returns or logs a secret. The notification
//! destinations that send through these connections extend the same owner in
//! [`super::destinations`].

use wyrd_runtime::{Action, Permission};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::OperatorConnectionId;
use wyrd_spec::operator_connection::{
    ConnectionSecret, CreateOperatorConnectionRequest, OperatorConnectionPage,
    OperatorConnectionQuery, OperatorConnectionStatus, OperatorConnectionView,
    UpdateOperatorConnectionRequest,
};
use wyrd_sql::queries::operator_connections::{
    ConnectionChange, NewConnection, get_connection, insert_connection, list_connections,
    update_connection,
};
use zeroize::Zeroizing;

use crate::state::PlatformState;
use wyrd_server_auth::Caller;
use wyrd_server_auth::audit;
use wyrd_server_auth::operators::{OperatorSecrets, SecretIdentity};
use wyrd_server_foundation::registry_db_error;
use wyrd_server_http::DirectoryLimit;

/// Audit operation of a connection create.
const CREATE: &str = "operator_connection.create";
/// Audit operation of a connection list.
const LIST: &str = "operator_connection.list";
/// Audit operation of a connection read.
const GET: &str = "operator_connection.read";
/// Audit operation of a connection update.
const UPDATE: &str = "operator_connection.update";
/// Audit operation of a connection disable.
const DISABLE: &str = "operator_connection.disable";
/// Audit operation of a connection encryption renewal.
const RENEW_ENCRYPTION: &str = "operator_connection.renew_encryption";

/// The not-found refusal for `connection_id`.
fn not_found(connection_id: OperatorConnectionId) -> WyrdError {
    WyrdError::OperatorConnectionNotFound {
        message: "no Operator connection with this ID in the caller's tenant".to_owned(),
        details: serde_json::json!({ "connection_id": connection_id }),
    }
}

/// Serialize a secret into zeroizing plaintext for sealing.
///
/// # Errors
/// Returns [`WyrdError::OperatorConnectionInvalid`] when it cannot serialize.
fn plaintext(secret: &ConnectionSecret) -> Result<Zeroizing<Vec<u8>>, WyrdError> {
    serde_json::to_vec(secret).map(Zeroizing::new).map_err(|_| {
        WyrdError::OperatorConnectionInvalid {
            message: "secret could not be encoded".to_owned(),
            details: serde_json::json!({ "field": "secret" }),
        }
    })
}

/// A change to an existing connection: a typed update, a disable, or an
/// encryption renewal.
enum Change {
    /// PATCH semantics.
    Update(UpdateOperatorConnectionRequest),
    /// DELETE semantics: disable, keep the row.
    Disable,
    /// Reseal the unchanged secret under a fresh DEK; authority, status, and
    /// secret version are kept.
    RenewEncryption,
}

/// Owner of Operator connection management for one request.
pub struct OperatorConnectionControl<'a> {
    /// Server state providing tenant connections, authorization, audit, and keys.
    pub(super) state: &'a PlatformState,
}

impl<'a> OperatorConnectionControl<'a> {
    /// Build the control plane over this process's state.
    pub const fn new(state: &'a PlatformState) -> Self {
        Self { state }
    }

    /// The credential owner.
    fn secrets(&self) -> &OperatorSecrets {
        &self.state.operator_secrets
    }

    /// Create a connection, sealing its secret before the insert opens.
    ///
    /// # Errors
    /// Returns [`WyrdError::OperatorConnectionInvalid`] for an invalid body,
    /// [`WyrdError::PermissionDeniedRbac`] without `connections:write`,
    /// [`WyrdError::OperatorKeyUnavailable`] when the secret cannot be sealed,
    /// [`WyrdError::OperatorConnectionConflict`] when the provider/name exists,
    /// or a registry error.
    pub async fn create(
        &self,
        caller: &Caller,
        request: CreateOperatorConnectionRequest,
    ) -> Result<OperatorConnectionView, WyrdError> {
        let (name, config, secret) = request.split()?;
        let resource = format!("operator_connection:{}/{name}", config.provider());
        self.authorize(caller, &Permission::connections_write(), CREATE, &resource)?;
        let connection_id = OperatorConnectionId::new_v7();
        let identity = SecretIdentity::new(
            caller.data_tenant_id,
            connection_id,
            config.provider(),
            &name,
            1,
        );
        let committed = async {
            let sealed = self.secrets().seal(&identity, &plaintext(&secret)?).await?;
            let mut conn = self
                .state
                .registry_tenant_conn(caller.data_tenant_id)
                .await?;
            let stored = insert_connection(
                &mut conn,
                &NewConnection {
                    connection_id,
                    name: &name,
                    config: &config,
                    sealed: &sealed,
                    secret_version: 1,
                    attribution: caller.attribution(),
                },
            )
            .await
            .map_err(registry_db_error)?;
            conn.commit().await.map_err(registry_db_error)?;
            Ok::<_, WyrdError>(stored)
        }
        .await;
        match committed? {
            Some(stored) => Ok(stored.view),
            None => Err(WyrdError::OperatorConnectionConflict {
                message: format!(
                    "a {} connection named {name} already exists",
                    config.provider()
                ),
                details: serde_json::json!({ "provider": config.provider(), "name": name }),
            }),
        }
    }

    /// List the tenant's connections, redacted, in provider then name order:
    /// every connection without a `limit`, else one page after `after`.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for a page size outside 1–200,
    /// [`WyrdError::PermissionDeniedRbac`] without `connections:read`, or a
    /// registry error.
    pub async fn list(
        &self,
        caller: &Caller,
        query: &OperatorConnectionQuery,
    ) -> Result<OperatorConnectionPage, WyrdError> {
        let limit = DirectoryLimit::new(query.limit)?;
        self.authorize(
            caller,
            &Permission::connections_read(),
            LIST,
            "operator_connections",
        )?;
        let mut conn = self
            .state
            .registry_tenant_conn(caller.data_tenant_id)
            .await?;
        let mut connections = list_connections(&mut conn, query.after, limit.fetch())
            .await
            .map_err(registry_db_error)?;
        conn.commit().await.map_err(registry_db_error)?;
        let next = limit.page(&mut connections, |view| view.connection_id);
        Ok(OperatorConnectionPage { connections, next })
    }

    /// Read one connection, redacted.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] without `connections:read`,
    /// [`WyrdError::OperatorConnectionNotFound`] when the tenant has no such
    /// connection, or a registry error.
    pub async fn get(
        &self,
        caller: &Caller,
        connection_id: OperatorConnectionId,
    ) -> Result<OperatorConnectionView, WyrdError> {
        self.authorize(
            caller,
            &Permission::connection(connection_id, Action::Read),
            GET,
            &format!("operator_connection:{connection_id}"),
        )?;
        let mut conn = self
            .state
            .registry_tenant_conn(caller.data_tenant_id)
            .await?;
        let row = get_connection(&mut conn, connection_id)
            .await
            .map_err(registry_db_error)?;
        conn.commit().await.map_err(registry_db_error)?;
        row.map(|row| row.view)
            .ok_or_else(|| not_found(connection_id))
    }

    /// Apply a typed update: omitted fields keep, a supplied secret replaces
    /// the ciphertext on the same identity with the next secret version.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] without `connections:write`,
    /// [`WyrdError::OperatorConnectionNotFound`],
    /// [`WyrdError::OperatorConnectionInvalid`] for a wrong provider or
    /// invalid value, [`WyrdError::OperatorKeyUnavailable`] when a supplied
    /// secret cannot be sealed, [`WyrdError::OperatorConnectionConflict`]
    /// when a concurrent write changed the connection first, or a registry
    /// error.
    pub async fn update(
        &self,
        caller: &Caller,
        connection_id: OperatorConnectionId,
        request: UpdateOperatorConnectionRequest,
    ) -> Result<OperatorConnectionView, WyrdError> {
        self.change(caller, connection_id, UPDATE, Change::Update(request))
            .await
    }

    /// Disable a connection; the row is kept for lineage and may be
    /// re-enabled by an update.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] without `connections:write`,
    /// [`WyrdError::OperatorConnectionNotFound`], or a registry error.
    pub async fn disable(
        &self,
        caller: &Caller,
        connection_id: OperatorConnectionId,
    ) -> Result<OperatorConnectionView, WyrdError> {
        self.change(caller, connection_id, DISABLE, Change::Disable)
            .await
    }

    /// Renew a connection's encryption: reseal its unchanged secret under a
    /// fresh DEK and nonce, keeping its identity, authority, status, and
    /// secret version. A disabled connection stays disabled.
    ///
    /// This does not change or revoke the credential at its provider; a
    /// leaked or expired credential needs a replacement through
    /// [`Self::update`].
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] without `connections:write`,
    /// [`WyrdError::OperatorConnectionNotFound`],
    /// [`WyrdError::OperatorKeyUnavailable`] when the stored secret cannot be
    /// opened or resealed, [`WyrdError::OperatorConnectionConflict`] when a
    /// concurrent write changed the connection first, or a registry error.
    pub async fn renew_encryption(
        &self,
        caller: &Caller,
        connection_id: OperatorConnectionId,
    ) -> Result<OperatorConnectionView, WyrdError> {
        self.change(
            caller,
            connection_id,
            RENEW_ENCRYPTION,
            Change::RenewEncryption,
        )
        .await
    }

    /// Read, prepare, and store one connection after staging its decision.
    ///
    /// The row is read in its own transaction, a replacement secret is sealed
    /// with no transaction open, and the write is fenced on the authority,
    /// status, secret version, and envelope read, so a key-service wait holds
    /// no row lock. A concurrent change that commits first wins the fence, and
    /// this change is refused rather than applied over the winner.
    ///
    /// # Errors
    /// Returns [`WyrdError::OperatorConnectionConflict`] when a concurrent
    /// change committed first, and the refusals named on [`Self::update`].
    async fn change(
        &self,
        caller: &Caller,
        connection_id: OperatorConnectionId,
        operation: &str,
        change: Change,
    ) -> Result<OperatorConnectionView, WyrdError> {
        self.authorize(
            caller,
            &Permission::connection(connection_id, Action::Write),
            operation,
            &format!("operator_connection:{connection_id}"),
        )?;
        let tenant = caller.data_tenant_id;
        let mut conn = self.state.registry_tenant_conn(tenant).await?;
        let current = get_connection(&mut conn, connection_id)
            .await
            .map_err(registry_db_error)?;
        conn.commit().await.map_err(registry_db_error)?;
        let current = current.ok_or_else(|| not_found(connection_id))?;
        let update = match &change {
            Change::Disable => wyrd_spec::operator_connection::ConnectionUpdate {
                config: current.view.config.clone(),
                secret: None,
                status: Some(OperatorConnectionStatus::Disabled),
            },
            Change::RenewEncryption => wyrd_spec::operator_connection::ConnectionUpdate {
                config: current.view.config.clone(),
                secret: None,
                status: None,
            },
            Change::Update(request) => request.clone().apply(current.view.config.clone())?,
        };
        let (sealed, secret_version) = match (&change, &update.secret) {
            (Change::RenewEncryption, _) => (
                Some(self.secrets().renew(tenant, &current).await?),
                current.secret_version,
            ),
            (_, Some(secret)) => {
                let next = current.secret_version + 1;
                let sealed = self
                    .secrets()
                    .seal(
                        &SecretIdentity::of(tenant, &current.view, next),
                        &plaintext(secret)?,
                    )
                    .await?;
                (Some(sealed), next)
            }
            (_, None) => (None, current.secret_version),
        };
        let mut conn = self.state.registry_tenant_conn(tenant).await?;
        let stored = update_connection(
            &mut conn,
            &current,
            &ConnectionChange {
                config: &update.config,
                status: update.status.unwrap_or(current.view.status),
                secret: sealed.as_ref().map(|sealed| (sealed, secret_version)),
                principal: caller.principal.id,
            },
        )
        .await
        .map_err(registry_db_error)?;
        conn.commit().await.map_err(registry_db_error)?;
        stored
            .map(|stored| stored.view)
            .ok_or_else(|| WyrdError::OperatorConnectionConflict {
                message: "the Operator connection changed concurrently; read it again and retry"
                    .to_owned(),
                details: serde_json::json!({ "connection_id": connection_id }),
            })
    }

    /// Evaluate `required` and stage the decision on the process audit outbox
    /// before the operation runs.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] when the caller lacks
    /// `required`.
    pub(super) fn authorize(
        &self,
        caller: &Caller,
        required: &Permission,
        operation: &str,
        resource: &str,
    ) -> Result<(), WyrdError> {
        audit::authorize(
            &self.state.auth,
            self.state.bifrost.scribe_outbox(),
            caller,
            required,
            operation,
            resource,
        )
    }
}

/// Postgres-backed proofs for the redacted Operator connection directory.
#[cfg(test)]
pub(super) mod pg_tests {
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_runtime::Permission;
    use wyrd_spec::error::WyrdError;
    use wyrd_spec::ids::OperatorConnectionId;
    use wyrd_spec::operator_connection::OperatorConnectionQuery;

    use super::OperatorConnectionControl;
    use crate::state::test_support::{StatementLog, fixture_state};
    use wyrd_server_auth::Caller;

    /// Insert `count` Slack connections named `ops-<from>`… into the fixture
    /// tenant, past the row policy and the sealing they never need here.
    ///
    /// # Panics
    /// Panics when the insert fails.
    pub(in crate::operators) async fn seed(fixture: &PgFixture, from: i32, count: i32) {
        let superuser = fixture.superuser_pool().expect("superuser pool");
        sqlx::query(
            "INSERT INTO wyrd.operator_connections
                 (connection_id, data_tenant_id, provider, name, config, secret_ciphertext,
                  secret_version, sub_principal_id, act_principal_id, updated_by,
                  created_at, updated_at)
             SELECT id, $1, 'slack', format('ops-%s', lpad((g + $2 - 1)::text, 3, '0')),
                    '{\"provider\":\"slack\",\"workspace_id\":\"T1\"}', '\\x07', 1,
                    gen_random_uuid(), gen_random_uuid(), gen_random_uuid(), now(), now()
               FROM unnest($3::uuid[]) WITH ORDINALITY AS seeded(id, g)",
        )
        .bind(fixture.data_tenant_id().as_uuid())
        .bind(from)
        .bind((0..count).map(|_| uuid::Uuid::now_v7()).collect::<Vec<_>>())
        .execute(&superuser)
        .await
        .expect("connections seed");
    }

    /// A user of the fixture tenant holding exactly `permissions`.
    pub(in crate::operators) fn caller(fixture: &PgFixture, permissions: &[Permission]) -> Caller {
        let tenant = fixture.data_tenant_id();
        Caller {
            data_tenant_id: tenant,
            principal: wyrd_runtime::Principal::new(
                wyrd_spec::auth::PrincipalId::new(uuid::Uuid::now_v7()),
                wyrd_runtime::PrincipalKind::User,
                tenant,
                wyrd_runtime::PermissionSet::from_iter(permissions.iter().cloned()),
            ),
            request_id: wyrd_spec::request_id::RequestId::now_v7(),
            delegation_chain: Vec::new(),
            executed_by: None,
        }
    }

    /// A connection page is one redacted read whether the tenant has one
    /// connection or fifty; continuation reaches every connection once in
    /// provider/name order; no page size still answers the complete list
    /// the client, CLI and MCP rely on; and a refused page size or caller
    /// reads nothing.
    #[tokio::test]
    async fn connection_pages_are_one_read_at_any_size() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let state = fixture_state(&fixture);
        let reader = caller(&fixture, &[Permission::connections_read()]);
        let control = OperatorConnectionControl::new(&state);
        let page = |limit: Option<u32>, after: Option<OperatorConnectionId>| {
            OperatorConnectionQuery { limit, after }
        };
        let reads = |log: &StatementLog| log.naming(&["wyrd.operator_connections"]).len();

        seed(&fixture, 0, 1).await;
        let (one, log) = StatementLog::capture(control.list(&reader, &page(Some(20), None))).await;
        let one = one.expect("one-connection page");
        assert_eq!(reads(&log), 1, "{:?}", log.0);
        assert_eq!((one.connections.len(), one.next), (1, None));

        seed(&fixture, 1, 49).await;
        let (first, log) =
            StatementLog::capture(control.list(&reader, &page(Some(20), None))).await;
        let first = first.expect("first page");
        assert_eq!(reads(&log), 1, "{:?}", log.0);
        assert_eq!(first.connections.len(), 20);
        let (rest, log) =
            StatementLog::capture(control.list(&reader, &page(Some(40), first.next))).await;
        let rest = rest.expect("last page");
        assert_eq!(reads(&log), 1, "{:?}", log.0);
        assert_eq!((rest.connections.len(), rest.next), (30, None));
        let names: Vec<String> = first
            .connections
            .iter()
            .chain(&rest.connections)
            .map(|view| view.name.to_string())
            .collect();
        let expected: Vec<String> = (0..50).map(|index| format!("ops-{index:03}")).collect();
        assert_eq!(names, expected);

        let (all, log) = StatementLog::capture(control.list(&reader, &page(None, None))).await;
        let all = all.expect("complete list");
        assert_eq!(reads(&log), 1, "{:?}", log.0);
        assert_eq!((all.connections.len(), all.next), (50, None));

        for limit in [0, 201] {
            let (refused, log) =
                StatementLog::capture(control.list(&reader, &page(Some(limit), None))).await;
            assert!(
                matches!(refused, Err(WyrdError::Validation { .. })),
                "{refused:?}"
            );
            assert_eq!(reads(&log), 0, "{:?}", log.0);
        }
        let (denied, log) =
            StatementLog::capture(control.list(&caller(&fixture, &[]), &page(Some(20), None)))
                .await;
        assert!(
            matches!(denied, Err(WyrdError::PermissionDeniedRbac { .. })),
            "{denied:?}"
        );
        assert_eq!(reads(&log), 0, "{:?}", log.0);
    }
}
