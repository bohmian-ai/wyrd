//! Workspace notification destination management.
//!
//! Extends [`OperatorConnectionControl`], the owner of the connections
//! destinations send through. Creating a destination and listing them are
//! decided at workspace scope, every other operation on the one destination.
//! Attaching a connection, on create or when an edit selects another one,
//! also needs `connections:use` on that connection. Nothing here opens or
//! returns a credential, and sending belongs to the delivery owner.

use wyrd_runtime::{Action, Permission};
use wyrd_spec::card::operator::NotifyChannel;
use wyrd_spec::destination::{
    CreateDestinationRequest, DestinationPage, DestinationQuery, DestinationView,
    UpdateDestinationRequest,
};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::DestinationId;
use wyrd_spec::operator_connection::OperatorConnectionStatus;
use wyrd_sql::TenantConn;
use wyrd_sql::queries::destinations::{
    DestinationRemoval, delete_destination, get_destination, insert_destination, list_destinations,
    update_destination,
};
use wyrd_sql::queries::operator_connections::find_connection_views;

use super::service::OperatorConnectionControl;
use wyrd_server_auth::Caller;
use wyrd_server_foundation::registry_db_error;
use wyrd_server_http::DirectoryLimit;

/// Destinations on a page whose request names no `limit`.
const DEFAULT_PAGE_SIZE: u32 = 100;
/// Audit operation of a destination create.
const CREATE: &str = "destination.create";
/// Audit operation of a destination list.
const LIST: &str = "destination.list";
/// Audit operation of a destination read.
const GET: &str = "destination.read";
/// Audit operation of a destination update.
const UPDATE: &str = "destination.update";
/// Audit operation of a destination delete.
const DELETE: &str = "destination.delete";

/// The not-found refusal for `destination_id`.
fn not_found(destination_id: DestinationId) -> WyrdError {
    WyrdError::DestinationNotFound {
        message: "no notification destination with this ID in the caller's workspace".to_owned(),
        details: serde_json::json!({ "destination_id": destination_id }),
    }
}

/// The refusal of a change prepared from a revision that is no longer stored.
fn changed(destination_id: DestinationId) -> WyrdError {
    WyrdError::DestinationConflict {
        message: "the notification destination changed; read it again and retry".to_owned(),
        details: serde_json::json!({ "destination_id": destination_id }),
    }
}

