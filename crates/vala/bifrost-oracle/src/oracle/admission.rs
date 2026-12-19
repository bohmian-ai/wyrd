//! Pod-local Oracle query admission and stream-owned resource cleanup.
//!
//! Admission is deliberately local to one process and owns only queue order:
//! one tenant-fair FIFO per class, per-tenant fairness counts, and one bounded
//! set of waiting places. Execution capacity belongs to the pod governor; a
//! waiter is granted only when the governor grants its slot charge, and that
//! query's final resource release returns the slot and the tenant charge
//! together before one capacity wake reconsiders the queue. Asynchronous
//! callers wait only on their own one-shot channel.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::*;

/// Waiting places per Oracle node, shared by both query classes.
///
/// Running queries hold execution slots, not places; only waiters count here.
pub(crate) const DEFAULT_QUEUE_CAPACITY: u32 = 1_000;

/// Longest time a query of either class may wait for an execution slot.
///
/// A waiter also stops at its total query deadline when that comes first.
pub(crate) const DEFAULT_MAX_QUEUE_WAIT: Duration = Duration::from_hours(1);

/// Private pod-local admission limits computed by server boot.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OracleAdmissionConfig {
    /// Protected Interactive slot units; also the Interactive class floor.
    pub(crate) interactive_slots: u32,
    /// Maximum Analytical slot units; zero disables the class entirely.
    pub(crate) analytical_slots: u32,
    /// Fixed pod-local per-tenant Interactive slot-unit cap.
    pub(crate) tenant_interactive_slots: u32,
    /// Fixed pod-local per-tenant Analytical slot-unit cap.
    pub(crate) tenant_analytical_slots: u32,
    /// Total queued waiters across both classes.
    pub(crate) queue_capacity: u32,
    /// Absolute maximum time a waiter may remain queued.
    pub(crate) max_queue_wait: Duration,
}

impl Default for OracleAdmissionConfig {
    fn default() -> Self {
        Self {
            interactive_slots: 8,
            analytical_slots: 4,
            tenant_interactive_slots: 12,
            tenant_analytical_slots: 4,
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
            max_queue_wait: DEFAULT_MAX_QUEUE_WAIT,
        }
    }
}

impl From<&OracleConfig> for OracleAdmissionConfig {
    /// Projects the engine-wide Oracle limits onto the pod-local admission subset.
    ///
    /// Admission consumes only the class, tenant, and queue limits; every other
    /// engine value belongs to planning or execution. Deriving the subset here
    /// keeps one authoritative projection instead of restating the field list at
    /// each construction site.
    fn from(config: &OracleConfig) -> Self {
        Self {
            interactive_slots: config.interactive_slots,
            analytical_slots: config.analytical_slots,
            tenant_interactive_slots: config.tenant_interactive_slots,
            tenant_analytical_slots: config.tenant_analytical_slots,
            queue_capacity: config.queue_capacity,
            max_queue_wait: config.max_queue_wait,
        }
    }
}

/// Aggregate lifecycle report returned by bounded Oracle shutdown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OracleShutdownReport {
    /// Queries that still own class or tenant capacity at the deadline.
    pub active_queries: u64,
    /// Waiters that remained queued at the deadline.
    pub queued_queries: u64,
    /// Governed bytes this Oracle owner still holds: the shared memory root's
    /// query and parked reservations plus metadata and cache charges.
    ///
    /// Actual reservations, not an admission quantum: an admitted query that
    /// never grew a consumer contributes nothing here. An unreadable sample
    /// reports `u64::MAX` so a poisoned ledger never reads as settled.
    pub reserved_memory_bytes: u64,
    /// Running peer reservations observed at shutdown.
    pub peer_running: u64,
}

/// One queued admission request and its absolute grant deadline.
struct Waiter {
    /// Monotonic queue identity used to remove a canceled waiter.
    id: u64,
    /// Fixed deadline computed at enqueue time.
    deadline: Instant,
    /// Target partitions the query's retained plan was built with.
    target_partitions: usize,
    /// One-shot notification carrying the granted query resources.
    tx: tokio::sync::oneshot::Sender<crate::resources::OracleQueryResources>,
}

/// One winner notification held until the admission mutex is unlocked.
///
/// The resources already carry the tenant charge, so a failed send needs no
/// rollback: dropping them returns the slot and the charge together.
type GrantNotification = (
    tokio::sync::oneshot::Sender<crate::resources::OracleQueryResources>,
    crate::resources::OracleQueryResources,
);

/// FIFO waiters and active count for one locally contending tenant.
struct TenantQueue {
    /// Arrival-ordered requests awaiting a grant.
    waiters: VecDeque<Waiter>,
    /// Number of active grants held by the tenant.
    active: u32,
}

/// Mutex-owned tenant ring and fairness counts for one query class.
///
/// Holds no class slot count: whether a class can seat another query is the
/// pod governor's answer, asked at grant time.
struct ClassState {
    /// Fixed pod-local per-tenant slot-unit cap inside this class.
    tenant_slot_limit: u32,
    /// Stable first-enqueue tenant ring.
    tenants: Vec<(DataTenantId, TenantQueue)>,
    /// Next tenant index visited by round-robin grants.
    cursor: usize,
}

impl ClassState {
    /// Creates an empty tenant ring for one class.
    ///
    /// The tenant cap is clamped to the class maximum `capacity`, because a
    /// tenant can never hold more of a class than the governor lets the class
    /// hold. A zero `capacity` is a valid disabled class.
    fn new(capacity: u32, tenant_slot_limit: u32) -> Self {
        Self {
            tenant_slot_limit: tenant_slot_limit.min(capacity),
            tenants: Vec::new(),
            cursor: 0,
        }
    }

    /// Returns or creates the stable ring position for one tenant.
    fn tenant_index(&mut self, tenant: DataTenantId) -> usize {
        if let Some(index) = self.tenants.iter().position(|(id, _)| *id == tenant) {
            return index;
        }
        self.tenants.push((
            tenant,
            TenantQueue {
                waiters: VecDeque::new(),
                active: 0,
            },
        ));
        self.tenants.len() - 1
    }

    /// Returns the next rotation position whose FIFO head may be granted.
    ///
    /// Rotation starts at the cursor and visits every tenant once, so tenants
    /// take grants with equal weight. A tenant is eligible only when its FIFO
    /// has a head and its fixed slot cap can absorb one more query; this is the
    /// whole tenant-fairness rule, with no contention-dependent ceiling.
    fn next_eligible(&self) -> Option<usize> {
        if self.tenants.is_empty() {
            return None;
        }
        (0..self.tenants.len()).find_map(|step| {
            let index = (self.cursor + step) % self.tenants.len();
            let (_, queue) = &self.tenants[index];
            (!queue.waiters.is_empty() && queue.active < self.tenant_slot_limit).then_some(index)
        })
    }

    /// Returns the monotonic waiter identity at one tenant's FIFO head.
    fn head_waiter_id(&self, index: usize) -> u64 {
        self.tenants[index]
            .1
            .waiters
            .front()
            .map_or(u64::MAX, |waiter| waiter.id)
    }

    /// Drops every FIFO head whose absolute deadline already passed.
    ///
    /// Returns the number removed so the caller can decrement the shared queued
    /// counter once. Only heads are examined, which keeps one call proportional
    /// to the tenants it actually clears rather than to the whole queue; an
    /// entry behind a live head keeps its place until that head leaves. The
    /// grant loop therefore calls this before every grant decision, so an
    /// expired entry exposed by a prior pop is removed on the next iteration
    /// instead of being granted.
    fn prune_expired(&mut self, now: Instant) -> u32 {
        let mut removed = 0;
        for (_, queue) in &mut self.tenants {
            while queue
                .waiters
                .front()
                .is_some_and(|waiter| waiter.deadline <= now)
            {
                queue.waiters.pop_front();
                removed += 1;
            }
        }
        removed
    }
}

