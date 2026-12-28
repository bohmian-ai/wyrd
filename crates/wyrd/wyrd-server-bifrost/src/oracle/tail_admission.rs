//! Admission of live listings to this process's own Scribe.
//!
//! A listing is where a query's authority reaches a Scribe: Oracle sends the
//! authorization boundary the query runs under, and this owner judges it
//! against facts the Scribe holds itself before any live state is captured.
//! The retained capture then stands for that decision, so its fragments repeat
//! none of it. The private listing RPC and this process's own Oracle both come
//! through here.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bifrost_oracle::catalog::{BifrostCatalog, BifrostCatalogError, RegisteredTable};
use bifrost_oracle::oracle::boundary::{AuthorizationBoundary, MAX_AUTHORIZATION_BYTES};
use bifrost_oracle::oracle::peer::{
    ListingTicketClaims, MAX_LISTING_CONTEXT_BYTES, PeerSecurityAudit, PeerSecurityError,
    listing_body_digest,
};
use bifrost_oracle::scan_sizing::ScanScope;
use bifrost_oracle::scribe::tail_rpc::{
    FetchLiveTailService, TailCapture, TailReadError, binding_from_wire,
};
use wyrd_spec::vala::api::{BifrostSecurityViolationKind, NodeId, TenantTableBinding};
use wyrd_tonic::prost::Message;
use wyrd_tonic::wyrd::v1 as proto;

use super::peer_authority::context_expiry_valid;

/// How long a Scribe accepts a listing context after it was built.
///
/// Half the window every receiver allows, which leaves the rest for clocks
/// that disagree; a query whose first listing has to connect still fits.
const LISTING_CONTEXT_TTL: Duration = Duration::from_secs(15);

/// How far past the longest query a capture's expiry may lie, for the clocks
/// of two nodes to disagree.
const EXPIRY_SKEW: Duration = Duration::from_secs(30);

/// One query attempt's listing of one table on one frozen Scribe.
#[derive(Clone, Copy)]
pub struct TailListing<'a> {
    /// Scribe node the attempt froze.
    pub node_id: NodeId,
    /// Writer epoch the attempt froze that node at.
    pub fence: u64,
    /// Tenant and table to list, in the discovery wire spelling.
    pub binding: &'a TenantTableBinding,
    /// Columns and filters the reported bytes are scoped to.
    pub scope: &'a ScanScope,
    /// Query attempt the capture belongs to.
    pub query_id: uuid::Uuid,
    /// Authorization boundary the query runs under.
    pub authorization: &'a AuthorizationBoundary,
    /// Query deadline, at which the capture expires.
    pub expires_at: SystemTime,
}

impl TailListing<'_> {
    /// Encodes this listing for the private RPC, bound to the Scribe
    /// incarnation it names.
    ///
    /// # Errors
    /// Returns [`TailReadError::DeadlineElapsed`] when the query deadline is
    /// not ahead, and [`TailReadError::State`] when the boundary or the request
    /// exceeds its bound.
    pub fn to_wire(self) -> Result<proto::ListActiveStreamsRequest, TailReadError> {
        let now = SystemTime::now();
        let remaining = self
            .expires_at
            .duration_since(now)
            .map_err(|_| TailReadError::DeadlineElapsed)?;
        let unbounded = || TailReadError::State {
            detail: "tail listing exceeds its bound".to_owned(),
        };
        let authorization = self.authorization.encode_to_vec();
        if authorization.len() > MAX_AUTHORIZATION_BYTES {
            return Err(unbounded());
        }
        let (columns, filters) = self.scope.to_wire();
        let mut request = proto::ListActiveStreamsRequest {
            binding: Some(self.binding.clone().into()),
            columns,
            filters,
            query_id: self.query_id.as_bytes().to_vec(),
            expires_at_unix_ms: unix_ms(self.expires_at).ok_or_else(unbounded)?,
            authorization,
            context: None,
        };
        let accepted_until = unix_ms(now + remaining.min(LISTING_CONTEXT_TTL))
            .and_then(|millis| i64::try_from(millis).ok())
            .ok_or_else(unbounded)?;
        let context = listing_body_digest(&request.encode_to_vec())
            .map(|digest| {
                ListingTicketClaims::new(self.node_id, self.fence, digest, accepted_until)
            })
            .and_then(|claims| claims.to_context())
            .map_err(|_| unbounded())?;
        request.context = Some(context.into());
        Ok(request)
    }
}

