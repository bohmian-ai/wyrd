//! Per-tenant cache of gateway admission snapshots.
//!
//! Every gateway call routes on its tenant's [`GatewayTenantSnapshot`]:
//! deployments, credentials, fallback, governance, pricing, and capture
//! policy. These change only when an administrator writes them, so each
//! process keeps the last snapshot it loaded per tenant and serves it with no
//! IO. Triggers on the four snapshot tables send a [`SNAPSHOT_CHANNEL`]
//! notification naming the tenant from inside the committing transaction;
//! the notification queues that tenant for a background reload, and the
//! previous snapshot keeps serving until the reload installs the committed
//! configuration. The administrator's own server reloads right after its
//! commit.
//!
//! A snapshot serves only while this node hears every change: like the
//! Verifier target cache, the listener's absence or any lost connection
//! forgets everything and queues every forgotten tenant for reload. A call
//! finding no snapshot loads it from Postgres and caches it, and every call
//! missing the same tenant at once shares that one load; see
//! [`GatewaySnapshots::load_through`]. Only a miss reads Postgres; a hit is
//! served from memory. A reload that does not install stays queued until one
//! does, and a failed one forgets the tenant's snapshot meanwhile; see
//! [`GatewaySnapshots::install`]. A notification is delivered after its commit,
//! so a call racing an administrative write can still route on the previous
//! snapshot for that delivery and reload latency, as a call admitted just
//! before the write would.
//!
//! Loading a snapshot opens no managed secret: each cached snapshot keeps its
//! sealed envelopes, and the first call or reload to use it prepares them
//! once. [`GatewaySnapshots::metadata`] serves the same snapshot to readers
//! that only describe the configuration, and prepares nothing. A local
//! facade opens the envelopes before that first call continues, waiting on no
//! external service. With a remote facade the call continues at once and hands its
//! pending secrets to background preparation; a call needing one of them
//! waits for that one preparation within its deadline, and a call on any
//! other credential does not wait. See [`SecretPreparation`].
//!
//! At most [`CACHE_TENANTS`] tenants' snapshots are retained, evicting the
//! least recently used, and at most as many tenants wait for a reload,
//! because every Wyrd-owned buffer is bounded. A tenant whose reload the full
//! queue cannot hold stops serving until a later cache miss queues it.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use lru::LruCache;
use secrecy::SecretString;
use tokio::sync::{Notify, OnceCell, watch};
use uuid::Uuid;
use wyrd_gateway::{
    CredentialError, GatewayTenantSnapshot, ManagedSecretBinding, ManagedSecretPreparation,
};
use wyrd_kms::{KmsError, WyrdKms};
use wyrd_runtime::Flights;
use wyrd_spec::DataTenantId;
use wyrd_spec::envelope::CardKind;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{CardUid, ProviderCredentialName, ProviderId};
use wyrd_sql::queries::cards::get_card_by_uid;
use wyrd_sql::queries::gateway::{gateway_batch, gateway_batch_file, gateway_batches};
use wyrd_sql::row_types::gateway::{GatewayBatchFileRow, GatewayBatchRow};

use super::GatewayPriceCatalogs;
use super::service::{load_snapshot, unavailable};
use crate::config::GatewayConfig;

/// Postgres channel the snapshot triggers notify on.
pub const SNAPSHOT_CHANNEL: &str = "wyrd_gateway_snapshot";

/// Most tenants whose snapshots one process retains.
const CACHE_TENANTS: NonZeroUsize = NonZeroUsize::new(4_096).expect("4096 is non-zero");

/// Most entries one tenant's metadata slot of one kind retains.
const SLOT_ENTRIES: usize = 4_096;

/// How many independently invalidated slot domains there are.
const DOMAINS: usize = 2;

/// Which committed changes invalidate a metadata slot, and which listener's
/// liveness it serves under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Domain {
    /// Card existence and kind, invalidated by [`CARD_CHANNEL`](wyrd_server_auth::CARD_CHANNEL).
    Cards = 0,
    /// Batch, batch input file and batch list rows, invalidated by
    /// [`SNAPSHOT_CHANNEL`] and by the writing server after its commit.
    Batches = 1,
}

/// One batch list read: the cursor, the SQL limit, and the caller's
/// sorted, deduplicated deployment, model and open-except reach, so callers
/// with the same reach share one cached page.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BatchPage {
    /// Batch the page starts after, newest first.
    pub(crate) after: Option<Uuid>,
    /// Rows read, one more than the page holds.
    pub(crate) limit: i64,
    /// Deployments every model of which the caller reaches.
    pub(crate) deployments: Vec<String>,
    /// Exact `<deployment>/<model>` addresses the caller reaches.
    pub(crate) models: Vec<String>,
    /// With an `all` grant, the deployments it does not reach; `None`
    /// without one, which differs from an empty list.
    pub(crate) open_except: Option<Vec<String>>,
}

impl BatchPage {
    /// The page key of a read with these bounds and this reach.
    pub fn new(
        after: Option<Uuid>,
        limit: i64,
        deployments: Vec<String>,
        models: Vec<String>,
        open_except: Option<Vec<String>>,
    ) -> Self {
        let canonical = |mut names: Vec<String>| {
            names.sort_unstable();
            names.dedup();
            names
        };
        Self {
            after,
            limit,
            deployments: canonical(deployments),
            models: canonical(models),
            open_except: open_except.map(canonical),
        }
    }
}

/// One tenant's metadata answers, each kind bounded at [`SLOT_ENTRIES`]
/// least recently used entries, with the epoch of each domain's last
/// invalidation. An evicted entry is an ordinary miss.
struct TenantSlots {
    /// The epoch of each domain's last invalidation of this tenant.
    fences: [u64; DOMAINS],
    /// Card UID to its kind, or `None` for a UID no Card of the tenant has.
    kinds: LruCache<uuid::Uuid, Option<CardKind>>,
    /// Batch input file id to its row, or `None` for an unknown id.
    files: LruCache<Uuid, Option<GatewayBatchFileRow>>,
    /// Batch id to its row, pending or created, or `None` for an unknown id.
    batches: LruCache<Uuid, Option<GatewayBatchRow>>,
    /// Batch list reads to their rows.
    pages: LruCache<BatchPage, Vec<GatewayBatchRow>>,
}

impl Default for TenantSlots {
    /// No answers and no invalidation.
    fn default() -> Self {
        Self {
            fences: [0; DOMAINS],
            kinds: LruCache::unbounded(),
            files: LruCache::unbounded(),
            batches: LruCache::unbounded(),
            pages: LruCache::unbounded(),
        }
    }
}

impl TenantSlots {
    /// Forgets every answer of `domain`.
    fn clear(&mut self, domain: Domain) {
        match domain {
            Domain::Cards => self.kinds.clear(),
            Domain::Batches => {
                self.files.clear();
                self.batches.clear();
                self.pages.clear();
            }
        }
    }
}

/// Puts `value` under `key` in `slot`, evicting the least recently used
/// entries beyond [`SLOT_ENTRIES`].
fn bounded_put<K: Eq + std::hash::Hash, V>(slot: &mut LruCache<K, V>, key: K, value: V) {
    slot.put(key, value);
    while slot.len() > SLOT_ENTRIES {
        slot.pop_lru();
    }
}

/// One tenant's loaded configuration: the snapshot and the managed secrets
/// its first use prepares.
struct LoadedSnapshot {
    /// The configuration calls route on.
    snapshot: Arc<GatewayTenantSnapshot>,
    /// The snapshot's managed secrets, still sealed.
    sealed: Vec<SecretPreparation>,
    /// Set once `sealed` was opened or queued; see
    /// [`GatewaySnapshots::prepared`].
    prepared: OnceCell<()>,
}

