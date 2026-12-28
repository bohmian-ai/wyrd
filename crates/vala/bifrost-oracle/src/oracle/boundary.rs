//! The authorization one distributed query runs under, as its peers check it.

use sha2::{Digest as _, Sha256};
use vala_sql::queries::olap_catalog::ExecutionGrant;
use wyrd_runtime::{Permission, PrincipalKind};
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::api::{BifrostSecurityViolationKind, QueryAuditDigest};
use wyrd_tonic::prost::Message;

use super::planner::VerificationRowScope;
use super::verification::{ExecutionAccess, is_private, private_tables};
use super::{AuthorizedQueryContext, is_parent_scoped_table};
use crate::catalog::{PinnedSealedTable, TableRef, TableUid};

/// Hard cap on a canonical boundary's bytes, checked before a peer decodes it.
///
/// One source takes under 200 bytes, so this is far above any real query.
pub const MAX_AUTHORIZATION_BYTES: usize = 64 * 1024;

/// One table a query reads, as it was pinned and as it was granted.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Message)]
pub struct AuthorizedSource {
    /// Qualified table name, as `bifrost.<namespace>.<table>`.
    #[prost(string, tag = "1")]
    pub table: String,
    /// The 16 bytes of the physical UID the leader's cut pinned, which a peer
    /// must find registered. It identifies the table and grants nothing.
    #[prost(bytes, tag = "2")]
    pub table_uid: Vec<u8>,
    /// The granted identities, 16 bytes each and sorted, that a published
    /// execution table is read under: one for each kind of record granted.
    /// Empty for every table read as it is stored.
    #[prost(bytes, repeated, tag = "3")]
    pub grants: Vec<Vec<u8>>,
}