/// Returns `at` in milliseconds since the Unix epoch, when it is after it.
fn unix_ms(at: SystemTime) -> Option<u64> {
    at.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
}

/// Why a listing was not answered.
enum ListingRefusal {
    /// A security refusal, audited and scrubbed for the caller.
    Refused(BifrostSecurityViolationKind),
    /// The listing names another incarnation than this Scribe. Audited, and
    /// kept distinct for the caller, whose roster a restart makes stale.
    Stale(BifrostSecurityViolationKind),
    /// The listing was allowed but could not be served.
    Failed(TailReadError),
}

impl From<PeerSecurityError> for ListingRefusal {
    /// Classifies a listing context that does not match its receiver.
    fn from(error: PeerSecurityError) -> Self {
        match error {
            PeerSecurityError::Audience => Self::Stale(BifrostSecurityViolationKind::PeerAudience),
            PeerSecurityError::Fence => Self::Stale(BifrostSecurityViolationKind::PeerFence),
            PeerSecurityError::Operation => {
                Self::Refused(BifrostSecurityViolationKind::PeerStageBinding)
            }
            PeerSecurityError::Body => Self::Refused(BifrostSecurityViolationKind::PeerFragment),
            _ => Self::Refused(BifrostSecurityViolationKind::PeerSignature),
        }
    }
}

/// The one way a query's listing reaches this process's live Scribe state.
///
/// It decides from the Scribe's own identity, clock and catalog, before
/// [`FetchLiveTailService`] captures anything, and even when nothing is live.
/// A refusal is staged once for audit on the system-owner chain, since nothing
/// this Scribe trusts has bound a tenant yet, and tells the caller no reason.
pub struct TailAdmission {
    /// Live source captured once a listing is admitted.
    tail: Arc<FetchLiveTailService>,
    /// Catalog whose registration a listed table must match; `None` only for
    /// a fixture without a database, which admits no table.
    catalog: Option<Arc<BifrostCatalog>>,
    /// Sink for security refusals.
    audit: Arc<dyn PeerSecurityAudit>,
    /// Longest deadline any query runs under, the planner's own bound.
    max_query: Duration,
}

impl TailAdmission {
    /// Creates the admission of `tail`, checking tables against `catalog`.
    #[must_use]
    pub fn new(
        tail: Arc<FetchLiveTailService>,
        catalog: Arc<BifrostCatalog>,
        audit: Arc<dyn PeerSecurityAudit>,
        max_query: Duration,
    ) -> Self {
        Self {
            tail,
            catalog: Some(catalog),
            audit,
            max_query,
        }
    }

    /// Creates an admission that knows no table, for the refusals decided
    /// before a catalog is asked.
    #[cfg(test)]
    pub(super) fn without_catalog(
        tail: Arc<FetchLiveTailService>,
        audit: Arc<dyn PeerSecurityAudit>,
    ) -> Self {
        Self {
            tail,
            catalog: None,
            audit,
            max_query: Duration::from_secs(60),
        }
    }

    /// Borrows the live source, whose captures the caller releases directly.
    #[must_use]
    pub const fn tail(&self) -> &Arc<FetchLiveTailService> {
        &self.tail
    }

