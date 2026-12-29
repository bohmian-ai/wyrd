//! Reads of verification evidence kept as private histories and published
//! lifecycles.

use std::sync::Arc;

use vala_sql::queries::olap_catalog::ExecutionGrant;
use wyrd_runtime::Permission;
use wyrd_spec::DataTenantId;

use super::{AuthorizedQueryContext, BifrostError, Oracle};
use crate::catalog::{TableRef, TableUid};

mod rows;
mod sources;

pub use rows::{FrameRows, LifecycleRows};
pub use sources::describe_published;
pub(super) use sources::{
    PrivateTables, PublishedBoundary, PublishedProvider, is_private, private_tables,
};

/// The kinds of `execution_history` rows a reader is granted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, serde::Serialize)]
pub(super) struct HistoryKinds {
    /// The activated input.
    pub(super) input: bool,
    /// The recorded progress.
    pub(super) progress: bool,
    /// The outcome.
    pub(super) output: bool,
}

/// What one statement may read of the published executions.
///
/// It is decided once, from the reader's effective permissions and the tables
/// the statement names, before anything is pinned. The plan, every plan cache
/// key, the permission digest peers compare and a recorded profile all take
/// it from here, so none of them can hold another answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
pub(super) struct ExecutionAccess {
    /// Whether the statement reads `executions`.
    pub(super) summary: bool,
    /// The kinds it gets of `execution_history`, when it reads that.
    pub(super) history: Option<HistoryKinds>,
}

impl ExecutionAccess {
    /// What a statement naming `tables` may read for `context`.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryForbidden`] when it names a source the
    /// reader holds no grant of.
    fn resolve(
        context: &AuthorizedQueryContext,
        tables: &[TableRef],
    ) -> Result<Self, BifrostError> {
        let names = |private: &TableRef| tables.contains(private);
        let [executions, history] = sources::private_tables();
        let held = |grant| {
            let read = read_of(context.data_tenant_id, grant);
            context.principal.effective_permissions.contains(&read)
        };
        let access = Self {
            summary: names(&executions),
            history: names(&history).then(|| HistoryKinds {
                input: held(ExecutionGrant::Input),
                progress: held(ExecutionGrant::Progress),
                output: held(ExecutionGrant::Output),
            }),
        };
        let refused = (access.summary && !held(ExecutionGrant::Summary))
            || access.history == Some(HistoryKinds::default());
        if refused {
            tracing::warn!(
                request_id = %context.request_id,
                "Oracle refused a query over executions this principal is not granted"
            );
            return Err(BifrostError::QueryForbidden);
        }
        Ok(access)
    }

    /// The table reads of `tenant` the statement relies on.
    pub(super) fn permissions(self, tenant: DataTenantId) -> impl Iterator<Item = Permission> {
        self.grants().map(move |grant| read_of(tenant, grant))
    }

    /// Whether a history it reads leaves out a kind.
    pub(super) fn omits_history(self) -> bool {
        self.history
            .is_some_and(|kinds| !(kinds.input && kinds.progress && kinds.output))
    }

    /// The grants the statement relies on.
    fn grants(self) -> impl Iterator<Item = ExecutionGrant> {
        let HistoryKinds {
            input,
            progress,
            output,
        } = self.history.unwrap_or_default();
        [
            (self.summary, ExecutionGrant::Summary),
            (input, ExecutionGrant::Input),
            (progress, ExecutionGrant::Progress),
            (output, ExecutionGrant::Output),
        ]
        .into_iter()
        .filter(|(relied, _)| *relied)
        .map(|(_, grant)| grant)
    }

    /// The table identities of `tenant` the statement reads `private` under:
    /// the grants of that table's own rows. A statement naming only the history
    /// also reads the lifecycle beside it, under its grants of the history.
    pub(super) fn identities(
        self,
        tenant: DataTenantId,
        private: &TableRef,
    ) -> impl Iterator<Item = uuid::Uuid> {
        let table = private.fqn();
        self.grants()
            .filter(move |grant| !self.summary || grant.fqn() == table)
            .map(move |grant| grant.table_uid(tenant))
    }
}

/// The table read `grant` stands for in `tenant`.
fn read_of(tenant: DataTenantId, grant: ExecutionGrant) -> Permission {
    let [executions, history] = sources::private_tables();
    let table = match grant {
        ExecutionGrant::Summary => executions,
        ExecutionGrant::Input | ExecutionGrant::Progress | ExecutionGrant::Output => history,
    };
    let uid = TableUid::from_bytes(grant.table_uid(tenant).into_bytes());
    Permission::bifrost_query_read().at(table.permission_scope(&uid))
}

impl Oracle {
    /// Shows a restricted reader's operators in its plans and profiles, or
    /// withholds them again. What a scoped read opens is otherwise invisible,
    /// so a test of its pruning reveals it here.
    #[cfg(feature = "test-support")]
    pub fn reveal_restricted_operators_for_test(&self, reveal: bool) {
        self.planner
            .reveals_operators
            .store(reveal, std::sync::atomic::Ordering::Release);
    }

    /// The tables a statement naming `tables` pins for `context`, and what it
    /// may read of the published executions.
    ///
    /// Only SYSTEM reads the two private verification tables as they are
    /// stored. Any other reader gets a source derived from them under the same
    /// names, so naming the history pins the lifecycle beside it.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryForbidden`] when the statement names one
    /// of the two without a grant of it.
    pub(super) fn pinned_tables(
        &self,
        context: &AuthorizedQueryContext,
        tables: Arc<Vec<TableRef>>,
    ) -> Result<(Arc<Vec<TableRef>>, Option<ExecutionAccess>), BifrostError> {
        if context.principal.kind == wyrd_runtime::PrincipalKind::System {
            return Ok((tables, None));
        }
        let access = ExecutionAccess::resolve(context, &tables)?;
        let [executions, _] = sources::private_tables();
        if access.history.is_none() || access.summary {
            return Ok((tables, Some(access)));
        }
        let mut pinned = Arc::unwrap_or_clone(tables);
        pinned.push(executions);
        Ok((Arc::new(pinned), Some(access)))
    }
}