/// Complete mutable admission state protected by one synchronous mutex.
struct AdmissionState {
    /// Interactive tenant ring.
    interactive: ClassState,
    /// Analytical tenant ring.
    analytical: ClassState,
    /// Maximum number of queued waiters.
    queue_capacity: u32,
    /// Current queued waiter count.
    queued: u32,
    /// Refresh generation applied to future grants.
    generation: u64,
    /// Whether new admissions are closed.
    closed: bool,
    /// Whether a live Oracle membership exists for new admissions.
    membership_available: bool,
    /// Number of leader-local queries whose tenant charge is still held.
    active_queries: u64,
}

impl AdmissionState {
    /// Builds the mutex-owned queue state from one pod-local configuration.
    ///
    /// Interactive may borrow the whole local total, so its tenant cap is
    /// clamped to that total; Analytical is clamped to its own maximum. The
    /// slot limits themselves are enforced by the governor, not here.
    fn new(config: OracleAdmissionConfig, membership_available: bool) -> Self {
        let total_slot_units = config
            .interactive_slots
            .saturating_add(config.analytical_slots);
        Self {
            interactive: ClassState::new(total_slot_units, config.tenant_interactive_slots),
            analytical: ClassState::new(config.analytical_slots, config.tenant_analytical_slots),
            queue_capacity: config.queue_capacity.max(1),
            queued: 0,
            generation: 0,
            closed: false,
            membership_available,
            active_queries: 0,
        }
    }

    /// Returns the mutable class state charged by one admission class.
    fn class_mut(&mut self, kind: QueryClass) -> &mut ClassState {
        match kind {
            QueryClass::Interactive => &mut self.interactive,
            QueryClass::Analytical => &mut self.analytical,
        }
    }

    /// Closes the queue and drops every waiter's grant channel.
    ///
    /// A dropped channel is what a waiting future observes as refusal, so this
    /// needs no per-waiter wake.
    fn close_queue(&mut self) {
        self.closed = true;
        for (_, tenant) in &mut self.interactive.tenants {
            tenant.waiters.clear();
        }
        for (_, tenant) in &mut self.analytical.tenants {
            tenant.waiters.clear();
        }
        self.queued = 0;
    }
}

/// Shared admission owner state used by guards and waiter futures.
pub(super) struct AdmissionShared {
    /// Synchronous grant/release state lock.
    state: Mutex<AdmissionState>,
    /// Wakeup channel for release and refresh transitions.
    notify: tokio::sync::Notify,
    /// Root cancellation shared with queued waiters.
    root_cancel: CancellationToken,
    /// Absolute queue wait cap.
    max_queue_wait: Duration,
    /// Monotonic waiter identity source.
    next_waiter: AtomicU64,
    /// Narrow Oracle capability that grants complete query envelopes.
    resources: crate::resources::OracleResources,
}

impl AdmissionShared {
    /// Re-runs the grant pass under the admission lock and notifies winners.
    ///
    /// The single capacity waker calls this once per governor capacity change,
    /// whichever pod-local owner — leader or remote follower — returned slots.
    /// Tenant FIFO order and the rotation cursor are untouched: this is the
    /// same pass an enqueue runs, not a second admission path.
    fn regrant(self: &Arc<Self>) {
        let notifications = self
            .state
            .lock()
            .map_or_else(|_| Vec::new(), |mut state| grant_waiters(self, &mut state));
        notify_grants(notifications);
    }

    /// Wakes queued admission once for every governor capacity change.
    ///
    /// This is the queue's only capacity wake. It holds the owner weakly and
    /// stops on admission close, so it never keeps a dropped owner alive. A
    /// poisoned governor can grant nothing again, so the queue is closed and
    /// every waiter is refused rather than left to its deadline. `epoch` is
    /// read before the task is spawned, so a release that lands before the
    /// task's first poll is still observed as a change.
    async fn wake_on_capacity(
        shared: std::sync::Weak<Self>,
        resources: crate::resources::OracleResources,
        mut epoch: u64,
        stop: CancellationToken,
    ) {
        loop {
            let changed = tokio::select! {
                () = stop.cancelled() => return,
                changed = resources.wait_for_capacity_change(epoch) => changed,
            };
            let Some(owner) = shared.upgrade() else {
                return;
            };
            match changed {
                Ok(next) => {
                    epoch = next;
                    owner.regrant();
                    resources.publish_settlement();
                }
                Err(error) => {
                    tracing::error!(%error, "Oracle admission closed its queue on a poisoned governor");
                    if let Ok(mut state) = owner.state.lock() {
                        state.close_queue();
                    }
                    owner.notify.notify_waiters();
                    return;
                }
            }
        }
    }
}

/// One leader-local query's tenant fairness charge.
///
/// Attached to the query's [`crate::resources::OracleQueryResources`] at grant
/// time, so it is returned by that owner's final release — after its slot
/// units and before the governor's capacity wake — wherever the owner has
/// moved, including into an Analytical graph. It is the only thing admission
/// charges a running query; slot capacity stays with the governor.
struct TenantCharge {
    /// Admission owner whose tenant ring holds the charge.
    shared: Arc<AdmissionShared>,
    /// Class whose tenant ring is charged.
    class: QueryClass,
    /// Tenant charged by the grant.
    tenant: DataTenantId,
}

impl Drop for TenantCharge {
    /// Returns the tenant count and the active-query count exactly once.
    ///
    /// Runs no grant pass: the governor's capacity wake that follows this drop
    /// is the one reconsideration. An underflow is accounting corruption and
    /// is logged rather than panicking inside a drop.
    fn drop(&mut self) {
        let Ok(mut state) = self.shared.state.lock() else {
            tracing::error!("Oracle admission state lock poisoned during tenant release");
            return;
        };
        let class = state.class_mut(self.class);
        if let Some((_, queue)) = class.tenants.iter_mut().find(|(id, _)| *id == self.tenant) {
            if let Some(active) = queue.active.checked_sub(1) {
                queue.active = active;
            } else {
                tracing::error!("Oracle admission tenant release underflow");
            }
        }
        if let Some(active) = state.active_queries.checked_sub(1) {
            state.active_queries = active;
        } else {
            tracing::error!("Oracle admission active-query release underflow");
        }
        drop(state);
        self.shared.notify.notify_waiters();
    }
}

/// Immutable caller-owned inputs needed to prepare one local admission.
pub(crate) struct PreparedAdmission {
    /// Authenticated tenant identity charged by the local scheduler.
    pub(crate) tenant: DataTenantId,
    /// Closed query class selected by the planner.
    pub(crate) query_class: QueryClass,
    /// Target partitions the query's retained plan was built with; the grant
    /// shapes every session of the query with exactly this count.
    pub(crate) target_partitions: usize,
    /// Absolute query deadline.
    pub(crate) deadline: Instant,
    /// Caller/request cancellation authority.
    pub(crate) cancellation: CancellationToken,
}

/// Outcome of attempting an uncontended single-lock admission grant before
/// falling back to the bounded waiter queue.
enum ImmediateOrQueued {
    /// Capacity was immediately available with an empty queue; the caller owns
    /// the granted resources without waiting or re-locking admission state.
    Granted(crate::resources::OracleQueryResources),
    /// The request was enqueued and must await its grant notification.
    Queued(PreparedWaiter),
}

/// Queued waiter state transferred from enqueueing into the async grant wait.
struct PreparedWaiter {
    /// Class charged by the eventual grant and cancellation cleanup.
    query_class: QueryClass,
    /// Tenant removed from the queue when cancellation wins.
    tenant: DataTenantId,
    /// Monotonic queue identity used by cancellation cleanup.
    waiter_id: u64,
    /// Fixed absolute deadline selected before queue insertion.
    wait_deadline: Instant,
    /// One-shot grant notification owned by the waiting future.
    receiver: tokio::sync::oneshot::Receiver<crate::resources::OracleQueryResources>,
}