    /// Admits one listing received on the private RPC and captures its table.
    ///
    /// The context must address this Scribe incarnation at the supported
    /// protocol and describe exactly the request that arrived. The listing it
    /// binds is then judged by [`Self::list`].
    ///
    /// # Errors
    /// Returns [`TailReadError::Authorization`] for an absent, malformed,
    /// expired or misbound context and for a malformed request, and the
    /// failures of [`Self::list`].
    pub async fn list_wire(
        &self,
        request: proto::ListActiveStreamsRequest,
    ) -> Result<TailCapture, TailReadError> {
        let admitted = self.admit_wire(request).await;
        self.settle(admitted)
    }

    /// Admits one listing from this process's own Oracle and captures its
    /// table.
    ///
    /// The listing must name this Scribe incarnation, end within the longest
    /// query, carry a complete boundary that covers the table, and pin the UID
    /// this Scribe's catalog registers the table under. That last check costs
    /// at most one catalog statement, and none once the UID is cached.
    ///
    /// # Errors
    /// Returns [`TailReadError::StaleIdentity`] for another incarnation,
    /// [`TailReadError::Authorization`] for every other refusal,
    /// [`TailReadError::DeadlineElapsed`] when the deadline passes first, and
    /// [`TailReadError::State`] when the catalog or live state cannot be read.
    pub async fn list(&self, listing: TailListing<'_>) -> Result<TailCapture, TailReadError> {
        let admitted = self.admit(listing).await;
        self.settle(admitted)
    }

    /// Stages a refusal once and scrubs it for the caller.
    ///
    /// # Errors
    /// Returns the failure or the scrubbed refusal unchanged in class.
    fn settle(
        &self,
        admitted: Result<TailCapture, ListingRefusal>,
    ) -> Result<TailCapture, TailReadError> {
        admitted.map_err(|refusal| {
            let (violation, error) = match refusal {
                ListingRefusal::Failed(error) => return error,
                ListingRefusal::Stale(violation) => (violation, TailReadError::StaleIdentity),
                ListingRefusal::Refused(violation) => (
                    violation,
                    TailReadError::Authorization {
                        detail: "tail listing is not authorized".to_owned(),
                    },
                ),
            };
            tracing::warn!(?violation, "Scribe refused a live listing");
            self.audit.stage_unverified_ticket_rejection(violation);
            error
        })
    }

    /// Checks the context of a received request, then admits its listing.
    ///
    /// # Errors
    /// Returns the refusal [`Self::list_wire`] settles.
    async fn admit_wire(
        &self,
        mut request: proto::ListActiveStreamsRequest,
    ) -> Result<TailCapture, ListingRefusal> {
        let malformed = || ListingRefusal::Refused(BifrostSecurityViolationKind::PeerSignature);
        let claims = request
            .context
            .take()
            .filter(|context| context.claims_bytes.len() <= MAX_LISTING_CONTEXT_BYTES)
            .and_then(|context| ListingTicketClaims::decode(context.claims_bytes.as_slice()).ok())
            .ok_or_else(malformed)?;
        let stream = self.tail.stream();
        let node_id = NodeId::new(stream.node_id.as_uuid());
        let fence = u64::try_from(stream.writer_epoch.as_i64())
            .map_err(|_| ListingRefusal::Stale(BifrostSecurityViolationKind::PeerFence))?;
        claims.verify(
            node_id,
            fence,
            &listing_body_digest(&request.encode_to_vec())?,
        )?;
        if !context_expiry_valid(claims.expires_at_ms, chrono::Utc::now()) {
            return Err(ListingRefusal::Refused(
                BifrostSecurityViolationKind::PeerReplay,
            ));
        }
        let binding = request
            .binding
            .and_then(|binding| TenantTableBinding::try_from(binding).ok())
            .ok_or_else(malformed)?;
        let authorization = AuthorizationBoundary::from_canonical(&request.authorization).ok_or(
            ListingRefusal::Refused(BifrostSecurityViolationKind::PeerAssignmentAuthority),
        )?;
        self.admit(TailListing {
            node_id,
            fence,
            binding: &binding,
            scope: &ScanScope::from_wire(request.columns, &request.filters),
            query_id: uuid::Uuid::from_slice(&request.query_id).map_err(|_| malformed())?,
            authorization: &authorization,
            expires_at: UNIX_EPOCH
                .checked_add(Duration::from_millis(request.expires_at_unix_ms))
                .ok_or_else(malformed)?,
        })
        .await
    }

