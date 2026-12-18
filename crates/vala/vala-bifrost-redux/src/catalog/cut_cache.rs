//! Node-local cache of Oracle read cuts, invalidated by Postgres notifications.
//!
//! A cut is one table's catalog pointer plus its unresolved hot candidates
//! (`vala.file_list` rows not yet in a snapshot). Every write that changes
//! which rows a cut sees changes `vala.file_list`, and a trigger on that table
//! sends a `bifrost_cut` notification naming the table from inside the
//! committing transaction, so it is delivered only if the write commits.
//! A Forge rewrite moves the pointer without touching `vala.file_list`, so its
//! terminal transition sends the same notification: the older pointer would
//! still answer correctly, but would keep reading the replaced files. Expiry
//! and manifest rewrites send nothing; they change neither rows nor files.
//!
//! A cached cut is served only while this node is listening: before the first
//! `LISTEN` and after any lost or silently stalled connection the cache is
//! cleared and every query reads Postgres. A notification is delivered after its commit, so a query
//! racing a publication can see the pre-publication cut for that delivery
//! latency. Notifications only keep the cache fresh; they never validate a
//! read. Oracle validates each served cut against the publication revision
//! every captured Scribe reports, and [`CutCache::evict`]s a cut a Scribe
//! proves stale before reading it again.
//!
//! Snapshot safety comes from the caller's `not_before` bound, not from age:
//! the cached pointer was current when read, and Forge keeps a replaced
//! snapshot for at least the maximum query deadline after it is replaced, so a
//! cut read no earlier than `deadline - MAX_QUERY_DEADLINE` outlives its query.
//!
//! The cache also remembers the live file set each table's last materialized,
//! ledger-admitted cut resolved to. When a replacement cut materializes to a
//! different set, the files that left it are dead objects, so their dictionary
//! fingerprints are retired from the [`ImmutableFileCache`] while every
//! surviving file stays cached. Live sets are bounded like the cuts: an
//! eviction or notification drops the named table's set (every set when the
//! payload names none) and a reset drops them all, so a replacement read after
//! one retires nothing and the file cache's own eviction reclaims those files.

use std::borrow::Borrow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;

use uuid::Uuid;
use vala_sql::queries::oracle_reader_authority::{CutTableRef, TableCut};
use wyrd_spec::DataTenantId;

use crate::storage::file_cache::{ImmutableFileCache, ObjectIdentity};

/// Postgres channel the `vala.file_list` trigger notifies on.
pub(crate) const CUT_CHANNEL: &str = "bifrost_cut";

/// Borrowed lookup view of a [`CutKey`] so lookups, evictions, and
/// invalidations allocate zero `String`s.
trait CutKeyLookup {
    /// Returns `(tenant, logical_namespace, table_name)`.
    fn key_parts(&self) -> (Uuid, &str, &str);
}

impl PartialEq for dyn CutKeyLookup + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.key_parts() == other.key_parts()
    }
}

impl Eq for dyn CutKeyLookup + '_ {}

impl Hash for dyn CutKeyLookup + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key_parts().hash(state);
    }
}

/// Owned cache key: tenant, logical namespace, table name.
#[derive(PartialEq, Eq)]
struct CutKey {
    /// Tenant UUID isolating every entry.
    tenant: Uuid,
    /// Logical namespace name (for example `bifrost.events`).
    namespace: String,
    /// Table name within `namespace`.
    table: String,
}

impl CutKeyLookup for CutKey {
    fn key_parts(&self) -> (Uuid, &str, &str) {
        (self.tenant, &self.namespace, &self.table)
    }
}

impl Hash for CutKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key_parts().hash(state);
    }
}

impl<'a> Borrow<dyn CutKeyLookup + 'a> for CutKey {
    fn borrow(&self) -> &(dyn CutKeyLookup + 'a) {
        self
    }
}

/// Zero-allocation borrowed lookup key matching [`CutKey`].
struct BorrowedCutKey<'a>(Uuid, &'a str, &'a str);

impl CutKeyLookup for BorrowedCutKey<'_> {
    fn key_parts(&self) -> (Uuid, &str, &str) {
        (self.0, self.1, self.2)
    }
}

/// One table's cut and when it was read.
#[derive(Clone)]
struct CachedCut {
    /// Shared immutable cut exactly as Postgres returned it.
    cut: Arc<TableCut>,
    /// When the statement that returned it completed.
    read_at: Instant,
}

