//! Tokenless read authority for scoped tenant SYSTEM reads of retained
//! Bifrost tables.
//!
//! [`SystemReadAuthority::resolve`] turns a tenant's SYSTEM principal id into
//! an authorized Oracle query context whose only permissions are
//! `bifrost_query:read` grants scoped by registered table UID to exactly the
//! tables the caller reads (plus parent visibility for managed
//! `bifrost.verification` tables). No token is minted or verified; Oracle's
//! table authorization enforces and audits every read under it like any
//! caller's.

use std::sync::Arc;

use bifrost_oracle::catalog::{BifrostCatalogError, TableRef};
use bifrost_oracle::namespaces::BifrostNamespace;
use bifrost_oracle::oracle::{AuthorizedQueryContext, ServedSubject};
use vala_sql::queries::olap_catalog::get_by_fqn;
use wyrd_runtime::permission::{EffectivePermissions, PermissionSet};
use wyrd_runtime::principal::{Principal, PrincipalId, PrincipalKind};
use wyrd_runtime::{
    AcceptedAuthority, Action, BifrostPermissionScope, BifrostTableScope, Permission,
    PermissionScope,
};
use wyrd_server_bifrost::Bifrost;
use wyrd_server_foundation::ServerPostgres;
use wyrd_spec::DataTenantId;
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::api::AuthMethod;
use wyrd_spec::vala::error::BifrostError;

/// Why a SYSTEM read authority cannot be built for a run.
#[derive(Debug, thiserror::Error)]
pub enum SystemReadAuthorityError {
    /// The tenant has no active SYSTEM principal with a `UUIDv7` id.
    #[error("the tenant has no active System principal")]
    SystemPrincipalMissing,
    /// Reading an input table's registered identity failed.
    #[error("the System read authority is unavailable: {0}")]
    Unavailable(String),
    /// The authorized context's tenant invariant does not hold.
    #[error(transparent)]
    Context(#[from] BifrostError),
}

/// A tenant SYSTEM principal authorized to read exactly one operation's input
/// tables.
///
/// The principal is credentialless and role-free, carries an empty Card
/// scope, and holds one `bifrost_query:read` grant per input table the tenant
/// has registered, scoped to that table's UID. When a table is a managed
/// `bifrost.verification` table it also holds tenant-wide execution read,
/// the parent visibility those rows require; a caller-facing read checks the
/// caller's own access to the execution's parent before this read. It never
/// carries a general query grant or any write scope, and it is never issued
/// as a token.
#[derive(Debug, Clone)]
pub struct SystemReadAuthority {
    /// The SYSTEM principal's authorized query context for one tenant.
    context: AuthorizedQueryContext,
}

impl SystemReadAuthority {
    /// Authorize `principal` to read `tables` in `tenant`.
    ///
    /// Each table's registered UID comes from this process's Bifrost catalog
    /// cache when the pod runs Scribe or Oracle, and otherwise from one short
    /// read of the tenant's catalog row. A table the tenant has not registered
    /// yet gets no grant, so a read of it stays not-found; nothing is created
    /// or registered.
    ///
    /// # Errors
    /// Returns [`SystemReadAuthorityError::SystemPrincipalMissing`] when
    /// `principal` is absent or not `UUIDv7`,
    /// [`SystemReadAuthorityError::Unavailable`] when a table identity cannot
    /// be read or is malformed, and [`SystemReadAuthorityError::Context`] when
    /// the context's tenant invariant fails.
    pub async fn resolve(
        bifrost: &Bifrost,
        postgres: &ServerPostgres,
        tenant: DataTenantId,
        principal: Option<PrincipalId>,
        tables: &[TableRef],
    ) -> Result<Self, SystemReadAuthorityError> {
        let principal = principal
            .filter(|id| id.as_uuid().get_version_num() == 7)
            .ok_or(SystemReadAuthorityError::SystemPrincipalMissing)?;
        let mut grants = Vec::new();
        for table in tables {
            let Some(table_uid) = Self::table_uid(bifrost, postgres, tenant, table).await? else {
                continue;
            };
            let (catalog, schema) = table
                .namespace
                .as_str()
                .split_once('.')
                .unwrap_or(("bifrost", table.namespace.as_str()));
            grants.push(Permission {
                resource: wyrd_runtime::Resource::BifrostQuery,
                action: Action::Read,
                scope: PermissionScope::Bifrost(BifrostPermissionScope::Table(BifrostTableScope {
                    catalog: catalog.to_owned(),
                    schema: schema.to_owned(),
                    table_uid,
                })),
            });
        }
        // Managed verification rows are visible only through their trusted
        // parent; a fixed SYSTEM read of them reads every provable parent.
        if tables
            .iter()
            .any(|table| table.namespace == BifrostNamespace::Verification)
        {
            grants.push(Permission::executions_read_any());
        }
        let principal = Principal::new(
            principal,
            PrincipalKind::System,
            tenant,
            PermissionSet::from_iter(grants),
        );
        let context = AuthorizedQueryContext::try_new(
            principal,
            tenant,
            RequestId::now_v7(),
            None,
            AuthMethod::Internal,
            Permission::bifrost_query_read(),
        )?;
        Ok(Self { context })
    }

