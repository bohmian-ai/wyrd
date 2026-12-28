//! The authorization one distributed query runs under, as its peers check it.

use sha2::{Digest as _, Sha256};
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::api::{QueryAuditDigest, TenantTableBinding};
use wyrd_tonic::prost::Message;

use super::planner::VerificationRowScope;
use super::verification::{ExecutionAccess, is_private};
use super::{AuthorizedQueryContext, is_parent_scoped_table};
use crate::catalog::{PinnedSealedTable, TableRef};

/// One table a query reads and an identity its read was granted under.
///
/// A published execution table stands once for each kind of record granted,
/// since those identities, not the stored table's own, are what a reader holds.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Message)]
pub struct AuthorizedSource {
    /// Qualified table name, as `bifrost.<namespace>.<table>`.
    #[prost(string, tag = "1")]
    pub table: String,
    /// The granted table identity's 16 bytes.
    #[prost(bytes, tag = "2")]
    pub identity: Vec<u8>,
}

/// Everything that bounds what one query may read, resolved by its leader.
///
/// It is built once from the pinned cut. Its digest is the query's permission
/// digest, which the read decision, every live fragment and every distributed
/// stage carry, so authority that differs in any part yields another digest.
/// A live fragment also carries the boundary itself: the peer recomputes the
/// digest from it and requires it to cover the table it is asked to read.
///
/// The parent scope and ceilings can be long, so they travel as digests.
#[derive(Clone, PartialEq, Eq, Message)]
pub struct AuthorizationBoundary {
    /// Verified data-tenant UUID bytes.
    #[prost(bytes, tag = "1")]
    pub tenant_id: Vec<u8>,
    /// The operation admitted, as its canonical JSON.
    #[prost(string, tag = "2")]
    pub operation: String,
    /// Every table read and the identities it was granted under, sorted.
    #[prost(message, repeated, tag = "3")]
    pub sources: Vec<AuthorizedSource>,
    /// Tenant authorization revision the reader's authority was read at;
    /// absent for an identity the server itself minted.
    #[prost(int64, optional, tag = "4")]
    pub revision: Option<i64>,
    /// Digest of the rows of managed tables the reader sees: the kinds of
    /// execution record and the parents. Empty when no such table is read.
    #[prost(string, tag = "5")]
    pub rows: String,
    /// Digest of every ceiling on the reader's grants, in the order attached.
    #[prost(string, tag = "6")]
    pub ceilings: String,
}

impl AuthorizationBoundary {
    /// The boundary of `context` over the pinned `cuts`, whose published
    /// executions it reads as `access` says.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryExecutionFailed`] when a part has no
    /// canonical form.
    pub(super) fn for_query(
        context: &AuthorizedQueryContext,
        cuts: &[PinnedSealedTable],
        access: Option<ExecutionAccess>,
    ) -> Result<Self, BifrostError> {
        let mut sources = Vec::with_capacity(cuts.len());
        for cut in cuts {
            let table = &cut.binding.table_ref;
            let mut read_under = |identity: &[u8; 16]| {
                sources.push(AuthorizedSource {
                    table: table.fqn(),
                    identity: identity.to_vec(),
                });
            };
            match access {
                Some(access) if is_private(table) => access
                    .identities(context.data_tenant_id)
                    .for_each(|identity| read_under(identity.as_bytes())),
                _ => read_under(cut.table_uid.as_bytes()),
            }
        }
        sources.sort_unstable();
        let managed = cuts
            .iter()
            .any(|cut| is_parent_scoped_table(&cut.binding.table_ref));
        let rows = if managed {
            canonical_digest(&VerificationRowScope::for_query(context, cuts, access))?
        } else {
            String::new()
        };
        let authority = &context.principal.effective_permissions;
        let ceilings: Vec<_> = authority.ceilings().iter().map(AsRef::as_ref).collect();
        Ok(Self {
            tenant_id: context.data_tenant_id.as_uuid().as_bytes().to_vec(),
            operation: serde_json::to_string(&context.permission)
                .map_err(|_| BifrostError::QueryExecutionFailed)?,
            sources,
            revision: authority.revision(),
            rows,
            ceilings: canonical_digest(&ceilings)?,
        })
    }