/// Entries whose fills are fenced by invalidations and by listener liveness.
///
/// One lock orders every fill against every invalidation: a reader captures
/// [`Self::fill_generation`] before its awaited load and [`Self::fill`]s
/// under it afterwards, and any [`Self::invalidate`] or [`Self::reset`] in
/// between bumps the generation so the older result is discarded. Nothing is
/// served or filled while the node is not listening, so a missed
/// notification cannot leave an entry current; callers then read their
/// authority uncached. A poisoned lock behaves as not listening.
#[derive(Default)]
pub(crate) struct ListenedCache<T> {
    /// Entries, generation, and listening state.
    state: RwLock<Listened<T>>,
}

/// The state [`ListenedCache`] guards with one lock.
#[derive(Default)]
struct Listened<T> {
    /// Cached entries.
    entries: T,
    /// Bumped by every invalidation; a fill that began under an older value
    /// is discarded.
    generation: u64,
    /// Whether this node is currently listening for invalidations.
    live: bool,
}

impl<T: Default> ListenedCache<T> {
    /// Answers `read` from the entries, or `None` when the node is not
    /// listening.
    pub(crate) fn get<R>(&self, read: impl FnOnce(&T) -> Option<R>) -> Option<R> {
        let state = self.state.read().ok()?;
        if !state.live {
            return None;
        }
        read(&state.entries)
    }

    /// Returns the generation an awaited load must start under to be cached,
    /// or `None` when the node is not listening.
    pub(crate) fn fill_generation(&self) -> Option<u64> {
        let state = self.state.read().ok()?;
        state.live.then_some(state.generation)
    }

    /// Applies `fill` for a load that began under `generation`, unless the
    /// load began while not listening or an invalidation or reset happened
    /// since.
    pub(crate) fn fill(&self, generation: Option<u64>, fill: impl FnOnce(&mut T)) {
        let Ok(mut state) = self.state.write() else {
            return;
        };
        if state.live && Some(state.generation) == generation {
            fill(&mut state.entries);
        }
    }

    /// Applies `invalidate` and bumps the generation, so a load that began
    /// before it cannot refill what it dropped.
    pub(crate) fn invalidate(&self, invalidate: impl FnOnce(&mut T)) {
        if let Ok(mut state) = self.state.write() {
            state.generation = state.generation.wrapping_add(1);
            invalidate(&mut state.entries);
        }
    }

    /// Clears every entry and records whether the node is now listening.
    pub(crate) fn reset(&self, live: bool) {
        if let Ok(mut state) = self.state.write() {
            state.generation = state.generation.wrapping_add(1);
            state.entries = T::default();
            state.live = live;
        }
    }
}

/// The canonical object paths one table's materialized cut reads.
struct LiveFiles {
    /// Live data files of the pinned Iceberg snapshot, shared with the
    /// snapshot cache.
    snapshot: Arc<BTreeSet<String>>,
    /// Hot files the snapshot does not yet represent.
    hot: BTreeSet<String>,
    /// Ledger reservation covering this retained live-file set; `None` only
    /// in unit tests without an Oracle metadata governor.
    _reservation: Option<crate::resources::MetadataReservation>,
}

impl LiveFiles {
    /// Returns whether `path` is read by this cut.
    fn contains(&self, path: &str) -> bool {
        self.snapshot.contains(path) || self.hot.contains(path)
    }

    /// Estimates the retained heap bytes of one [`CutKey`] and [`LiveFiles`]
    /// entry before constructing or inserting it.
    fn estimate_bytes<'a>(
        table: &CutTableRef<'_>,
        snapshot: &BTreeSet<String>,
        hot: impl Iterator<Item = &'a str>,
    ) -> usize {
        let mut bytes = std::mem::size_of::<CutKey>()
            .saturating_add(std::mem::size_of::<Self>())
            .saturating_add(table.namespace_name.len())
            .saturating_add(table.table_name.len());
        for path in snapshot {
            bytes = bytes.saturating_add(std::mem::size_of::<String>() + path.capacity());
        }
        for path in hot {
            bytes = bytes.saturating_add(std::mem::size_of::<String>() + path.len());
        }
        bytes
    }
}