/// Owns one queued place until the waiting future takes its grant.
///
/// Dropping the guard while armed removes the waiter from its tenant FIFO and
/// returns any grant already sent to it. This is what makes a dropped request
/// future — an HTTP client that disconnected while queued — release its place
/// immediately instead of holding it until its deadline or its turn.
struct QueuedWaiter<'a> {
    /// Admission owner whose queue holds the place.
    admission: &'a OracleAdmission,
    /// Queue identity and grant channel of the place.
    waiter: PreparedWaiter,
    /// False once the grant was received and ownership moved to the caller.
    armed: bool,
}

impl Drop for QueuedWaiter<'_> {
    /// Removes the unclaimed place and rolls back a grant that raced the exit.
    fn drop(&mut self) {
        if self.armed {
            self.admission.rollback_waiter(
                self.waiter.query_class,
                self.waiter.tenant,
                self.waiter.waiter_id,
                &mut self.waiter.receiver,
            );
        }
    }
}

/// Admission owner for bounded local capacity and refreshed membership state.
pub struct OracleAdmission {
    /// Local role identity and fence used for peer dispatch authorization.
    pub(super) local_role: RegisteredRole,
    /// Mutex-owned class, tenant, queue, and byte accounting state.
    shared: Arc<AdmissionShared>,
}

/// Leader identity attached to a query while it dispatches peer work.
#[derive(Debug, Clone, Copy)]
pub(super) struct AdmittedLeader {
    /// Physical node identity selected for the query.
    pub(super) node_id: NodeId,
    /// Membership fence observed when admission was granted.
    pub(super) fencing_token: u64,
}

#[cfg(feature = "test-support")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueryResourceSnapshot {
    /// Local running slot units retained by this query.
    pub admission_slots: u64,
    /// Query-owned memory bytes retained after live-tail drain.
    ///
    /// The drain moves the tail into this query's own admitted pool, so the
    /// figure is read from that pool rather than from a separate tally: a
    /// second counter could only report zero for a query that is demonstrably
    /// holding bytes.
    pub memory_bytes: u64,
    /// Local peer-worker slot units retained by this query.
    pub peer_slots: u64,
    /// Memory ceiling admission issued this exact query.
    ///
    /// Fixed at admission and never renegotiated, so it is the bound every
    /// other reservation figure here is meaningful against.
    pub granted_memory_bytes: u64,
    /// Bytes this query's own `DataFusion` pool currently holds.
    pub pool_current_bytes: u64,
    /// Largest reservation this query's own pool has ever held.
    pub pool_peak_bytes: u64,
}

#[cfg(feature = "test-support")]
#[derive(Debug)]
pub struct QueryResourceProbe {
    /// Existing Oracle query identity naming this observation.
    query_id: QueryId,
    /// Latest exact resource ownership and notification channel.
    snapshot: tokio::sync::watch::Sender<QueryResourceSnapshot>,
    /// This query's own admitted pool, read live rather than sampled on release.
    pool: Option<Arc<dyn datafusion::execution::memory_pool::MemoryPool>>,
    /// Peak counter the admitted pool writes after each successful growth.
    memory_peak_bytes: Option<Arc<std::sync::atomic::AtomicUsize>>,
    /// Park this query claimed at admission, taken once by its frame loop.
    park: std::sync::Mutex<Option<Arc<crate::resources::OracleQueryPark>>>,
    /// Ceiling admission granted this query's own pool.
    granted_memory_bytes: usize,
}

#[cfg(feature = "test-support")]
impl QueryResourceProbe {
    /// Creates the probe at admission, while the guard still holds its resources.
    ///
    /// Created before any Analytical transfer so the probe names the query's
    /// own pool and peak counter for its whole life. `resources` is absent
    /// only for a synthetic guard that never held an admitted envelope, and
    /// the grant, current, and peak observations are then all zero.
    #[must_use]
    fn new(query_id: QueryId, resources: Option<&crate::resources::OracleQueryResources>) -> Self {
        let slot_units = u64::from(resources.is_some());
        let (snapshot, _) = tokio::sync::watch::channel(QueryResourceSnapshot {
            admission_slots: slot_units,
            memory_bytes: 0,
            peer_slots: slot_units,
            granted_memory_bytes: resources.map_or(0, |resources| {
                u64::try_from(resources.execution().granted_memory_bytes()).unwrap_or(u64::MAX)
            }),
            pool_current_bytes: 0,
            pool_peak_bytes: 0,
        });
        Self {
            query_id,
            snapshot,
            pool: resources.map(|resources| Arc::clone(resources.execution().memory_pool())),
            memory_peak_bytes: resources
                .map(crate::resources::OracleQueryResources::memory_peak_bytes),
            park: std::sync::Mutex::new(resources.and_then(|resources| resources.park.clone())),
            granted_memory_bytes: resources
                .map_or(0, |resources| resources.execution().granted_memory_bytes()),
        }
    }

    /// Parks after this query's first batch frame when a journey armed a park.
    ///
    /// Takes the park once, so only the first batch parks. When the journey
    /// resolves it to exhaust, this grows a fresh consumer on the query's own
    /// admitted pool by one byte past its grant and returns the pool's real
    /// refusal, which the frame loop then settles exactly as a refused
    /// `DataFusion` allocation. Returns `None` when no park was armed or the
    /// journey resumed the query.
    pub(super) async fn park_after_rows(&self) -> Option<datafusion::error::DataFusionError> {
        let park = self.park.lock().ok()?.take()?;
        if !park.park().await {
            return None;
        }
        let pool = self.pool.as_ref()?;
        datafusion::execution::memory_pool::MemoryConsumer::new("oracle-test-exhaustion")
            .register(pool)
            .try_grow(self.granted_memory_bytes.saturating_add(1))
            .err()
    }
    /// Returns the existing Oracle query identity.
    #[must_use]
    pub fn query_id(&self) -> QueryId {
        self.query_id
    }
    /// Returns current exact ownership for this query only.
    ///
    /// Pool current and peak are read from the live owners rather than from the
    /// watch channel, so an observation taken while the query is still running
    /// reports what it holds now rather than what it held at admission.
    #[must_use]
    pub fn snapshot(&self) -> QueryResourceSnapshot {
        let mut snapshot = *self.snapshot.borrow();
        snapshot.pool_current_bytes = self
            .pool
            .as_ref()
            .map_or(0, |pool| u64::try_from(pool.reserved()).unwrap_or(u64::MAX));
        // Released ownership is reported by the watch channel; a live query's
        // held bytes are whatever its own pool holds right now.
        if snapshot.admission_slots > 0 {
            snapshot.memory_bytes = snapshot.pool_current_bytes;
        }
        snapshot.pool_peak_bytes = self.memory_peak_bytes.as_ref().map_or(0, |peak| {
            u64::try_from(peak.load(Ordering::Acquire)).unwrap_or(u64::MAX)
        });
        snapshot
    }
    /// Subscribes to ownership transitions.
    #[must_use]
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<QueryResourceSnapshot> {
        self.snapshot.subscribe()
    }
    fn release_local(&self) {
        self.snapshot.send_modify(|snapshot| {
            snapshot.admission_slots = 0;
            snapshot.memory_bytes = 0;
            snapshot.peer_slots = 0;
        });
    }
}

impl std::fmt::Debug for OracleAdmission {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OracleAdmission")
            .finish_non_exhaustive()
    }
}