    /// The permission digest that stands for this boundary.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryExecutionFailed`] when the digest is
    /// outside the bounded audit contract.
    pub fn digest(&self) -> Result<QueryAuditDigest, BifrostError> {
        QueryAuditDigest::new(sha256(&self.encode_to_vec()))
            .map_err(|_| BifrostError::QueryExecutionFailed)
    }

    /// Whether this is the boundary `permission_digest` stands for and it
    /// covers reading `table` for `tenant`.
    ///
    /// A peer asks this before it resolves a provider or reads a row. A table
    /// whose rows belong to a trusted parent is covered only when the boundary
    /// also says which of them the reader sees.
    #[must_use]
    pub fn admits(
        &self,
        permission_digest: &str,
        tenant: DataTenantId,
        table: &TenantTableBinding,
    ) -> bool {
        let name = format!("bifrost.{}.{}", table.namespace, table.table);
        let Some(asked) = TableRef::parse_fqn(&name) else {
            return false;
        };
        self.digest()
            .is_ok_and(|digest| digest.as_str() == permission_digest)
            && self.tenant_id == tenant.as_uuid().as_bytes()
            && table.tenant_id == tenant
            && self.sources.iter().any(|source| source.table == name)
            && (!is_parent_scoped_table(&asked) || !self.rows.is_empty())
    }
}

/// `sha256:` and the hex digest of the canonical JSON of `part`.
///
/// # Errors
///
/// Returns [`BifrostError::QueryExecutionFailed`] when it does not serialize.
fn canonical_digest(part: &impl serde::Serialize) -> Result<String, BifrostError> {
    serde_json::to_vec(part)
        .map(|json| sha256(&json))
        .map_err(|_| BifrostError::QueryExecutionFailed)
}