impl LoadedSnapshot {
    /// A loaded `snapshot` whose managed secrets are still `sealed`.
    fn new(snapshot: GatewayTenantSnapshot, sealed: Vec<SecretPreparation>) -> Self {
        Self {
            snapshot: Arc::new(snapshot),
            sealed,
            prepared: OnceCell::new(),
        }
    }
}

/// One managed secret a loaded snapshot still has to open: the identity its
/// envelope binds, the envelope, and the snapshot's preparation it completes.
#[derive(Clone)]
pub struct SecretPreparation {
    /// Tenant the envelope belongs to.
    pub(crate) tenant: DataTenantId,
    /// Credential the envelope belongs to.
    pub(crate) name: ProviderCredentialName,
    /// Provider the envelope belongs to.
    pub(crate) provider: ProviderId,
    /// The sealed envelope as stored.
    pub(crate) envelope: Vec<u8>,
    /// The snapshot's preparation this open completes.
    pub(crate) secret: Arc<ManagedSecretPreparation>,
}

/// Cache state guarded by one lock, so a fill and an invalidation are ordered
/// by it.
struct Entries {
    /// Cached snapshots by tenant, least recently used evicted first.
    snapshots: LruCache<DataTenantId, Arc<LoadedSnapshot>>,
    /// Bumped by every invalidation; a fill that began under an older value
    /// is not cached.
    generation: u64,
    /// Whether this node is currently listening for invalidations.
    live: bool,
    /// Tenants waiting for a background reload, at most [`CACHE_TENANTS`].
    reloads: HashSet<DataTenantId>,
    /// Whether the reload worker holds tenants it took from `reloads` and
    /// has not yet finished reloading.
    draining: bool,
    /// Managed secrets handed to background preparation with a remote facade.
    /// A snapshot's first use queues its secrets once, and every one is
    /// completed, so the queue holds no more than the snapshots loaded.
    preparations: Vec<SecretPreparation>,
    /// Preparations the worker took and has not completed.
    preparing: usize,
    /// Per-tenant metadata answers that change independently of the
    /// configuration snapshot; see [`TenantSlots`].
    slots: LruCache<DataTenantId, TenantSlots>,
    /// Advanced by every slot invalidation; see [`Slots::stale`].
    slot_epoch: u64,
    /// A slot fill begun before this epoch, per domain, is stale for every
    /// tenant: the last reset, or a tenant fence the bounded map forgot.
    slot_floor: [u64; DOMAINS],
    /// Whether this node is listening for Card changes, which Card slots
    /// serve only while it is.
    cards_live: bool,
}

impl Default for Entries {
    /// No snapshots, generation zero, and not yet listening.
    fn default() -> Self {
        Self {
            snapshots: LruCache::new(CACHE_TENANTS),
            generation: 0,
            live: false,
            reloads: HashSet::new(),
            draining: false,
            preparations: Vec::new(),
            preparing: 0,
            slots: LruCache::new(CACHE_TENANTS),
            slot_epoch: 0,
            slot_floor: [0; DOMAINS],
            cards_live: false,
        }
    }
}

impl Entries {
    /// The fence an in-flight `domain` fill for `tenant` must still match
    /// to be cached: the later of the tenant's last invalidation and the
    /// domain's floor.
    fn slot_fence(&mut self, tenant: DataTenantId, domain: Domain) -> u64 {
        let floor = self.slot_floor[domain as usize];
        self.slots
            .peek(&tenant)
            .map_or(floor, |slots| slots.fences[domain as usize].max(floor))
    }

    /// Whether `domain` slots serve, which they do only while their
    /// listener hears every change.
    const fn slot_live(&self, domain: Domain) -> bool {
        match domain {
            Domain::Cards => self.cards_live,
            Domain::Batches => self.live,
        }
    }

    /// The tenant's slots, created empty when absent; a tenant evicted to
    /// make room raises the floor to its fences, so a fill that began before
    /// its last invalidation still cannot install.
    fn tenant_slots(&mut self, tenant: DataTenantId) -> &mut TenantSlots {
        if !self.slots.contains(&tenant)
            && let Some((_, evicted)) = self.slots.push(tenant, TenantSlots::default())
        {
            for (floor, fence) in self.slot_floor.iter_mut().zip(evicted.fences) {
                *floor = (*floor).max(fence);
            }
        }
        self.slots
            .get_mut(&tenant)
            .expect("the tenant's slots were just ensured")
    }

    /// Forgets `domain`'s answers for `tenant`, or for every tenant when
    /// `None`, and fences fills in flight for them.
    fn invalidate_slots(&mut self, tenant: Option<DataTenantId>, domain: Domain) {
        self.slot_epoch += 1;
        let epoch = self.slot_epoch;
        if let Some(tenant) = tenant {
            let slots = self.tenant_slots(tenant);
            slots.fences[domain as usize] = epoch;
            slots.clear(domain);
        } else {
            self.slot_floor[domain as usize] = epoch;
            for (_, slots) in &mut self.slots {
                slots.clear(domain);
            }
        }
    }

    /// Queues `tenant` for reload, or forgets its snapshot when the full
    /// queue cannot hold it, so a cached policy never outlives its owed
    /// reload; a forgotten tenant is queued again by its next cache miss.
    fn queue(&mut self, tenant: DataTenantId) {
        if self.reloads.len() < CACHE_TENANTS.get() || self.reloads.contains(&tenant) {
            self.reloads.insert(tenant);
        } else {
            self.snapshots.pop(&tenant);
        }
    }
}

/// One tenant configuration load as its waiters share it: the snapshot and
/// whether it was cached.
type TenantFill = Result<(Arc<LoadedSnapshot>, bool), WyrdError>;

/// The metadata read in flight for each tenant, key and fence, shared with
/// whether its answer is current: kept, or read while not listening.
type SlotLoads<K, T> = Flights<(DataTenantId, K, u64), Result<(T, bool), WyrdError>>;

/// Tenant-keyed cache of gateway snapshots; see the module docs for when it
/// serves and how much it retains.
// ponytail: bounded by tenant count, not bytes; charge each snapshot's size
// like the Verifier target cache if tenants' configurations grow large.
pub struct GatewaySnapshots {
    /// Entries behind one short synchronous lock; no await happens under it.
    entries: Mutex<Entries>,
    /// Wakes the reload worker when a tenant is queued.
    wake: Notify,
    /// Wakes the preparation worker when a secret is queued.
    prepare: Notify,
    /// Whether the listener is live, for waiters.
    live: watch::Sender<bool>,
    /// The configuration load in flight for each tenant and the generation
    /// it began under, shared by cold calls and reloads with whether it was
    /// cached; see [`Self::share`].
    loads: Flights<(DataTenantId, Option<u64>), TenantFill>,
    /// Facade that opens managed secrets; `None` without `[kms]`, which
    /// completes each one as unavailable.
    kms: Option<Arc<WyrdKms>>,
    /// The open in flight for each envelope, so a reload and a miss load
    /// preparing the same envelope share one key-service request.
    opens: Flights<
        (DataTenantId, ProviderCredentialName, Vec<u8>),
        Result<SecretString, CredentialError>,
    >,
    /// Price catalog revisions a load resolves a pinned revision from.
    catalogs: Arc<GatewayPriceCatalogs>,
    /// The Card-kind read in flight for each tenant, UID and fence.
    kind_loads: SlotLoads<uuid::Uuid, Option<CardKind>>,
    /// The batch input file read in flight for each tenant, file and fence.
    file_loads: SlotLoads<Uuid, Option<GatewayBatchFileRow>>,
    /// The batch read in flight for each tenant, batch and fence.
    batch_loads: SlotLoads<Uuid, Option<GatewayBatchRow>>,
    /// The batch list read in flight for each tenant, page and fence.
    page_loads: SlotLoads<BatchPage, Vec<GatewayBatchRow>>,
}

