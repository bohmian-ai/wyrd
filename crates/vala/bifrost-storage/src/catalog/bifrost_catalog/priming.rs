//! Fenced, byte-bounded cache publication for metadata loaded before readiness.
//!
//! Priming loads the same cuts, metadata documents, snapshots, and footers a
//! query loads, through the same owners. What differs is admission: every
//! entry is published under a [`PrimingLease`], which holds only while the cut
//! it was derived from is still the node's current cut, and which stops
//! admitting once its [`PrimingBudget`] is spent.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use iceberg::io::object_cache::ObjectCache;
use iceberg::spec::TableMetadataRef;
use iceberg::table::Table;
use vala_sql::queries::oracle_reader_authority::TableCut;
use wyrd_spec::DataTenantId;

use super::{BifrostCatalog, PinnedSealedTable};
use crate::catalog::cut_cache::CutCache;
use crate::catalog::error::BifrostCatalogError;
use crate::catalog::{TableRef, TenantTableBinding};
use crate::namespaces::BifrostNamespace;
use crate::resources::{MetadataReservation, OracleMetadataResources};

/// Ledger ownership boot priming charged for one metadata document, shared by
/// everything that keeps the document in memory; a query's document has none.
pub(super) type DocumentCharge = Option<Arc<MetadataReservation>>;

/// Parsed metadata documents by location.
pub(super) type MetadataCache = mini_moka::sync::Cache<String, (TableMetadataRef, DocumentCharge)>;

/// Bytes one priming run may retain.
///
/// Each published entry carries its own reservation on the Oracle metadata
/// root, so dropping the budget leaves exactly the entries' charges behind.
#[derive(Debug)]
pub struct PrimingBudget {
    /// Most bytes this run may publish.
    limit: usize,
    /// Root that [`Self::reserve`] reserves from; `None` refuses such entries.
    resources: Option<OracleMetadataResources>,
    /// Bytes published so far, and whether an entry was refused for not
    /// fitting. Held across each insert so the count never leads the caches.
    spent: Mutex<(usize, bool)>,
}

impl PrimingBudget {
    /// A budget of `limit` bytes, reserving from `resources`.
    #[must_use]
    pub fn new(limit: usize, resources: Option<OracleMetadataResources>) -> Self {
        Self {
            limit,
            resources,
            spent: Mutex::default(),
        }
    }

    /// Locks the count; a poisoned lock is recovered, since a panicking insert
    /// leaves it unchanged.
    fn state(&self) -> MutexGuard<'_, (usize, bool)> {
        self.spent.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns the bytes this run may publish in total.
    #[must_use]
    pub const fn limit(&self) -> usize {
        self.limit
    }

    /// Returns the bytes published so far.
    #[must_use]
    pub fn spent(&self) -> usize {
        self.state().0
    }

    /// Reports whether an entry was refused because it did not fit.
    #[must_use]
    pub fn is_exhausted(&self) -> bool {
        self.state().1
    }

    /// Runs `insert` when `bytes` still fit, and counts them only when it
    /// returns a value, so an entry its cache refuses costs nothing.
    pub(crate) fn admit<R>(&self, bytes: usize, insert: impl FnOnce() -> Option<R>) -> Option<R> {
        let mut state = self.state();
        let total = self.total_with(&mut state, bytes)?;
        let inserted = insert()?;
        state.0 = total;
        Some(inserted)
    }

    /// The count once `bytes` more are published, or `None`, recording the
    /// refusal, when they do not fit.
    fn total_with(&self, state: &mut (usize, bool), bytes: usize) -> Option<usize> {
        let total = state.0.checked_add(bytes);
        let total = total.filter(|total| *total <= self.limit);
        state.1 |= total.is_none();
        total
    }

    /// Reserves `bytes` on the Oracle metadata root for an entry whose cache
    /// charges nothing itself, before [`Self::admit`] is entered.
    pub(crate) fn reserve(&self, bytes: usize) -> Option<MetadataReservation> {
        self.resources.as_ref()?.try_reserve_metadata(bytes).ok()
    }
}