    /// Judges one listing against this Scribe, then captures its table.
    ///
    /// # Errors
    /// Returns the refusal [`Self::list`] settles.
    #[tracing::instrument(name = "bifrost.scribe.listing", skip_all)]
    async fn admit(&self, listing: TailListing<'_>) -> Result<TailCapture, ListingRefusal> {
        let stream = self.tail.stream();
        if listing.node_id.as_uuid() != stream.node_id.as_uuid() {
            return Err(PeerSecurityError::Audience.into());
        }
        if i64::try_from(listing.fence).ok() != Some(stream.writer_epoch.as_i64()) {
            return Err(PeerSecurityError::Fence.into());
        }
        let elapsed = || ListingRefusal::Failed(TailReadError::DeadlineElapsed);
        let remaining = listing
            .expires_at
            .duration_since(SystemTime::now())
            .map_err(|_| elapsed())?;
        if remaining > self.max_query + EXPIRY_SKEW {
            return Err(ListingRefusal::Refused(
                BifrostSecurityViolationKind::PeerReplay,
            ));
        }
        let uncovered = BifrostSecurityViolationKind::PeerAssignmentAuthority;
        let binding =
            binding_from_wire(listing.binding).map_err(|_| ListingRefusal::Refused(uncovered))?;
        let pinned = listing
            .authorization
            .validate(binding.tenant, &binding.table_ref)
            .map_err(ListingRefusal::Refused)?;
        let digest = listing
            .authorization
            .digest()
            .map_err(|_| ListingRefusal::Refused(uncovered))?;
        let table = tokio::time::timeout(
            remaining,
            self.registered_table(binding, pinned, Instant::now() + remaining),
        )
        .await
        .map_err(|_| elapsed())??;
        self.tail
            .capture_active_streams(
                table,
                listing.scope,
                listing.query_id,
                digest,
                listing.expires_at,
            )
            .await
            .map_err(ListingRefusal::Failed)
    }