impl Default for GatewaySnapshots {
    /// No snapshots, not yet listening, no facade, and no catalog revision.
    fn default() -> Self {
        Self::new(
            None,
            Arc::new(GatewayPriceCatalogs::new(
                crate::config::GatewayPriceCatalogConfig::default(),
            )),
        )
    }
}

impl GatewaySnapshots {
    /// An empty cache whose loads open managed secrets with `kms` and
    /// resolve pinned price revisions from `catalogs`.
    pub fn new(kms: Option<Arc<WyrdKms>>, catalogs: Arc<GatewayPriceCatalogs>) -> Self {
        Self {
            entries: Mutex::default(),
            wake: Notify::new(),
            prepare: Notify::new(),
            live: watch::Sender::new(false),
            loads: Flights::default(),
            kms,
            opens: Flights::default(),
            catalogs,
            kind_loads: Flights::default(),
            file_loads: Flights::default(),
            batch_loads: Flights::default(),
            page_loads: Flights::default(),
        }
    }

    /// Locks the entries; a poisoned lock is recovered, because every holder
    /// leaves them consistent before anything under it could panic.
    fn entries(&self) -> MutexGuard<'_, Entries> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The snapshot cached for `tenant`, served only while listening. It
    /// prepares no managed secret, so callers read only its configuration.
    pub fn cached(&self, tenant: DataTenantId) -> Option<Arc<GatewayTenantSnapshot>> {
        self.held(tenant).map(|loaded| Arc::clone(&loaded.snapshot))
    }

    /// The cache's entry for `tenant`, served only while listening.
    fn held(&self, tenant: DataTenantId) -> Option<Arc<LoadedSnapshot>> {
        let mut entries = self.entries();
        if !entries.live {
            return None;
        }
        entries.snapshots.get(&tenant).map(Arc::clone)
    }

    /// The snapshot `tenant`'s calls route on: the cached one, else one
    /// loaded from `postgres` with `config`'s bindings and cached while
    /// listening.
    ///
    /// Calls missing the same tenant at once share one load and its result,
    /// so a cold cache reads each tenant once rather than once per call. A
    /// failed load is shared by the calls waiting on it and not kept, so the
    /// next miss loads again. A load that raced an invalidation is never
    /// returned: its callers join the load of the current generation, which
    /// the caller's deadline bounds; see [`Self::share`].
    ///
    /// The first call on a snapshot also prepares its managed secrets, whether
    /// a call or [`Self::metadata`] loaded it. It opens them itself only with
    /// a local facade, which waits on no external service. With a remote one
    /// the snapshot serves at once and its managed secrets are queued for
    /// background preparation, which a call needing one of them waits on; see
    /// [`Self::prepare_queued`].
    ///
    /// # Errors
    /// Returns the load's error, such as `ServiceUnavailable` when storage
    /// fails.
    pub async fn load_through(
        &self,
        postgres: &wyrd_sql::WyrdPostgres,
        config: &GatewayConfig,
        tenant: DataTenantId,
    ) -> Result<Arc<GatewayTenantSnapshot>, WyrdError> {
        let loaded = self.loaded(postgres, config, tenant).await?;
        self.prepared(&loaded).await;
        Ok(Arc::clone(&loaded.snapshot))
    }

    /// The snapshot [`Self::load_through`] serves, from the same cache and
    /// the same shared load, for a reader that describes the configuration
    /// and calls no provider.
    ///
    /// It opens and queues no managed secret, whichever credentials the
    /// tenant stores; the first call prepares them. Its managed credentials
    /// may therefore stay pending without end, so nothing may resolve them.
    ///
    /// # Errors
    /// Returns the load's error, such as `ServiceUnavailable` when storage
    /// fails.
    pub async fn metadata(
        &self,
        postgres: &wyrd_sql::WyrdPostgres,
        config: &GatewayConfig,
        tenant: DataTenantId,
    ) -> Result<Arc<GatewayTenantSnapshot>, WyrdError> {
        let loaded = self.loaded(postgres, config, tenant).await?;
        Ok(Arc::clone(&loaded.snapshot))
    }

    /// The cache's entry for `tenant`, loaded and shared on a miss.
    ///
    /// # Errors
    /// Returns the shared load's error.
    async fn loaded(
        &self,
        postgres: &wyrd_sql::WyrdPostgres,
        config: &GatewayConfig,
        tenant: DataTenantId,
    ) -> Result<Arc<LoadedSnapshot>, WyrdError> {
        if let Some(loaded) = self.held(tenant) {
            return Ok(loaded);
        }
        // Boxed: only a miss allocates, and the load is too large a future
        // to hold inline in every caller.
        Box::pin(self.share(tenant, false, move || self.load(postgres, config, tenant)))
            .await
            .map(|(loaded, _)| loaded)
    }

    /// Reads `tenant`'s committed configuration from `postgres` with
    /// `config`'s bindings, leaving its managed secrets sealed.
    ///
    /// # Errors
    /// Returns the load's error, such as `ServiceUnavailable` when storage
    /// fails.
    async fn load(
        &self,
        postgres: &wyrd_sql::WyrdPostgres,
        config: &GatewayConfig,
        tenant: DataTenantId,
    ) -> Result<LoadedSnapshot, WyrdError> {
        load_snapshot(postgres, config, tenant, &self.catalogs)
            .await
            .map(|(snapshot, sealed)| LoadedSnapshot::new(snapshot, sealed))
    }

    /// Starts `loaded`'s managed secrets' preparation unless an earlier use
    /// did: opened here with a local facade, queued for background
    /// preparation with a remote one.
    ///
    /// Concurrent first uses share one preparation. Cancelling the use that
    /// runs it passes it to the next one, which opens only what is still
    /// pending. Later uses return without waiting or allocating.
    async fn prepared(&self, loaded: &LoadedSnapshot) {
        loaded
            .prepared
            .get_or_init(|| async {
                if self
                    .kms
                    .as_deref()
                    .is_none_or(|kms| kms.backend().is_local())
                {
                    for preparation in &loaded.sealed {
                        if preparation.secret.result().is_none() {
                            self.open(preparation).await;
                        }
                    }
                } else if !loaded.sealed.is_empty() {
                    self.entries()
                        .preparations
                        .extend(loaded.sealed.iter().cloned());
                    self.prepare.notify_one();
                }
            })
            .await;
    }

    /// Runs `load` as `tenant`'s one load of the current generation unless
    /// one is already in flight, whose result this call then shares, and
    /// returns its snapshot with whether [`Self::insert`] cached it.
    ///
    /// The load caches its snapshot before its flight ends, so a call that
    /// joins late shares a snapshot that already serves. A call that is not
    /// `fresh` first rechecks memory inside the flight, so a miss racing a
    /// completed fill shares that fill rather than loading again; a reload is
    /// `fresh`, because it is owed changed configuration the cached
    /// snapshot predates, and makes one attempt. Any other call whose load
    /// raced an invalidation joins the next generation's load instead of
    /// returning the obsolete snapshot. Loads are keyed by generation, so a
    /// call never joins a load begun before an invalidation it observed.
    ///
    /// The in-flight entry lives only while a call participates in it: it
    /// is removed once its load ends, and when its last participant stops
    /// waiting first, as a cancelled call does. A cancelled participant
    /// with live peers leaves the entry, and the initialization of a
    /// cancelled initializer passes to a remaining peer.
    ///
    /// # Errors
    /// Returns the shared load's error.
    async fn share<F>(&self, tenant: DataTenantId, fresh: bool, load: impl Fn() -> F) -> TenantFill
    where
        F: Future<Output = Result<LoadedSnapshot, WyrdError>>,
    {
        loop {
            let generation = self.fill_generation();
            let (snapshot, cached) = self
                .loads
                .share((tenant, generation), async {
                    if !fresh && let Some(snapshot) = self.held(tenant) {
                        return Ok((snapshot, true));
                    }
                    Ok(self.insert(tenant, generation, load().await?))
                })
                .await?;
            if cached || fresh || generation.is_none() {
                return Ok((snapshot, cached));
            }
        }
    }