/// Permission to publish entries derived from one table's cut.
///
/// The lease names one exact cached cut. An invalidation, a definition change,
/// or a lost listener drops that cut, which ends the lease for good: a newer
/// cut of the same table is a different value and needs a lease of its own.
#[derive(Clone)]
pub struct PrimingLease {
    /// Cache whose current cut decides whether the lease still holds.
    cuts: Arc<CutCache>,
    /// Tenant-qualified table the cut belongs to.
    binding: TenantTableBinding,
    /// The cut every entry under this lease derives from.
    cut: Arc<TableCut>,
    /// Bytes shared by every lease of one priming run.
    budget: Arc<PrimingBudget>,
}

impl std::fmt::Debug for PrimingLease {
    /// Names the table and whether the lease still holds.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PrimingLease")
            .field("binding", &self.binding)
            .field("current", &self.is_current())
            .finish_non_exhaustive()
    }
}

impl PrimingLease {
    /// Returns the tenant-qualified table this lease publishes for.
    #[must_use]
    pub const fn binding(&self) -> &TenantTableBinding {
        &self.binding
    }

    /// Returns the cut this lease's entries derive from.
    #[must_use]
    pub const fn cut(&self) -> &Arc<TableCut> {
        &self.cut
    }

    /// Reports whether the cut is still the one this node serves.
    #[must_use]
    pub fn is_current(&self) -> bool {
        self.cuts.while_current(&self.cut, || ()).is_some()
    }

    /// Reports whether an entry of `bytes` could be published now, so a caller
    /// can stop before building one that could not. Nothing is spent, and
    /// [`Self::publish`] still decides.
    #[must_use]
    pub fn admits(&self, bytes: usize) -> bool {
        self.is_current()
            && (self.budget)
                .total_with(&mut self.budget.state(), bytes)
                .is_some()
    }

    /// Runs `insert` when the cut is still current and `bytes` fit the budget,
    /// which counts them only when `insert` returns a value.
    ///
    /// Invalidations wait for `insert`, so it never runs after one. It must
    /// therefore only insert, and never block on IO or on this cut cache.
    /// `None` means nothing was published and the caller drops its entry.
    pub fn publish<R>(&self, bytes: usize, insert: impl FnOnce() -> Option<R>) -> Option<R> {
        self.cuts
            .while_current(&self.cut, || self.budget.admit(bytes, insert))
            .flatten()
    }

    /// Runs `insert` under `lease`, or directly for a query, which holds none.
    pub fn publish_through<R>(
        lease: Option<&Self>,
        bytes: usize,
        insert: impl FnOnce() -> Option<R>,
    ) -> Option<R> {
        match lease {
            Some(lease) => lease.publish(bytes, insert),
            None => insert(),
        }
    }

    /// Caches the leased cut's `metadata` document, charged at its size, and
    /// returns that charge, or `None` when it was not retained.
    // ponytail: the document's JSON length stands in for its heap size; measure
    // the parsed form if the two are ever shown to diverge.
    pub(super) fn publish_metadata(
        &self,
        cache: &MetadataCache,
        location: &str,
        metadata: &TableMetadataRef,
    ) -> DocumentCharge {
        if !self.is_current() {
            return None;
        }
        let bytes = serde_json::to_vec(metadata.as_ref()).ok()?.len();
        let charge = Some(Arc::new(self.budget.reserve(bytes)?));
        self.publish(bytes, || {
            cache.insert(location.to_owned(), (Arc::clone(metadata), charge.clone()));
            charge
        })
    }