impl OracleAdmission {
    /// Creates a process-local owner and starts its single capacity waker.
    ///
    /// The waker is the queue's only reaction to returned capacity; it runs
    /// until [`Self::close`] and holds the owner weakly.
    ///
    /// # Errors
    /// Returns [`BifrostError::Internal`] when called outside a Tokio runtime.
    pub(super) fn with_config(
        local_role: RegisteredRole,
        membership_available: bool,
        config: OracleAdmissionConfig,
        resources: crate::resources::OracleResources,
    ) -> Result<Self, BifrostError> {
        let runtime =
            tokio::runtime::Handle::try_current().map_err(|_| BifrostError::Internal {
                detail: "Oracle admission requires an active Tokio runtime".to_owned(),
            })?;
        let root_cancel = CancellationToken::new();
        // Admission and the governor must agree on one class split. Installing
        // it here makes that true by construction: the ledger that both leader
        // admission and follower acquisition charge is bounded by exactly the
        // capacity this owner schedules against. The install is idempotent, so
        // boot's earlier install of the same values wins unchanged.
        resources.install_class_split(crate::resources::OracleClassSplit {
            interactive_floor_units: config.interactive_slots,
            analytical_max_units: config.analytical_slots,
        });
        let state = AdmissionState::new(config, membership_available);
        let shared = Arc::new(AdmissionShared {
            state: Mutex::new(state),
            notify: tokio::sync::Notify::new(),
            root_cancel,
            max_queue_wait: config.max_queue_wait,
            next_waiter: AtomicU64::new(1),
            resources,
        });
        runtime.spawn(AdmissionShared::wake_on_capacity(
            Arc::downgrade(&shared),
            shared.resources.clone(),
            shared.resources.capacity_epoch(),
            shared.root_cancel.clone(),
        ));
        Ok(Self { local_role, shared })
    }

    /// Starts the lifecycle task without reconstructing query state.
    ///
    /// # Errors
    /// Returns an internal error when called outside a Tokio runtime.
    pub(super) fn start_maintenance(
        shutdown: CancellationToken,
        ready: Arc<AtomicBool>,
    ) -> Result<(JoinHandle<()>, StartupResultReceiver), BifrostError> {
        let runtime =
            tokio::runtime::Handle::try_current().map_err(|_| BifrostError::Internal {
                detail: "Oracle construction requires an active Tokio runtime".to_owned(),
            })?;
        let (startup_tx, startup_rx) = tokio::sync::oneshot::channel();
        ready.store(true, Ordering::Release);
        let task = runtime.spawn(async move {
            let _ = startup_tx.send(Ok(()));
            shutdown.cancelled().await;
            ready.store(false, Ordering::Release);
        });
        Ok((task, startup_rx))
    }

    /// Returns the most target partitions a query with `local_ratio` plans
    /// with.
    ///
    /// Derived from this pod's effective CPU and the pinned locality before
    /// admission; planning narrows it to what the query scans and admits the
    /// narrowed count, so the retained physical root is planned exactly once.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryAdmissionRejected`] when the locality is
    /// outside `[0, 1]` or the pod's CPU count cannot be represented.
    pub(super) fn session_partitions(&self, local_ratio: f64) -> Result<usize, BifrostError> {
        self.partitioning()
            .target_partitions(local_ratio)
            .map_err(|_| BifrostError::QueryAdmissionRejected)
    }

    /// Returns this pod's Oracle partition sizing, which caps a query by
    /// [`Self::session_partitions`] and narrows it to the bytes it scans.
    #[must_use]
    pub(super) fn partitioning(&self) -> crate::resources::partitioning::OraclePartitioning {
        self.shared.resources.oracle_partitioning()
    }

    /// Reports whether a live Oracle role and local class capacity are available.
    #[must_use]
    pub fn is_available(&self) -> bool {
        self.shared.resources.class_split().total_units() > 0
            && self
                .shared
                .state
                .lock()
                .is_ok_and(|state| state.membership_available && !state.closed)
    }

    /// Applies a membership/config generation to future grants without revoking guards.
    pub(crate) fn refresh(&self, membership: &crate::cluster::ClusterSnapshot) {
        let notifications = if let Ok(mut state) = self.shared.state.lock() {
            state.membership_available = !membership.live_oracles().is_empty();
            state.generation = state.generation.wrapping_add(1);
            grant_waiters(&self.shared, &mut state)
        } else {
            Vec::new()
        };
        notify_grants(notifications);
        self.shared.notify.notify_waiters();
    }

    /// Closes future admissions, refuses queued waiters, and stops the waker.
    pub(crate) fn close(&self) {
        if let Ok(mut state) = self.shared.state.lock() {
            state.close_queue();
        }
        self.shared.root_cancel.cancel();
        self.shared.notify.notify_waiters();
    }

    /// Closes admission, cancels queued work, and waits until no query holds
    /// capacity or `deadline` passes.
    ///
    /// Reports nothing: the owner settles the rest of its shutdown first and
    /// then reads [`Self::shutdown_report`], so released state is never
    /// reported as residual. Each pass subscribes to the release wake before
    /// reading the active count, so a final release between the read and the
    /// wait still wakes it.
    pub(crate) async fn shutdown(&self, deadline: Instant) {
        self.close();
        loop {
            let notified = self.shared.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let done = self
                .shared
                .state
                .lock()
                .map_or(true, |state| state.active_queries == 0);
            if done || Instant::now() >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let _ = tokio::time::timeout(remaining, notified).await;
        }
    }

    /// Captures the residual admission, shared-memory, and peer state a
    /// bounded shutdown leaves behind.
    ///
    /// # Panics
    ///
    /// Panics when the admission state lock is poisoned.
    pub(crate) fn shutdown_report(&self) -> OracleShutdownReport {
        let state = self
            .shared
            .state
            .lock()
            .expect("Oracle admission state invariant");
        OracleShutdownReport {
            active_queries: state.active_queries,
            queued_queries: u64::from(state.queued),
            reserved_memory_bytes: self
                .shared
                .resources
                .settlement()
                .ok()
                .and_then(|sample| u64::try_from(sample.retained_bytes()).ok())
                .unwrap_or(u64::MAX),
            peer_running: self.shared.resources.live_slot_units(),
        }
    }