    /// Opens `preparation`'s envelope, sharing the key-service request with
    /// any concurrent open of the same envelope, and completes the snapshot's
    /// preparation with the key or the mapped failure: a key-service outage
    /// is [`CredentialError::Pending`] and any other refusal
    /// [`CredentialError::Unavailable`], as is every secret without a facade.
    ///
    /// Returns whether the open failed retryably.
    pub(super) async fn open(&self, preparation: &SecretPreparation) -> bool {
        let SecretPreparation {
            tenant,
            name,
            provider,
            envelope,
            secret,
        } = preparation;
        let result = match self.kms.as_deref() {
            None => Err(CredentialError::Unavailable),
            Some(kms) => {
                let key = (*tenant, name.clone(), envelope.clone());
                self.opens
                    .share(key, async {
                        let binding = ManagedSecretBinding {
                            tenant: *tenant,
                            name,
                            provider,
                        };
                        binding.open(kms, envelope).await.map_err(|error| {
                            tracing::warn!(
                                tenant = %tenant.as_uuid(), credential = %name, %error,
                                "gateway managed secret could not be prepared"
                            );
                            if matches!(error, KmsError::Unavailable { .. }) {
                                CredentialError::Pending
                            } else {
                                CredentialError::Unavailable
                            }
                        })
                    })
                    .await
            }
        };
        let retry = result.as_ref().err() == Some(&CredentialError::Pending);
        secret.complete(result);
        retry
    }

    /// Waits until a snapshot's first use queues managed secrets, then opens
    /// every queued one at once and completes its snapshot's preparation.
    ///
    /// A key-service outage completes the preparation retryably and queues
    /// the tenant's background reload, which keeps preparing it until the
    /// key service answers.
    pub async fn prepare_queued(&self) {
        let queued = loop {
            let queued = {
                let mut entries = self.entries();
                let queued = std::mem::take(&mut entries.preparations);
                entries.preparing = queued.len();
                queued
            };
            if !queued.is_empty() {
                break queued;
            }
            self.prepare.notified().await;
        };
        let opens = queued.iter().map(|preparation| async move {
            if self.open(preparation).await {
                self.requeue(preparation.tenant);
            }
        });
        futures_util::future::join_all(opens).await;
        self.entries().preparing = 0;
    }

    /// Takes every tenant waiting for a reload, waiting until one is queued,
    /// and marks the worker draining until [`Self::drained`].
    pub async fn reloads(&self) -> Vec<DataTenantId> {
        loop {
            let queued: Vec<DataTenantId> = {
                let mut entries = self.entries();
                entries.draining |= !entries.reloads.is_empty();
                entries.reloads.drain().collect()
            };
            if !queued.is_empty() {
                return queued;
            }
            self.wake.notified().await;
        }
    }

    /// Records that the reload worker finished every tenant the last
    /// [`Self::reloads`] took, whether or not each reload succeeded.
    pub fn drained(&self) {
        self.entries().draining = false;
    }