    /// A lease over a cut cache of its own, for tests that have no catalog.
    ///
    /// # Panics
    /// Panics when `table` cannot be bound to `tenant`.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn for_test(tenant: DataTenantId, table: TableRef, budget: Arc<PrimingBudget>) -> Self {
        let binding = TenantTableBinding::resolve((tenant, table)).expect("a bindable test table");
        let cuts = Arc::new(CutCache::default());
        cuts.reset(true);
        let cut = Arc::new(TableCut {
            identity: vala_sql::row_types::oracle_reader_authority::TableAuthorityIdentity {
                tenant,
                catalog_name: crate::catalog::BIFROST_CATALOG_NAME.to_owned(),
                namespace_name: binding.logical_namespace.clone(),
                table_name: binding.table_name.clone(),
                table_uid: [0; 16],
            },
            metadata_location: String::new(),
            publication_revisions: std::collections::HashMap::new(),
            hot_files: Vec::new(),
        });
        cuts.insert(
            cuts.fill_generation(),
            std::time::Instant::now(),
            std::slice::from_ref(&cut),
        );
        Self {
            cuts,
            binding,
            cut,
            budget,
        }
    }

    /// Ends the lease as a notification naming its table does.
    #[cfg(any(test, feature = "test-support"))]
    pub fn invalidate_for_test(&self) {
        self.cuts.invalidate(&format!(
            "{}|{}|{}",
            self.binding.tenant.as_uuid(),
            self.binding.logical_namespace,
            self.binding.table_name
        ));
    }
}

impl BifrostCatalog {
    /// Resolves once this node's cut listener is subscribed, so a cut read
    /// afterwards is cached and every later change to it is heard.
    ///
    /// Never resolves while no [`Self::watch_cuts`] runs; callers bound it.
    pub async fn cut_listener_ready(&self) {
        let mut live = self.listener_live.subscribe();
        // The sender lives in `self`, so the wait cannot fail.
        let _ = live.wait_for(|live| *live).await;
    }

    /// Returns a budget of at most `max_bytes`, clipped to what the metadata
    /// cache can still hold; zero when this node runs without one.
    #[must_use]
    pub fn priming_budget(&self, max_bytes: usize) -> PrimingBudget {
        PrimingBudget::new(
            max_bytes.min(self.storage().available_metadata_bytes()),
            self.storage().metadata_resources().cloned(),
        )
    }

    /// Reads the cuts of `tenant`'s `limit` most recently written tables, in
    /// one statement after the one that lists them, and leases each cut the
    /// cache and `budget` admit, newest table first. Also returns how many
    /// were not admitted.
    ///
    /// # Errors
    /// Returns the errors of [`Self::read_cut`], and a SQL error when the
    /// listing fails.
    pub async fn prime_cuts(
        &self,
        tenant: DataTenantId,
        limit: u32,
        budget: &Arc<PrimingBudget>,
    ) -> Result<(Vec<PrimingLease>, usize), BifrostCatalogError> {
        let mut conn = self.postgres.tenant_conn(tenant).await?;
        let names =
            vala_sql::queries::olap_catalog::list_recent_active_tables(&mut conn, limit.into())
                .await?;
        conn.commit().await?;
        // A name outside the known namespaces is a stale development row.
        let tables: Vec<TableRef> = names
            .iter()
            .filter_map(|fqn| BifrostNamespace::split_fqn(fqn))
            .map(|(namespace, name)| TableRef::new(namespace, name))
            .collect();
        if tables.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let generation = self.cut_cache.fill_generation();
        let cuts = self.read_cut(tenant, &tables).await?;
        let read_at = std::time::Instant::now();
        let mut leases = Vec::with_capacity(cuts.len());
        for (table, cut) in tables.iter().zip(cuts) {
            let cut = Arc::new(cut);
            if self
                .cut_cache
                .insert_primed(generation, read_at, &cut, budget)
            {
                leases.push(PrimingLease {
                    cuts: Arc::clone(&self.cut_cache),
                    binding: TenantTableBinding::resolve((tenant, table.clone()))
                        .map_err(|error| BifrostCatalogError::InvalidBinding(error.to_string()))?,
                    cut,
                    budget: Arc::clone(budget),
                });
            }
        }
        let refused = tables.len() - leases.len();
        Ok((leases, refused))
    }