    /// The registered UID of `table` in `tenant`, or `None` when unregistered.
    ///
    /// Also the identity an experiment output binding is checked against when
    /// it is admitted and when its rows are counted.
    ///
    /// # Errors
    /// Returns [`SystemReadAuthorityError::Unavailable`] when the catalog read
    /// fails or the stored UID is malformed.
    pub async fn table_uid(
        bifrost: &Bifrost,
        postgres: &ServerPostgres,
        tenant: DataTenantId,
        table: &TableRef,
    ) -> Result<Option<uuid::Uuid>, SystemReadAuthorityError> {
        let unavailable = |error: &dyn std::fmt::Display| {
            SystemReadAuthorityError::Unavailable(error.to_string())
        };
        if let Some(catalog) = bifrost.catalog() {
            return match catalog.table_uid(table, tenant).await {
                Ok(uid) => Ok(Some(uuid::Uuid::from_bytes(*uid.as_bytes()))),
                Err(BifrostCatalogError::TableNotFound(_)) => Ok(None),
                Err(error) => Err(unavailable(&error)),
            };
        }
        let mut conn = postgres
            .vala()
            .tenant_conn(tenant)
            .await
            .map_err(|error| unavailable(&error))?;
        let row = get_by_fqn(&mut conn, &table.fqn())
            .await
            .map_err(|error| unavailable(&error))?;
        row.map(|row| uuid::Uuid::from_slice(&row.table_uid))
            .transpose()
            .map_err(|error| unavailable(&error))
    }

    /// Record every read under this authority as served for the run's
    /// accepted subject, with SYSTEM as actor and the accepted
    /// initiator-first delegation chain as its history.
    ///
    /// Attribution only: the reads stay authorized by the SYSTEM principal's
    /// narrow table grants, never by the subject's permissions or the chain.
    /// The chain rides on the query context, so a read forwarded to a peer
    /// Oracle records the same history.
    #[must_use]
    pub fn serving(self, accepted: &AcceptedAuthority) -> Self {
        Self {
            context: self
                .context
                .serving(ServedSubject {
                    id: accepted.principal.id,
                    kind: accepted.principal.kind.tag(),
                })
                .with_delegation_chain(accepted.delegation_chain.clone()),
        }
    }