    /// Whether no reload or preparation is queued or running on the
    /// worker, so every notification that arrived has been loaded and every
    /// managed secret prepared or completed with its failure. A journey waits on this instead of
    /// sleeping before it counts the wrapping-service requests that warm
    /// calls make.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn settled(&self) -> bool {
        let entries = self.entries();
        entries.reloads.is_empty()
            && !entries.draining
            && entries.preparations.is_empty()
            && entries.preparing == 0
    }

    /// Loads `tenant`'s snapshot from `postgres` with `config`'s bindings
    /// and installs it, sharing the load of the same generation with cold
    /// calls of the tenant; see [`Self::install`] for what a load that does
    /// not install leaves behind.
    ///
    /// This background owner is where a remote facade's waits belong: it
    /// waits until the installed snapshot's managed secrets are prepared. A
    /// managed secret that fails to open retryably is installed completed
    /// with [`CredentialError::Pending`], so every other credential serves,
    /// and the tenant stays queued until a load prepares it.
    ///
    /// Returns whether the snapshot was cached.
    ///
    /// # Errors
    /// Returns the load's error after logging it, or `ServiceUnavailable`
    /// when a managed secret failed to open retryably.
    #[tracing::instrument(name = "gateway_snapshot_reload", level = "debug", skip_all, fields(tenant = %tenant.as_uuid()))]
    pub async fn reload(
        &self,
        postgres: &wyrd_sql::WyrdPostgres,
        config: &GatewayConfig,
        tenant: DataTenantId,
    ) -> Result<bool, WyrdError> {
        if self.fill_generation().is_none() {
            return Ok(false);
        }
        let loaded =
            Box::pin(self.share(tenant, true, move || self.load(postgres, config, tenant))).await;
        let installed = loaded.as_ref().ok().map(|(loaded, _)| Arc::clone(loaded));
        let cached = self.install(tenant, loaded.map(|(_, cached)| cached))?;
        if let Some(loaded) = &installed {
            self.prepared(loaded).await;
        }
        let waits = installed
            .iter()
            .flat_map(|loaded| loaded.sealed.iter().map(|sealed| sealed.secret.wait()));
        let prepared = futures_util::future::join_all(waits).await;
        if prepared
            .iter()
            .any(|result| matches!(result, Err(CredentialError::Pending)))
        {
            self.requeue(tenant);
            return Err(WyrdError::ServiceUnavailable {
                message: "gateway managed secret preparation is unavailable".to_owned(),
                details: serde_json::json!({ "resource": "credential" }),
            });
        }
        Ok(cached)
    }

    /// Records one reload of `tenant` whose load was `cached` or failed,
    /// keeping the reload owed until a current load installs.
    ///
    /// A load raced by any invalidation is not cached and queues `tenant`
    /// again, since the invalidation may have named another tenant. A failed
    /// load also forgets `tenant`'s snapshot, which a reload only replaces
    /// once it may be stale, so its calls load through and fail with storage
    /// rather than being served an obsolete policy; other tenants keep
    /// serving. Returns whether the snapshot was cached.
    ///
    /// # Errors
    /// Returns the failed load's error after logging it.
    fn install(
        &self,
        tenant: DataTenantId,
        cached: Result<bool, WyrdError>,
    ) -> Result<bool, WyrdError> {
        match cached {
            Ok(cached) => {
                if !cached {
                    self.requeue(tenant);
                }
                Ok(cached)
            }
            Err(error) => {
                tracing::warn!(tenant = %tenant.as_uuid(), error = %error, "gateway snapshot reload failed");
                self.entries().snapshots.pop(&tenant);
                self.requeue(tenant);
                Err(error)
            }
        }
    }

    /// Queues `tenant` for reload again while listening; a node that is not
    /// listening queues every tenant it forgot once it listens again.
    fn requeue(&self, tenant: DataTenantId) {
        let mut entries = self.entries();
        if entries.live {
            entries.queue(tenant);
            drop(entries);
            self.wake.notify_one();
        }
    }

    /// Waits until the listener is live.
    ///
    /// # Panics
    /// Panics if the cache's own watch sender is gone, which cannot happen
    /// while `self` is borrowed.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn listening(&self) {
        self.live
            .subscribe()
            .wait_for(|live| *live)
            .await
            .expect("the cache owns its sender");
    }

    /// The generation a load must start under for its snapshot to be cached,
    /// or `None` when the node is not listening.
    pub fn fill_generation(&self) -> Option<u64> {
        let entries = self.entries();
        entries.live.then_some(entries.generation)
    }

    /// Caches `snapshot` for `tenant` when `generation` is still current while
    /// listening, and returns it with whether it was cached; a load that
    /// raced an invalidation is returned but not cached.
    fn insert(
        &self,
        tenant: DataTenantId,
        generation: Option<u64>,
        snapshot: LoadedSnapshot,
    ) -> (Arc<LoadedSnapshot>, bool) {
        let snapshot = Arc::new(snapshot);
        let mut entries = self.entries();
        let current = entries.live && generation == Some(entries.generation);
        if current {
            entries.snapshots.put(tenant, Arc::clone(&snapshot));
        }
        (snapshot, current)
    }

    /// Queues the tenant a notification names for reload, or every cached
    /// tenant for a payload that names none; cached snapshots keep serving
    /// until their reload installs.
    pub fn invalidate(&self, payload: &str) {
        tracing::debug!(payload, "gateway snapshot invalidated");
        let mut entries = self.entries();
        entries.generation = entries.generation.wrapping_add(1);
        let tenant = Uuid::parse_str(payload)
            .ok()
            .and_then(|tenant| DataTenantId::new(tenant).ok());
        entries.invalidate_slots(tenant, Domain::Batches);
        if let Some(tenant) = tenant {
            entries.queue(tenant);
        } else {
            let cached: Vec<DataTenantId> = entries.snapshots.iter().map(|(t, _)| *t).collect();
            for tenant in cached {
                entries.queue(tenant);
            }
        }
        drop(entries);
        self.wake.notify_one();
    }

    /// Forgets every snapshot, queues each forgotten tenant for reload, and
    /// records whether the node is now listening.
    pub fn reset(&self, live: bool) {
        let mut entries = self.entries();
        entries.generation = entries.generation.wrapping_add(1);
        let forgotten: Vec<DataTenantId> = entries.snapshots.iter().map(|(t, _)| *t).collect();
        for tenant in forgotten {
            entries.queue(tenant);
        }
        entries.snapshots.clear();
        entries.invalidate_slots(None, Domain::Batches);
        entries.live = live;
        drop(entries);
        self.live.send_replace(live);
        self.wake.notify_one();
    }

    /// How many invalidations and listener resets this cache has applied, so
    /// a test can wait until a committed write's notification has arrived
    /// instead of sleeping.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn invalidations(&self) -> u64 {
        self.entries().generation
    }

    /// The kind of `tenant`'s Card `uid`, `None` when the tenant has no such
    /// Card: memory while the Card listener hears every change, otherwise
    /// one read through `postgres` that concurrent misses of the same Card
    /// share and that fills the slot.
    ///
    /// Only existence and kind are kept, never a permission verdict. An
    /// insert, update or delete of the Card, or any Card notification for the
    /// tenant, drops the tenant's answers, and a read that began before such
    /// a drop is neither kept nor returned: its waiters read again.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when storage is unavailable and the
    /// registry's error for a read that fails, shared only with the calls
    /// waiting on that read.
    pub async fn card_kind(
        &self,
        postgres: &wyrd_sql::WyrdPostgres,
        tenant: DataTenantId,
        uid: &CardUid,
    ) -> Result<Option<CardKind>, WyrdError> {
        let key = uid.as_uuid();
        self.slot(
            tenant,
            Domain::Cards,
            &self.kind_loads,
            key,
            |slots| &mut slots.kinds,
            move || async move {
                let mut conn = postgres.tenant_conn(tenant).await.map_err(unavailable)?;
                let kind = match get_card_by_uid(&mut conn, uid).await {
                    Ok(row) => Some(row.kind),
                    Err(WyrdError::RegistryCardNotFound { .. }) => None,
                    Err(error) => return Err(error),
                };
                drop(conn.commit().await);
                Ok(kind)
            },
        )
        .await
    }

    /// `tenant`'s batch input file `file_id`, `None` when it has none, read
    /// through like [`Self::card_kind`] and dropped by every batch change.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when storage fails, shared only with the
    /// calls waiting on that read.
    pub async fn batch_file(
        &self,
        postgres: &wyrd_sql::WyrdPostgres,
        tenant: DataTenantId,
        file_id: Uuid,
    ) -> Result<Option<GatewayBatchFileRow>, WyrdError> {
        let read = move || async move {
            let mut conn = postgres.tenant_conn(tenant).await.map_err(unavailable)?;
            let row = gateway_batch_file(&mut conn, file_id)
                .await
                .map_err(unavailable)?;
            conn.commit().await.map_err(unavailable)?;
            Ok(row)
        };
        self.slot(
            tenant,
            Domain::Batches,
            &self.file_loads,
            file_id,
            |slots| &mut slots.files,
            read,
        )
        .await
    }

    /// `tenant`'s batch `batch_id`, pending or created, `None` when it has
    /// none, read through like [`Self::card_kind`] and dropped by every batch
    /// change.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when storage fails, shared only with the
    /// calls waiting on that read.
    pub async fn batch(
        &self,
        postgres: &wyrd_sql::WyrdPostgres,
        tenant: DataTenantId,
        batch_id: Uuid,
    ) -> Result<Option<GatewayBatchRow>, WyrdError> {
        let read = move || async move {
            let mut conn = postgres.tenant_conn(tenant).await.map_err(unavailable)?;
            let row = gateway_batch(&mut conn, batch_id)
                .await
                .map_err(unavailable)?;
            conn.commit().await.map_err(unavailable)?;
            Ok(row)
        };
        self.slot(
            tenant,
            Domain::Batches,
            &self.batch_loads,
            batch_id,
            |slots| &mut slots.batches,
            read,
        )
        .await
    }

    /// `tenant`'s created batches `page` reads, newest first, read through
    /// like [`Self::card_kind`] and dropped by every batch change. Only rows
    /// are kept; each caller's invoke decisions run on every read.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when storage fails, shared only with the
    /// calls waiting on that read.
    pub async fn batch_page(
        &self,
        postgres: &wyrd_sql::WyrdPostgres,
        tenant: DataTenantId,
        page: &BatchPage,
    ) -> Result<Vec<GatewayBatchRow>, WyrdError> {
        let read = move || async move {
            let mut conn = postgres.tenant_conn(tenant).await.map_err(unavailable)?;
            let rows = gateway_batches(
                &mut conn,
                page.after,
                page.limit,
                &page.deployments,
                &page.models,
                page.open_except.as_deref(),
            )
            .await
            .map_err(unavailable)?;
            conn.commit().await.map_err(unavailable)?;
            Ok(rows)
        };
        self.slot(
            tenant,
            Domain::Batches,
            &self.page_loads,
            page.clone(),
            |slots| &mut slots.pages,
            read,
        )
        .await
    }

    /// Drops `tenant`'s batch, file and list answers once its own batch write
    /// committed, so this server never serves its own stale answer before
    /// the write's notification arrives.
    pub fn batches_changed(&self, tenant: DataTenantId) {
        self.entries()
            .invalidate_slots(Some(tenant), Domain::Batches);
    }

    /// The answer `tenant`'s `domain` slot that `slot` selects holds under
    /// `key`: memory while `domain`'s listener is live, otherwise one `read`
    /// that concurrent misses of the same key and fence share.
    ///
    /// The read rechecks memory inside its flight and keeps its answer
    /// before the flight ends, so a miss that joins late shares an answer
    /// that already serves. A read that an invalidation fenced is neither
    /// kept nor returned: its callers miss again under the new fence and
    /// join that read, which the caller's deadline bounds.
    ///
    /// # Errors
    /// Returns the error of `read`, shared only with the calls waiting on it.
    async fn slot<K, T, F>(
        &self,
        tenant: DataTenantId,
        domain: Domain,
        loads: &SlotLoads<K, T>,
        key: K,
        slot: fn(&mut TenantSlots) -> &mut LruCache<K, T>,
        read: impl Fn() -> F,
    ) -> Result<T, WyrdError>
    where
        K: Eq + std::hash::Hash + Clone,
        T: Clone,
        F: Future<Output = Result<T, WyrdError>>,
    {
        let hit = |entries: &mut Entries| {
            self.slot_get(entries, tenant, domain, |slots| {
                slot(slots).get(&key).cloned()
            })
        };
        loop {
            let fence = {
                let mut entries = self.entries();
                if let Some(hit) = hit(&mut entries) {
                    return Ok(hit);
                }
                entries.slot_fence(tenant, domain)
            };
            // Boxed: only a miss allocates, and the read is too large a
            // future to hold inline in every caller.
            let (value, current) = Box::pin(loads.share((tenant, key.clone(), fence), async {
                if let Some(hit) = hit(&mut self.entries()) {
                    return Ok((hit, true));
                }
                let value = read().await?;
                let mut entries = self.entries();
                let live = entries.slot_live(domain);
                let current = entries.slot_fence(tenant, domain) == fence;
                if live && current {
                    bounded_put(
                        slot(entries.tenant_slots(tenant)),
                        key.clone(),
                        value.clone(),
                    );
                }
                Ok((value, current || !live))
            }))
            .await?;
            if current {
                return Ok(value);
            }
        }
    }

    /// The answer `read` finds in `tenant`'s slots, served only while
    /// `domain`'s listener is live.
    fn slot_get<T>(
        &self,
        entries: &mut Entries,
        tenant: DataTenantId,
        domain: Domain,
        read: impl FnOnce(&mut TenantSlots) -> Option<T>,
    ) -> Option<T> {
        if !entries.slot_live(domain) {
            return None;
        }
        entries.slots.get_mut(&tenant).and_then(read)
    }

    /// Applies a Card notification `<tenant>|<card uid>`, or `<tenant>`, by
    /// dropping that tenant's Card answers, or every tenant's for a payload
    /// naming none.
    ///
    /// Returns the tenant the payload names.
    pub fn cards_changed(&self, payload: &str) -> Option<DataTenantId> {
        let tenant = payload
            .split('|')
            .next()
            .and_then(|tenant| Uuid::parse_str(tenant).ok())
            .and_then(|tenant| DataTenantId::new(tenant).ok());
        self.entries().invalidate_slots(tenant, Domain::Cards);
        tenant
    }

    /// Forgets every Card answer and records whether the Card listener is
    /// now live.
    pub fn cards_listening(&self, live: bool) {
        let mut entries = self.entries();
        entries.invalidate_slots(None, Domain::Cards);
        entries.cards_live = live;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::num::NonZeroU64;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use secrecy::ExposeSecret as _;
    use tokio::sync::Notify;
    use wyrd_gateway::{
        CredentialError, GatewayTenantSnapshot, ManagedSecretBinding, ManagedSecretPreparation,
    };
    use wyrd_kms::{KmsConfig, WyrdKms};
    use wyrd_spec::DataTenantId;
    use wyrd_spec::error::WyrdError;
    use wyrd_spec::gateway::{GatewayCaptureMode, GatewayCapturePolicy};
    use wyrd_spec::ids::{ProviderCredentialName, ProviderId};

    use super::{CACHE_TENANTS, GatewaySnapshots, LoadedSnapshot, SecretPreparation};
    use crate::GatewayPriceCatalogs;
    use crate::config::GatewayPriceCatalogConfig;

    /// An empty snapshot.
    fn snapshot() -> LoadedSnapshot {
        let empty = GatewayTenantSnapshot {
            deployments: Vec::new(),
            credentials: Vec::new(),
            fallback: wyrd_spec::gateway::GatewayFallbackPolicy::default(),
            governance: wyrd_spec::gateway::GatewayGovernancePolicy::default(),
            capture: GatewayCapturePolicy {
                mode: GatewayCaptureMode::Disabled,
                payload_fields: BTreeSet::new(),
                version: NonZeroU64::MIN,
            },
            enforcement_prices: None,
        };
        LoadedSnapshot::new(empty, Vec::new())
    }

    /// Snapshots serve only while listening and only for their tenant; a
    /// tenant notification queues that tenant's reload while its snapshot
    /// keeps serving, a malformed one queues every tenant, a lost listener
    /// forgets and queues everything, and a load that raced an invalidation
    /// is not cached.
    ///
    /// # Panics
    /// Panics when a snapshot serves while not listening or for another
    /// tenant, a notification queues the wrong tenants, a lost listener
    /// keeps serving, or a raced load is cached.
    #[tokio::test]
    async fn snapshots_serve_only_while_listening_and_reload_in_background() {
        let cache = GatewaySnapshots::default();
        let (tenant, other) = (DataTenantId::new_v7(), DataTenantId::new_v7());

        cache.insert(tenant, cache.fill_generation(), snapshot());
        assert!(cache.cached(tenant).is_none(), "not listening");

        cache.reset(true);
        cache.insert(tenant, cache.fill_generation(), snapshot());
        cache.insert(other, cache.fill_generation(), snapshot());
        assert!(cache.cached(tenant).is_some());

        let stale = cache.fill_generation();
        cache.invalidate(&tenant.as_uuid().to_string());
        assert!(cache.cached(tenant).is_some(), "serves until reloaded");
        assert!(
            !cache.insert(tenant, stale, snapshot()).1,
            "a raced load is not cached"
        );
        assert_eq!(cache.reloads().await, vec![tenant], "the tenant is queued");

        cache.invalidate("malformed");
        let mut queued = cache.reloads().await;
        queued.sort();
        let mut both = vec![tenant, other];
        both.sort();
        assert_eq!(queued, both, "a malformed payload queues every tenant");

        cache.reset(false);
        cache.reset(true);
        assert!(cache.cached(tenant).is_none(), "a lost listener forgets");
        assert_eq!(cache.reloads().await.len(), 2, "forgotten tenants reload");
    }

    /// Records one reload of `tenant` that loaded `loaded` under
    /// `generation`, as [`GatewaySnapshots::reload`] does after its load.
    fn installed(
        cache: &GatewaySnapshots,
        tenant: DataTenantId,
        generation: u64,
        loaded: Result<LoadedSnapshot, WyrdError>,
    ) -> Result<bool, WyrdError> {
        let cached = loaded.map(|snapshot| cache.insert(tenant, Some(generation), snapshot).1);
        cache.install(tenant, cached)
    }

    /// A reload fenced by another tenant's invalidation stays queued and
    /// installs on its next attempt without another edit, and a failed load
    /// forgets only that tenant's snapshot and stays queued until a load
    /// installs.
    ///
    /// # Panics
    /// Panics when a fenced or failed reload is dropped, a fenced load is
    /// cached, a failed tenant keeps serving, or another tenant stops serving.
    #[tokio::test]
    async fn reloads_that_do_not_install_stay_owed() {
        let cache = GatewaySnapshots::default();
        cache.reset(true);
        let (a, b) = (DataTenantId::new_v7(), DataTenantId::new_v7());
        cache.insert(a, cache.fill_generation(), snapshot());
        cache.insert(b, cache.fill_generation(), snapshot());
        let obsolete = cache.cached(a).expect("a serves");

        cache.invalidate(&a.as_uuid().to_string());
        assert_eq!(cache.reloads().await, vec![a]);
        let started = cache.fill_generation().expect("listening");
        cache.invalidate(&b.as_uuid().to_string());
        assert_eq!(
            installed(&cache, a, started, Ok(snapshot())).ok(),
            Some(false),
            "a fenced load is not cached"
        );
        let mut owed = cache.reloads().await;
        owed.sort();
        let mut both = vec![a, b];
        both.sort();
        assert_eq!(owed, both, "the fenced reload stays queued beside b");
        let retry = cache.fill_generation().expect("listening");
        assert_eq!(installed(&cache, a, retry, Ok(snapshot())).ok(), Some(true));
        assert!(
            !Arc::ptr_eq(&cache.cached(a).expect("a serves"), &obsolete),
            "the retry replaces the obsolete snapshot"
        );

        let failing = cache.fill_generation().expect("listening");
        let failure = WyrdError::ServiceUnavailable {
            message: "storage is down".to_owned(),
            details: serde_json::json!({}),
        };
        assert!(installed(&cache, a, failing, Err(failure)).is_err());
        assert!(cache.cached(a).is_none(), "a failed reload stops serving");
        assert!(cache.cached(b).is_some(), "other tenants keep serving");
        assert_eq!(cache.reloads().await, vec![a], "the failed reload is owed");
        let recovered = cache.fill_generation().expect("listening");
        assert_eq!(
            installed(&cache, a, recovered, Ok(snapshot())).ok(),
            Some(true)
        );
        assert!(cache.cached(a).is_some(), "recovery serves again");
    }

    /// A reload the full queue cannot hold stops its tenant serving, whether
    /// a fenced install or an invalidation owes it, so no obsolete policy
    /// outlives its lost reload; the tenant recovers through an ordinary
    /// cache miss once the queue drains, and a healthy tenant keeps serving.
    ///
    /// # Panics
    /// Panics when a tenant keeps serving with no queued reload, the queue
    /// exceeds its bound, the healthy tenant stops serving, or the tenant
    /// does not recover without another edit.
    #[tokio::test]
    async fn reloads_the_full_queue_cannot_hold_stop_serving() {
        let cache = GatewaySnapshots::default();
        cache.reset(true);
        let (a, b, healthy) = (
            DataTenantId::new_v7(),
            DataTenantId::new_v7(),
            DataTenantId::new_v7(),
        );
        for tenant in [a, b, healthy] {
            cache.insert(tenant, cache.fill_generation(), snapshot());
        }
        cache.invalidate(&a.as_uuid().to_string());
        assert_eq!(cache.reloads().await, vec![a], "a's load is in flight");
        let started = cache.fill_generation().expect("listening");
        for _ in 0..CACHE_TENANTS.get() {
            cache.invalidate(&DataTenantId::new_v7().as_uuid().to_string());
        }

        assert_eq!(
            installed(&cache, a, started, Ok(snapshot())).ok(),
            Some(false)
        );
        assert!(cache.cached(a).is_none(), "a fenced reload is not lost");
        cache.invalidate(&b.as_uuid().to_string());
        assert!(cache.cached(b).is_none(), "an invalidation is not lost");
        assert!(cache.cached(healthy).is_some(), "healthy keeps serving");
        assert_eq!(cache.reloads().await.len(), CACHE_TENANTS.get());

        let retry = cache.fill_generation().expect("listening");
        assert_eq!(installed(&cache, a, retry, Ok(snapshot())).ok(), Some(true));
        assert!(cache.cached(a).is_some(), "a recovers to current policy");
    }

    /// Concurrent misses of one tenant run one load and share its
    /// snapshot, which then serves warm without loading.
    ///
    /// # Panics
    /// Panics when concurrent misses load more than once or the result is
    /// not cached.
    #[tokio::test]
    async fn concurrent_misses_load_once_and_fill() {
        let cache = Arc::new(GatewaySnapshots::default());
        cache.reset(true);
        let tenant = DataTenantId::new_v7();
        let (loads, release) = (Arc::new(AtomicUsize::new(0)), Arc::new(Notify::new()));
        let calls: Vec<_> = (0..4)
            .map(|_| {
                let (cache, loads, release) =
                    (Arc::clone(&cache), Arc::clone(&loads), Arc::clone(&release));
                tokio::spawn(async move {
                    let (loads, release) = (&loads, &release);
                    let load = move || async move {
                        loads.fetch_add(1, Ordering::SeqCst);
                        release.notified().await;
                        Ok(snapshot())
                    };
                    cache
                        .share(tenant, false, load)
                        .await
                        .map(|(snapshot, _)| snapshot)
                })
            })
            .collect();
        while loads.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        release.notify_one();
        let first = calls
            .into_iter()
            .map(|call| async { call.await.expect("joined").expect("loaded") });
        let shared = futures_util::future::join_all(first).await;
        assert!(
            shared
                .iter()
                .all(|snapshot| Arc::ptr_eq(snapshot, &shared[0])),
            "one shared result"
        );
        assert_eq!(loads.load(Ordering::SeqCst), 1, "one load for four misses");
        assert!(
            cache
                .cached(tenant)
                .is_some_and(|hit| Arc::ptr_eq(&hit, &shared[0].snapshot)),
            "it serves warm"
        );
    }

    /// A cold load overtaken by its tenant's invalidation is never
    /// returned: the waiting call joins the next generation's load and gets
    /// that current snapshot, which is cached. A call that missed memory but
    /// joins only after a fill completed shares the cached fill and loads
    /// nothing.
    ///
    /// # Panics
    /// Panics when the obsolete load is returned or cached, the successor is
    /// not cached, or the late call loads again.
    #[tokio::test]
    async fn gateway_cache_snapshot_supersession() {
        let cache = GatewaySnapshots::default();
        cache.reset(true);
        let tenant = DataTenantId::new_v7();
        let (loads, started, release) = (AtomicUsize::new(0), Notify::new(), Notify::new());
        let (loads, started, release) = (&loads, &started, &release);
        let load = move || async move {
            let n = loads.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                started.notify_one();
                release.notified().await;
            }
            let mut loaded = snapshot();
            Arc::get_mut(&mut loaded.snapshot)
                .expect("unshared")
                .capture
                .version = NonZeroU64::new(n as u64).expect("non-zero");
            Ok(loaded)
        };
        let change = async {
            started.notified().await;
            cache.invalidate(&tenant.as_uuid().to_string());
            release.notify_one();
        };
        let (filled, ()) = tokio::join!(cache.share(tenant, false, load), change);
        let (current, cached) = filled.expect("loads");
        assert_eq!(
            current.snapshot.capture.version.get(),
            2,
            "the successor, not the obsolete load"
        );
        assert!(cached);
        assert!(
            cache
                .cached(tenant)
                .is_some_and(|hit| Arc::ptr_eq(&hit, &current.snapshot))
        );

        let (late, _) = cache.share(tenant, false, load).await.expect("shares");
        assert!(
            Arc::ptr_eq(&late, &current),
            "the late call shares the fill"
        );
        assert_eq!(loads.load(Ordering::SeqCst), 2, "and loads nothing");
    }

    /// Managed secrets a miss load queued complete through background
    /// preparation: a call waiting on one wakes with the opened key, and an
    /// envelope the key service refuses completes with its mapped failure
    /// rather than staying pending or queueing an endless reload.
    ///
    /// # Panics
    /// Panics when the waiting call gets no key, the refusal is not the
    /// mapped failure, or the worker is left unsettled or owing a reload.
    #[tokio::test]
    async fn gateway_cache_preparation_completion() {
        let kms = Arc::new(WyrdKms::new(&KmsConfig::memory("test"), false).expect("memory facade"));
        let catalogs = Arc::new(GatewayPriceCatalogs::new(
            GatewayPriceCatalogConfig::default(),
        ));
        let cache = GatewaySnapshots::new(Some(Arc::clone(&kms)), catalogs);
        cache.reset(true);
        let tenant = DataTenantId::new_v7();
        let name = ProviderCredentialName::new("managed").expect("credential name");
        let provider = ProviderId::new("openai").expect("provider");
        let envelope = ManagedSecretBinding {
            tenant,
            name: &name,
            provider: &provider,
        }
        .seal(&kms, "sk-prepared")
        .await
        .expect("sealed");
        let preparation = |envelope: Vec<u8>| SecretPreparation {
            tenant,
            name: name.clone(),
            provider: provider.clone(),
            envelope,
            secret: Arc::new(ManagedSecretPreparation::pending()),
        };
        let (opens, refused) = (preparation(envelope), preparation(b"not sealed".to_vec()));
        let (waiting, failing) = (Arc::clone(&opens.secret), Arc::clone(&refused.secret));
        let call = tokio::spawn(async move { waiting.wait().await });
        cache.entries().preparations.extend([opens, refused]);
        cache.prepare.notify_one();
        assert!(!cache.settled(), "queued preparations are owed");

        cache.prepare_queued().await;
        let key = call.await.expect("joined").expect("prepared");
        assert_eq!(key.expose_secret(), "sk-prepared");
        assert_eq!(
            failing.result().map(Result::err),
            Some(Some(CredentialError::Unavailable)),
            "the refusal completes with its mapped failure"
        );
        assert!(cache.settled(), "nothing is owed after completion");
    }

    /// The cache retains at most [`CACHE_TENANTS`] tenants, evicting the
    /// least recently served one, while every retained tenant keeps serving.
    #[test]
    fn snapshots_retain_a_bounded_number_of_tenants() {
        let cache = GatewaySnapshots::default();
        cache.reset(true);
        let first = DataTenantId::new_v7();
        let second = DataTenantId::new_v7();
        cache.insert(first, cache.fill_generation(), snapshot());
        cache.insert(second, cache.fill_generation(), snapshot());
        for _ in 2..CACHE_TENANTS.get() {
            cache.insert(DataTenantId::new_v7(), cache.fill_generation(), snapshot());
        }
        assert!(cache.cached(first).is_some(), "serving refreshes recency");

        cache.insert(DataTenantId::new_v7(), cache.fill_generation(), snapshot());
        assert!(
            cache.cached(first).is_some(),
            "the recently served tenant stays"
        );
        assert!(
            cache.cached(second).is_none(),
            "the least recently served tenant is evicted"
        );
    }
}