    /// Captures current local admission and peer reservations without waiting.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn runtime_inspection(&self) -> OracleRuntimeInspection {
        let state = self
            .shared
            .state
            .lock()
            .expect("Oracle admission state invariant");
        OracleRuntimeInspection {
            active_queries: state.active_queries,
            queued_queries: u64::from(state.queued),
            reserved_memory_bytes: u64::try_from(self.shared.resources.shared_memory_reserved())
                .unwrap_or(u64::MAX),
            peer_running: self.shared.resources.live_slot_units(),
            held_grants: 0,
        }
    }

    /// Waits in the tenant-fair queue for one governor slot grant.
    ///
    /// # Errors
    /// Returns [`BifrostError::QueryQueueFull`] when every waiting place is
    /// taken, admission rejection when closed or cancelled, and
    /// [`BifrostError::QueryTimeout`] when the absolute wait deadline expires
    /// before a grant.
    #[cfg(test)]
    #[tracing::instrument(name = "bifrost.oracle.admission", skip_all)]
    pub(super) async fn admit(
        self: &Arc<Self>,
        request: PreparedAdmission,
    ) -> Result<AdmittedQueryGuard, BifrostError> {
        self.admit_with_attempt_id(request, None).await
    }

    /// Acquires admission while preserving an ingress-fixed participant-cut identity.
    ///
    /// # Errors
    /// Returns the same refusals as the common admission path.
    pub(super) async fn admit_for_attempt(
        self: &Arc<Self>,
        request: PreparedAdmission,
        attempt_id: QueryId,
    ) -> Result<AdmittedQueryGuard, BifrostError> {
        self.admit_with_attempt_id(request, Some(attempt_id)).await
    }

    /// Applies the common bounded admission path with an optional fixed identity.
    ///
    /// # Errors
    /// Returns the enqueue refusal, the waiting refusal or timeout, or
    /// [`BifrostError::OracleRoleUnavailable`] when the role was fenced out
    /// after the grant.
    async fn admit_with_attempt_id(
        self: &Arc<Self>,
        request: PreparedAdmission,
        attempt_id: Option<QueryId>,
    ) -> Result<AdmittedQueryGuard, BifrostError> {
        let PreparedAdmission {
            tenant,
            query_class,
            target_partitions,
            deadline,
            cancellation,
        } = request;
        let enqueue = Instant::now();
        let wait_deadline = deadline.min(enqueue + self.max_queue_wait());
        let waiter = match self.try_grant_immediate_or_enqueue(
            tenant,
            query_class,
            target_partitions,
            wait_deadline,
            &cancellation,
        )? {
            ImmediateOrQueued::Granted(resources) => {
                OracleTelemetry::record_admission(
                    query_class,
                    OracleAdmissionOutcome::Admitted,
                    OracleAdmissionReason::ClassCapacity,
                );
                return Ok(self.assemble_admitted_guard(
                    tenant,
                    resources,
                    cancellation,
                    attempt_id,
                ));
            }
            ImmediateOrQueued::Queued(waiter) => waiter,
        };
        let waiter_telemetry = OracleTelemetry::start_admission_waiter(query_class);
        let resources = self
            .wait_for_grant(waiter, cancellation.clone(), query_class)
            .await?;
        OracleTelemetry::record_admission(
            query_class,
            OracleAdmissionOutcome::Admitted,
            OracleAdmissionReason::ClassCapacity,
        );
        let mut waiter_telemetry = waiter_telemetry;
        waiter_telemetry.finish();
        self.build_admitted_guard(tenant, resources, cancellation, attempt_id)
    }

    /// Attempts an uncontended single-lock grant when the waiter queue is
    /// empty and capacity is immediately available; otherwise enqueues a
    /// waiter and runs one grant pass.
    ///
    /// Preserves the exact admission checks, capacity/fairness accounting, and
    /// queue-full refusal of the queued path while avoiding `oneshot`
    /// allocation, `VecDeque` traffic, timer-wheel registration, and a second
    /// state lock on uncontended requests.
    ///
    /// # Errors
    /// Returns an internal error when the admission state lock is poisoned,
    /// [`BifrostError::OracleRoleUnavailable`] without live membership,
    /// query-admission rejection when the class is disabled or admission is
    /// closed, [`BifrostError::QueryTimeout`] when `wait_deadline` has already
    /// elapsed by the time the state lock is acquired, and
    /// [`BifrostError::QueryQueueFull`] when every waiting place is taken.
    fn try_grant_immediate_or_enqueue(
        &self,
        tenant: DataTenantId,
        query_class: QueryClass,
        target_partitions: usize,
        wait_deadline: Instant,
        cancellation: &CancellationToken,
    ) -> Result<ImmediateOrQueued, BifrostError> {
        let mut state = self
            .shared
            .state
            .lock()
            .map_err(|_| BifrostError::Internal {
                detail: "Oracle admission state lock poisoned".to_owned(),
            })?;
        if !state.membership_available {
            OracleTelemetry::record_admission(
                query_class,
                OracleAdmissionOutcome::Rejected,
                OracleAdmissionReason::Membership,
            );
            tracing::warn!(
                ?query_class,
                "Oracle admission refused: this node holds no live Oracle membership"
            );
            return Err(BifrostError::OracleRoleUnavailable);
        }
        // A class that cannot seat one query is not a queue that is
        // momentarily full; it is a class this pod does not offer. Rejecting
        // here keeps a caller from waiting out its whole deadline, and keeps
        // a query view and every peer contact off the path.
        if query_class == QueryClass::Analytical
            && !self.shared.resources.class_split().admits_analytical()
        {
            OracleTelemetry::record_admission(
                query_class,
                OracleAdmissionOutcome::Rejected,
                OracleAdmissionReason::ClassCapacity,
            );
            return Err(BifrostError::QueryAdmissionRejected);
        }
        if state.closed {
            OracleTelemetry::record_admission(
                query_class,
                OracleAdmissionOutcome::Rejected,
                OracleAdmissionReason::Shutdown,
            );
            return Err(BifrostError::QueryAdmissionRejected);
        }
        let now = Instant::now();
        if now >= wait_deadline {
            OracleTelemetry::record_admission(
                query_class,
                OracleAdmissionOutcome::Rejected,
                OracleAdmissionReason::QueueDeadline,
            );
            return Err(BifrostError::QueryTimeout);
        }
        if state.queued == 0
            && !cancellation.is_cancelled()
            && !self.shared.root_cancel.is_cancelled()
        {
            let class = state.class_mut(query_class);
            let index = class.tenant_index(tenant);
            if class.tenants[index].1.active < class.tenant_slot_limit
                && let Ok(resources) =
                    acquire_waiter_resources(&self.shared, query_class, target_partitions)
            {
                let resources =
                    charge_tenant(&self.shared, &mut state, query_class, index, resources);
                let class = state.class_mut(query_class);
                class.cursor = (index + 1) % class.tenants.len();
                return Ok(ImmediateOrQueued::Granted(resources));
            }
        }
        if state.queued >= state.queue_capacity {
            OracleTelemetry::record_admission(
                query_class,
                OracleAdmissionOutcome::Rejected,
                OracleAdmissionReason::QueueFull,
            );
            tracing::warn!(
                reason = "queue_full",
                queued = state.queued,
                capacity = state.queue_capacity,
                "Oracle refused a query because every waiting place is taken"
            );
            return Err(BifrostError::QueryQueueFull);
        }
        let (tx, receiver) = tokio::sync::oneshot::channel();
        let waiter_id = self.shared.next_waiter.fetch_add(1, Ordering::Relaxed);
        let class = state.class_mut(query_class);
        let index = class.tenant_index(tenant);
        class.tenants[index].1.waiters.push_back(Waiter {
            id: waiter_id,
            deadline: wait_deadline,
            target_partitions,
            tx,
        });
        state.queued += 1;
        let notifications = grant_waiters(&self.shared, &mut state);
        drop(state);
        notify_grants(notifications);
        Ok(ImmediateOrQueued::Queued(PreparedWaiter {
            query_class,
            tenant,
            waiter_id,
            wait_deadline,
            receiver,
        }))
    }

    /// Waits for a grant while preserving absolute deadlines and rollback.
    ///
    /// The queued place is owned by a [`QueuedWaiter`] guard, so every exit
    /// that does not take the grant — deadline, cancellation, shutdown, or the
    /// caller dropping this future when its client disconnects — removes the
    /// waiter and returns any grant that raced the exit. Returned capacity is
    /// not watched here: the owner's single capacity waker runs the grant pass
    /// and this future only receives its outcome.
    ///
    /// # Errors
    /// Returns [`BifrostError::QueryTimeout`] when the earlier of the queue
    /// limit and the total deadline passes, and query-admission rejection when
    /// the grant channel closes or either cancellation token wins the race.
    async fn wait_for_grant(
        &self,
        waiter: PreparedWaiter,
        cancellation: CancellationToken,
        query_class: QueryClass,
    ) -> Result<crate::resources::OracleQueryResources, BifrostError> {
        let wait_deadline = waiter.wait_deadline;
        let mut queued = QueuedWaiter {
            admission: self,
            waiter,
            armed: true,
        };
        let (reason, error) = tokio::select! {
            grant = &mut queued.waiter.receiver => {
                queued.armed = false;
                return grant.map_err(|_| BifrostError::QueryAdmissionRejected);
            }
            () = tokio::time::sleep_until(tokio::time::Instant::from_std(wait_deadline)) => {
                // The earlier of the queue limit and the total deadline has
                // passed: a timeout, not a capacity refusal to retry.
                (OracleAdmissionReason::QueueDeadline, BifrostError::QueryTimeout)
            }
            () = cancellation.cancelled() => {
                (OracleAdmissionReason::Shutdown, BifrostError::QueryAdmissionRejected)
            }
            () = self.shared.root_cancel.cancelled() => {
                (OracleAdmissionReason::Shutdown, BifrostError::QueryAdmissionRejected)
            }
        };
        drop(queued);
        OracleTelemetry::record_admission(query_class, OracleAdmissionOutcome::Rejected, reason);
        Err(error)
    }

    /// Removes a canceled waiter and releases any raced grant.
    ///
    /// A raced grant is simply dropped: its resources carry the tenant charge,
    /// so the drop returns the slot and the charge and wakes the queue.
    fn rollback_waiter(
        &self,
        query_class: QueryClass,
        tenant: DataTenantId,
        waiter_id: u64,
        receiver: &mut tokio::sync::oneshot::Receiver<crate::resources::OracleQueryResources>,
    ) {
        self.cancel_waiter(query_class, tenant, waiter_id);
        drop(receiver.try_recv());
    }

    /// Converts one granted resource owner into the stream-owned lifecycle guard.
    ///
    /// # Errors
    /// Returns [`BifrostError::OracleRoleUnavailable`] when this role was fenced
    /// out after local admission; the resources are released on that path.
    fn build_admitted_guard(
        &self,
        tenant: DataTenantId,
        resources: crate::resources::OracleQueryResources,
        cancellation: CancellationToken,
        attempt_id: Option<QueryId>,
    ) -> Result<AdmittedQueryGuard, BifrostError> {
        let membership_available = self
            .shared
            .state
            .lock()
            .is_ok_and(|state| state.membership_available);
        if !membership_available {
            drop(resources);
            return Err(BifrostError::OracleRoleUnavailable);
        }
        Ok(self.assemble_admitted_guard(tenant, resources, cancellation, attempt_id))
    }

    /// Assembles the stream-owned lifecycle guard after live Oracle membership
    /// has already been verified under the admission state lock.
    fn assemble_admitted_guard(
        &self,
        tenant: DataTenantId,
        resources: crate::resources::OracleQueryResources,
        cancellation: CancellationToken,
        attempt_id: Option<QueryId>,
    ) -> AdmittedQueryGuard {
        let local_node = self.local_role.key.node_id;
        let query_id = attempt_id.unwrap_or_else(|| QueryId::new(uuid::Uuid::now_v7()));
        AdmittedQueryGuard {
            analytical: None,
            query_id,
            tenant,
            leader: AdmittedLeader {
                node_id: local_node,
                fencing_token: self.local_role.fencing_token,
            },
            physical_projections: Vec::new(),
            #[cfg(feature = "test-support")]
            resource_probe: Some(Arc::new(QueryResourceProbe::new(
                query_id,
                Some(&resources),
            ))),
            resources: Some(resources),
            live_reservations: Vec::new(),
            executed: None,
            cancellation: self.shared.root_cancel.child_token(),
            request_cancellation: cancellation,
        }
    }

    /// Returns the immutable absolute queue wait cap.
    fn max_queue_wait(&self) -> Duration {
        self.shared.max_queue_wait
    }

    /// Removes one canceled waiter from its tenant FIFO.
    ///
    /// Runs no grant pass: a departing waiter frees a queue place, not
    /// execution capacity.
    fn cancel_waiter(&self, query_class: QueryClass, tenant: DataTenantId, waiter_id: u64) {
        if let Ok(mut state) = self.shared.state.lock() {
            let class = state.class_mut(query_class);
            if let Some((_, queue)) = class.tenants.iter_mut().find(|(id, _)| *id == tenant)
                && let Some(index) = queue
                    .waiters
                    .iter()
                    .position(|waiter| waiter.id == waiter_id)
            {
                queue.waiters.remove(index);
                state.queued = state.queued.saturating_sub(1);
            }
        }
    }
}

