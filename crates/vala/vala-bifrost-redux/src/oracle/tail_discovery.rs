//! Authenticated query-scoped discovery of active Scribe live streams.
//!
//! Oracle lists each pinned table's reported streams on its frozen Scribe
//! roster before planning; the routes name exact Scribe incarnations, writer
//! epochs, and the capture each Scribe retains for the query until released
//! or expired.

use wyrd_spec::vala::api::{TailStreamIdentity, TenantTableBinding, TimePartitionWire};

use super::*;

/// One query-scoped live-tail route discovered from an authoritative Scribe.
pub struct DiscoveredTailRoute {
    /// Exact time partition retained by the Scribe stream.
    pub time_partition: TimePartitionWire,
    /// Exact node and writer epoch returned by discovery.
    pub stream: TailStreamIdentity,
    /// Live bytes the listing's scope reads in this partition.
    pub bytes: u64,
    /// Capture the reporting Scribe retains for this query; fragments read
    /// only this capture.
    pub capture_id: uuid::Uuid,
}

/// One table's query-scoped discovery: every reported route plus the
/// publication revision each answering Scribe reported in the same capture.
#[derive(Default)]
pub struct DiscoveredTail {
    /// Routes of every retained capture.
    pub routes: Vec<DiscoveredTailRoute>,
    /// Each answering Scribe's node and the table revision its last locally
    /// completed publication committed at, an empty capture included.
    ///
    /// Oracle compares each with the cut's revision for that node: a higher
    /// reported revision means the cut lacks rows that Scribe no longer
    /// serves live.
    pub revisions: Vec<(uuid::Uuid, i64)>,
}

/// Query-scoped resolver for live Scribe streams.
#[async_trait::async_trait]
pub trait TailStreamDiscovery: Send + Sync {
    /// Lists active streams for one binding on exactly the frozen Scribes,
    /// each with the bytes `scope` reads there, and every answering Scribe's
    /// publication revision.
    ///
    /// `scribes` is the query attempt's frozen roster; discovery never rereads
    /// membership, so every route names a participant of that one cut. Each
    /// listing retains a capture bound to `query_id` that expires at
    /// `deadline`. When any listing fails, the captures the others retained
    /// are released before the error returns.
    ///
    /// # Errors
    /// Returns the listing's [`TailReadError`] class:
    /// [`TailReadError::Unavailable`] only when a Scribe cannot be reached or
    /// refuses as unavailable, [`TailReadError::StaleIdentity`] when a listed
    /// stream names another incarnation or epoch than the frozen participant,
    /// [`TailReadError::DeadlineElapsed`] at the deadline, and the fatal
    /// [`TailReadError::Authorization`], [`TailReadError::Binding`], or
    /// [`TailReadError::State`] class for credential, tenant, binding, or
    /// malformed-response failures.
    async fn discover(
        &self,
        binding: &TenantTableBinding,
        scope: &crate::scan_sizing::ScanScope,
        scribes: &[OracleQueryParticipant],
        query_id: uuid::Uuid,
        deadline: Instant,
    ) -> Result<DiscoveredTail, TailReadError>;

    /// Releases captures this discovery retained for `query_id`, waiting no
    /// later than the query's `deadline`.
    ///
    /// Best effort: a capture that cannot be released, or whose Scribe has not
    /// answered by `deadline`, expires there on its Scribe, so a failure is
    /// logged and never returned and a stalled peer cannot keep the caller
    /// waiting past the query.
    async fn release(
        &self,
        binding: &TenantTableBinding,
        query_id: uuid::Uuid,
        captures: &[(OracleQueryParticipant, uuid::Uuid)],
        deadline: Instant,
    );

    /// Returns `true` when this discovery owner can prove in O(1) without I/O
    /// that none of `scribes` currently hold active live streams or newer
    /// publication revisions.
    fn has_no_active_routes_fast(&self, _scribes: &[OracleQueryParticipant]) -> bool {
        false
    }

