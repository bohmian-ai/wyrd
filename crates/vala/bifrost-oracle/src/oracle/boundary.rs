//! The authorization one distributed query runs under, as its peers check it.

use sha2::{Digest as _, Sha256};
use vala_sql::queries::olap_catalog::ExecutionGrant;
use wyrd_runtime::Permission;
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::api::QueryAuditDigest;
use wyrd_tonic::prost::Message;

use super::planner::VerificationRowScope;
use super::verification::{ExecutionAccess, is_private, private_tables};
use super::{AuthorizedQueryContext, is_parent_scoped_table};
use crate::catalog::{PinnedSealedTable, TableRef, TableUid};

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

/// Which rows of the managed tables a query reads its reader may see.
#[derive(Clone, PartialEq, Eq, Message)]
pub struct ManagedRows {
    /// Whether the executions are read as published, by granted kind, rather
    /// than as they are stored.
    #[prost(bool, tag = "1")]
    pub published: bool,
    /// Digest of the trusted parents whose rows the reader sees.
    #[prost(string, tag = "2")]
    pub parents: String,
}

/// Everything that bounds what one query may read, resolved by its leader.
///
/// It is built once from the pinned cut. Its digest is the query's permission
/// digest, which the read decision, every live fragment and every distributed
/// stage carry, so authority that differs in any part yields another digest.
/// A live fragment also carries the boundary itself: the peer recomputes the
/// digest from it and requires every part to be complete and to cover the table
/// it is asked to read, under the identity the peer itself resolves.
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
    /// The rows of managed tables the reader sees; absent exactly when no such
    /// table is read.
    #[prost(message, optional, tag = "5")]
    pub rows: Option<ManagedRows>,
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
                    .identities(context.data_tenant_id, table)
                    .for_each(|identity| read_under(identity.as_bytes())),
                _ => read_under(cut.table_uid.as_bytes()),
            }
        }
        sources.sort_unstable();
        let managed = cuts
            .iter()
            .any(|cut| is_parent_scoped_table(&cut.binding.table_ref));
        let rows = managed
            .then(|| {
                let parents = VerificationRowScope::for_query(context, cuts, None);
                canonical_digest(&parents).map(|parents| ManagedRows {
                    published: access.is_some(),
                    parents,
                })
            })
            .transpose()?;
        let authority = &context.principal.effective_permissions;
        let ceilings: Vec<_> = authority.ceilings().iter().map(AsRef::as_ref).collect();
        Ok(Self {
            tenant_id: context.data_tenant_id.as_uuid().as_bytes().to_vec(),
            operation: canonical(&context.permission)?,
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

    /// Whether this is the boundary `permission_digest` stands for, it is
    /// complete, and it covers reading `table` of `tenant`, registered there as
    /// `table_uid`.
    ///
    /// A peer asks this before it resolves a provider or reads a row, with the
    /// identity from its own catalog. A digest only proves that the boundary
    /// was not changed after it was taken, so each part is judged as well: the
    /// operation is a Bifrost read, the ceilings are stated, and managed rows
    /// are stated exactly when a managed table is read.
    #[must_use]
    pub fn admits(
        &self,
        permission_digest: &str,
        tenant: DataTenantId,
        table: &TableRef,
        table_uid: &TableUid,
    ) -> bool {
        self.digest()
            .is_ok_and(|digest| digest.as_str() == permission_digest)
            && self.tenant_id == tenant.as_uuid().as_bytes()
            && canonical(&Permission::bifrost_query_read()).is_ok_and(|read| read == self.operation)
            && is_digest(&self.ceilings)
            && self.states_managed_rows()
            && self.covers(tenant, table, table_uid)
    }

    /// Whether the boundary says which managed rows its reader sees when it
    /// reads a managed table, and says nothing of them otherwise.
    fn states_managed_rows(&self) -> bool {
        let managed = self.sources.iter().any(|source| {
            TableRef::parse_fqn(&source.table).is_some_and(|table| is_parent_scoped_table(&table))
        });
        match &self.rows {
            None => !managed,
            Some(rows) => {
                managed
                    && is_digest(&rows.parents)
                    && canonical_digest(&VerificationRowScope::NotApplicable)
                        .is_ok_and(|none| none != rows.parents)
            }
        }
    }

    /// Whether `table` is read under an identity that grants it.
    ///
    /// Published executions are read under the grants of `tenant` for their
    /// kinds, and every other table under `table_uid` alone. The executions as
    /// they are stored are for SYSTEM, whose authority has no revision.
    fn covers(&self, tenant: DataTenantId, table: &TableRef, table_uid: &TableUid) -> bool {
        if !is_private(table) {
            return self.identities(table) == [table_uid.as_bytes()];
        }
        if self.rows.as_ref().is_some_and(|rows| rows.published) {
            self.reads_published(tenant, table)
        } else {
            self.revision.is_none() && self.identities(table) == [table_uid.as_bytes()]
        }
    }

    /// Whether the published `table` is read under grants of its own rows, or,
    /// for the lifecycle beside a history read alone, under that history's.
    fn reads_published(&self, tenant: DataTenantId, table: &TableRef) -> bool {
        let held = self.identities(table);
        let grants_of = |table: &TableRef| {
            let table = table.fqn();
            let own = move |grant: &ExecutionGrant| grant.fqn() == table;
            let grants = ExecutionGrant::ALL.into_iter().filter(own);
            let identity = |grant: ExecutionGrant| grant.table_uid(tenant).into_bytes();
            grants.map(identity).collect::<Vec<_>>()
        };
        let under = |grants: &[[u8; 16]]| {
            let granted = |identity: &&[u8]| grants.iter().any(|grant| grant == identity);
            !held.is_empty() && held.iter().all(granted)
        };
        let [lifecycle, history] = private_tables();
        under(&grants_of(table))
            || (*table == lifecycle
                && held == self.identities(&history)
                && under(&grants_of(&history)))
    }

    /// The identities `table` is read under, in the order they are listed.
    fn identities(&self, table: &TableRef) -> Vec<&[u8]> {
        let table = table.fqn();
        let of = |source: &&AuthorizedSource| source.table == table;
        let sources = self.sources.iter().filter(of);
        sources.map(|source| source.identity.as_slice()).collect()
    }
}

/// The canonical JSON of `part`.
///
/// # Errors
///
/// Returns [`BifrostError::QueryExecutionFailed`] when it does not serialize.
fn canonical(part: &impl serde::Serialize) -> Result<String, BifrostError> {
    serde_json::to_string(part).map_err(|_| BifrostError::QueryExecutionFailed)
}

/// `sha256:` and the hex digest of the canonical JSON of `part`.
///
/// # Errors
///
/// Returns [`BifrostError::QueryExecutionFailed`] when it does not serialize.
fn canonical_digest(part: &impl serde::Serialize) -> Result<String, BifrostError> {
    canonical(part).map(|json| sha256(json.as_bytes()))
}

/// Whether `text` has the form [`sha256`] gives a digest.
fn is_digest(text: &str) -> bool {
    text.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// `sha256:` and the hex digest of `bytes`.
fn sha256(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use wyrd_runtime::{PermissionScope, PermissionSet};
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
        let private =
            private_tables().map(|table| make_scope_test_cut(tenant, table.namespace, &table.name));
        let both = || {
            [
                make_scope_test_cut(tenant, BifrostNamespace::Verification, "executions"),
                make_scope_test_cut(tenant, BifrostNamespace::Traces, "spans"),
            ]
        };
        let output = ExecutionAccess {
            summary: true,
            history: Some(HistoryKinds {
                output: true,
                ..HistoryKinds::default()
            }),
        };
        let input = ExecutionAccess {
            summary: true,
            history: Some(HistoryKinds {
                input: true,
                ..HistoryKinds::default()
            }),
        };
        let digest = |context: &AuthorizedQueryContext, access| {
            AuthorizationBoundary::for_query(context, &private, access)
                .and_then(|boundary| boundary.digest())
                .expect("a digest")
        };
        let one = Some(output);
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
            ("another kind", digest(&base, Some(input))),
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

    /// The identity every test cut's table is registered under.
    const REGISTERED: TableUid = TableUid::from_bytes([11; 16]);

    /// Whether a peer that resolves `table` as [`REGISTERED`] admits
    /// `boundary` under the digest taken of it as it now is.
    ///
    /// # Panics
    /// Panics when the boundary has no digest.
    fn admitted(boundary: &AuthorizationBoundary, tenant: DataTenantId, table: &TableRef) -> bool {
        let digest = boundary.digest().expect("a digest");
        boundary.admits(digest.as_str(), tenant, table, &REGISTERED)
    }

    /// A peer reads a table only under the boundary its permission digest
    /// stands for, for that tenant and that table.
    ///
    /// # Panics
    /// Panics when the leader's own boundary is refused or another is admitted.
    #[tokio::test]
    async fn a_peer_admits_only_the_boundary_its_digest_stands_for() {
        let tenant = DataTenantId::new_v7();
        let cut = make_scope_test_cut(tenant, BifrostNamespace::Verification, "evidence");
        let context = reader(tenant, Some("checkout"));
        let boundary =
            AuthorizationBoundary::for_query(&context, &[cut], None).expect("a boundary");
        let digest = boundary.digest().expect("a digest");
        let table = TableRef::new(BifrostNamespace::Verification, "evidence");
        assert!(boundary.admits(digest.as_str(), tenant, &table, &REGISTERED));

        assert!(!boundary.admits("", tenant, &table, &REGISTERED));
        assert!(!boundary.admits(digest.as_str(), DataTenantId::new_v7(), &table, &REGISTERED));
        let other = TableRef::new(BifrostNamespace::Verification, "approvals");
        assert!(!boundary.admits(digest.as_str(), tenant, &other, &REGISTERED));
        let mut changed = boundary;
        changed.revision = Some(8);
        assert!(!changed.admits(digest.as_str(), tenant, &table, &REGISTERED));
    }

    /// A boundary that is incomplete or does not fit the table is refused even
    /// under its own digest, for a managed table and an ordinary one.
    ///
    /// # Panics
    /// Panics when a complete boundary is refused or a changed one is admitted.
    #[tokio::test]
    async fn a_peer_refuses_an_incomplete_boundary_under_its_own_digest() {
        let tenant = DataTenantId::new_v7();
        let context = reader(tenant, Some("checkout"));
        let boundary = |namespace, name| {
            let cut = make_scope_test_cut(tenant, namespace, name);
            let boundary = AuthorizationBoundary::for_query(&context, &[cut], None);
            (
                boundary.expect("a boundary"),
                TableRef::new(namespace, name),
            )
        };
        let everywhere: [(&str, Change); 7] = [
            ("no operation", |boundary| boundary.operation.clear()),
            ("another operation", |boundary| {
                boundary.operation = canonical(&Permission::executions_read_any()).expect("JSON");
            }),
            ("no ceilings", |boundary| boundary.ceilings.clear()),
            ("shortened ceilings", |boundary| {
                boundary.ceilings.pop();
            }),
            ("another identity", |boundary| {
                boundary.sources[0].identity = vec![1; 16];
            }),
            ("a second identity", |boundary| {
                let mut second = boundary.sources[0].clone();
                second.identity = vec![1; 16];
                boundary.sources.push(second);
            }),
            ("no table", |boundary| boundary.sources.clear()),
        ];
        let managed: [(&str, Change); 3] = [
            ("no managed rows", |boundary| boundary.rows = None),
            ("no parents", |boundary| {
                boundary.rows = Some(ManagedRows::default());
            }),
            ("rows of no managed table", |boundary| {
                let none = canonical_digest(&VerificationRowScope::NotApplicable);
                boundary.rows = Some(ManagedRows {
                    published: false,
                    parents: none.expect("a digest"),
                });
            }),
        ];
        let ordinary: [(&str, Change); 1] = [("managed rows", |boundary| {
            let parents = canonical_digest(&VerificationRowScope::TenantWide);
            boundary.rows = Some(ManagedRows {
                published: false,
                parents: parents.expect("a digest"),
            });
        })];
        let cases = [
            (BifrostNamespace::Verification, "evidence", &managed[..]),
            (BifrostNamespace::Github, "pull_request_reviews", &managed),
            (BifrostNamespace::Traces, "spans", &ordinary),
        ];
        for (namespace, name, own) in cases {
            let (complete, table) = boundary(namespace, name);
            assert!(admitted(&complete, tenant, &table), "{name}");
            for (label, change) in everywhere.iter().chain(own) {
                let mut changed = complete.clone();
                change(&mut changed);
                assert!(!admitted(&changed, tenant, &table), "{name}: {label}");
            }
        }
    }

    /// Published executions are read under grants of their own rows, the
    /// lifecycle beside a history under that history's, and neither under the
    /// identity it is stored as. Only SYSTEM reads them as they are stored.
    ///
    /// # Panics
    /// Panics when a granted read is refused or another is admitted.
    #[tokio::test]
    async fn a_peer_reads_executions_only_under_their_grants() {
        let tenant = DataTenantId::new_v7();
        let [lifecycle, history] = private_tables();
        let over = |context: &AuthorizedQueryContext, access| {
            let cuts = [&lifecycle, &history]
                .map(|table| make_scope_test_cut(tenant, table.namespace, &table.name));
            AuthorizationBoundary::for_query(context, &cuts, access).expect("a boundary")
        };
        let context = reader(tenant, Some("checkout"));
        let output = Some(HistoryKinds {
            output: true,
            ..HistoryKinds::default()
        });
        for summary in [true, false] {
            let access = ExecutionAccess {
                summary,
                history: output,
            };
            let boundary = over(&context, Some(access));
            for table in [&lifecycle, &history] {
                assert!(admitted(&boundary, tenant, table), "{summary} {table}");
            }
        }

        let access = ExecutionAccess {
            summary: true,
            history: output,
        };
        let granted = over(&context, Some(access));
        let identity = |grant: ExecutionGrant, tenant| grant.table_uid(tenant).into_bytes();
        let foreign = DataTenantId::new_v7();
        let cases = [
            (&history, identity(ExecutionGrant::Summary, tenant)),
            (&history, identity(ExecutionGrant::Output, foreign)),
            (&history, *REGISTERED.as_bytes()),
            (&lifecycle, identity(ExecutionGrant::Input, tenant)),
            (&lifecycle, *REGISTERED.as_bytes()),
        ];
        for (table, identity) in cases {
            let mut changed = granted.clone();
            for source in &mut changed.sources {
                if source.table == table.fqn() {
                    source.identity = identity.to_vec();
                }
            }
            assert!(!admitted(&changed, tenant, table), "{table}: {identity:?}");
        }
        let mut unpublished = granted;
        if let Some(rows) = &mut unpublished.rows {
            rows.published = false;
        }
        assert!(!admitted(&unpublished, tenant, &history));

        assert!(!admitted(&over(&context, None), tenant, &history));
        let mut system = context;
        let grants = [Permission::executions_read_any()];
        system.principal.effective_permissions =
            wyrd_runtime::permission::EffectivePermissions::new(Arc::new(
                PermissionSet::from_iter(grants),
            ));
        assert!(admitted(&over(&system, None), tenant, &history));
    }
}