    /// This authority reading only the `bifrost.verification` rows whose
    /// parent `caller` may read, for a caller-facing read that returns rows of
    /// many executions. Table grants are unchanged.
    #[must_use]
    pub fn limited_to_executions_of(mut self, caller: &EffectivePermissions) -> Self {
        let executions = Permission::executions_read_any();
        let mut ceiling = vec![Permission::bifrost_query_read()];
        match caller.card_objects(&executions.resource, &executions.action) {
            None => ceiling.push(executions),
            Some(objects) => ceiling.extend(
                objects
                    .into_iter()
                    .map(|object| executions.at(PermissionScope::Card(object))),
            ),
        }
        let principal = &mut self.context.principal;
        principal.effective_permissions = std::mem::take(&mut principal.effective_permissions)
            .restricted_by(Arc::new(PermissionSet::from_iter(ceiling)));
        self
    }

    /// This authority under a fresh request identity, for one more statement
    /// that may run concurrently with others under the same grants.
    ///
    /// Oracle registers each running statement by tenant and request id and
    /// refuses a duplicate, so statements running at once must not share one.
    /// Grants, attribution, and delegation history are unchanged.
    #[must_use]
    pub fn for_statement(&self) -> Self {
        let mut context = self.context.clone();
        context.request_id = RequestId::now_v7();
        Self { context }
    }

    /// The SYSTEM principal's authorized query context.
    #[must_use]
    pub const fn context(&self) -> &AuthorizedQueryContext {
        &self.context
    }

    /// Consume the authority into its authorized query context.
    #[must_use]
    pub fn into_context(self) -> AuthorizedQueryContext {
        self.context
    }
}

#[cfg(test)]
mod tests {
    use bifrost_oracle::oracle::{AuthorizedQueryContext, ServedSubject};
    use wyrd_runtime::permission::{
        Action, BifrostPermissionScope, BifrostTableScope, Permission, PermissionScope,
        PermissionSet,
    };
    use wyrd_runtime::{AcceptedAuthority, DelegationStep, Principal, PrincipalKind, PrincipalRef};
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::PrincipalId;
    use wyrd_spec::request_id::RequestId;
    use wyrd_spec::vala::api::AuthMethod;

    use super::SystemReadAuthority;

    #[test]
    fn serving_keeps_accepted_history_without_widening() {
        let tenant = DataTenantId::new_v7();
        let principal = |kind| {
            Principal::new(
                PrincipalId::new(uuid::Uuid::now_v7()),
                kind,
                tenant,
                PermissionSet::default(),
            )
        };
        let grant = Permission {
            resource: wyrd_runtime::Resource::BifrostQuery,
            action: Action::Read,
            scope: PermissionScope::Bifrost(BifrostPermissionScope::Table(BifrostTableScope {
                catalog: "bifrost".to_owned(),
                schema: "drift".to_owned(),
                table_uid: uuid::Uuid::now_v7(),
            })),
        };
        let system = Principal::new(
            PrincipalId::new(uuid::Uuid::now_v7()),
            PrincipalKind::System,
            tenant,
            PermissionSet::from_iter([grant]),
        );
        let context = AuthorizedQueryContext::try_new(
            system.clone(),
            tenant,
            RequestId::now_v7(),
            None,
            AuthMethod::Internal,
            Permission::bifrost_query_read(),
        )
        .expect("the SYSTEM principal is in the tenant");
        let (a, b) = (
            principal(PrincipalKind::User),
            principal(PrincipalKind::User),
        );
        let chain = vec![DelegationStep {
            principal: PrincipalRef::from_principal(&b),
        }];
        let accepted = AcceptedAuthority::new(&a, &chain).expect("representable");

        let served = SystemReadAuthority { context }
            .serving(&accepted)
            .into_context();
        let forwarded: AuthorizedQueryContext =
            serde_json::from_value(serde_json::to_value(&served).expect("the context serializes"))
                .expect("the context deserializes");

        for context in [&served, &forwarded] {
            assert_eq!(context.principal, system, "SYSTEM keeps only its grant");
            assert_eq!(
                context.served_subject,
                Some(ServedSubject {
                    id: a.id,
                    kind: a.kind.tag(),
                })
            );
            assert_eq!(context.delegation_chain, chain);
        }
    }
}