impl OperatorConnectionControl<'_> {
    /// Create an active destination.
    ///
    /// # Errors
    /// Returns [`WyrdError::SpecInvalidOperator`] for blank routing or a
    /// malformed message, [`WyrdError::PermissionDeniedRbac`] without
    /// workspace `destinations:write` or `connections:use` on the connection,
    /// [`WyrdError::SpecOperatorConnectionUnavailable`] when that connection
    /// is missing or disabled, [`WyrdError::DestinationConflict`] when the
    /// name exists, or a registry error.
    pub async fn create_destination(
        &self,
        caller: &Caller,
        request: CreateDestinationRequest,
    ) -> Result<DestinationView, WyrdError> {
        let CreateDestinationRequest { name, channel } = request;
        channel.validate("channel", None, None)?;
        self.authorize(
            caller,
            &Permission::destinations_write(),
            CREATE,
            &format!("destination:{name}"),
        )?;
        let mut conn = self
            .state
            .registry_tenant_conn(caller.data_tenant_id)
            .await?;
        self.attach(&mut conn, caller, &channel, CREATE).await?;
        let stored = insert_destination(&mut conn, &name, &channel, caller.attribution())
            .await
            .map_err(registry_db_error)?;
        conn.commit().await.map_err(registry_db_error)?;
        stored
            .map(DestinationView::from)
            .ok_or_else(|| WyrdError::DestinationConflict {
                message: format!("a notification destination named {name} already exists"),
                details: serde_json::json!({ "name": name }),
            })
    }

    /// List one page of the workspace's destinations in name order, after
    /// `after`: 100 without a `limit`.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for a page size outside 1–200,
    /// [`WyrdError::PermissionDeniedRbac`] without workspace
    /// `destinations:read`, or a registry error.
    pub async fn list_destinations(
        &self,
        caller: &Caller,
        query: &DestinationQuery,
    ) -> Result<DestinationPage, WyrdError> {
        let limit = DirectoryLimit::new(Some(query.limit.unwrap_or(DEFAULT_PAGE_SIZE)))?;
        self.authorize(
            caller,
            &Permission::destinations_read(),
            LIST,
            "destinations",
        )?;
        let mut conn = self
            .state
            .registry_tenant_conn(caller.data_tenant_id)
            .await?;
        let mut rows = list_destinations(&mut conn, query.after.as_ref(), limit.fetch())
            .await
            .map_err(registry_db_error)?;
        conn.commit().await.map_err(registry_db_error)?;
        let next = limit.page(&mut rows, |row| row.name.clone());
        Ok(DestinationPage {
            destinations: rows.into_iter().map(DestinationView::from).collect(),
            next,
        })
    }

    /// Read one destination.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] without
    /// `destinations:read` on it, [`WyrdError::DestinationNotFound`] when the
    /// workspace has no such destination, or a registry error.
    pub async fn get_destination(
        &self,
        caller: &Caller,
        destination_id: DestinationId,
    ) -> Result<DestinationView, WyrdError> {
        self.authorize_destination(caller, destination_id, Action::Read, GET)?;
        let mut conn = self
            .state
            .registry_tenant_conn(caller.data_tenant_id)
            .await?;
        let row = get_destination(&mut conn, destination_id)
            .await
            .map_err(registry_db_error)?;
        conn.commit().await.map_err(registry_db_error)?;
        row.map(DestinationView::from)
            .ok_or_else(|| not_found(destination_id))
    }

    /// Replace a destination's target, default message, or status, keeping
    /// every omitted field.
    ///
    /// Dispatches created earlier keep the target and message they froze;
    /// disabling refuses their next attempt.
    ///
    /// # Errors
    /// Returns [`WyrdError::SpecInvalidOperator`] for blank routing or a
    /// malformed message, [`WyrdError::PermissionDeniedRbac`] without
    /// `destinations:write` on it or, when the edit selects another
    /// connection, `connections:use` on that connection,
    /// [`WyrdError::DestinationNotFound`],
    /// [`WyrdError::SpecOperatorConnectionUnavailable`] when the newly
    /// selected connection is missing or disabled,
    /// [`WyrdError::DestinationConflict`] when the destination is no longer at
    /// the request's revision, or a registry error.
    pub async fn update_destination(
        &self,
        caller: &Caller,
        destination_id: DestinationId,
        request: UpdateDestinationRequest,
    ) -> Result<DestinationView, WyrdError> {
        if let Some(channel) = &request.channel {
            channel.validate("channel", None, None)?;
        }
        self.authorize_destination(caller, destination_id, Action::Write, UPDATE)?;
        let mut conn = self
            .state
            .registry_tenant_conn(caller.data_tenant_id)
            .await?;
        let stored = get_destination(&mut conn, destination_id)
            .await
            .map_err(registry_db_error)?
            .ok_or_else(|| not_found(destination_id))?;
        if stored.revision != request.revision {
            return Err(changed(destination_id));
        }
        let channel = request.channel.as_ref().unwrap_or(&stored.channel);
        if channel.connection() != stored.channel.connection() {
            self.attach(&mut conn, caller, channel, UPDATE).await?;
        }
        let updated = update_destination(
            &mut conn,
            &stored,
            channel,
            request.status.unwrap_or(stored.status),
            caller.principal.id,
        )
        .await
        .map_err(registry_db_error)?;
        conn.commit().await.map_err(registry_db_error)?;
        updated
            .map(DestinationView::from)
            .ok_or_else(|| changed(destination_id))
    }

    /// Remove a destination no Card version references.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] without
    /// `destinations:write` on it, [`WyrdError::DestinationNotFound`],
    /// [`WyrdError::DestinationInUse`] while a Card version references it, or
    /// a registry error.
    pub async fn delete_destination(
        &self,
        caller: &Caller,
        destination_id: DestinationId,
    ) -> Result<(), WyrdError> {
        self.authorize_destination(caller, destination_id, Action::Write, DELETE)?;
        let mut conn = self
            .state
            .registry_tenant_conn(caller.data_tenant_id)
            .await?;
        match delete_destination(&mut conn, destination_id)
            .await
            .map_err(registry_db_error)?
        {
            DestinationRemoval::Removed => conn.commit().await.map_err(registry_db_error),
            DestinationRemoval::Missing => Err(not_found(destination_id)),
            DestinationRemoval::Referenced => Err(WyrdError::DestinationInUse {
                message: "a Card version still references this notification destination".to_owned(),
                details: serde_json::json!({ "destination_id": destination_id }),
            }),
        }
    }

    /// Require `action` on exactly `destination_id`.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] without that grant.
    fn authorize_destination(
        &self,
        caller: &Caller,
        destination_id: DestinationId,
        action: Action,
        operation: &str,
    ) -> Result<(), WyrdError> {
        self.authorize(
            caller,
            &Permission::destination(destination_id, action),
            operation,
            &format!("destination:{destination_id}"),
        )
    }

    /// Require `connections:use` on the connection `channel` names, then that
    /// it is active.
    ///
    /// A connection the workspace does not have needs the workspace-wide
    /// grant, so its absence is reported only to a caller who may use every
    /// connection. The connection stays share-locked until `conn` ends.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] without the grant,
    /// [`WyrdError::SpecOperatorConnectionUnavailable`] when the connection is
    /// missing, disabled, or of another provider, or a registry error.
    async fn attach(
        &self,
        conn: &mut TenantConn<'_>,
        caller: &Caller,
        channel: &NotifyChannel,
        operation: &str,
    ) -> Result<(), WyrdError> {
        let (provider, name) = channel.connection();
        let found = find_connection_views(conn, [(provider, name)])
            .await
            .map_err(registry_db_error)?
            .pop();
        let (required, resource) = found.as_ref().map_or_else(
            || (Permission::connections_use(), "connections".to_owned()),
            |view| {
                (
                    Permission::connection(view.connection_id, Action::Use),
                    format!("connection:{}", view.connection_id),
                )
            },
        );
        self.authorize(caller, &required, operation, &resource)?;
        match found {
            Some(view) if view.status == OperatorConnectionStatus::Active => Ok(()),
            _ => Err(WyrdError::SpecOperatorConnectionUnavailable {
                message: format!("no active {provider} connection named {name}"),
                details: serde_json::json!({ "provider": provider, "connection": name }),
            }),
        }
    }
}