    /// Pins the leased cut as a query does, publishing its metadata document
    /// and snapshot only while the lease admits them.
    ///
    /// Returns `None` as soon as either is not retained: without a charged
    /// document no snapshot, which keeps the document in memory, is pinned, and
    /// without a retained snapshot nothing is derived from it.
    ///
    /// # Errors
    /// Same conditions as [`Self::materialize_cut`].
    pub async fn prime_snapshot(
        &self,
        lease: &PrimingLease,
    ) -> Result<Option<PinnedSealedTable>, BifrostCatalogError> {
        let location = &lease.cut.metadata_location;
        let document = match self.metadata_cache.get(location) {
            Some(charged @ (_, Some(_))) => charged,
            uncharged => {
                let metadata = match uncharged {
                    Some((metadata, _)) => metadata,
                    None => self.read_metadata(location).await?,
                };
                let charge = lease.publish_metadata(&self.metadata_cache, location, &metadata);
                if charge.is_none() {
                    return Ok(None);
                }
                (metadata, charge)
            }
        };
        let (table, pinned) = self
            .pinned_snapshot(&lease.binding, &lease.cut, document, Some(lease))
            .await?;
        if pinned.charged_bytes() == 0 {
            return Ok(None);
        }
        let (binding, cut) = (lease.binding.clone(), &lease.cut);
        self.reconcile_cut(binding, cut, table, pinned, Some(lease))
            .map(Some)
    }

    /// A manifest reader over `table`'s files that caches nothing.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::Iceberg`] when the table cannot be
    /// rebuilt.
    pub(super) fn uncached_manifests(
        &self,
        table: &Table,
    ) -> Result<Arc<ObjectCache>, BifrostCatalogError> {
        Ok(Table::builder()
            .file_io(self.file_io.clone())
            .metadata(table.metadata_ref())
            .identifier(table.identifier().clone())
            .runtime(iceberg::Runtime::current())
            .disable_cache()
            .build()?
            .object_cache())
    }

    /// Drops every cached metadata document, releasing each charged one.
    pub(super) fn drop_metadata_documents(&self) {
        use mini_moka::sync::ConcurrentCacheExt as _;
        let locations: Vec<String> = self
            .metadata_cache
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        for location in &locations {
            self.metadata_cache.invalidate(location);
        }
        self.metadata_cache.sync();
    }