/// `sha256:` and the hex digest of `bytes`.
fn sha256(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use wyrd_runtime::{Permission, PermissionScope, PermissionSet};
    use wyrd_spec::auth::CardPermissionScope;
    use wyrd_spec::envelope::CardKind;
    use wyrd_spec::ids::CardName;

    use super::super::planner::tests::make_scope_test_cut;
    use super::super::tests::payload_context;
    use super::super::verification::HistoryKinds;
    use super::*;
    use crate::namespaces::BifrostNamespace;

    /// Alters one part of a boundary.
    type Change = fn(&mut AuthorizationBoundary);

    /// A reader of `tenant` with one table grant and execution read of the
    /// Service `parent`, or of every Card, at authorization revision 7.
    ///
    /// # Panics
    /// Panics when `parent` is no Card name.
    fn reader(tenant: DataTenantId, parent: Option<&str>) -> AuthorizedQueryContext {
        let any = Permission::executions_read_any();
        let executions = match parent {
            None => any,
            Some(name) => any.at(PermissionScope::Card(CardPermissionScope::family(
                CardKind::Service,
                CardName::new(name).expect("a Card name"),
            ))),
        };
        let mut context = payload_context(&[Permission::bifrost_query_read(), executions]);
        context.principal.tenant_id = tenant;
        context.data_tenant_id = tenant;
        let authority = context.principal.effective_permissions.at_revision(7);
        context.principal.effective_permissions = authority;
        context
    }

    /// The wire binding of `table` in `namespace` for `tenant`.
    fn asked(tenant: DataTenantId, namespace: &str, table: &str) -> TenantTableBinding {
        TenantTableBinding {
            tenant_id: tenant,
            namespace: namespace.to_owned(),
            table: table.to_owned(),
        }
    }

    /// The same cut read under the same table grant has another digest once
    /// the parent scope, authorization revision, a ceiling, the granted kinds,
    /// the tables or the tenant differ, and the same one otherwise.
    ///
    /// # Panics
    /// Panics when two different boundaries share a digest, or one boundary
    /// has two.
    #[tokio::test]
    async fn every_part_of_the_boundary_moves_the_digest() {
        let tenant = DataTenantId::new_v7();
        let cut = make_scope_test_cut(tenant, BifrostNamespace::Verification, "executions");
        let both = || {
            [
                make_scope_test_cut(tenant, BifrostNamespace::Verification, "executions"),
                make_scope_test_cut(tenant, BifrostNamespace::Traces, "spans"),
            ]
        };
        let summary = ExecutionAccess {
            summary: true,
            history: None,
        };
        let digest = |context: &AuthorizedQueryContext, access| {
            AuthorizationBoundary::for_query(context, std::slice::from_ref(&cut), access)
                .and_then(|boundary| boundary.digest())
                .expect("a digest")
        };
        let one = Some(summary);
        let base = reader(tenant, Some("checkout"));
        let mut later = base.clone();
        let mut bounded = base.clone();
        let mut tighter = base.clone();
        let authority = &base.principal.effective_permissions;
        later.principal.effective_permissions = authority.clone().at_revision(8);
        let ceiling = |permissions: &[Permission]| {
            let set = PermissionSet::from_iter(permissions.iter().cloned());
            authority.clone().restricted_by(Arc::new(set))
        };
        let read = [
            Permission::bifrost_query_read(),
            Permission::executions_read_any(),
        ];
        bounded.principal.effective_permissions = ceiling(&[Permission::wildcard()]);
        tighter.principal.effective_permissions = ceiling(&read);
        let output = ExecutionAccess {
            summary: true,
            history: Some(HistoryKinds {
                output: true,
                ..HistoryKinds::default()
            }),
        };
        let digests = [
            ("the base", digest(&base, one)),
            (
                "another parent",
                digest(&reader(tenant, Some("billing")), one),
            ),
            ("every parent", digest(&reader(tenant, None), one)),
            ("a later revision", digest(&later, one)),
            ("a ceiling", digest(&bounded, one)),
            ("another ceiling", digest(&tighter, one)),
            ("another kind", digest(&base, Some(output))),
            (
                "another tenant",
                digest(&reader(DataTenantId::new_v7(), Some("checkout")), one),
            ),
            (
                "another table",
                AuthorizationBoundary::for_query(&base, &both(), one)
                    .and_then(|boundary| boundary.digest())
                    .expect("a digest"),
            ),
        ];
        for (at, (left, digest)) in digests.iter().enumerate() {
            for (right, another) in &digests[at + 1..] {
                assert_ne!(digest, another, "{left} and {right}");
            }
        }
        assert_eq!(digest(&reader(tenant, Some("checkout")), one), digests[0].1);
        let order = |cuts: &[PinnedSealedTable]| {
            AuthorizationBoundary::for_query(&base, cuts, one).expect("a boundary")
        };
        let mut reversed = both();
        reversed.reverse();
        assert_eq!(
            order(&both()),
            order(&reversed),
            "the order tables are named in is not authority"
        );
    }

    /// A peer reads a table only under the boundary its permission digest
    /// stands for, for that tenant, when the boundary covers the table and
    /// says which managed rows the reader sees.
    ///
    /// # Panics
    /// Panics when the leader's own boundary is refused or a changed one is
    /// admitted.
    #[tokio::test]
    async fn a_peer_admits_only_the_boundary_its_digest_stands_for() {
        let tenant = DataTenantId::new_v7();
        let cut = make_scope_test_cut(tenant, BifrostNamespace::Verification, "executions");
        let access = ExecutionAccess {
            summary: true,
            history: None,
        };
        let context = reader(tenant, Some("checkout"));
        let boundary =
            AuthorizationBoundary::for_query(&context, &[cut], Some(access)).expect("a boundary");
        let digest = boundary.digest().expect("a digest");
        let table = asked(tenant, "verification", "executions");
        assert!(boundary.admits(digest.as_str(), tenant, &table));

        let foreign = DataTenantId::new_v7();
        assert!(!boundary.admits("", tenant, &table));
        assert!(!boundary.admits(digest.as_str(), foreign, &table));
        assert!(!boundary.admits(
            digest.as_str(),
            tenant,
            &asked(foreign, "verification", "executions")
        ));
        let history = asked(tenant, "verification", "execution_history");
        assert!(!boundary.admits(digest.as_str(), tenant, &history));

        let changes: [(&str, Change); 4] = [
            ("the parent scope", |boundary| boundary.rows.push('0')),
            ("the revision", |boundary| boundary.revision = Some(8)),
            ("the ceilings", |boundary| boundary.ceilings.push('0')),
            ("the operation", |boundary| boundary.operation.push(' ')),
        ];
        for (label, change) in changes {
            let mut changed = boundary.clone();
            change(&mut changed);
            assert!(!changed.admits(digest.as_str(), tenant, &table), "{label}");
        }
        let mut unscoped = boundary;
        unscoped.rows.clear();
        let own = unscoped.digest().expect("a digest");
        assert!(
            !unscoped.admits(own.as_str(), tenant, &table),
            "managed rows need a parent scope"
        );
    }
}