    /// Resolves `binding` in this Scribe's catalog and requires the UID the
    /// query pinned.
    ///
    /// A cached cut serves only when it was read within the longest query
    /// before `deadline`, the bound the planner reads its own cut under.
    ///
    /// # Errors
    /// Refuses a table that is not registered under `pinned`, and fails when
    /// the catalog cannot be read.
    async fn registered_table(
        &self,
        binding: bifrost_oracle::catalog::TenantTableBinding,
        pinned: bifrost_oracle::catalog::TableUid,
        deadline: Instant,
    ) -> Result<RegisteredTable, ListingRefusal> {
        let unregistered =
            ListingRefusal::Refused(BifrostSecurityViolationKind::PeerAssignmentAuthority);
        let Some(catalog) = &self.catalog else {
            return Err(unregistered);
        };
        catalog
            .registered_table(binding, pinned, deadline.checked_sub(self.max_query))
            .await
            .map_err(|error| match error {
                BifrostCatalogError::TableNotFound(_) => unregistered,
                error => {
                    tracing::error!(%error, "Scribe could not resolve a listed table");
                    ListingRefusal::Failed(TailReadError::State {
                        detail: "listed table did not resolve".to_owned(),
                    })
                }
            })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use bifrost_oracle::catalog::{TableRef, TableUid};
    use bifrost_oracle::namespaces::BifrostNamespace;
    use bifrost_oracle::oracle::dispatcher::PEER_PROTOCOL_VERSION;
    use bifrost_oracle::scribe::memtable::Memtable;
    use bifrost_oracle::stream_identity::{NodeId as StreamNodeId, StreamIdentity, WriterEpoch};
    use wyrd_spec::DataTenantId;

    use super::super::peer_authority::tests::{AuditCall, RecordingPeerAudit};
    use super::*;

    /// Builds the admission of an empty Scribe at `epoch` on `node`, which has
    /// no database, and the audit its refusals land in.
    pub(in crate::oracle) fn offline(
        node: uuid::Uuid,
        epoch: i64,
    ) -> (Arc<TailAdmission>, Arc<RecordingPeerAudit>) {
        let audit = Arc::new(RecordingPeerAudit::default());
        let tail = Arc::new(FetchLiveTailService::new(
            StreamIdentity::new(StreamNodeId::new(node), WriterEpoch::new(epoch)),
            Arc::new(Memtable::new()),
        ));
        let admission = TailAdmission::without_catalog(tail, audit.clone());
        (Arc::new(admission), audit)
    }

    /// The spans table of `tenant`, as a listing names it.
    pub(in crate::oracle) fn spans(tenant_id: DataTenantId) -> TenantTableBinding {
        TenantTableBinding {
            tenant_id,
            namespace: "traces".to_owned(),
            table: "spans".to_owned(),
        }
    }

    /// The boundary of a reader of `tenant`'s spans table.
    pub(in crate::oracle) fn spans_boundary(tenant: DataTenantId) -> AuthorizationBoundary {
        let table = TableRef::new(BifrostNamespace::Traces, "spans");
        AuthorizationBoundary::for_test(tenant, &[(table, TableUid::from_bytes([1; 16]))])
    }

    /// Replaces the context of `request` with one `change`d from the claims
    /// that describe it.
    ///
    /// # Panics
    /// Panics when the claims cannot be built.
    fn rebind(
        request: &mut proto::ListActiveStreamsRequest,
        node: uuid::Uuid,
        change: impl FnOnce(&mut ListingTicketClaims),
    ) {
        request.context = None;
        let digest = listing_body_digest(&request.encode_to_vec()).expect("a body digest");
        let expires = chrono::Utc::now().timestamp_millis() + 5_000;
        let mut claims = ListingTicketClaims::new(NodeId::new(node), 7, digest, expires);
        change(&mut claims);
        request.context = Some(claims.to_context().expect("a context").into());
    }

    /// Every received listing that does not address this Scribe incarnation at
    /// this protocol, describe its own body, and carry a boundary covering its
    /// table is refused before live state is touched, with one audit on the
    /// system chain whatever tenant it names. The table is unknown here, so
    /// even the correct request ends at the catalog check.
    ///
    /// # Panics
    /// Panics when a request is answered, begins a capture, or is audited
    /// otherwise.
    #[tokio::test]
    async fn a_received_listing_is_judged_before_any_capture() {
        use BifrostSecurityViolationKind as Kind;
        type Change = fn(&mut proto::ListActiveStreamsRequest, uuid::Uuid);

        let node = uuid::Uuid::now_v7();
        let tenant = DataTenantId::new_v7();
        let cases: [(&str, bool, Kind, Change); 14] = [
            (
                "an unknown table",
                false,
                Kind::PeerAssignmentAuthority,
                |_, _| {},
            ),
            ("no context", false, Kind::PeerSignature, |request, _| {
                request.context = None;
            }),
            (
                "an oversized context",
                false,
                Kind::PeerSignature,
                |request, _| {
                    request.context = Some(proto::PeerContext {
                        claims_bytes: vec![0; MAX_LISTING_CONTEXT_BYTES + 1],
                    });
                },
            ),
            (
                "the previous protocol",
                false,
                Kind::PeerStageBinding,
                |request, node| {
                    rebind(request, node, |claims| {
                        claims.protocol_version = PEER_PROTOCOL_VERSION - 1;
                    });
                },
            ),
            ("another node", true, Kind::PeerAudience, |request, _| {
                rebind(request, uuid::Uuid::now_v7(), |_| {});
            }),
            (
                "another writer epoch",
                true,
                Kind::PeerFence,
                |request, node| {
                    rebind(request, node, |claims| claims.destination_fence = 8);
                },
            ),
            (
                "an expired context",
                false,
                Kind::PeerReplay,
                |request, node| {
                    rebind(request, node, |claims| claims.expires_at_ms = 1);
                },
            ),
            (
                "a changed attempt",
                false,
                Kind::PeerFragment,
                |request, _| {
                    request.query_id = uuid::Uuid::now_v7().as_bytes().to_vec();
                },
            ),
            (
                "a changed scope",
                false,
                Kind::PeerFragment,
                |request, _| {
                    request.columns.push("attributes".to_owned());
                },
            ),
            (
                "a changed expiry",
                false,
                Kind::PeerFragment,
                |request, _| {
                    request.expires_at_unix_ms += 1;
                },
            ),
            (
                "a changed boundary",
                false,
                Kind::PeerFragment,
                |request, _| {
                    request.authorization.push(0);
                },
            ),
            (
                "no boundary",
                false,
                Kind::PeerAssignmentAuthority,
                |request, node| {
                    request.authorization.clear();
                    rebind(request, node, |_| {});
                },
            ),
            (
                "another tenant's boundary",
                false,
                Kind::PeerTenant,
                |request, node| {
                    request.authorization = spans_boundary(DataTenantId::new_v7()).encode_to_vec();
                    rebind(request, node, |_| {});
                },
            ),
            (
                "a boundary over another table",
                false,
                Kind::PeerAssignmentAuthority,
                |request, node| {
                    let binding = request.binding.as_mut().expect("a binding");
                    "logs".clone_into(&mut binding.namespace);
                    "records".clone_into(&mut binding.table);
                    rebind(request, node, |_| {});
                },
            ),
        ];
        for (description, stale, kind, change) in cases {
            let (admission, audit) = offline(node, 7);
            let mut request = TailListing {
                node_id: NodeId::new(node),
                fence: 7,
                binding: &spans(tenant),
                scope: &ScanScope::default(),
                query_id: uuid::Uuid::now_v7(),
                authorization: &spans_boundary(tenant),
                expires_at: SystemTime::now() + Duration::from_secs(20),
            }
            .to_wire()
            .expect("the listing encodes");
            change(&mut request, node);

            let refused = admission.list_wire(request).await;

            match refused {
                Err(TailReadError::StaleIdentity) => assert!(stale, "{description}"),
                Err(TailReadError::Authorization { detail }) => {
                    assert!(!stale, "{description}");
                    assert_eq!(detail, "tail listing is not authorized", "{description}");
                }
                other => panic!("{description} ended with {other:?}"),
            }
            assert_eq!(
                admission.tail().capture_attempts_for_test(),
                0,
                "{description}"
            );
            let calls: Vec<AuditCall> =
                std::mem::take(&mut *audit.calls.lock().expect("audit mutex"));
            assert_eq!(calls, [(None, kind)], "{description}");
        }
    }

    /// A capture may not outlive the longest query, which bounds how old a
    /// cached catalog fact it is checked against can be.
    ///
    /// # Panics
    /// Panics when a longer listing gets past its deadline check.
    #[tokio::test]
    async fn a_listing_ends_within_the_longest_query() {
        let node = uuid::Uuid::now_v7();
        let tenant = DataTenantId::new_v7();
        let (admission, audit) = offline(node, 7);
        let refused = admission
            .list(TailListing {
                node_id: NodeId::new(node),
                fence: 7,
                binding: &spans(tenant),
                scope: &ScanScope::default(),
                query_id: uuid::Uuid::now_v7(),
                authorization: &spans_boundary(tenant),
                expires_at: SystemTime::now() + Duration::from_secs(120),
            })
            .await;
        assert!(matches!(refused, Err(TailReadError::Authorization { .. })));
        assert_eq!(
            *audit.calls.lock().expect("audit mutex"),
            [(None, BifrostSecurityViolationKind::PeerReplay)]
        );
    }
}