/// Postgres-backed proof of the destination directory's read cost.
#[cfg(test)]
mod pg_tests {
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_runtime::Permission;
    use wyrd_spec::destination::DestinationQuery;
    use wyrd_spec::ids::DestinationName;

    use super::OperatorConnectionControl;
    use crate::operators::service::pg_tests::{caller, seed};
    use crate::state::test_support::{StatementLog, fixture_state};

    /// Point `count` destinations named `alerts-<from>`… at the fixture
    /// tenant's connection `ops-000`.
    ///
    /// # Panics
    /// Panics when the insert fails.
    async fn seed_destinations(fixture: &PgFixture, from: i32, count: i32) {
        sqlx::query(
            "INSERT INTO wyrd.destinations
                 (data_tenant_id, destination_id, name, provider, connection_name, channel,
                  sub_principal_id, act_principal_id, updated_by, created_at, updated_at)
             SELECT $1, id, format('alerts-%s', lpad((g + $2 - 1)::text, 3, '0')), 'slack',
                    'ops-000',
                    '{\"kind\":\"slack\",\"connection\":\"ops-000\",\"channel_id\":\"C1\",\"text\":\"t\"}',
                    gen_random_uuid(), gen_random_uuid(), gen_random_uuid(), now(), now()
               FROM unnest($3::uuid[]) WITH ORDINALITY AS seeded(id, g)",
        )
        .bind(fixture.data_tenant_id().as_uuid())
        .bind(from)
        .bind((0..count).map(|_| uuid::Uuid::now_v7()).collect::<Vec<_>>())
        .execute(&fixture.superuser_pool().expect("superuser pool"))
        .await
        .expect("destinations seed");
    }