#[cfg(test)]
mod pg_tests {
    use std::sync::Arc;

    use serde_json::json;
    use tracing::Instrument as _;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_dev_fixtures::statements::StatementCapture;
    use wyrd_sql::queries::gateway::{claim_gateway_batch, record_gateway_batch};
    use wyrd_sql::row_types::gateway::GatewayBatchRow;

    use super::{GatewaySnapshots, SNAPSHOT_CHANNEL};

    /// A queued reload and a cold call of the same tenant share one
    /// configuration read, and a reload owed by an invalidation reads the
    /// committed configuration even though an older snapshot still serves.
    ///
    /// # Panics
    /// Panics when the fixture fails, the reload and the cold call read
    /// more than once, or the owed reload is served from memory.
    #[tokio::test]
    async fn gateway_cache_snapshot_reload() {
        let capture = StatementCapture::installed(&["gateway_cache"]);
        let fixture = PgFixture::start().await.expect("fixture starts");
        let postgres = fixture.wyrd_postgres().clone();
        let tenant = fixture.data_tenant_id();
        let config = crate::config::GatewayConfig::default();
        let cache = GatewaySnapshots::default();
        cache.reset(true);
        capture.take();

        let (cold, reloaded) = async {
            tokio::join!(
                cache.load_through(&postgres, &config, tenant),
                cache.reload(&postgres, &config, tenant),
            )
        }
        .instrument(tracing::info_span!("gateway_cache_snapshot"))
        .await;
        let reads = capture.take_touching(&["gateway_provider_deployments"]);
        assert_eq!(reads.len(), 1, "one read serves both: {reads:?}");
        assert!(reloaded.expect("reloads"));
        let served = cold.expect("loads");
        assert!(
            cache
                .cached(tenant)
                .is_some_and(|hit| Arc::ptr_eq(&hit, &served))
        );

        cache.invalidate(&tenant.as_uuid().to_string());
        assert!(
            cache.cached(tenant).is_some(),
            "the old snapshot still serves"
        );
        let reloaded = cache
            .reload(&postgres, &config, tenant)
            .instrument(tracing::info_span!("gateway_cache_snapshot"))
            .await;
        assert!(reloaded.expect("reloads"));
        let reads = capture.take_touching(&["gateway_provider_deployments"]);
        assert_eq!(reads.len(), 1, "the owed reload reads: {reads:?}");
        assert!(
            cache
                .cached(tenant)
                .is_some_and(|hit| !Arc::ptr_eq(&hit, &served)),
            "the reload replaced the older snapshot"
        );
    }