/// Grants queued waiters under the pod-local fairness rules while state is held.
///
/// One grant is decided per iteration so tenant rotation and the class
/// comparison stay honest as capacity changes underneath them:
///
/// 1. every FIFO head whose absolute deadline passed is dropped, because a dead
///    head must never block a live tenant behind it and an expired entry must
///    never be granted; this runs on each iteration against a freshly read
///    instant, so both an entry uncovered by a prior grant and an entry that
///    expired while an earlier grant in the same pass was decided are checked;
/// 2. the older of the two eligible class heads is offered first, compared by
///    the monotonic waiter identity, so neither a continuously ready class
///    starves the other nor an idle Analytical queue strands capacity;
/// 3. the pod governor decides whether that class can run. It alone enforces
///    the Interactive floor, Interactive borrowing, and the Analytical maximum
///    for leaders and remote followers alike.
///
/// A class the governor refuses is not retried in this pass: the refusal is a
/// shared-ledger condition, not a queue-order condition, and the next capacity
/// wake re-runs the pass.
fn grant_waiters(
    shared: &Arc<AdmissionShared>,
    state: &mut AdmissionState,
) -> Vec<GrantNotification> {
    grant_waiters_with_clock(shared, state, Instant::now)
}

/// Runs one grant pass, reading the decision clock through `now`.
///
/// This is the whole body of [`grant_waiters`]; the only reason it is separate
/// is that `now` must be a real source rather than a single captured instant,
/// so a test can script a clock that advances between two decisions in one
/// pass. Production always passes [`Instant::now`], and nothing else about the
/// pass changes.
fn grant_waiters_with_clock(
    shared: &Arc<AdmissionShared>,
    state: &mut AdmissionState,
    mut now: impl FnMut() -> Instant,
) -> Vec<GrantNotification> {
    let _ = state.generation;
    let mut notifications = Vec::new();
    let mut refused = [false; 2];
    loop {
        // Deadline eligibility is re-established before every grant decision,
        // not once per pass, and against current monotonic time rather than the
        // instant the pass began. A request's absolute deadline is
        // `min(caller deadline, enqueue + max_queue_wait)`, so deadlines are
        // neither monotonic inside one tenant FIFO nor guaranteed to outlive the
        // grants decided ahead of them: popping a live head can expose an entry
        // that already expired, and an entry can expire while an earlier grant
        // in this same pass is being decided. Re-reading the clock and pruning
        // here removes both before they can be selected, acquire slot
        // ownership, or be notified.
        let now = now();
        let expired = state.interactive.prune_expired(now) + state.analytical.prune_expired(now);
        state.queued = state.queued.saturating_sub(expired);
        let interactive = (!refused[0])
            .then(|| state.interactive.next_eligible())
            .flatten();
        let analytical = (!refused[1])
            .then(|| state.analytical.next_eligible())
            .flatten();
        let (kind, index) = match (interactive, analytical) {
            (Some(index), Some(other)) => {
                if state.interactive.head_waiter_id(index) <= state.analytical.head_waiter_id(other)
                {
                    (QueryClass::Interactive, index)
                } else {
                    (QueryClass::Analytical, other)
                }
            }
            (Some(index), None) => (QueryClass::Interactive, index),
            (None, Some(index)) => (QueryClass::Analytical, index),
            (None, None) => break,
        };
        let target_partitions = state.class_mut(kind).tenants[index]
            .1
            .waiters
            .front()
            .expect("an eligible tenant has a FIFO head")
            .target_partitions;
        let Ok(resources) = acquire_waiter_resources(shared, kind, target_partitions) else {
            refused[usize::from(kind == QueryClass::Analytical)] = true;
            continue;
        };
        let waiter = state.class_mut(kind).tenants[index]
            .1
            .waiters
            .pop_front()
            .expect("an eligible tenant has a FIFO head");
        state.queued = state.queued.saturating_sub(1);
        let resources = charge_tenant(shared, state, kind, index, resources);
        let class = state.class_mut(kind);
        // Advance past the tenant that just took a grant, never past the whole
        // ring, so the next grant goes to the following eligible tenant.
        class.cursor = (index + 1) % class.tenants.len();
        notifications.push((waiter.tx, resources));
    }
    notifications
}

/// Charges one tenant for a governor grant and attaches that charge to it.
///
/// The charge is attached to the query's own resource owner, so its return is
/// the owner's final release and cannot happen early or twice.
fn charge_tenant(
    shared: &Arc<AdmissionShared>,
    state: &mut AdmissionState,
    kind: QueryClass,
    index: usize,
    mut resources: crate::resources::OracleQueryResources,
) -> crate::resources::OracleQueryResources {
    state.active_queries += 1;
    let class = state.class_mut(kind);
    class.tenants[index].1.active += 1;
    resources.attach_admission_charge(Box::new(TenantCharge {
        shared: Arc::clone(shared),
        class: kind,
        tenant: class.tenants[index].0,
    }));
    resources
}