    /// Returns how many metadata documents are cached, for a test that proves
    /// what priming retained.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn metadata_documents_for_test(&self) -> usize {
        self.metadata_cache.iter().count()
    }

    /// Reports whether the metadata document at `location`, and `tenant`'s
    /// snapshot pinned from it, are cached. Both are kept under that immutable
    /// location, which a dropped cut no longer names.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn location_is_cached_for_test(
        &self,
        tenant: DataTenantId,
        location: &str,
    ) -> (bool, bool) {
        let mut snapshots = self.snapshot_cache.entries.iter();
        (
            self.metadata_cache.contains_key(&location.to_owned()),
            snapshots.any(|entry| entry.key().0 == tenant && entry.key().2 == location),
        )
    }

    /// Reports whether `table`'s cut is cached, so a journey can tell a primed
    /// table from one a query would still read from Postgres.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn cut_is_cached_for_test(&self, tenant: DataTenantId, table: &TableRef) -> bool {
        TenantTableBinding::resolve((tenant, table.clone())).is_ok_and(|binding| {
            self.cut_cache
                .get(
                    tenant,
                    &[super::CutTableRef {
                        namespace_name: &binding.logical_namespace,
                        table_name: &binding.table_name,
                    }],
                    None,
                )
                .is_some()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A lease over its own cut with a budget of `limit` bytes.
    fn lease(limit: usize) -> PrimingLease {
        PrimingLease::for_test(
            DataTenantId::new_v7(),
            TableRef::new(BifrostNamespace::Datasets, "primed"),
            Arc::new(PrimingBudget::new(limit, None)),
        )
    }

    /// An entry publishes under a current cut and never after the cut is
    /// dropped, whether by a notification or by a lost listener, and a
    /// reconnect does not revive the old lease.
    ///
    /// # Panics
    /// Panics when an ended lease publishes or a refused entry is counted.
    #[test]
    fn an_ended_lease_publishes_nothing() {
        let notified = lease(10);
        assert_eq!(notified.publish(4, || Some("entry")), Some("entry"));
        notified.invalidate_for_test();
        assert!(notified.publish(4, || Some("entry")).is_none());

        let disconnected = lease(10);
        disconnected.cuts.reset(false);
        assert!(disconnected.publish(4, || Some("entry")).is_none());
        disconnected.cuts.reset(true);
        assert!(disconnected.publish(4, || Some("entry")).is_none());

        assert_eq!(notified.budget.spent(), 4, "a refused entry costs nothing");
        assert!(
            !notified.budget.is_exhausted(),
            "staleness is not exhaustion"
        );
    }

    /// A newer cut of the same table does not satisfy a lease on the old one.
    ///
    /// # Panics
    /// Panics when the replaced cut's lease still publishes.
    #[test]
    fn a_replaced_cut_ends_the_lease() {
        let lease = lease(10);
        let newer = Arc::new((*lease.cut).clone());
        lease.cuts.insert(
            lease.cuts.fill_generation(),
            std::time::Instant::now(),
            &[newer],
        );
        assert!(!lease.is_current());
        assert!(lease.publish(1, || Some(())).is_none());
    }

    /// The budget admits up to its limit and refuses the entry that would
    /// exceed it; an entry its own cache refuses is not counted.
    ///
    /// # Panics
    /// Panics when the count differs from what was admitted.
    #[test]
    fn the_budget_counts_only_what_is_retained() {
        let lease = lease(10);
        assert!(lease.publish(6, || Some(())).is_some());
        assert!(lease.publish(3, || None::<()>).is_none());
        assert!(!lease.budget.is_exhausted(), "the entry would have fit");
        assert!(lease.publish(5, || Some(())).is_none());
        assert_eq!(lease.budget.spent(), 6);
        assert!(lease.budget.is_exhausted());
        assert!(lease.publish(4, || Some(())).is_some());
    }

    /// A primed cut is charged to the ledger for exactly what the budget
    /// counts, a budget or ledger refusal leaves it uncached, and dropping the
    /// cut returns its bytes.
    ///
    /// # Panics
    /// Panics when a ledger snapshot fails or residency, budget, and ledger
    /// disagree.
    #[test]
    fn a_primed_cut_is_charged_until_it_is_dropped() {
        let oracle = crate::resources::OracleResources::for_test();
        let used = || {
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes
        };
        let idle = used();
        let source = lease(0);
        let insert = |cuts: &CutCache, budget: &PrimingBudget| {
            let now = std::time::Instant::now();
            cuts.insert_primed(cuts.fill_generation(), now, &source.cut, budget)
        };
        let cuts = CutCache::default();
        cuts.reset(true);

        let tight = PrimingBudget::new(1, Some(oracle.metadata()));
        assert!(!insert(&cuts, &tight));
        assert!(tight.is_exhausted());
        assert!(!insert(&cuts, &PrimingBudget::new(1 << 20, None)));
        assert!(cuts.while_current(&source.cut, || ()).is_none());
        assert_eq!(used(), idle);

        let roomy = PrimingBudget::new(1 << 20, Some(oracle.metadata()));
        assert!(insert(&cuts, &roomy));
        assert!(cuts.while_current(&source.cut, || ()).is_some());
        assert!(roomy.spent() > 0);
        assert_eq!(used(), idle + roomy.spent());
        cuts.reset(false);
        assert_eq!(used(), idle, "a dropped cut returns its bytes");
    }
}
