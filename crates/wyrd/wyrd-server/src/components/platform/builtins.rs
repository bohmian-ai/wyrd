//! Eager provisioning of the canonical Bifrost built-in tables.
//!
//! Every tenant owns the whole canonical inventory from the moment it is
//! usable: tenant provisioning ensures it before promotion, and server startup
//! ensures it again for every active tenant so a table added to the inventory
//! reaches tenants that predate it. Both paths call the catalog's own
//! idempotent [`BifrostCatalog::ensure_builtin`] over the canonical
//! [`builtin_tables`] list; this module owns only *when* that happens.

use std::sync::Arc;

use vala_bifrost_redux::catalog::{BifrostCatalog, BifrostCatalogError};
use vala_bifrost_redux::tables::{
    AuditLogTable, BuiltinTableDefinition, DomainTable, ObjectsTable, SpansTable, builtin_tables,
};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Attribution;
use wyrd_sql::queries::platform::tenants::list_active_tenant_ids;
use wyrd_sql::{OperatorPool, SqlError};

/// Failure to ensure the built-in inventory.
/// The built-ins [`DataTenantId::SYSTEM_OWNER`] owns: the audit log and the
/// spans table.
const SYSTEM_OWNER_BUILTINS: [(&str, &str); 2] = [
    (AuditLogTable::NAMESPACE, AuditLogTable::NAME),
    (SpansTable::NAMESPACE, SpansTable::NAME),
];

/// Object inventory facts a first boot stages before any can be written.
///
/// Creating a built-in writes one Iceberg metadata file, and each write
/// reserves one Scribe outbox slot until its `bifrost.storage.objects` fact
/// is written. A first boot creates [`DataTenantId::SYSTEM_OWNER`]'s
/// built-ins and one tenant's whole canonical inventory, and none of those
/// facts is guaranteed to be written before the last create, so the outbox's
/// reservable share must hold them all at once.
pub const BOOT_INVENTORY_FACTS: usize = SYSTEM_OWNER_BUILTINS.len() + builtin_tables().len();

#[derive(Debug, thiserror::Error)]
pub enum BuiltinTablesError {
    /// The tenant directory could not be listed.
    #[error("active tenants could not be listed: {0}")]
    Directory(#[from] SqlError),
    /// The catalog could not ensure one built-in for one tenant.
    #[error("built-in tables could not be ensured for tenant {tenant}: {source}")]
    Catalog {
        /// Tenant whose inventory was being ensured.
        tenant: DataTenantId,
        /// Catalog failure for the first built-in that could not be ensured.
        #[source]
        source: Box<BifrostCatalogError>,
    },
}

/// Ensures the canonical built-in inventory through the shared catalog.
///
/// Held by tenant provisioning and constructed once at startup; both share the
/// one ensure-all loop so the two paths cannot drift on which tables a tenant
/// receives.
#[derive(Clone)]
pub struct BuiltinTables {
    /// Catalog owning table registration and the idempotent ensure operation.
    catalog: Arc<BifrostCatalog>,
}

impl std::fmt::Debug for BuiltinTables {
    /// Prints the handle without the catalog, which has no inspectable state.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuiltinTables").finish_non_exhaustive()
    }
}

impl BuiltinTables {
    /// Bind built-in provisioning to the process's shared catalog.
    #[must_use]
    pub const fn new(catalog: Arc<BifrostCatalog>) -> Self {
        Self { catalog }
    }

    /// Ensure every canonical built-in exists for one tenant.
    ///
    /// [`DataTenantId::SYSTEM_OWNER`] receives only the two tables the catalog
    /// lets it own: the audit log, where system-attributed security decisions
    /// are published, and the spans table, where the server's safe
    /// self-collected diagnostics are written. Each ensure is idempotent, so a repeat — a resumed provisioning or a
    /// restart — registers nothing new and returns success. The object
    /// inventory (`bifrost.storage.objects`) is ensured first, since every
    /// other table's metadata file stages an inventory fact that can land
    /// only once that table exists; the rest follow in inventory order. The
    /// first failure stops the loop; tables ensured before it remain
    /// registered, which a retry absorbs. `attribution` is
    /// the verified creator pair each newly registered table records; a table
    /// that already exists keeps its first pair.
    ///
    /// # Errors
    /// Returns [`BuiltinTablesError::Catalog`] when the catalog cannot ensure a
    /// built-in for `tenant`.
    pub async fn ensure_tenant(
        &self,
        tenant: DataTenantId,
        attribution: Attribution,
    ) -> Result<(), BuiltinTablesError> {
        let system_owner = tenant == DataTenantId::SYSTEM_OWNER;
        let inventory = |definition: &&BuiltinTableDefinition| {
            (definition.namespace, definition.name) == (ObjectsTable::NAMESPACE, ObjectsTable::NAME)
        };
        let ordered = builtin_tables().iter().filter(inventory).chain(
            builtin_tables()
                .iter()
                .filter(|definition| !inventory(definition)),
        );
        for definition in ordered.filter(|definition| {
            !system_owner
                || SYSTEM_OWNER_BUILTINS.contains(&(definition.namespace, definition.name))
        }) {
            self.catalog
                .ensure_builtin(tenant, definition, attribution)
                .await
                .map_err(|source| BuiltinTablesError::Catalog {
                    tenant,
                    source: Box::new(source),
                })?;
        }
        Ok(())
    }

    /// Ensure every canonical built-in for every active tenant.
    ///
    /// Startup reconciliation: lists the active tenants on the operator
    /// boundary, which alone may read the directory, then ensures each
    /// tenant's inventory under that tenant's own catalog binding. Suspended
    /// and deleted tenants are skipped, matching every other startup sweep.
    /// [`DataTenantId::SYSTEM_OWNER`] is included for its system-owned tables. Startup
    /// has no verified caller, so tables it creates record
    /// [`Attribution::unresolved`].
    ///
    /// # Errors
    /// Returns [`BuiltinTablesError::Directory`] when the directory read fails
    /// and [`BuiltinTablesError::Catalog`] for the first tenant whose inventory
    /// cannot be ensured; tenants reconciled before it stay reconciled.
    #[tracing::instrument(level = "info", skip_all, err)]
    pub async fn reconcile(&self, directory: &OperatorPool) -> Result<(), BuiltinTablesError> {
        // ponytail: sequential per tenant; bound-concurrent if startup with many tenants is slow.
        for tenant in list_active_tenant_ids(directory).await? {
            self.ensure_tenant(tenant, Attribution::unresolved())
                .await?;
        }
        Ok(())
    }
}