/// Asks the pod governor for one queued admission class's slot charge.
///
/// What is acquired is the query's one slot unit; governed memory is charged
/// later, as the query's shared-pool consumers actually grow.
///
/// # Errors
///
/// Returns [`crate::resources::BifrostResourceError`] when the root governor
/// has no slot unit left for the class.
fn acquire_waiter_resources(
    shared: &AdmissionShared,
    kind: QueryClass,
    target_partitions: usize,
) -> Result<crate::resources::OracleQueryResources, crate::resources::BifrostResourceError> {
    shared
        .resources
        .try_acquire_query(crate::resources::OracleResourceRequest::for_class(
            kind,
            target_partitions,
        ))
}

/// Notifies winners after the admission mutex is released.
///
/// A winner whose future already left returns its grant by dropping it; the
/// resources' release returns the slot and tenant charge and wakes the queue.
fn notify_grants(notifications: Vec<GrantNotification>) {
    for (sender, resources) in notifications {
        drop(sender.send(resources));
    }
}

/// Stream-owned local capacity cleanup.
pub(super) struct AdmittedQueryGuard {
    /// Stable query identity used by peer dispatch and test probes.
    pub(super) query_id: QueryId,
    /// Fenced leader selected at admission time.
    pub(super) leader: AdmittedLeader,
    /// Tenant whose fairness charge the resources carry.
    tenant: DataTenantId,
    /// Physical table projections charged to this query's admitted pool.
    physical_projections: Vec<
        crate::catalog::PhysicalTableProjection<crate::resources::OracleQueryMemoryReservation>,
    >,
    /// The governor's slot charge with this query's tenant charge attached.
    ///
    /// `None` once an Analytical graph has taken it; the graph's final release
    /// then returns both charges.
    resources: Option<crate::resources::OracleQueryResources>,
    /// Parent reservations retaining drained live batches through stream cleanup.
    pub(super) live_reservations: Vec<crate::resources::OracleQueryMemoryReservation>,
    /// The executed physical root and the profile its metrics fold into.
    ///
    /// A plan node may hold memory charged to this query's envelope after its
    /// streams end, as a `CollectLeft` hash join holds its build side, so the
    /// root is released here, before `resources`, and never outlives them.
    executed: Option<(
        Arc<dyn datafusion::physical_plan::ExecutionPlan>,
        Arc<super::profile::QueryProfile>,
    )>,
    /// Analytical graph and attempt ownership retained until cleanup.
    ///
    /// Present only on an attempt that the distributed Analytical path leased
    /// a session for. Dropping this guard drops those owners, which
    /// is what returns the exchange-buffer and memory children to the query
    /// envelope and the envelope to the root capability.
    pub(super) analytical: Option<super::analytical::AnalyticalAttemptOwnership>,
    /// Cancellation shared with stream and peer dispatch.
    pub(super) cancellation: CancellationToken,
    /// Caller/request cancellation retained for admission ownership.
    pub(super) request_cancellation: CancellationToken,
    /// Query-keyed lifecycle observation retained through cleanup.
    #[cfg(feature = "test-support")]
    pub(super) resource_probe: Option<Arc<QueryResourceProbe>>,
}

impl Drop for AdmittedQueryGuard {
    /// Cancels the query and synchronously releases leader-local resources.
    fn drop(&mut self) {
        self.cancellation.cancel();
        self.live_reservations.clear();
        self.physical_projections.clear();
        self.analytical.take();
        self.release_root();
        drop(self.resources.take());
        #[cfg(feature = "test-support")]
        if let Some(probe) = &self.resource_probe {
            probe.release_local();
        }
    }
}

impl AdmittedQueryGuard {
    /// Retains the Interactive physical root this query executes until the
    /// guard releases, with the profile its operator metrics fold into.
    ///
    /// An Analytical root is owned by its graph's metric fold instead, which
    /// drops it before the graph waits for the envelope's children. An
    /// attempt executes one root; the first retained root is kept.
    pub(super) fn retain_root(
        &mut self,
        root: &Arc<dyn datafusion::physical_plan::ExecutionPlan>,
        profile: &Arc<super::profile::QueryProfile>,
    ) {
        self.executed
            .get_or_insert_with(|| (Arc::clone(root), Arc::clone(profile)));
    }

    /// Folds the executed root's final metrics into its profile and drops
    /// the root, returning every plan-node reservation to the envelope.
    ///
    /// Runs after the query is cancelled, so the metrics are final, and
    /// before the envelope releases, which refuses surviving children.
    fn release_root(&mut self) {
        if let Some((root, profile)) = self.executed.take() {
            profile.fold_root(root.as_ref());
        }
    }

    /// Takes the Analytical ownership so the stream can settle it.
    ///
    /// Taking rather than borrowing is deliberate: settlement consumes the two
    /// guards, and removing them here means a later drop of this admission
    /// cannot settle or release the same attempt a second time.
    pub(super) fn take_analytical(
        &mut self,
    ) -> Option<super::analytical::AnalyticalAttemptOwnership> {
        self.analytical.take()
    }

    /// Releases this query's physical projections before its Analytical graph
    /// retains the guard.
    ///
    /// The projections are children of the very envelope the graph returns on
    /// release. A retained guard still holding them would keep that envelope's
    /// memory charged for as long as the graph retains the guard.
    pub(super) fn release_physical_projections(&mut self) {
        self.physical_projections.clear();
    }

    /// Installs one already-admitted envelope for an ownership-transfer test.
    #[cfg(test)]
    pub(super) fn install_query_resources_for_test(
        &mut self,
        resources: crate::resources::OracleQueryResources,
    ) {
        self.resources = Some(resources);
    }

    /// Takes this query's admitted envelope so its Analytical graph can own it.
    ///
    /// An Analytical leader must not admit a second envelope for a query that
    /// already holds one, so the graph is registered with *this* envelope rather
    /// than a fresh acquisition. Taking rather than sharing keeps a single
    /// owner: from here the graph releases it, and this guard's own drop only
    /// carries nothing: the tenant charge travels inside the envelope.
    ///
    /// Returns `None` when the envelope was already taken, which is the
    /// refusal path — a query about to be rejected has no envelope to lend.
    pub(super) fn take_query_resources(
        &mut self,
    ) -> Option<crate::resources::OracleQueryResources> {
        self.resources.take()
    }

    /// Returns a taken envelope to the guard it was taken from.
    ///
    /// Only the graph-registration refusal uses this: registration hands the
    /// envelope back instead of consuming it, and the guard is still the
    /// query's owner at that point, so putting it back is what lets the
    /// ordinary terminal release return the grant. A guard that is already
    /// holding an envelope drops the returned one rather than overwriting a
    /// live owner.
    pub(super) fn restore_query_resources(
        &mut self,
        resources: crate::resources::OracleQueryResources,
    ) {
        if self.resources.is_none() {
            self.resources = Some(resources);
        }
    }

    /// Records that result data left this query, fencing any later retry.
    ///
    /// A retry is only sound while nothing has been handed to the client. The
    /// leader stream calls this immediately before its first batch frame is
    /// yielded, so the fence is set by the act of egress rather than by a
    /// caller remembering to set it.
    pub(super) fn record_analytical_egress(&self) {
        if let Some(ownership) = self.analytical.as_ref() {
            ownership.record_egress();
        }
    }

    /// Materializes every pinned physical table under this admitted query owner.
    ///
    /// Each table's exact fixed bytes are split from the live query pool before
    /// allocation. Completed projections remain with the stream guard and are
    /// released before its aggregate local permit on every terminal path.
    ///
    /// # Errors
    ///
    /// Returns query admission rejection when logical validation, checked byte
    /// planning, or an exact child split fails, or when the derived projection
    /// disagrees with the catalog-pinned physical binding.
    pub(super) fn retain_physical_projections(
        &mut self,
        cuts: &[crate::catalog::PinnedSealedTable],
    ) -> Result<(), BifrostError> {
        self.retain_physical_bindings(cuts.iter().map(|cut| &cut.binding))
    }