    /// Returns an epoch-valid persisted-only proof token for `scribes`, or
    /// `None` when persisted-only caching cannot be proven without contacting
    /// `scribes` directly.
    ///
    /// A cached persisted-only proof remains valid only while this epoch, the
    /// frozen Scribe roster `(node_id, fencing_token)` set, and the catalog's
    /// cut-cache generation are unchanged. Any Scribe route publication, cut
    /// advance, or membership/epoch change advances or clears this epoch so the
    /// next query immediately re-verifies live routes.
    fn persisted_only_epoch(
        &self,
        scribes: &[OracleQueryParticipant],
    ) -> Option<PersistedOnlyEpoch> {
        if scribes.is_empty() || self.has_no_active_routes_fast(scribes) {
            Some(PersistedOnlyEpoch { epoch: 0 })
        } else {
            None
        }
    }

    /// Toggles a test-tier discovery outage without changing production behavior.
    #[cfg(feature = "test-support")]
    fn set_unavailable_for_test(&self, _unavailable: bool) {}
}

/// Monotonic discovery/publication epoch stamping a cached persisted-only
/// proof for a frozen Scribe roster.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PersistedOnlyEpoch {
    /// Epoch value reported by [`TailStreamDiscovery::persisted_only_epoch`].
    pub epoch: u64,
}

/// One table's cached persisted-only proof bound to a specific discovery epoch,
/// frozen Scribe roster fingerprint, and catalog cut-cache generation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PersistedOnlyProof {
    /// Discovery epoch active when `discover_live_routes` observed zero routes.
    epoch: PersistedOnlyEpoch,
    /// Sorted `(node_id, fencing_token)` pairs of the frozen Scribe roster.
    roster: Vec<(uuid::Uuid, u64)>,
    /// Catalog cut-cache listener generation active when verified.
    cut_generation: u64,
}

/// Per-table cache of epoch-valid persisted-only proofs owned by
/// [`super::BifrostOracle`].
///
/// Allows warm persisted-only queries to skip `discover_live_routes` safely
/// across single-node and distributed deployments while immediately
/// invalidating whenever a Scribe route publication, cut advance, or Scribe
/// roster/epoch change occurs.
#[derive(Debug, Default)]
pub(super) struct PersistedOnlyProofCache {
    /// Proofs keyed by `(tenant_id, logical_namespace, table_name)`.
    entries: std::sync::RwLock<
        std::collections::HashMap<(DataTenantId, String, String), PersistedOnlyProof>,
    >,
}

impl PersistedOnlyProofCache {
    /// Builds a canonical sorted `(node_id, fencing_token)` fingerprint for
    /// `scribes`.
    fn roster_fingerprint(scribes: &[OracleQueryParticipant]) -> Vec<(uuid::Uuid, u64)> {
        let mut fp: Vec<(uuid::Uuid, u64)> = scribes
            .iter()
            .map(|s| (s.node_id.as_uuid(), s.fencing_token))
            .collect();
        fp.sort_unstable();
        fp
    }

    /// Returns `true` when every table in `bindings` has a cached proof
    /// matching `(epoch, scribes, cut_generation)`.
    #[must_use]
    pub(super) fn is_valid_for_all(
        &self,
        tenant: DataTenantId,
        bindings: &[&crate::catalog::TenantTableBinding],
        epoch: PersistedOnlyEpoch,
        scribes: &[OracleQueryParticipant],
        cut_generation: u64,
    ) -> bool {
        if bindings.is_empty() {
            return true;
        }
        let roster = Self::roster_fingerprint(scribes);
        let guard = self
            .entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        bindings.iter().all(|binding| {
            guard
                .get(&(
                    tenant,
                    binding.logical_namespace.clone(),
                    binding.table_name.clone(),
                ))
                .is_some_and(|proof| {
                    proof.epoch == epoch
                        && proof.cut_generation == cut_generation
                        && proof.roster == roster
                })
        })
    }

    /// Records an epoch-valid persisted-only proof for every table in
    /// `bindings`.
    pub(super) fn record_persisted_only(
        &self,
        tenant: DataTenantId,
        bindings: &[&crate::catalog::TenantTableBinding],
        epoch: PersistedOnlyEpoch,
        scribes: &[OracleQueryParticipant],
        cut_generation: u64,
    ) {
        let proof = PersistedOnlyProof {
            epoch,
            roster: Self::roster_fingerprint(scribes),
            cut_generation,
        };
        let mut guard = self
            .entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for binding in bindings {
            guard.insert(
                (
                    tenant,
                    binding.logical_namespace.clone(),
                    binding.table_name.clone(),
                ),
                proof.clone(),
            );
        }
    }