    /// Concurrent misses of one batch read its row once, a warm read issues
    /// no SQL, and a batch change committed on another connection reaches
    /// the next read through the real snapshot listener.
    ///
    /// # Panics
    /// Panics when the fixture fails, the misses read more than once, a
    /// warm read issues SQL, or the committed change is not read.
    #[tokio::test]
    async fn gateway_cache_batch_rows() {
        let capture = StatementCapture::installed(&["gateway_cache"]);
        let fixture = PgFixture::start().await.expect("fixture starts");
        let postgres = fixture.wyrd_postgres().clone();
        let tenant = fixture.data_tenant_id();
        let claim = GatewayBatchRow {
            batch_id: uuid::Uuid::now_v7(),
            file_id: uuid::Uuid::now_v7(),
            model: "openai/gpt-4o".to_owned(),
            deployment: "openai".to_owned(),
            upstream_batch_id: None,
            batch: None,
        };
        let record = |status: &'static str| {
            let (fixture, batch) = (&fixture, claim.batch_id);
            async move {
                let mut conn = fixture.tenant_conn().await.expect("conn");
                let object = json!({"id": "b-up", "status": status});
                let recorded = record_gateway_batch(&mut conn, batch, "b-up", &object).await;
                assert!(recorded.expect("records"), "the batch is bound");
                conn.commit().await.expect("commits");
            }
        };
        let mut conn = fixture.tenant_conn().await.expect("conn");
        assert!(
            claim_gateway_batch(&mut conn, &claim, "digest")
                .await
                .expect("claims")
        );
        conn.commit().await.expect("commits");
        record("validating").await;