    /// Retains exact physical projections derived from bounded pinned bindings.
    ///
    /// The exact-size iterator ensures allocation cardinality is inherited from
    /// the already bounded query plan rather than introduced by this seam.
    ///
    /// # Errors
    ///
    /// Returns query admission rejection under the same validation, child
    /// split, and binding-consistency failures as [`Self::retain_physical_projections`].
    fn retain_physical_bindings<'a>(
        &mut self,
        bindings: impl ExactSizeIterator<Item = &'a crate::catalog::TenantTableBinding>,
    ) -> Result<(), BifrostError> {
        let resources = self
            .resources
            .as_ref()
            .ok_or(BifrostError::QueryAdmissionRejected)?;
        let mut projections = Vec::with_capacity(bindings.len());
        for binding in bindings {
            let logical = crate::catalog::LogicalTableIdentity::try_new(
                &self.tenant,
                &binding.tenant,
                &binding.table_ref,
            )
            .map_err(|_| BifrostError::QueryAdmissionRejected)?;
            let projection = logical
                .try_project(|facts| {
                    resources
                        .try_split_memory("oracle_physical_table_projection", facts.material_bytes)
                })
                .map_err(|_| BifrostError::QueryAdmissionRejected)?;
            if projection.object_prefix() != binding.object_prefix
                || projection.namespace() != binding.iceberg_namespace.to_string()
            {
                return Err(BifrostError::QueryAdmissionRejected);
            }
            projections.push(projection);
        }
        self.physical_projections.extend(projections);
        Ok(())
    }

    /// Returns the execution this query's exact envelope was issued with.
    ///
    /// `None` once the envelope has moved to an Analytical graph.
    #[must_use]
    pub(super) fn execution(&self) -> Option<&crate::resources::OracleExecution> {
        self.resources
            .as_ref()
            .map(crate::resources::OracleQueryResources::execution)
    }

    /// Builds the sole execution `TaskContext` for a graphless retained root.
    ///
    /// The admitted execution supplies the runtime, memory pool, partitions,
    /// and sort-merge reservation. Planning used the same partition function
    /// the grant did, so applying the grant's shape never reshapes a final plan.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryAdmissionRejected`] when the admitted
    /// envelope has already moved to an Analytical graph.
    pub(super) fn execution_task(
        &self,
        config: datafusion::prelude::SessionConfig,
    ) -> Result<Arc<datafusion::execution::TaskContext>, BifrostError> {
        let execution = self
            .execution()
            .ok_or(BifrostError::QueryAdmissionRejected)?;
        Ok(super::session::OracleSessionTemplate::shared().grant_task_context(execution, config))
    }

    /// Returns the query-keyed ownership probe after live-tail drain completes.
    ///
    /// The probe was created at admission so it names this query's own pool
    /// even after an Analytical transfer; this records the live-tail bytes the
    /// guard retains now.
    #[cfg(feature = "test-support")]
    pub(super) fn attach_resource_probe(&mut self) -> Arc<QueryResourceProbe> {
        let memory_bytes = self
            .live_reservations
            .iter()
            .map(|reservation| reservation.bytes() as u64)
            .sum();
        let query_id = self.query_id;
        let probe = self
            .resource_probe
            .get_or_insert_with(|| Arc::new(QueryResourceProbe::new(query_id, None)));
        probe
            .snapshot
            .send_modify(|snapshot| snapshot.memory_bytes = memory_bytes);
        Arc::clone(probe)
    }

    /// Cancels the query and releases all local resources synchronously.
    pub(super) fn release(mut self) {
        self.cancellation.cancel();
        self.analytical.take();
        self.live_reservations.clear();
        self.physical_projections.clear();
        self.release_root();
        drop(self.resources.take());
        #[cfg(feature = "test-support")]
        if let Some(probe) = &self.resource_probe {
            probe.release_local();
        }
    }
}

#[cfg(test)]
/// Builds one real stream-owned guard for lifecycle tests without a cluster dependency.
///
/// The guard holds a real governor slot grant with its tenant charge attached,
/// exactly as a queued grant would, so releasing it drives the production
/// return path.
///
/// # Panics
/// Panics when the fixture governor cannot grant one Interactive slot.
pub(super) fn admitted_guard_for_test()
-> (AdmittedQueryGuard, Arc<AdmissionShared>, CancellationToken) {
    let shared = Arc::new(AdmissionShared {
        state: Mutex::new(AdmissionState::new(
            OracleAdmissionConfig {
                interactive_slots: 1,
                analytical_slots: 0,
                tenant_interactive_slots: 1,
                tenant_analytical_slots: 0,
                queue_capacity: 1,
                max_queue_wait: Duration::from_secs(1),
            },
            true,
        )),
        notify: tokio::sync::Notify::new(),
        root_cancel: CancellationToken::new(),
        max_queue_wait: Duration::from_secs(1),
        next_waiter: AtomicU64::new(1),
        resources: crate::resources::BifrostRuntimeResources::composed_for_test(
            1024 * 1024 * 1024,
            1024 * 1024 * 1024,
            [crate::resources::BifrostRole::Oracle],
        )
        .oracle()
        .expect("composition must enable the Oracle capability"),
    });
    let tenant = DataTenantId::new_v7();
    let granted = acquire_waiter_resources(&shared, QueryClass::Interactive, 8)
        .expect("the fixture governor grants one Interactive slot");
    let mut state = shared.state.lock().expect("state");
    let index = state.interactive.tenant_index(tenant);
    let resources = charge_tenant(&shared, &mut state, QueryClass::Interactive, index, granted);
    drop(state);
    let cancellation = shared.root_cancel.child_token();
    let request_cancellation = CancellationToken::new();
    let query_id = QueryId::new(uuid::Uuid::now_v7());
    (
        AdmittedQueryGuard {
            analytical: None,
            query_id,
            tenant,
            leader: AdmittedLeader {
                node_id: NodeId::new(uuid::Uuid::now_v7()),
                fencing_token: 1,
            },
            physical_projections: Vec::new(),
            #[cfg(feature = "test-support")]
            resource_probe: Some(Arc::new(QueryResourceProbe::new(
                query_id,
                Some(&resources),
            ))),
            resources: Some(resources),
            live_reservations: Vec::new(),
            executed: None,
            cancellation: cancellation.clone(),
            request_cancellation: request_cancellation.clone(),
        },
        shared,
        request_cancellation,
    )
}

#[cfg(test)]
/// Builds one production admission owner over an explicit resource capability.
///
/// Shared with the Analytical lifecycle tests, which need a real admission
/// owner rather than a fabricated guard: proving that a retained graph keeps a
/// queued waiter blocked requires the queue, the class ceiling, and the
/// active-query counter to be the production ones.
pub(super) fn admission_owner_for_test(
    config: OracleAdmissionConfig,
    resources: crate::resources::OracleResources,
) -> Arc<OracleAdmission> {
    let role = RegisteredRole {
        key: wyrd_spec::vala::api::ClusterNodeKey {
            node_id: NodeId::new(uuid::Uuid::now_v7()),
            role: wyrd_spec::vala::api::ClusterRole::Oracle,
        },
        fencing_token: 1,
        capabilities: wyrd_spec::vala::api::ClusterCapabilities::OracleV1(
            wyrd_spec::vala::api::OracleCapabilitiesV1 {
                storage_protocol_version: 1,
                cpu_cores: 1.0,
                memory_budget_bytes: 1024,
                cpu_cores_per_slot: 1.0,
                memory_bytes_per_slot: 1024,
                raw_slots: 1,
                usable_slots: 1,
                supported_classes: vec![QueryClass::Interactive, QueryClass::Analytical],
                max_workers_per_query: 1,
            },
        ),
    };
    Arc::new(
        OracleAdmission::with_config(role, true, config, resources)
            .expect("admission tests run inside a Tokio runtime"),
    )
}

#[cfg(test)]
/// Reads active query ownership for a stream lifecycle assertion.
pub(super) fn active_queries_for_test(shared: &Arc<AdmissionShared>) -> u64 {
    shared.state.lock().expect("state").active_queries
}

/// Startup result receiver shared by the Oracle lifecycle owner.
type StartupResultReceiver = tokio::sync::oneshot::Receiver<Result<(), BifrostError>>;

#[cfg(test)]
pub(in crate::oracle) mod tests;