    /// Invalidates cached proofs for every table in `bindings`.
    pub(super) fn invalidate(
        &self,
        tenant: DataTenantId,
        bindings: &[&crate::catalog::TenantTableBinding],
    ) {
        let mut guard = self
            .entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for binding in bindings {
            guard.remove(&(
                tenant,
                binding.logical_namespace.clone(),
                binding.table_name.clone(),
            ));
        }
    }
}

/// Converts a pinned catalog binding to the private discovery wire shape.
///
/// # Errors
/// Returns visibility unavailable when the catalog namespace is malformed.
pub(super) fn wire_binding(cut: &PinnedSealedTable) -> Result<TenantTableBinding, BifrostError> {
    Ok(TenantTableBinding {
        tenant_id: cut.binding.tenant,
        namespace: cut
            .binding
            .logical_namespace
            .strip_prefix("bifrost.")
            .ok_or(BifrostError::QueryVisibilityUnavailable)?
            .to_owned(),
        table: cut.binding.table_name.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{Namespace, TableRef};
    use wyrd_spec::vala::api::{ClusterCapabilities, ClusterRole, NodeId};

    fn participant(id: u128, fencing_token: u64) -> OracleQueryParticipant {
        OracleQueryParticipant {
            node_id: NodeId::new(uuid::Uuid::from_u128(id)).expect("node id"),
            endpoint: "127.0.0.1:4100".to_owned(),
            role: ClusterRole::Scribe,
            fencing_token,
            capabilities: ClusterCapabilities::default(),
        }
    }

    fn binding(tenant: DataTenantId, table: &str) -> crate::catalog::TenantTableBinding {
        crate::catalog::TenantTableBinding::from_table_ref(
            tenant,
            TableRef::new(Namespace::Analytics, table),
        )
    }

    /// Proves that [`PersistedOnlyProofCache`] validates warm persisted-only
    /// queries under a matching `(epoch, roster, cut_generation)` and
    /// immediately invalidates on epoch advance, Scribe fencing-token change,
    /// cut-generation advance, or explicit invalidation.
    #[test]
    fn persisted_only_proof_validates_and_invalidates_on_epoch_roster_or_cut_change() {
        let cache = PersistedOnlyProofCache::default();
        let tenant = DataTenantId::new(uuid::Uuid::now_v7()).expect("tenant");
        let b1 = binding(tenant, "hits");
        let bindings = [&b1];
        let scribes = [participant(1, 10), participant(2, 20)];
        let epoch1 = PersistedOnlyEpoch { epoch: 5 };

        assert!(
            !cache.is_valid_for_all(tenant, &bindings, epoch1, &scribes, 1),
            "unrecorded table must not skip live discovery"
        );

        cache.record_persisted_only(tenant, &bindings, epoch1, &scribes, 1);
        assert!(
            cache.is_valid_for_all(tenant, &bindings, epoch1, &scribes, 1),
            "matching epoch, roster, and cut_generation must validate"
        );
        // Epoch bump (e.g. Scribe route publication) invalidates immediately.
        assert!(
            !cache.is_valid_for_all(
                tenant,
                &bindings,
                PersistedOnlyEpoch { epoch: 6 },
                &scribes,
                1
            ),
            "epoch bump must invalidate persisted-only proof"
        );
        // Scribe fencing token advance invalidates immediately.
        let bumped_scribes = [participant(1, 10), participant(2, 21)];
        assert!(
            !cache.is_valid_for_all(tenant, &bindings, epoch1, &bumped_scribes, 1),
            "Scribe fencing-token bump must invalidate persisted-only proof"
        );
        // Cut generation advance invalidates immediately.
        assert!(
            !cache.is_valid_for_all(tenant, &bindings, epoch1, &scribes, 2),
            "cut_generation bump must invalidate persisted-only proof"
        );
        // Explicit invalidation clears the proof.
        cache.invalidate(tenant, &bindings);
        assert!(
            !cache.is_valid_for_all(tenant, &bindings, epoch1, &scribes, 1),
            "explicit invalidation must clear persisted-only proof"
        );
    }
}