    /// A destination page is one read whether the workspace has one
    /// destination or fifty, and continuation by name reaches each once.
    #[tokio::test]
    async fn destination_pages_are_one_read_at_any_size() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let state = fixture_state(&fixture);
        let reader = caller(&fixture, &[Permission::destinations_read()]);
        let control = OperatorConnectionControl::new(&state);
        let page = |limit: u32, after: Option<DestinationName>| DestinationQuery {
            limit: Some(limit),
            after,
        };
        // Every statement naming either table: a per-row connection read
        // would count here too.
        let reads = |log: &StatementLog| {
            log.naming(&["wyrd.destinations", "wyrd.operator_connections"])
                .len()
        };

        seed(&fixture, 0, 1).await;
        seed_destinations(&fixture, 0, 1).await;
        let (one, log) =
            StatementLog::capture(control.list_destinations(&reader, &page(20, None))).await;
        let one = one.expect("one-destination page");
        assert_eq!(reads(&log), 1, "{:?}", log.0);
        assert_eq!((one.destinations.len(), one.next), (1, None));
        let id = one.destinations[0].destination_id;
        let (read, log) = StatementLog::capture(control.get_destination(&reader, id)).await;
        assert_eq!(read.expect("the destination").destination_id, id);
        assert_eq!(reads(&log), 1, "{:?}", log.0);

        seed_destinations(&fixture, 1, 49).await;
        let (first, log) =
            StatementLog::capture(control.list_destinations(&reader, &page(20, None))).await;
        let first = first.expect("first page");
        assert_eq!(reads(&log), 1, "{:?}", log.0);
        let (rest, log) =
            StatementLog::capture(control.list_destinations(&reader, &page(40, first.next))).await;
        let rest = rest.expect("last page");
        assert_eq!(reads(&log), 1, "{:?}", log.0);
        assert_eq!((rest.destinations.len(), rest.next), (30, None));
        let names: Vec<String> = first
            .destinations
            .iter()
            .chain(&rest.destinations)
            .map(|view| view.name.to_string())
            .collect();
        let expected: Vec<String> = (0..50).map(|index| format!("alerts-{index:03}")).collect();
        assert_eq!(names, expected);

        // One known destination is one read beside fifty others.
        let (read, log) = StatementLog::capture(
            control.get_destination(&reader, rest.destinations[29].destination_id),
        )
        .await;
        assert_eq!(read.expect("one destination").name.as_str(), "alerts-049");
        assert_eq!(reads(&log), 1, "{:?}", log.0);

        // A request without a limit is bounded too, and `next` alone continues it.
        seed_destinations(&fixture, 50, 70).await;
        let unlimited = |after| DestinationQuery { limit: None, after };
        let first = control
            .list_destinations(&reader, &unlimited(None))
            .await
            .expect("default page");
        assert_eq!(first.destinations.len(), 100);
        assert_eq!(first.next.as_ref().expect("more").as_str(), "alerts-099");
        let rest = control
            .list_destinations(&reader, &unlimited(first.next))
            .await
            .expect("rest of the default page");
        assert_eq!((rest.destinations.len(), rest.next), (20, None));
        assert_eq!(rest.destinations[0].name.as_str(), "alerts-100");
    }
}