/// Everything that bounds what one query may read, resolved by its leader.
///
/// It is built once from the pinned cut. Its digest is the query's permission
/// digest, which the read decision and every distributed stage carry, so
/// authority that differs in any part yields another digest. The boundary
/// itself travels with each live listing: the listed Scribe computes the
/// digest from it, requires every part to be complete and to cover the listed
/// table, and retains the digest with the capture, which a live fragment must
/// then present.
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
    /// Every table read, once each, sorted by name.
    #[prost(message, repeated, tag = "3")]
    pub sources: Vec<AuthorizedSource>,
    /// Tenant authorization revision the reader's authority was read at;
    /// absent for an identity the server itself minted, which need not be
    /// SYSTEM.
    #[prost(int64, optional, tag = "4")]
    pub revision: Option<i64>,
    /// Digest of the trusted parents whose rows of managed tables the reader
    /// sees; absent exactly when no such table is read.
    #[prost(string, optional, tag = "5")]
    pub managed_parents: Option<String>,
    /// Digest of every ceiling on the reader's grants, in the order attached.
    #[prost(string, tag = "6")]
    pub ceilings: String,
    /// Whether the reader is the SYSTEM principal, the only one that reads
    /// executions as they are stored.
    #[prost(bool, tag = "7")]
    pub system: bool,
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
        let mut sources: Vec<_> = cuts
            .iter()
            .map(|cut| {
                let table = &cut.binding.table_ref;
                let mut grants: Vec<_> = access
                    .filter(|_| is_private(table))
                    .into_iter()
                    .flat_map(|access| access.identities(context.data_tenant_id, table))
                    .map(|identity| identity.as_bytes().to_vec())
                    .collect();
                grants.sort_unstable();
                AuthorizedSource {
                    table: table.fqn(),
                    table_uid: cut.table_uid.as_bytes().to_vec(),
                    grants,
                }
            })
            .collect();
        sources.sort_unstable();
        let managed_parents = cuts
            .iter()
            .any(|cut| is_parent_scoped_table(&cut.binding.table_ref))
            .then(|| canonical_digest(&VerificationRowScope::for_query(context, cuts, None)))
            .transpose()?;
        let authority = &context.principal.effective_permissions;
        let ceilings: Vec<_> = authority.ceilings().iter().map(AsRef::as_ref).collect();
        Ok(Self {
            tenant_id: context.data_tenant_id.as_uuid().as_bytes().to_vec(),
            operation: canonical(&context.permission)?,
            sources,
            revision: authority.revision(),
            managed_parents,
            ceilings: canonical_digest(&ceilings)?,
            system: context.principal.kind == PrincipalKind::System,
        })
    }

    /// The complete boundary of an unrestricted reader of `tenant` over
    /// `sources`, for tests above the planner that list a table directly.
    ///
    /// # Panics
    /// Panics when a part has no canonical form.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn for_test(tenant: DataTenantId, sources: &[(TableRef, TableUid)]) -> Self {
        let mut sources: Vec<_> = sources
            .iter()
            .map(|(table, table_uid)| AuthorizedSource {
                table: table.fqn(),
                table_uid: table_uid.as_bytes().to_vec(),
                grants: Vec::new(),
            })
            .collect();
        sources.sort_unstable();
        Self {
            tenant_id: tenant.as_uuid().as_bytes().to_vec(),
            operation: canonical(&Permission::bifrost_query_read()).expect("an operation"),
            sources,
            revision: Some(1),
            managed_parents: None,
            ceilings: canonical_digest(&[""; 0]).expect("no ceilings"),
            system: false,
        }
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

    /// Decodes a boundary a peer sent, accepting only the canonical encoding
    /// its leader digested.
    ///
    /// Returns `None` for bytes that are empty, exceed
    /// [`MAX_AUTHORIZATION_BYTES`], do not decode, or encode the same boundary
    /// another way.
    #[must_use]
    pub fn from_canonical(bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() || bytes.len() > MAX_AUTHORIZATION_BYTES {
            return None;
        }
        Self::decode(bytes)
            .ok()
            .filter(|boundary| boundary.encode_to_vec() == bytes)
    }

    /// Requires this boundary to be complete and to let a reader of `tenant`
    /// read `table`, and returns the physical UID that table was pinned as.
    ///
    /// It needs nothing beyond the boundary, so a malformed one costs a peer no
    /// catalog lookup. The leader's digest only proves that nothing changed
    /// after it was taken, so each part is judged here: the operation is a
    /// Bifrost read, the ceilings are stated, managed rows are stated exactly
    /// when a managed table is read, and every source, not only `table`, is
    /// named once and read under grants its reader may hold. The caller then
    /// compares the returned UID with the one its own catalog registers.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostSecurityViolationKind::PeerTenant`] when the boundary
    /// belongs to another tenant, and
    /// [`BifrostSecurityViolationKind::PeerAssignmentAuthority`] when it is
    /// incomplete or does not cover `table`.
    pub fn validate(
        &self,
        tenant: DataTenantId,
        table: &TableRef,
    ) -> Result<TableUid, BifrostSecurityViolationKind> {
        if self.tenant_id != tenant.as_uuid().as_bytes() {
            return Err(BifrostSecurityViolationKind::PeerTenant);
        }
        let complete = canonical(&Permission::bifrost_query_read())
            .is_ok_and(|read| read == self.operation)
            && is_digest(&self.ceilings)
            && self.states_managed_rows()
            && self
                .sources
                .is_sorted_by(|left, right| left.table < right.table)
            && self
                .sources
                .iter()
                .all(|source| source.table_uid.len() == 16 && self.grants(tenant, source));
        let table = table.fqn();
        self.sources
            .iter()
            .find(|source| complete && source.table == table)
            .and_then(|source| source.table_uid.as_slice().try_into().ok())
            .map(TableUid::from_bytes)
            .ok_or(BifrostSecurityViolationKind::PeerAssignmentAuthority)
    }

    /// Whether the boundary says which managed rows its reader sees when it
    /// reads a managed table, and says nothing of them otherwise.
    fn states_managed_rows(&self) -> bool {
        let managed = self.sources.iter().any(|source| {
            TableRef::parse_fqn(&source.table).is_some_and(|table| is_parent_scoped_table(&table))
        });
        self.managed_parents.as_ref().map_or(!managed, |parents| {
            managed
                && is_digest(parents)
                && canonical_digest(&VerificationRowScope::NotApplicable)
                    .is_ok_and(|none| none != *parents)
        })
    }

    /// Whether `source` is a table its reader may read under its grants.
    ///
    /// Published executions need grants of `tenant` for their own rows, or,
    /// for the lifecycle beside a history read alone, exactly that history's.
    /// Every other table carries no grant, and SYSTEM alone reads the
    /// executions without one, as they are stored.
    fn grants(&self, tenant: DataTenantId, source: &AuthorizedSource) -> bool {
        let Some(table) = TableRef::parse_fqn(&source.table) else {
            return false;
        };
        if !is_private(&table) {
            return source.grants.is_empty();
        }
        if source.grants.is_empty() {
            return self.system;
        }
        let of = |table: &TableRef| {
            let table = table.fqn();
            let known: Vec<_> = ExecutionGrant::ALL
                .into_iter()
                .filter(|grant| grant.fqn() == table)
                .map(|grant| grant.table_uid(tenant).into_bytes())
                .collect();
            source.grants.is_sorted_by(|left, right| left < right)
                && source.grants.iter().all(|held| {
                    known
                        .iter()
                        .any(|grant| grant.as_slice() == held.as_slice())
                })
        };
        let [lifecycle, history] = private_tables();
        of(&table)
            || (table == lifecycle
                && of(&history)
                && self
                    .sources
                    .iter()
                    .any(|read| read.table == history.fqn() && read.grants == source.grants))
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

    use wyrd_runtime::{PermissionScope, PermissionSet, permission::EffectivePermissions};
    use wyrd_spec::auth::CardPermissionScope;
    use wyrd_spec::envelope::CardKind;
    use wyrd_spec::ids::CardName;

    use super::super::planner::tests::make_scope_test_cut;
    use super::super::tests::payload_context;
    use super::super::verification::HistoryKinds;
    use super::*;
    use crate::namespaces::BifrostNamespace;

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
        let replaced = {
            let mut cuts = private_tables()
                .map(|table| make_scope_test_cut(tenant, table.namespace, &table.name));
            cuts[0].table_uid = TableUid::from_bytes([1; 16]);
            cuts
        };
        let base = reader(tenant, Some("checkout"));
        let mut later = base.clone();
        let mut bounded = base.clone();
        let mut tighter = base.clone();
        let mut system = base.clone();
        system.principal.kind = PrincipalKind::System;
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
            ("the SYSTEM principal", digest(&system, one)),
            (
                "another tenant",
                digest(&reader(DataTenantId::new_v7(), Some("checkout")), one),
            ),
            (
                "another physical table of the same name",
                AuthorizationBoundary::for_query(&base, &replaced, one)
                    .and_then(|boundary| boundary.digest())
                    .expect("a digest"),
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

    /// The physical UID every test cut pins its table as.
    const PINNED: TableUid = TableUid::from_bytes([11; 16]);

    /// Output history, with or without the summaries.
    fn output(summary: bool) -> ExecutionAccess {
        ExecutionAccess {
            summary,
            history: Some(HistoryKinds {
                output: true,
                ..HistoryKinds::default()
            }),
        }
    }

    /// The boundary of `context` over both private execution tables beside an
    /// ordinary one.
    ///
    /// # Panics
    /// Panics when the context yields no boundary.
    fn executions(
        context: &AuthorizedQueryContext,
        access: Option<ExecutionAccess>,
    ) -> AuthorizationBoundary {
        let [lifecycle, history] = private_tables();
        let spans = TableRef::new(BifrostNamespace::Traces, "spans");
        let cuts = [spans, lifecycle, history]
            .map(|table| make_scope_test_cut(context.data_tenant_id, table.namespace, &table.name));
        AuthorizationBoundary::for_query(context, &cuts, access).expect("a boundary")
    }

    /// A peer resolves a table to the physical UID its leader pinned, whatever
    /// logical rights its executions are read under: ordinary beside mixed,
    /// history-only and raw sources. A grant's identity is never returned.
    ///
    /// # Panics
    /// Panics when a granted read is refused or resolves another UID.
    #[tokio::test]
    async fn a_peer_reads_each_granted_source_as_it_was_pinned() {
        let tenant = DataTenantId::new_v7();
        let context = reader(tenant, Some("checkout"));
        let summary = Some(ExecutionAccess {
            summary: true,
            history: None,
        });
        let [lifecycle, history] = private_tables();
        let cut = make_scope_test_cut(tenant, lifecycle.namespace, &lifecycle.name);
        let alone =
            AuthorizationBoundary::for_query(&context, &[cut], summary).expect("a boundary");
        assert_eq!(alone.validate(tenant, &lifecycle), Ok(PINNED));

        let mut system = context.clone();
        system.principal.kind = PrincipalKind::System;
        for boundary in [
            executions(&context, Some(output(true))),
            executions(&context, Some(output(false))),
            executions(&system, None),
        ] {
            let received = AuthorizationBoundary::from_canonical(&boundary.encode_to_vec())
                .expect("the canonical encoding");
            assert_eq!(received.digest(), boundary.digest());
            let spans = TableRef::new(BifrostNamespace::Traces, "spans");
            for table in [&spans, &lifecycle, &history] {
                assert_eq!(received.validate(tenant, table), Ok(PINNED), "{table}");
            }
        }
    }

    /// Only the SYSTEM principal reads executions as they are stored: a User
    /// whose authority was never read at a revision is refused.
    ///
    /// # Panics
    /// Panics when a User is taken for SYSTEM.
    #[tokio::test]
    async fn an_unrevisioned_user_is_not_system() {
        let tenant = DataTenantId::new_v7();
        let mut user = reader(tenant, None);
        let grants = PermissionSet::from_iter([Permission::executions_read_any()]);
        user.principal.effective_permissions = EffectivePermissions::new(Arc::new(grants));
        let boundary = executions(&user, None);
        assert_eq!(boundary.revision, None);
        for table in private_tables() {
            assert_eq!(
                boundary.validate(tenant, &table),
                Err(BifrostSecurityViolationKind::PeerAssignmentAuthority)
            );
        }
    }

    /// Copies `boundary` with one `change`.
    fn changed(
        boundary: &AuthorizationBoundary,
        change: impl FnOnce(&mut AuthorizationBoundary),
    ) -> AuthorizationBoundary {
        let mut changed = boundary.clone();
        change(&mut changed);
        changed
    }

    /// Finds the source of `table`.
    ///
    /// # Panics
    /// Panics when the boundary reads no such table.
    fn source<'a>(
        boundary: &'a mut AuthorizationBoundary,
        table: &TableRef,
    ) -> &'a mut AuthorizedSource {
        let table = table.fqn();
        let mut sources = boundary.sources.iter_mut();
        sources
            .find(|source| source.table == table)
            .expect("the table is read")
    }

    /// Requires every case to be refused for `tenant`, whichever of its tables
    /// is asked for and wherever in the boundary the fault lies.
    ///
    /// # Panics
    /// Panics when a case is admitted, naming it.
    fn refuses_each<const CASES: usize>(
        tenant: DataTenantId,
        cases: [(&str, AuthorizationBoundary); CASES],
    ) {
        let [lifecycle, _] = private_tables();
        let spans = TableRef::new(BifrostNamespace::Traces, "spans");
        for (label, boundary) in cases {
            for table in [&spans, &lifecycle] {
                assert_eq!(
                    boundary.validate(tenant, table),
                    Err(BifrostSecurityViolationKind::PeerAssignmentAuthority),
                    "{label}"
                );
            }
        }
    }

    /// A boundary that is incomplete, belongs to another tenant or does not
    /// cover the table is refused before any catalog read.
    ///
    /// # Panics
    /// Panics when a changed boundary is admitted.
    #[tokio::test]
    async fn a_peer_refuses_an_incomplete_boundary() {
        let tenant = DataTenantId::new_v7();
        let context = reader(tenant, Some("checkout"));
        let spans = TableRef::new(BifrostNamespace::Traces, "spans");
        let unread = TableRef::new(BifrostNamespace::Verification, "approvals");
        let granted = executions(&context, Some(output(true)));
        assert_eq!(
            granted.validate(tenant, &unread),
            Err(BifrostSecurityViolationKind::PeerAssignmentAuthority)
        );
        assert_eq!(
            granted.validate(DataTenantId::new_v7(), &spans),
            Err(BifrostSecurityViolationKind::PeerTenant)
        );

        let execution_read = canonical(&Permission::executions_read_any()).expect("JSON");
        let no_parents = canonical_digest(&VerificationRowScope::NotApplicable).expect("a digest");
        refuses_each(
            tenant,
            [
                ("no operation", changed(&granted, |b| b.operation.clear())),
                (
                    "another operation",
                    changed(&granted, |b| b.operation = execution_read),
                ),
                ("no ceilings", changed(&granted, |b| b.ceilings.clear())),
                (
                    "shortened ceilings",
                    changed(&granted, |b| b.ceilings.truncate(70)),
                ),
                ("no sources", changed(&granted, |b| b.sources.clear())),
                (
                    "a source twice",
                    changed(&granted, |b| b.sources.push(b.sources[2].clone())),
                ),
                (
                    "a shortened UID",
                    changed(&granted, |b| source(b, &spans).table_uid.truncate(15)),
                ),
                (
                    "no managed parents",
                    changed(&granted, |b| b.managed_parents = None),
                ),
                (
                    "empty managed parents",
                    changed(&granted, |b| b.managed_parents = Some(String::new())),
                ),
                (
                    "the parents of no managed table",
                    changed(&granted, |b| b.managed_parents = Some(no_parents)),
                ),
                (
                    "managed parents beside ordinary tables alone",
                    changed(&granted, |b| {
                        b.sources.retain(|source| source.table == spans.fqn());
                    }),
                ),
            ],
        );
    }

    /// A boundary that names grants its reader cannot hold for a table is
    /// refused before any catalog read.
    ///
    /// # Panics
    /// Panics when a changed boundary is admitted.
    #[tokio::test]
    async fn a_peer_refuses_grants_of_another_source() {
        let tenant = DataTenantId::new_v7();
        let context = reader(tenant, Some("checkout"));
        let spans = TableRef::new(BifrostNamespace::Traces, "spans");
        let [lifecycle, history] = private_tables();
        let granted = executions(&context, Some(output(true)));
        let history_only = executions(&context, Some(output(false)));
        let grant =
            |grant: ExecutionGrant, tenant| vec![grant.table_uid(tenant).into_bytes().to_vec()];
        let summary = grant(ExecutionGrant::Summary, tenant);
        let input = grant(ExecutionGrant::Input, tenant);
        let foreign = grant(ExecutionGrant::Output, DataTenantId::new_v7());
        let physical = vec![PINNED.as_bytes().to_vec()];
        let regrant = |boundary, table, grants: &[Vec<u8>]| {
            changed(boundary, |b| source(b, table).grants = grants.to_vec())
        };
        refuses_each(
            tenant,
            [
                (
                    "a granted ordinary table",
                    regrant(&granted, &spans, &summary),
                ),
                (
                    "a summary for a history",
                    regrant(&granted, &history, &summary),
                ),
                ("a foreign history", regrant(&granted, &history, &foreign)),
                (
                    "a physical UID as a grant",
                    regrant(&granted, &history, &physical),
                ),
                ("a raw history", regrant(&granted, &history, &[])),
                ("a raw lifecycle", regrant(&granted, &lifecycle, &[])),
                ("a history not read", regrant(&granted, &lifecycle, &input)),
                (
                    "a lifecycle under more than its history",
                    regrant(&history_only, &history, &input),
                ),
                (
                    "a history-only lifecycle alone",
                    changed(&history_only, |b| {
                        b.sources.retain(|source| source.table != history.fqn());
                    }),
                ),
            ],
        );
    }

    /// A peer decodes exactly the encoding its leader digested, within bounds.
    ///
    /// # Panics
    /// Panics when another encoding is accepted.
    #[tokio::test]
    async fn a_peer_decodes_only_the_canonical_encoding() {
        let context = reader(DataTenantId::new_v7(), Some("checkout"));
        let canonical = executions(&context, Some(output(true))).encode_to_vec();
        // An unknown field decodes to the same boundary.
        let extended = [canonical.as_slice(), &[0x78, 0x01]].concat();
        let oversized = vec![0; MAX_AUTHORIZATION_BYTES + 1];
        for refused in [&[][..], &extended, &canonical[1..], &oversized] {
            assert_eq!(AuthorizationBoundary::from_canonical(refused), None);
        }
    }
}