/// Node-local cut cache; see the module docs for its consistency rule.
#[derive(Default)]
pub(crate) struct CutCache {
    /// Cached cuts by table, fenced by the listener lifecycle.
    cuts: ListenedCache<HashMap<CutKey, CachedCut>>,
    /// Last materialized live file set per table, dropped with the table's
    /// cut on eviction, invalidation, and reset so it never outlives them.
    live_files: RwLock<HashMap<CutKey, LiveFiles>>,
    /// Set once by [`Self::retire`] at Oracle shutdown so an in-flight
    /// materialization cannot repopulate `live_files` afterwards.
    retired: AtomicBool,
}

impl CutCache {
    /// Returns every requested table's cached cut read at or after
    /// `not_before` (any read when `None`), in request order, or `None` when
    /// any is missing, too old, or the node is not listening.
    ///
    /// A request naming a table twice always misses, so the database keeps
    /// its one-result-per-distinct-table rule.
    pub(crate) fn get(
        &self,
        tenant: DataTenantId,
        tables: &[CutTableRef<'_>],
        not_before: Option<Instant>,
    ) -> Option<Vec<Arc<TableCut>>> {
        self.cuts.get(|cuts| {
            let mut found = Vec::with_capacity(tables.len());
            for (index, table) in tables.iter().enumerate() {
                if tables[..index].contains(table) {
                    return None;
                }
                let lookup =
                    BorrowedCutKey(tenant.as_uuid(), table.namespace_name, table.table_name);
                let cached = cuts.get(&lookup as &dyn CutKeyLookup)?;
                if not_before.is_some_and(|bound| cached.read_at < bound) {
                    return None;
                }
                found.push(Arc::clone(&cached.cut));
            }
            Some(found)
        })
    }

    /// Returns the generation a database read must start under to be cached,
    /// or `None` when the node is not listening.
    pub(crate) fn fill_generation(&self) -> Option<u64> {
        self.cuts.fill_generation()
    }

    /// Caches `cuts`, read under `generation` and completed at `read_at`,
    /// unless the read began while not listening or an invalidation or lost
    /// connection happened since.
    pub(crate) fn insert(&self, generation: Option<u64>, read_at: Instant, cuts: &[Arc<TableCut>]) {
        self.cuts.fill(generation, |entries| {
            for cut in cuts {
                let identity = &cut.identity;
                entries.insert(
                    CutKey {
                        tenant: identity.tenant.as_uuid(),
                        namespace: identity.namespace_name.clone(),
                        table: identity.table_name.clone(),
                    },
                    CachedCut {
                        cut: Arc::clone(cut),
                        read_at,
                    },
                );
            }
        });
    }

    /// Drops one table's cut, which Oracle found older than a Scribe's
    /// reported publication revision.
    ///
    /// Bumps the generation exactly as a notification does, so a fill that
    /// began before the eviction cannot reinsert the stale cut.
    pub(crate) fn evict(&self, tenant: DataTenantId, table: &CutTableRef<'_>) {
        self.drop_table(Some(BorrowedCutKey(
            tenant.as_uuid(),
            table.namespace_name,
            table.table_name,
        )));
    }

    /// Drops the cut and live file set a notification names, or every cut
    /// and set when the payload is not `tenant|namespace|table`.
    pub(crate) fn invalidate(&self, payload: &str) {
        let mut parts = payload.splitn(3, '|');
        let named = match (
            parts.next().and_then(|tenant| Uuid::parse_str(tenant).ok()),
            parts.next(),
            parts.next(),
        ) {
            (Some(tenant), Some(namespace), Some(table)) => {
                Some(BorrowedCutKey(tenant, namespace, table))
            }
            _ => None,
        };
        self.drop_table(named);
    }

    /// Clears every cut and live file set and records whether the node is
    /// now listening.
    pub(crate) fn reset(&self, live: bool) {
        self.cuts.reset(live);
        self.prune_live_files(HashMap::clear);
    }

    /// Permanently fences `live_files` against late materializations and drops
    /// every cached cut and live file set at Oracle shutdown.
    pub(crate) fn retire(&self) {
        self.retired.store(true, Ordering::Release);
        self.reset(false);
    }

    /// Drops `table`'s cut and live file set, or every one when `None`,
    /// bumping the fill generation so an in-flight read cannot refill the cut.
    fn drop_table(&self, table: Option<BorrowedCutKey<'_>>) {
        /// Removes `table`'s entry from `entries`, or every entry when `None`.
        fn remove<V>(entries: &mut HashMap<CutKey, V>, table: Option<&BorrowedCutKey<'_>>) {
            match table {
                Some(lookup) => drop(entries.remove(lookup as &dyn CutKeyLookup)),
                None => entries.clear(),
            }
        }
        self.cuts.invalidate(|cuts| remove(cuts, table.as_ref()));
        self.prune_live_files(|sets| remove(sets, table.as_ref()));
    }

    /// Applies `prune` to the live file sets and releases the map's capacity
    /// once it is empty. A poisoned lock is recovered, since every map state
    /// is valid and a skipped prune would retain the sets indefinitely.
    fn prune_live_files(&self, prune: impl FnOnce(&mut HashMap<CutKey, LiveFiles>)) {
        let mut sets = self
            .live_files
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        prune(&mut sets);
        if sets.is_empty() {
            sets.shrink_to_fit();
        }
    }

    /// Records the live file set `table`'s materialized cut reads and, when
    /// it replaces a different set, retires the dictionary fingerprints
    /// (resident tables, fingerprint runs, and in-flight builds) of every
    /// file that left the cut from `files`. Files present in both sets keep
    /// their cached fingerprints.
    ///
    /// An unchanged set returns under a read lock without allocating, so
    /// repeated queries over one cut add no work beyond the comparison.
    /// A poisoned lock skips the update: retirement only reclaims memory
    /// early, and the cache's own eviction still bounds dead entries.
    // ponytail: last materialization wins, so a query that materializes an
    // older cut after a newer one retires the newer cut's new files once;
    // order by snapshot sequence number if that churn ever shows up.
    pub(crate) fn retire_dropped_files<'a>(
        &self,
        tenant: DataTenantId,
        table: &CutTableRef<'_>,
        snapshot: &Arc<BTreeSet<String>>,
        hot: impl Iterator<Item = &'a str> + Clone,
        files: &ImmutableFileCache,
        resources: Option<&crate::resources::OracleMetadataResources>,
    ) {
        if self.retired.load(Ordering::Acquire) {
            return;
        }
        let lookup = BorrowedCutKey(tenant.as_uuid(), table.namespace_name, table.table_name);
        let unchanged = |live: &LiveFiles| {
            Arc::ptr_eq(&live.snapshot, snapshot)
                && live.hot.len() == hot.clone().count()
                && hot.clone().all(|path| live.hot.contains(path))
        };
        {
            let Ok(sets) = self.live_files.read() else {
                return;
            };
            if sets
                .get(&lookup as &dyn CutKeyLookup)
                .is_some_and(unchanged)
            {
                return;
            }
        }
        let reservation = match resources {
            Some(issuer) => {
                let bytes = LiveFiles::estimate_bytes(table, snapshot, hot.clone());
                let Ok(res) = issuer.try_reserve_metadata(bytes) else {
                    return;
                };
                Some(res)
            }
            None => None,
        };
        let next = LiveFiles {
            snapshot: Arc::clone(snapshot),
            hot: hot.map(str::to_owned).collect(),
            _reservation: reservation,
        };
        let dead: HashSet<ObjectIdentity> = {
            let Ok(mut sets) = self.live_files.write() else {
                return;
            };
            if self.retired.load(Ordering::Acquire) {
                return;
            }
            if let Some(live) = sets.get_mut(&lookup as &dyn CutKeyLookup) {
                let previous = std::mem::replace(live, next);
                previous
                    .snapshot
                    .iter()
                    .chain(&previous.hot)
                    .filter(|path| !live.contains(path))
                    .map(|path| ObjectIdentity::from_path(path, None))
                    .collect()
            } else {
                sets.insert(
                    CutKey {
                        tenant: tenant.as_uuid(),
                        namespace: table.namespace_name.to_owned(),
                        table: table.table_name.to_owned(),
                    },
                    next,
                );
                HashSet::new()
            }
        };
        if !dead.is_empty() {
            files.retire_fingerprints_where(|key| {
                key.tenant_id == tenant && dead.contains(&key.object)
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use vala_sql::row_types::oracle_reader_authority::TableAuthorityIdentity;

    /// Builds a shared cut for `table` of `tenant` with no hot candidates.
    fn cut(tenant: DataTenantId, table: &str) -> Arc<TableCut> {
        Arc::new(TableCut {
            identity: TableAuthorityIdentity {
                tenant,
                table_uid: [1; 16],
                catalog_name: crate::catalog::BIFROST_CATALOG_NAME.to_owned(),
                namespace_name: "bifrost.events".to_owned(),
                table_name: table.to_owned(),
            },
            metadata_location: format!("s3://w/{table}/v1.metadata.json"),
            publication_revisions: std::collections::HashMap::new(),
            hot_files: Vec::new(),
        })
    }

    /// Proves the cache serves only while listening, only cuts read at or
    /// after the bound, drops a fill that raced an invalidation, eviction, or
    /// reconnect or began while not listening, and drops exactly the table a
    /// notification or eviction names.
    ///
    /// # Panics
    /// Panics when any serve, miss, or invalidation assertion fails.
    #[test]
    fn cut_cache_serves_only_fresh_listened_cuts() {
        let cache = CutCache::default();
        let tenant = DataTenantId::new(Uuid::now_v7()).expect("tenant");
        let events = CutTableRef {
            namespace_name: "bifrost.events",
            table_name: "events",
        };
        let other = CutTableRef {
            namespace_name: "bifrost.events",
            table_name: "other",
        };
        let start = Instant::now();

        assert!(cache.fill_generation().is_none(), "not listening: no fill");
        cache.reset(true);
        let generation = cache.fill_generation();
        cache.insert(
            generation,
            start,
            &[cut(tenant, "events"), cut(tenant, "other")],
        );
        assert_eq!(
            cache
                .get(tenant, &[events, other], Some(start))
                .map(|c| c.len()),
            Some(2)
        );
        assert!(
            cache.get(tenant, &[events, events], None).is_none(),
            "repeated table"
        );
        assert!(
            cache
                .get(tenant, &[events], Some(start + Duration::from_secs(1)))
                .is_none(),
            "read before the bound"
        );

        cache.invalidate(&format!("{}|bifrost.events|events", tenant.as_uuid()));
        assert!(
            cache.get(tenant, &[events], None).is_none(),
            "named table dropped"
        );
        assert!(
            cache.get(tenant, &[other], None).is_some(),
            "other table kept"
        );

        let stale = cache.fill_generation();
        cache.invalidate("malformed");
        cache.insert(stale, start, &[cut(tenant, "events")]);
        assert!(
            cache.get(tenant, &[events], None).is_none(),
            "raced fill dropped"
        );
        assert!(
            cache.get(tenant, &[other], None).is_none(),
            "malformed clears all"
        );

        let generation = cache.fill_generation();
        cache.insert(generation, start, &[cut(tenant, "events")]);
        let raced = cache.fill_generation();
        cache.evict(tenant, &events);
        assert!(
            cache.get(tenant, &[events], None).is_none(),
            "evicted table dropped"
        );
        cache.insert(raced, start, &[cut(tenant, "events")]);
        assert!(
            cache.get(tenant, &[events], None).is_none(),
            "a fill that raced an eviction is dropped"
        );

        let generation = cache.fill_generation();
        cache.insert(generation, start, &[cut(tenant, "events")]);
        cache.reset(false);
        assert!(
            cache.get(tenant, &[events], None).is_none(),
            "lost listener clears"
        );

        let disconnected = cache.fill_generation();
        cache.insert(disconnected, start, &[cut(tenant, "events")]);
        cache.reset(true);
        cache.insert(disconnected, start, &[cut(tenant, "events")]);
        assert!(
            cache.get(tenant, &[events], None).is_none(),
            "a read that began while not listening is never cached"
        );
        let raced = cache.fill_generation();
        cache.reset(true);
        cache.insert(raced, start, &[cut(tenant, "events")]);
        assert!(
            cache.get(tenant, &[events], None).is_none(),
            "a fill that raced a reconnect is dropped"
        );
    }

    /// Proves a table's live file set is dropped with its cut on eviction
    /// and on a notification naming it, every set on an unparseable payload
    /// or a reset, and the emptied map releases its capacity.
    ///
    /// # Panics
    /// Panics when a live-set count or capacity assertion fails.
    #[test]
    fn cut_cache_prunes_live_files_with_their_cuts() {
        let files = ImmutableFileCache::new(1 << 20, None);
        let cache = CutCache::default();
        let tenant = DataTenantId::new_v7();
        let table = |name| CutTableRef {
            namespace_name: "bifrost.events",
            table_name: name,
        };
        let snapshot = Arc::new(BTreeSet::from(["t/a.vortex".to_owned()]));
        let record = |name| {
            cache.retire_dropped_files(
                tenant,
                &table(name),
                &snapshot,
                std::iter::empty(),
                &files,
                None,
            );
        };
        let live = || cache.live_files.read().expect("live files").len();
        let capacity = || cache.live_files.read().expect("live files").capacity();

        record("events");
        record("other");
        cache.evict(tenant, &table("events"));
        assert_eq!(live(), 1, "eviction drops only the named table's set");
        cache.invalidate(&format!("{}|bifrost.events|other", tenant.as_uuid()));
        assert_eq!((live(), capacity()), (0, 0), "notification drops the set");

        record("events");
        cache.invalidate("not-a-table");
        assert_eq!(live(), 0, "an unparseable payload drops every set");

        record("events");
        cache.reset(true);
        assert_eq!((live(), capacity()), (0, 0), "reset drops every set");
    }

    /// Proves replacing a table's cut retires the fingerprints of the file
    /// that left it, keeps those of the file that stayed and of the hot file
    /// the new snapshot absorbed, and leaves another tenant's same-path
    /// fingerprints alone.
    ///
    /// # Panics
    /// Panics when a fingerprint admission is refused or a residency
    /// assertion fails.
    #[test]
    fn replacing_a_cut_retires_only_files_that_left_it() {
        use crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry;
        use crate::storage::file_cache::{DictFingerprintTable, FlatDictKey};
        use vortex::array::IntoArray as _;

        let resources = crate::resources::OracleResources::for_test().metadata();
        let files = ImmutableFileCache::new(1 << 20, None);
        let cache = CutCache::default();
        let tenant = DataTenantId::new_v7();
        let table = CutTableRef {
            namespace_name: "bifrost.events",
            table_name: "events",
        };
        let key = |tenant, path| FlatDictKey {
            tenant_id: tenant,
            object: ObjectIdentity::from_path(path, None),
            col_id: 0,
            dict_slice_id: 0,
        };
        let seed = |key| {
            let table = DictFingerprintTable {
                fingerprints: vec![[1_u64, 2]].into_boxed_slice(),
                validity: None,
            };
            let raw = vortex::array::arrays::VarBinViewArray::from_iter_str(["a"]).into_array();
            CachedFrontCodedFingerprintsEntry::new_for_test(table, raw)
                .resident_for_test(key, files.front_coded_fingerprints(), &resources)
                .unwrap_or_else(|| panic!("fingerprint admission refused"))
        };
        let other_tenant = DataTenantId::new_v7();
        let _held = [
            seed(key(tenant, "t/gone.vortex")),
            seed(key(tenant, "t/kept.vortex")),
            seed(key(tenant, "t/hot.vortex")),
            seed(key(other_tenant, "t/gone.vortex")),
        ];
        let paths = |list: &[&str]| Arc::new(list.iter().map(|p| (*p).to_owned()).collect());

        cache.retire_dropped_files(
            tenant,
            &table,
            &paths(&["t/gone.vortex", "t/kept.vortex"]),
            ["t/hot.vortex"].into_iter(),
            &files,
            None,
        );
        assert_eq!(
            files.resident_fingerprint_count(),
            4,
            "first cut retires nothing"
        );

        cache.retire_dropped_files(
            tenant,
            &table,
            &paths(&["t/kept.vortex", "t/hot.vortex"]),
            std::iter::empty(),
            &files,
            None,
        );
        assert_eq!(
            files.resident_fingerprint_count(),
            3,
            "only the dropped file retires"
        );

        files.retire_fingerprints_where(|retired| {
            retired.tenant_id == tenant
                && (retired.object == ObjectIdentity::from_path("t/kept.vortex", None)
                    || retired.object == ObjectIdentity::from_path("t/hot.vortex", None))
        });
        assert_eq!(
            files.resident_fingerprint_count(),
            1,
            "the survivors were the kept and absorbed hot files"
        );
        files.retire_fingerprints_where(|retired| retired.tenant_id == other_tenant);
        assert_eq!(
            files.resident_fingerprint_count(),
            0,
            "the other tenant's same-path entry survived"
        );
    }
}