        let cache = GatewaySnapshots::default();
        let (live, heard) = (tokio::sync::Notify::new(), tokio::sync::Notify::new());
        let listening = tokio_util::sync::CancellationToken::new();
        let listener = postgres.listener(SNAPSHOT_CHANNEL);
        let watch = listener.watch(
            listening.clone(),
            |up| {
                cache.reset(up);
                if up {
                    live.notify_one();
                }
            },
            |payload| {
                cache.invalidate(payload);
                heard.notify_waiters();
            },
        );
        let status = || async {
            let row = cache
                .batch(&postgres, tenant, claim.batch_id)
                .instrument(tracing::info_span!("gateway_cache_batch"))
                .await
                .expect("reads")
                .expect("the batch exists");
            row.batch.expect("bound")["status"].clone()
        };
        let run = async {
            live.notified().await;
            capture.take();
            let misses = (0..4).map(|_| status());
            for read in futures_util::future::join_all(misses).await {
                assert_eq!(read, "validating");
            }
            let reads = capture.take_touching(&["gateway_batches"]);
            assert_eq!(reads.len(), 1, "four misses read once: {reads:?}");
            assert_eq!(status().await, "validating");
            assert_eq!(capture.take(), Vec::new(), "a warm read issues no SQL");

            let delivered = heard.notified();
            record("cancelling").await;
            delivered.await;
            assert_eq!(
                status().await,
                "cancelling",
                "the commit reaches the next read"
            );
        };
        tokio::select! {
            () = watch => panic!("the listener stopped"),
            () = run => {}
        }
        listening.cancel();
    }
}
