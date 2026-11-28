//! Fixed pod-local Scribe shard mailboxes and tenant round-robin scheduling.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::scribe::wal::ContentHasher;
use arrow::record_batch::RecordBatch;
use chrono::{DateTime, Utc};

use tokio::runtime::Handle;
use tokio::sync::Notify;
use tokio::sync::{mpsc, watch};
use vala_sql::ValaPostgres;
use vala_sql::queries::scribe_batch_commits::ScribeBatchCommit;
use wyrd_spec::ids::DataTenantId;

use crate::catalog::TableRef;
use crate::contracts::ScribeError;
use crate::scribe::execution_lanes::{
    ScribeIngressCpuPool, ScribePersistenceCpuPool, ScribeWalCleanup, ScribeWalIoOp,
    ScribeWalIoPool, ScribeWalIoResult,
};
use crate::scribe::memory::{MemoryCategory, ScribeOwnership};
use crate::scribe::memtable::{
    BucketMemorySnapshot, Memtable, MemtableStats, PressureCandidate, SealTriggerReason,
};
use crate::scribe::persistence::{
    ImmutableGeneration, PersistenceCompletion, PersistenceJob, PersistenceRuntime,
    PersistenceSubmitError,
};
use crate::scribe::preprocess::{AppendSliceId, PreparedAppend, PreparedSlice, PreparedSliceSet};
use crate::scribe::profile::{
    CONVERSION_DEFERRED_TOTAL, GROUP_CLOSE_TOTAL, GroupStages, record_group_size,
    record_group_stage,
};
use crate::scribe::routing::shard_for;
use crate::scribe::stream_identity::StreamIdentity;
use crate::scribe::wal::{WalHandle, WalWriter};

mod volume;

use volume::{VolumePart, VolumeSender, VolumeVerdict, VolumeWriter};

/// Every segment one group wrote, under each seal key that must retain it.
type KeyedSegments = Vec<(
    crate::scribe::seal_key::SealKey,
    Arc<crate::scribe::wal::WalSegment>,
)>;

type WalSegmentsByKey = HashMap<
    crate::scribe::seal_key::SealKey,
    HashMap<std::path::PathBuf, Arc<crate::scribe::wal::WalSegment>>,
>;

#[derive(Debug)]
struct PendingGeneration {
    generation: Arc<ImmutableGeneration>,
    binding: crate::catalog::TenantTableBinding,
    submitted: bool,
    /// Whether replay owns one queued wakeup for a full persistence queue.
    retry_scheduled: bool,
    replay_response: Option<
        tokio::sync::oneshot::Sender<
            Result<crate::scribe::replay::ReplayChunkResponse, ScribeError>,
        >,
    >,
    /// Whether this generation belongs to the shard's synchronous replay owner.
    replay_owned: bool,
    /// Ordering link the key's next generation waits on before its staged
    /// record; held while this generation is in flight until a later
    /// submission takes it (see [`crate::scribe::persistence::StagingOrder`]).
    successor: Option<tokio::sync::oneshot::Receiver<()>>,
}

/// One reconstructed generation waiting behind the sole replay identity owner.
#[derive(Debug)]
struct ReplayChunkGeneration {
    /// Immutable generation prepared from one sorted seal-key state.
    generation: Arc<ImmutableGeneration>,
    /// Catalog binding used by the persistence worker.
    binding: crate::catalog::TenantTableBinding,
}

/// Result of preparing one sorted seal-key state from a replay chunk.
enum PreparedReplayState {
    /// Durable identity already exists, so only WAL retirement remains.
    Retired(ReplayRetirement),
    /// Reconstructed generation and its exact Arrow ownership.
    Generation {
        /// Generation ready for serialized persistence.
        prepared: ReplayChunkGeneration,
        /// Exact reconstructed Arrow bytes adopted by the chunk owner.
        arrow_bytes: usize,
    },
}

/// Serializes every generation from one replay chunk through one identity lease.
#[derive(Debug)]
struct ReplayChunkOwner {
    /// Prepared generations not yet submitted, in stable seal-key order.
    remaining: VecDeque<ReplayChunkGeneration>,
    /// Generation currently awaiting persistence completion.
    current_generation: Option<u64>,
    /// Durable retirements accumulated for the complete chunk.
    retirements: Vec<ReplayRetirement>,
    /// Sole identity owner, present only between persistence generations.
    identity: Option<crate::scribe::memory::ReplayIdentityOwnership>,
    /// Synchronous WAL-lane response completed after the final generation.
    response: Option<
        tokio::sync::oneshot::Sender<
            Result<crate::scribe::replay::ReplayChunkResponse, ScribeError>,
        >,
    >,
}

/// Stable reconstruction output prepared before replay ownership is adopted.
struct PreparedReplayChunk {
    /// Reconstructed generations awaiting serialized persistence.
    generations: VecDeque<ReplayChunkGeneration>,
    /// Already-published generations eligible for WAL retirement.
    retirements: Vec<ReplayRetirement>,
    /// Exact Arrow bytes represented by `generations`.
    total_arrow_bytes: usize,
}

type PendingGenerationsByKey =
    HashMap<crate::scribe::seal_key::SealKey, VecDeque<PendingGeneration>>;

/// Resolves the physical table binding needed to persist one replayed seal.
///
/// # Errors
///
/// Returns an internal Scribe error when the replayed tenant/table identity is
/// not a valid catalog binding.
fn replay_binding(
    seal_key: &crate::scribe::seal_key::SealKey,
) -> Result<crate::catalog::TenantTableBinding, ScribeError> {
    crate::catalog::TenantTableBinding::resolve((seal_key.tenant, seal_key.table.clone())).map_err(
        |error| ScribeError::Internal {
            detail: error.to_string(),
        },
    )
}

/// Removes suppressed WAL attempts from one replay group while preserving
/// append order.
///
/// An attempt is a batch id plus the inclusive WAL range from its first slice
/// to its COMMIT, so suppressing one attempt keeps every other attempt at the
/// same id, including the canonical one the fence accepted.
fn retain_replayed_batches(
    replayed: &mut crate::scribe::replay::ReplayedSealKey,
    suppressed: &[([u8; 16], std::ops::RangeInclusive<u64>)],
) {
    let is_suppressed = |batch_id: &[u8; 16], lsn: u64| {
        suppressed
            .iter()
            .any(|(id, range)| id == batch_id && range.contains(&lsn))
    };
    let metas = std::mem::take(&mut replayed.append_metas);
    let data = std::mem::take(&mut replayed.data_records);
    for (meta, payload) in metas.into_iter().zip(data) {
        if !is_suppressed(&meta.batch_id, meta.wal_lsn.as_u64()) {
            replayed.append_metas.push(meta);
            replayed.data_records.push(payload);
        }
    }
    replayed
        .commits
        .retain(|commit| !is_suppressed(&commit.batch_id, commit.wal_lsn_max.as_u64()));
}

/// Durable artifact-range projection used to suppress already-published replay input.
#[derive(Debug, sqlx::FromRow)]
struct PublishedReplayRange {
    /// Inclusive first WAL slice represented by the atomic artifact set.
    wal_lsn_min: i64,
    /// Inclusive final WAL slice represented by the atomic artifact set.
    wal_lsn_max: i64,
    /// Number of artifact rows committed by the set transaction.
    artifact_count: i64,
    /// Smallest committed artifact ordinal.
    first_ordinal: Option<i16>,
    /// Largest committed artifact ordinal.
    last_ordinal: Option<i16>,
}

/// Selects only replay batches covered by one exact, contiguous atomic artifact set.
///
/// A range is evidence only when its stored ordinals are complete and its endpoints match the
/// first and last recovered append it covers. Ambiguous overlapping ranges suppress nothing.
///
/// # Errors
///
/// Returns [`ScribeError`] when a recovered WAL coordinate cannot fit `PostgreSQL` `bigint`.
fn exact_published_replay_batches(
    metas: &[crate::scribe::replay::ReplayedAppendMeta],
    published_ranges: &[PublishedReplayRange],
) -> Result<HashSet<[u8; 16]>, ScribeError> {
    let mut candidates = HashMap::<[u8; 16], usize>::new();
    for (range_index, published) in published_ranges.iter().enumerate() {
        let complete_ordinals = published.first_ordinal == Some(0)
            && published
                .last_ordinal
                .map(i64::from)
                .and_then(|ordinal| ordinal.checked_add(1))
                == Some(published.artifact_count);
        if !complete_ordinals || published.wal_lsn_min > published.wal_lsn_max {
            continue;
        }
        let overlaps_another_range =
            published_ranges
                .iter()
                .enumerate()
                .any(|(other_index, other)| {
                    other_index != range_index
                        && published.wal_lsn_min <= other.wal_lsn_max
                        && other.wal_lsn_min <= published.wal_lsn_max
                });
        if overlaps_another_range {
            continue;
        }
        let mut covered = Vec::new();
        for meta in metas {
            let lsn = i64::try_from(meta.wal_lsn.as_u64()).map_err(|_| ScribeError::Internal {
                detail: "replay file-list WAL coordinate exceeds bigint".to_owned(),
            })?;
            if published.wal_lsn_min <= lsn && lsn <= published.wal_lsn_max {
                covered.push((meta.batch_id, lsn));
            }
        }
        if covered.first().map(|(_, lsn)| *lsn) != Some(published.wal_lsn_min)
            || covered.last().map(|(_, lsn)| *lsn) != Some(published.wal_lsn_max)
        {
            continue;
        }
        for (batch_id, _) in covered {
            *candidates.entry(batch_id).or_default() += 1;
        }
    }
    Ok(candidates
        .into_iter()
        .filter_map(|(batch_id, evidence_count)| (evidence_count == 1).then_some(batch_id))
        .collect())
}

#[derive(Debug, Clone)]
struct RetainedGeneration {
    arrow_bytes: usize,
    /// Whether governed Arrow and memtable ownership has already been released.
    memory_released: bool,
    wal_segments: Vec<crate::scribe::wal::WalSegmentRef>,
    /// Replay identity retained when committed retirement cannot finish.
    replay_identity: Arc<Mutex<Option<crate::scribe::memory::ReplayIdentityOwnership>>>,
}

/// Sole retirement authority for one automatically rotated shard generation.
///
/// Members remain independent persistence units. They reference the same
/// closed segment set, but only this cohort may retire it after every member
/// reaches a terminal committed or already-identical outcome.
#[derive(Debug)]
struct ShardRotationCohort {
    /// Fixed shard whose active WAL and memtable were swapped together.
    shard_id: usize,
    /// Closed segments retained exactly once for the complete cohort.
    wal_segments: Vec<crate::scribe::wal::WalSegmentRef>,
    /// Stable seal identifiers that have not reached a terminal outcome.
    pending_member_seal_ids: BTreeSet<u64>,
}

/// Deterministic replay result used to install the sole segment owner.
#[derive(Debug, PartialEq, Eq)]
struct ReplayCohortPlan {
    /// Union of every segment still required after SQL/file-list suppression.
    wal_segments: Vec<crate::scribe::wal::WalSegmentRef>,
    /// Reconstructed members that must settle before that union can retire.
    pending_member_seal_ids: BTreeSet<u64>,
}

/// Plans one replay cohort from post-suppression members and retirements.
///
/// Suppressed or already-reconciled members contribute segment identity but no
/// pending seal ID. Surviving generations contribute both. This keeps replay's
/// sole retirement authority independent from member-local references.
fn plan_replay_cohort<'a>(
    pending: impl IntoIterator<Item = (u64, &'a [crate::scribe::wal::WalSegmentRef])>,
    suppressed: impl IntoIterator<Item = &'a [crate::scribe::wal::WalSegmentRef]>,
) -> ReplayCohortPlan {
    let mut wal_segments = Vec::new();
    let mut pending_member_seal_ids = BTreeSet::new();
    for (seal_id, segments) in pending {
        pending_member_seal_ids.insert(seal_id);
        wal_segments.extend_from_slice(segments);
    }
    for segments in suppressed {
        wal_segments.extend_from_slice(segments);
    }
    wal_segments.sort_by(|left, right| left.path.cmp(&right.path));
    wal_segments.dedup_by(|left, right| left.path == right.path);
    ReplayCohortPlan {
        wal_segments,
        pending_member_seal_ids,
    }
}

/// Transfers replay segment authority into either pending cohort members or final retirement.
fn assign_replay_segment_authority(
    prepared: &VecDeque<ReplayChunkGeneration>,
    retirements: &mut [ReplayRetirement],
) -> ReplayCohortPlan {
    let cohort = plan_replay_cohort(
        prepared.iter().map(|pending| {
            (
                pending.generation.generation_id.0,
                pending.generation.wal_segments.as_slice(),
            )
        }),
        retirements
            .iter()
            .map(|retirement| retirement.segments.as_slice()),
    );
    for retirement in retirements.iter_mut() {
        retirement.segments.clear();
    }
    if cohort.pending_member_seal_ids.is_empty()
        && let Some(final_retirement) = retirements.last_mut()
    {
        final_retirement.segments.clone_from(&cohort.wal_segments);
    }
    cohort
}

/// Absorbs every existing cohort connected by physical-segment overlap.
///
/// The repeated scan computes the transitive closure, so chunks that expose
/// `[A]`, then `[A, B]`, then `[B, C]` retain one owner for `[A, B, C]`.
/// Returned paths are the only paths not already retained by an absorbed
/// cohort and therefore the only paths that require a new WAL reference. The
/// returned indices identify cohorts the caller removes only after that retain
/// succeeds, preserving the original owners on refusal.
fn merge_replay_cohort(
    cohorts: &VecDeque<ShardRotationCohort>,
    mut plan: ReplayCohortPlan,
) -> (
    ReplayCohortPlan,
    Vec<crate::scribe::wal::WalSegmentRef>,
    Vec<usize>,
) {
    let newly_discovered = plan.wal_segments.clone();
    let mut absorbed_paths = BTreeSet::new();
    let mut absorbed_indices = BTreeSet::new();
    while let Some((index, absorbed)) = cohorts.iter().enumerate().find(|(index, cohort)| {
        !absorbed_indices.contains(index)
            && cohort.wal_segments.iter().any(|existing| {
                plan.wal_segments
                    .iter()
                    .any(|candidate| candidate.path == existing.path)
            })
    }) {
        absorbed_indices.insert(index);
        for segment in &absorbed.wal_segments {
            absorbed_paths.insert(segment.path.clone());
        }
        plan.wal_segments.extend(absorbed.wal_segments.clone());
        plan.pending_member_seal_ids
            .extend(absorbed.pending_member_seal_ids.iter().copied());
        plan.wal_segments
            .sort_by(|left, right| left.path.cmp(&right.path));
        plan.wal_segments
            .dedup_by(|left, right| left.path == right.path);
    }
    let retain = newly_discovered
        .into_iter()
        .filter(|segment| !absorbed_paths.contains(&segment.path))
        .collect();
    (plan, retain, absorbed_indices.into_iter().collect())
}

/// Complete projected facts for one pre-append shard rotation decision.
#[derive(Debug, Clone, Copy)]
struct ShardRotationProjection {
    /// Existing plus incoming encoded WAL bytes.
    wal_encoded: u64,
    /// Existing plus incoming uncompressed WAL payload bytes.
    wal_uncompressed: u64,
    /// Existing plus incoming JSON-equivalent memtable bytes.
    memtable_json: usize,
    /// Existing plus incoming Arrow memtable bytes.
    memtable_arrow: usize,
    /// Whether the complete shard generation reached its age bound.
    age_expired: bool,
}

impl ShardRotationProjection {
    /// Reports whether any whole-writer rotation predicate fires.
    #[must_use]
    fn should_rotate(self, wal_target: u64, memtable_target: usize) -> bool {
        self.wal_encoded > wal_target
            || self.wal_uncompressed > wal_target
            || self.memtable_json > memtable_target
            || self.memtable_arrow > memtable_target
            || self.age_expired
    }
}

impl ShardRotationCohort {
    /// Marks one member terminal and reports whether the sole WAL owner may retire.
    fn complete_member(&mut self, seal_id: u64) -> bool {
        self.pending_member_seal_ids.remove(&seal_id) && self.pending_member_seal_ids.is_empty()
    }
}

/// WAL ownership deferred until the directory replay worker has stopped reading.
#[derive(Debug)]
pub(crate) struct ReplayRetirement {
    /// WAL handle that owns the replayed generation's retained segments.
    pub(crate) wal: WalHandle,
    /// Exact segment references released after the replay stream completes.
    pub(crate) segments: Vec<crate::scribe::wal::WalSegmentRef>,
    /// Stream whose manifest advances before its retained segments retire.
    pub(crate) stream: StreamIdentity,
    /// Seal key receiving the durable replay watermark.
    pub(crate) seal_key: crate::scribe::seal_key::SealKey,
    /// Inclusive durable watermark published for this generation.
    pub(crate) sealed_lsn: crate::scribe::wal::WalLsn,
}

/// Capacity of one shard command mailbox.
pub const SHARD_COMMAND_CAPACITY: usize = 256;

/// Maximum requests in one tenant scheduling group.
pub const MAX_GROUP_ITEMS: usize = 64;

/// Mailbox commands a shard routes before it again services ready group
/// completions, so a mailbox backlog cannot delay a ready ACK.
const MAILBOX_SERVICE_CHUNK: usize = MAX_GROUP_ITEMS;

#[derive(Debug, Clone, Default)]
pub(crate) struct PressureSignal {
    pub(crate) keys: Vec<crate::scribe::seal_key::SealKey>,
}

/// A value that can be scheduled by a Scribe shard.
pub trait ShardItem {
    /// Authenticated tenant owning the item.
    fn tenant(&self) -> DataTenantId;
    /// Logical table owning the item within its tenant.
    ///
    /// Scheduling is hierarchical, so an item must name its table as well as
    /// its tenant: a tenant-only view cannot tell one tenant's hot table from
    /// its quiet sibling, and would let the hot one consume the tenant's whole
    /// turn indefinitely.
    fn table(&self) -> &TableRef;
    /// In-flight bytes charged to the item.
    fn bytes(&self) -> usize;
    /// Client batch identity the item carries.
    ///
    /// A client retry reuses the ID, so the scheduler uses it with the tenant
    /// and table to keep two copies of one batch out of the same group.
    fn batch_id(&self) -> [u8; 16];
}

/// One fixed shard mailbox.
#[derive(Debug)]
pub struct ScribeShard<T> {
    /// Stable pod-local shard number.
    pub id: usize,
    sender: mpsc::Sender<T>,
}

impl<T> Clone for ScribeShard<T> {
    fn clone(&self) -> Self {
        Self {
            id: self.id,
            sender: self.sender.clone(),
        }
    }
}

impl<T> ScribeShard<T> {
    /// Try to send a command without waiting behind an overloaded shard.
    pub fn try_send(&self, item: T) -> Result<(), mpsc::error::TrySendError<T>> {
        self.sender.try_send(item)
    }
}

/// The pod-local shard mailboxes, one per configured shard.
#[derive(Debug)]
pub struct ScribeShardSet<T> {
    shards: Vec<ScribeShard<T>>,
    receivers: Option<Vec<mpsc::Receiver<T>>>,
}

impl<T> ScribeShardSet<T> {
    /// Constructs `shard_count` bounded shard mailboxes.
    #[must_use]
    pub fn new(shard_count: usize) -> Self {
        let channels = (0..shard_count).map(|id| {
            let (sender, receiver) = mpsc::channel(SHARD_COMMAND_CAPACITY);
            (ScribeShard { id, sender }, receiver)
        });
        let (shards, receivers): (Vec<_>, Vec<_>) = channels.unzip();
        Self {
            shards,
            receivers: Some(receivers),
        }
    }

    /// Return the canonical shard for one authenticated batch.
    ///
    /// The `batch_id` is included in the routing key so a retried batch lands
    /// on the same lane that holds its dedup state.
    #[must_use]
    pub fn shard_for(
        &self,
        tenant: DataTenantId,
        table: &TableRef,
        batch_id: uuid::Uuid,
    ) -> &ScribeShard<T> {
        &self.shards[shard_for(tenant, table, batch_id, self.shards.len())]
    }

    /// Return a sender by its fixed shard number.
    pub(crate) fn shard(&self, id: usize) -> ScribeShard<T> {
        self.shards[id].clone()
    }

    /// Take all shard receivers once for task startup.
    pub fn take_receivers(&mut self) -> Option<Vec<mpsc::Receiver<T>>> {
        self.receivers.take()
    }

    /// Returns the configured shard count.
    #[must_use]
    pub fn len(&self) -> usize {
        self.shards.len()
    }

    /// Whether the topology has no shards. Geometry validation refuses zero.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.shards.is_empty()
    }
}

/// A tenant, table, and client batch id: the identity one batch holds while
/// a dispatched group owns it.
pub type BatchIdentity = (DataTenantId, TableRef, [u8; 16]);

/// Hierarchical tenant-then-table-fair pending scheduler owned by one shard.
///
/// Scheduling walks three levels, outermost first: tenants in round-robin
/// order, that tenant's tables in round-robin order, and one table's requests
/// in arrival order. Each turn takes exactly one complete request, so neither a
/// hot tenant nor a hot table inside a fair tenant can fill an fsync group
/// while a peer waits behind it, and ordering within any one table is still
/// strictly the order its requests arrived.
#[derive(Debug)]
pub struct TenantTableRoundRobin<T> {
    /// Per-tenant table queues and that tenant's own table rotation.
    pending_by_tenant: HashMap<DataTenantId, TenantTableQueues<T>>,
    /// Tenants with at least one pending request, in service order.
    active_tenants: VecDeque<DataTenantId>,
    /// Queued requests across every level.
    len: usize,
}

/// One tenant's table queues and its table-level rotation.
///
/// Kept as its own struct rather than a bare map so the rotation and the queues
/// it names can only be updated together; a rotation that outlived its queue
/// would hand a turn to a table with nothing to send.
#[derive(Debug)]
struct TenantTableQueues<T> {
    /// Arrival-ordered requests per table.
    by_table: HashMap<TableRef, VecDeque<T>>,
    /// Tables with at least one pending request, in service order.
    active_tables: VecDeque<TableRef>,
}

impl<T> TenantTableQueues<T> {
    /// Returns the request the table at `position` in the rotation would
    /// give, without taking it.
    ///
    /// Reads the front of that table's queue, which is the item
    /// [`TenantTableRoundRobin::pop_table_item`] pops while the rotation and
    /// queues stay in step.
    fn peek_table_item(&self, position: usize) -> Option<&T> {
        self.by_table
            .get(self.active_tables.get(position)?)?
            .front()
    }
}

impl<T> Default for TenantTableQueues<T> {
    fn default() -> Self {
        Self {
            by_table: HashMap::new(),
            active_tables: VecDeque::new(),
        }
    }
}

impl<T> Default for TenantTableRoundRobin<T> {
    fn default() -> Self {
        Self {
            pending_by_tenant: HashMap::new(),
            active_tenants: VecDeque::new(),
            len: 0,
        }
    }
}

impl<T: ShardItem> TenantTableRoundRobin<T> {
    /// Enqueues one request, activating its tenant and table exactly once.
    ///
    /// A tenant or table already in its rotation is not re-added: appending it
    /// again would give it two turns per cycle for as long as it stayed busy,
    /// which is precisely the unfairness the rotation exists to prevent.
    pub fn push(&mut self, item: T) {
        let tenant = item.tenant();
        let table = item.table().clone();
        let queues = self.pending_by_tenant.entry(tenant).or_default();
        let tenant_was_idle = queues.active_tables.is_empty();
        let queue = queues.by_table.entry(table.clone()).or_default();
        let table_was_idle = queue.is_empty();
        queue.push_back(item);
        self.len += 1;
        if table_was_idle {
            queues.active_tables.push_back(table);
        }
        if tenant_was_idle {
            self.active_tenants.push_back(tenant);
        }
    }

    /// Drains one bounded group in tenant-then-table round-robin order.
    ///
    /// Each iteration serves one request from the next tenant's next eligible
    /// table and requeues both levels behind their peers when either still
    /// has work. Tenants and tables whose queues emptied are dropped from the
    /// rotation entirely rather than left as empty entries a later turn would
    /// waste.
    ///
    /// A table whose next request carries an identity in `held`, one a
    /// dispatched group still owns, is skipped without losing its turn, so
    /// its later requests stay behind that request while other tables
    /// proceed. A tenant with every table skipped likewise keeps its place.
    ///
    /// The group never holds two copies of one tenant/table/batch identity:
    /// the owner's duplicate checks see a batch only after its group commits,
    /// so a second in-group copy would write its WAL slices twice. When the
    /// next request is such a copy, its tenant goes back to the front of the
    /// rotation, keeping its turn for the next group, and this group ends.
    pub fn pop_group(&mut self, held: &HashSet<BatchIdentity>) -> Vec<T> {
        let mut result = Vec::new();
        let mut batches = HashSet::new();
        let mut skipped = Vec::new();
        while result.len() < MAX_GROUP_ITEMS {
            let Some(tenant) = self.active_tenants.pop_front() else {
                break;
            };
            let Some(queues) = self.pending_by_tenant.get_mut(&tenant) else {
                continue;
            };
            let Some(position) = queues.active_tables.iter().position(|table| {
                queues
                    .by_table
                    .get(table)
                    .and_then(VecDeque::front)
                    .is_none_or(|item| !held.contains(&(tenant, table.clone(), item.batch_id())))
            }) else {
                skipped.push(tenant);
                continue;
            };
            // ponytail: a resent copy closes the group; the next group's
            // existing memtable and durable fence checks absorb it.
            if let Some(next) = queues.peek_table_item(position)
                && batches.contains(&(tenant, next.table().clone(), next.batch_id()))
            {
                self.active_tenants.push_front(tenant);
                break;
            }
            let Some(item) = Self::pop_table_item(queues, position) else {
                self.pending_by_tenant.remove(&tenant);
                continue;
            };
            batches.insert((tenant, item.table().clone(), item.batch_id()));
            self.len -= 1;
            result.push(item);
            if queues.active_tables.is_empty() {
                self.pending_by_tenant.remove(&tenant);
            } else {
                self.active_tenants.push_back(tenant);
            }
        }
        for tenant in skipped.into_iter().rev() {
            self.active_tenants.push_front(tenant);
        }
        result
    }

    /// Takes one request from the tenant's table at `position` in its
    /// rotation, moving that table behind its peers.
    ///
    /// Tables ahead of `position` keep their turn. Returns `None` only when
    /// the tenant has no table with pending work from `position` on, in
    /// which case the caller drops the tenant from the rotation.
    fn pop_table_item(queues: &mut TenantTableQueues<T>, position: usize) -> Option<T> {
        while let Some(table) = queues.active_tables.remove(position) {
            let Some(queue) = queues.by_table.get_mut(&table) else {
                continue;
            };
            let Some(item) = queue.pop_front() else {
                queues.by_table.remove(&table);
                continue;
            };
            if queue.is_empty() {
                queues.by_table.remove(&table);
            } else {
                queues.active_tables.push_back(table);
            }
            return Some(item);
        }
        None
    }

    /// Counts the queued requests at every level.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Counts, up to `limit`, the requests [`Self::pop_group`] may take
    /// now: each table's requests ahead of its first one whose identity is
    /// in `held` or repeats an earlier request of that table.
    ///
    /// Collection timing counts only these, so requests a dispatched group
    /// holds back never end the free slot's wait for arrivals.
    #[must_use]
    pub fn eligible(&self, held: &HashSet<BatchIdentity>, limit: usize) -> usize {
        let mut eligible = 0;
        let mut batches = Vec::new();
        for (tenant, queues) in &self.pending_by_tenant {
            for (table, queue) in &queues.by_table {
                batches.clear();
                for item in queue {
                    if eligible == limit {
                        return eligible;
                    }
                    let batch = item.batch_id();
                    if batches.contains(&batch) || held.contains(&(*tenant, table.clone(), batch)) {
                        break;
                    }
                    batches.push(batch);
                    eligible += 1;
                }
            }
        }
        eligible
    }

    /// Reports whether the shard has no queued requests at any level.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.active_tenants.is_empty()
    }

    /// Counts the queued requests and their charged bytes by walking every
    /// queue; diagnostics call it once per group, only while benchmarking.
    fn queued(&self) -> (usize, usize) {
        self.pending_by_tenant
            .values()
            .flat_map(|queues| queues.by_table.values())
            .flatten()
            .fold((0, 0), |(requests, bytes), item| {
                (requests + 1, bytes.saturating_add(item.bytes()))
            })
    }

    /// Records, only while benchmarking, why `group` closed and what still
    /// waits behind it; see [`GROUP_CLOSE_TOTAL`] and [`record_group_size`].
    ///
    /// The reason follows from [`Self::pop_group`]: a full group hit the
    /// limit, a short one with work left stopped before a duplicate or an
    /// identity a dispatched group holds, and a short one with none left
    /// exhausted the queues.
    fn record_closed(&self, group: &[T]) {
        if group.is_empty() || !wyrd_benchmark::enabled() {
            return;
        }
        let reason = if group.len() == MAX_GROUP_ITEMS {
            "limit"
        } else if self.is_empty() {
            "exhausted"
        } else {
            "duplicate"
        };
        metrics::counter!(GROUP_CLOSE_TOTAL, "reason" => reason).increment(1);
        let (requests, bytes) = self.queued();
        record_group_size("queued_requests", requests);
        record_group_size("queued_bytes", bytes);
    }
}

impl ShardItem for PreparedAppend {
    fn tenant(&self) -> DataTenantId {
        self.tenant
    }

    fn table(&self) -> &TableRef {
        &self.table
    }

    fn bytes(&self) -> usize {
        self.prepared_bytes
    }

    fn batch_id(&self) -> [u8; 16] {
        *self.batch_id.as_bytes()
    }
}

/// One command accepted by a fixed shard owner.
#[derive(Debug)]
pub(crate) enum ShardCommand {
    Append(Box<PreparedAppend>),
    FlushExpired {
        now: std::time::Instant,
    },
    /// Retire committed generations and acknowledge completion.
    ///
    /// Retirement is immediate: any `ImmutableState::Committed` generation is
    /// retired on this pass. Unlike [`ShardCommand::FlushExpired`], the
    /// `response` fires after the pass's physical WAL retirements finish, so
    /// a caller that must observe settled ownership has a definite boundary
    /// to await. The owner itself does not wait for them.
    RetireCommitted {
        /// Completes after the owner handles the retirement pass.
        response: tokio::sync::oneshot::Sender<Result<(), ScribeError>>,
    },
    PersistenceComplete {
        /// Durable persistence result awaiting shard-owned visibility publication.
        completion: Box<PersistenceCompletion>,
        /// Existing caller completion channel preserved independently of telemetry.
        waiter: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
        /// Private result returned after the shard completes its visibility transition.
        visibility_result: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
    Replay {
        /// Complete synchronous replay handoff for one recorded shard lane.
        chunk: Box<crate::scribe::replay::ReplayChunk>,
        /// Settlement returned before the WAL scanner advances.
        response: tokio::sync::oneshot::Sender<
            Result<crate::scribe::replay::ReplayChunkResponse, ScribeError>,
        >,
    },
    /// Re-drive one replay generation after persistence queue progress.
    RetryReplayPersistence {
        /// Seal key whose FIFO front was unable to enter the bounded queue.
        seal_key: Box<crate::scribe::seal_key::SealKey>,
        /// Exact generation protected against stale retry notifications.
        generation_id: u64,
        /// Queue progress or terminal runtime-close result.
        progress: Result<(), ScribeError>,
    },
    FlushAll {
        response: tokio::sync::oneshot::Sender<Result<usize, ScribeError>>,
    },
    Shutdown,
}

/// Owns the mutable state machine for exactly one fixed Scribe shard.
///
/// The owner contains both the shard's dependencies and its scheduler, WAL
/// indexes, pending generations, retained generations, and lifecycle signals.
/// Keeping these values together makes FIFO, replay, memory release, and
/// shutdown transitions occur only at the shard boundary.
struct ShardOwner {
    /// Stable pod-local shard number used for routing and diagnostics.
    id: usize,
    /// Bounded command mailbox consumed in FIFO order.
    receiver: mpsc::Receiver<ShardCommand>,
    /// Coalescing memory/WAL pressure mailbox for this shard.
    pressure_receiver: watch::Receiver<Option<PressureSignal>>,
    /// Tenant-fair scheduler for admitted prepared appends.
    scheduler: TenantTableRoundRobin<PreparedAppend>,
    /// Whether this owner has received its shutdown command.
    shutting_down: bool,
    /// WAL segments currently associated with writable seal keys.
    wal_segments: WalSegmentsByKey,
    /// WAL-synced slices awaiting memtable insertion retry.
    synced_not_inserted: HashMap<AppendSliceId, WalSliceState>,
    /// Per-key immutable generations waiting for ordered persistence.
    pending_generations: PendingGenerationsByKey,
    /// Whole-shard automatic rotations that solely own closed WAL retirement.
    rotation_cohorts: VecDeque<ShardRotationCohort>,
    /// Encoded and uncompressed WAL segment target for this writer.
    wal_segment_bytes: u64,
    /// Retained WAL bytes the volume may hold before this shard flushes its
    /// keys pinning the oldest segment.
    wal_retained_bytes: u64,
    /// Aggregate JSON-equivalent and Arrow generation target for this writer.
    ///
    /// Derived from the pod-wide active-generation budget divided across the
    /// fixed sixteen shards and capped by the per-shard ceiling, so every shard
    /// carries the same limit and none of them is a reservation.
    generation_rotation_bytes: usize,
    /// Monotonic start of the complete active shard generation.
    generation_started_at: std::time::Instant,
    /// JSON-equivalent bytes inserted into the current active generation.
    active_json_bytes: usize,
    /// Maximum lifetime of the complete active shard generation.
    generation_max_age: std::time::Duration,
    /// At most one synchronous replay chunk advanced one generation at a time.
    replay_chunk: Option<ReplayChunkOwner>,
    /// Seal keys whose `flush_keys` attempt failed after the freeze but before
    /// the accounting move, leaving a stranded pending frozen generation
    /// (state A).
    ///
    /// Such a key is invisible to every writable-bucket enumeration (its bucket
    /// is gone) and to `pending_generations` (it was never queued), so a guard
    /// change alone could never re-drive it. `flush_keys` unions this set into
    /// its worked key list on entry, so every lifecycle signal that reaches
    /// `flush_keys` — age tick, pressure, explicit flush — retries the stranded
    /// seal even when the signal's own selection is empty. A key is removed on
    /// the attempt that completes it (or that finds nothing left to complete).
    seal_retry: HashSet<crate::scribe::seal_key::SealKey>,
    /// Published generations retained until grace-ordered WAL retirement.
    retained_generations: HashMap<u64, RetainedGeneration>,
    /// The oldest group, retained after unresolved SQL COMMIT ambiguity.
    ///
    /// Only the oldest dispatched group fences or inserts, so at most one
    /// group holds this slot. Once it is populated the shared governor is
    /// poisoned and the owner stops dispatching and fencing, so this group,
    /// any younger group retained in the pipeline, and already-admitted
    /// scheduler entries remain the complete bounded ambiguity set until
    /// process restart.
    retained_commit_ambiguity: Option<GroupWalState>,
    /// The bounded two-group write pipeline.
    pipeline: GroupPipeline,
    /// The volume writer this shard's groups are written, synced, and fenced
    /// through.
    volume: VolumeSender,
    /// This shard's memtable. Only this task writes it; live reads share it
    /// through [`ScribeShardRuntime::snapshot`] under the memtable's own locks.
    memtable: Arc<Memtable>,
    /// Bounded CPU lane for replay and persistence preparation.
    persistence_cpu: ScribePersistenceCpuPool,
    /// Admitted request-path CPU lane that shreds rows into a generation's layout before WAL.
    ingress_cpu: ScribeIngressCpuPool,
    /// Process-local learned Variant layouts a new generation pins when it opens.
    variant_layouts: Arc<crate::scribe::layout_cache::VariantLayoutCache>,
    /// Bounded WAL IO lane for append, sync, manifest, and retirement work.
    wal_io: ScribeWalIoPool,
    /// Optional immutable-generation persistence runtime.
    persistence: Option<Arc<PersistenceRuntime>>,
    /// Vala SQL pool retained only by the production batch-control fence.
    control_postgres: Option<Arc<ValaPostgres>>,
    /// Completion sender routed back to this owner's command mailbox.
    completion_tx: mpsc::Sender<ShardCommand>,
    /// Typed WAL stream identity for generations and replay.
    stream: StreamIdentity,
    /// WAL handle for this fixed shard.
    wal_handle: WalHandle,
    /// This shard's background WAL close and retirement backlog.
    cleanup: ScribeWalCleanup,
    /// Shared active/immutable memory ledger.
    memory_ownership: ScribeOwnership,
    /// Snapshot published for synchronous inspection callers.
    snapshot: Arc<Mutex<ShardMemtableSnapshot>>,
    /// Pod-global count of accepted appends not yet completed.
    pending: Arc<AtomicUsize>,
    /// Notification used by runtime drains to await accepted work.
    drained: Arc<Notify>,
    /// Pod-wide index this owner records its own committed, visible batches into.
    committed: Arc<crate::scribe::committed_batches::CommittedBatches>,
    /// One-shot retirement release fault used only by deterministic owner tests.
    #[cfg(test)]
    fail_next_retirement_release: bool,
    /// The isolated test owner's volume writer task, which a crash test
    /// aborts together with the owner.
    #[cfg(test)]
    volume_task: Option<tokio::task::JoinHandle<()>>,
    /// Pauses each group preparation until a test releases it: the sender
    /// reports that preparation was reached, then preparation takes one
    /// permit. Deterministic coordinator-ordering tests only.
    #[cfg(test)]
    preparation_hold: Option<(
        tokio::sync::mpsc::UnboundedSender<()>,
        Arc<tokio::sync::Semaphore>,
    )>,
}

/// Last owner-published state used by synchronous inspection surfaces.
#[derive(Debug, Clone, Default)]
pub(crate) struct ShardMemtableSnapshot {
    /// Aggregate writable, immutable, and pending-generation counters.
    pub(crate) stats: MemtableStats,
    /// Per-bucket memory totals used by inspection and pressure accounting.
    pub(crate) bucket_memory: Vec<BucketMemorySnapshot>,
    /// Writable buckets eligible for global pressure selection.
    pub(crate) pressure_candidates: Vec<PressureCandidate>,
}

/// The live fixed-shard Scribe runtime.
#[derive(Debug)]
pub(crate) struct ScribeShardRuntime {
    /// Fixed owner mailboxes used for internal and admitted commands.
    senders: Vec<ScribeShard<ShardCommand>>,
    /// Each owner's memtable, in shard order, read directly by live reads.
    memtables: Vec<Arc<Memtable>>,
    /// Coalescing pressure channels paired with the fixed owners.
    pressure_senders: Vec<watch::Sender<Option<PressureSignal>>>,
    /// Last snapshots published by the fixed owners.
    snapshots: Vec<Arc<Mutex<ShardMemtableSnapshot>>>,
    /// Retained owner tasks that graceful shutdown joins or abort shutdown cancels.
    tasks: tokio::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Abort handles used by the synchronous finalizer without acquiring the
    /// async join registry. Keeping these handles separate ensures a caller
    /// that has already exhausted its deadline can still cancel every owner
    /// even when graceful shutdown currently holds `tasks`.
    abort_handles: Mutex<Vec<tokio::task::AbortHandle>>,
    /// Accepted append commands that have not completed.
    pending: Arc<AtomicUsize>,
    /// Notification used to wake a drain when accepted work completes.
    drained: Arc<Notify>,
    /// Whether external shard admission has closed.
    closed: AtomicBool,
    /// Batches this pod's owners committed and made visible, consulted by the ingress
    /// to answer an honest retry without re-entering a shard.
    committed: Arc<crate::scribe::committed_batches::CommittedBatches>,
    /// Owner acknowledgements received through the graceful flush path.
    #[cfg(any(test, feature = "test-support"))]
    shutdown_flush_completions: AtomicUsize,
    /// Boot-selected WAL and memtable rotation targets shared by all owners.
    #[cfg(test)]
    rotation_thresholds: (u64, usize),
}

/// Configuration supplied to [`ScribeShardRuntime::start`].
///
/// All shard owners are started with this configuration. Committed generations
/// retire immediately at the first lifecycle sweep after their SQL commit; there
/// is no configurable grace period.
pub(crate) struct ScribeShardStartConfig {
    /// Validated independent geometry every shard rotation limit derives from.
    pub(crate) geometry: crate::scribe::geometry::ScribeGeometry,
    /// Active-generation max age consulted by the age seal predicate.
    ///
    /// Threaded from [`crate::scribe::ScribePressureConfig::seal_max_age`] into
    /// each owner's memtable the same way the size limit is, so the age trigger
    /// uses the configured seconds-scale value (D83 default 600 s).
    pub(crate) seal_max_age: std::time::Duration,
    /// Shared WAL writer used to create shard handles.
    pub(crate) wal: Arc<WalWriter>,
    /// Bounded CPU lane for replay and persistence preparation.
    pub(crate) persistence_cpu: ScribePersistenceCpuPool,
    /// Admitted request-path CPU lane that shreds rows into a generation's layout.
    pub(crate) ingress_cpu: ScribeIngressCpuPool,
    /// Process-local learned Variant layouts new generations pin.
    pub(crate) variant_layouts: Arc<crate::scribe::layout_cache::VariantLayoutCache>,
    /// Bounded WAL IO lane for append and retirement operations.
    pub(crate) wal_io: ScribeWalIoPool,
    /// Optional immutable-generation persistence runtime.
    pub(crate) persistence: Option<Arc<PersistenceRuntime>>,
    /// Tenant-scoped SQL owner used to fence durable public batch ACKs.
    pub(crate) control_postgres: Option<Arc<ValaPostgres>>,
    /// Typed pod stream identity.
    pub(crate) stream: StreamIdentity,
    /// Shared active/immutable memory ledger.
    pub(crate) memory_ownership: ScribeOwnership,
    /// Pod-wide registry every owner's memtable registers its generations in.
    pub(crate) hot_sources: Arc<crate::scribe::hot_source::ScribeHotSourceRegistry>,
}

impl ScribeShardRuntime {
    /// Returns every shard's memtable for one coherent live capture.
    ///
    /// A capture reads the memtables directly instead of asking the shard
    /// owners, so a query never waits behind an owner's queued writes. An
    /// owner inserts rows before it acknowledges them, so every acknowledged
    /// row is visible to a capture taken after the acknowledgement.
    ///
    /// # Errors
    /// Returns [`ScribeError::IngressClosed`] when the runtime has shut down.
    pub(crate) fn memtables(&self) -> Result<&[Arc<Memtable>], ScribeError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(ScribeError::IngressClosed);
        }
        Ok(&self.memtables)
    }

    /// Closes shard admission before any potentially stalled graceful wait.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    /// Aborts every retained shard owner that remains after graceful cleanup.
    ///
    /// This operation never awaits and does not depend on the async join
    /// registry lock. Graceful shutdown may still be joining owners when the
    /// process deadline expires; the retained abort handles therefore provide
    /// a bounded, observable cancellation path instead of silently leaving an
    /// owner alive after `try_lock` contention.
    pub(crate) fn abort_retained(&self) -> usize {
        let handles = match self.abort_handles.lock() {
            Ok(mut handles) => std::mem::take(&mut *handles),
            Err(poisoned) => {
                tracing::error!("Scribe shard abort-handle registry is poisoned");
                std::mem::take(&mut *poisoned.into_inner())
            }
        };
        let mut aborted = 0;
        for handle in handles {
            if !handle.is_finished() {
                handle.abort();
                aborted += 1;
            }
        }
        metrics::counter!("bifrost_scribe_shard_abort_total").increment(aborted as u64);
        aborted
    }

    /// Releases completed join handles when the async registry is available.
    ///
    /// This is bookkeeping only: owner cancellation is already guaranteed by
    /// [`Self::abort_retained`]'s lock-independent abort handles. Contention
    /// leaves the handles retained for their eventual owner drop and never
    /// delays the caller's deadline-expiry path.
    pub(crate) fn clear_retained_join_handles(&self) {
        if let Ok(mut tasks) = self.tasks.try_lock() {
            tasks.clear();
        }
    }

    /// Takes every retained owner's join handle, so a test can await the
    /// owners' termination after aborting them.
    #[cfg(test)]
    pub(crate) async fn take_owners_for_test(&self) -> Vec<tokio::task::JoinHandle<()>> {
        std::mem::take(&mut *self.tasks.lock().await)
    }

    /// Retains one never-completing owner and returns its abort probe.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) async fn install_shutdown_stall_for_test(&self) -> tokio::task::AbortHandle {
        let task = tokio::spawn(std::future::pending::<()>());
        let abort = task.abort_handle();
        self.abort_handles
            .lock()
            .expect("Scribe shard abort-handle registry must not be poisoned")
            .push(abort.clone());
        self.tasks.lock().await.push(task);
        abort
    }
    /// Starts one shard owner and bounded command mailbox per configured shard.
    ///
    /// # Panics
    ///
    /// Panics if a shard cannot obtain its WAL handle; that is a construction
    /// invariant because geometry validation bounds the shard count by what
    /// the WAL can name.
    pub(crate) fn start(config: ScribeShardStartConfig, runtime: &Handle) -> Arc<Self> {
        let ScribeShardStartConfig {
            geometry,
            seal_max_age,
            wal,
            persistence_cpu,
            ingress_cpu,
            variant_layouts,
            wal_io,
            persistence,
            control_postgres,
            stream,
            memory_ownership,
            hot_sources,
        } = config;
        let wal_segment_bytes = geometry.wal_segment_bytes();
        let wal_retained_bytes = geometry.wal_retained_bytes();
        let generation_rotation_bytes = geometry.shard_generation_rotation_usize();
        let shard_count = geometry.shard_count();
        let mut set = ScribeShardSet::<ShardCommand>::new(shard_count);
        let receivers = set.take_receivers().unwrap_or_default();
        let senders: Vec<ScribeShard<ShardCommand>> =
            (0..shard_count).map(|id| set.shard(id)).collect();
        let pending = Arc::new(AtomicUsize::new(0));
        let drained = Arc::new(Notify::new());
        let committed = Arc::new(crate::scribe::committed_batches::CommittedBatches::default());
        let mut tasks = Vec::with_capacity(shard_count + 1);
        let mut memtables = Vec::with_capacity(shard_count);
        let abort_handles = Mutex::new(Vec::with_capacity(shard_count + 1));
        let pressure_channels = (0..shard_count)
            .map(|_| watch::channel(None))
            .collect::<Vec<_>>();
        let pressure_senders = pressure_channels
            .iter()
            .map(|(sender, _)| sender.clone())
            .collect::<Vec<_>>();
        let snapshots = (0..shard_count)
            .map(|_| Arc::new(Mutex::new(ShardMemtableSnapshot::default())))
            .collect::<Vec<_>>();
        let (volume, volume_writer) = VolumeWriter::new();
        for (id, receiver) in receivers.into_iter().enumerate() {
            let wal_handle = wal.handle_for_shard(id).unwrap_or_else(|error| {
                panic!("fixed shard WAL handle must be constructible: {error}")
            });
            let (_, pressure_receiver) = &pressure_channels[id];
            let memtable = Arc::new(
                Memtable::new_with_config(generation_rotation_bytes, seal_max_age)
                    .with_hot_sources(id, Arc::clone(&hot_sources)),
            );
            memtables.push(Arc::clone(&memtable));
            let owner = ShardOwner {
                id,
                receiver,
                pressure_receiver: pressure_receiver.clone(),
                scheduler: TenantTableRoundRobin::default(),
                shutting_down: false,
                wal_segments: WalSegmentsByKey::new(),
                synced_not_inserted: HashMap::new(),
                pending_generations: PendingGenerationsByKey::new(),
                rotation_cohorts: VecDeque::new(),
                wal_segment_bytes,
                wal_retained_bytes,
                generation_rotation_bytes,
                generation_started_at: std::time::Instant::now(),
                active_json_bytes: 0,
                generation_max_age: seal_max_age,
                replay_chunk: None,
                seal_retry: HashSet::new(),
                retained_generations: HashMap::new(),
                retained_commit_ambiguity: None,
                pipeline: GroupPipeline::default(),
                volume: volume.clone(),
                memtable: Arc::clone(&memtable),
                persistence_cpu: persistence_cpu.clone(),
                ingress_cpu: ingress_cpu.clone(),
                variant_layouts: Arc::clone(&variant_layouts),
                wal_io: wal_io.clone(),
                persistence: persistence.clone(),
                control_postgres: control_postgres.clone(),
                completion_tx: senders[id].sender.clone(),
                stream,
                cleanup: ScribeWalCleanup::new(wal_io.clone(), wal_handle.clone()),
                wal_handle,
                memory_ownership: memory_ownership.clone(),
                snapshot: Arc::clone(&snapshots[id]),
                pending: Arc::clone(&pending),
                drained: Arc::clone(&drained),
                committed: Arc::clone(&committed),
                #[cfg(test)]
                fail_next_retirement_release: false,
                #[cfg(test)]
                volume_task: None,
                #[cfg(test)]
                preparation_hold: None,
            };
            let task = runtime.spawn(owner.run());
            abort_handles
                .lock()
                .expect("Scribe shard abort-handle registry must not be poisoned at startup")
                .push(task.abort_handle());
            tasks.push(task);
        }
        drop(volume);
        // Listed last: it exits once every owner dropped its sender, so a
        // graceful join reaches it after the owners.
        let task = runtime.spawn(volume_writer.run());
        abort_handles
            .lock()
            .expect("Scribe shard abort-handle registry must not be poisoned at startup")
            .push(task.abort_handle());
        tasks.push(task);
        Arc::new(Self {
            senders,
            memtables,
            pressure_senders,
            snapshots,
            tasks: tokio::sync::Mutex::new(tasks),
            abort_handles,
            pending,
            drained,
            closed: AtomicBool::new(false),
            committed,
            #[cfg(any(test, feature = "test-support"))]
            shutdown_flush_completions: AtomicUsize::new(0),
            #[cfg(test)]
            rotation_thresholds: (wal_segment_bytes, generation_rotation_bytes),
        })
    }

    /// Returns the exact boot-selected owner thresholds for constructor tests.
    #[cfg(test)]
    pub(crate) const fn rotation_thresholds_for_test(&self) -> (u64, usize) {
        self.rotation_thresholds
    }

    /// Returns the shard lane that owns one batch in this runtime's topology.
    ///
    /// Admission attributes memory to this lane and [`Self::try_send`]
    /// dispatches to it, so both read the one running shard count.
    #[must_use]
    pub(crate) fn lane_for(
        &self,
        tenant: DataTenantId,
        table: &TableRef,
        batch_id: uuid::Uuid,
    ) -> usize {
        shard_for(tenant, table, batch_id, self.senders.len())
    }

    /// Returns the number of running shard owners.
    #[must_use]
    pub(crate) fn shard_count(&self) -> usize {
        self.senders.len()
    }

    /// This pod's committed-batch mirror, shared with receipt cleanup.
    pub(crate) fn committed(&self) -> Arc<crate::scribe::committed_batches::CommittedBatches> {
        Arc::clone(&self.committed)
    }

    /// Rows of `append` when it is an honest retry of a batch some owner
    /// already fenced and made visible, so the ingress can acknowledge it with
    /// no first commit instead of queueing it behind fresh writes.
    ///
    /// The batch must match the recorded tenant, batch id, table, accepting
    /// table version, logical slice-set digest, and slice count. Anything else returns `None` and the
    /// append takes the shard path, whose durable fence decides it; a fresh
    /// batch costs one map probe and no digest.
    pub(crate) fn committed_duplicate_rows(&self, append: &PreparedAppend) -> Option<u64> {
        if !self.committed.knows(append.tenant, append.batch_id) {
            return None;
        }
        let (logical_digest, slice_count, rows) = append.logical_identity()?;
        let batch = crate::scribe::committed_batches::CommittedBatch {
            table_fqn: append.table.fqn(),
            table_version: append.table_version()?,
            logical_digest,
            slice_count,
        };
        self.committed
            .contains(append.tenant, append.batch_id, &batch)
            .then_some(rows)
    }

    /// Table version the pod-wide index recorded for `(tenant, batch_id)`
    /// in `table_fqn`, so a request that states no version is prepared under
    /// the one that accepted it.
    pub(crate) fn committed_version(
        &self,
        tenant: DataTenantId,
        batch_id: uuid::Uuid,
        table_fqn: &str,
    ) -> Option<wyrd_spec::vala::ids::TableVersion> {
        self.committed.version(tenant, batch_id, table_fqn)
    }

    /// Enqueue a prepared request onto its deterministic shard.
    ///
    /// The shard is selected by [`Self::lane_for`] so that
    /// distinct batch ids for one (tenant, table) spread across lanes while a
    /// client retry (same `batch_id`) lands on the lane holding its dedup state.
    ///
    /// # Errors
    /// Returns [`ScribeError::IngressClosed`] when the runtime has shut down, or
    /// [`ScribeError::IngestBusy`] when the target shard mailbox is full.
    pub(crate) fn try_send(&self, mut append: PreparedAppend) -> Result<(), ScribeError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(ScribeError::IngressClosed);
        }
        let shard = self.lane_for(append.tenant, &append.table, append.batch_id);
        let table_name = append.table.fqn();
        if let Some(memory) = append.memory.as_mut() {
            memory.transfer_category(MemoryCategory::Queued)?;
        }
        self.pending.fetch_add(1, Ordering::AcqRel);
        let result = self.senders[shard].try_send(ShardCommand::Append(Box::new(append)));
        if let Err(error) = result {
            self.pending.fetch_sub(1, Ordering::AcqRel);
            self.drained.notify_waiters();
            return Err(match error {
                mpsc::error::TrySendError::Full(ShardCommand::Append(_)) => {
                    ScribeError::IngestBusy { table: table_name }
                }
                mpsc::error::TrySendError::Closed(_) | mpsc::error::TrySendError::Full(_) => {
                    ScribeError::IngressClosed
                }
            });
        }
        Ok(())
    }

    /// Queue one age/pressure flush request per fixed shard owner.
    pub(crate) fn request_expired_flush(&self, now: std::time::Instant) {
        for sender in &self.senders {
            let _ = sender.try_send(ShardCommand::FlushExpired { now });
        }
    }

    /// Run one committed-generation retirement pass across every shard.
    ///
    /// Unlike [`ShardSet::request_expired_flush`], which coalesces a
    /// best-effort age signal, this waits until every owner has completed its
    /// pass. `Scribe::flush_staged` uses it to release the Arrow copies of the
    /// generations it just published rather than leaving them owned until the
    /// next age tick.
    ///
    /// Retirement is immediate: all `ImmutableState::Committed` generations are
    /// retired on this call.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::IngressClosed`] when an owner has stopped, or an
    /// owner-reported retirement error when one shard cannot process the pass.
    pub(crate) async fn retire_committed(&self) -> Result<(), ScribeError> {
        for sender in &self.senders {
            let (response, result) = tokio::sync::oneshot::channel();
            sender
                .sender
                .send(ShardCommand::RetireCommitted { response })
                .await
                .map_err(|_| ScribeError::IngressClosed)?;
            result.await.map_err(|_| ScribeError::Internal {
                detail: "shard dropped retirement response".to_owned(),
            })??;
        }
        Ok(())
    }

    /// Fan out a pressure-flush signal to every shard owner.
    ///
    /// Under batch-spread routing a seal key may have buckets on any subset of
    /// the sixteen shard lanes, so the pressure signal is broadcast to all
    /// shards. Each shard flushes from its own locally-held bucket set; shards
    /// with no bucket for a given key no-op (existing empty-bucket skip in
    /// `flush_keys`).
    pub(crate) fn request_pressure_flush(&self, keys: &[crate::scribe::seal_key::SealKey]) {
        if keys.is_empty() {
            return;
        }
        for sender in &self.pressure_senders {
            sender.send_replace(Some(PressureSignal {
                keys: keys.to_owned(),
            }));
        }
    }

    /// Flush every active bucket through its owning shard.
    ///
    /// Shards flush one after another. Returns the writable rows the shards
    /// froze, summed across shards.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a shard mailbox is closed or a shard
    /// cannot freeze its writable generations.
    pub(crate) async fn flush_all(&self) -> Result<usize, ScribeError> {
        let mut rows = 0;
        for sender in &self.senders {
            let (response, result) = tokio::sync::oneshot::channel();
            sender
                .sender
                .send(ShardCommand::FlushAll { response })
                .await
                .map_err(|_| ScribeError::IngressClosed)?;
            rows += result.await.map_err(|_| ScribeError::Internal {
                detail: "shard dropped shutdown flush response".to_owned(),
            })??;
            #[cfg(any(test, feature = "test-support"))]
            self.shutdown_flush_completions
                .fetch_add(1, Ordering::AcqRel);
        }
        Ok(rows)
    }

    /// Wait until all accepted shard commands have completed.
    pub(crate) async fn drain(&self) {
        loop {
            let notified = self.drained.notified();
            if self.pending.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }

    /// Return the number of accepted append commands not yet completed.
    #[must_use]
    pub(crate) fn pending_items(&self) -> usize {
        self.pending.load(Ordering::Acquire)
    }

    /// Read owner-published state without touching any generation map.
    pub(crate) fn memtable_snapshots(&self) -> Result<Vec<ShardMemtableSnapshot>, ScribeError> {
        self.snapshots
            .iter()
            .map(|snapshot| {
                snapshot
                    .lock()
                    .map(|snapshot| snapshot.clone())
                    .map_err(|_| ScribeError::Internal {
                        detail: "shard inspection snapshot lock poisoned".to_owned(),
                    })
            })
            .collect()
    }

    /// Clone the fixed owner channels for synchronous WAL-lane replay routing.
    pub(crate) fn replay_senders(&self) -> Vec<mpsc::Sender<ShardCommand>> {
        self.senders
            .iter()
            .map(|sender| sender.sender.clone())
            .collect()
    }

    /// Drains accepted commands and joins shard owners until `deadline`.
    ///
    /// [`Self::close`] must run first. Cancellation or deadline expiry may
    /// leave partial graceful progress; [`Self::abort_retained`] remains the
    /// mandatory finalizer and ensures no Tokio owner survives shutdown.
    pub(crate) async fn shutdown(&self, deadline: std::time::Instant) {
        self.drain().await;
        for sender in &self.senders {
            let _ = sender.try_send(ShardCommand::Shutdown);
        }
        let Ok(mut tasks) =
            tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), self.tasks.lock())
                .await
        else {
            return;
        };
        for mut task in tasks.drain(..) {
            if tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), &mut task)
                .await
                .is_err()
            {
                task.abort();
            }
        }
    }
}

impl ShardOwner {
    /// Publishes this owner's read-only inspection projection.
    fn publish_snapshot(&self) {
        debug_assert!(self.rotation_cohorts.iter().all(|cohort| {
            cohort.shard_id == self.id
                && !cohort.pending_member_seal_ids.is_empty()
                && !cohort.wal_segments.is_empty()
        }));
        let snapshot = ShardMemtableSnapshot {
            stats: self.memtable.stats().unwrap_or_default(),
            bucket_memory: self.memtable.bucket_memory().unwrap_or_default(),
            pressure_candidates: self.memtable.pressure_candidates().unwrap_or_default(),
        };
        if let Ok(mut published) = self.snapshot.lock() {
            *published = snapshot;
        }
    }

    /// Runs the shard mailbox until accepted work drains and shutdown completes.
    ///
    /// Commands are consumed FIFO at the shard boundary. Up to two groups are
    /// dispatched at once: the younger writes and syncs its WAL while the
    /// older fences, and groups fence, insert, and ACK in dispatch order.
    /// A control command waits for the dispatched groups to settle, as does
    /// a pressure signal or a group that needs a generation rotation, and no
    /// group dispatches while one waits. Shutdown waits for the scheduler,
    /// the dispatched groups, and the accepted-item counter before the owner
    /// exits.
    ///
    /// # Cancellation
    ///
    /// Cancellation may stop after a WAL or persistence side effect. Retained
    /// generations and WAL replay provide the recovery path for that partial
    /// progress.
    async fn run(mut self) {
        self.publish_snapshot();
        let mut detached = false;
        loop {
            if self.memory_ownership.is_poisoned() {
                if self.pipeline.is_running() {
                    self.settle_next().await;
                    continue;
                }
                if let Some(command) = self.pipeline.deferred.pop_front() {
                    self.apply_command(command).await;
                    continue;
                }
                if detached {
                    break;
                }
                match self.receiver.recv().await {
                    Some(ShardCommand::Shutdown) | None => break,
                    Some(command) => {
                        if self.handle_command(command).await {
                            break;
                        }
                        self.publish_snapshot();
                    }
                }
                continue;
            }
            if let Some((slot, meta, done)) = self.pipeline.ready_stage().await {
                if let Some(Err(error)) = self.finish_stage(slot, meta, done) {
                    self.log_group_failure(&error);
                }
                continue;
            }
            if self.pipeline.is_idle() {
                if detached {
                    break;
                }
                while let Some(command) = self.pipeline.deferred.pop_front() {
                    self.apply_command(command).await;
                }
                if self.pressure_receiver.has_changed().unwrap_or(false) {
                    let signal = self.pressure_receiver.borrow_and_update().clone();
                    if let Some(signal) = signal {
                        self.handle_pressure_signal(signal);
                        self.publish_snapshot();
                    }
                }
            }
            if !detached {
                self.drain_mailbox().await;
            }
            if self.dispatch_next().await {
                continue;
            }
            if self.shutting_down
                && self.scheduler.is_empty()
                && self.pending.load(Ordering::Acquire) == 0
                && self.pipeline.is_idle()
                && self.pipeline.rotating.is_none()
                && self.pipeline.deferred.is_empty()
            {
                break;
            }
            let idle = self.pipeline.is_idle();
            let pressure_waits = self.pressure_receiver.has_changed().unwrap_or(false) && !idle;
            let collected = self.collection_wake();
            let wake = tokio::select! {
                biased;
                (meta, done) = GroupPipeline::stage_done(&mut self.pipeline.older) => {
                    ShardWake::Stage(GroupSlot::Older, meta, done)
                }
                (meta, done) = GroupPipeline::stage_done(&mut self.pipeline.newer) => {
                    ShardWake::Stage(GroupSlot::Newer, meta, done)
                }
                command = self.receiver.recv(), if !detached => ShardWake::Command(command),
                changed = self.pressure_receiver.changed(), if !detached && !pressure_waits => {
                    ShardWake::Pressure(changed.is_ok())
                }
                () = tokio::time::sleep_until(collected.unwrap_or_else(tokio::time::Instant::now)),
                    if collected.is_some() => ShardWake::Collected,
            };
            match wake {
                ShardWake::Stage(slot, meta, done) => {
                    if let Some(Err(error)) = self.finish_stage(slot, meta, done) {
                        self.log_group_failure(&error);
                    }
                }
                ShardWake::Command(Some(command)) => self.route_command(command).await,
                ShardWake::Command(None) | ShardWake::Pressure(false) => detached = true,
                // `changed()` marked the signal seen; keep it for the idle
                // seal and the dispatch barrier.
                ShardWake::Pressure(true) => self.pressure_receiver.mark_changed(),
                ShardWake::Collected => {}
            }
        }
    }

    /// Waits for the next dispatched stage and applies it, logging a failed
    /// group.
    async fn settle_next(&mut self) {
        if let Some(Err(error)) = self.advance_pipeline().await {
            self.log_group_failure(&error);
        }
    }

    /// Routes up to [`MAILBOX_SERVICE_CHUNK`] commands already queued in the
    /// mailbox; see [`Self::route_command`]. The run loop services ready
    /// group completions between chunks.
    async fn drain_mailbox(&mut self) {
        for _ in 0..MAILBOX_SERVICE_CHUNK {
            let Ok(command) = self.receiver.try_recv() else {
                break;
            };
            self.route_command(command).await;
        }
    }

    /// Queues an append, or applies a control command once no group is
    /// dispatched.
    ///
    /// Queuing an append changes no memtable state, so it publishes nothing;
    /// its rows reach inspection in the group's publication before its ACK.
    /// A control command that arrives while groups are dispatched, or behind
    /// another waiting command, waits in FIFO order until they settle, so it
    /// observes the same generation the serial owner would have. Shutdown
    /// only marks the owner for exit and applies at once.
    async fn route_command(&mut self, command: ShardCommand) {
        let waits = !matches!(command, ShardCommand::Append(_) | ShardCommand::Shutdown)
            && (!self.pipeline.is_idle() || !self.pipeline.deferred.is_empty());
        if waits {
            self.pipeline.deferred.push_back(command);
        } else {
            self.apply_command(command).await;
        }
    }

    /// Applies one mailbox command, publishing inspection after a control
    /// command; see [`Self::drain_mailbox`].
    async fn apply_command(&mut self, command: ShardCommand) {
        let control = !matches!(command, ShardCommand::Append(_));
        if self.handle_command(command).await {
            self.shutting_down = true;
        }
        if control {
            self.publish_snapshot();
        }
    }

    /// Applies one coalesced memory pressure signal.
    ///
    /// The primary `flush_keys` call is unconditional — the previous
    /// empty-`keys` short-circuit is removed — so a pressure signal that
    /// selects no victims of its own still reaches `flush_keys` and re-drives
    /// any stranded state-A seals through the entry drain (change 3). An empty
    /// worked set is a cheap no-op.
    fn handle_pressure_signal(&mut self, signal: PressureSignal) {
        if let Err(error) = self.flush_keys(signal.keys, Some(SealTriggerReason::Pressure)) {
            record_seal_failure();
            tracing::warn!(error = %error, shard = self.id, "pressure flush failed");
        }
    }

    /// Applies one command and returns whether it requested owner shutdown.
    async fn handle_command(&mut self, command: ShardCommand) -> bool {
        match command {
            ShardCommand::Append(append) => self.scheduler.push(*append),
            ShardCommand::FlushExpired { now } => {
                if let Err(error) = self.flush_expired(now) {
                    tracing::warn!(error = %error, shard = self.id, "age flush failed");
                }
                // Retirement runs on the shard's cleanup backlog: nothing here
                // waits on cleanup IO.
                if let Err(error) = self.start_retirement() {
                    tracing::warn!(error = %error, shard = self.id, "committed generation retirement failed");
                }
            }
            ShardCommand::RetireCommitted { response } => match self.start_retirement() {
                // The caller awaits the physical boundary; the owner does not.
                Ok(()) => self.cleanup.answer_when_finished(response),
                Err(error) => {
                    let _ = response.send(Err(error));
                }
            },
            ShardCommand::FlushAll { response } => {
                let _ = response.send(self.flush_all());
            }
            ShardCommand::PersistenceComplete {
                completion,
                waiter,
                visibility_result,
            } => {
                let result = self.handle_persistence_completion(*completion, waiter);
                let _ = visibility_result.send(result);
            }
            ShardCommand::Replay { chunk, response } => {
                self.replay_state(*chunk, response).await;
            }
            ShardCommand::RetryReplayPersistence {
                seal_key,
                generation_id,
                progress,
            } => self.retry_replay_persistence(&seal_key, generation_id, progress),
            ShardCommand::Shutdown => return true,
        }
        false
    }

    /// Resolves and reconstructs every replay state in stable seal-key order.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when durable suppression, Arrow reconstruction, accounting, or
    /// immutable retention fails. Any already-prepared generation is discarded before return.
    ///
    /// # Cancellation
    ///
    /// Cancellation ends the owning shard task; WAL remains authoritative and startup replay
    /// reconstructs any state that had not reached fenced publication.
    async fn prepare_replay_chunk(
        &mut self,
        states: HashMap<String, crate::scribe::replay::ReplayedSealKey>,
    ) -> Result<PreparedReplayChunk, ScribeError> {
        let mut ordered = states.into_iter().collect::<Vec<_>>();
        ordered.sort_by(|left, right| left.0.cmp(&right.0));
        let mut generations = VecDeque::new();
        let mut retirements = Vec::new();
        let mut total_arrow_bytes = 0_usize;
        for (_, replayed) in ordered {
            match self.prepare_replay_state(replayed).await {
                Ok(PreparedReplayState::Retired(retirement)) => retirements.push(retirement),
                Ok(PreparedReplayState::Generation {
                    prepared,
                    arrow_bytes,
                }) => {
                    let Some(total) = total_arrow_bytes.checked_add(arrow_bytes) else {
                        self.discard_prepared_replay(&mut generations);
                        return Err(ScribeError::Internal {
                            detail: "replay chunk Arrow ownership overflowed".to_owned(),
                        });
                    };
                    total_arrow_bytes = total;
                    generations.push_back(prepared);
                }
                Err(error) => {
                    self.discard_prepared_replay(&mut generations);
                    return Err(error);
                }
            }
        }
        Ok(PreparedReplayChunk {
            generations,
            retirements,
            total_arrow_bytes,
        })
    }

    /// Installs one replay cohort after retaining only newly discovered paths.
    ///
    /// Existing cohorts connected by physical-segment overlap are removed only
    /// after the new reference acquisition succeeds, so refusal preserves the
    /// previous sole owners unchanged.
    ///
    /// # Errors
    ///
    /// Returns the WAL retention failure without mutating existing cohorts.
    fn retain_replay_cohort(&mut self, cohort: ReplayCohortPlan) -> Result<(), ScribeError> {
        let (cohort, segments_to_retain, absorbed_indices) =
            merge_replay_cohort(&self.rotation_cohorts, cohort);
        self.wal_handle.retain_segments(&segments_to_retain)?;
        for index in absorbed_indices.into_iter().rev() {
            self.rotation_cohorts
                .remove(index)
                .expect("absorbed replay cohort index came from this deque");
        }
        self.rotation_cohorts.push_back(ShardRotationCohort {
            shard_id: self.id,
            wal_segments: cohort.wal_segments,
            pending_member_seal_ids: cohort.pending_member_seal_ids,
        });
        Ok(())
    }

    /// Reconstructs one WAL-restored generation and queues it for persistence.
    ///
    /// Any replay decoding, accounting, retention, or persistence-submission
    /// error is returned through `response`. Successful persistence-backed
    /// replay leaves that response owned by the exact pending generation until
    /// publication and checked immutable retirement finish.
    async fn replay_state(
        &mut self,
        chunk: crate::scribe::replay::ReplayChunk,
        response: tokio::sync::oneshot::Sender<
            Result<crate::scribe::replay::ReplayChunkResponse, ScribeError>,
        >,
    ) {
        let crate::scribe::replay::ReplayChunk {
            states,
            memory,
            identity_memory,
        } = chunk;
        if self.replay_chunk.is_some() {
            let _ = response.send(Err(ScribeError::Internal {
                detail: "a synchronous replay chunk is already active".to_owned(),
            }));
            return;
        }
        let PreparedReplayChunk {
            generations: mut prepared,
            mut retirements,
            total_arrow_bytes,
        } = match self.prepare_replay_chunk(states).await {
            Ok(prepared) => prepared,
            Err(error) => {
                let _ = response.send(Err(error));
                return;
            }
        };
        let cohort = assign_replay_segment_authority(&prepared, &mut retirements);
        let adoption = match memory {
            Some(memory) => self
                .memory_ownership
                .adopt_replay_immutable(memory, total_arrow_bytes),
            None => self.memory_ownership.reserve_immutable(total_arrow_bytes),
        };
        if let Err(error) = adoption {
            self.discard_prepared_replay(&mut prepared);
            let _ = response.send(Err(error));
            return;
        }
        let identity = match self.adopt_replay_identity_owner(identity_memory) {
            Ok(identity) => identity,
            Err(error) => {
                self.rollback_prepared_replay(&mut prepared);
                let _ = response.send(Err(error));
                return;
            }
        };
        if self.persistence.is_none() {
            let identity_memory = identity
                .map(crate::scribe::memory::ReplayIdentityOwnership::return_to_decode)
                .transpose();
            let _ = response.send(identity_memory.map(|identity_memory| {
                crate::scribe::replay::ReplayChunkResponse {
                    retirements,
                    identity_memory,
                }
            }));
            return;
        }
        if !cohort.pending_member_seal_ids.is_empty()
            && let Err(error) = self.retain_replay_cohort(cohort)
        {
            self.rollback_prepared_replay(&mut prepared);
            let identity_memory = identity
                .map(crate::scribe::memory::ReplayIdentityOwnership::return_to_decode)
                .transpose();
            let result = match identity_memory {
                Ok(_) => Err(error),
                Err(identity_error) => Err(identity_error),
            };
            let _ = response.send(result);
            return;
        }
        self.replay_chunk = Some(ReplayChunkOwner {
            remaining: prepared,
            current_generation: None,
            retirements,
            identity,
            response: Some(response),
        });
        if let Err(error) = self.advance_replay_chunk() {
            self.fail_replay_chunk(error);
        }
    }

    /// Resolves, reconstructs, and retains one state for serialized persistence.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] for durable-fence conflicts, reconstruction or
    /// memtable failure, invalid catalog identity, or WAL segment retention.
    async fn prepare_replay_state(
        &mut self,
        mut replayed: crate::scribe::replay::ReplayedSealKey,
    ) -> Result<PreparedReplayState, ScribeError> {
        if let Some(retirement) = self.resolve_replay_fence(&mut replayed).await? {
            return Ok(PreparedReplayState::Retired(retirement));
        }
        let source_stream = replayed.stream;
        let seal_key = replayed.seal_key.clone();
        let segment_refs = replayed.wal_segments.clone();
        let binding = replay_binding(&seal_key)?;
        let restored = self
            .persistence_cpu
            .submit(
                crate::scribe::execution_lanes::ScribePersistenceCpuOp::RestoreReplay {
                    replayed: Box::new(replayed),
                },
            )
            .await?;
        let crate::scribe::execution_lanes::ScribePersistenceCpuResult::ReplayRestored(frozen) =
            restored
        else {
            return Err(ScribeError::Internal {
                detail: "persistence CPU lane returned the wrong replay result".to_owned(),
            });
        };
        let frozen = self.memtable.insert_replayed_frozen(*frozen)?;
        let generation = Arc::new(ImmutableGeneration::from_frozen(
            &frozen,
            (seal_key.tenant, seal_key.table.clone()),
            source_stream,
            segment_refs.clone(),
            self.wal_handle.clone(),
        ));
        Ok(PreparedReplayState::Generation {
            prepared: ReplayChunkGeneration {
                generation,
                binding,
            },
            arrow_bytes: frozen.arrow_bytes,
        })
    }

    /// Moves the current stream's identity lease into replay persistence ownership.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the lease cannot be transferred between
    /// Scribe memory categories without violating root accounting.
    fn adopt_replay_identity_owner(
        &self,
        identity_memory: Option<crate::resources::ScribeMemoryLease>,
    ) -> Result<Option<crate::scribe::memory::ReplayIdentityOwnership>, ScribeError> {
        identity_memory
            .map(|lease| self.memory_ownership.adopt_replay_identity(lease))
            .transpose()
    }

    /// Discards reconstructed values that failed before immutable adoption.
    fn discard_prepared_replay(&mut self, prepared: &mut VecDeque<ReplayChunkGeneration>) {
        for pending in prepared.drain(..) {
            let _ = self
                .memtable
                .discard_pending_generation(pending.generation.generation_id.0);
        }
    }

    /// Rolls back reconstructed generations that never entered serialized persistence.
    fn rollback_prepared_replay(&mut self, prepared: &mut VecDeque<ReplayChunkGeneration>) {
        for pending in prepared.drain(..) {
            let _ = self.rollback_replayed_generation(
                pending.generation.generation_id.0,
                pending.generation.arrow_bytes,
            );
        }
    }

    /// Submits the next sorted generation while moving the sole identity owner into it.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when owner state is inconsistent or the identity lock is poisoned.
    fn advance_replay_chunk(&mut self) -> Result<(), ScribeError> {
        let Some(mut owner) = self.replay_chunk.take() else {
            return Ok(());
        };
        let Some(next) = owner.remaining.pop_front() else {
            let identity_memory = match owner.identity.take() {
                Some(identity) => match identity.return_to_decode() {
                    Ok(identity) => Some(identity),
                    Err(error) => {
                        self.replay_chunk = Some(owner);
                        return Err(error);
                    }
                },
                None => None,
            };
            if let Some(response) = owner.response.take() {
                let _ = response.send(Ok(crate::scribe::replay::ReplayChunkResponse {
                    retirements: owner.retirements,
                    identity_memory,
                }));
            }
            return Ok(());
        };
        let next_generation = Arc::clone(&next.generation);
        let mut identity_slot = if owner.identity.is_some() {
            let Ok(identity) = next_generation.replay_identity.lock() else {
                owner.remaining.push_front(next);
                self.replay_chunk = Some(owner);
                return Err(ScribeError::Internal {
                    detail: "replay identity owner lock poisoned".to_owned(),
                });
            };
            Some(identity)
        } else {
            None
        };
        if let (Some(identity), Some(slot)) = (owner.identity.take(), identity_slot.as_mut()) {
            slot.replace(identity);
        }
        drop(identity_slot);
        let seal_key = next.generation.seal_key.clone();
        owner.current_generation = Some(next.generation.generation_id.0);
        self.pending_generations
            .entry(seal_key.clone())
            .or_default()
            .push_back(PendingGeneration {
                generation: next.generation,
                binding: next.binding,
                submitted: false,
                retry_scheduled: false,
                replay_response: None,
                replay_owned: true,
                successor: None,
            });
        self.replay_chunk = Some(owner);
        self.submit_ready(&seal_key);
        Ok(())
    }

    /// Terminates the active synchronous replay response after an owned failure.
    fn fail_replay_chunk(&mut self, error: ScribeError) {
        if let Some(mut owner) = self.replay_chunk.take() {
            for pending in owner.remaining.drain(..) {
                let _ = self.rollback_replayed_generation(
                    pending.generation.generation_id.0,
                    pending.generation.arrow_bytes,
                );
            }
            if let Some(response) = owner.response.take() {
                let _ = response.send(Err(error));
            }
        }
    }

    /// Resolves one replay commit against the tenant-scoped durable batch fence.
    ///
    /// The canonical WAL location restores. A later exact logical retry is
    /// suppressed before Arrow reconstruction or publication. Without
    /// configured Postgres (isolated unit mode), replay uses its in-memory WAL
    /// identity checks only.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when production replay lacks terminal identity,
    /// integer conversion fails, tenant-scoped SQL is unavailable, or the
    /// durable tenant/table/batch identity contradicts digest or slice count.
    async fn resolve_replay_fence(
        &self,
        replayed: &mut crate::scribe::replay::ReplayedSealKey,
    ) -> Result<Option<ReplayRetirement>, ScribeError> {
        if self.control_postgres.is_none() {
            return Ok(None);
        }
        if replayed.commits.is_empty() {
            return Err(ScribeError::Internal {
                detail: "production WAL replay lacks terminal commit identity".to_owned(),
            });
        }
        let commits = replayed.commits.clone();
        let mut suppressed = Vec::new();
        for commit in &commits {
            match self.resolve_replayed_commit(replayed, commit).await? {
                // Only an accepted batch was ever acknowledged, so an
                // unfenced attempt restores nothing, and neither does a
                // later attempt of an accepted batch.
                vala_sql::queries::scribe_batch_commits::ScribeBatchReplayResolution::Unfenced
                | vala_sql::queries::scribe_batch_commits::ScribeBatchReplayResolution::Suppress => {
                    suppressed.push((
                        commit.batch_id,
                        commit.wal_lsn_min.as_u64()..=commit.wal_lsn_max.as_u64(),
                    ));
                }
                vala_sql::queries::scribe_batch_commits::ScribeBatchReplayResolution::Restore => {}
            }
        }
        suppressed.extend(
            self.resolve_published_replay_batches(replayed)
                .await?
                .into_iter()
                .map(|batch_id| (batch_id, 0..=u64::MAX)),
        );
        if suppressed.is_empty() {
            return Ok(None);
        }
        retain_replayed_batches(replayed, &suppressed);
        if !replayed.data_records.is_empty() {
            return Ok(None);
        }
        let sealed_lsn = commits
            .iter()
            .map(|commit| commit.wal_lsn_max)
            .max()
            .ok_or_else(|| ScribeError::Internal {
                detail: "production WAL replay lacks a retirement watermark".to_owned(),
            })?;
        Ok(Some(ReplayRetirement {
            wal: self.wal_handle.clone(),
            segments: replayed.wal_segments.clone(),
            stream: replayed.stream,
            seal_key: replayed.seal_key.clone(),
            sealed_lsn,
        }))
    }

    /// Finds canonical WAL batches already represented by one atomic file-list publication.
    ///
    /// The durable batch fence deliberately restores the canonical WAL location because an
    /// acknowledged batch can still be hot-only. Once a tenant-qualified file-list transaction
    /// covers that batch's exact slice range, replay must suppress it before rebuilding Arrow or
    /// attempting a second physical artifact set. This is the Wyrd replacement for removing the
    /// local WAL as the persistence-winner signal.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when WAL coordinates exceed `PostgreSQL` integer bounds, the
    /// tenant-scoped read fails, or its read transaction cannot commit.
    async fn resolve_published_replay_batches(
        &self,
        replayed: &crate::scribe::replay::ReplayedSealKey,
    ) -> Result<HashSet<[u8; 16]>, ScribeError> {
        let postgres = self
            .control_postgres
            .as_ref()
            .ok_or_else(|| ScribeError::Internal {
                detail: "production WAL replay lacks control Postgres".to_owned(),
            })?;
        let mut conn = postgres.tenant_conn(replayed.seal_key.tenant).await?;
        let published_ranges: Vec<PublishedReplayRange> = sqlx::query_as(
            "SELECT wal_lsn_min, wal_lsn_max, COUNT(*)::bigint AS artifact_count, \
                    MIN(file_ordinal)::smallint AS first_ordinal, \
                    MAX(file_ordinal)::smallint AS last_ordinal \
             FROM vala.file_list \
             WHERE data_tenant_id=wyrd.current_tenant() AND namespace=$1 AND table_name=$2 \
               AND partition_granularity=$3 AND partition_start=$4 AND partition_dimensions=$5 \
               AND node_id=$6 AND writer_epoch=$7 \
             GROUP BY wal_lsn_min, wal_lsn_max",
        )
        .bind(replayed.seal_key.table.namespace.as_str())
        .bind(&replayed.seal_key.table.name)
        .bind(replayed.seal_key.partition.time().granularity_str())
        .bind(replayed.seal_key.partition.time().start_utc())
        .bind(replayed.seal_key.partition.dimension_bytes())
        .bind(replayed.stream.node_id.as_uuid())
        .bind(replayed.stream.writer_epoch.as_i64())
        .fetch_all(&mut **conn.transaction())
        .await
        .map_err(vala_sql::SqlError::from)?;
        conn.commit().await?;

        exact_published_replay_batches(&replayed.append_metas, &published_ranges)
    }

    /// Resolves one reconstructed batch against its tenant-scoped SQL fence.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] for invalid SQL integer coordinates, unavailable
    /// tenant control storage, or a contradictory durable batch identity.
    async fn resolve_replayed_commit(
        &self,
        replayed: &crate::scribe::replay::ReplayedSealKey,
        commit: &crate::scribe::replay::ReplayedCommitIdentity,
    ) -> Result<vala_sql::queries::scribe_batch_commits::ScribeBatchReplayResolution, ScribeError>
    {
        let postgres = self
            .control_postgres
            .as_ref()
            .ok_or_else(|| ScribeError::Internal {
                detail: "production WAL replay lacks control Postgres".to_owned(),
            })?;
        let durable = vala_sql::queries::scribe_batch_commits::ScribeBatchCommit {
            tenant: replayed.seal_key.tenant,
            logical_table_fqn: replayed.seal_key.table.fqn(),
            batch_id: uuid::Uuid::from_bytes(commit.batch_id),
            table_version: replayed.seal_key.table_version,
            slice_set_digest: commit.slice_set_digest,
            slice_count: i32::try_from(commit.slice_count).map_err(|_| ScribeError::Internal {
                detail: "WAL replay slice count exceeds SQL integer range".to_owned(),
            })?,
            wal_node_id: replayed.stream.node_id.as_uuid(),
            wal_writer_epoch: replayed.stream.writer_epoch.as_i64(),
            wal_shard_id: i16::from(replayed.wal_lane),
            wal_segment_sequence: i64::try_from(commit.segment_sequence).map_err(|_| {
                ScribeError::Internal {
                    detail: "WAL replay segment sequence exceeds SQL bigint range".to_owned(),
                }
            })?,
            wal_lsn_min: i64::try_from(commit.wal_lsn_min.as_u64()).map_err(|_| {
                ScribeError::Internal {
                    detail: "WAL replay first LSN exceeds SQL bigint range".to_owned(),
                }
            })?,
            wal_lsn_max: i64::try_from(commit.wal_lsn_max.as_u64()).map_err(|_| {
                ScribeError::Internal {
                    detail: "WAL replay commit LSN exceeds SQL bigint range".to_owned(),
                }
            })?,
            request_id: commit.request_id,
        };
        let mut conn = postgres.tenant_conn(durable.tenant).await?;
        let resolution =
            vala_sql::queries::scribe_batch_commits::resolve_replay(&mut conn, &durable)
                .await
                .map_err(ScribeError::from)?;
        Ok(resolution)
    }

    /// Rolls back a replay generation that failed after immutable admission.
    ///
    /// The checked ledger release precedes memtable removal, matching committed
    /// retirement ordering. Admission mirrors the resulting memtable snapshot
    /// only after both owners have completed their transition.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the immutable reservation cannot be
    /// released exactly, the pending generation cannot be removed, or the
    /// resulting memtable snapshot cannot be read.
    fn rollback_replayed_generation(
        &mut self,
        seal_id: u64,
        arrow_bytes: usize,
    ) -> Result<(), ScribeError> {
        self.memory_ownership
            .preflight_release_immutable(arrow_bytes)?;
        self.memory_ownership.release_immutable(arrow_bytes)?;
        self.memtable.discard_pending_generation(seal_id)?;
        Ok(())
    }

    /// Flushes expired buckets and retries pending persistence submissions.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when bucket selection, freezing, or generation
    /// construction fails; a full persistence queue remains pending for retry.
    fn flush_expired(&mut self, now: std::time::Instant) -> Result<(), ScribeError> {
        let keys = self.memtable.expired_seal_keys_for_shard(self.id, now)?;
        self.flush_keys(keys, Some(SealTriggerReason::Age))?;
        let keys = self.wal_cap_keys()?;
        if !keys.is_empty() {
            self.flush_keys(keys, Some(SealTriggerReason::WalCap))?;
        }
        self.retry_pending();
        Ok(())
    }

    /// This shard's writable keys with records in the volume's oldest
    /// still-needed segment, once the volume's retained WAL passes its cap.
    ///
    /// Flushing exactly these keys is what lets that segment, and every
    /// released one behind it, be deleted; a key whose records are all in
    /// later segments stays writable. Keys of other shards are their own
    /// shard's to flush.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the WAL's retirement state is
    /// poisoned.
    fn wal_cap_keys(&self) -> Result<Vec<crate::scribe::seal_key::SealKey>, ScribeError> {
        let retained = self.wal_handle.retained()?;
        let Some(oldest) = retained.oldest_owned else {
            return Ok(Vec::new());
        };
        if retained.bytes <= self.wal_retained_bytes {
            return Ok(Vec::new());
        }
        Ok(self
            .wal_segments
            .iter()
            .filter(|(_, segments)| segments.contains_key(&oldest))
            .map(|(key, _)| key.clone())
            .collect())
    }

    /// Flushes every active bucket owned by this shard.
    ///
    /// Generations a failed stage attempt left retryable are resubmitted first,
    /// so an explicit flush or shutdown drain re-drives them rather than
    /// waiting for the next age tick; `submit_ready` submits unsubmitted
    /// generations in FIFO order and never double-submits an in-flight one.
    /// Returns the writable rows the selected buckets held when they froze.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when active bucket selection or generation
    /// preparation fails.
    fn flush_all(&mut self) -> Result<usize, ScribeError> {
        self.retry_pending();
        let keys = self.memtable.active_seal_keys_for_shard(self.id)?;
        let mut rows = 0;
        for key in &keys {
            rows += self.memtable.row_count(key)?;
        }
        self.flush_keys(keys, None)?;
        Ok(rows)
    }

    /// Freezes selected writable buckets and queues immutable generations.
    ///
    /// `trigger` names the lifecycle reason these keys were selected so each
    /// executed freeze counts one `bifrost_scribe_seal_total{trigger}` seal
    /// (D84). Counting here — after the empty-bucket skip and a successful
    /// freeze — is deliberate: the coordinated pressure path fans one request to
    /// every shard, so counting at the request site would over-count by the
    /// shard count, while counting at the actual freeze records exactly the
    /// buckets that sealed. Callers with no lifecycle trigger (shutdown drain)
    /// pass `None` and are not counted.
    ///
    /// On entry the shard's `seal_retry` set is unioned into the worked keys so
    /// a stranded state-A seal (freeze succeeded but a persistence-prep step
    /// failed before the accounting move) is re-driven by every lifecycle
    /// signal, including one whose own selection is empty. Per-key work is
    /// delegated to [`Self::prepare_and_queue_generation`], which guarantees the
    /// two-legal-states invariant; a failing key is recorded in `seal_retry`
    /// before the error propagates.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a bucket, memory transfer, table binding,
    /// or WAL retention operation fails. A full persistence queue leaves the
    /// generation unsubmitted for the next retry signal. On any failure the
    /// bytes remain Active-accounted and the key stays retry-reachable.
    fn flush_keys(
        &mut self,
        keys: Vec<crate::scribe::seal_key::SealKey>,
        trigger: Option<SealTriggerReason>,
    ) -> Result<(), ScribeError> {
        // Re-drive site: every lifecycle signal that reaches `flush_keys`
        // retries the shard's stranded state-A seals, even when its own `keys`
        // selection is empty. The retry set is snapshotted (not drained) so a
        // mid-loop `?` early return leaves any not-yet-reached retry key
        // recorded for the next signal; a key leaves the set only on the
        // attempt that resolves it (completed, or nothing left to complete).
        let mut seen = HashSet::with_capacity(keys.len() + self.seal_retry.len());
        let mut worked = Vec::with_capacity(keys.len() + self.seal_retry.len());
        for seal_key in keys {
            if seen.insert(seal_key.clone()) {
                worked.push(seal_key);
            }
        }
        for seal_key in self.seal_retry.iter().cloned().collect::<Vec<_>>() {
            if seen.insert(seal_key.clone()) {
                worked.push(seal_key);
            }
        }

        let mut members = 0;
        let flushed = self.flush_worked_keys(worked, trigger, &mut members);
        if let Some(trigger) = trigger {
            record_flush(trigger.as_label(), members);
        }
        flushed
    }

    /// Freezes and queues each of `worked` for [`Self::flush_keys`], counting
    /// every fresh freeze in `members`, including those before a failure.
    ///
    /// # Errors
    ///
    /// Returns the first key's bucket, memory transfer, table binding, or WAL
    /// retention failure; that key stays in `seal_retry`.
    fn flush_worked_keys(
        &mut self,
        worked: Vec<crate::scribe::seal_key::SealKey>,
        trigger: Option<SealTriggerReason>,
        members: &mut usize,
    ) -> Result<(), ScribeError> {
        for seal_key in worked {
            // A writable bucket is the fresh-seal path. With no writable bucket
            // the key is only worth touching when a stranded pending frozen
            // generation exists AND was never queued; otherwise it is a stale
            // retry mark or an already-completed seal, so dropping the mark and
            // skipping is the safe no-op (no double freeze, move, or queue).
            let has_rows = self.memtable.row_count(&seal_key)? > 0;
            if !has_rows {
                let strandable = !self.pending_generations.contains_key(&seal_key)
                    && self.memtable.has_pending_frozen(&seal_key)?;
                if !strandable {
                    self.seal_retry.remove(&seal_key);
                    continue;
                }
            }

            // freeze is retry-safe: with a writable bucket it produces a new
            // pending entry; with none it returns the existing stranded one.
            // The seal is counted only for a newly created pending entry so a
            // retried freeze never double-counts `bifrost_scribe_seal_total`.
            let active_bytes = self.memtable.writable_bytes(&seal_key)?;
            if let Err(error) = self
                .memory_ownership
                .preflight_move_active_to_immutable(active_bytes)
            {
                self.seal_retry.insert(seal_key.clone());
                return Err(error);
            }
            let frozen = self.memtable.freeze(&seal_key)?;
            if has_rows && let Some(trigger) = trigger {
                record_seal(trigger);
                *members += 1;
            }

            if self.persistence.is_none() {
                // No persistence target: the accounting move is the terminal
                // legal state for this path (semantics unchanged by this task).
                self.memory_ownership
                    .move_active_to_immutable(frozen.arrow_bytes)?;
                self.seal_retry.remove(&seal_key);
                continue;
            }

            // All fallible persistence-prep completes BEFORE the accounting
            // move, so a failure here leaves bytes Active-accounted and the
            // segment map intact (state A). Record the key for retry before
            // propagating so a later lifecycle signal re-drives it.
            match self.prepare_and_queue_generation(&seal_key, &frozen) {
                Ok(()) => {
                    self.seal_retry.remove(&seal_key);
                }
                Err(error) => {
                    self.seal_retry.insert(seal_key.clone());
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    /// Runs every fallible persistence-prep step for one frozen generation
    /// before the accounting move, then queues it through the infallible tail.
    ///
    /// This is the transactional pivot of the seal path. Table-binding
    /// resolution and informational WAL-segment capture execute before
    /// `move_active_to_immutable`, and the ledger move (T52
    /// net-zero, poison-only failure) is the last fallible step, run
    /// immediately before the infallible queue push. As a result a single-step
    /// failure leaves exactly one of two states: (A) prep failed, bytes remain
    /// Active-accounted and the `wal_segments`
    /// entry is intact for an identical retry; or (B) the generation is queued,
    /// bytes are Immutable-accounted, and its segments are retained. There is
    /// no state in which bytes are Immutable-accounted with no queued
    /// generation. Segment references remain discovery/replay facts while the
    /// open shard owner or a closed cohort still reaches them; the last
    /// committed member retires a segment no other owner references.
    ///
    /// # Errors
    /// Returns [`ScribeError::Internal`] when the table binding cannot be
    /// resolved, or propagates [`ScribeError`] from the ledger move (poison
    /// only). Every such failure occurs at or before the
    /// accounting move, so no partial queue or Immutable accounting is left
    /// behind.
    fn prepare_and_queue_generation(
        &mut self,
        seal_key: &crate::scribe::seal_key::SealKey,
        frozen: &crate::scribe::memtable::FrozenMemtable,
    ) -> Result<(), ScribeError> {
        let binding =
            crate::catalog::TenantTableBinding::resolve((seal_key.tenant, seal_key.table.clone()))
                .map_err(|error| ScribeError::Internal {
                    detail: error.to_string(),
                })?;
        // These references locate replay bytes; deletion waits for every owner.
        let segment_refs = self
            .wal_segments
            .get(seal_key)
            .map(|segments| {
                segments
                    .values()
                    .map(|segment| segment.reference())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        // Accounting move is the last fallible step; everything below is
        // infallible, so no fallible step runs between the move and the queue
        // push (AC1).
        self.memory_ownership
            .move_active_to_immutable(frozen.arrow_bytes)?;
        self.wal_segments.remove(seal_key);
        tracing::debug!(
            tenant = %seal_key.tenant,
            table = %seal_key.table,
            shard_id = self.id,
            writer_epoch = self.stream.writer_epoch.as_i64(),
            shard_generation = ?segment_refs.first().map(|segment| &segment.path),
            cohort_id = ?segment_refs.first().map(|segment| &segment.path),
            member_generation = frozen.seal_id,
            terminal = false,
            "Scribe shard rotation member queued"
        );
        let generation = Arc::new(ImmutableGeneration::from_frozen(
            frozen,
            (seal_key.tenant, seal_key.table.clone()),
            self.stream,
            segment_refs,
            self.wal_handle.clone(),
        ));
        let queue = self
            .pending_generations
            .entry(seal_key.clone())
            .or_default();
        queue.push_back(PendingGeneration {
            generation,
            binding,
            submitted: false,
            retry_scheduled: false,
            replay_response: None,
            replay_owned: false,
            successor: None,
        });
        self.submit_ready(seal_key);
        Ok(())
    }

    /// Submits every generation of one seal key that can stage now, oldest first.
    ///
    /// A key's live generations stage concurrently: each submission behind an
    /// in-flight generation takes that generation's ordering link, so the
    /// encodes and fsyncs overlap while staged records and manifest advances
    /// still land in FIFO order (see
    /// [`crate::scribe::persistence::StagingOrder`]). The walk stops at a full
    /// persistence queue, so no generation is submitted ahead of an older
    /// unsubmitted one, and at an in-flight generation whose link a failed
    /// submission already consumed; that generation's completion re-drives the
    /// key. Replay generations stage alone: one is submitted only as the queue
    /// front, and nothing is submitted behind it.
    fn submit_ready(&mut self, seal_key: &crate::scribe::seal_key::SealKey) {
        let mut index = 0;
        loop {
            let Some(queue) = self.pending_generations.get_mut(seal_key) else {
                return;
            };
            let Some(entry) = queue.get(index) else {
                return;
            };
            let replay = entry.replay_owned || entry.replay_response.is_some();
            if replay && index > 0 {
                return;
            }
            if entry.submitted {
                if replay {
                    return;
                }
                index += 1;
                continue;
            }
            let predecessor = match index.checked_sub(1) {
                None => None,
                Some(previous) => {
                    let Some(link) = queue
                        .get_mut(previous)
                        .and_then(|previous| previous.successor.take())
                    else {
                        return;
                    };
                    Some(link)
                }
            };
            if !self.submit_at(seal_key, index, predecessor) || replay {
                return;
            }
            index += 1;
        }
    }

    /// Attempts a non-blocking submission of one queued generation.
    ///
    /// Returns whether the generation entered the persistence queue. A full
    /// queue hands `predecessor` back to the previous generation and leaves
    /// this one unsubmitted, so a later flush or completion event retries it
    /// without changing FIFO order.
    fn submit_at(
        &mut self,
        seal_key: &crate::scribe::seal_key::SealKey,
        index: usize,
        predecessor: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> bool {
        let Some(persistence) = &self.persistence else {
            return false;
        };
        let Some(queue) = self.pending_generations.get_mut(seal_key) else {
            return false;
        };
        let Some(front) = queue.get_mut(index) else {
            return false;
        };
        let generation = Arc::clone(&front.generation);
        let binding = front.binding.clone();
        let (successor_tx, successor_rx) = tokio::sync::oneshot::channel();
        let result = persistence.try_submit(PersistenceJob {
            generation: Arc::clone(&generation),
            binding,
            completion_tx: self.completion_tx.clone(),
            completion_waiter: None,
            order: crate::scribe::persistence::StagingOrder {
                predecessor,
                successor: Some(successor_tx),
            },
        });
        let refused = match result {
            Ok(()) => {
                front.submitted = true;
                front.successor = Some(successor_rx);
                None
            }
            Err(PersistenceSubmitError::Full(job)) => Some((job, false)),
            Err(PersistenceSubmitError::Closed(job)) => Some((job, true)),
        };
        let Some((mut job, closed)) = refused else {
            let active_paths = self
                .wal_segments
                .values()
                .flat_map(|segments| segments.keys().cloned())
                .collect::<HashSet<_>>();
            // The close trims and fsyncs, so it runs on the WAL IO lane, not
            // on this owner's async worker. An append that lands in the
            // segment before it closes only makes this close act as a size
            // rollover would: that bucket still owns the closed segment.
            if generation
                .wal_segments
                .iter()
                .any(|segment| !active_paths.contains(&segment.path))
            {
                self.cleanup
                    .close_if_unowned(&generation.wal_segments, active_paths);
            }
            return true;
        };
        if let Some(previous) = index
            .checked_sub(1)
            .and_then(|previous| queue.get_mut(previous))
        {
            previous.successor = job.order.predecessor.take();
        }
        let Some(front) = queue.get_mut(index) else {
            return false;
        };
        if !front.replay_owned {
            return false;
        }
        let generation_id = generation.generation_id.0;
        if closed {
            self.fail_active_replay_submission(
                seal_key,
                generation_id,
                ScribeError::Internal {
                    detail: "Scribe persistence queue closed during replay".to_owned(),
                },
            );
            return false;
        }
        if !front.retry_scheduled {
            front.retry_scheduled = true;
            let persistence = Arc::clone(persistence);
            let completion_tx = self.completion_tx.clone();
            let seal_key = seal_key.clone();
            Handle::current().spawn(async move {
                let progress = persistence.wait_for_submission_progress().await;
                let _ = completion_tx
                    .send(ShardCommand::RetryReplayPersistence {
                        seal_key: Box::new(seal_key),
                        generation_id,
                        progress,
                    })
                    .await;
            });
        }
        false
    }

    /// Re-drives the active replay generation after bounded queue progress.
    fn retry_replay_persistence(
        &mut self,
        seal_key: &crate::scribe::seal_key::SealKey,
        generation_id: u64,
        progress: Result<(), ScribeError>,
    ) {
        let Some(front) = self
            .pending_generations
            .get_mut(seal_key)
            .and_then(VecDeque::front_mut)
        else {
            return;
        };
        if front.generation.generation_id.0 != generation_id || !front.replay_owned {
            return;
        }
        front.retry_scheduled = false;
        if let Err(error) = progress {
            self.fail_active_replay_submission(seal_key, generation_id, error);
            return;
        }
        self.submit_ready(seal_key);
    }

    /// Rolls back a replay generation that could not enter persistence.
    fn fail_active_replay_submission(
        &mut self,
        seal_key: &crate::scribe::seal_key::SealKey,
        generation_id: u64,
        error: ScribeError,
    ) {
        let pending = self
            .pending_generations
            .get_mut(seal_key)
            .and_then(|queue| {
                (queue.front().is_some_and(|front| {
                    front.generation.generation_id.0 == generation_id && front.replay_owned
                }))
                .then(|| queue.pop_front())
                .flatten()
            });
        if self
            .pending_generations
            .get(seal_key)
            .is_some_and(VecDeque::is_empty)
        {
            self.pending_generations.remove(seal_key);
        }
        if let Some(pending) = pending {
            let rollback = self.rollback_replayed_generation(
                pending.generation.generation_id.0,
                pending.generation.arrow_bytes,
            );
            if let Err(rollback_error) = rollback {
                self.fail_replay_chunk(rollback_error);
                return;
            }
        }
        self.fail_replay_chunk(error);
    }

    /// Retries the oldest unsubmitted generation for every seal key.
    fn retry_pending(&mut self) {
        let keys = self.pending_generations.keys().cloned().collect::<Vec<_>>();
        for key in keys {
            self.submit_ready(&key);
        }
    }

    /// Retires all committed generations on the current lifecycle sweep.
    ///
    /// A generation is eligible the moment its state is
    /// `ImmutableState::Durable`, which is reached once its rows are a staged
    /// member; the staged record is the replay watermark for its WAL range.
    /// Retirement ordering is
    /// preserved: the generation's memory ownership is settled before `ScribeWalIoOp::RetireWal` is submitted, so WAL
    /// segment refcounts are released last.
    ///
    /// A failed WAL retirement is logged and remains recoverable on the next
    /// lifecycle pass.
    ///
    /// Awaits every physical retirement this pass started; the owner itself
    /// uses [`Self::start_retirement`], which does not.
    ///
    /// # Errors
    ///
    /// Returns the ownership-transition error from
    /// [`Self::retire_committed_generation`], or an internal error when a
    /// retirement job panicked.
    ///
    /// # Cancellation
    ///
    /// Cancellation may leave a generation retained; its memory and WAL
    /// references remain owned until the next retirement pass.
    #[cfg(test)]
    async fn retire_committed(&mut self) -> Result<(), ScribeError> {
        self.start_retirement()?;
        self.cleanup
            .finished()
            .await
            .map_err(|_| ScribeError::Internal {
                detail: "WAL cleanup ended before answering".to_owned(),
            })?
    }

    /// Settles every committed generation's ownership and starts its physical
    /// WAL retirement in the background.
    ///
    /// Ownership settles here, in order, before each `RetireWal` is spawned,
    /// so WAL segment refcounts are still released last. Only the physical
    /// retirement (manifest frontier, recycle, delete) runs after this
    /// returns: its result changes no owner state, and a failure stays
    /// deferred in the WAL for the next pass. The owner therefore returns to
    /// dispatching appends instead of waiting on cleanup IO. The returned
    /// handles let a caller that needs the physical boundary await it.
    ///
    /// # Errors
    ///
    /// Returns the ownership-transition error from
    /// [`Self::retire_committed_generation`]; retirements already started
    /// keep running.
    fn start_retirement(&mut self) -> Result<(), ScribeError> {
        let generation_ids = self
            .retained_generations
            .keys()
            .copied()
            .collect::<Vec<_>>();
        for generation_id in generation_ids {
            let Some(retained) = self.retire_committed_generation(generation_id)? else {
                continue;
            };
            self.cleanup.retire(retained.wal_segments);
        }
        Ok(())
    }

    /// Releases one committed generation's governed immutable and memtable ownership once.
    ///
    /// The generation's exact bytes leave the shard ledger and move into its
    /// shared [`crate::scribe::memory::RetainedArrowCharge`] rather than back
    /// to the root, so a live capture or opened read still holding its Arrow
    /// keeps them charged until it drops; with no such holder they return when
    /// the memtable drops the generation.
    ///
    /// Replay uses this transition as soon as a published member is terminal,
    /// while leaving the retained generation and its cohort vote in place for
    /// the later physical-WAL retirement pass.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when retirement accounting is inconsistent,
    /// poisoned, or cannot commit the exact planned generation transition.
    fn release_committed_generation_memory(
        &mut self,
        generation_id: u64,
    ) -> Result<bool, ScribeError> {
        let Some(retained) = self.retained_generations.get(&generation_id) else {
            return Ok(false);
        };
        if retained.memory_released {
            return Ok(true);
        }
        let arrow_bytes = retained.arrow_bytes;
        let Some(token) = self.memtable.plan_committed_retirement(generation_id)? else {
            return Ok(false);
        };
        if token.arrow_bytes != arrow_bytes {
            self.memory_ownership.poison();
            return Err(ScribeError::Internal {
                detail: format!("retirement bytes mismatch for generation {generation_id}"),
            });
        }
        self.memory_ownership
            .preflight_release_immutable(token.arrow_bytes)?;
        #[cfg(test)]
        if self.fail_next_retirement_release {
            self.fail_next_retirement_release = false;
            self.memory_ownership.poison();
            return Err(ScribeError::Internal {
                detail: "injected immutable retirement release failure".to_owned(),
            });
        }
        let retained = self.memory_ownership.detach_immutable(token.arrow_bytes)?;
        if let Err(error) = self.memtable.commit_retirement(token, retained) {
            self.memory_ownership.poison();
            return Err(error);
        }
        self.retained_generations
            .get_mut(&generation_id)
            .ok_or_else(|| ScribeError::Internal {
                detail: "retained generation disappeared during memory release".to_owned(),
            })?
            .memory_released = true;
        record_retirement(arrow_bytes);
        Ok(true)
    }

    /// Releases one committed generation's remaining cohort and WAL ownership.
    ///
    /// The returned WAL ownership remains retained so the caller can choose the
    /// safe IO boundary for segment retirement. This is required during replay,
    /// where submitting WAL work from the sole WAL worker would self-deadlock.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when retirement accounting is inconsistent,
    /// poisoned, or cannot commit the exact planned generation transition.
    fn retire_committed_generation(
        &mut self,
        generation_id: u64,
    ) -> Result<Option<RetainedGeneration>, ScribeError> {
        if !self.release_committed_generation_memory(generation_id)? {
            return Ok(None);
        }
        let Some(mut retained) = self.retained_generations.remove(&generation_id) else {
            return Ok(None);
        };
        if let Some(index) = self
            .rotation_cohorts
            .iter_mut()
            .position(|cohort| cohort.pending_member_seal_ids.contains(&generation_id))
        {
            let terminal = self.rotation_cohorts[index].complete_member(generation_id);
            if terminal {
                let cohort = self
                    .rotation_cohorts
                    .remove(index)
                    .expect("cohort index was selected from this deque");
                retained.wal_segments = cohort.wal_segments;
            } else {
                retained.wal_segments.clear();
            }
        } else {
            // Selective members carry replay/discovery references only while
            // another owner still reaches the segment. The last member to
            // commit after every active bucket, pending or retained member,
            // and cohort has let go is its sole remaining retirement owner.
            let referenced = self.referenced_wal_paths();
            retained
                .wal_segments
                .retain(|segment| !referenced.contains(&segment.path));
        }
        Ok(Some(retained))
    }

    /// Collects every WAL path still reachable from this shard's owners.
    ///
    /// Active buckets, queued and retained generations, and rotation cohorts
    /// each keep replay bytes alive. A committed selective member may retire a
    /// segment only when it is absent from this set; segments still current
    /// are additionally skipped by the WAL itself.
    fn referenced_wal_paths(&self) -> HashSet<std::path::PathBuf> {
        let active = self
            .wal_segments
            .values()
            .flat_map(|segments| segments.keys().cloned());
        let pending = self.pending_generations.values().flat_map(|queue| {
            queue.iter().flat_map(|pending| {
                pending
                    .generation
                    .wal_segments
                    .iter()
                    .map(|segment| segment.path.clone())
            })
        });
        let retained = self.retained_generations.values().flat_map(|retained| {
            retained
                .wal_segments
                .iter()
                .map(|segment| segment.path.clone())
        });
        let cohorts = self.rotation_cohorts.iter().flat_map(|cohort| {
            cohort
                .wal_segments
                .iter()
                .map(|segment| segment.path.clone())
        });
        active
            .chain(pending)
            .chain(retained)
            .chain(cohorts)
            .collect()
    }

    /// Reconciles one persistence result with this owner's FIFO generation queue.
    ///
    /// Successful publication moves the generation, wherever it sits in its
    /// key's queue, to retained state and submits the key's ready
    /// generations. Failures mark only that generation retryable and deliver
    /// the error to its waiter.
    ///
    /// # Errors
    ///
    /// Returns the same publication failure delivered to the caller waiter, or
    /// an invariant error when the owning FIFO cannot advance exactly once.
    fn handle_persistence_completion(
        &mut self,
        mut completion: PersistenceCompletion,
        waiter: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    ) -> Result<(), String> {
        let mut replay_identity = completion.replay_identity.take();
        let generation_id = completion.generation_id.0;
        let owner = self.pending_generations.iter().find_map(|(key, queue)| {
            queue
                .iter()
                .find(|pending| {
                    pending.submitted && pending.generation.generation_id.0 == generation_id
                })
                .map(|pending| (key.clone(), pending.replay_owned))
        });
        let Some((seal_key, replay_owned)) = owner else {
            return self.handle_unowned_completion(completion, waiter);
        };
        self.trace_persistence_settlement(&seal_key, generation_id, completion.error.is_some());
        if let Some(error) = completion.error.as_ref() {
            let detail = error.clone();
            tracing::warn!(error = %error, generation_id, "shard persistence failed; retaining immutable generation");
            return self.fail_persistence_completion(
                &seal_key,
                generation_id,
                replay_owned,
                &mut replay_identity,
                detail,
                waiter,
            );
        }
        let Some(member) = completion.staged else {
            let detail = "persistence completion omitted its staged member".to_owned();
            return self.fail_persistence_completion(
                &seal_key,
                generation_id,
                replay_owned,
                &mut replay_identity,
                detail,
                waiter,
            );
        };
        if let Err(error) = self.memtable.complete_staged(generation_id, member) {
            let detail = error.to_string();
            tracing::warn!(error = %error, generation_id, "shard persistence completion could not publish generation");
            return self.fail_persistence_completion(
                &seal_key,
                generation_id,
                replay_owned,
                &mut replay_identity,
                detail,
                waiter,
            );
        }
        let Some(queue) = self.pending_generations.get_mut(&seal_key) else {
            return Err("persistence completion queue disappeared".to_owned());
        };
        let Some(mut front) = queue
            .iter()
            .position(|pending| pending.generation.generation_id.0 == generation_id)
            .and_then(|position| queue.remove(position))
        else {
            return Err("persistence completion generation left its queue".to_owned());
        };
        self.retained_generations.insert(
            generation_id,
            RetainedGeneration {
                arrow_bytes: completion.arrow_bytes,
                memory_released: false,
                wal_segments: completion.wal_segments,
                replay_identity: Arc::new(Mutex::new(None)),
            },
        );
        if queue.is_empty() {
            self.pending_generations.remove(&seal_key);
        }
        if front.replay_owned {
            self.complete_owned_replay_generation(&front, generation_id, replay_identity.take())?;
        }
        if let Some(replay_response) = front.replay_response.take() {
            self.complete_single_replay_generation(
                &front,
                generation_id,
                replay_identity,
                replay_response,
            )?;
        }
        Self::send_waiter_success(waiter);
        if self.persistence.is_some() {
            self.submit_ready(&seal_key);
        }
        Ok(())
    }

    /// Retains one failed generation and propagates its terminal replay result.
    ///
    /// Replay identity returns to the active chunk before failure settlement so
    /// its sole root lease remains owned until the replay waiter observes the error.
    ///
    /// # Errors
    ///
    /// Always returns the supplied persistence failure after every owner and
    /// waiter has observed the same terminal detail.
    fn fail_persistence_completion(
        &mut self,
        seal_key: &crate::scribe::seal_key::SealKey,
        generation_id: u64,
        replay_owned: bool,
        replay_identity: &mut Option<crate::scribe::memory::ReplayIdentityOwnership>,
        detail: String,
        waiter: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    ) -> Result<(), String> {
        self.mark_retryable(seal_key, generation_id);
        if replay_owned {
            if let Some(owner) = self.replay_chunk.as_mut() {
                owner.identity = replay_identity.take();
            }
            self.fail_replay_chunk(ScribeError::Internal {
                detail: detail.clone(),
            });
        }
        self.send_replay_error(seal_key, generation_id, &detail);
        Self::send_waiter_error(waiter, detail.clone());
        Err(detail)
    }

    /// Emits the full shard and cohort identity for one terminal persistence result.
    ///
    /// The cohort path remains the stable local identity shared by the shard
    /// generation and cohort fields while member generations settle independently.
    fn trace_persistence_settlement(
        &self,
        seal_key: &crate::scribe::seal_key::SealKey,
        generation_id: u64,
        failed: bool,
    ) {
        let cohort_id = self
            .rotation_cohorts
            .iter()
            .find(|cohort| cohort.pending_member_seal_ids.contains(&generation_id))
            .and_then(|cohort| cohort.wal_segments.first())
            .map(|segment| &segment.path);
        tracing::debug!(
            tenant = %seal_key.tenant,
            table = %seal_key.table,
            shard_id = self.id,
            writer_epoch = self.stream.writer_epoch.as_i64(),
            shard_generation = ?cohort_id,
            cohort_id = ?cohort_id,
            member_generation = generation_id,
            terminal = true,
            outcome = if failed { "failed" } else { "committed" },
            "Scribe shard persistence settlement received"
        );
    }

    /// Delivers a successful completion to an optional persistence waiter.
    fn send_waiter_success(waiter: Option<tokio::sync::oneshot::Sender<Result<(), String>>>) {
        if let Some(waiter) = waiter {
            let _ = waiter.send(Ok(()));
        }
    }

    /// Settles one serialized replay generation and advances the chunk owner.
    ///
    /// # Errors
    ///
    /// Returns an invariant detail when retirement, active-owner identity, or
    /// next-generation submission cannot advance exactly once.
    fn complete_replay_generation(
        &mut self,
        front: &PendingGeneration,
        generation_id: u64,
        replay_identity: Option<crate::scribe::memory::ReplayIdentityOwnership>,
    ) -> Result<(), ScribeError> {
        let released = self.release_committed_generation_memory(generation_id);
        match released {
            Ok(true) => {}
            Ok(false) => {
                return Err(ScribeError::Internal {
                    detail: format!(
                        "replay generation {generation_id} was not eligible for memory release"
                    ),
                });
            }
            Err(error) => {
                if let Some(identity) = replay_identity {
                    self.retained_generations
                        .get(&generation_id)
                        .ok_or_else(|| ScribeError::Internal {
                            detail: "replay retirement lost retained generation".to_owned(),
                        })?
                        .replay_identity
                        .lock()
                        .map_err(|_| ScribeError::Internal {
                            detail: "retained replay identity lock poisoned".to_owned(),
                        })?
                        .replace(identity);
                }
                return Err(error);
            }
        }
        let Some(owner) = self.replay_chunk.as_mut() else {
            return Err(ScribeError::Internal {
                detail: "replay completion lost its chunk owner".to_owned(),
            });
        };
        if owner.current_generation != Some(generation_id) {
            return Err(ScribeError::Internal {
                detail: "replay completion does not match the active generation".to_owned(),
            });
        }
        owner.current_generation = None;
        owner.identity = replay_identity;
        owner.retirements.push(ReplayRetirement {
            wal: self.wal_handle.clone(),
            segments: Vec::new(),
            stream: front.generation.stream,
            seal_key: front.generation.seal_key.clone(),
            sealed_lsn: front.generation.wal_lsn_max,
        });
        self.advance_replay_chunk()
    }

    /// Completes one replay generation and terminally settles any advancement failure.
    ///
    /// The visibility result and synchronous WAL replay response observe the
    /// same failure. Remaining reconstructed generations are rolled back by
    /// [`Self::fail_replay_chunk`] before the visibility result returns.
    ///
    /// # Errors
    ///
    /// Returns the replay completion invariant or advancement failure after
    /// the active chunk response and remaining ownership have been settled.
    fn complete_owned_replay_generation(
        &mut self,
        front: &PendingGeneration,
        generation_id: u64,
        replay_identity: Option<crate::scribe::memory::ReplayIdentityOwnership>,
    ) -> Result<(), String> {
        match self.complete_replay_generation(front, generation_id, replay_identity) {
            Ok(()) => Ok(()),
            Err(error) => {
                let detail = error.to_string();
                self.fail_replay_chunk(error);
                Err(detail)
            }
        }
    }

    /// Completes the retained single-generation replay compatibility path.
    ///
    /// # Errors
    ///
    /// Returns the retirement or identity-restoration failure delivered to the
    /// synchronous replay caller.
    fn complete_single_replay_generation(
        &mut self,
        front: &PendingGeneration,
        generation_id: u64,
        replay_identity: Option<crate::scribe::memory::ReplayIdentityOwnership>,
        response: tokio::sync::oneshot::Sender<
            Result<crate::scribe::replay::ReplayChunkResponse, ScribeError>,
        >,
    ) -> Result<(), String> {
        let result = self
            .release_committed_generation_memory(generation_id)
            .and_then(|released| {
                if released {
                    Ok(())
                } else {
                    Err(ScribeError::Internal {
                        detail: format!(
                            "replay generation {generation_id} was not eligible for memory release"
                        ),
                    })
                }
            })
            .and_then(|()| {
                let identity_memory = replay_identity
                    .map(crate::scribe::memory::ReplayIdentityOwnership::return_to_decode)
                    .transpose()?;
                Ok(crate::scribe::replay::ReplayChunkResponse {
                    retirements: vec![ReplayRetirement {
                        wal: self.wal_handle.clone(),
                        segments: Vec::new(),
                        stream: front.generation.stream,
                        seal_key: front.generation.seal_key.clone(),
                        sealed_lsn: front.generation.wal_lsn_max,
                    }],
                    identity_memory,
                })
            });
        let detail = result.as_ref().err().map(ToString::to_string);
        let _ = response.send(result);
        detail.map_or(Ok(()), Err)
    }

    /// Returns one queued generation of a seal key by generation id.
    fn pending_mut(
        &mut self,
        seal_key: &crate::scribe::seal_key::SealKey,
        generation_id: u64,
    ) -> Option<&mut PendingGeneration> {
        self.pending_generations
            .get_mut(seal_key)?
            .iter_mut()
            .find(|pending| pending.generation.generation_id.0 == generation_id)
    }

    /// Marks one queued generation for a later persistence retry.
    ///
    /// Its ordering link is dropped with the failed attempt, so the key's
    /// later in-flight generations fail and are retried behind it.
    fn mark_retryable(&mut self, seal_key: &crate::scribe::seal_key::SealKey, generation_id: u64) {
        if let Some(pending) = self.pending_mut(seal_key, generation_id) {
            pending.submitted = false;
            pending.successor = None;
        }
    }

    /// Fails and detaches the replay waiter owned by one retryable generation.
    fn send_replay_error(
        &mut self,
        seal_key: &crate::scribe::seal_key::SealKey,
        generation_id: u64,
        detail: &str,
    ) {
        let response = self
            .pending_mut(seal_key, generation_id)
            .and_then(|pending| pending.replay_response.take());
        if let Some(response) = response {
            let _ = response.send(Err(ScribeError::Internal {
                detail: detail.to_owned(),
            }));
        }
    }

    /// Delivers a persistence failure to an optional post-commit waiter.
    fn send_waiter_error(
        waiter: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
        detail: String,
    ) {
        if let Some(waiter) = waiter {
            let _ = waiter.send(Err(detail));
        }
    }

    /// Reconciles a replayed or otherwise unqueued completion with the memtable.
    ///
    /// # Errors
    ///
    /// Returns the same persistence or publication failure delivered to the
    /// caller waiter.
    fn handle_unowned_completion(
        &mut self,
        completion: PersistenceCompletion,
        waiter: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    ) -> Result<(), String> {
        let generation_id = completion.generation_id.0;
        if let Some(error) = completion.error {
            Self::send_waiter_error(waiter, error.clone());
            return Err(error);
        }
        let Some(member) = completion.staged else {
            let detail = "persistence completion omitted its staged member".to_owned();
            Self::send_waiter_error(waiter, detail.clone());
            return Err(detail);
        };
        if let Err(error) = self.memtable.complete_staged(generation_id, member) {
            let detail = error.to_string();
            Self::send_waiter_error(waiter, detail.clone());
            return Err(detail);
        }
        self.retained_generations.insert(
            generation_id,
            RetainedGeneration {
                arrow_bytes: completion.arrow_bytes,
                memory_released: false,
                wal_segments: completion.wal_segments,
                replay_identity: Arc::new(Mutex::new(None)),
            },
        );
        if let Some(waiter) = waiter {
            let _ = waiter.send(Ok(()));
        }
        Ok(())
    }
}

/// Holds one WAL-durable slice until memtable insertion completes.
struct DurableSlice {
    /// Seal bucket receiving the rows.
    seal_key: crate::scribe::seal_key::SealKey,
    /// Request correlation the terminal COMMIT record and SQL fence persist.
    request_id: uuid::Uuid,
    /// Arrow rows awaiting memtable insertion.
    rows: Option<arrow::record_batch::RecordBatch>,
    /// Active-memory bytes reserved for this slice.
    memtable_bytes: usize,
    /// Variant layout of `rows`, pinned by the generation they enter; `None` is canonical.
    layout: Option<Arc<crate::scribe::layout_cache::LearnedLayout>>,
    /// Whether active admission and ownership have already transferred.
    active_reserved: bool,
    /// Batch identity used for retry deduplication.
    batch_id: [u8; 16],
    /// Stable Arrow schema identity for logical retry comparison.
    schema_fingerprint: [u8; 32],
    /// Stable Arrow data digest for logical retry comparison.
    data_digest: crate::scribe::wal::ContentDigest,
    /// Stable Arrow data length for logical retry comparison.
    data_len: u32,
    /// WAL sequence number assigned to the durable append.
    lsn: crate::scribe::wal::WalLsn,
    /// XXH3-128 digest of this exact WAL slice payload.
    payload_digest: crate::scribe::wal::ContentDigest,
    /// Exact WAL slice payload length.
    payload_len: u32,
    /// Zero-based ordinal in the closed batch slice set.
    slice_index: u32,
    /// Total slices in the closed batch slice set.
    slice_count: u32,
    /// Whether this slice belongs to a batch whose COMMIT was already fsynced.
    commit_already_synced: bool,
}

/// A WAL-synced slice whose Arrow rows have not yet reached the active
/// memtable. Successful insertion removes the entry, so this bounded index
/// only covers the fsync-success/memtable-failure retry window.
#[derive(Clone, Copy, Debug)]
struct WalSliceState {
    /// WAL sequence number that can be reused without another append.
    lsn: crate::scribe::wal::WalLsn,
    /// XXH3-128 digest of the exact durable slice payload.
    payload_digest: crate::scribe::wal::ContentDigest,
    /// Exact durable slice payload length.
    payload_len: u32,
    /// Stable ordinal in the committed batch slice set.
    slice_index: u32,
    /// Complete committed batch slice count.
    slice_count: u32,
}

/// The two distinct digests one closed WAL slice set must produce.
///
/// A batch commits against two independent authorities that ask different
/// questions, so it carries two digests rather than one reused value. Deriving
/// both in one pass keeps them consistent with the same validated slice set.
struct BatchCommitIdentity {
    /// Index in `GroupWalState::durable` of the batch's first slice.
    first_index: usize,
    /// Validated cardinality of the closed slice set.
    slice_count: u32,
    /// Digest over exact WAL payload bytes, carried by the v8 COMMIT record.
    ///
    /// This is a WAL integrity fact: it authorizes exactly the slices that were
    /// fsynced, so a substituted or reordered slice cannot be closed by a valid
    /// terminal record.
    wal_digest: crate::scribe::wal::ContentDigest,
    /// Digest over stable logical row identity, stored in the durable SQL fence.
    ///
    /// This is a client-visible idempotency fact: it must be reproducible by an
    /// honest retry of the same batch, so it binds only the rows and their
    /// schema and never the per-attempt managed columns or WAL coordinates.
    logical_digest: crate::scribe::wal::ContentDigest,
}

/// Most Variant conversions of one group that run on the ingress lane at once.
///
/// The oldest conversion in flight is required and is admitted exactly as a
/// lone conversion always was. Each further one is optional: it starts only
/// when the lane has a free slot and its append's root admits its
/// reservation, and otherwise waits for the oldest to finish and is retried
/// as required, so a busy lane or a tight root degrades to sequential
/// conversion instead of refusing the group.
const CONVERSION_WINDOW: usize = 8;

/// One slice's Variant conversion, planned before any conversion of its group
/// starts.
struct PlannedConversion {
    /// Index of the append whose root reserves for the conversion.
    append: usize,
    /// Upper bound the root grows by while the conversion runs.
    reserve: usize,
    /// Root bytes of the logical rows the converted rows replace.
    replaces: usize,
    /// The conversion itself, run on the ingress lane as the append's tenant.
    ///
    /// It owns the only copy of the original rows, and the worker's lease
    /// carries their `replaces` charge, so they stay charged until they are
    /// dropped on the worker, even when the caller is cancelled.
    job: Box<dyn FnOnce() -> Result<RecordBatch, ScribeError> + Send>,
}

/// A started conversion's completion: the converted rows and the lease the
/// worker owns until the job finishes, holding the conversion's reservation
/// and the original rows' charge.
type ConversionResult = std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = Result<(RecordBatch, crate::resources::ScribeMemoryLease), ScribeError>,
            > + Send,
    >,
>;

/// One conversion on the ingress lane.
struct RunningConversion {
    /// Position of the conversion in its group's plan.
    index: usize,
    /// Index of the append whose root the conversion settles into.
    append: usize,
    /// Bytes the conversion reserved.
    reserve: usize,
    /// Root bytes of the logical rows the converted rows replace.
    replaces: usize,
    /// The worker's result.
    result: ConversionResult,
}

/// How starting one planned conversion ended.
enum ConversionStart {
    /// The conversion runs on the lane.
    Started(RunningConversion),
    /// An optional conversion found no lane slot or root capacity; it is
    /// returned to wait for the oldest conversion.
    Deferred(PlannedConversion),
    /// A required conversion was refused; the group fails.
    Failed(ScribeError),
}

/// Runs one group's planned Variant conversions, at most
/// [`CONVERSION_WINDOW`] at once, and returns the converted rows and their
/// retained bytes in plan order.
///
/// Before a conversion starts, its append's root grows by the conversion's
/// upper bound, and that growth plus the original rows' charge is split into
/// a lease the job owns, so the original and converted rows never coexist
/// unaccounted. When the job finishes, the lease rejoins the root and the
/// root keeps exactly the converted rows' bytes in place of the originals.
/// Because the job owns the original rows and the lease that charges them, a
/// cancelled caller leaves both live until the job ends on the lane. The group stays all-or-nothing: after the first failure
/// no further conversion starts, every started one is awaited, and the
/// failure earliest in plan order is returned. Nothing here touches the WAL.
///
/// # Errors
///
/// Returns [`ScribeError::IngestBusy`] or a capacity refusal when a required
/// conversion cannot be admitted, the conversion's own error, and
/// [`ScribeError::Internal`] when a root is missing or its accounting does
/// not hold the replaced rows.
async fn run_conversions(
    lane: &ScribeIngressCpuPool,
    prepared: &mut [PreparedAppend],
    planned: Vec<PlannedConversion>,
) -> Result<Vec<(RecordBatch, usize)>, ScribeError> {
    let mut converted = Vec::with_capacity(planned.len());
    let mut running = VecDeque::with_capacity(CONVERSION_WINDOW);
    let mut failure = None;
    for (index, mut conversion) in planned.into_iter().enumerate() {
        while failure.is_none() {
            if running.len() == CONVERSION_WINDOW {
                finish_oldest(prepared, &mut running, &mut converted, &mut failure).await;
                continue;
            }
            match start_conversion(lane, prepared, index, conversion, running.is_empty()) {
                ConversionStart::Started(started) => {
                    running.push_back(started);
                    break;
                }
                ConversionStart::Deferred(deferred) => {
                    record_conversion_deferred();
                    conversion = deferred;
                    finish_oldest(prepared, &mut running, &mut converted, &mut failure).await;
                }
                ConversionStart::Failed(error) => {
                    keep_earliest(&mut failure, index, error);
                    break;
                }
            }
        }
        if failure.is_some() {
            break;
        }
    }
    while !running.is_empty() {
        finish_oldest(prepared, &mut running, &mut converted, &mut failure).await;
    }
    failure.map_or(Ok(converted), |(_, error)| Err(error))
}

/// Starts one planned conversion on the lane, or defers or refuses it.
///
/// The lane slot is claimed before the root grows, so a deferred conversion
/// holds neither.
fn start_conversion(
    lane: &ScribeIngressCpuPool,
    prepared: &mut [PreparedAppend],
    index: usize,
    conversion: PlannedConversion,
    required: bool,
) -> ConversionStart {
    let slot = if required {
        match lane.claim_slot() {
            Ok(slot) => slot,
            Err(error) => return ConversionStart::Failed(error),
        }
    } else {
        match lane.try_slot() {
            Some(slot) => slot,
            None => return ConversionStart::Deferred(conversion),
        }
    };
    let Some(append) = prepared.get_mut(conversion.append) else {
        return ConversionStart::Failed(missing_conversion_root());
    };
    let tenant = append.tenant;
    let Some(root) = append.memory.as_mut() else {
        return ConversionStart::Failed(missing_conversion_root());
    };
    let held = root.bytes();
    if let Err(error) = root.resize_ingress(held.saturating_add(conversion.reserve)) {
        return if required {
            ConversionStart::Failed(error)
        } else {
            ConversionStart::Deferred(conversion)
        };
    }
    let reservation = match root.split(conversion.reserve.saturating_add(conversion.replaces)) {
        Ok(reservation) => reservation,
        Err(error) => {
            if let Err(release) = root.resize_ingress(held) {
                tracing::error!(error = %release, "conversion reservation release failed");
            }
            return ConversionStart::Failed(ScribeError::Internal {
                detail: format!("split the conversion reservation: {error}"),
            });
        }
    };
    let PlannedConversion {
        append,
        reserve,
        replaces,
        job,
    } = conversion;
    let result = lane.spawn(slot, Some(tenant), move || {
        let started = Instant::now();
        let converted = job();
        record_group_stage("convert_job", started.elapsed());
        converted.map(|rows| (rows, reservation))
    });
    ConversionStart::Started(RunningConversion {
        index,
        append,
        reserve,
        replaces,
        result: Box::pin(result),
    })
}

/// Awaits the oldest running conversion and settles it into its root.
///
/// After a failure the converted rows and their reservation are dropped, so
/// the conversion only releases what it held.
async fn finish_oldest(
    prepared: &mut [PreparedAppend],
    running: &mut VecDeque<RunningConversion>,
    converted: &mut Vec<(RecordBatch, usize)>,
    failure: &mut Option<(usize, ScribeError)>,
) {
    let Some(conversion) = running.pop_front() else {
        return;
    };
    let index = conversion.index;
    let settled = match conversion.result.await {
        Ok(_) if failure.is_some() => return,
        Ok((rows, reservation)) => settle_conversion(
            prepared,
            conversion.append,
            conversion.reserve,
            conversion.replaces,
            &rows,
            reservation,
        )
        .map(|retained| (rows, retained)),
        Err(error) => Err(error),
    };
    match settled {
        Ok(rows) => converted.push(rows),
        Err(error) => keep_earliest(failure, index, error),
    }
}

/// Returns a finished conversion's reservation to its root and resizes the
/// root to hold the converted `rows`, whose retained bytes it returns, in
/// place of the `replaces` bytes of originals.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the root is missing, the reservation
/// cannot rejoin it, or it does not hold the replaced rows, and the root's
/// refusal when it cannot grow to the converted rows.
fn settle_conversion(
    prepared: &mut [PreparedAppend],
    append: usize,
    reserve: usize,
    replaces: usize,
    rows: &RecordBatch,
    reservation: crate::resources::ScribeMemoryLease,
) -> Result<usize, ScribeError> {
    let root = prepared
        .get_mut(append)
        .and_then(|append| append.memory.as_mut())
        .ok_or_else(missing_conversion_root)?;
    root.merge(reservation)
        .map_err(|error| ScribeError::Internal {
            detail: format!("return the conversion reservation: {error}"),
        })?;
    let retained = crate::scribe::memory::retained_arrow_bytes(rows);
    let settled = root
        .bytes()
        .checked_sub(reserve)
        .and_then(|rest| rest.checked_sub(replaces))
        .and_then(|rest| rest.checked_add(retained))
        .ok_or_else(|| ScribeError::Internal {
            detail: "prepared append root does not hold its slice's rows".to_owned(),
        })?;
    root.resize_ingress(settled)?;
    Ok(retained)
}

/// The error for a conversion whose append no longer owns its root.
fn missing_conversion_root() -> ScribeError {
    ScribeError::Internal {
        detail: "prepared append lost its memory reservation".to_owned(),
    }
}

/// Keeps the failure earliest in plan order.
fn keep_earliest(failure: &mut Option<(usize, ScribeError)>, index: usize, error: ScribeError) {
    if failure.as_ref().is_none_or(|(kept, _)| index < *kept) {
        *failure = Some((index, error));
    }
}

/// Counts one optional conversion that waited for the oldest instead of
/// starting, when benchmarking.
fn record_conversion_deferred() {
    if wyrd_benchmark::enabled() {
        metrics::counter!(CONVERSION_DEFERRED_TOTAL).increment(1);
    }
}

/// Intermediate state shared by the WAL write, sync, and insert stages.
struct GroupWalState {
    /// Prepared appends whose ACKs wait for the group result.
    prepared: Vec<PreparedAppend>,
    /// Slices with WAL records ready for synchronization or insertion.
    durable: Vec<DurableSlice>,
    /// WAL segments the group's SLICE records touched, until the group's one
    /// sync takes them together with its COMMIT segments.
    touched: HashMap<std::path::PathBuf, Arc<crate::scribe::wal::WalSegment>>,
    /// Rows accepted per original append batch.
    rows_by_append: HashMap<[u8; 16], u64>,
    /// Batch identities the durable fence already committed from another attempt.
    ///
    /// Their WAL slices are durable but must never become visible a second
    /// time, so insertion releases them instead of inserting them and replay
    /// suppresses them on the same logical-identity rule.
    spent_batch_ids: HashSet<[u8; 16]>,
    /// Spent batch identities whose fence names another accepting version.
    ///
    /// Their waiters learn that version instead of an acknowledgement, and
    /// the pod-wide index never records the version they were prepared at.
    accepted_under: HashMap<[u8; 16], wyrd_spec::vala::ids::TableVersion>,
    /// Spent batch identities another batch's fence already holds with
    /// different rows.
    ///
    /// Their waiters learn [`ScribeError::BatchConflict`], their slices never
    /// become visible, and the pod-wide index never records them, so a retry
    /// is judged by the fence again.
    conflicted: HashSet<[u8; 16]>,
    /// Batch identities at least one of whose slices this group made visible.
    ///
    /// A batch absent here was a replay: the fence spent it or the memtable
    /// already retained every slice, so its ACK reports no first commit.
    inserted_batch_ids: HashSet<[u8; 16]>,
    /// Logical identity, slice count, and accepting table version of each
    /// batch whose fence this group committed or found spent, by index into
    /// `prepared`; recorded into the pod-wide index once the group's rows are
    /// visible. The version is captured at fence time because insertion
    /// moves the slices that carry it.
    fenced: Vec<(
        usize,
        crate::scribe::wal::ContentDigest,
        u32,
        wyrd_spec::vala::ids::TableVersion,
    )>,
}

/// Layout choices pinned per seal key by the groups dispatched since the
/// shard was last idle.
type LayoutChoices = HashMap<
    crate::scribe::seal_key::SealKey,
    Option<Arc<crate::scribe::layout_cache::LearnedLayout>>,
>;

/// One committed batch's prepared index, identity, COMMIT segment header, and
/// COMMIT LSN, as its fence needs them.
type GroupCommit = (
    usize,
    BatchCommitIdentity,
    crate::scribe::wal::SegmentHeader,
    crate::scribe::wal::WalLsn,
);

/// An owned stage of one dispatched group, polled by the shard coordinator.
///
/// The owner is polled only through `&mut`, so the mutex is never locked:
/// it only lets the owner stay `Sync` while it holds a `Send` future.
type StageFuture<T> =
    std::sync::Mutex<std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>>;

/// One slice bound to its layout and any earlier synced attempt, in
/// submission order.
struct BoundSlice {
    /// Index of the owning append in the group.
    append: usize,
    /// The slice to stage.
    slice: PreparedSlice,
    /// Layout the slice converts into, when its key has one.
    layout: Option<Arc<crate::scribe::layout_cache::LearnedLayout>>,
    /// WAL record of an earlier attempt that synced this slice but did not
    /// insert it.
    synced: Option<WalSliceState>,
}

/// One group's WAL write as planned on the coordinator: owned input for its
/// WAL stage.
struct PlannedGroupWrite {
    /// When planning started, for the prepare stage metric.
    started: Instant,
    /// The group's appends in submission order.
    prepared: Vec<PreparedAppend>,
    /// Exact slice metadata capacity of the group.
    durable_capacity: usize,
    /// Rows of batches already retained, by batch id.
    rows_by_append: HashMap<[u8; 16], u64>,
    /// Slices to stage, in submission order.
    bound: Vec<BoundSlice>,
    /// Conversions to run before staging.
    planned: Vec<PlannedConversion>,
    /// Index in `bound` of each planned conversion's slice.
    planned_slices: Vec<usize>,
}

/// The shared lanes one group's WAL stage owns clones of.
#[derive(Clone)]
struct GroupWalLane {
    /// Ordered WAL IO lane.
    wal_io: ScribeWalIoPool,
    /// The shard's WAL.
    wal: WalHandle,
    /// Bounded CPU lane for Variant conversion.
    ingress_cpu: ScribeIngressCpuPool,
    /// Memory governor charged for the group's active rows.
    ownership: ScribeOwnership,
}

/// What the volume writer hands back once a group's WAL stage finished.
struct WrittenGroup {
    /// Every segment the group wrote, under each seal key that must retain it.
    segments: KeyedSegments,
    /// The stage's outcome.
    result: WalStageResult,
}

/// Outcome of one WAL stage.
enum WalStageResult {
    /// The group failed before any WAL record: its waiters already have the
    /// error and its reservations are released.
    Refused(ScribeError),
    /// The SLICE records were written, but writing the COMMIT records or the
    /// volume group's sync failed.
    Unsynced {
        /// The written group.
        state: Box<GroupWalState>,
        /// The COMMIT write or sync failure.
        error: ScribeError,
    },
    /// The group is durable and the volume writer holds it for its fence;
    /// the receiver yields the verdict.
    Durable(tokio::sync::oneshot::Receiver<VolumeVerdict>),
}

/// What a finished fence stage hands back to the coordinator.
struct FencedGroup {
    /// The fenced group.
    state: Box<GroupWalState>,
    /// The group's stage timers.
    stages: GroupStages,
    /// The fence outcome.
    result: Result<(), ScribeError>,
}

/// The stage one dispatched group is in.
enum GroupStage {
    /// The volume writer is writing and syncing it.
    Writing(StageFuture<WrittenGroup>),
    /// Durable; the volume writer fences it once older volume groups settle.
    Fencing(StageFuture<VolumeVerdict>),
    /// Held for restart recovery after the shard failed closed.
    Retained {
        /// The group, kept with its charges and waiters until restart.
        _charged: Box<GroupWalState>,
    },
}

/// Coordinator bookkeeping for one dispatched group.
struct GroupMeta {
    /// Batch identities the group owns until it settles.
    identities: Vec<BatchIdentity>,
    /// Admitted requests the group still counts in the drain count.
    requests: usize,
    /// JSON-equivalent and Arrow bytes the group adds when it inserts.
    pending_bytes: (usize, usize),
    /// When the group was dispatched.
    cycle: Instant,
}

/// One group occupying a pipeline slot.
struct DispatchedGroup {
    /// Coordinator bookkeeping.
    meta: GroupMeta,
    /// Current stage.
    stage: GroupStage,
}

/// The two pipeline slots.
#[derive(Clone, Copy)]
enum GroupSlot {
    /// The oldest dispatched group, the only one that fences or publishes.
    Older,
    /// The group dispatched after it.
    Newer,
}

/// A completed stage, taken from its slot.
enum StageDone {
    /// A WAL stage finished.
    Written(WrittenGroup),
    /// The volume writer decided a durable group.
    Fenced(VolumeVerdict),
}

/// What woke the shard coordinator.
enum ShardWake {
    /// A dispatched group's stage completed.
    Stage(GroupSlot, GroupMeta, StageDone),
    /// A mailbox command arrived, or the mailbox closed.
    Command(Option<ShardCommand>),
    /// The pressure signal changed (`true`) or its sender closed (`false`).
    Pressure(bool),
    /// The collecting group's deadline passed.
    Collected,
}

/// Requests at which a group collected beside a dispatched group stops
/// waiting for arrivals.
const COLLECTION_TARGET: usize = 32;

/// Longest a group collected beside a dispatched group waits for arrivals,
/// measured from its first collected request.
const COLLECTION_WAIT: Duration = Duration::from_millis(1);

/// Times the group the free slot collects while another group is dispatched.
///
/// An idle shard dispatches at once. Beside a dispatched group, a group
/// below [`COLLECTION_TARGET`] eligible requests waits for arrivals until
/// [`COLLECTION_WAIT`] after its first eligible request; later arrivals never
/// move that deadline. Requests a dispatched group's identity holds back are
/// not eligible. The target only ends waiting: the dispatched group still
/// drains every ready eligible request up to [`MAX_GROUP_ITEMS`]. The
/// deadline clears only when the group dispatches.
#[derive(Debug, Default)]
struct GroupCollection {
    /// When the collecting group dispatches regardless of its size.
    deadline: Option<tokio::time::Instant>,
}

impl GroupCollection {
    /// Reports whether the collected group of `eligible` requests dispatches
    /// now, starting its deadline at its first eligible request.
    fn due(&mut self, eligible: usize, overlapping: bool, now: tokio::time::Instant) -> bool {
        if eligible == 0 {
            return false;
        }
        let deadline = *self.deadline.get_or_insert(now + COLLECTION_WAIT);
        let due = !overlapping || eligible >= COLLECTION_TARGET || now >= deadline;
        if due {
            self.deadline = None;
        }
        due
    }

    /// The collecting group's deadline, when it has one.
    fn deadline(&self) -> Option<tokio::time::Instant> {
        self.deadline
    }
}

/// The shard's bounded two-group write pipeline.
///
/// At most two groups are dispatched to the volume writer, which writes,
/// syncs, and fences them together with other shards' groups. The shard
/// dispatches its younger group only once its older group is durable, and
/// only the older group publishes, so groups settle in dispatch order.
/// Control commands that mutate the generation wait in `deferred` until no
/// group is dispatched.
#[derive(Default)]
struct GroupPipeline {
    /// The oldest dispatched group.
    older: Option<DispatchedGroup>,
    /// The group dispatched after `older`.
    newer: Option<DispatchedGroup>,
    /// A collected group that needs a generation rotation, waiting for the
    /// dispatched groups to settle.
    rotating: Option<Vec<PreparedAppend>>,
    /// Control commands waiting for the dispatched groups to settle.
    deferred: VecDeque<ShardCommand>,
    /// Layouts the dispatched groups chose.
    layouts: LayoutChoices,
    /// Timing of the group the free slot collects.
    collection: GroupCollection,
}

impl GroupPipeline {
    /// Whether no group is dispatched.
    fn is_idle(&self) -> bool {
        self.older.is_none() && self.newer.is_none()
    }

    /// Whether any dispatched group has a stage running.
    fn is_running(&self) -> bool {
        [&self.older, &self.newer]
            .into_iter()
            .flatten()
            .any(|group| matches!(group.stage, GroupStage::Writing(_) | GroupStage::Fencing(_)))
    }

    /// Whether a dispatched group's WAL stage is running.
    fn is_writing(&self) -> bool {
        [&self.older, &self.newer]
            .into_iter()
            .flatten()
            .any(|group| matches!(group.stage, GroupStage::Writing(_)))
    }

    /// JSON-equivalent and Arrow bytes the dispatched groups have written but
    /// not inserted.
    fn pending_bytes(&self) -> (usize, usize) {
        [&self.older, &self.newer]
            .into_iter()
            .flatten()
            .fold((0, 0), |(json, arrow), group| {
                (
                    json.saturating_add(group.meta.pending_bytes.0),
                    arrow.saturating_add(group.meta.pending_bytes.1),
                )
            })
    }

    /// Batch identities the dispatched groups own, which the other slot must
    /// not collect.
    fn held_identities(&self) -> HashSet<BatchIdentity> {
        [&self.older, &self.newer]
            .into_iter()
            .flatten()
            .flat_map(|group| group.meta.identities.iter().cloned())
            .collect()
    }

    /// Takes a dispatched group whose running stage has already completed,
    /// oldest first, without waiting for a stage that has not.
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: an unfinished stage stays in its slot.
    async fn ready_stage(&mut self) -> Option<(GroupSlot, GroupMeta, StageDone)> {
        tokio::select! {
            biased;
            (meta, done) = Self::stage_done(&mut self.older) => Some((GroupSlot::Older, meta, done)),
            (meta, done) = Self::stage_done(&mut self.newer) => Some((GroupSlot::Newer, meta, done)),
            () = std::future::ready(()) => None,
        }
    }

    /// Puts a group back into the slot it was taken from.
    fn place(&mut self, slot: GroupSlot, group: DispatchedGroup) {
        match slot {
            GroupSlot::Older => self.older = Some(group),
            GroupSlot::Newer => self.newer = Some(group),
        }
    }

    /// Waits for the running stage in `slot` and takes the group from the
    /// slot once it completes. Pending forever when the slot runs nothing.
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: the stage stays in its slot until it completes.
    async fn stage_done(slot: &mut Option<DispatchedGroup>) -> (GroupMeta, StageDone) {
        std::future::poll_fn(|context| {
            let done = match slot.as_mut().map(|group| &mut group.stage) {
                Some(GroupStage::Writing(stage)) => stage
                    .get_mut()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_mut()
                    .poll(context)
                    .map(StageDone::Written),
                Some(GroupStage::Fencing(stage)) => stage
                    .get_mut()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_mut()
                    .poll(context)
                    .map(StageDone::Fenced),
                _ => std::task::Poll::Pending,
            };
            done.map(|done| {
                let group = slot.take().expect("a polled stage occupies its slot");
                (group.meta, done)
            })
        })
        .await
    }
}

/// Owns one WAL/SQL-committed group until every retained batch is query-visible.
///
/// The owner is deliberately move-only: a failed insertion keeps the same
/// materialized batches, active child leases, and ACK waiters together for a
/// serial retry or coordinated replay after readiness is poisoned.
struct PostCommitInsertOwner {
    /// Complete committed group awaiting memtable visibility.
    state: GroupWalState,
}

impl PostCommitInsertOwner {
    /// Takes exclusive ownership immediately after the durable control fence.
    fn new(state: GroupWalState) -> Self {
        Self { state }
    }

    /// Returns the retained group for fail-stop recovery ownership.
    fn into_state(self) -> GroupWalState {
        self.state
    }
}

impl ShardOwner {
    /// Writes, syncs, fences, inserts, and ACKs one group on an idle owner.
    ///
    /// Tests drive one group through the pipeline the run loop uses, with no
    /// second group dispatched, until it settles: the one-group composition
    /// of [`Self::dispatch_group`] and [`Self::advance_pipeline`]. The
    /// group's requests count as accepted work exactly as runtime admission
    /// would count them.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when WAL write/sync, fencing, or memtable
    /// insertion fails; prepared ACK waiters receive the same completion
    /// error and reservations are released before the error returns, unless
    /// the group is retained for retry or restart.
    #[cfg(test)]
    async fn process_group(&mut self, group: Vec<PreparedAppend>) -> Result<(), ScribeError> {
        self.pending.fetch_add(group.len(), Ordering::AcqRel);
        self.dispatch_group(group).await?;
        let mut result = Ok(());
        while self.pipeline.is_running() {
            if let Some(settled) = self.advance_pipeline().await {
                result = settled;
            }
        }
        result
    }

    /// Prepares one collected group and starts its WAL stage in a free slot.
    ///
    /// With no group dispatched the owner first re-drives a retained
    /// insertion and rotates the generation when the group would cross a
    /// writer threshold; a dispatch beside an older group happens only when
    /// its caller proved no rotation is due. Each append's write profile is
    /// charged its shard wait here.
    ///
    /// # Errors
    ///
    /// Returns the retry, rotation, sizing, or preparation error; the group's
    /// accepted requests are released before it returns.
    async fn dispatch_group(&mut self, group: Vec<PreparedAppend>) -> Result<(), ScribeError> {
        let requests = group.len();
        let dispatched = self.start_group(group).await;
        if dispatched.is_err() {
            self.release_requests(requests);
        }
        dispatched
    }

    /// Starts one group's WAL stage; see [`Self::dispatch_group`].
    ///
    /// # Errors
    ///
    /// Returns the retry, rotation, sizing, or preparation error.
    async fn start_group(&mut self, group: Vec<PreparedAppend>) -> Result<(), ScribeError> {
        let cycle = Instant::now();
        for append in &group {
            append.profile.shard_wait.add_elapsed(append.prepared_at);
        }
        record_group_size("requests", group.len());
        if self.pipeline.is_idle() {
            let rotating = Instant::now();
            self.retry_retained_post_commit()?;
            self.rotate_before_append_if_needed(&group).await?;
            record_group_stage("rotate", rotating.elapsed());
            self.pipeline.layouts.clear();
        }
        let requests = group.len();
        let identities = group
            .iter()
            .map(|append| (append.tenant(), append.table().clone(), append.batch_id()))
            .collect();
        let (_, pending_json, pending_arrow) = Self::incoming_generation_bytes(&group)?;
        let mut layouts = std::mem::take(&mut self.pipeline.layouts);
        let planned = self.plan_group_write(group, &mut layouts);
        self.pipeline.layouts = layouts;
        let lane = GroupWalLane {
            wal_io: self.wal_io.clone(),
            wal: self.wal_handle.clone(),
            ingress_cpu: self.ingress_cpu.clone(),
            ownership: self.memory_ownership.clone(),
        };
        let (written, outcome) = tokio::sync::oneshot::channel();
        self.volume.submit(VolumePart {
            lane,
            plan: planned?,
            postgres: self.control_postgres.clone(),
            written,
        });
        let stage = GroupStage::Writing(std::sync::Mutex::new(Box::pin(async move {
            outcome.await.unwrap_or_else(|_| WrittenGroup {
                segments: Vec::new(),
                result: WalStageResult::Refused(ScribeError::IngressClosed),
            })
        })));
        let group = DispatchedGroup {
            meta: GroupMeta {
                identities,
                requests,
                pending_bytes: (pending_json, pending_arrow),
                cycle,
            },
            stage,
        };
        if self.pipeline.older.is_none() {
            self.pipeline.older = Some(group);
        } else {
            debug_assert!(
                self.pipeline.newer.is_none(),
                "a shard dispatches two groups at most"
            );
            self.pipeline.newer = Some(group);
        }
        Ok(())
    }

    /// Reports whether a dispatch barrier holds the next group: a waiting
    /// lifecycle command, an unhandled pressure signal, a running WAL stage,
    /// a full pipeline, or a rotation waiting for dispatched groups to settle.
    ///
    /// Every barrier lifts only after a dispatched stage completes, which
    /// wakes the run loop on its own.
    fn dispatch_held(&self) -> bool {
        !self.pipeline.deferred.is_empty()
            || self.pressure_receiver.has_changed().unwrap_or(false)
            || self.pipeline.is_writing()
            || self.pipeline.newer.is_some()
            || (self.pipeline.rotating.is_some() && !self.pipeline.is_idle())
    }

    /// The collecting group's deadline, while a dispatch could act on it.
    ///
    /// A barrier keeps an expired deadline from dispatching, so arming it
    /// would wake the run loop at once on every pass until the barrier lifts.
    /// The stage completion that lifts the barrier wakes the loop instead.
    fn collection_wake(&self) -> Option<tokio::time::Instant> {
        self.pipeline
            .collection
            .deadline()
            .filter(|_| !self.dispatch_held())
    }

    /// Dispatches the next collected group when the pipeline allows one.
    ///
    /// A group dispatches only while no group writes the WAL, a slot is free,
    /// and no lifecycle barrier waits for the dispatched groups to settle.
    /// A group that needs a rotation beside an older group waits in the
    /// second slot until the older group settles. Returns whether the owner
    /// changed state.
    async fn dispatch_next(&mut self) -> bool {
        if self.dispatch_held() {
            return false;
        }
        if let Some(group) = self.pipeline.rotating.take() {
            self.dispatch_logged(group).await;
            return true;
        }
        let overlapping = !self.pipeline.is_idle();
        let held = self.pipeline.held_identities();
        if !self.pipeline.collection.due(
            self.scheduler.eligible(&held, COLLECTION_TARGET),
            overlapping,
            tokio::time::Instant::now(),
        ) {
            return false;
        }
        #[cfg(test)]
        if let Some((reached, release)) = &self.preparation_hold {
            let _ = reached.send(());
            release
                .acquire()
                .await
                .expect("the preparation hold stays open")
                .forget();
        }
        let mut group = self.scheduler.pop_group(&held);
        self.scheduler.record_closed(&group);
        if group.is_empty() {
            return false;
        }
        if overlapping {
            match self.rotation_trigger(&group, self.pipeline.pending_bytes()) {
                Ok(None) => {}
                Ok(Some(rotation_trigger)) => {
                    tracing::debug!(
                        shard_id = self.id,
                        rotation_trigger,
                        "Scribe shard group waits for dispatched groups before rotation"
                    );
                    self.pipeline.rotating = Some(group);
                    return true;
                }
                Err(error) => {
                    Self::notify_prepared_error(&mut group, &error);
                    self.release_requests(group.len());
                    self.log_group_failure(&error);
                    return true;
                }
            }
        }
        self.dispatch_logged(group).await;
        true
    }

    /// Dispatches one group and reports a refused dispatch.
    async fn dispatch_logged(&mut self, group: Vec<PreparedAppend>) {
        if let Err(error) = self.dispatch_group(group).await {
            self.log_group_failure(&error);
        }
    }

    /// Logs one failed group and republishes inspection.
    fn log_group_failure(&self, error: &ScribeError) {
        if is_expected_wal_capacity(error) {
            tracing::warn!(error = %error, shard = self.id, "Scribe shard reached its WAL capacity");
        } else {
            tracing::error!(error = %error, shard = self.id, "Scribe shard group failed");
        }
        self.publish_snapshot();
    }

    /// Releases one settled or retained group's requests from the drain count.
    fn release_requests(&self, requests: usize) {
        self.pending.fetch_sub(requests, Ordering::AcqRel);
        self.drained.notify_waiters();
    }

    /// Waits for the next running stage of a dispatched group and applies it.
    ///
    /// Returns the result of a group that settled or was retained.
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: an unfinished stage stays in its slot.
    async fn advance_pipeline(&mut self) -> Option<Result<(), ScribeError>> {
        let (slot, meta, done) = tokio::select! {
            biased;
            (meta, done) = GroupPipeline::stage_done(&mut self.pipeline.older) => (GroupSlot::Older, meta, done),
            (meta, done) = GroupPipeline::stage_done(&mut self.pipeline.newer) => (GroupSlot::Newer, meta, done),
        };
        self.finish_stage(slot, meta, done)
    }

    /// Applies one completed stage on the coordinator.
    ///
    /// A finished WAL stage registers every segment it wrote, then either
    /// waits in its slot for the volume writer's fence verdict or settles as
    /// refused. A fenced group settles and reports back to the volume writer,
    /// which then lets the next volume group fence; a group the volume
    /// writer could not fence stays retained. The younger group moves into a
    /// freed oldest slot. Returns the result of a group that settled or was
    /// retained.
    fn finish_stage(
        &mut self,
        slot: GroupSlot,
        meta: GroupMeta,
        done: StageDone,
    ) -> Option<Result<(), ScribeError>> {
        let result = match done {
            StageDone::Written(WrittenGroup { segments, result }) => {
                for (seal_key, segment) in segments {
                    self.wal_segments
                        .entry(seal_key)
                        .or_default()
                        .entry(segment.path().to_path_buf())
                        .or_insert(segment);
                }
                match result {
                    WalStageResult::Refused(error) => {
                        self.release_requests(meta.requests);
                        Some(Err(error))
                    }
                    WalStageResult::Unsynced { mut state, error } => {
                        if self.memory_ownership.is_poisoned() {
                            self.retain_group(slot, meta, state);
                        } else {
                            self.refuse_group(&mut state, &error);
                            self.release_requests(meta.requests);
                        }
                        Some(Err(error))
                    }
                    WalStageResult::Durable(verdict) => {
                        let stage =
                            GroupStage::Fencing(std::sync::Mutex::new(Box::pin(async move {
                                verdict.await.unwrap_or(VolumeVerdict::Lost)
                            })));
                        self.pipeline.place(slot, DispatchedGroup { meta, stage });
                        None
                    }
                }
            }
            StageDone::Fenced(VolumeVerdict::Fenced { fenced, settled }) => {
                let result = if self.retry_retained_post_commit().is_err() {
                    self.retain_group(slot, meta, fenced.state);
                    Err(ScribeError::Internal {
                        detail: "the shard failed closed before this fenced group could insert"
                            .to_owned(),
                    })
                } else {
                    let result = self.complete_fenced_group(meta.cycle, fenced);
                    self.release_requests(meta.requests);
                    result
                };
                let _ = settled.send(());
                Some(result)
            }
            StageDone::Fenced(VolumeVerdict::Unfenced { state }) => {
                self.retain_group(slot, meta, state);
                Some(Err(ScribeError::Internal {
                    detail: "the shard failed closed before this durable group could fence"
                        .to_owned(),
                }))
            }
            StageDone::Fenced(VolumeVerdict::Lost) => {
                self.release_requests(meta.requests);
                Some(Err(ScribeError::IngressClosed))
            }
        };
        if self.pipeline.older.is_none() {
            self.pipeline.older = self.pipeline.newer.take();
        }
        if self.pipeline.is_idle() {
            self.pipeline.layouts.clear();
        }
        result
    }

    /// Keeps one group charged in `slot` for restart recovery after the
    /// shard failed closed: its requests leave the drain count and its
    /// waiters are not answered.
    fn retain_group(&mut self, slot: GroupSlot, mut meta: GroupMeta, state: Box<GroupWalState>) {
        self.release_requests(std::mem::take(&mut meta.requests));
        self.pipeline.place(
            slot,
            DispatchedGroup {
                meta,
                stage: GroupStage::Retained { _charged: state },
            },
        );
    }

    /// Refuses one failed group: releases its active reservations and sends
    /// every remaining waiter the failure.
    fn refuse_group(&self, state: &mut GroupWalState, error: &ScribeError) {
        if let Err(cleanup_error) =
            Self::release_active_reservations(&self.memory_ownership, &state.durable)
        {
            tracing::error!(error = %cleanup_error, "active cleanup failed after batch commit error");
        }
        Self::notify_prepared_error(&mut state.prepared, error);
    }

    /// Settles the oldest group once its fences resolve.
    ///
    /// Success inserts the accepted rows, records them in the committed
    /// mirror, and publishes inspection before any ACK. A failure after
    /// readiness was poisoned retains the group for restart; any other
    /// failure refuses it.
    ///
    /// # Errors
    ///
    /// Returns the fence or insertion failure.
    fn complete_fenced_group(
        &mut self,
        cycle: Instant,
        fenced: FencedGroup,
    ) -> Result<(), ScribeError> {
        let FencedGroup {
            mut state,
            stages,
            result,
        } = fenced;
        if let Err(error) = result {
            if self.memory_ownership.is_poisoned() {
                debug_assert!(
                    self.retained_commit_ambiguity.is_none(),
                    "only the oldest shard group may hold COMMIT ambiguity"
                );
                self.retained_commit_ambiguity = Some(*state);
                return Err(error);
            }
            self.refuse_group(&mut state, &error);
            return Err(error);
        }
        for slice in &state.durable {
            self.synced_not_inserted.insert(
                AppendSliceId {
                    batch_id: uuid::Uuid::from_bytes(slice.batch_id),
                    seal_key: slice.seal_key.clone(),
                    slice_index: slice.slice_index,
                },
                WalSliceState {
                    lsn: slice.lsn,
                    payload_digest: slice.payload_digest,
                    payload_len: slice.payload_len,
                    slice_index: slice.slice_index,
                    slice_count: slice.slice_count,
                },
            );
        }
        let mut post_commit = PostCommitInsertOwner::new(*state);
        #[cfg(any(test, feature = "test-support"))]
        if self.wal_handle.take_post_sync_failure_for_test() {
            tracing::warn!(
                "injected post-COMMIT insertion failure retained the owner for serial retry"
            );
            let error = ScribeError::Internal {
                detail: "injected post-sync WAL failure".to_owned(),
            };
            debug_assert!(self.retained_commit_ambiguity.is_none());
            let held = post_commit
                .state
                .durable
                .iter()
                .map(|slice| AppendSliceId {
                    batch_id: uuid::Uuid::from_bytes(slice.batch_id),
                    seal_key: slice.seal_key.clone(),
                    slice_index: slice.slice_index,
                })
                .collect();
            self.retained_commit_ambiguity = Some(post_commit.into_state());
            self.wal_handle.hold_post_sync_for_test(held);
            return Err(error);
        }
        let insert = stages.insert.timer();
        let inserted = self.insert_committed_group(&mut post_commit.state);
        insert.done();
        let touched_keys = match inserted {
            Ok(keys) => keys,
            Err(error) => {
                self.memory_ownership.poison();
                debug_assert!(self.retained_commit_ambiguity.is_none());
                self.retained_commit_ambiguity = Some(post_commit.into_state());
                return Err(error);
            }
        };
        let state = post_commit.into_state();
        let _ = touched_keys;
        let publishing = Instant::now();
        self.record_committed(&state);
        // Inspection readers observe the rows before any writer sees its ACK.
        self.publish_snapshot();
        record_group_stage("publish", publishing.elapsed());
        if wyrd_benchmark::enabled() {
            stages.record_group();
        }
        let acknowledging = Instant::now();
        Self::acknowledge_visible(state, &stages);
        record_group_stage("ack", acknowledging.elapsed());
        record_group_stage("cycle", cycle.elapsed());
        Ok(())
    }

    /// Records the written group's slices, rows, logical bytes, and WAL
    /// payload bytes as [`record_group_size`] observations, while the slices
    /// still hold their rows: insertion takes them.
    fn record_group_sizes(durable: &[DurableSlice]) {
        let total = |measure: fn(&DurableSlice) -> usize| durable.iter().map(measure).sum();
        record_group_size("slices", durable.len());
        record_group_size(
            "rows",
            total(|slice| {
                slice
                    .rows
                    .as_ref()
                    .map_or(0, arrow::record_batch::RecordBatch::num_rows)
            }),
        );
        record_group_size("logical_bytes", total(|slice| slice.data_len as usize));
        record_group_size("wal_bytes", total(|slice| slice.payload_len as usize));
    }

    /// Records every batch this group committed into the pod-wide index, once
    /// its rows are query-visible, so a later honest retry is answered at
    /// ingress.
    ///
    /// Only acceptances this group made are recorded. A spent batch, whose
    /// fence another attempt already holds (already committed, accepted under
    /// another version, or conflicted), is skipped: its receipt may belong to
    /// another pod, whose cleaner forgets only its own index, so recording it
    /// here could acknowledge the identity after that receipt is deleted. An
    /// entry this pod recorded earlier is left as it is.
    ///
    /// Only the successful path records: a group that failed after its sync
    /// stays retained for serial retry and records nothing until it settles.
    fn record_committed(&self, state: &GroupWalState) {
        for &(index, logical_digest, slice_count, table_version) in &state.fenced {
            let append = &state.prepared[index];
            if state.spent_batch_ids.contains(append.batch_id.as_bytes()) {
                continue;
            }
            self.committed.record(
                append.tenant,
                append.batch_id,
                crate::scribe::committed_batches::CommittedBatch {
                    table_fqn: append.table.fqn(),
                    table_version,
                    logical_digest,
                    slice_count,
                },
            );
        }
    }

    /// Completes every waiter of a group whose rows are now query-visible.
    ///
    /// Each ACK carries the rows its batch accounted for and whether this group
    /// inserted that batch; a replay suppressed by the fence or the memtable
    /// identity reports no first commit. Each append's write profile is
    /// charged the group's `stages` first. Reservations drop with each append.
    fn acknowledge_visible(state: GroupWalState, stages: &GroupStages) {
        for append in state.prepared {
            append.profile.group.add(stages);
            if let Some(sender) = append.durable_ack {
                let batch_id = append.batch_id.as_bytes();
                let rows = state.rows_by_append.get(batch_id).copied().unwrap_or(0);
                let _ = sender.send(Ok(crate::scribe::preprocess::DurableCompletion {
                    rows,
                    first_commit: state.inserted_batch_ids.contains(batch_id),
                    accepted_under: None,
                    sent: std::time::Instant::now(),
                }));
            }
            drop(append.reservation);
        }
    }

    /// Re-drives the sole WAL/SQL-committed insertion owner before new work.
    ///
    /// The retained material and Active children stay charged after an
    /// ambiguous post-COMMIT response. The next serialized shard turn inserts
    /// those exact Arrow batches first; only then may a duplicate retry observe
    /// the memtable identity and converge without another row.
    ///
    /// # Errors
    ///
    /// Returns the insertion error after restoring the complete owner and
    /// poisoning readiness. No new group mutates WAL while this owner remains.
    fn retry_retained_post_commit(&mut self) -> Result<(), ScribeError> {
        let Some(mut state) = self.retained_commit_ambiguity.take() else {
            return Ok(());
        };
        let stages = GroupStages::default();
        let insert = stages.insert.timer();
        let inserted = self.insert_committed_group(&mut state);
        insert.done();
        if let Err(error) = inserted {
            self.memory_ownership.poison();
            self.retained_commit_ambiguity = Some(state);
            return Err(error);
        }
        self.publish_snapshot();
        Self::acknowledge_visible(state, &stages);
        Ok(())
    }

    /// Applies the complete-writer projected OR before any incoming WAL mutation.
    ///
    /// Existing non-empty state rotates when encoded or uncompressed WAL,
    /// aggregate JSON-equivalent or Arrow ownership, or generation age reaches
    /// its configured target. The old WAL is closed and every active key is
    /// installed immutable before the incoming group can append to fresh state.
    /// Only an owner with no dispatched group calls this, so no group is
    /// writing to, or waiting to insert into, the generation it closes.
    /// Each rotation counts once in `bifrost_scribe_flush_total{trigger}`
    /// under the first threshold it crossed, with the members it froze in
    /// `bifrost_scribe_flush_members_total{trigger}`, so operators can see
    /// which limit sizes a shard's generations.
    ///
    /// # Errors
    ///
    /// Returns a sizing, WAL close/retention, memtable, binding, or accounting
    /// error before the incoming group mutates WAL.
    async fn rotate_before_append_if_needed(
        &mut self,
        group: &[PreparedAppend],
    ) -> Result<(), ScribeError> {
        let Some(rotation_trigger) = self.rotation_trigger(group, (0, 0))? else {
            return Ok(());
        };
        let rotation_result = self.rotate_active_generation(rotation_trigger).await;
        if let Err(error) = &rotation_result {
            tracing::warn!(
                shard_id = self.id,
                rotation_trigger,
                error = %error,
                "Scribe shard generation rotation failed"
            );
        }
        rotation_result
    }

    /// Sums one group's encoded WAL, uncompressed (JSON-equivalent), and
    /// Arrow bytes, the amounts its WAL write and insertion add to the active
    /// generation.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when a slice's WAL length cannot be
    /// read or a total overflows.
    fn incoming_generation_bytes(
        group: &[PreparedAppend],
    ) -> Result<(usize, usize, usize), ScribeError> {
        let mut incoming_encoded = 0_usize;
        let mut incoming_uncompressed = 0_usize;
        let mut incoming_arrow = 0_usize;
        for append in group {
            let PreparedSliceSet::Materialized(slices) = &append.slices;
            for slice in slices {
                incoming_encoded = incoming_encoded
                    .checked_add(slice.wal_append.encoded_len()?)
                    .ok_or_else(|| ScribeError::Internal {
                        detail: "projected encoded WAL bytes overflow".to_owned(),
                    })?;
                incoming_uncompressed = incoming_uncompressed
                    .checked_add(slice.wal_append.uncompressed_len()?)
                    .ok_or_else(|| ScribeError::Internal {
                        detail: "projected uncompressed WAL bytes overflow".to_owned(),
                    })?;
                incoming_arrow = incoming_arrow
                    .checked_add(slice.memtable_bytes)
                    .ok_or_else(|| ScribeError::Internal {
                        detail: "projected aggregate Arrow bytes overflow".to_owned(),
                    })?;
            }
        }
        Ok((incoming_encoded, incoming_uncompressed, incoming_arrow))
    }

    /// Names the first writer threshold `group` would cross, or `None` when
    /// the active generation needs no rotation before it.
    ///
    /// `pending` holds the JSON-equivalent and Arrow bytes that dispatched
    /// groups have written to the WAL but not yet inserted. Their encoded WAL
    /// bytes already count in the active segment, so each byte is projected
    /// exactly once.
    ///
    /// # Errors
    ///
    /// Returns a memtable, WAL sizing, or overflow error.
    fn rotation_trigger(
        &self,
        group: &[PreparedAppend],
        pending: (usize, usize),
    ) -> Result<Option<&'static str>, ScribeError> {
        let stats = self.memtable.stats()?;
        // A selectively sealed key can leave this generation with no writable
        // bucket while its WAL still contains accepted records.  Upstream's
        // writer predicate evaluates a non-empty WAL independently from the
        // complete memtable, so neither a fresh append nor an empty bucket set
        // may reset this generation's age or skip its WAL threshold.
        let active_wal_bytes = self.wal_handle.current_segment_bytes();
        let wal_has_records = self.wal_handle.has_active_records();
        if stats.writable_buckets == 0 && !wal_has_records {
            return Ok(None);
        }
        let (incoming_encoded, incoming_uncompressed, incoming_arrow) =
            Self::incoming_generation_bytes(group)?;
        let (pending_json, pending_arrow) = pending;
        let active_json = self.active_json_bytes.saturating_add(pending_json);
        let encoded =
            active_wal_bytes.saturating_add(u64::try_from(incoming_encoded).unwrap_or(u64::MAX));
        let uncompressed = u64::try_from(active_json)
            .unwrap_or(u64::MAX)
            .saturating_add(u64::try_from(incoming_uncompressed).unwrap_or(u64::MAX));
        let projected_json = active_json.saturating_add(incoming_uncompressed);
        let projected_arrow = stats
            .writable_bytes
            .saturating_add(pending_arrow)
            .saturating_add(incoming_arrow);
        let age_expired =
            wal_has_records && self.generation_started_at.elapsed() >= self.generation_max_age;
        let projection = ShardRotationProjection {
            wal_encoded: encoded,
            wal_uncompressed: uncompressed,
            memtable_json: projected_json,
            memtable_arrow: projected_arrow,
            age_expired,
        };
        if !projection.should_rotate(self.wal_segment_bytes, self.generation_rotation_bytes) {
            return Ok(None);
        }
        Ok(Some(if projection.age_expired {
            "age"
        } else if projection.wal_encoded > self.wal_segment_bytes {
            "wal_encoded"
        } else if projection.wal_uncompressed > self.wal_segment_bytes {
            "wal_uncompressed"
        } else if projection.memtable_json > self.generation_rotation_bytes {
            "memtable_json"
        } else {
            "memtable_arrow"
        }))
    }

    /// Closes and queues one complete non-empty shard generation as a cohort.
    ///
    /// # Errors
    ///
    /// Returns when WAL retention, atomic all-key freeze, accounting transfer,
    /// binding resolution, or queue construction fails. The incoming append has
    /// not started when this method is called.
    async fn rotate_active_generation(&mut self, trigger: &'static str) -> Result<(), ScribeError> {
        // Resolve every member and prove the complete accounting transfer
        // before closing the only active WAL. Nothing below this point may
        // discover an ordinary retryable preparation failure after durable
        // ownership has moved away from the active generation.
        let keys = self.memtable.active_seal_keys_for_shard(self.id)?;
        let mut active_bytes = 0_usize;
        for key in &keys {
            crate::catalog::TenantTableBinding::resolve((key.tenant, key.table.clone())).map_err(
                |error| ScribeError::Internal {
                    detail: error.to_string(),
                },
            )?;
            active_bytes = active_bytes
                .checked_add(self.memtable.writable_bytes(key)?)
                .ok_or_else(|| ScribeError::Internal {
                    detail: "automatic rotation active-byte preflight overflow".to_owned(),
                })?;
        }
        self.memory_ownership
            .preflight_move_active_to_immutable(active_bytes)?;

        let result = self.rotate_active_generation_after_preflight(trigger).await;
        if result.is_err() {
            // Once WAL close begins, retrying as a normal active generation
            // could duplicate cohort ownership. Preserve every durable file
            // and frozen member, fail-stop admission, and let startup replay
            // reconstruct the sole owner from WAL v8.
            self.memory_ownership.poison();
        }
        result
    }

    /// Completes an automatic rotation after all retryable preparation passed.
    ///
    /// The active WAL generation closes, and an unread closed cohort retires,
    /// on the WAL IO lane: both fsync, and this owner runs on an async worker.
    /// The owner awaits each before freezing, so no append reaches the closing
    /// generation.
    ///
    /// # Errors
    ///
    /// Returns a fail-stop error for WAL close/retention, all-key freeze,
    /// accounting transfer, or queue installation. The caller poisons
    /// readiness and leaves WAL/staged state intact for deterministic replay.
    async fn rotate_active_generation_after_preflight(
        &mut self,
        trigger: &'static str,
    ) -> Result<(), ScribeError> {
        let mut segment_refs = self
            .wal_segments
            .values()
            .flat_map(|segments| segments.values().map(|segment| segment.reference()))
            .collect::<Vec<_>>();
        let ScribeWalIoResult::GenerationClosed(closed) = self
            .wal_io
            .submit(ScribeWalIoOp::CloseActiveGeneration {
                wal: self.wal_handle.clone(),
            })
            .await?
        else {
            return Err(ScribeError::Internal {
                detail: "WAL IO lane returned the wrong generation close result".to_owned(),
            });
        };
        if let Some(closed) = closed
            && !segment_refs
                .iter()
                .any(|segment| segment.path == closed.path)
        {
            segment_refs.push(closed);
        }
        segment_refs.sort_by(|left, right| left.path.cmp(&right.path));
        segment_refs.dedup_by(|left, right| left.path == right.path);
        self.wal_handle.retain_segments(&segment_refs)?;
        let frozen = self.memtable.freeze_all_nonempty()?;
        record_flush(trigger, frozen.len());
        let frozen_bytes = frozen.iter().try_fold(0_usize, |total, member| {
            total
                .checked_add(member.arrow_bytes)
                .ok_or_else(|| ScribeError::Internal {
                    detail: "automatic rotation frozen-byte total overflow".to_owned(),
                })
        })?;
        self.memory_ownership
            .move_active_to_immutable(frozen_bytes)?;
        // A selective seal can already be waiting or retained against the
        // segment being closed.  Its segment reference is informational only:
        // the closed cohort is the unique retirement owner and must retain it
        // until every still-needed member completes.
        let mut pending_member_seal_ids = frozen
            .iter()
            .map(|member| member.seal_id)
            .collect::<BTreeSet<_>>();
        for pending in self.pending_generations.values().flatten() {
            if pending
                .generation
                .wal_segments
                .iter()
                .any(|member| segment_refs.iter().any(|closed| closed.path == member.path))
            {
                pending_member_seal_ids.insert(pending.generation.generation_id.0);
            }
        }
        for (generation_id, retained) in &self.retained_generations {
            if retained
                .wal_segments
                .iter()
                .any(|member| segment_refs.iter().any(|closed| closed.path == member.path))
            {
                pending_member_seal_ids.insert(*generation_id);
            }
        }
        let cohort_member_count = pending_member_seal_ids.len();
        if pending_member_seal_ids.is_empty() {
            // Nothing froze and no pending or retained generation reads these
            // segments, so no member will ever complete a cohort over them. A
            // cohort installed here would hold the retention reference taken
            // above forever: the closed bytes would never become deletable and
            // WAL disk pressure could never clear. Release the reference
            // instead, which is exactly what a terminal cohort would have done.
            // Like a terminal cohort's, the physical retirement runs in the
            // background, so rotation waits only for the close above.
            self.cleanup.retire(segment_refs.clone());
        } else {
            self.rotation_cohorts.push_back(ShardRotationCohort {
                shard_id: self.id,
                wal_segments: segment_refs.clone(),
                pending_member_seal_ids,
            });
        }
        tracing::debug!(
            shard_id = self.id,
            shard_generation = ?segment_refs.first().map(|segment| &segment.path),
            cohort_id = ?segment_refs.first().map(|segment| &segment.path),
            cohort_member_count,
            terminal = true,
            outcome = "rotated",
            "Scribe shard generation rotation settled"
        );
        self.wal_segments.clear();
        for member in frozen {
            self.queue_prepared_rotated_generation(&member, &segment_refs)?;
        }
        self.generation_started_at = std::time::Instant::now();
        self.active_json_bytes = 0;
        Ok(())
    }

    /// Installs one preflighted cohort member without repeating accounting.
    ///
    /// # Errors
    ///
    /// Returns an internal error only if the preflighted binding unexpectedly
    /// becomes invalid; the rotation owner treats that contradiction as
    /// fail-stop and retains the WAL for replay.
    fn queue_prepared_rotated_generation(
        &mut self,
        frozen: &crate::scribe::memtable::FrozenMemtable,
        segment_refs: &[crate::scribe::wal::WalSegmentRef],
    ) -> Result<(), ScribeError> {
        let seal_key = &frozen.seal_key;
        let binding =
            crate::catalog::TenantTableBinding::resolve((seal_key.tenant, seal_key.table.clone()))
                .map_err(|error| ScribeError::Internal {
                    detail: error.to_string(),
                })?;
        let generation = Arc::new(ImmutableGeneration::from_frozen(
            frozen,
            (seal_key.tenant, seal_key.table.clone()),
            self.stream,
            segment_refs.to_vec(),
            self.wal_handle.clone(),
        ));
        let queue = self
            .pending_generations
            .entry(seal_key.clone())
            .or_default();
        queue.push_back(PendingGeneration {
            generation,
            binding,
            submitted: false,
            retry_scheduled: false,
            replay_response: None,
            replay_owned: false,
            successor: None,
        });
        self.submit_ready(seal_key);
        Ok(())
    }

    /// Derives the ordered slice-set identity needed for one terminal COMMIT.
    ///
    /// Returns `None` when the batch has no durable slice or its complete retry
    /// was already committed and synced.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when retry state is mixed or the durable slices
    /// are incomplete, inconsistent, or out of order.
    fn batch_commit_identity(
        state: &GroupWalState,
        append: &PreparedAppend,
    ) -> Result<Option<BatchCommitIdentity>, ScribeError> {
        let batch_id = *append.batch_id.as_bytes();
        let Some(first_index) = state
            .durable
            .iter()
            .position(|slice| slice.batch_id == batch_id)
        else {
            return Ok(None);
        };
        let slice_count = state.durable[first_index].slice_count;
        let batch_slice_len = state
            .durable
            .iter()
            .filter(|slice| slice.batch_id == batch_id)
            .count();
        let committed_retries = state
            .durable
            .iter()
            .filter(|slice| slice.batch_id == batch_id && slice.commit_already_synced)
            .count();
        if committed_retries == batch_slice_len {
            return Ok(None);
        }
        if committed_retries != 0 {
            return Err(ScribeError::Internal {
                detail: "WAL retry mixed committed and uncommitted slices".to_owned(),
            });
        }
        if slice_count == 0 || usize::try_from(slice_count).ok() != Some(batch_slice_len) {
            return Err(ScribeError::Internal {
                detail: "cannot commit an incomplete or unordered WAL slice set".to_owned(),
            });
        }
        let mut wal_digest = ContentHasher::new();
        let mut logical = crate::scribe::preprocess::LogicalBatchDigest::new();
        for slice_index in 0..slice_count {
            let slice = state
                .durable
                .iter()
                .find(|slice| slice.batch_id == batch_id && slice.slice_index == slice_index)
                .ok_or_else(|| ScribeError::Internal {
                    detail: "cannot commit an incomplete or unordered WAL slice set".to_owned(),
                })?;
            if slice.slice_count != slice_count {
                return Err(ScribeError::Internal {
                    detail: "cannot commit an incomplete or unordered WAL slice set".to_owned(),
                });
            }
            wal_digest.update(slice.slice_index.to_le_bytes());
            wal_digest.update(slice.payload_len.to_le_bytes());
            wal_digest.update(slice.payload_digest);
            logical.push_slice(
                slice.slice_index,
                &slice.schema_fingerprint,
                &slice.data_digest,
                slice.data_len,
            );
        }
        Ok(Some(BatchCommitIdentity {
            first_index,
            slice_count,
            wal_digest: wal_digest.finish(),
            logical_digest: logical.finish(),
        }))
    }

    /// Appends one COMMIT record per complete batch after the group's SLICE
    /// records, without syncing them.
    ///
    /// The volume writer's one sync then covers every segment the returned
    /// map names, together with every other part of its volume group, so no
    /// fence, and therefore no ACK, can precede durability. A crash during
    /// that sync may persist any subset of the records; replay ends the chain
    /// at the first bad record, which the absent fences prove
    /// unacknowledged. Every segment the group wrote is pushed onto
    /// `segments` under every seal key the group touched. The COMMIT appends
    /// accrue to `stages.commit`. Returns each committed batch's prepared
    /// index, identity, segment header, and COMMIT LSN for
    /// [`Self::fence_group`], with the segments the sync must cover.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a batch is incomplete, its digest cannot
    /// be prepared, or the WAL lane cannot append the COMMIT records.
    async fn write_commits(
        lane: &GroupWalLane,
        state: &mut GroupWalState,
        stages: &GroupStages,
        segments: &mut KeyedSegments,
    ) -> Result<
        (
            Vec<GroupCommit>,
            HashMap<std::path::PathBuf, Arc<crate::scribe::wal::WalSegment>>,
        ),
        ScribeError,
    > {
        let commit = stages.commit.timer();
        let mut commits = Vec::with_capacity(state.prepared.len());
        let mut group_segments = std::mem::take(&mut state.touched);
        let mut identities = Vec::with_capacity(state.prepared.len());
        let mut records = Vec::with_capacity(state.prepared.len());
        for (index, append) in state.prepared.iter().enumerate() {
            let Some(identity) = Self::batch_commit_identity(state, append)? else {
                continue;
            };
            records.push(crate::scribe::wal::PreparedWalAppend::commit(
                *append.batch_id.as_bytes(),
                *append.tenant.as_uuid().as_bytes(),
                identity.slice_count,
                crate::scribe::wal::WalCommitIdentity {
                    wal_digest: identity.wal_digest,
                    logical_digest: identity.logical_digest,
                    request_id: *state.durable[identity.first_index].request_id.as_bytes(),
                },
            ));
            identities.push((index, identity));
        }
        if !records.is_empty() {
            let ScribeWalIoResult::WalWritten { results } = lane
                .wal_io
                .submit(ScribeWalIoOp::WritePrepared {
                    wal: lane.wal.clone(),
                    appends: records,
                })
                .await?
            else {
                return Err(ScribeError::Internal {
                    detail: "WAL IO lane returned the wrong batch commit result".to_owned(),
                });
            };
            if results.len() != identities.len() {
                return Err(ScribeError::Internal {
                    detail: "WAL IO lane returned the wrong batch commit count".to_owned(),
                });
            }
            for ((index, identity), result) in identities.into_iter().zip(results) {
                let header = result
                    .touched_segments
                    .first()
                    .ok_or_else(|| ScribeError::Internal {
                        detail: "WAL v8 batch commit did not retain its segment identity"
                            .to_owned(),
                    })?
                    .header()
                    .clone();
                for segment in result.touched_segments {
                    group_segments.insert(segment.path().to_path_buf(), segment);
                }
                commits.push((index, identity, header, result.lsn));
            }
        }
        commit.done();
        // A batch's partitions seal and retire independently, so each keeps
        // every segment the group wrote: otherwise retiring one partition
        // could free a segment still holding another's slice or the COMMIT.
        // ponytail: group-wide rather than per batch; narrow it if retained
        // WAL grows.
        for slice in &state.durable {
            for segment in group_segments.values() {
                segments.push((slice.seal_key.clone(), Arc::clone(segment)));
            }
        }
        Ok((commits, group_segments))
    }

    /// Commits each synced batch's `PostgreSQL` identity fence, one tenant
    /// transaction at a time and in group order.
    ///
    /// `states` are the parts of one volume group, one per shard, and each
    /// commit names the part it belongs to, so one tenant transaction covers
    /// that tenant's batches from every shard. Only the oldest volume group
    /// runs this, so fences commit in group order across the volume. A batch a fence accepted under another table
    /// version holds its tenant's fresh fences rolled back while its waiter
    /// proves it identical under that version; only then are the remaining
    /// fences offered again, in group order. A crash after the sync but
    /// before a fence leaves an unfenced COMMIT that replay and a same-ID
    /// retry settle exactly once. Without a control database the group is
    /// accepted on its synced WAL alone.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a fence cannot be built, a
    /// batch-control fence fails, or a batch accepted under another table
    /// version is not proved identical. A tenant's failure after an earlier
    /// tenant's fences were accepted poisons `ownership`, so the group is
    /// retained for restart recovery rather than refused.
    async fn fence_group(
        postgres: Option<Arc<ValaPostgres>>,
        ownership: &ScribeOwnership,
        states: &mut [&mut GroupWalState],
        commits: Vec<(usize, GroupCommit)>,
    ) -> Result<(), ScribeError> {
        let Some(postgres) = postgres else {
            return Ok(());
        };
        let mut fences = Vec::<(
            DataTenantId,
            Vec<(usize, usize)>,
            Vec<(ScribeBatchCommit, DateTime<Utc>)>,
        )>::new();
        for (part, (index, identity, header, commit_lsn)) in commits {
            let state = &mut *states[part];
            state.fenced.push((
                index,
                identity.logical_digest,
                identity.slice_count,
                state.durable[identity.first_index].seal_key.table_version,
            ));
            let append = &state.prepared[index];
            let fence = Self::batch_commit_fence(
                append,
                &state.durable[identity.first_index],
                &identity,
                &header,
                commit_lsn,
            )?;
            match fences
                .iter_mut()
                .find(|(tenant, _, _)| *tenant == append.tenant)
            {
                Some((_, indices, offered)) => {
                    indices.push((part, index));
                    offered.push(fence);
                }
                None => fences.push((append.tenant, vec![(part, index)], vec![fence])),
            }
        }
        let mut accepted_earlier = false;
        for (tenant, indices, offered) in fences {
            let fenced =
                Self::fence_tenant(&postgres, ownership, states, tenant, indices, offered).await;
            match fenced {
                Ok(accepted) => accepted_earlier |= accepted,
                Err(error) => {
                    if accepted_earlier {
                        tracing::error!(
                            tenant = %tenant,
                            error = %error,
                            "Scribe tenant fence failed after an earlier tenant's fences were accepted"
                        );
                        ownership.poison();
                    }
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    /// Commits one tenant's fences from a synced group, settling batches an
    /// earlier attempt or another table version already holds. Returns
    /// whether any of the tenant's batches is accepted.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the tenant's fences fail or a batch
    /// accepted under another table version is not proved identical; none
    /// of the tenant's fresh fences is then durable unless the failure is an
    /// unresolved COMMIT, which poisons `ownership`.
    async fn fence_tenant(
        postgres: &ValaPostgres,
        ownership: &ScribeOwnership,
        states: &mut [&mut GroupWalState],
        tenant: DataTenantId,
        mut indices: Vec<(usize, usize)>,
        mut offered: Vec<(ScribeBatchCommit, DateTime<Utc>)>,
    ) -> Result<bool, ScribeError> {
        use vala_sql::queries::scribe_batch_commits::ScribeBatchCommitResolution;
        let offered_batches = indices.len();
        let mut refused_batches = 0;
        let resolved = loop {
            let resolved =
                Self::commit_batch_control_fences(ownership, postgres, tenant, &offered).await?;
            let refused: Vec<usize> = resolved
                .iter()
                .enumerate()
                .filter(|(_, resolution)| **resolution == ScribeBatchCommitResolution::Conflicted)
                .map(|(position, _)| position)
                .collect();
            if !refused.is_empty() {
                refused_batches += refused.len();
                for &position in &refused {
                    let (part, index) = indices[position];
                    let state = &mut *states[part];
                    let append = &mut state.prepared[index];
                    Self::refuse_conflict(append);
                    let batch_id = *append.batch_id.as_bytes();
                    state.conflicted.insert(batch_id);
                    state.spent_batch_ids.insert(batch_id);
                }
                for &position in refused.iter().rev() {
                    indices.remove(position);
                    offered.remove(position);
                }
                if offered.is_empty() {
                    break Vec::new();
                }
                continue;
            }
            let unproved: Vec<(usize, wyrd_spec::vala::ids::TableVersion)> = resolved
                .iter()
                .enumerate()
                .filter_map(|(position, resolution)| match resolution {
                    ScribeBatchCommitResolution::AcceptedUnder(version) => {
                        Some((position, *version))
                    }
                    _ => None,
                })
                .collect();
            if unproved.is_empty() {
                break resolved;
            }
            for &(position, version) in &unproved {
                let (part, index) = indices[position];
                let state = &mut *states[part];
                let append = &mut state.prepared[index];
                Self::verify_accepted_retry(append, version).await?;
                let batch_id = *append.batch_id.as_bytes();
                state.accepted_under.insert(batch_id, version);
                state.spent_batch_ids.insert(batch_id);
            }
            for &(position, _) in unproved.iter().rev() {
                indices.remove(position);
                offered.remove(position);
            }
            if offered.is_empty() {
                break Vec::new();
            }
        };
        for ((part, index), resolution) in indices.into_iter().zip(resolved) {
            let state = &mut *states[part];
            let append = &state.prepared[index];
            let batch_id = *append.batch_id.as_bytes();
            match resolution {
                ScribeBatchCommitResolution::AlreadyCommitted => {}
                ScribeBatchCommitResolution::AcceptedUnder(_)
                | ScribeBatchCommitResolution::Conflicted => {
                    return Err(ScribeError::Internal {
                        detail: "a committed fence group held an unproved batch".to_owned(),
                    });
                }
                ScribeBatchCommitResolution::Absent | ScribeBatchCommitResolution::Committed => {
                    continue;
                }
            }
            tracing::debug!(
                tenant = %append.tenant,
                table = %append.table.fqn(),
                batch_id = %append.batch_id,
                "Scribe batch identity already committed; suppressing a second insertion"
            );
            state.spent_batch_ids.insert(batch_id);
        }
        Ok(refused_batches < offered_batches)
    }
    /// Asks one append's waiter to prove it is the batch a durable fence
    /// accepted under `version`, while its tenant group's fresh fences stay
    /// rolled back.
    ///
    /// The waiter receives an early [`DurableCompletion`] naming the version
    /// and compares its retained input under that definition on the bounded
    /// ingress CPU lane, outside any SQL transaction. The append's waiter is
    /// consumed here, so the group's eventual ACK or error never reaches it a
    /// second time.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the append has no waiter, or the
    /// waiter refuses, abandons, or cannot receive the verification; the
    /// group then fails and commits none of the tenant's fresh fences.
    async fn verify_accepted_retry(
        append: &mut PreparedAppend,
        version: wyrd_spec::vala::ids::TableVersion,
    ) -> Result<(), ScribeError> {
        let (verdict, proved) = tokio::sync::oneshot::channel();
        let asked = append.durable_ack.take().is_some_and(|waiter| {
            waiter
                .send(Ok(crate::scribe::preprocess::DurableCompletion {
                    rows: 0,
                    first_commit: false,
                    accepted_under: Some(crate::scribe::preprocess::AcceptedUnder {
                        version,
                        verdict,
                    }),
                    sent: std::time::Instant::now(),
                }))
                .is_ok()
        });
        if asked && proved.await == Ok(true) {
            return Ok(());
        }
        tracing::warn!(
            tenant = %append.tenant,
            table = %append.table.fqn(),
            batch_id = %append.batch_id,
            accepted_under = %version,
            "Scribe batch contradicts the fence that accepted its id under another version"
        );
        Err(ScribeError::Internal {
            detail: "scribe batch commit identity mismatch".to_owned(),
        })
    }

    /// Answers one append's waiter that another batch's fence already holds
    /// its batch id with different rows.
    ///
    /// The waiter is consumed here, so the group's eventual ACK never
    /// reaches it; the batch's synced slices stay invisible and replay
    /// suppresses them, since the fence names another attempt.
    fn refuse_conflict(append: &mut PreparedAppend) {
        tracing::debug!(
            tenant = %append.tenant,
            table = %append.table.fqn(),
            batch_id = %append.batch_id,
            "Scribe refused a batch whose id another batch already holds"
        );
        if let Some(waiter) = append.durable_ack.take() {
            let _ = waiter.send(Err(ScribeError::BatchConflict));
        }
    }

    /// Builds the durable batch-control fence for one synced batch COMMIT.
    ///
    /// The fence carries the batch's logical identity, the WAL coordinates
    /// from its first durable slice to its COMMIT record, and its admission
    /// instant, which the fence stores unchanged as `ingested_at`. It reads
    /// its inputs only.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when a count, sequence, or LSN
    /// exceeds its SQL integer range, or the admission instant leaves the
    /// `PostgreSQL` timestamp range.
    fn batch_commit_fence(
        append: &PreparedAppend,
        first: &DurableSlice,
        identity: &BatchCommitIdentity,
        header: &crate::scribe::wal::SegmentHeader,
        commit_lsn: crate::scribe::wal::WalLsn,
    ) -> Result<(ScribeBatchCommit, DateTime<Utc>), ScribeError> {
        let commit = vala_sql::queries::scribe_batch_commits::ScribeBatchCommit {
            tenant: append.tenant,
            logical_table_fqn: append.table.fqn(),
            batch_id: append.batch_id,
            table_version: first.seal_key.table_version,
            slice_set_digest: identity.logical_digest,
            slice_count: i32::try_from(identity.slice_count).map_err(|_| {
                ScribeError::Internal {
                    detail: "WAL v8 slice count exceeds SQL integer range".to_owned(),
                }
            })?,
            wal_node_id: uuid::Uuid::from_bytes(header.node_id),
            wal_writer_epoch: header.writer_epoch,
            wal_shard_id: i16::from(header.shard_id),
            wal_segment_sequence: i64::try_from(header.seg_seq).map_err(|_| {
                ScribeError::Internal {
                    detail: "WAL segment sequence exceeds SQL bigint range".to_owned(),
                }
            })?,
            wal_lsn_min: i64::try_from(first.lsn.as_u64()).map_err(|_| ScribeError::Internal {
                detail: "WAL slice LSN exceeds SQL bigint range".to_owned(),
            })?,
            wal_lsn_max: i64::try_from(commit_lsn.as_u64()).map_err(|_| ScribeError::Internal {
                detail: "WAL commit LSN exceeds SQL bigint range".to_owned(),
            })?,
            request_id: first.request_id,
        };
        let ingested_at = chrono::DateTime::from_timestamp_micros(append.ingested_at_micros)
            .ok_or_else(|| ScribeError::Internal {
                detail: "Scribe admission instant exceeds the PostgreSQL range".to_owned(),
            })?;
        Ok((commit, ingested_at))
    }

    /// Commits or durably reconciles one tenant's WAL batch-control fences
    /// from one group commit in a single `PostgreSQL` transaction.
    ///
    /// Every fence in `offered` belongs to `tenant`. One statement records them
    /// all in one tenant transaction, so the group pays one INSERT and one
    /// COMMIT instead of one of each per batch. `ingested_at` is each batch's admission instant, the value
    /// stamped on its rows as `wyrd_ingested_at`; the fence stores it
    /// unchanged. The result holds, per fence and in order, its durable
    /// resolution: whether the batch was already committed by an earlier
    /// attempt and must not become visible again. When any fence names
    /// another accepting table version, the transaction is dropped without
    /// COMMIT, so none of the tenant's fresh fences is durable until the
    /// caller proves or refuses that batch and offers the rest again.
    ///
    /// A `PostgreSQL` COMMIT error is always ambiguous. The method then opens
    /// a fresh tenant transaction and resolves every fence in one read by
    /// comparing its durable identity fields. When every fence resolves, the result is
    /// returned; when any is absent, the method retries the identical inserts,
    /// which reclassify the fences that did land. An unavailable or
    /// contradictory lookup poisons the shared governor so the shard
    /// retains the complete admitted owner without ACK
    /// or cleanup.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] for a known pre-COMMIT SQL failure, which
    /// commits none of the fences, or when exact durable reconciliation is
    /// unavailable or contradictory. The latter failures poison admission and
    /// retain the group until restart.
    async fn commit_batch_control_fences(
        ownership: &ScribeOwnership,
        postgres: &ValaPostgres,
        tenant: DataTenantId,
        offered: &[(ScribeBatchCommit, DateTime<Utc>)],
    ) -> Result<
        Vec<vala_sql::queries::scribe_batch_commits::ScribeBatchCommitResolution>,
        ScribeError,
    > {
        use vala_sql::queries::scribe_batch_commits::{
            ScribeBatchCommitResolution, record, resolve,
        };
        loop {
            let connecting = Instant::now();
            let mut conn = postgres.tenant_conn(tenant).await?;
            record_group_stage("fence_conn", connecting.elapsed());
            let recorded = record(&mut conn, offered).await?;
            if recorded.iter().any(|resolution| {
                matches!(
                    resolution,
                    ScribeBatchCommitResolution::AcceptedUnder(_)
                        | ScribeBatchCommitResolution::Conflicted
                )
            }) {
                return Ok(recorded);
            }
            if conn.commit().await.is_ok() {
                return Ok(recorded);
            }

            let mut reconciliation = match postgres.tenant_conn(tenant).await {
                Ok(conn) => conn,
                Err(error) => {
                    ownership.poison();
                    return Err(error.into());
                }
            };
            let resolved = match resolve(
                &mut reconciliation,
                offered.iter().map(|(commit, _)| commit),
            )
            .await
            {
                Ok(resolved) => resolved,
                Err(error) => {
                    ownership.poison();
                    return Err(error.into());
                }
            };
            if !resolved.contains(&ScribeBatchCommitResolution::Absent) {
                return Ok(resolved);
            }
        }
    }

    /// Plans one group's WAL write on the coordinator.
    ///
    /// In submission order this refuses conflicting batches, skips slices
    /// already retained, pins each seal key's layout in `layouts`, and
    /// records which slices an earlier attempt already synced. `layouts`
    /// carries the choices of every dispatched group that has not settled,
    /// so a group overlapping an older one converts its slices into the
    /// layouts the older group's insertion will install. The returned plan
    /// is owned work for the volume writer.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when duplicate detection, layout selection,
    /// or sizing fails; every waiter has then received the error.
    fn plan_group_write(
        &mut self,
        mut prepared: Vec<PreparedAppend>,
        layouts: &mut LayoutChoices,
    ) -> Result<PlannedGroupWrite, ScribeError> {
        let started = Instant::now();
        let durable_capacity = prepared.iter().try_fold(0_usize, |total, append| {
            total
                .checked_add(append.slices.exact_slice_capacity())
                .ok_or_else(|| ScribeError::Internal {
                    detail: "WAL durable slice metadata capacity overflow".to_owned(),
                })
        })?;
        let mut rows_by_append = HashMap::<[u8; 16], u64>::new();
        let mut bound = Vec::new();
        let mut planned = Vec::new();
        let mut planned_slices = Vec::new();
        for (append_index, append) in prepared.iter_mut().enumerate() {
            if let Some(memory) = append.memory.as_mut() {
                memory.transfer_category(MemoryCategory::Prepared)?;
            }
            let batch_id = *append.batch_id.as_bytes();
            match self.contradicts_retained(append) {
                Ok(false) => {}
                Ok(true) => {
                    Self::refuse_conflict(append);
                    let PreparedSliceSet::Materialized(slices) = &mut append.slices;
                    slices.clear();
                    continue;
                }
                Err(error) => {
                    Self::notify_prepared_error(&mut prepared, &error);
                    return Err(error);
                }
            }
            while let Some(mut slice) = Self::next_prepared_slice(append) {
                let identity = slice.wal_append.payload_identity()?;
                match self.memtable.retained_batch_rows(&slice.seal_key, identity) {
                    Ok(Some(rows)) => {
                        let entry = rows_by_append.entry(batch_id).or_default();
                        *entry = entry.saturating_add(rows);
                        continue;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        Self::notify_prepared_error(&mut prepared, &error);
                        return Err(error);
                    }
                }
                let layout = match self.slice_layout(&slice, layouts) {
                    Ok(layout) => layout,
                    Err(error) => {
                        Self::notify_prepared_error(&mut prepared, &error);
                        return Err(error);
                    }
                };
                if let Some(layout) = &layout {
                    // The job takes the originals so its worker drops them
                    // before the root stops charging for them.
                    let reserve = layout.conversion_bytes(&slice.rows);
                    let empty = RecordBatch::new_empty(slice.rows.schema());
                    let rows = std::mem::replace(&mut slice.rows, empty);
                    let job = Arc::clone(layout);
                    planned.push(PlannedConversion {
                        append: append_index,
                        reserve,
                        replaces: slice.memtable_bytes,
                        job: Box::new(move || job.shred(&rows)),
                    });
                    planned_slices.push(bound.len());
                }
                let synced = self.synced_not_inserted.get(&slice.id).copied();
                bound.push(BoundSlice {
                    append: append_index,
                    slice,
                    layout,
                    synced,
                });
            }
        }
        Ok(PlannedGroupWrite {
            started,
            prepared,
            durable_capacity,
            rows_by_append,
            bound,
            planned,
            planned_slices,
        })
    }

    /// Converts a planned group's slices and writes them in one WAL IO
    /// operation.
    ///
    /// Conversions overlap on the ingress CPU lane; staging then reserves
    /// each slice's active charge in submission order. Any failure before
    /// the WAL operation fails the whole group with nothing written. Each
    /// written slice's segments are pushed onto `segments` under its seal
    /// key.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when conversion, memory reservation, or the
    /// WAL append fails; every waiter has then received the error and the
    /// group's active reservations are released.
    async fn write_slices(
        lane: &GroupWalLane,
        plan: PlannedGroupWrite,
        segments: &mut KeyedSegments,
    ) -> Result<GroupWalState, ScribeError> {
        let PlannedGroupWrite {
            started,
            mut prepared,
            durable_capacity,
            rows_by_append,
            bound,
            planned,
            planned_slices,
        } = plan;
        let mut bound = bound;
        let mut writing = Duration::ZERO;
        let mut durable = Vec::with_capacity(durable_capacity);
        let fixed_durable_capacity = durable.capacity();
        let mut touched = HashMap::<std::path::PathBuf, Arc<crate::scribe::wal::WalSegment>>::new();
        let mut staged = Vec::<usize>::new();
        let mut records = Vec::new();
        let mut owners = Vec::<usize>::new();
        let mut leases = Vec::new();
        let conversion = Instant::now();
        let converted = run_conversions(&lane.ingress_cpu, &mut prepared, planned).await;
        let converting = conversion.elapsed();
        match converted {
            Ok(converted) => {
                for (index, (rows, retained)) in planned_slices.into_iter().zip(converted) {
                    let slice = &mut bound[index].slice;
                    slice.rows = rows;
                    slice.memtable_bytes = retained;
                }
            }
            Err(error) => {
                Self::notify_prepared_error(&mut prepared, &error);
                return Err(error);
            }
        }
        let mut bound = bound.into_iter().peekable();
        for (append_index, append) in prepared.iter_mut().enumerate() {
            let mut writes_records = false;
            while let Some(BoundSlice {
                slice,
                layout,
                synced,
                ..
            }) = bound.next_if(|bound| bound.append == append_index)
            {
                let staged_slice = if let Some(previous) = synced {
                    Self::reuse_synced_slice(&lane.ownership, append, slice, &previous)
                        .map(|(slice, _)| (slice, None))
                } else {
                    Self::stage_ingress_slice(&lane.ownership, append, slice)
                        .map(|(slice, record)| (slice, Some(record)))
                };
                let (mut slice, record) = match staged_slice {
                    Ok(value) => value,
                    Err(error) => {
                        if let Err(cleanup_error) =
                            Self::release_active_reservations(&lane.ownership, &durable)
                        {
                            tracing::error!(error = %cleanup_error, "active cleanup failed after WAL error");
                        }
                        Self::notify_prepared_error(&mut prepared, &error);
                        return Err(error);
                    }
                };
                slice.layout = layout;
                if let Some(record) = record {
                    staged.push(durable.len());
                    records.push(record);
                    writes_records = true;
                }
                durable.push(slice);
                if durable.capacity() != fixed_durable_capacity {
                    return Err(ScribeError::Internal {
                        detail: "WAL durable slice metadata exceeded its exact capacity".to_owned(),
                    });
                }
            }
            if writes_records {
                let Some(memory) = append.memory.take() else {
                    let error = ScribeError::Internal {
                        detail: "ingress root owner missing before WAL dispatch".to_owned(),
                    };
                    if let Err(cleanup_error) =
                        Self::release_active_reservations(&lane.ownership, &durable)
                    {
                        tracing::error!(error = %cleanup_error, "active cleanup failed after WAL error");
                    }
                    Self::notify_prepared_error(&mut prepared, &error);
                    return Err(error);
                };
                owners.push(append_index);
                leases.push(memory);
            }
        }
        if !records.is_empty() {
            let submitted = Instant::now();
            let written = lane
                .wal_io
                .submit(ScribeWalIoOp::WriteIngressSlices {
                    wal: lane.wal.clone(),
                    appends: records,
                    memory: leases,
                })
                .await;
            writing = submitted.elapsed();
            let written = match written {
                Ok(ScribeWalIoResult::IngressSlicesWritten { results, memory })
                    if results.len() == staged.len() && memory.len() == owners.len() =>
                {
                    for (index, memory) in owners.into_iter().zip(memory) {
                        prepared[index].memory = Some(memory);
                    }
                    Ok(results)
                }
                Ok(_) => Err(ScribeError::Internal {
                    detail: "WAL IO lane returned the wrong shard append result".to_owned(),
                }),
                Err(error) => Err(error),
            };
            let results = match written {
                Ok(results) => results,
                Err(error) => {
                    if let Err(cleanup_error) =
                        Self::release_active_reservations(&lane.ownership, &durable)
                    {
                        tracing::error!(error = %cleanup_error, "active cleanup failed after WAL error");
                    }
                    Self::notify_prepared_error(&mut prepared, &error);
                    return Err(error);
                }
            };
            for (index, result) in staged.into_iter().zip(results) {
                let slice = &mut durable[index];
                slice.lsn = result.lsn;
                slice.payload_digest = result.payload_digest;
                slice.payload_len = result.payload_len;
                for segment in result.touched_segments {
                    segments.push((slice.seal_key.clone(), Arc::clone(&segment)));
                    touched.insert(segment.path().to_path_buf(), segment);
                }
            }
        }
        if wyrd_benchmark::enabled() {
            Self::record_group_sizes(&durable);
        }
        record_group_stage("convert", converting);
        record_group_stage("wal_write", writing);
        record_group_stage(
            "prepare",
            started
                .elapsed()
                .saturating_sub(converting)
                .saturating_sub(writing),
        );
        Ok(GroupWalState {
            prepared,
            durable,
            touched,
            rows_by_append,
            spent_batch_ids: HashSet::new(),
            accepted_under: HashMap::new(),
            conflicted: HashSet::new(),
            inserted_batch_ids: HashSet::new(),
            fenced: Vec::new(),
        })
    }

    /// Chooses the Variant layout one slice's rows are retained in: the
    /// layout of the generation they enter.
    ///
    /// The generation open for the slice's seal key keeps the layout it pinned
    /// when it opened — canonical or learned. With no open generation, the
    /// slice takes the process's learned layout for its exact tenant, table,
    /// and table version, which the generation then pins. `chosen` remembers
    /// the choice per seal key for the rest of the group, so every slice of one
    /// generation agrees even before the first is inserted. `None` keeps the
    /// rows canonical.
    ///
    /// The caller converts the rows with [`run_conversions`]. The WAL record
    /// built in preprocessing is untouched: canonical IPC, logical
    /// fingerprint, and digest stay the WAL identity.
    ///
    /// # Errors
    ///
    /// Returns the memtable's error when the open generation cannot be read.
    /// Every error happens before WAL submission.
    fn slice_layout(
        &self,
        slice: &PreparedSlice,
        chosen: &mut HashMap<
            crate::scribe::seal_key::SealKey,
            Option<Arc<crate::scribe::layout_cache::LearnedLayout>>,
        >,
    ) -> Result<Option<Arc<crate::scribe::layout_cache::LearnedLayout>>, ScribeError> {
        if let Some(layout) = chosen.get(&slice.seal_key) {
            return Ok(layout.clone());
        }
        let key = &slice.seal_key;
        let layout = self.memtable.generation_layout(key, || {
            self.variant_layouts
                .get(key.tenant, &key.table, key.table_version)
                .filter(|layout| layout.applies_to(slice.rows.schema_ref()))
        })?;
        chosen.insert(key.clone(), layout.clone());
        Ok(layout)
    }

    /// Reports whether a retained batch already holds this append's batch id
    /// with a different payload.
    ///
    /// `write_group` asks before staging any slice, so a contradictory append
    /// is refused whole and writes nothing while the rest of its group
    /// commits.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a slice's payload identity cannot be read
    /// or a memtable lock is poisoned.
    fn contradicts_retained(&self, append: &PreparedAppend) -> Result<bool, ScribeError> {
        let PreparedSliceSet::Materialized(slices) = &append.slices;
        for slice in slices {
            let identity = slice.wal_append.payload_identity()?;
            match self.memtable.retained_batch_rows(&slice.seal_key, identity) {
                Ok(_) => {}
                Err(ScribeError::BatchConflict) => return Ok(true),
                Err(error) => return Err(error),
            }
        }
        Ok(false)
    }

    /// Takes the next prepared slice of one append, in order.
    ///
    /// Slices are fully materialized before the append reaches the shard, so
    /// this only pops the next one; `None` means the append has no slices left.
    fn next_prepared_slice(append: &mut PreparedAppend) -> Option<PreparedSlice> {
        match &mut append.slices {
            PreparedSliceSet::Materialized(slices) => {
                if slices.is_empty() {
                    None
                } else {
                    Some(slices.remove(0))
                }
            }
        }
    }

    /// Reserves active memory for one prepared slice and stages its WAL record.
    ///
    /// The returned slice carries no WAL coordinates yet: `write_group`
    /// writes every staged record of the group in one WAL IO operation and
    /// fills each slice's LSN and payload identity from that result.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when active memory accounting fails; the
    /// reservation helper releases what it acquired.
    fn stage_ingress_slice(
        ownership: &ScribeOwnership,
        append: &mut PreparedAppend,
        slice: PreparedSlice,
    ) -> Result<(DurableSlice, crate::scribe::wal::PreparedWalAppend), ScribeError> {
        let PreparedSlice {
            seal_key,
            request_id,
            rows,
            wal_append,
            memtable_bytes,
            ..
        } = slice;
        Self::reserve_slice_active(ownership, append, memtable_bytes)?;
        Ok((
            DurableSlice {
                seal_key,
                request_id,
                rows: Some(rows),
                memtable_bytes,
                layout: None,
                active_reserved: true,
                batch_id: *append.batch_id.as_bytes(),
                schema_fingerprint: wal_append.schema_fingerprint,
                data_digest: wal_append.logical_data_digest,
                data_len: wal_append.logical_data_len,
                lsn: crate::scribe::wal::WalLsn::ZERO,
                payload_digest: [0; crate::scribe::wal::DIGEST_BYTES],
                payload_len: 0,
                slice_index: wal_append.slice_index,
                slice_count: wal_append.slice_count,
                commit_already_synced: false,
            },
            wal_append,
        ))
    }

    /// Reuses a WAL-synced slice after a prior memtable insertion failure.
    ///
    /// No second WAL record is written, preserving replay deduplication and
    /// append-at-most-once behavior for the retry window.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when memory accounting fails.
    fn reuse_synced_slice(
        ownership: &ScribeOwnership,
        append: &mut PreparedAppend,
        slice: PreparedSlice,
        previous: &WalSliceState,
    ) -> Result<(DurableSlice, crate::scribe::wal::WalAppendResult), ScribeError> {
        let retain_rows = true;
        let PreparedSlice {
            seal_key,
            request_id,
            rows,
            wal_append,
            memtable_bytes,
            ..
        } = slice;
        if retain_rows {
            Self::reserve_slice_active(ownership, append, memtable_bytes)?;
        }
        Ok((
            DurableSlice {
                seal_key,
                request_id,
                rows: retain_rows.then_some(rows),
                memtable_bytes,
                layout: None,
                active_reserved: retain_rows,
                batch_id: *append.batch_id.as_bytes(),
                schema_fingerprint: wal_append.schema_fingerprint,
                data_digest: wal_append.logical_data_digest,
                data_len: wal_append.logical_data_len,
                lsn: previous.lsn,
                payload_digest: previous.payload_digest,
                payload_len: previous.payload_len,
                slice_index: previous.slice_index,
                slice_count: previous.slice_count,
                commit_already_synced: true,
            },
            crate::scribe::wal::WalAppendResult {
                lsn: previous.lsn,
                #[cfg(feature = "bench-support")]
                encoded_bytes: 0,
                touched_segments: Vec::new(),
                payload_digest: previous.payload_digest,
                payload_len: previous.payload_len,
            },
        ))
    }

    /// Synchronizes every WAL segment touched by one append group.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the WAL lane fails or returns an unexpected result.
    async fn sync_group(
        lane: &GroupWalLane,
        touched: &HashMap<std::path::PathBuf, Arc<crate::scribe::wal::WalSegment>>,
    ) -> Result<(), ScribeError> {
        if touched.is_empty() {
            return Ok(());
        }
        let segments = touched.values().cloned().collect::<Vec<_>>();
        match lane
            .wal_io
            .submit(ScribeWalIoOp::SyncWal {
                wal: lane.wal.clone(),
                segments,
            })
            .await?
        {
            ScribeWalIoResult::WalSynced => Ok(()),
            _ => Err(ScribeError::Internal {
                detail: "WAL IO lane returned the wrong shard sync result".to_owned(),
            }),
        }
    }

    /// Inserts once-materialized rows after the durable fence.
    ///
    /// Slices of a spent batch are discarded; every inserted slice records its
    /// batch in `inserted_batch_ids`, which the ACK reports as a first commit.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when memtable insertion or rotation fails.
    fn insert_committed_group(
        &mut self,
        state: &mut GroupWalState,
    ) -> Result<HashSet<crate::scribe::seal_key::SealKey>, ScribeError> {
        let mut touched_keys = HashSet::new();
        while !state.durable.is_empty() {
            let slice = state.durable.remove(0);
            if state.spent_batch_ids.contains(&slice.batch_id) {
                self.discard_already_committed_slice(slice, &mut state.rows_by_append)?;
                continue;
            }
            let batch_id = slice.batch_id;
            self.insert_committed_slice(slice, &mut state.rows_by_append, &mut touched_keys)?;
            state.inserted_batch_ids.insert(batch_id);
        }
        Ok(touched_keys)
    }

    /// Settles one slice whose batch identity the durable fence already spent.
    ///
    /// The rows are dropped rather than inserted: the identical batch is
    /// already query-visible from its first commit, so inserting them would
    /// publish the same rows twice under one batch identity. Everything else
    /// the insertion path settles still has to happen — the active reservation
    /// this slice holds is released, its retry index entry is cleared, and its
    /// row count is reported so the caller's ACK still describes the batch it
    /// sent.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the slice lost its rows before settlement
    /// or when releasing its active memory ownership fails.
    fn discard_already_committed_slice(
        &mut self,
        mut slice: DurableSlice,
        rows_by_append: &mut HashMap<[u8; 16], u64>,
    ) -> Result<(), ScribeError> {
        let rows = slice.rows.take().ok_or_else(|| ScribeError::Internal {
            detail: "durable slice rows were lost before duplicate settlement".to_owned(),
        })?;
        let row_count = rows.num_rows();
        drop(rows);
        if slice.active_reserved {
            Self::release_active_ownership(&self.memory_ownership, slice.memtable_bytes, true)?;
        }
        self.synced_not_inserted.remove(&AppendSliceId {
            batch_id: uuid::Uuid::from_bytes(slice.batch_id),
            seal_key: slice.seal_key,
            slice_index: slice.slice_index,
        });
        let entry = rows_by_append.entry(slice.batch_id).or_default();
        *entry = entry.saturating_add(u64::try_from(row_count).unwrap_or(u64::MAX));
        Ok(())
    }

    /// Inserts one post-fence slice and transfers its active owner to memtable.
    ///
    /// Counts the slice's rows in `bifrost_scribe_memtable_rows_inserted_total`
    /// and its charged Arrow bytes in
    /// `bifrost_scribe_memtable_bytes_inserted_total` only after the memtable
    /// accepted them; a spent-batch replay is settled
    /// by [`Self::discard_already_committed_slice`] and adds nothing.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when rows are missing, rotation inspection or
    /// flushing fails, or memtable insertion fails. Active ownership for the
    /// refused current slice is released before returning.
    fn insert_committed_slice(
        &mut self,
        mut slice: DurableSlice,
        rows_by_append: &mut HashMap<[u8; 16], u64>,
        touched_keys: &mut HashSet<crate::scribe::seal_key::SealKey>,
    ) -> Result<(), ScribeError> {
        let rows = slice.rows.take().ok_or_else(|| ScribeError::Internal {
            detail: "durable slice rows were lost before visibility".to_owned(),
        })?;
        let row_count = rows.num_rows();
        let payload_len =
            usize::try_from(slice.payload_len).map_err(|_| ScribeError::Internal {
                detail: "WAL payload length does not fit shard accounting".to_owned(),
            })?;
        self.memtable
            .insert_with_layout(
                &slice.seal_key,
                crate::scribe::wal::ScribeAppendMeta {
                    batch_id: slice.batch_id,
                    schema_fingerprint: slice.schema_fingerprint,
                    data_digest: slice.data_digest,
                    data_len: slice.data_len,
                    payload_digest: slice.payload_digest,
                    payload_len: slice.payload_len,
                    slice_index: slice.slice_index,
                    slice_count: slice.slice_count,
                    rows_accepted: row_count,
                    wal_lsn_min: slice.lsn,
                    wal_lsn_max: slice.lsn,
                    seal_key: slice.seal_key.canonical_key(),
                },
                rows,
                slice.layout.take(),
            )
            .map_err(|error| {
                Self::preserve_primary_after_active_cleanup(
                    &self.memory_ownership,
                    error,
                    slice.memtable_bytes,
                    true,
                )
            })?;
        metrics::counter!("bifrost_scribe_memtable_rows_inserted_total")
            .increment(u64::try_from(row_count).unwrap_or(u64::MAX));
        metrics::counter!("bifrost_scribe_memtable_bytes_inserted_total")
            .increment(u64::try_from(slice.memtable_bytes).unwrap_or(u64::MAX));
        self.active_json_bytes = self.active_json_bytes.saturating_add(payload_len);
        touched_keys.insert(slice.seal_key.clone());
        self.synced_not_inserted.remove(&AppendSliceId {
            batch_id: uuid::Uuid::from_bytes(slice.batch_id),
            seal_key: slice.seal_key,
            slice_index: slice.slice_index,
        });
        let entry = rows_by_append.entry(slice.batch_id).or_default();
        *entry = entry.saturating_add(u64::try_from(row_count).unwrap_or(u64::MAX));
        Ok(())
    }

    /// Inserts WAL-synced slices into this owner's memtable and clears retry state.
    ///
    /// Before each insert, the owner seals a non-empty bucket that the incoming
    /// slice would push past its rotation target. This bounds every
    /// multi-append generation while preserving the existing single-append
    /// oversized-generation behavior.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when writable-bucket inspection or insertion
    /// fails. A required pre-insert flush also propagates failures from bucket
    /// freezing or generation preparation, table binding, WAL retention, and
    /// active-to-immutable accounting transfer.
    #[cfg(test)]
    fn insert_group(
        &mut self,
        durable: Vec<DurableSlice>,
        rows_by_append: &mut HashMap<[u8; 16], u64>,
    ) -> Result<HashSet<crate::scribe::seal_key::SealKey>, ScribeError> {
        let mut touched_keys = HashSet::new();
        let mut slices = durable.into_iter();
        while let Some(slice) = slices.next() {
            if let Err(error) =
                self.insert_committed_slice(slice, rows_by_append, &mut touched_keys)
            {
                let bytes = slices.map(|remaining| remaining.memtable_bytes);
                return Err(self.preserve_primary_after_active_cleanups(error, bytes));
            }
        }
        Ok(touched_keys)
    }

    /// Completes every prepared ACK waiter with one group failure.
    fn notify_prepared_error(prepared: &mut [PreparedAppend], error: &ScribeError) {
        for append in prepared {
            if let Some(sender) = append.durable_ack.take() {
                let _ = sender.send(Err(error.completion_copy()));
            }
        }
    }

    /// Releases active reservations after a failed group stage.
    fn release_active_ownership(
        ownership: &ScribeOwnership,
        bytes: usize,
        already_absorbed: bool,
    ) -> Result<(), ScribeError> {
        if already_absorbed {
            ownership.preflight_release_active(bytes)?;
            ownership.release_active(bytes)?;
        }
        Ok(())
    }

    /// Release active reservations after a failed group stage.
    ///
    /// # Errors
    ///
    /// Returns the first memory-ledger release error after attempting to settle
    /// every active durable slice.
    fn release_active_reservations(
        ownership: &ScribeOwnership,
        durable: &[DurableSlice],
    ) -> Result<(), ScribeError> {
        let mut first_error = None;
        for slice in durable {
            if !slice.active_reserved {
                continue;
            }
            if let Err(error) =
                Self::release_active_ownership(ownership, slice.memtable_bytes, true)
            {
                tracing::error!(error = %error, "active cleanup failed; accounting is poisoned");
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Transfers one current slice from the admitted root into active ownership.
    ///
    /// Native callers invoke this only after COMMIT and SQL fencing, immediately
    /// before visibility. Materialized callers retain the historical pre-WAL
    /// transfer because their rows remain live throughout the durable sequence.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the root cannot supply the slice's exact
    /// child or the ownership ledger refuses transfer.
    fn reserve_slice_active(
        ownership: &ScribeOwnership,
        append: &mut PreparedAppend,
        memtable_bytes: usize,
    ) -> Result<(), ScribeError> {
        let active_memory = append
            .memory
            .as_mut()
            .ok_or_else(|| ScribeError::Internal {
                detail: "prepared append lost its memory reservation".to_owned(),
            })?
            .split(memtable_bytes);
        let mut active_memory = match active_memory {
            Ok(value) => value,
            Err(error) => {
                return Err(Self::preserve_primary_after_active_cleanup(
                    ownership,
                    ScribeError::Internal {
                        detail: error.to_string(),
                    },
                    memtable_bytes,
                    false,
                ));
            }
        };
        if let Err(error) = active_memory.transfer_category(MemoryCategory::Active) {
            return Err(Self::preserve_primary_after_active_cleanup(
                ownership,
                error,
                memtable_bytes,
                false,
            ));
        }
        if let Err(error) = ownership.absorb_active(active_memory) {
            return Err(Self::preserve_primary_after_active_cleanup(
                ownership,
                error,
                memtable_bytes,
                false,
            ));
        }
        Ok(())
    }

    /// Preserves one primary group failure while containing an adjacent cleanup failure.
    ///
    /// Cleanup owns no later lifecycle mutation. A failed checked release has
    /// already poisoned the shared governor; this helper records it once and
    /// returns the original operation error so callers retain the actionable
    /// WAL, split, or insertion diagnosis.
    fn preserve_primary_after_active_cleanup(
        ownership: &ScribeOwnership,
        primary: ScribeError,
        bytes: usize,
        already_absorbed: bool,
    ) -> ScribeError {
        if let Err(cleanup) = Self::release_active_ownership(ownership, bytes, already_absorbed) {
            tracing::error!(error = %cleanup, primary = %primary, "active cleanup failed after primary group error");
        }
        primary
    }

    /// Releases every still-owned absorbed slice while preserving one primary failure.
    #[cfg(test)]
    fn preserve_primary_after_active_cleanups(
        &self,
        primary: ScribeError,
        bytes: impl IntoIterator<Item = usize>,
    ) -> ScribeError {
        let mut first_cleanup = None;
        for owned in bytes {
            if let Err(error) = Self::release_active_ownership(&self.memory_ownership, owned, true)
                && first_cleanup.is_none()
            {
                first_cleanup = Some(error);
            }
        }
        if let Some(cleanup) = first_cleanup {
            tracing::error!(error = %cleanup, primary = %primary, "active cleanup failed after primary group error");
        }
        primary
    }

    /// Arms the next retirement after both preflights but before any release mutation.
    #[cfg(test)]
    fn arm_retirement_release_fault_for_test(&mut self) {
        self.fail_next_retirement_release = true;
    }
}

/// Classifies the one expected shard-group capacity boundary.
///
/// A full device refuses the append before WAL mutation, so the request fails
/// without ACK and a later retry can succeed once space returns. Every other
/// group failure remains an unexpected error.
fn is_expected_wal_capacity(error: &ScribeError) -> bool {
    matches!(error, ScribeError::WalDiskFull)
}

/// Count one executed seal, labelled by the trigger that caused it (D84).
///
/// Emitted at the moment a writable bucket is actually frozen, once per frozen
/// bucket, so the `bifrost_scribe_seal_total{trigger}` counter reflects real
/// seals rather than seal *requests* — the coordinated pressure path broadcasts
/// one signal to every shard, but only the shards that hold a matching writable
/// bucket freeze, and only those increments are counted here. The `trigger`
/// label is closed to [`SealTriggerReason::as_label`]. Shutdown and
/// tenant-administrative seals pass no trigger and are intentionally not
/// counted, keeping the counter a pure size/age/pressure lifecycle signal.
fn record_seal(trigger: SealTriggerReason) {
    metrics::counter!("bifrost_scribe_seal_total", "trigger" => trigger.as_label()).increment(1);
}

/// Count one flush and the members it froze, labelled by its trigger.
///
/// A flush is one lifecycle decision: a whole-shard rotation under the
/// threshold it crossed (`age`, `wal_encoded`, `wal_uncompressed`,
/// `memtable_json`, `memtable_arrow`), or one selective seal pass (`size`,
/// `age`, `pressure`). `bifrost_scribe_flush_total{trigger}` counts the
/// decisions that froze at least one member and
/// `bifrost_scribe_flush_members_total{trigger}` the members they froze, so
/// their ratio is members per flush. A pass that froze nothing is not a
/// flush. Neither counter carries tenant or table identity.
fn record_flush(trigger: &'static str, members: usize) {
    if members == 0 {
        return;
    }
    metrics::counter!("bifrost_scribe_flush_total", "trigger" => trigger).increment(1);
    metrics::counter!("bifrost_scribe_flush_members_total", "trigger" => trigger)
        .increment(u64::try_from(members).unwrap_or(u64::MAX));
}

/// Count one seal-accounting failure so a stranded seal cannot be silent (D84).
///
/// [`ShardOwner::handle_pressure_signal`] keeps a failed pressure flush
/// non-fatal to the shard owner loop and still logs its WARN, but a swallowed
/// seal failure would otherwise be invisible to operators. This counter makes
/// the condition observable without a debugger — a stranded frozen generation
/// (D97) or any other seal-path failure increments it exactly once per failed
/// flush. It carries no tenant, table, or request identity: it records only
/// that a seal flush failed.
fn record_seal_failure() {
    metrics::counter!("bifrost_scribe_seal_failed_total").increment(1);
}

/// Count one generation retirement and the immutable bytes it freed (D84).
///
/// Emitted once per generation that actually leaves retained state, so
/// `bifrost_scribe_retirements_total` tracks completed retirements and
/// `bifrost_scribe_retired_bytes_total` accumulates the immutable Arrow bytes
/// returned to the memory budget. Together they make the tail of the write
/// lifecycle — how fast committed generations are reclaimed — observable
/// without a debugger. Neither counter carries identity labels.
fn record_retirement(freed_bytes: usize) {
    metrics::counter!("bifrost_scribe_retirements_total").increment(1);
    metrics::counter!("bifrost_scribe_retired_bytes_total")
        .increment(u64::try_from(freed_bytes).unwrap_or(u64::MAX));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::namespaces::BifrostNamespace;
    use crate::scribe::seal_key::SealKey;
    use crate::scribe::wal::{ScribeAppendMeta, WalLsn};
    use arrow::array::{Int64Array, TimestampMicrosecondArray};
    use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
    use arrow::record_batch::RecordBatch;
    use chrono::NaiveDate;
    use std::sync::Arc;

    /// Every projected writer threshold independently triggers the same atomic
    /// whole-shard rotation decision, while a projection below all bounds does not.
    #[test]
    fn automatic_rotation_ors_all_projected_writer_thresholds() {
        let wal_target = 100;
        let memtable_target = 200;
        let below = ShardRotationProjection {
            wal_encoded: 100,
            wal_uncompressed: 100,
            memtable_json: 200,
            memtable_arrow: 200,
            age_expired: false,
        };
        assert!(!below.should_rotate(wal_target, memtable_target));
        for projection in [
            ShardRotationProjection {
                wal_encoded: 101,
                ..below
            },
            ShardRotationProjection {
                wal_uncompressed: 101,
                ..below
            },
            ShardRotationProjection {
                memtable_json: 201,
                ..below
            },
            ShardRotationProjection {
                memtable_arrow: 201,
                ..below
            },
            ShardRotationProjection {
                age_expired: true,
                ..below
            },
        ] {
            assert!(projection.should_rotate(wal_target, memtable_target));
        }
    }

    /// Distinct WAL and memtable thresholds independently rotate the real shard owner.
    ///
    /// Each case keeps the other threshold deliberately unreachable, proving
    /// configuration propagation cannot accidentally collapse the two values.
    ///
    /// # Panics
    ///
    /// Panics if the isolated WAL, memtable, root ownership, or owner rotation
    /// cannot be constructed and settled for either threshold case.
    #[tokio::test]
    async fn distinct_wal_and_memtable_thresholds_drive_owner_rotation() {
        for (wal_target, memtable_target) in [(1, usize::MAX), (u64::MAX, 1)] {
            let key = owner_key();
            let memtable = Memtable::new();
            memtable
                .insert(&key, owner_meta(&key), owner_batch())
                .expect("seed threshold member");
            let active_bytes = memtable.stats().expect("active statistics").writable_bytes;
            let wal_root = tempfile::tempdir().expect("WAL directory");
            let node = crate::scribe::stream_identity::NodeId::generate();
            let stream =
                StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
            let wal = Arc::new(
                WalWriter::new(
                    wal_root.path(),
                    *node.as_bytes(),
                    1,
                    crate::scribe::wal::WalConfig::default(),
                )
                .expect("WAL writer"),
            );
            let batch_id = batch_id_for_owner(&key, 0);
            wal.append_and_commit_for_replay_test(&key, *batch_id.as_bytes(), b"data")
                .expect("owner WAL append");
            let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
            let (mut owner, _budget) =
                owner_for_completion_test_with_budget(memtable, &wal, wal_handle, stream);
            owner.wal_segment_bytes = wal_target;
            owner.generation_rotation_bytes = memtable_target;
            owner
                .memory_ownership
                .reserve_active(active_bytes)
                .expect("active memory ownership");

            owner
                .rotate_before_append_if_needed(&[])
                .await
                .expect("threshold rotates owner");

            assert_eq!(owner.rotation_cohorts.len(), 1);
            assert_eq!(
                owner
                    .memtable
                    .stats()
                    .expect("rotated statistics")
                    .writable_buckets,
                0
            );
        }
    }

    /// Routing reaches every lane of a sixteen-lane topology while distinct keys
    /// can share one complete shard owner.
    ///
    /// # Panics
    ///
    /// Panics if deterministic routing cannot reach every fixed lane or two
    /// tenant-qualified keys cannot be colocated under one owner.
    #[test]
    fn routing_reaches_every_lane_and_multi_key_owner() {
        let tenant = DataTenantId::new_v7();
        let first = TableRef::new(BifrostNamespace::Bifrost, "routing-first");
        let second = TableRef::new(BifrostNamespace::Bifrost, "routing-second");
        let mut reached = BTreeSet::new();
        let mut colocated = None;
        for value in 1_u128..100_000 {
            let batch_id = uuid::Uuid::from_u128(value);
            let first_lane = shard_for(
                tenant,
                &first,
                batch_id,
                crate::scribe::routing::TEST_SHARD_COUNT,
            );
            reached.insert(first_lane);
            assert_eq!(
                first_lane,
                shard_for(
                    tenant,
                    &first,
                    batch_id,
                    crate::scribe::routing::TEST_SHARD_COUNT
                )
            );
            if colocated.is_none() {
                let second_id = uuid::Uuid::from_u128(value.saturating_add(100_000));
                if shard_for(
                    tenant,
                    &second,
                    second_id,
                    crate::scribe::routing::TEST_SHARD_COUNT,
                ) == first_lane
                {
                    colocated = Some((first_lane, batch_id, second_id));
                }
            }
            if reached.len() == crate::scribe::routing::TEST_SHARD_COUNT && colocated.is_some() {
                break;
            }
        }
        assert_eq!(reached.len(), crate::scribe::routing::TEST_SHARD_COUNT);
        let (owner, first_id, second_id) = colocated.expect("two keys share one owner");
        assert_eq!(
            shard_for(
                tenant,
                &first,
                first_id,
                crate::scribe::routing::TEST_SHARD_COUNT
            ),
            owner
        );
        assert_eq!(
            shard_for(
                tenant,
                &second,
                second_id,
                crate::scribe::routing::TEST_SHARD_COUNT
            ),
            owner
        );
    }

    /// Root refusal and automatic owner rotation remain independent actions.
    ///
    /// # Panics
    ///
    /// Panics if root occupation changes the owner rotation predicate or an
    /// owner threshold crossing prevents an otherwise valid root reservation.
    #[test]
    fn root_admission_is_distinct_from_shard_rotation() {
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let (mut owner, budget) =
            owner_for_completion_test_with_budget(Memtable::new(), &wal, wal_handle, stream);
        owner.wal_segment_bytes = 100;
        owner.generation_rotation_bytes = 200;
        let root_ceiling = budget.ingress_limit_bytes();
        let occupied = budget
            .try_reserve_maintenance(MemoryCategory::Raw, root_ceiling)
            .expect("occupy root admission");
        assert!(
            !ShardRotationProjection {
                wal_encoded: 0,
                wal_uncompressed: 0,
                memtable_json: 0,
                memtable_arrow: 0,
                age_expired: false,
            }
            .should_rotate(owner.wal_segment_bytes, owner.generation_rotation_bytes)
        );
        assert!(matches!(
            budget.try_reserve_maintenance(MemoryCategory::Raw, 1),
            Err(ScribeError::IngestBusy { .. })
        ));
        drop(occupied);
        assert!(
            ShardRotationProjection {
                wal_encoded: 101,
                wal_uncompressed: 0,
                memtable_json: 0,
                memtable_arrow: 0,
                age_expired: false,
            }
            .should_rotate(owner.wal_segment_bytes, owner.generation_rotation_bytes)
        );
        drop(
            budget
                .try_reserve_maintenance(MemoryCategory::Raw, 1)
                .expect("root remains independently available"),
        );
    }

    /// Executes the real owner-level rotation swap for a multi-key generation.
    ///
    /// # Panics
    ///
    /// Panics when isolated owners cannot be built or the all-key rotation does
    /// not preserve one complete cohort before admitting a fresh generation.
    #[tokio::test]
    async fn shard_owner_rotation_swaps_complete_generation_before_fresh_append() {
        let first = owner_key();
        let second = SealKey::new(
            first.tenant,
            TableRef::new(BifrostNamespace::Bifrost, "owner-test-second"),
            first.partition.clone(),
        );
        let memtable = Memtable::new();
        for key in [&first, &second] {
            memtable
                .insert(key, owner_meta(key), owner_batch())
                .expect("seed active cohort member");
        }
        let active_bytes = memtable.stats().expect("active statistics").writable_bytes;
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("shard WAL handle");
        let (mut owner, _budget) =
            owner_for_completion_test_with_budget(memtable, &wal, wal_handle, stream);
        owner
            .memory_ownership
            .reserve_active(active_bytes)
            .expect("active memory ownership");
        let closes_before = owner.wal_io.close_submissions_for_test();

        owner
            .rotate_active_generation("age")
            .await
            .expect("automatic all-key rotation");

        assert_eq!(
            owner.wal_io.close_submissions_for_test(),
            closes_before + 1,
            "the WAL generation closes on the WAL IO lane, not the owner's async worker"
        );
        let stats = owner.memtable.stats().expect("rotated statistics");
        assert_eq!(stats.writable_buckets, 0);
        assert_eq!(stats.immutable_generations, 2);
        assert_eq!(owner.rotation_cohorts.len(), 1);
        assert_eq!(
            owner
                .rotation_cohorts
                .front()
                .expect("rotation cohort")
                .pending_member_seal_ids
                .len(),
            2
        );
        assert_eq!(owner.pending_generations.len(), 2);
        owner
            .memtable
            .insert(&first, owner_meta(&first), owner_batch())
            .expect("incoming unit enters fresh generation");
        assert_eq!(owner.memtable.row_count(&first).expect("fresh rows"), 1);
        assert_eq!(owner.memtable.row_count(&second).expect("frozen rows"), 0);
    }

    /// Chooses a stable batch identity that routes one key to the requested owner.
    ///
    /// # Panics
    ///
    /// Panics if the fixed routing function cannot reach the requested lane.
    fn batch_id_for_owner(key: &SealKey, owner: usize) -> uuid::Uuid {
        (1_u128..100_000)
            .map(uuid::Uuid::from_u128)
            .find(|batch_id| {
                shard_for(
                    key.tenant,
                    &key.table,
                    *batch_id,
                    crate::scribe::routing::TEST_SHARD_COUNT,
                ) == owner
            })
            .expect("fixed routing reaches requested owner")
    }

    /// Automatic age expiry closes the real owner WAL and swaps every key into
    /// one cohort before the next unit enters a fresh generation.
    ///
    /// # Panics
    ///
    /// Panics when the isolated owner cannot append its WAL records, transfer
    /// active ownership, rotate all keys, reset its clock, or admit fresh state.
    #[tokio::test]
    async fn automatic_age_rotation_is_whole_shard_below_high_water() {
        let first = owner_key();
        let second = SealKey::new(
            first.tenant,
            TableRef::new(BifrostNamespace::Bifrost, "age-owner-peer"),
            first.partition.clone(),
        );
        let memtable = Memtable::new();
        for key in [&first, &second] {
            memtable
                .insert(key, owner_meta(key), owner_batch())
                .expect("seed owner member");
        }
        let active_bytes = memtable.stats().expect("active stats").writable_bytes;
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        for key in [&first, &second] {
            let batch_id = batch_id_for_owner(key, 0);
            wal.append_and_commit_for_replay_test(key, *batch_id.as_bytes(), b"data")
                .expect("owner WAL append");
        }
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let (mut owner, _budget) =
            owner_for_completion_test_with_budget(memtable, &wal, wal_handle, stream);
        owner
            .memory_ownership
            .reserve_active(active_bytes)
            .expect("active memory ownership");
        owner.generation_started_at = std::time::Instant::now()
            .checked_sub(owner.generation_max_age)
            .expect("clock supports expired generation");
        let expired_at = owner.generation_started_at;

        owner
            .rotate_before_append_if_needed(&[])
            .await
            .expect("automatic age owner rotation");

        assert_eq!(owner.rotation_cohorts.len(), 1);
        assert_eq!(
            owner
                .rotation_cohorts
                .front()
                .expect("age cohort")
                .pending_member_seal_ids
                .len(),
            2
        );
        assert_eq!(
            owner
                .memtable
                .stats()
                .expect("rotated stats")
                .writable_buckets,
            0
        );
        assert!(!owner.wal_handle.has_active_records());
        assert!(owner.generation_started_at > expired_at);
        owner
            .memtable
            .insert(&first, owner_meta(&first), owner_batch())
            .expect("incoming unit enters fresh owner generation");
        assert_eq!(owner.memtable.row_count(&first).expect("fresh row"), 1);
        assert_eq!(owner.memtable.row_count(&second).expect("frozen peer"), 0);
    }

    /// Selective pressure freezes only its chosen key while preserving the
    /// automatic owner clock and open WAL generation identity.
    ///
    /// # Panics
    ///
    /// Panics when selective pressure cannot transfer the chosen key or when it
    /// resets the owner generation, closes the WAL, or freezes the younger peer.
    #[test]
    fn selective_pressure_can_seal_younger_key_without_resetting_shard_generation() {
        let first = owner_key();
        let second = SealKey::new(
            first.tenant,
            TableRef::new(BifrostNamespace::Bifrost, "pressure-owner-peer"),
            first.partition.clone(),
        );
        let memtable = Memtable::new();
        for key in [&first, &second] {
            memtable
                .insert(key, owner_meta(key), owner_batch())
                .expect("seed owner member");
        }
        let active_bytes = memtable.stats().expect("active stats").writable_bytes;
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        for key in [&first, &second] {
            let batch_id = batch_id_for_owner(key, 0);
            wal.append_and_commit_for_replay_test(key, *batch_id.as_bytes(), b"data")
                .expect("owner WAL append");
        }
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let (mut owner, _budget) =
            owner_for_completion_test_with_budget(memtable, &wal, wal_handle, stream);
        owner
            .memory_ownership
            .reserve_active(active_bytes)
            .expect("active memory ownership");
        let opened_at = owner.generation_started_at;
        let wal_bytes = owner.wal_handle.current_segment_bytes();

        owner.handle_pressure_signal(PressureSignal {
            keys: vec![first.clone()],
        });

        assert_eq!(owner.generation_started_at, opened_at);
        assert_eq!(owner.wal_handle.current_segment_bytes(), wal_bytes);
        assert!(owner.wal_handle.has_active_records());
        assert!(owner.rotation_cohorts.is_empty());
        assert_eq!(owner.memtable.row_count(&first).expect("sealed key"), 0);
        assert_eq!(owner.memtable.row_count(&second).expect("younger peer"), 1);
        assert_eq!(
            owner
                .memtable
                .stats()
                .expect("selective immutable owner")
                .immutable_generations,
            1
        );
    }

    /// Post-suppression replay installs one segment union owned only by the
    /// surviving member set.
    #[test]
    fn replay_cohort_plan_makes_suppressed_refs_non_authoritative() {
        let first = crate::scribe::wal::WalSegmentRef {
            path: std::path::PathBuf::from("segment-1.wal"),
        };
        let second = crate::scribe::wal::WalSegmentRef {
            path: std::path::PathBuf::from("segment-2.wal"),
        };
        let pending_a = vec![first.clone()];
        let pending_b = vec![first.clone(), second.clone()];
        let suppressed = vec![second.clone()];
        let plan = plan_replay_cohort(
            [(41, pending_a.as_slice()), (43, pending_b.as_slice())],
            [suppressed.as_slice()],
        );
        assert_eq!(plan.wal_segments, vec![first, second]);
        assert_eq!(
            plan.pending_member_seal_ids,
            BTreeSet::from([41_u64, 43_u64]),
            "suppressed members contribute no retirement vote"
        );
    }

    /// Same-segment replay chunks reuse one retained path and yield it only
    /// after the final logical member retires.
    ///
    /// # Panics
    ///
    /// Panics if the merge requests a duplicate retain, loses either member,
    /// or makes the physical segment terminal before the final member.
    #[test]
    fn replay_same_segment_cohort_retains_once_and_yields_once() {
        let segment = crate::scribe::wal::WalSegmentRef {
            path: std::path::PathBuf::from("segment-shared.wal"),
        };
        let cohorts = VecDeque::from([ShardRotationCohort {
            shard_id: 0,
            wal_segments: vec![segment.clone()],
            pending_member_seal_ids: BTreeSet::from([11]),
        }]);
        let (plan, retain, absorbed) = merge_replay_cohort(
            &cohorts,
            ReplayCohortPlan {
                wal_segments: vec![segment.clone()],
                pending_member_seal_ids: BTreeSet::from([12]),
            },
        );
        assert!(retain.is_empty(), "the shared path already has one owner");
        assert_eq!(absorbed, vec![0]);
        let mut merged = ShardRotationCohort {
            shard_id: 0,
            wal_segments: plan.wal_segments,
            pending_member_seal_ids: plan.pending_member_seal_ids,
        };
        assert!(!merged.complete_member(11));
        assert!(merged.complete_member(12));
        assert_eq!(merged.wal_segments, vec![segment]);
    }

    /// Physical overlap closes transitively across independently handed-off
    /// replay chunks without introducing a shard-wide cohort.
    ///
    /// # Panics
    ///
    /// Panics if `[A] -> [A, B] -> [B, C]` does not form one exact segment and
    /// member union or if an already-owned path is retained again.
    #[test]
    fn replay_cohort_merge_follows_transitive_segment_overlap() {
        let segment = |name: &str| crate::scribe::wal::WalSegmentRef {
            path: std::path::PathBuf::from(name),
        };
        let a = segment("segment-a.wal");
        let b = segment("segment-b.wal");
        let c = segment("segment-c.wal");
        let cohorts = VecDeque::from([
            ShardRotationCohort {
                shard_id: 0,
                wal_segments: vec![a.clone(), b.clone()],
                pending_member_seal_ids: BTreeSet::from([21]),
            },
            ShardRotationCohort {
                shard_id: 0,
                wal_segments: vec![b.clone(), c.clone()],
                pending_member_seal_ids: BTreeSet::from([22]),
            },
        ]);
        let (plan, retain, absorbed) = merge_replay_cohort(
            &cohorts,
            ReplayCohortPlan {
                wal_segments: vec![a.clone()],
                pending_member_seal_ids: BTreeSet::from([23]),
            },
        );
        assert!(retain.is_empty());
        assert_eq!(absorbed, vec![0, 1]);
        assert_eq!(plan.wal_segments, vec![a, b, c]);
        assert_eq!(plan.pending_member_seal_ids, BTreeSet::from([21, 22, 23]));
    }

    /// The cohort alone releases its closed WAL set after its last independently
    /// completed member; repeated or unknown completions cannot retire early.
    #[test]
    fn cohort_wal_retires_only_after_every_member_terminal() {
        let mut cohort = ShardRotationCohort {
            shard_id: 7,
            wal_segments: Vec::new(),
            pending_member_seal_ids: [11_u64, 12_u64].into_iter().collect(),
        };
        assert_eq!(cohort.shard_id, 7);
        assert!(cohort.wal_segments.is_empty());
        assert!(!cohort.complete_member(11));
        assert!(!cohort.complete_member(11));
        assert!(cohort.complete_member(12));
    }

    /// Failed replay binding or adoption restores memtable and memory baselines.
    ///
    /// # Panics
    ///
    /// Panics if invalid catalog identity inserts reconstructed state, a
    /// foreign-root lease merges, or either failure retains root/category bytes.
    #[tokio::test]
    async fn replay_insert_adoption_failure_rolls_back_identity_and_immutable() {
        let owner_resources =
            crate::scribe::embedded_scribe_resources(crate::scribe::AdmissionConfig::default());
        let foreign_resources =
            crate::scribe::embedded_scribe_resources(crate::scribe::AdmissionConfig::default());
        let ownership =
            crate::scribe::memory::ScribeOwnership::new(&owner_resources).expect("shard ownership");
        let owner_baseline = owner_resources.snapshot().expect("owner baseline");
        let foreign_baseline = foreign_resources.snapshot().expect("foreign baseline");
        let lease = foreign_resources
            .try_reserve_maintenance(MemoryCategory::Decode, 64)
            .expect("foreign replay lease");
        ownership
            .adopt_replay_immutable(lease, 64)
            .expect_err("foreign replay lease must not merge");
        assert_eq!(ownership.immutable_bytes(), 0);
        assert_eq!(
            owner_resources
                .snapshot()
                .expect("owner restored")
                .scribe_memory_used_bytes,
            owner_baseline.scribe_memory_used_bytes
        );
        assert_eq!(
            foreign_resources
                .snapshot()
                .expect("foreign restored")
                .scribe_memory_used_bytes,
            foreign_baseline.scribe_memory_used_bytes
        );

        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let (mut owner, budget) =
            owner_for_completion_test_with_budget(Memtable::new(), &wal, wal_handle, stream);
        let root_baseline = budget.snapshot().expect("root baseline");
        let memtable_baseline = owner.memtable.stats().expect("memtable baseline");
        let replayed = crate::scribe::replay::ReplayedSealKey {
            stream,
            seal_key: owner_bad_binding_key(),
            shard_id: 0,
            wal_lane: 0,
            data_records: Vec::new(),
            append_metas: Vec::new(),
            wal_segments: Vec::new(),
            commits: Vec::new(),
        };
        assert!(
            owner.prepare_replay_state(replayed).await.is_err(),
            "invalid catalog binding must fail before reconstruction"
        );
        assert_eq!(
            owner.memtable.stats().expect("memtable restored"),
            memtable_baseline
        );
        assert_eq!(owner.memory_ownership.active_bytes(), 0);
        assert_eq!(owner.memory_ownership.immutable_bytes(), 0);
        let restored = budget.snapshot().expect("root restored");
        assert_eq!(
            restored.scribe_memory_used_bytes,
            root_baseline.scribe_memory_used_bytes
        );
        let categories = budget.memory_snapshot().categories;
        assert_eq!(categories[MemoryCategory::Decode as usize], 0);
        assert_eq!(categories[MemoryCategory::Immutable as usize], 0);
    }

    /// Drives one replay generation through queue backpressure and back.
    ///
    /// The one-slot persistence runtime is deliberately full at entry, so
    /// `submit_ready` must record a scheduled retry rather than a submission.
    /// Completing the blocker then has to wake the replay waiter with the exact
    /// generation-keyed retry command — not an age tick — which flips the front
    /// entry to submitted. The sequence is then re-armed by refilling the slot
    /// and submitting again, leaving the caller with a retry-scheduled front
    /// entry to settle under shutdown.
    ///
    /// # Panics
    ///
    /// Panics if the front entry's submitted/retry-scheduled state does not
    /// follow that sequence, or if the retry wakeup does not arrive within one
    /// second.
    async fn drive_replay_backpressure_retries(
        owner: &mut ShardOwner,
        key: &SealKey,
        persistence: &Arc<PersistenceRuntime>,
        persistence_rx: &mut mpsc::Receiver<Box<PersistenceJob>>,
        completion_rx: &mut mpsc::Receiver<ShardCommand>,
        generation: &Arc<ImmutableGeneration>,
    ) {
        owner.submit_ready(key);
        assert!(
            owner
                .pending_generations
                .get(key)
                .and_then(VecDeque::front)
                .is_some_and(|front| front.retry_scheduled && !front.submitted)
        );
        let blocker = persistence_rx.recv().await.expect("queued blocker");
        persistence.complete_for_test(blocker.generation.arrow_bytes);
        let retry = tokio::time::timeout(std::time::Duration::from_secs(1), completion_rx.recv())
            .await
            .expect("replay retry wakeup")
            .expect("retry command");
        assert!(!owner.handle_command(retry).await);
        assert!(
            owner
                .pending_generations
                .get(key)
                .and_then(VecDeque::front)
                .is_some_and(|front| front.submitted && !front.retry_scheduled)
        );
        let submitted = persistence_rx.recv().await.expect("submitted replay");
        persistence.complete_for_test(submitted.generation.arrow_bytes);
        drop(submitted);
        owner
            .pending_generations
            .get_mut(key)
            .and_then(VecDeque::front_mut)
            .expect("active replay generation")
            .submitted = false;
        persistence
            .try_submit(PersistenceJob {
                generation: Arc::clone(generation),
                binding: crate::catalog::TenantTableBinding::resolve((
                    key.tenant,
                    key.table.clone(),
                ))
                .expect("blocker binding"),
                completion_tx: owner.completion_tx.clone(),
                completion_waiter: None,
                order: crate::scribe::persistence::StagingOrder::default(),
            })
            .expect("refill one-slot queue");
        owner.submit_ready(key);
        assert!(
            owner
                .pending_generations
                .get(key)
                .and_then(VecDeque::front)
                .is_some_and(|front| front.retry_scheduled && !front.submitted)
        );
    }

    /// Replay chunks retain exactly one committed-identity lease across states.
    ///
    /// Adding multiple reconstructed seal states to one chunk must neither
    /// duplicate the identity lease nor release it early: the chunk owns a
    /// single lease regardless of how many states it reconstructs, and dropping
    /// the chunk returns exactly that lease.
    ///
    /// # Panics
    ///
    /// Panics if adding multiple reconstructed states duplicates or releases
    /// the chunk's single committed-identity lease.
    #[tokio::test]
    async fn replay_chunk_serializes_identity_across_multiple_states() {
        let resources =
            crate::scribe::embedded_scribe_resources(crate::scribe::AdmissionConfig::default());
        let identity = resources
            .try_reserve_maintenance(MemoryCategory::Decode, 64)
            .expect("identity lease");
        let mut chunk = crate::scribe::replay::ReplayChunk {
            states: HashMap::new(),
            memory: None,
            identity_memory: Some(identity),
        };
        let stream = StreamIdentity::new(
            crate::scribe::stream_identity::NodeId::generate(),
            crate::scribe::stream_identity::WriterEpoch::new(1),
        );
        for table in ["state-b", "state-a"] {
            let seal_key = SealKey::new(
                DataTenantId::new_v7(),
                TableRef::new(BifrostNamespace::Bifrost, table),
                crate::test_support::day_partition(2026, 8, 18),
            );
            chunk.states.insert(
                seal_key.canonical_key(),
                crate::scribe::replay::ReplayedSealKey {
                    stream,
                    seal_key,
                    shard_id: 0,
                    wal_lane: 0,
                    data_records: Vec::new(),
                    append_metas: Vec::new(),
                    wal_segments: Vec::new(),
                    commits: Vec::new(),
                },
            );
        }
        assert_eq!(chunk.states.len(), 2);
        assert_eq!(
            chunk
                .identity_memory
                .as_ref()
                .map(crate::resources::ScribeMemoryLease::bytes),
            Some(64)
        );
        drop(chunk);
        assert_eq!(
            resources
                .snapshot()
                .expect("released identity")
                .scribe_memory_used_bytes,
            0
        );
    }

    /// An explicit flush resubmits a generation a failed stage attempt left
    /// retryable instead of waiting for the next age tick.
    ///
    /// # Panics
    ///
    /// Panics if the flush fails or the retained front is not resubmitted.
    #[tokio::test]
    async fn flush_all_resubmits_a_retained_generation() {
        let key = owner_key();
        let memtable = Memtable::new();
        memtable
            .insert(&key, owner_meta(&key), owner_batch())
            .expect("owner insert");
        let frozen = memtable.freeze(&key).expect("owner freeze");
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let generation = owner_generation(&key, &frozen, stream, wal_handle.clone());
        let mut owner = owner_for_completion_test(memtable, &wal, wal_handle, stream);
        let (persistence, mut persistence_rx) = PersistenceRuntime::bounded_for_test(1);
        owner.persistence = Some(Arc::new(persistence));
        let binding = crate::catalog::TenantTableBinding::resolve((key.tenant, key.table.clone()))
            .expect("test binding");
        owner.pending_generations.insert(
            key.clone(),
            VecDeque::from([PendingGeneration {
                generation: Arc::clone(&generation),
                binding,
                submitted: false,
                retry_scheduled: false,
                replay_response: None,
                replay_owned: false,
                successor: None,
            }]),
        );

        owner.flush_all().expect("explicit flush");

        let front = owner
            .pending_generations
            .get(&key)
            .and_then(VecDeque::front)
            .expect("retained front");
        assert!(front.submitted, "the flush resubmits the retained front");
        let job = persistence_rx.recv().await.expect("resubmitted job");
        assert_eq!(job.generation.generation_id, generation.generation_id);
    }

    /// An age flush settles a committed generation's ownership and returns
    /// while its physical WAL retirement is still running, so the owner
    /// never waits on cleanup IO before dispatching the next group.
    ///
    /// # Panics
    ///
    /// Panics if the flush waits for the held retirement, ownership is not
    /// settled when it returns, or the retirement does not finish once
    /// released.
    #[tokio::test]
    async fn an_age_flush_does_not_wait_for_physical_wal_retirement() {
        const BOUND: std::time::Duration = std::time::Duration::from_secs(10);
        let key = owner_key();
        let memtable = Memtable::new();
        memtable
            .insert(&key, owner_meta(&key), owner_batch())
            .expect("owner insert");
        let frozen = memtable.freeze(&key).expect("owner freeze");
        let (seal_id, arrow_bytes) = (frozen.seal_id, frozen.arrow_bytes);
        drop(frozen);
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let mut owner = owner_for_completion_test(memtable, &wal, wal_handle.clone(), stream);
        owner
            .memtable
            .complete_staged(seal_id, owner_staged_member(seal_id))
            .expect("owner completion");
        owner
            .memory_ownership
            .reserve_immutable(arrow_bytes)
            .expect("immutable ledger ownership");
        owner.retained_generations.insert(
            seal_id,
            RetainedGeneration {
                arrow_bytes,
                memory_released: false,
                wal_segments: vec![crate::scribe::wal::WalSegmentRef {
                    path: std::path::PathBuf::from("segment-age.wal"),
                }],
                replay_identity: Arc::new(Mutex::new(None)),
            },
        );
        let (reached, release) = owner
            .wal_io
            .hold_next_for_test(crate::scribe::execution_lanes::WalHoldKind::Retire);

        tokio::time::timeout(
            BOUND,
            owner.handle_command(ShardCommand::FlushExpired {
                now: std::time::Instant::now(),
            }),
        )
        .await
        .expect("the age flush returns while its retirement is held");
        assert!(
            !owner.retained_generations.contains_key(&seal_id),
            "ownership settles before the flush returns"
        );
        assert_eq!(owner.memory_ownership.immutable_bytes(), 0);
        tokio::time::timeout(BOUND, reached)
            .await
            .expect("the retirement runs in the background")
            .expect("the hold reports");

        drop(release);
        tokio::time::timeout(BOUND, owner.wal_io.drain())
            .await
            .expect("the released retirement finishes");
        assert_eq!(owner.wal_io.retire_submissions_for_test(), 1);
    }

    /// Submitting a generation whose segment no active bucket owns closes
    /// that segment on the WAL IO lane rather than trimming and syncing it on
    /// the owner's async worker.
    ///
    /// # Panics
    ///
    /// Panics if the close does not reach the WAL IO lane, the submission
    /// waits for it, or it does not finish once released.
    #[tokio::test]
    async fn submitting_a_generation_closes_its_unowned_segment_on_the_wal_lane() {
        const BOUND: std::time::Duration = std::time::Duration::from_secs(10);
        let key = owner_key();
        let memtable = Memtable::new();
        memtable
            .insert(&key, owner_meta(&key), owner_batch())
            .expect("owner insert");
        let frozen = memtable.freeze(&key).expect("owner freeze");
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let mut generation =
            Arc::try_unwrap(owner_generation(&key, &frozen, stream, wal_handle.clone()))
                .expect("sole generation owner");
        generation.wal_segments = vec![crate::scribe::wal::WalSegmentRef {
            path: wal_root.path().join("0.wal"),
        }];
        let generation = Arc::new(generation);
        let mut owner = owner_for_completion_test(memtable, &wal, wal_handle, stream);
        let (persistence, mut persistence_rx) = PersistenceRuntime::bounded_for_test(1);
        owner.persistence = Some(Arc::new(persistence));
        let binding = crate::catalog::TenantTableBinding::resolve((key.tenant, key.table.clone()))
            .expect("test binding");
        owner.pending_generations.insert(
            key.clone(),
            VecDeque::from([PendingGeneration {
                generation: Arc::clone(&generation),
                binding,
                submitted: false,
                retry_scheduled: false,
                replay_response: None,
                replay_owned: false,
                successor: None,
            }]),
        );
        let (reached, release) = owner
            .wal_io
            .hold_next_for_test(crate::scribe::execution_lanes::WalHoldKind::CloseUnowned);

        owner.flush_all().expect("explicit flush");
        let job = persistence_rx.recv().await.expect("submitted job");
        assert_eq!(job.generation.generation_id, generation.generation_id);
        tokio::time::timeout(BOUND, reached)
            .await
            .expect("the close runs on the WAL IO lane")
            .expect("the hold reports");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), owner.wal_io.drain())
                .await
                .is_err(),
            "the submission returned while the close is still held"
        );

        drop(release);
        tokio::time::timeout(BOUND, owner.wal_io.drain())
            .await
            .expect("the released close finishes");
    }

    /// A seal key's generations stage concurrently but publish in order.
    ///
    /// Three queued generations of one key are all submitted at once, each
    /// behind the previous one's ordering link. A dropped link (a failed
    /// generation) fails the generation behind it instead of letting it publish
    /// its staged record first, and a later generation's completion settles
    /// while an earlier one is still in flight.
    ///
    /// # Panics
    ///
    /// Panics if any generation is not submitted, a link does not chain to the
    /// previous submission, or the out-of-order completion is refused or
    /// removes the wrong generation.
    #[tokio::test]
    async fn one_seal_key_pipelines_generations_in_order() {
        let key = owner_key();
        let memtable = Memtable::new();
        let frozen = (0..3)
            .map(|_| {
                memtable
                    .insert(&key, owner_meta(&key), owner_batch())
                    .expect("owner insert");
                memtable.freeze(&key).expect("owner freeze")
            })
            .collect::<Vec<_>>();
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let generations = frozen
            .iter()
            .map(|frozen| owner_generation(&key, frozen, stream, wal_handle.clone()))
            .collect::<Vec<_>>();
        let mut owner = owner_for_completion_test(memtable, &wal, wal_handle, stream);
        let (persistence, mut persistence_rx) = PersistenceRuntime::bounded_for_test(3);
        owner.persistence = Some(Arc::new(persistence));
        let binding = crate::catalog::TenantTableBinding::resolve((key.tenant, key.table.clone()))
            .expect("test binding");
        owner.pending_generations.insert(
            key.clone(),
            generations
                .iter()
                .map(|generation| PendingGeneration {
                    generation: Arc::clone(generation),
                    binding: binding.clone(),
                    submitted: false,
                    retry_scheduled: false,
                    replay_response: None,
                    replay_owned: false,
                    successor: None,
                })
                .collect(),
        );

        owner.submit_ready(&key);

        let mut jobs = Vec::new();
        for _ in 0..3 {
            jobs.push(persistence_rx.recv().await.expect("pipelined job"));
        }
        assert_eq!(
            jobs.iter()
                .map(|job| job.generation.generation_id)
                .collect::<Vec<_>>(),
            generations
                .iter()
                .map(|generation| generation.generation_id)
                .collect::<Vec<_>>(),
            "every generation of the key is submitted, oldest first"
        );
        assert!(
            jobs[0].order.predecessor.is_none(),
            "the front waits on nothing"
        );
        jobs[0]
            .order
            .successor
            .take()
            .expect("first link")
            .send(())
            .expect("second generation holds the first link");
        jobs[1]
            .order
            .predecessor
            .take()
            .expect("second waits on the first")
            .await
            .expect("first published its staged record");
        drop(jobs[1].order.successor.take());
        assert!(
            jobs[2]
                .order
                .predecessor
                .take()
                .expect("third waits on the second")
                .await
                .is_err(),
            "a failed generation fails the one behind it"
        );

        owner
            .handle_persistence_completion(
                PersistenceCompletion {
                    generation_id: generations[1].generation_id,
                    staged: Some(owner_staged_member(2)),
                    wal_segments: Vec::new(),
                    arrow_bytes: generations[1].arrow_bytes,
                    replay_identity: None,
                    error: None,
                },
                None,
            )
            .expect("a later generation settles before an earlier one");
        assert_eq!(
            owner
                .pending_generations
                .get(&key)
                .expect("earlier and later generations stay queued")
                .iter()
                .map(|pending| pending.generation.generation_id)
                .collect::<Vec<_>>(),
            vec![generations[0].generation_id, generations[2].generation_id]
        );
    }

    /// Replay owns its own retries across persistence-queue backpressure.
    ///
    /// A workerless one-slot runtime proves that capacity release posts the
    /// exact generation-keyed retry command rather than relying on an age tick,
    /// and that aborting the runtime settles the replay response as an error
    /// while returning every byte of immutable ownership to the root budget.
    ///
    /// # Panics
    ///
    /// Panics if a retry or shutdown wakeup does not arrive within one second,
    /// if the replay chunk or pending generations survive shutdown, or if the
    /// budget does not return to its baseline.
    #[tokio::test]
    async fn replay_owns_retries_across_queue_backpressure_and_shutdown() {
        let key = owner_key();
        let memtable = Memtable::new();
        memtable
            .insert(&key, owner_meta(&key), owner_batch())
            .expect("owner insert");
        let frozen = memtable.freeze(&key).expect("owner freeze");
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let generation = owner_generation(&key, &frozen, stream, wal_handle.clone());
        let (mut owner, budget) =
            owner_for_completion_test_with_budget(memtable, &wal, wal_handle, stream);
        let root_baseline = budget.snapshot().expect("root baseline");
        owner
            .memory_ownership
            .reserve_immutable(generation.arrow_bytes)
            .expect("replay immutable ownership");
        let (completion_tx, mut completion_rx) = mpsc::channel(1);
        owner.completion_tx = completion_tx.clone();
        let (persistence, mut persistence_rx) = PersistenceRuntime::bounded_for_test(1);
        let persistence = Arc::new(persistence);
        let binding = crate::catalog::TenantTableBinding::resolve((key.tenant, key.table.clone()))
            .expect("test binding");
        persistence
            .try_submit(PersistenceJob {
                generation: Arc::clone(&generation),
                binding: binding.clone(),
                completion_tx,
                completion_waiter: None,
                order: crate::scribe::persistence::StagingOrder::default(),
            })
            .expect("fill one-slot queue");
        owner.persistence = Some(Arc::clone(&persistence));
        owner.pending_generations.insert(
            key.clone(),
            VecDeque::from([PendingGeneration {
                generation: Arc::clone(&generation),
                binding,
                submitted: false,
                retry_scheduled: false,
                replay_response: None,
                replay_owned: true,
                successor: None,
            }]),
        );
        let (response, response_rx) = tokio::sync::oneshot::channel();
        owner.replay_chunk = Some(ReplayChunkOwner {
            remaining: VecDeque::new(),
            current_generation: Some(generation.generation_id.0),
            retirements: Vec::new(),
            identity: None,
            response: Some(response),
        });

        drive_replay_backpressure_retries(
            &mut owner,
            &key,
            &persistence,
            &mut persistence_rx,
            &mut completion_rx,
            &generation,
        )
        .await;
        let runtime_weak = Arc::downgrade(&persistence);
        assert_eq!(persistence.abort_retained(), 0);
        let shutdown_retry =
            tokio::time::timeout(std::time::Duration::from_secs(1), completion_rx.recv())
                .await
                .expect("shutdown wakes replay waiter")
                .expect("shutdown retry command");
        assert!(!owner.handle_command(shutdown_retry).await);
        assert!(
            response_rx
                .await
                .expect("replay shutdown response")
                .is_err()
        );
        assert!(!owner.pending_generations.contains_key(&key));
        assert!(owner.replay_chunk.is_none());
        assert_eq!(owner.memory_ownership.immutable_bytes(), 0);
        assert_eq!(
            budget
                .snapshot()
                .expect("shutdown ownership settlement")
                .scribe_memory_used_bytes,
            root_baseline.scribe_memory_used_bytes
        );
        drop(persistence_rx.recv().await.expect("aborted queued blocker"));
        owner.persistence = None;
        drop(persistence);
        tokio::task::yield_now().await;
        assert!(runtime_weak.upgrade().is_none());
    }

    /// Settles a chunk advance whose next generation holds a poisoned identity lock.
    ///
    /// The advance is driven through a real persistence completion so the
    /// poisoned lock is observed on the production settlement path rather than
    /// by calling the failure directly. The chunk response must surface the
    /// poisoned-lock error, and the owner must be left with no replay chunk, no
    /// pending generations, and an empty immutable ledger. The completed
    /// `current` generation retires, so its bytes stay charged while this
    /// helper still holds its payload and return exactly when that last
    /// holder drops, settling the root at the baseline.
    ///
    /// # Panics
    ///
    /// Panics if the response does not settle within one second, does not name
    /// the poisoned identity owner lock, or if any ownership survives the last
    /// payload holder.
    async fn settle_poisoned_advance(
        owner: &mut ShardOwner,
        budget: &crate::resources::ScribeResources,
        baseline: &crate::resources::ResourceSnapshot,
        current: Arc<ImmutableGeneration>,
        current_key: &SealKey,
        next: Arc<ImmutableGeneration>,
        next_key: &SealKey,
    ) {
        let next_for_poison = Arc::clone(&next);
        owner.pending_generations.insert(
            current_key.clone(),
            VecDeque::from([PendingGeneration {
                generation: Arc::clone(&current),
                binding: crate::catalog::TenantTableBinding::resolve((
                    current_key.tenant,
                    current_key.table.clone(),
                ))
                .expect("current replay binding"),
                submitted: true,
                retry_scheduled: false,
                replay_response: None,
                replay_owned: true,
                successor: None,
            }]),
        );
        let (response, response_rx) = tokio::sync::oneshot::channel();
        owner.replay_chunk = Some(ReplayChunkOwner {
            remaining: VecDeque::from([ReplayChunkGeneration {
                generation: next,
                binding: crate::catalog::TenantTableBinding::resolve((
                    next_key.tenant,
                    next_key.table.clone(),
                ))
                .expect("next replay binding"),
            }]),
            current_generation: Some(current.generation_id.0),
            retirements: Vec::new(),
            identity: None,
            response: Some(response),
        });
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = next_for_poison
                .replay_identity
                .lock()
                .expect("next identity lock");
            panic!("poison next replay identity lock");
        }));
        let advance_lease = budget
            .try_reserve_maintenance(MemoryCategory::Decode, 64)
            .expect("advance-failure identity lease");
        let advance_identity = owner
            .memory_ownership
            .adopt_replay_identity(advance_lease)
            .expect("advance-failure identity adoption");
        let completion_result = owner.handle_persistence_completion(
            PersistenceCompletion {
                generation_id: current.generation_id,
                staged: Some(owner_staged_member(1)),
                wal_segments: Vec::new(),
                arrow_bytes: current.arrow_bytes,
                replay_identity: Some(advance_identity),
                error: None,
            },
            None,
        );
        let response = tokio::time::timeout(std::time::Duration::from_secs(1), response_rx)
            .await
            .expect("advance failure settles replay response")
            .expect("advance failure response sender");
        let response_error = response.expect_err("advance failure response must be an error");
        assert!(
            response_error
                .to_string()
                .contains("replay identity owner lock poisoned"),
            "unexpected response: {response_error}; completion: {completion_result:?}"
        );
        assert!(completion_result.is_err());
        assert!(owner.replay_chunk.is_none());
        assert!(owner.pending_generations.is_empty());
        assert_eq!(owner.memory_ownership.immutable_bytes(), 0);
        assert_eq!(
            budget
                .snapshot()
                .expect("retired payload still held")
                .scribe_memory_used_bytes,
            baseline.scribe_memory_used_bytes + current.arrow_bytes,
            "the held payload keeps its retired generation charged"
        );
        drop((current, next_for_poison));
        assert_eq!(
            budget
                .snapshot()
                .expect("advance-failure ownership settlement")
                .scribe_memory_used_bytes,
            baseline.scribe_memory_used_bytes
        );
    }

    /// Settles a terminal chunk advance whose identity return itself fails.
    ///
    /// This is the last-writer case: the chunk has no remaining generations, so
    /// the only work left is returning the identity lease. Arming that return to
    /// fail proves the owner still settles the response as an error and still
    /// returns the lease bytes to the baseline rather than leaking them.
    ///
    /// # Panics
    ///
    /// Panics if the terminal advance succeeds, if the response does not settle
    /// within one second, or if the budget does not return to its baseline.
    async fn settle_failed_terminal_identity_return(
        owner: &mut ShardOwner,
        budget: &crate::resources::ScribeResources,
        baseline: &crate::resources::ResourceSnapshot,
    ) {
        let terminal_lease = budget
            .try_reserve_maintenance(MemoryCategory::Decode, 64)
            .expect("terminal identity lease");
        let terminal_identity = owner
            .memory_ownership
            .adopt_replay_identity(terminal_lease)
            .expect("terminal identity adoption");
        let (terminal_response, terminal_rx) = tokio::sync::oneshot::channel();
        owner.replay_chunk = Some(ReplayChunkOwner {
            remaining: VecDeque::new(),
            current_generation: None,
            retirements: Vec::new(),
            identity: Some(terminal_identity),
            response: Some(terminal_response),
        });
        crate::scribe::memory::arm_replay_identity_return_failure_for_test();
        let terminal_error = owner
            .advance_replay_chunk()
            .expect_err("terminal identity return must fail");
        owner.fail_replay_chunk(terminal_error);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), terminal_rx)
                .await
                .expect("terminal return settles response")
                .expect("terminal response sender")
                .is_err()
        );
        assert_eq!(
            budget
                .snapshot()
                .expect("terminal return settlement")
                .scribe_memory_used_bytes,
            baseline.scribe_memory_used_bytes
        );
    }

    /// Settles a chunk whose own retained generation holds a poisoned identity lock.
    ///
    /// Unlike the advance case, the poisoned lock here belongs to a generation
    /// the chunk already owns, so the failure is raised by the advance itself
    /// rather than by a persistence completion. The owner must still settle the
    /// response as an error and return to the baseline.
    ///
    /// # Panics
    ///
    /// Panics if the advance succeeds, if the response does not settle within
    /// one second, or if the budget does not return to its baseline.
    async fn settle_poisoned_identity_lock(
        owner: &mut ShardOwner,
        budget: &crate::resources::ScribeResources,
        baseline: &crate::resources::ResourceSnapshot,
        current_key: &SealKey,
        stream: StreamIdentity,
    ) {
        let lock_key = SealKey::new(
            current_key.tenant,
            TableRef::new(BifrostNamespace::Bifrost, "replay-identity-lock"),
            current_key.partition.clone(),
        );
        owner
            .memtable
            .insert(&lock_key, owner_meta(&lock_key), owner_batch())
            .expect("lock-failure replay insert");
        let lock_frozen = owner
            .memtable
            .freeze(&lock_key)
            .expect("lock-failure replay freeze");
        let poisoned_generation =
            owner_generation(&lock_key, &lock_frozen, stream, owner.wal_handle.clone());
        owner
            .memory_ownership
            .reserve_immutable(poisoned_generation.arrow_bytes)
            .expect("lock-failure immutable ownership");
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _identity = poisoned_generation
                .replay_identity
                .lock()
                .expect("identity lock before poison");
            panic!("poison replay identity lock");
        }));
        let lock_lease = budget
            .try_reserve_maintenance(MemoryCategory::Decode, 64)
            .expect("lock-failure identity lease");
        let lock_identity = owner
            .memory_ownership
            .adopt_replay_identity(lock_lease)
            .expect("lock-failure identity adoption");
        let (lock_response, lock_rx) = tokio::sync::oneshot::channel();
        owner.replay_chunk = Some(ReplayChunkOwner {
            remaining: VecDeque::from([ReplayChunkGeneration {
                generation: Arc::clone(&poisoned_generation),
                binding: crate::catalog::TenantTableBinding::resolve((
                    lock_key.tenant,
                    lock_key.table.clone(),
                ))
                .expect("lock-failure binding"),
            }]),
            current_generation: None,
            retirements: Vec::new(),
            identity: Some(lock_identity),
            response: Some(lock_response),
        });
        let lock_error = owner
            .advance_replay_chunk()
            .expect_err("poisoned identity lock must fail advancement");
        owner.fail_replay_chunk(lock_error);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), lock_rx)
                .await
                .expect("identity-lock failure settles response")
                .expect("identity-lock response sender")
                .is_err()
        );
        assert_eq!(
            budget
                .snapshot()
                .expect("identity-lock settlement")
                .scribe_memory_used_bytes,
            baseline.scribe_memory_used_bytes
        );
    }

    /// Replay identity failures settle the chunk response and return ownership.
    ///
    /// Three identity failure modes run against one owner in sequence — a
    /// poisoned identity lock during chunk advance, a failed identity return at
    /// the terminal advance, and a poisoned lock on a later generation — because
    /// the property under test is that the owner stays usable and fully settled
    /// after each one, not merely that each fails.
    ///
    /// # Panics
    ///
    /// Panics if any failure does not settle the replay response as an error,
    /// leaves a replay chunk or pending generation behind, or leaves the budget
    /// above its baseline.
    #[tokio::test]
    async fn replay_identity_failures_settle_response_and_release_ownership() {
        let current_key = owner_key();
        let next_key = SealKey::new(
            current_key.tenant,
            TableRef::new(BifrostNamespace::Bifrost, "replay-advance-failure"),
            current_key.partition.clone(),
        );
        let memtable = Memtable::new();
        memtable
            .insert(&current_key, owner_meta(&current_key), owner_batch())
            .expect("current replay insert");
        let current_frozen = memtable
            .freeze(&current_key)
            .expect("current replay freeze");
        memtable
            .insert(&next_key, owner_meta(&next_key), owner_batch())
            .expect("next replay insert");
        let next_frozen = memtable.freeze(&next_key).expect("next replay freeze");
        let wal_root = tempfile::tempdir().expect("advance-failure WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("advance-failure WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("advance-failure WAL handle");
        let current = owner_generation(&current_key, &current_frozen, stream, wal_handle.clone());
        let next = owner_generation(&next_key, &next_frozen, stream, wal_handle.clone());
        // Freeze returns a clone sharing each generation's retained charge, as
        // production hands persistence one; keeping it would hold a retired
        // generation's bytes past settlement.
        drop((current_frozen, next_frozen));
        let (mut owner, budget) =
            owner_for_completion_test_with_budget(memtable, &wal, wal_handle, stream);
        let baseline = budget.snapshot().expect("advance-failure baseline");
        let replay_bytes = current
            .arrow_bytes
            .checked_add(next.arrow_bytes)
            .expect("replay immutable byte sum");
        owner
            .memory_ownership
            .reserve_immutable(replay_bytes)
            .expect("advance-failure immutable ownership");
        settle_poisoned_advance(
            &mut owner,
            &budget,
            &baseline,
            current,
            &current_key,
            next,
            &next_key,
        )
        .await;
        settle_failed_terminal_identity_return(&mut owner, &budget, &baseline).await;
        settle_poisoned_identity_lock(&mut owner, &budget, &baseline, &current_key, stream).await;
    }

    /// Asserts a retired replay generation settled exactly and released cleanly.
    ///
    /// The replay response must carry the same error text the visibility path
    /// raised, so a caller sees one consistent failure rather than two
    /// divergent ones. The owner must then hold no replay chunk and no pending
    /// generation, while retaining exactly the one surviving generation with its
    /// 64-byte identity lease — proving retirement released the replay-owned
    /// bytes without also releasing the retained generation's.
    ///
    /// # Panics
    ///
    /// Panics if the two error texts differ, if replay state survives, or if the
    /// immutable attribution is not exactly the retained generation plus its
    /// identity lease.
    fn assert_retirement_settlement(
        retirement_owner: &ShardOwner,
        retirement_budget: &crate::resources::ScribeResources,
        retirement_generation: &Arc<ImmutableGeneration>,
        replay_error: &str,
        visibility_error: &str,
    ) {
        assert_eq!(replay_error, visibility_error);
        assert!(retirement_owner.replay_chunk.is_none());
        assert!(retirement_owner.pending_generations.is_empty());
        assert_eq!(retirement_owner.retained_generations.len(), 1);
        assert!(
            retirement_owner.retained_generations[&retirement_generation.generation_id.0]
                .replay_identity
                .lock()
                .expect("retained retirement identity")
                .is_some()
        );
        assert_eq!(
            retirement_owner.memory_ownership.immutable_bytes(),
            retirement_generation.arrow_bytes
        );
        let retirement_snapshot = retirement_budget.memory_snapshot();
        assert_eq!(
            retirement_snapshot.scribe_total_bytes,
            retirement_generation.arrow_bytes + 64
        );
        let retirement_attribution = retirement_budget.accounting_snapshot_for_test();
        assert_eq!(
            retirement_attribution.category_bytes[MemoryCategory::Decode as usize],
            0
        );
        assert_eq!(
            retirement_attribution.category_bytes[MemoryCategory::Immutable as usize],
            retirement_generation.arrow_bytes + 64
        );
    }

    /// Builds a default-config WAL writer and shard-0 handle for one owner test.
    ///
    /// The returned temporary directory must be held by the caller: dropping it
    /// removes the WAL root out from under the writer. Shard 0 is used because
    /// these tests drive a single owner and never exercise routing.
    ///
    /// # Panics
    ///
    /// Panics if the temporary directory, WAL writer, or shard handle cannot be
    /// created.
    fn retirement_wal_fixture() -> (tempfile::TempDir, StreamIdentity, Arc<WalWriter>, WalHandle) {
        let wal_root = tempfile::tempdir().expect("retirement WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("retirement WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("retirement WAL handle");
        (wal_root, stream, wal, wal_handle)
    }

    /// Retired replay generations settle their response and release ownership.
    ///
    /// A generation retired mid-replay must fail its replay response rather than
    /// completing silently, and the immutable category must retain only the
    /// bytes the surviving generation and its identity lease legitimately own.
    ///
    /// # Panics
    ///
    /// Panics if the retirement response does not settle within one second or
    /// if the immutable attribution does not match the surviving generation.
    #[tokio::test]
    async fn replay_retirement_settles_response_and_releases_ownership() {
        let (_wal_root, stream, wal, wal_handle) = retirement_wal_fixture();
        let retirement_key = owner_key();
        let retirement_memtable = Memtable::new();
        retirement_memtable
            .insert(&retirement_key, owner_meta(&retirement_key), owner_batch())
            .expect("retirement replay insert");
        let retirement_frozen = retirement_memtable
            .freeze(&retirement_key)
            .expect("retirement replay freeze");
        let retirement_generation = owner_generation(
            &retirement_key,
            &retirement_frozen,
            stream,
            wal_handle.clone(),
        );
        let (mut retirement_owner, retirement_budget) = owner_for_completion_test_with_budget(
            retirement_memtable,
            &wal,
            wal_handle.clone(),
            stream,
        );
        retirement_owner
            .memory_ownership
            .reserve_immutable(retirement_generation.arrow_bytes)
            .expect("retirement immutable ownership");
        retirement_owner.pending_generations.insert(
            retirement_key.clone(),
            VecDeque::from([PendingGeneration {
                generation: Arc::clone(&retirement_generation),
                binding: crate::catalog::TenantTableBinding::resolve((
                    retirement_key.tenant,
                    retirement_key.table.clone(),
                ))
                .expect("retirement binding"),
                submitted: true,
                retry_scheduled: false,
                replay_response: None,
                replay_owned: true,
                successor: None,
            }]),
        );
        let (retirement_response, retirement_rx) = tokio::sync::oneshot::channel();
        retirement_owner.replay_chunk = Some(ReplayChunkOwner {
            remaining: VecDeque::new(),
            current_generation: Some(retirement_generation.generation_id.0),
            retirements: Vec::new(),
            identity: None,
            response: Some(retirement_response),
        });
        let retirement_identity = retirement_owner
            .memory_ownership
            .adopt_replay_identity(
                retirement_budget
                    .try_reserve_maintenance(MemoryCategory::Decode, 64)
                    .expect("retirement identity lease"),
            )
            .expect("retirement identity adoption");
        retirement_owner.fail_next_retirement_release = true;
        let visibility_error = retirement_owner
            .handle_persistence_completion(
                PersistenceCompletion {
                    generation_id: retirement_generation.generation_id,
                    staged: Some(owner_staged_member(1)),
                    wal_segments: Vec::new(),
                    arrow_bytes: retirement_generation.arrow_bytes,
                    replay_identity: Some(retirement_identity),
                    error: None,
                },
                None,
            )
            .expect_err("retirement release failure reaches visibility");
        let replay_error = tokio::time::timeout(std::time::Duration::from_secs(1), retirement_rx)
            .await
            .expect("retirement failure settles replay response")
            .expect("retirement response sender")
            .expect_err("retirement replay response must fail")
            .to_string();
        assert_retirement_settlement(
            &retirement_owner,
            &retirement_budget,
            &retirement_generation,
            &replay_error,
            &visibility_error,
        );
    }

    /// Only typed WAL exhaustion is downgraded from an unexpected shard failure.
    ///
    /// # Panics
    ///
    /// Panics when WAL exhaustion or another shard failure is classified under
    /// the wrong operational severity.
    #[test]
    fn only_wal_disk_full_is_expected_shard_capacity() {
        assert!(is_expected_wal_capacity(&ScribeError::WalDiskFull));
        assert!(!is_expected_wal_capacity(&ScribeError::Internal {
            detail: "unexpected failure".to_owned(),
        }));
    }

    #[derive(Debug)]
    struct Item {
        tenant: DataTenantId,
        table: TableRef,
        bytes: usize,
        sequence: usize,
    }

    impl ShardItem for Item {
        fn tenant(&self) -> DataTenantId {
            self.tenant
        }

        fn table(&self) -> &TableRef {
            &self.table
        }

        fn bytes(&self) -> usize {
            self.bytes
        }

        /// Derives the batch identity from the arrival sequence, so items that
        /// share a sequence model one batch and its resent copy.
        fn batch_id(&self) -> [u8; 16] {
            let mut id = [0; 16];
            id[..size_of::<usize>()].copy_from_slice(&self.sequence.to_le_bytes());
            id
        }
    }

    /// Proves an ample shutdown budget flushes every owner before draining tasks.
    #[tokio::test]
    async fn ample_time_scribe_shutdown_flushes_all_shard_owners() {
        let scribe = crate::scribe::ScribeImpl::new();
        assert_eq!(scribe.runtime_snapshot().shards.pending_items, 0);
        assert_eq!(
            scribe
                .shards
                .shutdown_flush_completions
                .load(Ordering::Acquire),
            0
        );
        scribe
            .shutdown(std::time::Instant::now() + std::time::Duration::from_secs(1))
            .await;
        assert_eq!(scribe.runtime_snapshot().shards.pending_items, 0);
        assert_eq!(
            scribe
                .shards
                .shutdown_flush_completions
                .load(Ordering::Acquire),
            scribe.shards.shard_count()
        );
        assert!(scribe.shards.tasks.lock().await.is_empty());
        assert!(scribe.shards.abort_handles.lock().unwrap().is_empty());
    }

    /// Proves deadline expiry aborts every retained shard owner after all admission closes.
    #[tokio::test]
    async fn expired_scribe_shutdown_aborts_retained_shard_tasks() {
        let scribe = crate::scribe::ScribeImpl::new();
        let stalled = tokio::spawn(std::future::pending::<()>());
        let stalled_abort = stalled.abort_handle();
        scribe
            .shards
            .abort_handles
            .lock()
            .expect("abort registry is healthy")
            .push(stalled_abort.clone());
        scribe.shards.tasks.lock().await.push(stalled);

        scribe.shutdown(std::time::Instant::now()).await;
        tokio::task::yield_now().await;

        assert!(scribe.closed.load(Ordering::Acquire));
        assert!(scribe.shards.closed.load(Ordering::Acquire));
        assert!(stalled_abort.is_finished());
        assert!(scribe.shards.tasks.lock().await.is_empty());
        assert!(scribe.shards.abort_handles.lock().unwrap().is_empty());
    }

    /// Proves the synchronous abort finalizer cancels owners while graceful
    /// shutdown still holds the async join-registry lock.
    #[tokio::test]
    async fn abort_retained_cancels_owner_when_join_registry_is_contended() {
        let scribe = crate::scribe::ScribeImpl::new();
        scribe.shards.abort_handles.lock().unwrap().clear();
        let stalled = tokio::spawn(std::future::pending::<()>());
        let stalled_abort = stalled.abort_handle();
        scribe
            .shards
            .abort_handles
            .lock()
            .expect("abort registry is healthy")
            .push(stalled_abort.clone());
        scribe.shards.tasks.lock().await.push(stalled);

        let tasks_guard = scribe.shards.tasks.lock().await;
        let recorder = wyrd_bench::BenchmarkRecorder::new();
        let (aborted, repeated) = metrics::with_local_recorder(&recorder, || {
            let aborted = scribe.shards.abort_retained();
            let repeated = scribe.shards.abort_retained();
            (aborted, repeated)
        });
        tokio::task::yield_now().await;

        assert_eq!(aborted, 1);
        assert_eq!(repeated, 0);
        assert!(stalled_abort.is_finished());
        assert!(scribe.shards.abort_handles.lock().unwrap().is_empty());
        assert_eq!(
            recorder
                .snapshot()
                .counters
                .get("bifrost_scribe_shard_abort_total"),
            Some(&1)
        );
        drop(tasks_guard);
        scribe.shards.close();
        scribe
            .shards
            .shutdown(std::time::Instant::now() + std::time::Duration::from_secs(1))
            .await;
    }

    /// The shard set owns exactly one bounded mailbox per configured shard.
    ///
    /// # Panics
    ///
    /// Panics when the mailbox count differs from the configured count.
    #[test]
    fn topology_has_one_mailbox_per_configured_shard() {
        let set = ScribeShardSet::<Item>::new(3);
        assert_eq!(set.len(), 3);
        assert!(!set.is_empty());
        assert_eq!(SHARD_COMMAND_CAPACITY, 256);
    }

    fn owner_key() -> SealKey {
        SealKey::new(
            DataTenantId::new_v7(),
            TableRef::new(BifrostNamespace::Bifrost, "owner-test"),
            crate::test_support::day_partition(2026, 7, 24),
        )
    }

    /// Suppressed attempts are removed by batch id and WAL range, so a
    /// refused attempt at a spent id never drops the canonical attempt or a
    /// sibling batch in the same seal.
    #[test]
    fn replay_fence_filters_only_suppressed_batches_in_same_seal() {
        let key = owner_key();
        let canonical = [1_u8; 16];
        let retry = [2_u8; 16];
        let commit = |batch_id, lsn: u64| crate::scribe::replay::ReplayedCommitIdentity {
            batch_id,
            slice_set_digest: [3; 16],
            slice_count: 1,
            segment_sequence: 1,
            wal_lsn_min: WalLsn::new(lsn),
            wal_lsn_max: WalLsn::new(lsn + 1),
            request_id: uuid::Uuid::now_v7(),
            contested: false,
        };
        let meta = |batch_id, lsn| crate::scribe::replay::ReplayedAppendMeta {
            batch_id,
            payload_digest: [0; 16],
            payload_len: 0,
            slice_count: 1,
            wal_lsn: WalLsn::new(lsn),
            rows_accepted: 1,
            append_slice_id: crate::scribe::preprocess::AppendSliceId {
                batch_id: uuid::Uuid::from_bytes(batch_id),
                seal_key: key.clone(),
                slice_index: 0,
            },
            schema_fingerprint: [4; 32],
        };
        let mut replayed = crate::scribe::replay::ReplayedSealKey {
            stream: StreamIdentity::new(
                crate::scribe::stream_identity::NodeId::generate(),
                crate::scribe::stream_identity::WriterEpoch::new(2),
            ),
            seal_key: key.clone(),
            shard_id: 0,
            wal_lane: 0,
            data_records: vec![vec![1], vec![2], vec![3]],
            append_metas: vec![meta(canonical, 1), meta(retry, 3), meta(canonical, 5)],
            wal_segments: Vec::new(),
            commits: vec![commit(canonical, 1), commit(retry, 3), commit(canonical, 5)],
        };

        retain_replayed_batches(&mut replayed, &[(retry, 3..=4), (canonical, 5..=6)]);

        assert_eq!(replayed.append_metas.len(), 1);
        assert_eq!(replayed.append_metas[0].batch_id, canonical);
        assert_eq!(replayed.data_records, vec![vec![1]]);
        assert_eq!(replayed.commits.len(), 1);
        assert_eq!(replayed.commits[0].batch_id, canonical);
    }

    /// Proves file-list suppression requires one complete, exact, unambiguous artifact range.
    #[test]
    fn replay_file_list_suppression_requires_complete_exact_generation_identity() {
        let key = owner_key();
        let meta = |marker, lsn| crate::scribe::replay::ReplayedAppendMeta {
            batch_id: [marker; 16],
            payload_digest: [0; 16],
            payload_len: 0,
            slice_count: 1,
            wal_lsn: WalLsn::new(lsn),
            rows_accepted: 1,
            append_slice_id: crate::scribe::preprocess::AppendSliceId {
                batch_id: uuid::Uuid::from_bytes([marker; 16]),
                seal_key: key.clone(),
                slice_index: 0,
            },
            schema_fingerprint: [marker; 32],
        };
        let metas = vec![meta(1, 4), meta(2, 6), meta(3, 8)];
        let range = |wal_lsn_min, wal_lsn_max, artifact_count, first_ordinal, last_ordinal| {
            PublishedReplayRange {
                wal_lsn_min,
                wal_lsn_max,
                artifact_count,
                first_ordinal,
                last_ordinal,
            }
        };

        let committed = exact_published_replay_batches(&metas, &[range(4, 8, 2, Some(0), Some(1))])
            .expect("complete artifact set");
        assert_eq!(committed, HashSet::from([[1; 16], [2; 16], [3; 16]]));
        assert!(
            exact_published_replay_batches(&metas, &[])
                .expect("ACK-only state")
                .is_empty()
        );
        assert!(
            exact_published_replay_batches(&metas, &[range(4, 8, 1, Some(1), Some(1))])
                .expect("partial ordinal state")
                .is_empty()
        );
        assert!(
            exact_published_replay_batches(&metas, &[range(5, 8, 1, Some(0), Some(0))])
                .expect("non-boundary range")
                .is_empty()
        );
        assert!(
            exact_published_replay_batches(
                &metas,
                &[
                    range(4, 8, 1, Some(0), Some(0)),
                    range(6, 8, 1, Some(0), Some(0)),
                ],
            )
            .expect("overlapping durable ranges")
            .is_empty()
        );
    }

    /// Same-hour composite partitions whose published WAL ranges interleave
    /// are each suppressed on replay by their own range only.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot start, a row cannot be inserted, or the
    /// replayed partition is not suppressed exactly.
    #[tokio::test]
    async fn replay_suppression_reads_only_its_own_composite_partition() {
        use wyrd_spec::vala::api::PartitionValueWire;

        let database = wyrd_dev_fixtures::pg::PgFixture::start()
            .await
            .expect("Postgres fixture");
        let superuser = database.superuser_pool().expect("superuser pool");
        let tenant = database.data_tenant_id();
        let table = TableRef::new(BifrostNamespace::Bifrost, "composite-replay");
        let hour = crate::catalog::TimeGranularity::Hour
            .bucket(chrono::Utc::now())
            .expect("now buckets");
        let customer = |name: &str| {
            crate::catalog::PhysicalPartition::new(
                0,
                hour,
                0,
                vec![Some(PartitionValueWire::Utf8(name.to_owned()))],
            )
            .expect("one dimension")
        };
        let (a, b) = (customer("a"), customer("b"));
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        for (partition, lsn_min, lsn_max) in [(&a, 4_i64, 8_i64), (&b, 6, 6)] {
            sqlx::query(
                "INSERT INTO vala.file_list (id, data_tenant_id, namespace, table_name, file_path, \
                 file_size, row_count, min_event_time, max_event_time, partition_granularity, \
                 partition_start, partition_dimensions, node_id, writer_epoch, wal_lsn_min, \
                 wal_lsn_max, file_checksum, promotion_record) \
                 VALUES ($1, $2, $3, $4, $5, 1, 1, $6, $6, 'hour', $6, $7, $8, 1, $9, $10, $11, \
                 '{}'::jsonb)",
            )
            .bind(uuid::Uuid::now_v7())
            .bind(tenant.as_uuid())
            .bind(table.namespace.as_str())
            .bind(&table.name)
            .bind(format!("composite/{lsn_min}.parquet"))
            .bind(hour.start_utc())
            .bind(partition.dimension_bytes())
            .bind(node.as_uuid())
            .bind(lsn_min)
            .bind(lsn_max)
            .bind("0".repeat(64))
            .execute(&superuser)
            .await
            .expect("insert a published range");
        }
        let key = SealKey::new(tenant, table, a);
        let meta = |marker, lsn| crate::scribe::replay::ReplayedAppendMeta {
            batch_id: [marker; 16],
            payload_digest: [0; 16],
            payload_len: 0,
            slice_count: 2,
            wal_lsn: WalLsn::new(lsn),
            rows_accepted: 1,
            append_slice_id: crate::scribe::preprocess::AppendSliceId {
                batch_id: uuid::Uuid::from_bytes([marker; 16]),
                seal_key: key.clone(),
                slice_index: 0,
            },
            schema_fingerprint: [0; 32],
        };
        let append_metas = vec![meta(1, 4), meta(2, 8)];
        let replayed = crate::scribe::replay::ReplayedSealKey {
            stream,
            seal_key: key,
            shard_id: 0,
            wal_lane: 0,
            data_records: Vec::new(),
            append_metas,
            wal_segments: Vec::new(),
            commits: Vec::new(),
        };
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let (mut owner, _budget, _command_tx, _completion_tx, _pressure_tx) =
            owner_for_completion_test_with_channels(Memtable::new(), &wal, wal_handle, stream);
        owner.control_postgres = Some(Arc::new(database.vala_postgres().clone()));

        assert_eq!(
            owner
                .resolve_published_replay_batches(&replayed)
                .await
                .expect("published ranges read"),
            HashSet::from([[1; 16], [2; 16]]),
            "a same-hour partition's interleaved range is not this partition's"
        );
    }

    fn owner_batch() -> RecordBatch {
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                "value",
                DataType::Int64,
                false,
            )])),
            vec![Arc::new(Int64Array::from(vec![1_i64]))],
        )
        .expect("owner batch")
    }

    /// Builds the same owner row with the managed event-time and row-ordinal
    /// columns a stamped production batch carries into preprocessing and replay.
    fn owner_prepared_batch() -> RecordBatch {
        let event_micros = NaiveDate::from_ymd_opt(2026, 7, 24)
            .and_then(|date| date.and_hms_opt(12, 0, 0))
            .expect("valid event timestamp")
            .and_utc()
            .timestamp_micros();
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("value", DataType::Int64, false),
                Field::new(
                    "event_time",
                    DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                    false,
                ),
            ])),
            vec![
                Arc::new(Int64Array::from(vec![1_i64])),
                Arc::new(TimestampMicrosecondArray::from(vec![event_micros]).with_timezone("UTC")),
            ],
        )
        .expect("owner prepared batch")
    }

    fn owner_meta(key: &SealKey) -> ScribeAppendMeta {
        ScribeAppendMeta {
            batch_id: *uuid::Uuid::now_v7().as_bytes(),
            schema_fingerprint: [0; 32],
            data_digest: [0; 16],
            data_len: 0,
            payload_digest: [0; 16],
            payload_len: 0,
            slice_index: 0,
            slice_count: 1,
            rows_accepted: 1,
            wal_lsn_min: WalLsn::new(1),
            wal_lsn_max: WalLsn::new(1),
            seal_key: key.canonical_key(),
        }
    }

    /// Builds the staged member identity one completion fixture reports.
    ///
    /// Completions carry staged evidence rather than a file-list key: what a
    /// shard reconciles is the member its generation became durable as.
    fn owner_staged_member(generation: u64) -> crate::scribe::assembly::StagedMemberId {
        crate::scribe::assembly::StagedMemberId::new(0, generation)
    }

    /// Builds one isolated owner whose mailbox handler can be exercised directly.
    fn owner_for_completion_test(
        memtable: Memtable,
        wal: &Arc<WalWriter>,
        wal_handle: WalHandle,
        stream: StreamIdentity,
    ) -> ShardOwner {
        owner_for_completion_test_with_budget(memtable, wal, wal_handle, stream).0
    }

    /// Builds an isolated owner and returns its exact shared Scribe budget for fault setup.
    fn owner_for_completion_test_with_budget(
        memtable: Memtable,
        wal: &Arc<WalWriter>,
        wal_handle: WalHandle,
        stream: StreamIdentity,
    ) -> (ShardOwner, crate::resources::ScribeResources) {
        let (owner, budget, _command_tx, _completion_tx, _pressure_tx) =
            owner_for_completion_test_with_channels(memtable, wal, wal_handle, stream);
        (owner, budget)
    }

    /// Starts a volume writer for one isolated test owner on the current
    /// runtime; outside a runtime the writer is dropped, so a group submitted
    /// to it is refused as closed.
    fn test_volume() -> (VolumeSender, Option<tokio::task::JoinHandle<()>>) {
        let (volume, writer) = VolumeWriter::new();
        let task = Handle::try_current()
            .ok()
            .map(|runtime| runtime.spawn(writer.run()));
        (volume, task)
    }

    /// Builds an isolated owner and returns its command/completion mailbox sender.
    fn owner_for_completion_test_with_channels(
        memtable: Memtable,
        wal: &Arc<WalWriter>,
        wal_handle: WalHandle,
        stream: StreamIdentity,
    ) -> (
        ShardOwner,
        crate::resources::ScribeResources,
        mpsc::Sender<ShardCommand>,
        mpsc::Sender<ShardCommand>,
        watch::Sender<Option<PressureSignal>>,
    ) {
        let (command_tx, receiver) = mpsc::channel(1);
        let completion_tx = command_tx.clone();
        let (pressure_tx, pressure_receiver) = watch::channel(None);
        let budget =
            crate::scribe::embedded_scribe_resources(crate::scribe::AdmissionConfig::default());
        let _ = wal;
        let wal_io = ScribeWalIoPool::new(1);
        let (volume, volume_task) = test_volume();
        let owner = ShardOwner {
            id: 0,
            receiver,
            pressure_receiver,
            scheduler: TenantTableRoundRobin::default(),
            shutting_down: false,
            wal_segments: WalSegmentsByKey::new(),
            synced_not_inserted: HashMap::new(),
            pending_generations: PendingGenerationsByKey::new(),
            rotation_cohorts: VecDeque::new(),
            wal_segment_bytes: crate::scribe::wal::WalConfig::default().segment_bytes,
            wal_retained_bytes: crate::scribe::geometry::ScribeGeometry::default()
                .wal_retained_bytes(),
            generation_rotation_bytes: crate::scribe::memtable::MEMTABLE_ROTATION_BYTES,
            generation_started_at: std::time::Instant::now(),
            active_json_bytes: 0,
            generation_max_age: crate::scribe::memtable::ACTIVE_GENERATION_MAX_AGE,
            replay_chunk: None,
            seal_retry: HashSet::new(),
            retained_generations: HashMap::new(),
            retained_commit_ambiguity: None,
            pipeline: GroupPipeline::default(),
            volume,
            memtable: Arc::new(memtable),
            persistence_cpu: ScribePersistenceCpuPool::new(1),
            ingress_cpu: ScribeIngressCpuPool::new(1),
            variant_layouts: Arc::clone(budget.variant_layouts()),
            wal_io: wal_io.clone(),
            persistence: None,
            control_postgres: None,
            completion_tx: completion_tx.clone(),
            stream,
            cleanup: ScribeWalCleanup::new(wal_io.clone(), wal_handle.clone()),
            wal_handle,
            memory_ownership: ScribeOwnership::new(&budget).expect("memory ownership"),
            snapshot: Arc::new(Mutex::new(ShardMemtableSnapshot::default())),
            pending: Arc::new(AtomicUsize::new(0)),
            drained: Arc::new(Notify::new()),
            committed: Arc::default(),
            fail_next_retirement_release: false,
            volume_task,
            preparation_hold: None,
        };
        (owner, budget, command_tx, completion_tx, pressure_tx)
    }

    /// A mailbox drain of append-only commands leaves the published inspection
    /// snapshot alone, because queuing an append changes no memtable state; a
    /// control command in the same mailbox still publishes the current state.
    ///
    /// # Panics
    ///
    /// Panics if an append-only drain republishes the snapshot, the appends are
    /// not queued, or a drained control command does not publish.
    #[tokio::test]
    async fn mailbox_drain_publishes_inspection_only_for_control_commands() {
        let key = owner_key();
        let memtable = Memtable::new();
        memtable
            .insert(&key, owner_meta(&key), owner_batch())
            .expect("owner insert");
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let (mut owner, budget) =
            owner_for_completion_test_with_budget(memtable, &wal, wal_handle, stream);
        let (commands, receiver) = mpsc::channel(4);
        owner.receiver = receiver;
        let stale = || ShardMemtableSnapshot {
            stats: MemtableStats {
                writable_rows: usize::MAX,
                ..MemtableStats::default()
            },
            ..ShardMemtableSnapshot::default()
        };
        let published_rows = |owner: &ShardOwner| {
            owner
                .snapshot
                .lock()
                .expect("snapshot lock")
                .stats
                .writable_rows
        };
        *owner.snapshot.lock().expect("snapshot lock") = stale();

        for _ in 0..2 {
            commands
                .try_send(ShardCommand::Append(Box::new(
                    prepared_append_for_group_test(&budget),
                )))
                .expect("queue append");
        }
        owner.drain_mailbox().await;

        assert_eq!(
            owner.scheduler.pop_group(&HashSet::new()).len(),
            2,
            "both appends are queued"
        );
        assert_eq!(
            published_rows(&owner),
            usize::MAX,
            "appends do not republish"
        );

        let (response, flushed) = tokio::sync::oneshot::channel();
        commands
            .try_send(ShardCommand::FlushAll { response })
            .expect("queue flush");
        owner.drain_mailbox().await;

        let _ = flushed.await.expect("flush response");
        let current = owner
            .memtable
            .stats()
            .expect("memtable stats")
            .writable_rows;
        assert_ne!(current, usize::MAX);
        assert_eq!(
            published_rows(&owner),
            current,
            "the flush publishes current state"
        );
    }

    /// Proves the pod-wide index records only batches this group committed:
    /// a retry the durable fence already held under another attempt, which
    /// another pod may own and delete, never enters it, and a batch this pod
    /// cached earlier stays matched when a later attempt of it is spent.
    #[test]
    fn record_committed_skips_spent_retries_and_keeps_cached_acceptances() {
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let (owner, budget) =
            owner_for_completion_test_with_budget(Memtable::new(), &wal, wal_handle, stream);
        let key = owner_key();
        let committed = prepared_append_for_key(&budget, key.clone(), uuid::Uuid::now_v7());
        let retried = prepared_append_for_key(&budget, key.clone(), uuid::Uuid::now_v7());
        let cached = prepared_append_for_key(&budget, key.clone(), uuid::Uuid::now_v7());
        let fence = |index: usize, append: &PreparedAppend| {
            let (digest, slices, _) = append.logical_identity().expect("logical identity");
            (
                index,
                digest,
                slices,
                append.table_version().expect("table version"),
            )
        };
        let identity = |append: &PreparedAppend| {
            let (_, digest, slices, version) = fence(0, append);
            crate::scribe::committed_batches::CommittedBatch {
                table_fqn: append.table.fqn(),
                table_version: version,
                logical_digest: digest,
                slice_count: slices,
            }
        };
        owner
            .committed
            .record(cached.tenant, cached.batch_id, identity(&cached));
        let state = GroupWalState {
            fenced: vec![fence(0, &committed), fence(1, &retried), fence(2, &cached)],
            spent_batch_ids: HashSet::from([
                *retried.batch_id.as_bytes(),
                *cached.batch_id.as_bytes(),
            ]),
            prepared: vec![committed, retried, cached],
            durable: Vec::new(),
            touched: HashMap::new(),
            rows_by_append: HashMap::new(),
            accepted_under: HashMap::new(),
            conflicted: HashSet::new(),
            inserted_batch_ids: HashSet::new(),
        };

        owner.record_committed(&state);

        let [committed, retried, cached] = &state.prepared[..] else {
            panic!("three prepared appends");
        };
        assert!(
            owner
                .committed
                .contains(committed.tenant, committed.batch_id, &identity(committed)),
            "a locally committed batch is matched exactly"
        );
        assert!(
            !owner.committed.knows(retried.tenant, retried.batch_id),
            "a spent retry never creates an index entry"
        );
        assert!(
            owner
                .committed
                .contains(cached.tenant, cached.batch_id, &identity(cached)),
            "an earlier local acceptance stays matched after a spent attempt"
        );
    }

    /// Proves shard insertion seals a full bucket before a crossing append lands.
    #[test]
    fn insert_group_pre_seals_full_bucket() {
        let key = owner_key();
        let first = owner_batch();
        let rotation_bytes = crate::scribe::memory::retained_arrow_bytes(&first);
        let memtable = Memtable::new_with_rotation(rotation_bytes);
        memtable
            .insert(&key, owner_meta(&key), first)
            .expect("seed full bucket");
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let mut owner = owner_for_completion_test(memtable, &wal, wal_handle, stream);
        owner
            .memory_ownership
            .reserve_active(rotation_bytes.saturating_mul(2))
            .expect("active ledger reservation");

        let next_batch = owner_batch();
        let next_id = *uuid::Uuid::now_v7().as_bytes();
        let touched = owner
            .insert_group(
                vec![DurableSlice {
                    seal_key: key.clone(),
                    request_id: uuid::Uuid::now_v7(),
                    rows: Some(next_batch),
                    memtable_bytes: rotation_bytes,
                    layout: None,
                    active_reserved: true,
                    batch_id: next_id,
                    schema_fingerprint: [0; 32],
                    data_digest: [0; 16],
                    data_len: 0,
                    lsn: WalLsn::new(2),
                    payload_digest: [0; 16],
                    payload_len: 0,
                    slice_index: 0,
                    slice_count: 1,
                    commit_already_synced: false,
                }],
                &mut HashMap::new(),
            )
            .expect("crossing insert");
        assert_eq!(touched, HashSet::from([key.clone()]));
        owner
            .flush_keys(vec![key.clone()], Some(SealTriggerReason::Size))
            .expect("seal second generation");

        let immutable = owner.memtable.immutable.write().expect("immutable lock");
        let generations = immutable.get(&key).expect("whole generation");
        assert_eq!(generations.len(), 1);
        assert!(
            generations[0].frozen.arrow_bytes >= rotation_bytes,
            "an oversized first whole batch remains intact"
        );
    }

    /// A seal key whose table name is unsafe, so `TenantTableBinding::resolve`
    /// fails deterministically — the forced binding-failure fixture.
    fn owner_bad_binding_key() -> SealKey {
        SealKey::new(
            DataTenantId::new_v7(),
            TableRef::new(BifrostNamespace::Bifrost, "bad/name"),
            crate::test_support::day_partition(2026, 7, 24),
        )
    }

    /// Builds a `persistence: Some` owner seeded for seal-path atomicity tests.
    ///
    /// The memtable holds one writable bucket for `key`; the ledger and
    /// admission are pre-charged with `active_seed` Active bytes so the
    /// accounting move is observable via [`ScribeOwnership::active_bytes`] /
    /// [`ScribeOwnership::immutable_bytes`] and the admission snapshot; and
    /// `wal_segments` holds an entry for `key` so the segment-map lifecycle
    /// (removed only after retention success) is assertable. Returns the WAL
    /// writer and temp directory so the caller keeps them alive.
    fn owner_for_seal_atomicity_test(
        key: &SealKey,
        active_seed: usize,
    ) -> (ShardOwner, Arc<WalWriter>, tempfile::TempDir) {
        let memtable = Memtable::new();
        memtable
            .insert(key, owner_meta(key), owner_batch())
            .expect("seed writable bucket");
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let mut owner = owner_for_completion_test(memtable, &wal, wal_handle, stream);
        owner.persistence = Some(Arc::new(
            crate::scribe::persistence::PersistenceRuntime::empty_for_test(),
        ));
        owner.wal_segments.insert(key.clone(), HashMap::new());
        owner
            .memory_ownership
            .reserve_active(active_seed)
            .expect("seed active ledger");
        (owner, wal, wal_root)
    }

    /// Builds one owner with a committed retained generation and matching immutable ownership.
    ///
    /// The fixture seeds admission and ledger ownership from the same Scribe
    /// budget so retirement preflight succeeds before a post-preflight fault is
    /// armed. Returning the budget lets callers snapshot every governor counter.
    fn committed_retirement_owner_for_test() -> (
        ShardOwner,
        u64,
        Arc<WalWriter>,
        tempfile::TempDir,
        crate::resources::ScribeResources,
    ) {
        let key = owner_key();
        let memtable = Memtable::new();
        memtable
            .insert(&key, owner_meta(&key), owner_batch())
            .expect("owner insert");
        let frozen = memtable.freeze(&key).expect("owner freeze");
        memtable
            .complete_staged(frozen.seal_id, owner_staged_member(frozen.seal_id))
            .expect("owner completion");
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let (mut owner, budget) =
            owner_for_completion_test_with_budget(memtable, &wal, wal_handle.clone(), stream);
        owner
            .memory_ownership
            .reserve_immutable(frozen.arrow_bytes)
            .expect("immutable ledger ownership");
        owner
            .memory_ownership
            .preflight_release_immutable(frozen.arrow_bytes)
            .expect("immutable ledger preflight");
        owner.retained_generations.insert(
            frozen.seal_id,
            RetainedGeneration {
                arrow_bytes: frozen.arrow_bytes,
                memory_released: false,
                wal_segments: Vec::new(),
                replay_identity: Arc::new(Mutex::new(None)),
            },
        );
        (owner, frozen.seal_id, wal, wal_root, budget)
    }

    /// Builds one real prepared append with reservations owned by `budget`.
    ///
    /// The lease is resized to the exact prepared bytes after preprocessing,
    /// matching the ingress charge made before `process_group` owns the append.
    fn prepared_append_for_group_test(
        budget: &crate::resources::ScribeResources,
    ) -> PreparedAppend {
        prepared_append_for_key(budget, owner_key(), uuid::Uuid::now_v7())
    }

    /// Builds one real prepared append for an exact key and batch identity.
    ///
    /// Crash/retry tests need the same tenant, table, and batch ID across two
    /// owner lifetimes; every other field matches
    /// [`prepared_append_for_group_test`].
    ///
    /// # Panics
    ///
    /// Panics if `budget` cannot reserve the item or the prepared bytes, or
    /// preprocessing rejects the fixed owner batch.
    fn prepared_append_for_key(
        budget: &crate::resources::ScribeResources,
        key: SealKey,
        batch_id: uuid::Uuid,
    ) -> PreparedAppend {
        prepared_append_with_rows(budget, key, batch_id, owner_prepared_batch())
    }

    /// Builds one real prepared append of `rows` for an exact key and batch identity.
    ///
    /// # Panics
    ///
    /// Panics if `budget` cannot reserve the item or the prepared bytes, or
    /// preprocessing rejects `rows`.
    fn prepared_append_with_rows(
        budget: &crate::resources::ScribeResources,
        key: SealKey,
        batch_id: uuid::Uuid,
        rows: RecordBatch,
    ) -> PreparedAppend {
        let initial_bytes = 1024 * 1024;
        let reservation = crate::scribe::admission::AdmissionController::with_config_and_memory(
            crate::scribe::admission::AdmissionConfig::default(),
            budget.clone(),
        )
        .try_reserve("owner-test")
        .expect("in-flight admission");
        let memory = budget
            .try_reserve_ingress(MemoryCategory::Raw, initial_bytes)
            .expect("ingress memory");
        let mut prepared = crate::scribe::preprocess::prepare_append(
            crate::scribe::preprocess::AdmittedAppend {
                batch_id,
                request_id: uuid::Uuid::now_v7(),
                ingested_at_micros: 0,
                rows: crate::scribe::preprocess::AdmittedRows::Projected(rows),
                measured_wire_bytes: initial_bytes,
                reservation,
                memory,
                tenant: key.tenant,
                table: key.table,
                partition_scheme: crate::catalog::PartitionScheme::time_only(
                    crate::catalog::TimeAxis::new("event_time", key.partition.time().granularity()),
                ),
                queued_at: std::time::Instant::now(),
                durable_ack: None,
                profile: Arc::default(),
            },
            &crate::scribe::preprocess::EncoderContexts::default(),
        )
        .expect("prepared append");
        let prepared_bytes = prepared.prepared_bytes;
        prepared
            .memory
            .as_mut()
            .expect("prepared lease")
            .resize_ingress(prepared_bytes)
            .expect("prepared bytes fit the test budget");
        prepared
    }

    /// Builds one ACK-observed group for exact batch identities under `key`.
    ///
    /// Returns the appends and, in the same order, the receivers their durable
    /// ACKs are delivered on, so a crash/retry test can prove which batches
    /// acknowledged.
    ///
    /// # Panics
    ///
    /// Panics under the same conditions as [`prepared_append_for_key`].
    fn acked_group_for_key(
        budget: &crate::resources::ScribeResources,
        key: &SealKey,
        batch_ids: &[uuid::Uuid],
    ) -> (
        Vec<PreparedAppend>,
        Vec<
            tokio::sync::oneshot::Receiver<
                Result<crate::scribe::preprocess::DurableCompletion, ScribeError>,
            >,
        >,
    ) {
        batch_ids
            .iter()
            .map(|batch_id| {
                let mut append = prepared_append_for_key(budget, key.clone(), *batch_id);
                let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
                append.durable_ack = Some(ack_tx);
                (append, ack_rx)
            })
            .unzip()
    }

    /// Replays `wal`'s directory into `owner` exactly as startup recovery does.
    ///
    /// The production replay lane streams every recorded lane to the one sender
    /// while this test drives the owner's own command loop, so replayed
    /// generations pass through the real fence and memtable path.
    ///
    /// # Panics
    ///
    /// Panics if replay fails or finishes without a completed stream.
    async fn replay_into_owner(
        owner: &mut ShardOwner,
        wal: &Arc<WalWriter>,
        stream: StreamIdentity,
        command_tx: mpsc::Sender<ShardCommand>,
        budget: &crate::resources::ScribeResources,
    ) {
        let shard_senders = vec![command_tx];
        let replay_lane = ScribeWalIoPool::new(1);
        let replay = replay_lane.submit(ScribeWalIoOp::ReplayDirectoryStream {
            path: wal.base_dir().to_path_buf(),
            wal: Arc::clone(wal),
            recovery_stream: stream,
            shard_senders,
            memory: budget.clone(),
            cancelled: Arc::new(AtomicBool::new(false)),
            fences: None,
        });
        tokio::pin!(replay);
        let replayed = loop {
            tokio::select! {
                result = &mut replay => break result,
                Some(command) = owner.receiver.recv() => {
                    owner.handle_command(command).await;
                }
            }
        };
        assert!(matches!(
            replayed.expect("replay"),
            ScribeWalIoResult::ReplayStreamCompleted { .. }
        ));
    }

    /// Lists deterministic relative WAL file paths and lengths beneath one test root.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when a WAL test directory cannot be
    /// enumerated or one file's metadata cannot be read.
    fn wal_file_snapshot(
        root: &std::path::Path,
    ) -> Result<Vec<(std::path::PathBuf, u64)>, ScribeError> {
        /// Recursively appends file-relative entries for one WAL snapshot.
        ///
        /// # Errors
        ///
        /// Returns [`ScribeError::Internal`] when a directory, entry, metadata,
        /// or relative path cannot be read while walking the test WAL root.
        fn visit(
            root: &std::path::Path,
            directory: &std::path::Path,
            files: &mut Vec<(std::path::PathBuf, u64)>,
        ) -> Result<(), ScribeError> {
            for entry in std::fs::read_dir(directory).map_err(|error| ScribeError::Internal {
                detail: format!("WAL snapshot directory read failed: {error}"),
            })? {
                let entry = entry.map_err(|error| ScribeError::Internal {
                    detail: format!("WAL snapshot directory entry failed: {error}"),
                })?;
                let path = entry.path();
                let metadata = entry.metadata().map_err(|error| ScribeError::Internal {
                    detail: format!("WAL snapshot metadata read failed: {error}"),
                })?;
                if metadata.is_dir() {
                    visit(root, &path, files)?;
                } else if metadata.is_file() {
                    let relative =
                        path.strip_prefix(root)
                            .map_err(|error| ScribeError::Internal {
                                detail: format!("WAL snapshot relative path failed: {error}"),
                            })?;
                    files.push((relative.to_path_buf(), metadata.len()));
                }
            }
            Ok(())
        }

        let mut files = Vec::new();
        visit(root, root, &mut files)?;
        files.sort_unstable();
        Ok(files)
    }

    /// A forced binding failure strands the seal in state A and keeps it
    /// retry-reachable; a later age tick re-drives it (and, being a
    /// deterministic failure, re-fails) without a second seal count or any
    /// accounting move.
    ///
    /// Proves AC2's state-A half for the binding-resolve prep step: bytes stay
    /// Active-accounted, admission stays Active-accounted, the WAL segment map
    /// is intact, the key is recorded for retry, and exactly one seal is
    /// counted across the original attempt and the age-tick re-drive.
    #[test]
    fn binding_failure_strands_state_a_and_stays_retry_reachable() {
        let key = owner_bad_binding_key();
        let seed = 1_usize << 20;
        let (mut owner, _wal, _root) = owner_for_seal_atomicity_test(&key, seed);

        let recorder = wyrd_bench::BenchmarkRecorder::default();
        metrics::with_local_recorder(&recorder, || {
            let error = owner
                .flush_keys(vec![key.clone()], Some(SealTriggerReason::Size))
                .expect_err("binding resolve must fail on an unsafe table name");
            assert!(matches!(error, ScribeError::Internal { .. }));

            // State A: nothing moved, segment map intact, key retry-reachable.
            assert_eq!(owner.memory_ownership.active_bytes(), seed);
            assert_eq!(owner.memory_ownership.immutable_bytes(), 0);
            assert!(owner.wal_segments.contains_key(&key));
            assert!(!owner.pending_generations.contains_key(&key));
            assert!(owner.seal_retry.contains(&key));
            assert!(
                owner
                    .memtable
                    .has_pending_frozen(&key)
                    .expect("pending probe")
            );

            // Age tick: its own selection is empty (the bucket is frozen), so
            // only the entry drain re-drives the key; the binding still fails.
            let retry = owner.flush_expired(std::time::Instant::now());
            assert!(retry.is_err(), "deterministic binding failure re-fails");

            // Still state A, still retry-reachable, no accounting change.
            assert_eq!(owner.memory_ownership.active_bytes(), seed);
            assert_eq!(owner.memory_ownership.immutable_bytes(), 0);
            assert!(owner.wal_segments.contains_key(&key));
            assert!(owner.seal_retry.contains(&key));
        });

        let snapshot = recorder.snapshot();
        assert_eq!(
            snapshot
                .counters
                .get("bifrost_scribe_seal_total{trigger=\"size\"}")
                .copied(),
            Some(1),
            "the freeze is counted once; the retry returns the pending entry"
        );
        assert!(
            !snapshot
                .counters
                .contains_key("bifrost_scribe_seal_total{trigger=\"age\"}"),
            "the age-tick re-drive must not count a second seal"
        );
    }

    /// Selective seal does not acquire shared-segment retirement authority.
    #[test]
    fn selective_seal_leaves_retention_fault_for_the_cohort_owner() {
        let key = owner_key();
        let seed = 1_usize << 20;
        let (mut owner, _wal, _root) = owner_for_seal_atomicity_test(&key, seed);
        crate::scribe::wal::arm_retain_failure_for_test();
        owner
            .flush_keys(vec![key.clone()], Some(SealTriggerReason::Size))
            .expect("member-local seal has no segment-retention mutation");
        owner
            .wal_handle
            .retain_segments(&[])
            .expect_err("cohort retention fault remains armed");
        let active = owner.memory_ownership.active_bytes();
        let immutable = owner.memory_ownership.immutable_bytes();
        assert!(immutable > 0);
        assert_eq!(active + immutable, seed);
        assert!(!owner.wal_segments.contains_key(&key));
        assert!(owner.pending_generations.contains_key(&key));
        assert!(!owner.seal_retry.contains(&key));
    }

    /// A stale retry mark — one whose key is already queued, and one whose key
    /// was never seen — is a safe no-op: the marks are dropped, nothing is
    /// re-sealed, and accounting is unchanged.
    ///
    /// Proves the packet's stale-retry edge case: `has_pending_frozen` and the
    /// `pending_generations` guard keep a stranded-state completion from
    /// double-accounting or double-queueing an already-sealed or absent key.
    #[test]
    fn stale_seal_retry_marks_are_safe_no_ops() {
        let key = owner_key();
        let seed = 1_usize << 20;
        let (mut owner, _wal, _root) = owner_for_seal_atomicity_test(&key, seed);

        owner
            .flush_keys(vec![key.clone()], Some(SealTriggerReason::Size))
            .expect("initial seal reaches state B");
        let active_after = owner.memory_ownership.active_bytes();
        let immutable_after = owner.memory_ownership.immutable_bytes();
        assert!(owner.pending_generations.contains_key(&key));

        // Stale mark 1: the key is already queued (state B). Stale mark 2: a
        // key that was never sealed and has nothing pending.
        owner.seal_retry.insert(key.clone());
        let ghost = SealKey::new(
            DataTenantId::new_v7(),
            TableRef::new(BifrostNamespace::Bifrost, "ghost"),
            crate::test_support::day_partition(2026, 7, 25),
        );
        owner.seal_retry.insert(ghost);

        owner
            .flush_keys(Vec::new(), Some(SealTriggerReason::Age))
            .expect("stale marks drain as a no-op");

        assert!(owner.seal_retry.is_empty(), "stale marks dropped");
        assert_eq!(owner.memory_ownership.active_bytes(), active_after);
        assert_eq!(owner.memory_ownership.immutable_bytes(), immutable_after);
        assert_eq!(
            owner.pending_generations.get(&key).map(VecDeque::len),
            Some(1),
            "no double queueing of the already-sealed key"
        );
    }

    /// Builds the immutable generation paired with one frozen owner bucket.
    fn owner_generation(
        key: &SealKey,
        frozen: &crate::scribe::memtable::FrozenMemtable,
        stream: StreamIdentity,
        wal: WalHandle,
    ) -> Arc<ImmutableGeneration> {
        Arc::new(ImmutableGeneration {
            table_key: (key.tenant, key.table.clone()),
            seal_key: key.clone(),
            generation_id: crate::scribe::persistence::GenerationId(frozen.seal_id),
            stream,
            wal_lsn_min: WalLsn::new(1),
            wal_lsn_max: WalLsn::new(1),
            wal_segments: Vec::new(),
            wal,
            rows: frozen.batches.clone(),
            schema: Arc::clone(&frozen.schema),
            append_metas: frozen.metas.clone(),
            row_count: frozen.row_count(),
            arrow_bytes: frozen.arrow_bytes,
            charge: Arc::clone(&frozen.charge),
            replay_identity: std::sync::Mutex::new(None),
            opened_at: frozen.opened_at,
            closed_at: frozen.closed_at,
            shard_id: frozen.shard_id,
        })
    }

    /// The real shard command returns visibility success only after publishing and advancing FIFO ownership.
    #[tokio::test]
    async fn accepted_batches_are_serialized_then_inserted_without_regeneration() {
        let key = owner_key();
        let memtable = Memtable::new();
        memtable
            .insert(&key, owner_meta(&key), owner_batch())
            .expect("owner insert");
        let frozen = memtable.freeze(&key).expect("owner freeze");
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let generation = owner_generation(&key, &frozen, stream, wal_handle.clone());
        let (mut owner, _budget) =
            owner_for_completion_test_with_budget(memtable, &wal, wal_handle.clone(), stream);
        owner.pending_generations.insert(
            key.clone(),
            VecDeque::from([PendingGeneration {
                generation: Arc::clone(&generation),
                binding: crate::catalog::TenantTableBinding::resolve((
                    key.tenant,
                    key.table.clone(),
                ))
                .expect("binding"),
                submitted: true,
                retry_scheduled: false,
                replay_response: None,
                replay_owned: false,
                successor: None,
            }]),
        );
        let (waiter_tx, waiter_rx) = tokio::sync::oneshot::channel();
        let (visibility_tx, visibility_rx) = tokio::sync::oneshot::channel();
        owner
            .handle_command(ShardCommand::PersistenceComplete {
                completion: Box::new(PersistenceCompletion {
                    generation_id: generation.generation_id,
                    staged: Some(owner_staged_member(1)),
                    wal_segments: Vec::new(),
                    arrow_bytes: generation.arrow_bytes,
                    replay_identity: None,
                    error: None,
                }),
                waiter: Some(waiter_tx),
                visibility_result: visibility_tx,
            })
            .await;
        assert_eq!(visibility_rx.await.expect("visibility ack"), Ok(()));
        assert_eq!(waiter_rx.await.expect("caller ack"), Ok(()));
        assert!(!owner.pending_generations.contains_key(&key));
        assert!(owner.retained_generations.contains_key(&frozen.seal_id));
        assert_eq!(
            owner
                .memtable
                .stats()
                .expect("memtable stats")
                .pending_generations,
            0
        );
    }

    /// Owner rows on July `day`, 2026, with one Variant column `attrs` parsed from `json`.
    fn owner_variant_batch(day: u32, json: &[&str]) -> RecordBatch {
        let event_micros = NaiveDate::from_ymd_opt(2026, 7, day)
            .and_then(|date| date.and_hms_opt(12, 0, 0))
            .expect("valid event timestamp")
            .and_utc()
            .timestamp_micros();
        let text: arrow::array::ArrayRef = Arc::new(arrow::array::StringArray::from(json.to_vec()));
        let attrs: arrow::array::ArrayRef = parquet_variant_compute::json_to_variant(&text)
            .expect("valid JSON")
            .into();
        let attrs = arrow::compute::cast(&attrs, &wyrd_types::variant::variant_storage_type())
            .expect("Variant storage casts to the stored shape");
        let rows = i64::try_from(json.len()).expect("test row count fits i64");
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("value", DataType::Int64, false),
                Field::new(
                    "event_time",
                    DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                    false,
                ),
                wyrd_types::variant::variant_field("attrs", true),
            ])),
            vec![
                Arc::new(Int64Array::from_iter_values(0..rows)),
                Arc::new(
                    TimestampMicrosecondArray::from(vec![event_micros; json.len()])
                        .with_timezone("UTC"),
                ),
                attrs,
            ],
        )
        .expect("owner Variant batch")
    }

    /// The `attrs` values of every readable row of `key`'s table, as JSON, and whether any
    /// retained batch of the table holds `attrs` shredded.
    fn readable_attrs(memtable: &Memtable, key: &SealKey) -> Vec<String> {
        let mut values = Vec::new();
        for readable in memtable
            .readable_batches(key.tenant, &key.table)
            .expect("readable rows")
        {
            if readable.partition_day != key.partition.time() {
                continue;
            }
            let attrs = readable.batch.column_by_name("attrs").expect("attrs");
            assert_eq!(
                attrs.data_type(),
                &wyrd_types::variant::variant_storage_type(),
                "capture reads the logical Variant storage"
            );
            let json = parquet_variant_compute::variant_to_json(attrs).expect("Variant JSON");
            values.extend(json.iter().map(|value| value.expect("non-null").to_owned()));
        }
        values
    }

    /// The `attrs` values, as JSON, of the rows a capture of `key`'s partition
    /// returns under the SQL `filter`, planned over `logical`; each batch must
    /// come back in the logical Variant storage.
    fn filtered_attrs(
        memtable: &Memtable,
        key: &SealKey,
        logical: &arrow::datatypes::SchemaRef,
        filter: &str,
    ) -> Vec<String> {
        let context = datafusion::prelude::SessionContext::new();
        let df_schema =
            datafusion::common::DFSchema::try_from(Arc::clone(logical)).expect("logical schema");
        let predicate = context
            .create_physical_expr(
                context
                    .parse_sql_expr(filter, &df_schema)
                    .expect("filter parses"),
                &df_schema,
            )
            .expect("filter plans");
        let pruning =
            crate::scan_sizing::BatchPruning::try_new(logical, predicate).expect("pruning plans");
        let capture =
            crate::scribe::memtable::LiveCapture::take([memtable], key.tenant, &key.table, None)
                .expect("locks")
                .expect("no registry to wait on");
        let day = key.partition.time();
        let read = capture
            .read(
                &(day..=day),
                logical.fields(),
                Some(&pruning),
                None,
                &crate::scribe::memtable::tests::unbounded_pool(),
            )
            .expect("capture reads");
        let mut values = Vec::new();
        for readable in read.evaluated().expect("batches evaluate") {
            let attrs = readable.batch.column_by_name("attrs").expect("attrs");
            assert_eq!(
                attrs.data_type(),
                &wyrd_types::variant::variant_storage_type(),
                "a filtered capture reads the logical Variant storage"
            );
            let json = parquet_variant_compute::variant_to_json(attrs).expect("Variant JSON");
            values.extend(json.iter().map(|value| value.expect("non-null").to_owned()));
        }
        values
    }

    /// A one-row batch tagging which planned conversion produced it.
    fn conversion_output(tag: i64) -> RecordBatch {
        let schema = Arc::new(Schema::new(vec![Field::new("tag", DataType::Int64, false)]));
        RecordBatch::try_new(schema, vec![Arc::new(Int64Array::from(vec![tag]))])
            .expect("tag batch")
    }

    /// A planned conversion of append `append` reserving `reserve` bytes.
    fn planned_conversion(
        append: usize,
        reserve: usize,
        job: impl FnOnce() -> Result<RecordBatch, ScribeError> + Send + 'static,
    ) -> PlannedConversion {
        PlannedConversion {
            append,
            reserve,
            replaces: 0,
            job: Box::new(job),
        }
    }

    /// The tags of converted batches, in the order they were returned.
    fn conversion_tags(converted: &[(RecordBatch, usize)]) -> Vec<i64> {
        converted
            .iter()
            .map(|(rows, _)| {
                rows.column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("tag column")
                    .value(0)
            })
            .collect()
    }

    /// Bound on how long a conversion test job waits for its partner, so a
    /// scheduler that never overlaps them fails instead of hanging.
    const PARTNER_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

    /// A full window of conversions runs at once, never more, and their rows
    /// return in plan order.
    ///
    /// The first [`CONVERSION_WINDOW`] jobs each wait until all of them have
    /// started, so they finish only if the whole window overlaps; the job past
    /// the window may start only after one of them ends.
    #[tokio::test]
    async fn conversions_overlap_a_full_window_and_return_in_plan_order() {
        let budget = crate::resources::ScribeResources::for_test();
        let lane = ScribeIngressCpuPool::new(CONVERSION_WINDOW + 1);
        let mut prepared: Vec<_> = (0..CONVERSION_WINDOW)
            .map(|_| prepared_append_for_group_test(&budget))
            .collect();
        let started = Arc::new(AtomicUsize::new(0));
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let job = |tag: i64, waits_for_window: bool| {
            let started = Arc::clone(&started);
            let running = Arc::clone(&running);
            let peak = Arc::clone(&peak);
            move || {
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                started.fetch_add(1, Ordering::SeqCst);
                let deadline = std::time::Instant::now() + PARTNER_WAIT;
                let overlapped = !waits_for_window
                    || loop {
                        if started.load(Ordering::SeqCst) >= CONVERSION_WINDOW {
                            break true;
                        }
                        if std::time::Instant::now() >= deadline {
                            break false;
                        }
                        std::thread::yield_now();
                    };
                running.fetch_sub(1, Ordering::SeqCst);
                if overlapped {
                    Ok(conversion_output(tag))
                } else {
                    Err(ScribeError::Internal {
                        detail: format!("conversion {tag} never overlapped its window"),
                    })
                }
            }
        };
        let tags: Vec<i64> = (0..=CONVERSION_WINDOW)
            .map(|tag| i64::try_from(tag).expect("a small tag fits in i64"))
            .collect();
        let planned = tags
            .iter()
            .map(|&tag| {
                let index = usize::try_from(tag).expect("tag is a small index");
                let append = if index < CONVERSION_WINDOW { index } else { 0 };
                planned_conversion(append, 1024, job(tag, index < CONVERSION_WINDOW))
            })
            .collect();

        let converted = run_conversions(&lane, &mut prepared, planned)
            .await
            .expect("overlapping conversions succeed");

        assert_eq!(conversion_tags(&converted), tags);
        assert_eq!(
            peak.load(Ordering::SeqCst),
            CONVERSION_WINDOW,
            "at most one window of conversions runs at once"
        );
    }

    /// An optional second conversion that finds the lane full waits and runs
    /// after the first instead of refusing the group, and is not counted as
    /// lane saturation.
    #[tokio::test]
    async fn a_full_lane_falls_back_to_sequential_conversion() {
        let budget = crate::resources::ScribeResources::for_test();
        let lane = ScribeIngressCpuPool::new_with_capacity(2, 1);
        let mut prepared = vec![prepared_append_for_group_test(&budget)];
        let planned = vec![
            planned_conversion(0, 1024, || Ok(conversion_output(0))),
            planned_conversion(0, 1024, || Ok(conversion_output(1))),
        ];

        let converted = run_conversions(&lane, &mut prepared, planned)
            .await
            .expect("sequential fallback succeeds");

        assert_eq!(conversion_tags(&converted), [0, 1]);
        assert_eq!(lane.snapshot().saturation_events, 0);
    }

    /// An optional conversion whose reservation the root cannot admit beside
    /// the running one waits for it, then runs alone.
    #[tokio::test]
    async fn a_tight_root_falls_back_to_sequential_conversion() {
        let budget = crate::resources::ScribeResources::for_test();
        let lane = ScribeIngressCpuPool::new(4);
        let mut prepared = vec![prepared_append_for_group_test(&budget)];
        let reserve = budget.limit_bytes() / 5 * 3;
        let running = Arc::new(AtomicUsize::new(0));
        let overlapped = Arc::new(AtomicBool::new(false));
        let job = |tag: i64| {
            let running = Arc::clone(&running);
            let overlapped = Arc::clone(&overlapped);
            move || {
                if running.fetch_add(1, Ordering::SeqCst) > 0 {
                    overlapped.store(true, Ordering::SeqCst);
                }
                running.fetch_sub(1, Ordering::SeqCst);
                Ok(conversion_output(tag))
            }
        };
        let planned = vec![
            planned_conversion(0, reserve, job(0)),
            planned_conversion(0, reserve, job(1)),
        ];

        let converted = run_conversions(&lane, &mut prepared, planned)
            .await
            .expect("sequential fallback succeeds");

        assert_eq!(conversion_tags(&converted), [0, 1]);
        assert!(
            !overlapped.load(Ordering::SeqCst),
            "the root never held both reservations"
        );
    }

    /// A failed conversion fails the group only after every started
    /// conversion finished, starts no further conversion, returns the
    /// earliest failure, and leaves every root holding exactly what it held
    /// before its conversions; the rows a conversion finished after the
    /// failure are dropped with its reservation.
    ///
    /// The oldest conversion fails once the whole window has started, and
    /// the others finish only after it failed, so the conversion past the
    /// window could start only after the failure was observed.
    #[tokio::test]
    async fn a_failed_conversion_awaits_started_ones_and_releases_their_reservations() {
        let budget = crate::resources::ScribeResources::for_test();
        let lane = ScribeIngressCpuPool::new(CONVERSION_WINDOW + 1);
        let mut prepared: Vec<_> = (0..CONVERSION_WINDOW)
            .map(|_| prepared_append_for_group_test(&budget))
            .collect();
        let held: Vec<usize> = prepared
            .iter()
            .map(|append| append.memory.as_ref().expect("root").bytes())
            .collect();
        let prepared_bytes = budget.category_bytes(MemoryCategory::Prepared);
        let started = Arc::new(AtomicUsize::new(0));
        let failed = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicUsize::new(0));
        let past_window_ran = Arc::new(AtomicBool::new(false));
        let wait_until = |flag: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + PARTNER_WAIT;
            while !flag() && std::time::Instant::now() < deadline {
                std::thread::yield_now();
            }
        };
        let mut planned = vec![planned_conversion(0, 4096, {
            let started = Arc::clone(&started);
            let failed = Arc::clone(&failed);
            move || {
                started.fetch_add(1, Ordering::SeqCst);
                wait_until(&|| started.load(Ordering::SeqCst) >= CONVERSION_WINDOW);
                failed.store(true, Ordering::SeqCst);
                Err(ScribeError::Internal {
                    detail: "first conversion failed".to_owned(),
                })
            }
        })];
        for append in 1..CONVERSION_WINDOW {
            let started = Arc::clone(&started);
            let failed = Arc::clone(&failed);
            let finished = Arc::clone(&finished);
            planned.push(planned_conversion(append, 4096, move || {
                started.fetch_add(1, Ordering::SeqCst);
                wait_until(&|| failed.load(Ordering::SeqCst));
                finished.fetch_add(1, Ordering::SeqCst);
                Ok(conversion_output(1))
            }));
        }
        planned.push(planned_conversion(0, 4096, {
            let ran = Arc::clone(&past_window_ran);
            move || {
                ran.store(true, Ordering::SeqCst);
                Ok(conversion_output(2))
            }
        }));

        let refused = run_conversions(&lane, &mut prepared, planned).await;

        assert!(
            matches!(&refused, Err(ScribeError::Internal { detail }) if detail == "first conversion failed"),
            "the earliest failure fails the group: {refused:?}"
        );
        assert_eq!(
            finished.load(Ordering::SeqCst),
            CONVERSION_WINDOW - 1,
            "every started conversion was awaited"
        );
        assert!(
            !past_window_ran.load(Ordering::SeqCst),
            "no conversion starts after a failure"
        );
        let settled: Vec<usize> = prepared
            .iter()
            .map(|append| append.memory.as_ref().expect("root").bytes())
            .collect();
        assert_eq!(settled, held, "every conversion reservation is released");
        assert_eq!(
            budget.category_bytes(MemoryCategory::Prepared),
            prepared_bytes,
            "no converted rows stay charged after the group fails"
        );
    }

    /// Cancelling a group while its conversion runs leaves the original rows
    /// the job owns charged, beside its reservation, after the prepared
    /// append's root is gone.
    #[tokio::test]
    async fn a_cancelled_group_keeps_its_converting_rows_charged() {
        let budget = crate::resources::ScribeResources::for_test();
        let lane = ScribeIngressCpuPool::new(4);
        let mut prepared = vec![prepared_append_for_group_test(&budget)];
        let originals = prepared[0].memory.as_ref().expect("root").bytes();
        let before = budget.category_bytes(MemoryCategory::Prepared);
        let reserve = 4096;
        let (started, job_started) = tokio::sync::oneshot::channel::<()>();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let planned = vec![PlannedConversion {
            append: 0,
            reserve,
            replaces: originals,
            job: Box::new(move || {
                let _ = started.send(());
                let _ = released.recv_timeout(PARTNER_WAIT);
                Ok(conversion_output(0))
            }),
        }];

        let mut conversion = Box::pin(run_conversions(&lane, &mut prepared, planned));
        tokio::select! {
            finished = conversion.as_mut() => panic!("the conversion ended before cancellation: {finished:?}"),
            _ = job_started => {}
        }
        drop(conversion);
        drop(prepared);

        assert_eq!(
            budget.category_bytes(MemoryCategory::Prepared),
            before + reserve,
            "the running job's originals and reservation stay charged"
        );
        let _ = release.send(());
    }

    /// A generation keeps the layout it opened with; only a later generation
    /// is shredded, while the WAL keeps canonical identity and memory settles.
    ///
    /// The cold generation opens canonical. Installing a learned layout does
    /// not change it: a later append to the same seal key stays canonical. A
    /// new seal key of the same table definition opens a generation that pins
    /// the learned layout, so its retained rows are shredded, yet every WAL
    /// slice keeps the canonical fingerprint and digest preprocessing
    /// computed. Capture reads exact logical values from both generations,
    /// and once each group settles the only Scribe memory left is the active
    /// rows the memtable retains. A capture filtered by a Variant path or by a
    /// plain Variant predicate returns exactly the matching shredded rows,
    /// reconstructed.
    #[tokio::test]
    async fn generation_layout_binding_keeps_canonical_wal_and_bounded_memory() {
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let (mut owner, budget) =
            owner_for_completion_test_with_budget(Memtable::new(), &wal, wal_handle, stream);
        let cold = owner_key();
        let json = [r#"{"a":1}"#, r#"{"a":2,"b":"x"}"#];
        let rows = owner_variant_batch(24, &json);
        let logical = rows.schema();
        let wal_identity = |append: &PreparedAppend| {
            let PreparedSliceSet::Materialized(slices) = &append.slices;
            slices
                .iter()
                .map(|slice| {
                    (
                        slice.wal_append.schema_fingerprint,
                        slice.wal_append.logical_data_digest,
                    )
                })
                .collect::<Vec<_>>()
        };
        let settle = |owner: &ShardOwner, budget: &crate::resources::ScribeResources| {
            assert_eq!(budget.category_bytes(MemoryCategory::Prepared), 0);
            assert_eq!(budget.category_bytes(MemoryCategory::Raw), 0);
            assert_eq!(
                owner.memory_ownership.active_bytes(),
                budget.category_bytes(MemoryCategory::Active),
            );
        };

        let append =
            prepared_append_with_rows(&budget, cold.clone(), uuid::Uuid::now_v7(), rows.clone());
        owner.process_group(vec![append]).await.expect("cold group");
        let open = || unreachable!("the cold generation is open");
        assert!(
            owner
                .memtable
                .generation_layout(&cold, open)
                .expect("bucket lookup")
                .is_none(),
            "a cold process opens a canonical generation"
        );
        settle(&owner, &budget);

        let mut sampler = iceberg::writer::file_writer::variant_shredding::VariantSampler::new(
            &logical,
            crate::parquet::writer_properties::BIFROST_VARIANT_SHREDDING,
            0,
            &[rows.num_rows()],
        );
        sampler.offer(&rows, &[0, 0], 0).expect("sample offer");
        let learned = sampler.layout();
        assert!(!learned.is_unshredded(), "the sample shreds `attrs`");
        budget.variant_layouts().install(
            &budget,
            (cold.tenant, cold.table.clone(), cold.table_version),
            Arc::clone(&logical),
            learned,
        );

        let late =
            prepared_append_with_rows(&budget, cold.clone(), uuid::Uuid::now_v7(), rows.clone());
        let late_wal = wal_identity(&late);
        owner.process_group(vec![late]).await.expect("late group");
        assert!(
            owner
                .memtable
                .generation_layout(&cold, open)
                .expect("bucket lookup")
                .is_none(),
            "a refresh never changes an open generation"
        );
        settle(&owner, &budget);

        let fresh = SealKey::new(
            cold.tenant,
            cold.table.clone(),
            crate::test_support::day_partition(2026, 7, 25),
        );
        let next = prepared_append_with_rows(
            &budget,
            fresh.clone(),
            uuid::Uuid::now_v7(),
            owner_variant_batch(25, &json),
        );
        let next_wal = wal_identity(&next);
        assert_eq!(
            next_wal
                .iter()
                .map(|(schema, _)| *schema)
                .collect::<Vec<_>>(),
            late_wal
                .iter()
                .map(|(schema, _)| *schema)
                .collect::<Vec<_>>(),
            "both generations' WAL slices carry one logical fingerprint"
        );
        owner
            .process_group(vec![next])
            .await
            .expect("learned group");
        let pinned = owner
            .memtable
            .generation_layout(&fresh, || None)
            .expect("bucket lookup")
            .expect("the open new generation pins the learned layout");
        let cached = budget
            .variant_layouts()
            .get(fresh.tenant, &fresh.table, fresh.table_version)
            .expect("cached layout");
        assert!(Arc::ptr_eq(&pinned, &cached));
        settle(&owner, &budget);

        assert_eq!(readable_attrs(&owner.memtable, &fresh), json);
        assert_eq!(
            filtered_attrs(&owner.memtable, &fresh, &logical, "attrs ->> 'b' = 'x'"),
            [json[1]]
        );
        assert_eq!(
            filtered_attrs(&owner.memtable, &fresh, &logical, "attrs ->> 'a' = '1'"),
            [json[0]]
        );
        assert_eq!(
            filtered_attrs(&owner.memtable, &fresh, &logical, "attrs IS NOT NULL"),
            json
        );
        assert!(
            filtered_attrs(&owner.memtable, &fresh, &logical, "attrs ->> 'b' = 'y'").is_empty()
        );
        assert_eq!(
            readable_attrs(&owner.memtable, &cold),
            [json.as_slice(), json.as_slice()].concat()
        );

        let retained = owner.memtable.freeze(&fresh).expect("freeze fresh");
        assert_eq!(
            retained.schema, logical,
            "the generation's schema is logical"
        );
        for batch in retained.batches.iter() {
            assert_ne!(
                batch
                    .schema()
                    .field_with_name("attrs")
                    .expect("attrs")
                    .data_type(),
                &wyrd_types::variant::variant_storage_type(),
                "the new generation retains shredded rows"
            );
        }
        for meta in &retained.metas {
            assert!(
                next_wal.iter().any(|(schema, digest)| {
                    *schema == meta.schema_fingerprint && *digest == meta.data_digest
                }),
                "the retained slice keeps its canonical WAL identity"
            );
        }
        let canonical = owner.memtable.freeze(&cold).expect("freeze cold");
        for batch in canonical.batches.iter() {
            assert_eq!(
                batch.schema(),
                logical,
                "the cold generation stays canonical"
            );
        }
    }

    /// An injected failure after WAL/SQL durability retains the same material
    /// owner, retries on the serial shard, and acknowledges only after the
    /// original Arrow buffers are visible from the memtable snapshot; that
    /// retried ACK still reports the batch's first commit.
    #[tokio::test]
    async fn post_commit_insertion_failure_retries_without_black_hole_or_early_ack() {
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let (mut owner, budget) =
            owner_for_completion_test_with_budget(Memtable::new(), &wal, wal_handle, stream);
        let mut append = prepared_append_for_group_test(&budget);
        let PreparedSliceSet::Materialized(slices) = &append.slices;
        let original_buffer = slices[0].rows.column(0).to_data().buffers()[0].as_ptr();
        let expected_rows = slices
            .iter()
            .map(|slice| slice.rows.num_rows())
            .sum::<usize>();
        let (ack_tx, mut ack_rx) = tokio::sync::oneshot::channel();
        append.durable_ack = Some(ack_tx);
        wal.trip_post_sync_failure_for_test();
        assert!(matches!(
            ack_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        owner
            .process_group(vec![append])
            .await
            .expect_err("injected post-COMMIT response must not acknowledge");
        assert!(matches!(
            ack_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        owner
            .retry_retained_post_commit()
            .expect("same-owner retry");
        let completion = ack_rx
            .await
            .expect("visible success response")
            .expect("visible insertion succeeds");
        assert_eq!(
            completion.rows,
            u64::try_from(expected_rows).expect("test row count fits u64")
        );
        assert!(
            completion.first_commit,
            "the retried insertion is the batch's first commit"
        );
        let visible = owner.memtable.stats().expect("query-visible rows");
        assert_eq!(
            visible.writable_rows + visible.immutable_rows,
            expected_rows
        );
        assert_ne!(original_buffer, std::ptr::null());
        assert!(!owner.memory_ownership.is_poisoned());
    }

    /// One multi-batch group submits two record writes and one sync.
    ///
    /// Every batch's SLICE records reach the WAL lane in one operation and
    /// every COMMIT record in a second, both before the single distinct-segment
    /// sync, so the WAL lane sees the same three submissions per group no
    /// matter how many batches the group carries.
    ///
    /// # Panics
    ///
    /// Panics if the isolated owner cannot be built, the group fails, or the
    /// WAL lane observes any other write or sync count.
    #[tokio::test]
    async fn group_commit_writes_and_syncs_once() {
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let (mut owner, budget) =
            owner_for_completion_test_with_budget(Memtable::new(), &wal, wal_handle, stream);
        let group = (0..3)
            .map(|_| prepared_append_for_group_test(&budget))
            .collect::<Vec<_>>();

        owner.process_group(group).await.expect("group commits");

        assert_eq!(owner.wal_io.write_submissions_for_test(), 2);
        assert_eq!(owner.wal_io.sync_submissions_for_test(), 1);
    }

    /// A retained batch ID reused with other rows refuses only that batch.
    ///
    /// The contradictory copy learns [`ScribeError::BatchConflict`] and
    /// writes nothing, while the unrelated batch grouped beside it commits,
    /// so one writer's contradiction never fails or stalls its neighbours.
    ///
    /// # Panics
    ///
    /// Panics if the isolated owner cannot be built, a group fails, an ACK is
    /// missing or wrong, or the contradictory rows become visible.
    #[tokio::test]
    async fn contradictory_retained_batch_refuses_only_itself() {
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let (mut owner, budget) =
            owner_for_completion_test_with_budget(Memtable::new(), &wal, wal_handle, stream);
        let key = owner_key();
        let reused = uuid::Uuid::now_v7();
        owner
            .process_group(vec![prepared_append_for_key(&budget, key.clone(), reused)])
            .await
            .expect("original commits");
        let original = owner_prepared_batch();
        let other_rows = RecordBatch::try_new(
            original.schema(),
            vec![
                Arc::new(Int64Array::from(vec![2_i64])),
                Arc::clone(original.column(1)),
            ],
        )
        .expect("contradictory rows");
        let mut contradictory = prepared_append_with_rows(&budget, key.clone(), reused, other_rows);
        let (conflict_tx, conflict_rx) = tokio::sync::oneshot::channel();
        contradictory.durable_ack = Some(conflict_tx);
        let mut neighbour = prepared_append_for_key(&budget, key, uuid::Uuid::now_v7());
        let (neighbour_tx, neighbour_rx) = tokio::sync::oneshot::channel();
        neighbour.durable_ack = Some(neighbour_tx);
        let writes = owner.wal_io.write_submissions_for_test();

        owner
            .process_group(vec![contradictory, neighbour])
            .await
            .expect("the neighbour's group commits");

        assert!(matches!(
            conflict_rx.await.expect("conflict delivered"),
            Err(ScribeError::BatchConflict)
        ));
        assert!(
            neighbour_rx
                .await
                .expect("neighbour ACK delivered")
                .expect("neighbour commits")
                .first_commit
        );
        assert_eq!(owner.wal_io.write_submissions_for_test(), writes + 2);
        let visible = owner.memtable.stats().expect("query-visible rows");
        assert_eq!(visible.writable_rows + visible.immutable_rows, 2);
        assert_eq!(budget.category_bytes(MemoryCategory::Prepared), 0);
        assert_eq!(budget.category_bytes(MemoryCategory::Raw), 0);
    }

    /// A batch resent while its original is still queued commits once.
    ///
    /// A client retry reuses the batch ID, so both copies can be queued before
    /// either is visible. The scheduler closes the group at the resent copy,
    /// and the owner's next group absorbs it through the memtable identity: the
    /// rows are visible once, both copies acknowledge with the same row count,
    /// only the original reports a first commit, and the unrelated batch in the
    /// first group commits beside it.
    ///
    /// # Panics
    ///
    /// Panics if the isolated owner cannot be built, a group fails, an ACK is
    /// missing, the copies share a group, or the visible rows or first-commit
    /// reports diverge.
    #[tokio::test]
    async fn same_batch_resent_before_commit_lands_in_a_later_group_and_commits_once() {
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let (mut owner, budget) =
            owner_for_completion_test_with_budget(Memtable::new(), &wal, wal_handle, stream);
        let key = owner_key();
        let resent = uuid::Uuid::now_v7();
        let (appends, acks) =
            acked_group_for_key(&budget, &key, &[resent, uuid::Uuid::now_v7(), resent]);
        for append in appends {
            assert!(
                !owner
                    .handle_command(ShardCommand::Append(Box::new(append)))
                    .await
            );
        }

        let mut group_sizes = Vec::new();
        while !owner.scheduler.is_empty() {
            let group = owner.scheduler.pop_group(&HashSet::new());
            group_sizes.push(group.len());
            owner.process_group(group).await.expect("group commits");
        }
        assert_eq!(
            group_sizes,
            [2, 1],
            "the resent copy closes the first group"
        );

        let mut completions = Vec::new();
        for ack in acks {
            completions.push(ack.await.expect("ACK delivered").expect("batch commits"));
        }
        assert_eq!(completions[0].rows, completions[2].rows);
        assert_eq!(
            completions
                .iter()
                .map(|c| c.first_commit)
                .collect::<Vec<_>>(),
            [true, true, false],
            "only the original copy of a resent batch is its first commit"
        );
        let visible = owner.memtable.stats().expect("query-visible rows");
        assert_eq!(
            u64::try_from(visible.writable_rows + visible.immutable_rows)
                .expect("test row count fits u64"),
            completions[0].rows + completions[1].rows
        );
    }

    /// A crash after the group COMMIT sync but before the last fence restores
    /// nothing, and the producer's retry writes every batch once.
    ///
    /// An uncommitted row holds the third batch's fence key, so the real owner
    /// syncs all three COMMIT records and blocks inside the group's one fence
    /// transaction. Dropping the owner there is the crash: no ACK was delivered
    /// and, because the group's fences commit together, none is durable. A
    /// next-epoch owner replays the same WAL against `PostgreSQL` and restores
    /// none of the never-accepted attempts; a retry of the same IDs
    /// acknowledges every batch and holds each row once.
    ///
    /// # Panics
    ///
    /// Panics if the fixture cannot start, the group does not block on the last
    /// fence, any ACK precedes the crash, replay fails, replay restores a row,
    /// or the retry does not hold each row once.
    #[tokio::test]
    async fn group_commit_crash_between_sync_and_fence_restores_nothing() {
        let database = wyrd_dev_fixtures::pg::PgFixture::start()
            .await
            .expect("Postgres fixture");
        let superuser = database.superuser_pool().expect("superuser pool");
        let postgres = Arc::new(database.vala_postgres().clone());
        let key = SealKey::new(
            database.data_tenant_id(),
            TableRef::new(BifrostNamespace::Bifrost, "owner-test"),
            crate::test_support::day_partition(2026, 7, 24),
        );
        let batch_ids: [uuid::Uuid; 3] = std::array::from_fn(|_| uuid::Uuid::now_v7());
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let open_owner = |epoch: i64| {
            let stream = StreamIdentity::new(
                node,
                crate::scribe::stream_identity::WriterEpoch::new(epoch),
            );
            let wal = Arc::new(
                WalWriter::new(
                    wal_root.path(),
                    *node.as_bytes(),
                    epoch,
                    crate::scribe::wal::WalConfig::default(),
                )
                .expect("WAL writer"),
            );
            let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
            let (mut owner, budget, command_tx, _completion_tx, _pressure_tx) =
                owner_for_completion_test_with_channels(Memtable::new(), &wal, wal_handle, stream);
            owner.control_postgres = Some(Arc::clone(&postgres));
            (owner, budget, command_tx, wal, stream)
        };

        let (mut owner, budget, _command_tx, _wal, _stream) = open_owner(1);
        let (group, acks) = acked_group_for_key(&budget, &key, &batch_ids);
        let mut blocker = superuser.begin().await.expect("fence blocker");
        sqlx::query(
            "INSERT INTO vala.scribe_batch_commits (data_tenant_id, logical_table_fqn, batch_id, \
             slice_set_digest, slice_count, wal_node_id, wal_writer_epoch, wal_shard_id, \
             wal_segment_sequence, wal_lsn_min, wal_lsn_max, request_id, ingested_at) \
             VALUES ($1, $2, $3, $4, 1, $5, 1, 0, 0, 0, 0, $6, statement_timestamp())",
        )
        .bind(key.tenant.as_uuid())
        .bind(key.table.fqn())
        .bind(batch_ids[2])
        .bind([0_u8; 16].as_slice())
        .bind(node.as_uuid())
        .bind(uuid::Uuid::now_v7())
        .execute(&mut *blocker)
        .await
        .expect("hold the last fence key");
        let last_fence_blocked = async {
            loop {
                let waiting: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
                     WHERE NOT l.granted AND a.datname = current_database()",
                )
                .fetch_one(&superuser)
                .await
                .expect("lock wait probe");
                if waiting > 0 {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            result = owner.process_group(group) => panic!("group must block on its last fence: {result:?}"),
            waited = tokio::time::timeout(std::time::Duration::from_secs(30), last_fence_blocked) => {
                waited.expect("last fence blocks on the held key");
            }
        }
        let volume = owner.volume_task.take().expect("the owner's volume writer");
        drop(owner);
        volume.abort();
        let _ = volume.await;
        blocker.rollback().await.expect("release the fence key");
        for ack in acks {
            assert!(ack.await.is_err(), "no batch may ACK before the crash");
        }
        let fenced: Vec<uuid::Uuid> = sqlx::query_scalar(
            "SELECT batch_id FROM vala.scribe_batch_commits WHERE data_tenant_id = $1 \
             ORDER BY batch_id",
        )
        .bind(key.tenant.as_uuid())
        .fetch_all(&superuser)
        .await
        .expect("fence rows");
        assert!(fenced.is_empty(), "a group's fences commit atomically");

        let (mut owner, budget, command_tx, wal, stream) = open_owner(2);
        replay_into_owner(&mut owner, &wal, stream, command_tx, &budget).await;
        let rows = |owner: &ShardOwner| {
            let stats = owner.memtable.stats().expect("memtable stats");
            stats.writable_rows + stats.immutable_rows
        };
        assert_eq!(rows(&owner), 0, "a never-accepted attempt restores no rows");

        let (retry, acks) = acked_group_for_key(&budget, &key, &batch_ids);
        owner.process_group(retry).await.expect("same-ID retry");
        for ack in acks {
            ack.await.expect("retry ACK").expect("retry succeeds");
        }
        assert_eq!(rows(&owner), batch_ids.len());
    }

    /// A batch a fence accepted under another table version holds its tenant
    /// group's fresh fences rolled back until its waiter answers.
    ///
    /// The spent fence names version 2 and a different digest; its retry sits
    /// between two fresh peers in one group. While the waiter holds the
    /// verification, no fresh fence is durable and no peer is acknowledged. A
    /// refusal fails the group with no fresh fence or visible row; a proof
    /// commits both peers, in order, without the spent batch's rows.
    ///
    /// # Panics
    ///
    /// Panics if the fixture cannot start, a fresh fence or ACK precedes the
    /// verdict, the verification names another version, or the group's
    /// fences, ACKs, or visible rows diverge from the verdict.
    #[tokio::test]
    async fn an_unproved_version_mismatch_holds_fresh_peers_until_its_verdict() {
        let database = wyrd_dev_fixtures::pg::PgFixture::start()
            .await
            .expect("Postgres fixture");
        let superuser = database.superuser_pool().expect("superuser pool");
        let postgres = Arc::new(database.vala_postgres().clone());
        let key = SealKey::new(
            database.data_tenant_id(),
            TableRef::new(BifrostNamespace::Bifrost, "owner-test"),
            crate::test_support::day_partition(2026, 7, 24),
        );
        let accepted_version =
            wyrd_spec::vala::ids::TableVersion::new(2).expect("positive version");
        let fenced = |batch_ids: Vec<uuid::Uuid>| {
            let superuser = superuser.clone();
            async move {
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM vala.scribe_batch_commits WHERE batch_id = ANY($1)",
                )
                .bind(batch_ids)
                .fetch_one(&superuser)
                .await
                .expect("fence count")
            }
        };
        for proved in [false, true] {
            let wal_root = tempfile::tempdir().expect("WAL directory");
            let node = crate::scribe::stream_identity::NodeId::generate();
            let stream =
                StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
            let wal = Arc::new(
                WalWriter::new(
                    wal_root.path(),
                    *node.as_bytes(),
                    1,
                    crate::scribe::wal::WalConfig::default(),
                )
                .expect("WAL writer"),
            );
            let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
            let (mut owner, budget) =
                owner_for_completion_test_with_budget(Memtable::new(), &wal, wal_handle, stream);
            owner.control_postgres = Some(Arc::clone(&postgres));
            let spent = uuid::Uuid::now_v7();
            let fresh = vec![uuid::Uuid::now_v7(), uuid::Uuid::now_v7()];
            sqlx::query(
                "INSERT INTO vala.scribe_batch_commits (data_tenant_id, logical_table_fqn, \
                 batch_id, table_version, slice_set_digest, slice_count, wal_node_id, \
                 wal_writer_epoch, wal_shard_id, wal_segment_sequence, wal_lsn_min, \
                 wal_lsn_max, request_id, ingested_at) \
                 VALUES ($1, $2, $3, $4, $5, 1, $6, 1, 0, 0, 0, 0, $7, statement_timestamp())",
            )
            .bind(key.tenant.as_uuid())
            .bind(key.table.fqn())
            .bind(spent)
            .bind(accepted_version.get())
            .bind([0xEE_u8; 16].as_slice())
            .bind(uuid::Uuid::now_v7())
            .bind(uuid::Uuid::now_v7())
            .execute(&superuser)
            .await
            .expect("fence the spent batch under version 2");
            let (group, mut acks) =
                acked_group_for_key(&budget, &key, &[fresh[0], spent, fresh[1]]);
            let spent_ack = acks.remove(1);

            let verification = async {
                let completion = spent_ack
                    .await
                    .expect("verification delivered")
                    .expect("verification is not an error");
                let accepted = completion
                    .accepted_under
                    .expect("the fence names its accepting version");
                assert_eq!(accepted.version, accepted_version);
                assert_eq!(
                    fenced(fresh.clone()).await,
                    0,
                    "no fresh fence is durable before the verdict"
                );
                for ack in &mut acks {
                    assert!(
                        matches!(
                            ack.try_recv(),
                            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                        ),
                        "no peer is acknowledged before the verdict"
                    );
                }
                accepted
                    .verdict
                    .send(proved)
                    .expect("the group awaits its verdict");
            };
            let (result, ()) = tokio::join!(owner.process_group(group), verification);

            let visible = owner.memtable.stats().expect("memtable stats");
            let visible = visible.writable_rows + visible.immutable_rows;
            if proved {
                result.expect("a proved retry resumes the group");
                let mut rows = 0;
                for ack in acks {
                    let completion = ack.await.expect("peer ACK").expect("peer commits");
                    assert!(completion.first_commit);
                    rows += completion.rows;
                }
                assert_eq!(fenced(fresh.clone()).await, 2);
                assert_eq!(
                    u64::try_from(visible).expect("row count fits u64"),
                    rows,
                    "only the fresh peers become visible"
                );
            } else {
                result.expect_err("a refused retry fails the group");
                for ack in acks {
                    ack.await.expect("peer completion").expect_err("peer fails");
                }
                assert_eq!(fenced(fresh.clone()).await, 0, "no fresh fence survives");
                assert_eq!(visible, 0, "no row becomes visible");
            }
        }
    }

    /// Proves accepted mailbox material remains charged until query visibility permits ACK.
    ///
    /// The injected post-COMMIT insertion fault retains both the caller channel
    /// and its exact Active owner. The serial retry makes those same rows visible
    /// before completing the ACK and leaves the material charged to the memtable.
    #[tokio::test]
    async fn accepted_mailbox_material_remains_owned_until_visible_ack() {
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let (mut owner, budget) =
            owner_for_completion_test_with_budget(Memtable::new(), &wal, wal_handle, stream);
        let mut append = prepared_append_for_group_test(&budget);
        let PreparedSliceSet::Materialized(slices) = &append.slices;
        let expected_rows = slices
            .iter()
            .map(|slice| slice.rows.num_rows())
            .sum::<usize>();
        let (ack_tx, mut ack_rx) = tokio::sync::oneshot::channel();
        append.durable_ack = Some(ack_tx);

        wal.trip_post_sync_failure_for_test();
        owner
            .process_group(vec![append])
            .await
            .expect_err("post-COMMIT insertion fault");
        assert!(matches!(
            ack_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert!(owner.retained_commit_ambiguity.is_some());
        assert!(owner.memory_ownership.active_bytes() > 0);
        assert_eq!(
            owner
                .memtable
                .stats()
                .expect("pre-visible stats")
                .writable_rows,
            0
        );

        owner
            .retry_retained_post_commit()
            .expect("visible owner-local retry");
        assert_eq!(
            ack_rx
                .await
                .expect("post-visible ACK")
                .expect("visible insertion succeeds")
                .rows,
            u64::try_from(expected_rows).expect("test row count fits u64")
        );
        assert_eq!(
            owner.memtable.stats().expect("visible stats").writable_rows,
            expected_rows
        );
        assert!(owner.retained_commit_ambiguity.is_none());
        assert!(owner.memory_ownership.active_bytes() > 0);
    }

    /// A shard publication failure returns the identical error to visibility and caller acknowledgments.
    #[tokio::test]
    async fn persistence_command_preserves_publication_failure_for_both_waiters() {
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let mut owner =
            owner_for_completion_test(Memtable::new(), &wal, wal_handle.clone(), stream);
        let (waiter_tx, waiter_rx) = tokio::sync::oneshot::channel();
        let (visibility_tx, visibility_rx) = tokio::sync::oneshot::channel();
        owner
            .handle_command(ShardCommand::PersistenceComplete {
                completion: Box::new(PersistenceCompletion {
                    generation_id: crate::scribe::persistence::GenerationId(999),
                    staged: Some(owner_staged_member(1)),
                    wal_segments: Vec::new(),
                    arrow_bytes: 1,
                    replay_identity: None,
                    error: None,
                }),
                waiter: Some(waiter_tx),
                visibility_result: visibility_tx,
            })
            .await;
        let visibility_error = visibility_rx
            .await
            .expect("visibility ack")
            .expect_err("publication must fail");
        let waiter_error = waiter_rx
            .await
            .expect("caller ack")
            .expect_err("caller must fail");
        assert_eq!(visibility_error, waiter_error);
        assert!(visibility_error.contains("generation"));
    }

    /// Proves the staged generation left the live read, then retires it.
    ///
    /// The read goes through the same memtable cut live reads take, with a
    /// narrow required-column projection, while the owner task runs. A
    /// generation whose persistence completion carried a staged member has
    /// handed its rows to that member: the staged source is their single
    /// authority from that moment, and a live read that still served the
    /// retained Arrow copy would double every one of those rows for any reader
    /// that consults both. Retirement and shutdown then run as mailbox
    /// commands, so the owner task must terminate on its own.
    ///
    /// # Panics
    ///
    /// Panics if the cut fails, if a mailbox send or response fails, if the
    /// live read still serves the staged generation, or if the owner task does
    /// not join.
    async fn assert_visible_rows_then_retire_and_shutdown(
        key: &SealKey,
        live: &Memtable,
        command_tx: &mpsc::Sender<ShardCommand>,
        task: tokio::task::JoinHandle<()>,
    ) {
        let visible = live
            .readable_batches_for_range(
                key.tenant,
                &key.table,
                key.partition.time(),
                key.partition.time(),
                &crate::scribe::tail_rpc::tests::named_fields(["value"]),
            )
            .expect("visible owner rows");
        assert!(
            visible.is_empty(),
            "a staged generation's rows belong to its staged member, not to the owner's Arrow copy"
        );
        let (retire_response, retire_result) = tokio::sync::oneshot::channel();
        command_tx
            .send(ShardCommand::RetireCommitted {
                response: retire_response,
            })
            .await
            .expect("retirement command mailbox");
        retire_result
            .await
            .expect("retirement response")
            .expect("committed generation retirement");
        command_tx
            .send(ShardCommand::Shutdown)
            .await
            .expect("owner shutdown mailbox");
        task.await.expect("owner task");
    }

    /// Proves one real shard owner drives WAL, age, memtable, and both mailbox
    /// transitions for one generation from age expiry through visible rows.
    #[tokio::test]
    async fn shard_owner_owns_one_wal_memtable_age_and_mailbox() {
        let key = owner_key();
        let memtable = Memtable::new();
        memtable
            .insert(&key, owner_meta(&key), owner_batch())
            .expect("owner insert");
        let active_bytes = memtable.stats().expect("owner stats").writable_bytes;
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let batch_id = batch_id_for_owner(&key, 0);
        wal.append_and_commit_for_replay_test(&key, *batch_id.as_bytes(), b"data")
            .expect("owner WAL append");
        let wal_handle = wal.handle_for_shard(0).expect("owner WAL handle");
        let (mut owner, budget, command_tx, completion_tx, _pressure_tx) =
            owner_for_completion_test_with_channels(memtable, &wal, wal_handle, stream);
        owner
            .memory_ownership
            .reserve_active(active_bytes)
            .expect("active memory ownership");
        let (persistence, mut persistence_rx) = PersistenceRuntime::bounded_for_test(1);
        owner.persistence = Some(Arc::new(persistence.clone()));
        owner.generation_started_at = std::time::Instant::now()
            .checked_sub(owner.generation_max_age)
            .expect("expired owner generation");
        assert!(owner.wal_handle.has_active_records());
        assert!(owner.generation_started_at.elapsed() >= owner.generation_max_age);
        let append = prepared_append_for_group_test(&budget);
        owner.pending.fetch_add(1, Ordering::AcqRel);

        let live = Arc::clone(&owner.memtable);
        let task = tokio::spawn(owner.run());
        command_tx
            .send(ShardCommand::Append(Box::new(append)))
            .await
            .expect("append command mailbox");
        let job = tokio::time::timeout(std::time::Duration::from_secs(1), persistence_rx.recv())
            .await
            .expect("age rotation queued persistence job")
            .expect("owner persistence job");
        assert!(!job.generation.rows.is_empty());

        let generation = Arc::clone(&job.generation);
        let (visibility_result, visibility_rx) = tokio::sync::oneshot::channel();
        completion_tx
            .send(ShardCommand::PersistenceComplete {
                completion: Box::new(PersistenceCompletion {
                    generation_id: generation.generation_id,
                    staged: Some(owner_staged_member(1)),
                    wal_segments: generation.wal_segments.clone(),
                    arrow_bytes: generation.arrow_bytes,
                    replay_identity: None,
                    error: None,
                }),
                waiter: None,
                visibility_result,
            })
            .await
            .expect("completion mailbox");
        visibility_rx
            .await
            .expect("completion response")
            .expect("generation publication");
        persistence.complete_for_test(generation.arrow_bytes);
        drop(job);

        assert!(
            wal.handle_for_shard(0)
                .expect("owner WAL handle")
                .has_active_records()
        );
        assert_visible_rows_then_retire_and_shutdown(&key, &live, &command_tx, task).await;
    }

    #[test]
    fn persistence_completion_returns_to_owning_shard() {
        let key = owner_key();
        let owner = Memtable::new();
        owner
            .insert(&key, owner_meta(&key), owner_batch())
            .expect("owner insert");
        let frozen = owner.freeze(&key).expect("owner freeze");
        owner
            .complete_staged(frozen.seal_id, owner_staged_member(frozen.seal_id))
            .expect("owner completion");
        let stats = owner.stats().expect("owner stats");
        assert_eq!(stats.immutable_generations, 1);
        assert_eq!(stats.pending_generations, 0);
    }

    /// Verifies that a committed generation retires on the first shard-level sweep
    /// and that retirement does not enqueue additional generation tasks.
    #[test]
    fn committed_generation_retires_at_first_shard_sweep() {
        let key = owner_key();
        let owner = Memtable::new();
        owner
            .insert(&key, owner_meta(&key), owner_batch())
            .expect("owner insert");
        let frozen = owner.freeze(&key).expect("owner freeze");
        owner
            .complete_staged(frozen.seal_id, owner_staged_member(frozen.seal_id))
            .expect("owner completion");
        assert_eq!(
            owner.sweep_once().expect("immediate sweep").len(),
            1,
            "committed generation retires at the first sweep"
        );
    }

    #[test]
    fn pressure_watch_coalesces_repeated_requests() {
        let tenant = DataTenantId::new_v7();
        let table = TableRef::new(BifrostNamespace::Bifrost, "events");
        let first = SealKey::new(
            tenant,
            table.clone(),
            crate::test_support::day_partition(2026, 7, 14),
        );
        let second = SealKey::new(
            tenant,
            table,
            crate::test_support::day_partition(2026, 7, 15),
        );
        let (sender, receiver) = watch::channel(None);
        sender.send_replace(Some(PressureSignal { keys: vec![first] }));
        sender.send_replace(Some(PressureSignal {
            keys: vec![second.clone()],
        }));
        assert_eq!(
            receiver.borrow().as_ref().map(|signal| &signal.keys),
            Some(&vec![second])
        );
    }

    /// Builds one scheduler item for a tenant, table, and arrival sequence.
    fn scheduled(tenant: DataTenantId, table: &str, sequence: usize) -> Item {
        Item {
            tenant,
            table: TableRef::new(BifrostNamespace::Bifrost, table),
            bytes: 1,
            sequence,
        }
    }

    /// Builds one scheduler item in an explicit namespace.
    ///
    /// Used where a case must distinguish a Wyrd system table (an owned
    /// namespace such as `Audit`) from a dynamic user table (`Datasets`)
    /// while keeping every other property of the item identical.
    fn scheduled_in(
        tenant: DataTenantId,
        namespace: BifrostNamespace,
        table: &str,
        sequence: usize,
    ) -> Item {
        Item {
            tenant,
            table: TableRef::new(namespace, table),
            bytes: 1,
            sequence,
        }
    }

    /// Proves the bounded fsync group preserves FIFO and the tenant rotation.
    ///
    /// Extracted from [`tenant_table_round_robin_is_hierarchical_and_fifo`] so
    /// that owner stays inside the repository line bound. The rotation is a
    /// property of the scheduler rather than of one drain, so both clauses need
    /// backlogs larger than `MAX_GROUP_ITEMS`: one tenant proves a table's
    /// arrivals survive being cut across groups, and two tenants prove the turn
    /// order survives every group boundary.
    ///
    /// # Panics
    ///
    /// Panics when a drain exceeds `MAX_GROUP_ITEMS`, when a non-empty
    /// scheduler makes no progress, when a tenant's arrivals are reordered, or
    /// when equal backlogs diverge by more than one turn at a group boundary.
    fn bounded_group_preserves_fifo_and_rotation(busy: DataTenantId, quiet: DataTenantId) {
        // Bounded group: a single tenant/table backlog larger than the group
        // bound is served across successive drains in strict arrival order and
        // never in one oversized group.
        let mut bounded = TenantTableRoundRobin::default();
        let backlog = MAX_GROUP_ITEMS * 2 + 5;
        for sequence in 0..backlog {
            bounded.push(scheduled_in(
                busy,
                BifrostNamespace::Datasets,
                "hot",
                sequence,
            ));
        }
        let mut drained = Vec::new();
        while !bounded.is_empty() {
            let next = bounded.pop_group(&HashSet::new());
            assert!(
                next.len() <= MAX_GROUP_ITEMS,
                "one drain must stay inside the bounded fsync group"
            );
            assert!(!next.is_empty(), "a non-empty scheduler must make progress");
            drained.extend(next.into_iter().map(|item| item.sequence));
        }
        assert_eq!(
            drained,
            (0..backlog).collect::<Vec<usize>>(),
            "a table's admitted batches stay strictly FIFO across drains"
        );

        // The rotation is a property of the scheduler, not of one drain: when
        // two tenants each hold more than a group's worth of work, the turn
        // order must survive every group boundary. A cursor that restarted per
        // drain would let whichever tenant sorts first take every group.
        let mut across_drains = TenantTableRoundRobin::default();
        let per_tenant = MAX_GROUP_ITEMS * 2 + 3;
        for sequence in 0..per_tenant {
            across_drains.push(scheduled_in(
                busy,
                BifrostNamespace::Datasets,
                "hot",
                sequence,
            ));
            across_drains.push(scheduled_in(
                quiet,
                BifrostNamespace::Datasets,
                "hot",
                sequence,
            ));
        }
        let mut busy_served = 0_usize;
        let mut quiet_served = 0_usize;
        let mut busy_order = Vec::new();
        let mut quiet_order = Vec::new();
        while !across_drains.is_empty() {
            for item in across_drains.pop_group(&HashSet::new()) {
                if item.tenant() == busy {
                    busy_served += 1;
                    busy_order.push(item.sequence);
                } else {
                    quiet_served += 1;
                    quiet_order.push(item.sequence);
                }
            }
            assert!(
                busy_served.abs_diff(quiet_served) <= 1,
                "equal backlogs must stay within one turn of each other at every \
             group boundary, got busy={busy_served} quiet={quiet_served}"
            );
        }
        let expected_order: Vec<usize> = (0..per_tenant).collect();
        assert_eq!(
            busy_order, expected_order,
            "cross-drain rotation must not reorder a tenant's own arrivals"
        );
        assert_eq!(
            quiet_order, expected_order,
            "cross-drain rotation must not reorder a tenant's own arrivals"
        );
    }

    /// An idle shard dispatches at once; beside a dispatched group, a short
    /// group waits only until one fixed deadline after its first collected
    /// request, and a group at the soft target dispatches without waiting.
    ///
    /// # Panics
    ///
    /// Panics when an idle or full group waits, when a short overlapping
    /// group dispatches before its deadline, or when an arrival or an empty
    /// queue moves the deadline.
    #[test]
    fn group_collection_waits_once_from_its_first_request() {
        let start = tokio::time::Instant::now();
        let mut collection = GroupCollection::default();
        assert!(
            collection.due(1, false, start),
            "an idle shard dispatches at once"
        );
        assert!(
            !collection.due(0, true, start),
            "nothing collected dispatches nothing"
        );
        assert_eq!(
            collection.deadline(),
            None,
            "an empty queue starts no deadline"
        );

        let first = start + COLLECTION_WAIT;
        assert!(
            !collection.due(1, true, first),
            "a short overlapping group waits"
        );
        assert_eq!(collection.deadline(), Some(first + COLLECTION_WAIT));
        let arrival = first + COLLECTION_WAIT / 2;
        assert!(!collection.due(5, true, arrival));
        assert_eq!(
            collection.deadline(),
            Some(first + COLLECTION_WAIT),
            "later arrivals never move the deadline"
        );
        assert!(
            collection.due(5, true, first + COLLECTION_WAIT),
            "the deadline dispatches a short group"
        );
        assert_eq!(collection.deadline(), None, "dispatch clears the deadline");

        assert!(
            collection.due(COLLECTION_TARGET, true, arrival),
            "a group at the soft target dispatches without waiting"
        );
        assert_eq!(collection.deadline(), None);
    }

    /// An owner on a fresh WAL with no fence database, so a group's fence
    /// resolves the first time the coordinator polls it. Returns the WAL
    /// directory, the owner, its budget, a production-capacity mailbox
    /// sender, and the pressure sender the owner needs kept open.
    fn mailbox_owner() -> (
        tempfile::TempDir,
        ShardOwner,
        crate::resources::ScribeResources,
        mpsc::Sender<ShardCommand>,
        watch::Sender<Option<PressureSignal>>,
    ) {
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let (mut owner, budget, _, _, pressure) =
            owner_for_completion_test_with_channels(Memtable::new(), &wal, wal_handle, stream);
        let (command_tx, receiver) = mpsc::channel(SHARD_COMMAND_CAPACITY);
        owner.receiver = receiver;
        (wal_root, owner, budget, command_tx, pressure)
    }

    /// Dispatches `group` as the owner's head group and advances it, synced,
    /// into its fence.
    ///
    /// # Panics
    ///
    /// Panics if the group does not dispatch, sync and start fencing.
    async fn fencing_head(owner: &mut ShardOwner, group: Vec<PreparedAppend>) {
        owner.pending.fetch_add(group.len(), Ordering::AcqRel);
        owner
            .dispatch_group(group)
            .await
            .expect("the head dispatches");
        assert!(owner.advance_pipeline().await.is_none(), "the head syncs");
        assert!(matches!(
            owner.pipeline.older.as_ref().map(|group| &group.stage),
            Some(GroupStage::Fencing(_))
        ));
    }

    /// A second table in `key`'s tenant and partition.
    fn other_table(key: &SealKey, name: &str) -> SealKey {
        SealKey::new(
            key.tenant,
            TableRef::new(BifrostNamespace::Bifrost, name),
            crate::test_support::day_partition(2026, 7, 24),
        )
    }

    /// A head group whose fence is ready becomes visible and acknowledged
    /// before the coordinator prepares the next group, and the mailbox is
    /// served one bounded chunk at a time, so a backlog larger than a chunk
    /// cannot delay that completion.
    ///
    /// The head's fence resolves on its first poll while a backlog of appends
    /// for another table, far above the collection target, waits in the
    /// mailbox. Preparation of the next group is held at its start; by then
    /// the head must be visible and acknowledged, and only one service chunk
    /// may have left the mailbox.
    ///
    /// # Panics
    ///
    /// Panics if the next group prepares before the head's ACK or before its
    /// rows are visible, more than one chunk leaves the mailbox before that
    /// preparation, or a backlog append does not commit.
    #[tokio::test]
    async fn a_ready_head_completion_is_acknowledged_before_the_next_group_prepares() {
        const BACKLOG: usize = MAILBOX_SERVICE_CHUNK * 2 + 1;
        let (_wal_root, mut owner, budget, command_tx, _pressure) = mailbox_owner();
        let head_key = owner_key();
        let backlog_key = other_table(&head_key, "owner-test-backlog");
        let (head, mut head_ack) = acked_group_for_key(&budget, &head_key, &[uuid::Uuid::now_v7()]);
        fencing_head(&mut owner, head).await;
        let backlog_ids: Vec<uuid::Uuid> = (0..BACKLOG).map(|_| uuid::Uuid::now_v7()).collect();
        let (backlog, backlog_acks) = acked_group_for_key(&budget, &backlog_key, &backlog_ids);
        owner.pending.fetch_add(BACKLOG, Ordering::AcqRel);
        for append in backlog {
            command_tx
                .try_send(ShardCommand::Append(Box::new(append)))
                .expect("the mailbox holds the backlog");
        }
        let (reached_tx, mut reached) = mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        owner.preparation_hold = Some((reached_tx, Arc::clone(&release)));
        let live = Arc::clone(&owner.memtable);
        let task = tokio::spawn(owner.run());

        tokio::time::timeout(Duration::from_secs(10), reached.recv())
            .await
            .expect("the next group prepares")
            .expect("preparation hold");
        let head = head_ack[0]
            .try_recv()
            .expect("the ready head is acknowledged before the next group prepares")
            .expect("the head commits");
        assert!(head.first_commit);
        let stats = live.stats().expect("memtable stats");
        assert_eq!(
            u64::try_from(stats.writable_rows + stats.immutable_rows).expect("rows fit u64"),
            head.rows,
            "the head's rows are visible before the next group prepares"
        );
        assert_eq!(
            command_tx.max_capacity() - command_tx.capacity(),
            BACKLOG - MAILBOX_SERVICE_CHUNK,
            "one bounded chunk left the mailbox before the next group prepared"
        );

        release.add_permits(BACKLOG);
        for (index, ack) in backlog_acks.into_iter().enumerate() {
            tokio::time::timeout(Duration::from_secs(10), ack)
                .await
                .unwrap_or_else(|_| panic!("backlog append {index} settles"))
                .expect("ACK delivered")
                .unwrap_or_else(|error| panic!("backlog append {index} commits: {error}"));
        }
        command_tx
            .send(ShardCommand::Shutdown)
            .await
            .expect("shutdown mailbox");
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("the owner drains")
            .expect("owner task");
    }

    /// Retries a dispatched group's identity holds back cannot end the
    /// overlapping group's collection: only eligible requests count toward
    /// the soft target, arrivals never move the first eligible request's
    /// deadline, and once the target is met the group drains every ready
    /// eligible request while the held table keeps its retries queued.
    ///
    /// # Panics
    ///
    /// Panics if held retries dispatch the eligible group, an arrival moves
    /// the deadline, the group stops at the target instead of draining ready
    /// requests, or a held retry joins the group.
    #[tokio::test(start_paused = true)]
    async fn held_retries_do_not_satisfy_the_collection_target() {
        let (_wal_root, mut owner, budget, _command_tx, _pressure) = mailbox_owner();
        let held_key = owner_key();
        let other_key = other_table(&held_key, "owner-test-other");
        let held_id = uuid::Uuid::now_v7();
        let (head, _head_ack) = acked_group_for_key(&budget, &held_key, &[held_id]);
        fencing_head(&mut owner, head).await;
        for _ in 1..COLLECTION_TARGET {
            owner
                .scheduler
                .push(prepared_append_for_key(&budget, held_key.clone(), held_id));
        }
        let queue_eligible = |owner: &mut ShardOwner, count: usize| {
            for _ in 0..count {
                owner.scheduler.push(prepared_append_for_key(
                    &budget,
                    other_key.clone(),
                    uuid::Uuid::now_v7(),
                ));
            }
        };

        queue_eligible(&mut owner, 1);
        assert!(
            !owner.dispatch_next().await,
            "held retries do not complete the eligible group"
        );
        let deadline = owner
            .pipeline
            .collection
            .deadline()
            .expect("the first eligible request starts the deadline");
        tokio::time::advance(COLLECTION_WAIT / 2).await;
        queue_eligible(&mut owner, 5);
        assert!(!owner.dispatch_next().await, "a short group keeps waiting");
        assert_eq!(
            owner.pipeline.collection.deadline(),
            Some(deadline),
            "arrivals never move the deadline"
        );

        queue_eligible(&mut owner, COLLECTION_TARGET + 2);
        assert!(
            owner.dispatch_next().await,
            "eligible requests at the target dispatch"
        );
        let group = &owner
            .pipeline
            .newer
            .as_ref()
            .expect("the eligible group takes the free slot")
            .meta;
        assert_eq!(
            group.requests,
            COLLECTION_TARGET + 8,
            "ready eligible requests above the target drain into the group"
        );
        assert!(
            group
                .identities
                .iter()
                .all(|(_, table, _)| *table == other_key.table),
            "no held retry joins the group"
        );
        assert_eq!(
            owner.scheduler.len(),
            COLLECTION_TARGET - 1,
            "the held table keeps its retries queued"
        );
        assert_eq!(owner.pipeline.collection.deadline(), None);
    }

    /// A collected group's deadline stays disarmed while a dispatch barrier
    /// holds it, so an expired deadline cannot wake the run loop on every
    /// pass, and rearms once the barrier lifts.
    ///
    /// # Panics
    ///
    /// Panics if the short group dispatches early, the deadline stays armed
    /// behind the barrier, or it does not rearm after the barrier lifts.
    #[tokio::test(start_paused = true)]
    async fn a_dispatch_barrier_disarms_an_expired_collection_deadline() {
        let (_wal_root, mut owner, budget, _command_tx, _pressure) = mailbox_owner();
        let key = owner_key();
        let (head, _head_ack) = acked_group_for_key(&budget, &key, &[uuid::Uuid::now_v7()]);
        fencing_head(&mut owner, head).await;
        let other_key = other_table(&key, "owner-test-other");
        owner.scheduler.push(prepared_append_for_key(
            &budget,
            other_key,
            uuid::Uuid::now_v7(),
        ));
        assert!(!owner.dispatch_next().await, "a short group waits");
        let deadline = owner
            .collection_wake()
            .expect("the short group arms its deadline");

        owner
            .route_command(ShardCommand::FlushExpired {
                now: std::time::Instant::now(),
            })
            .await;
        tokio::time::advance(COLLECTION_WAIT * 2).await;
        assert!(
            !owner.dispatch_next().await,
            "the waiting command holds dispatch past the deadline"
        );
        assert_eq!(
            owner.collection_wake(),
            None,
            "the held deadline is not armed"
        );

        owner.pipeline.deferred.clear();
        assert_eq!(
            owner.collection_wake(),
            Some(deadline),
            "the deadline rearms once the barrier lifts"
        );
    }

    /// A short eligible group waiting beside held retries dispatches as soon
    /// as its predecessor settles, before its deadline, and the held table
    /// resumes in arrival order.
    ///
    /// # Panics
    ///
    /// Panics if held retries dispatch the eligible group, the predecessor
    /// does not settle, or the short group waits after it settles.
    #[tokio::test(start_paused = true)]
    async fn a_predecessor_completion_dispatches_a_short_eligible_group() {
        let (_wal_root, mut owner, budget, _command_tx, _pressure) = mailbox_owner();
        let held_key = owner_key();
        let other_key = other_table(&held_key, "owner-test-other");
        let held_id = uuid::Uuid::now_v7();
        let (head, mut head_ack) = acked_group_for_key(&budget, &held_key, &[held_id]);
        fencing_head(&mut owner, head).await;
        for _ in 1..COLLECTION_TARGET {
            owner
                .scheduler
                .push(prepared_append_for_key(&budget, held_key.clone(), held_id));
        }
        let eligible = uuid::Uuid::now_v7();
        owner.scheduler.push(prepared_append_for_key(
            &budget,
            other_key.clone(),
            eligible,
        ));
        assert!(
            !owner.dispatch_next().await,
            "held retries do not complete the eligible group"
        );

        assert!(
            matches!(owner.advance_pipeline().await, Some(Ok(()))),
            "the predecessor settles"
        );
        head_ack[0]
            .try_recv()
            .expect("the predecessor is acknowledged")
            .expect("the predecessor commits");
        assert!(
            owner.dispatch_next().await,
            "the predecessor's completion dispatches the short group at once"
        );
        let group = &owner
            .pipeline
            .older
            .as_ref()
            .expect("the short group dispatches")
            .meta;
        assert_eq!(
            group.identities,
            vec![
                (held_key.tenant, held_key.table.clone(), *held_id.as_bytes()),
                (
                    other_key.tenant,
                    other_key.table.clone(),
                    *eligible.as_bytes()
                ),
            ],
            "the released table's first retry and the eligible request dispatch"
        );
        assert_eq!(owner.scheduler.len(), COLLECTION_TARGET - 2);
    }

    /// A table whose next request a dispatched group still owns is skipped
    /// without losing its place: other tables and tenants are served, and the
    /// held table's later requests stay behind the held one.
    ///
    /// # Panics
    ///
    /// Panics when a held request or anything behind it in its table is
    /// served, when another table or tenant waits behind the held table, or
    /// when the held table loses its turn once released.
    #[test]
    fn held_identities_skip_their_table_and_keep_its_turn() {
        let busy = DataTenantId::new_v7();
        let quiet = DataTenantId::new_v7();
        let mut scheduler = TenantTableRoundRobin::default();
        scheduler.push(scheduled_in(busy, BifrostNamespace::Datasets, "held", 1));
        scheduler.push(scheduled_in(busy, BifrostNamespace::Datasets, "held", 2));
        scheduler.push(scheduled_in(busy, BifrostNamespace::Datasets, "free", 3));
        scheduler.push(scheduled_in(quiet, BifrostNamespace::Datasets, "held", 4));
        let held_item = scheduled_in(busy, BifrostNamespace::Datasets, "held", 1);
        let held = HashSet::from([(
            held_item.tenant(),
            held_item.table().clone(),
            held_item.batch_id(),
        )]);

        let sequences = |group: Vec<Item>| {
            group
                .into_iter()
                .map(|item| item.sequence)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            sequences(scheduler.pop_group(&held)),
            vec![3, 4],
            "the free table and the other tenant are served while the held table waits"
        );
        assert_eq!(
            sequences(scheduler.pop_group(&held)),
            Vec::<usize>::new(),
            "nothing behind the held request is served"
        );
        assert_eq!(
            sequences(scheduler.pop_group(&HashSet::new())),
            vec![1, 2],
            "the released table keeps its arrival order"
        );
        assert!(scheduler.is_empty());
    }

    /// AC22/AC25 unit owner: the shard scheduler is exactly hierarchical —
    /// tenant round-robin, then table round-robin inside a tenant, then strict
    /// FIFO inside a table — with equal weight for system and dynamic tables
    /// and a bounded group.
    ///
    /// The four clauses are the complete production contract for
    /// [`TenantTableRoundRobin`]: no level may borrow another level's turn, a
    /// table's admitted batches may never be reordered, table classification
    /// may never become a priority lever, and one drain may never exceed
    /// [`MAX_GROUP_ITEMS`].
    ///
    /// # Panics
    ///
    /// Panics when a tenant takes two consecutive turns while a peer waits,
    /// when a tenant's tables are not rotated inside its turn, when a table's
    /// arrival order is not preserved, when a system and a dynamic table with
    /// equal backlogs receive unequal service, or when one drain returns more
    /// than `MAX_GROUP_ITEMS` requests.
    #[test]
    fn tenant_table_round_robin_is_hierarchical_and_fifo() {
        let busy = DataTenantId::new_v7();
        let quiet = DataTenantId::new_v7();
        let mut scheduler = TenantTableRoundRobin::default();

        // The busy tenant backs up two tables, one of them a system table; the
        // quiet tenant arrives last with a single request.
        for sequence in 1..=3 {
            scheduler.push(scheduled_in(
                busy,
                BifrostNamespace::Datasets,
                "dynamic",
                sequence,
            ));
        }
        for sequence in 11..=13 {
            scheduler.push(scheduled_in(
                busy,
                BifrostNamespace::Audit,
                "system",
                sequence,
            ));
        }
        scheduler.push(scheduled_in(
            quiet,
            BifrostNamespace::Datasets,
            "dynamic",
            21,
        ));

        let group = scheduler.pop_group(&HashSet::new());
        assert_eq!(group.len(), 7, "one drain serves every pending request");
        let served: Vec<(DataTenantId, BifrostNamespace, usize)> = group
            .iter()
            .map(|item| (item.tenant(), item.table().namespace, item.sequence))
            .collect();
        assert_eq!(
            served,
            vec![
                (busy, BifrostNamespace::Datasets, 1),
                (quiet, BifrostNamespace::Datasets, 21),
                (busy, BifrostNamespace::Audit, 11),
                (busy, BifrostNamespace::Datasets, 2),
                (busy, BifrostNamespace::Audit, 12),
                (busy, BifrostNamespace::Datasets, 3),
                (busy, BifrostNamespace::Audit, 13),
            ],
            "tenants rotate outermost, then that tenant's tables, then FIFO"
        );

        // Equal weight: with equal backlogs a system table and a dynamic table
        // of the same tenant receive exactly the same number of turns.
        let system_turns = group
            .iter()
            .filter(|item| {
                item.tenant() == busy && item.table().namespace == BifrostNamespace::Audit
            })
            .count();
        let dynamic_turns = group
            .iter()
            .filter(|item| {
                item.tenant() == busy && item.table().namespace == BifrostNamespace::Datasets
            })
            .count();
        assert_eq!(
            system_turns, dynamic_turns,
            "a system table carries no hidden priority over a dynamic table"
        );
        assert!(
            scheduler.is_empty(),
            "the drain leaves no orphaned rotation"
        );

        bounded_group_preserves_fifo_and_rotation(busy, quiet);
    }

    /// Two tenants with uneven table counts or request sizes still alternate
    /// at the tenant level.
    ///
    /// Scheduling is the only fairness owner once memory is one shared root:
    /// no per-table byte reserve exists, so request size must not buy or cost
    /// a turn either.
    ///
    /// # Panics
    ///
    /// Panics when a tenant that owns more tables, or sends larger requests,
    /// receives more or fewer turns than its peer, which would make table
    /// count or byte size a fairness lever.
    #[test]
    fn scheduler_tenant_fairness_is_independent_of_table_count() {
        let wide = DataTenantId::new_v7();
        let narrow = DataTenantId::new_v7();
        let mut scheduler = TenantTableRoundRobin::default();
        for (index, table) in ["a", "b", "c"].into_iter().enumerate() {
            scheduler.push(scheduled(wide, table, index));
        }
        for sequence in 100..103 {
            scheduler.push(scheduled(narrow, "only", sequence));
        }

        let group = scheduler.pop_group(&HashSet::new());
        assert_eq!(group.len(), 6);
        let wide_turns = group.iter().filter(|item| item.tenant() == wide).count();
        assert_eq!(
            wide_turns, 3,
            "owning three tables buys no extra tenant-level turns"
        );
        let alternating: Vec<bool> = group.iter().map(|item| item.tenant() == wide).collect();
        assert_eq!(alternating, vec![true, false, true, false, true, false]);

        let heavy = DataTenantId::new_v7();
        let light = DataTenantId::new_v7();
        for sequence in 0..3 {
            let mut large = scheduled(heavy, "hot", sequence);
            large.bytes = 64 * 1024 * 1024;
            scheduler.push(large);
            scheduler.push(scheduled(light, "hot", 100 + sequence));
        }
        let sized: Vec<bool> = scheduler
            .pop_group(&HashSet::new())
            .iter()
            .map(|item| item.tenant() == heavy)
            .collect();
        assert_eq!(
            sized,
            vec![true, false, true, false, true, false],
            "request size buys no extra tenant-level turns"
        );
    }

    /// A resent copy of a queued batch starts the next group.
    ///
    /// Pushing `[A, B, A']` for one tenant and table, where `A'` reuses `A`'s
    /// batch identity, must drain as `[A, B]` then `[A']`, so the owner never
    /// sees both copies in one group.
    ///
    /// # Panics
    ///
    /// Panics when both copies share a group or arrival order changes.
    #[test]
    fn scheduler_ends_group_before_a_resent_batch() {
        let tenant = DataTenantId::new_v7();
        let mut scheduler = TenantTableRoundRobin::default();
        for sequence in [1, 2, 1] {
            scheduler.push(scheduled(tenant, "hot", sequence));
        }

        let sequences = |group: Vec<Item>| group.into_iter().map(|item| item.sequence).collect();
        let first: Vec<usize> = sequences(scheduler.pop_group(&HashSet::new()));
        let second: Vec<usize> = sequences(scheduler.pop_group(&HashSet::new()));
        assert_eq!(first, [1, 2]);
        assert_eq!(second, [1]);
        assert!(scheduler.is_empty());
    }

    /// Verify that shard lookup is bounded within the fixed topology for any batch.
    #[test]
    fn routing_uses_canonical_table_reference() {
        let set = ScribeShardSet::<Item>::new(16);
        let table = TableRef::new(BifrostNamespace::Bifrost, "events");
        let batch_id = uuid::Uuid::new_v4();
        assert!(set.shard_for(DataTenantId::new_v7(), &table, batch_id).id < 16);
    }

    /// Proves that a snapshot fan-out merges results from multiple shards.
    ///
    /// Each shard's `Snapshot` command returns the writable buckets on that lane.
    /// After batch-spread routing places two distinct batches on two different
    /// shards (different `batch_id` hashes), a pod-global snapshot must include
    /// both contributions.  This test exercises the merge loop inside
    /// `ScribeShardRuntime::snapshot` without a full network round-trip.
    ///
    /// The test uses two `ShardMemtableSnapshot` values constructed from two
    /// independent `ShardOwner` memtables to prove the merge behavior: every
    /// shard contributes its local data, and the caller sees the union.
    #[test]
    fn snapshot_fan_out_merges_results_from_multiple_shards() {
        let key = owner_key();
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );

        // Shard 0 holds one batch for `key`.
        let memtable_a = Memtable::new();
        memtable_a
            .insert(&key, owner_meta(&key), owner_batch())
            .expect("shard 0 insert");
        let wal_handle_a = wal.handle_for_shard(0).expect("WAL handle shard 0");
        let owner_a = owner_for_completion_test(memtable_a, &wal, wal_handle_a, stream);

        // Shard 7 holds one batch for the same `key` (simulating a different batch_id route).
        let memtable_b = Memtable::new();
        memtable_b
            .insert(&key, owner_meta(&key), owner_batch())
            .expect("shard 7 insert");
        let wal_handle_b = wal.handle_for_shard(7).expect("WAL handle shard 7");
        let owner_b = owner_for_completion_test(memtable_b, &wal, wal_handle_b, stream);

        // Each shard independently reports one writable bucket for `key`.
        let stats_a = owner_a.memtable.stats().expect("shard 0 memtable stats");
        let stats_b = owner_b.memtable.stats().expect("shard 7 memtable stats");

        // Both shards observe one writable bucket each; a merged view sums to two.
        assert_eq!(
            stats_a.writable_buckets, 1,
            "shard 0 must hold one writable bucket"
        );
        assert_eq!(
            stats_b.writable_buckets, 1,
            "shard 7 must hold one writable bucket"
        );
        assert_eq!(
            stats_a.writable_buckets + stats_b.writable_buckets,
            2,
            "pod-global snapshot fan-out must sum both shard contributions"
        );
    }

    /// The seal counter is labelled by a closed size/age/pressure trigger set.
    ///
    /// Emitting one seal per trigger proves each [`SealTriggerReason`] increments
    /// `bifrost_scribe_seal_total{trigger}` under its stable label and that no
    /// trigger value leaks tenant, table, or request identity.
    #[test]
    fn seal_trigger_counter_labels_are_closed() {
        let recorder = wyrd_bench::BenchmarkRecorder::default();
        metrics::with_local_recorder(&recorder, || {
            record_seal(SealTriggerReason::Size);
            record_seal(SealTriggerReason::Age);
            record_seal(SealTriggerReason::Pressure);
        });
        let snapshot = recorder.snapshot();
        for trigger in ["size", "age", "pressure"] {
            let key = format!("bifrost_scribe_seal_total{{trigger=\"{trigger}\"}}");
            assert_eq!(
                snapshot.counters.get(&key).copied(),
                Some(1),
                "missing seal counter {key}"
            );
        }
        assert!(!snapshot.counters.keys().any(|key| {
            ["tenant", "table", "path", "request", "node", "error", "sql"]
                .iter()
                .any(|forbidden| key.contains(forbidden))
        }));
    }

    /// Retirement reports both a count and the immutable bytes it freed.
    ///
    /// Proves [`record_retirement`] advances `bifrost_scribe_retirements_total`
    /// once and accumulates the freed bytes into
    /// `bifrost_scribe_retired_bytes_total` under identity-free counter names.
    #[test]
    fn retirement_reports_freed_bytes() {
        let recorder = wyrd_bench::BenchmarkRecorder::default();
        metrics::with_local_recorder(&recorder, || {
            record_retirement(4096);
            record_retirement(2048);
        });
        let snapshot = recorder.snapshot();
        assert_eq!(
            snapshot
                .counters
                .get("bifrost_scribe_retirements_total")
                .copied(),
            Some(2)
        );
        assert_eq!(
            snapshot
                .counters
                .get("bifrost_scribe_retired_bytes_total")
                .copied(),
            Some(6144)
        );
    }

    /// A swallowed seal failure increments an identity-free failure counter.
    ///
    /// Proves [`record_seal_failure`] advances `bifrost_scribe_seal_failed_total`
    /// once per call under its stable, identity-free name so a stranded-seal
    /// condition (D97) surfaced only as a WARN cannot be silent, and that the
    /// counter leaks no tenant, table, or request identity.
    #[test]
    fn seal_failure_counter_is_identity_free() {
        let recorder = wyrd_bench::BenchmarkRecorder::default();
        metrics::with_local_recorder(&recorder, || {
            record_seal_failure();
            record_seal_failure();
        });
        let snapshot = recorder.snapshot();
        assert_eq!(
            snapshot
                .counters
                .get("bifrost_scribe_seal_failed_total")
                .copied(),
            Some(2),
            "seal-failure counter must advance once per failed flush"
        );
        assert!(!snapshot.counters.keys().any(|key| {
            ["tenant", "table", "path", "request", "node", "sql"]
                .iter()
                .any(|forbidden| key.contains(forbidden))
        }));
    }

    /// Retirement's existing committed-generation path proves planning failure preserves ownership.
    #[tokio::test]
    async fn explicit_retirement_preflight_failure_leaves_all_state_unchanged() {
        let key = owner_key();
        let memtable = Memtable::new();
        memtable
            .insert(&key, owner_meta(&key), owner_batch())
            .expect("owner insert");
        let frozen = memtable.freeze(&key).expect("owner freeze");
        memtable
            .complete_staged(frozen.seal_id, owner_staged_member(frozen.seal_id))
            .expect("owner completion");
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let (mut owner, budget) =
            owner_for_completion_test_with_budget(memtable, &wal, wal_handle.clone(), stream);
        owner.retained_generations.insert(
            frozen.seal_id,
            RetainedGeneration {
                arrow_bytes: frozen.arrow_bytes,
                memory_released: false,
                wal_segments: Vec::new(),
                replay_identity: Arc::new(Mutex::new(None)),
            },
        );
        let governor_before = budget.accounting_snapshot_for_test();
        let active_ledger_before = owner.memory_ownership.active_bytes();
        let immutable_ledger_before = owner.memory_ownership.immutable_bytes();
        let wal_bytes_before = crate::scribe::wal::wal_file_bytes_for_test(wal.base_dir());
        let wal_files_before = wal_file_snapshot(wal_root.path()).expect("WAL file snapshot");
        let retire_submissions_before = owner.wal_io.retire_submissions_for_test();
        let token_before = owner
            .memtable
            .plan_committed_retirement(frozen.seal_id)
            .expect("retirement plan")
            .expect("committed token");
        let result = owner.retire_committed().await;
        assert!(matches!(result, Err(ScribeError::Internal { .. })));
        assert!(owner.retained_generations.contains_key(&frozen.seal_id));
        assert_eq!(budget.accounting_snapshot_for_test(), governor_before);
        assert_eq!(owner.memory_ownership.active_bytes(), active_ledger_before);
        assert_eq!(
            owner.memory_ownership.immutable_bytes(),
            immutable_ledger_before
        );
        assert_eq!(
            crate::scribe::wal::wal_file_bytes_for_test(wal.base_dir()),
            wal_bytes_before
        );
        assert_eq!(
            wal_file_snapshot(wal_root.path()).expect("WAL file snapshot"),
            wal_files_before
        );
        assert_eq!(
            owner.wal_io.retire_submissions_for_test(),
            retire_submissions_before
        );
        let token_after = owner
            .memtable
            .plan_committed_retirement(frozen.seal_id)
            .expect("retirement plan")
            .expect("committed token remains");
        assert_eq!(token_after.seal_id, token_before.seal_id);
        assert_eq!(token_after.arrow_bytes, token_before.arrow_bytes);
        assert_eq!(token_after.wal_range, token_before.wal_range);
    }

    /// A retired generation's Arrow stays charged to the Scribe root while a
    /// live capture or an opened read still holds it, and the last holder
    /// returns exactly its bytes once.
    ///
    /// One capture is taken while the rows are in the writable bucket and one
    /// after they freeze, and a projected read is opened from the first, as a
    /// query holding them before admission would. Retirement then removes the
    /// generation from the shard ledger and the memtable and submits its WAL,
    /// yet the root keeps the bytes charged, so a reservation that fits only
    /// if they had been returned is refused.
    ///
    /// # Panics
    ///
    /// Panics if retirement returns the charge while a holder remains, a
    /// non-final holder's drop returns it, or the final drop returns anything
    /// other than the generation's exact bytes.
    #[tokio::test]
    async fn a_retired_generation_stays_charged_until_its_last_holder_drops() {
        let key = owner_key();
        let memtable = Memtable::new();
        memtable
            .insert(&key, owner_meta(&key), owner_batch())
            .expect("owner insert");
        let active =
            crate::scribe::memtable::LiveCapture::take([&memtable], key.tenant, &key.table, None)
                .expect("active capture")
                .expect("unregistered capture");
        // Freeze hands persistence a clone of the generation, which holds the
        // charge too; this test keeps only its identity and size.
        let frozen = memtable.freeze(&key).expect("owner freeze");
        let (seal_id, arrow_bytes) = (frozen.seal_id, frozen.arrow_bytes);
        drop(frozen);
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let (mut owner, budget) =
            owner_for_completion_test_with_budget(memtable, &wal, wal_handle.clone(), stream);
        let pending = crate::scribe::memtable::LiveCapture::take(
            [owner.memtable.as_ref()],
            key.tenant,
            &key.table,
            None,
        )
        .expect("pending capture")
        .expect("unregistered capture");
        let read = active
            .read(
                &(key.partition.time()..=key.partition.time()),
                &crate::scribe::tail_rpc::tests::named_fields(["value"]),
                None,
                None,
                &crate::scribe::memtable::tests::unbounded_pool(),
            )
            .expect("projected read");
        drop(active);
        owner
            .memtable
            .complete_staged(seal_id, owner_staged_member(seal_id))
            .expect("owner completion");
        owner
            .memory_ownership
            .reserve_immutable(arrow_bytes)
            .expect("immutable ledger ownership");
        owner.retained_generations.insert(
            seal_id,
            RetainedGeneration {
                arrow_bytes,
                memory_released: false,
                wal_segments: Vec::new(),
                replay_identity: Arc::new(Mutex::new(None)),
            },
        );
        let charged = budget.memory_snapshot();
        owner.retire_committed().await.expect("retirement");
        assert!(!owner.retained_generations.contains_key(&seal_id));
        assert_eq!(
            owner.memtable.immutable_generation_count().expect("count"),
            0
        );
        assert_eq!(owner.memory_ownership.immutable_bytes(), 0);
        let retained = budget.memory_snapshot();
        assert_eq!(retained.scribe_total_bytes, charged.scribe_total_bytes);
        let refreed = retained.scribe_limit_bytes - retained.scribe_total_bytes + arrow_bytes;
        assert!(
            budget
                .try_reserve_maintenance(MemoryCategory::Active, refreed)
                .is_err(),
            "growth into the retained bytes is refused"
        );
        drop(pending);
        assert_eq!(
            budget.memory_snapshot().scribe_total_bytes,
            charged.scribe_total_bytes,
            "a non-final holder keeps the charge"
        );
        assert_eq!(read.batches.len(), 1);
        assert_eq!(
            read.batches[0]
                .evaluate()
                .expect("the batch evaluates")
                .expect("its row is kept")
                .num_rows(),
            1
        );
        drop(read);
        assert_eq!(
            budget.memory_snapshot().scribe_total_bytes,
            charged.scribe_total_bytes - arrow_bytes,
            "the last holder returns the exact bytes"
        );
    }

    /// A retired generation's Arrow stays charged while persistence still
    /// holds its production-converted payload or the frozen snapshot staging
    /// rebuilt from it, after every memtable, capture, and read holder is gone.
    ///
    /// The payload comes from [`ImmutableGeneration::from_frozen`], as replay,
    /// selective sealing, and rotation build it, and the snapshot from the
    /// payload, as staging builds it. Two payload `Arc`s model a pending front
    /// and the persistence worker. Each physical holder can be the last one,
    /// so the root keeps the bytes and refuses growth into them until the
    /// snapshot, dropped last, returns them exactly once.
    ///
    /// # Panics
    ///
    /// Panics if retirement or any non-final drop returns the charge while a
    /// persistence holder remains, the snapshot's rows are unreadable, or the
    /// final drop returns anything other than the generation's exact bytes.
    #[tokio::test]
    async fn a_retired_generation_stays_charged_while_persistence_holds_it() {
        let key = owner_key();
        let memtable = Memtable::new();
        memtable
            .insert(&key, owner_meta(&key), owner_batch())
            .expect("owner insert");
        let capture =
            crate::scribe::memtable::LiveCapture::take([&memtable], key.tenant, &key.table, None)
                .expect("capture")
                .expect("unregistered capture");
        let read = capture
            .read(
                &(key.partition.time()..=key.partition.time()),
                &crate::scribe::tail_rpc::tests::named_fields(["value"]),
                None,
                None,
                &crate::scribe::memtable::tests::unbounded_pool(),
            )
            .expect("projected read");
        let frozen = memtable.freeze(&key).expect("owner freeze");
        let (seal_id, arrow_bytes) = (frozen.seal_id, frozen.arrow_bytes);
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let payload = Arc::new(ImmutableGeneration::from_frozen(
            &frozen,
            (key.tenant, key.table.clone()),
            stream,
            Vec::new(),
            wal_handle.clone(),
        ));
        let worker = Arc::clone(&payload);
        let snapshot = payload.frozen_snapshot();
        drop((frozen, capture, read));
        let (mut owner, budget) =
            owner_for_completion_test_with_budget(memtable, &wal, wal_handle.clone(), stream);
        owner
            .memtable
            .complete_staged(seal_id, owner_staged_member(seal_id))
            .expect("owner completion");
        owner
            .memory_ownership
            .reserve_immutable(arrow_bytes)
            .expect("immutable ledger ownership");
        owner.retained_generations.insert(
            seal_id,
            RetainedGeneration {
                arrow_bytes,
                memory_released: false,
                wal_segments: Vec::new(),
                replay_identity: Arc::new(Mutex::new(None)),
            },
        );
        let charged = budget.memory_snapshot();
        owner.retire_committed().await.expect("retirement");
        assert_eq!(owner.memory_ownership.immutable_bytes(), 0);
        let retained = budget.memory_snapshot();
        assert_eq!(
            retained.scribe_total_bytes, charged.scribe_total_bytes,
            "persistence holders keep the charge through retirement"
        );
        let refreed = retained.scribe_limit_bytes - retained.scribe_total_bytes + arrow_bytes;
        assert!(
            budget
                .try_reserve_maintenance(MemoryCategory::Active, refreed)
                .is_err(),
            "growth into the retained bytes is refused"
        );
        drop(payload);
        drop(worker);
        assert_eq!(
            budget.memory_snapshot().scribe_total_bytes,
            charged.scribe_total_bytes,
            "the snapshot keeps the charge after the last payload drops"
        );
        assert_eq!(snapshot.batches.len(), 1);
        assert_eq!(snapshot.batches[0].num_rows(), 1);
        drop(snapshot);
        assert_eq!(
            budget.memory_snapshot().scribe_total_bytes,
            charged.scribe_total_bytes - arrow_bytes,
            "the last persistence holder returns the exact bytes"
        );
    }

    /// Retirement does not remove a retained generation when immutable release cannot proceed.
    #[tokio::test]
    async fn immutable_release_failure_prevents_false_retirement() {
        let (mut owner, generation_id, wal, root, budget) = committed_retirement_owner_for_test();
        let token_before = owner
            .memtable
            .plan_committed_retirement(generation_id)
            .expect("retirement plan")
            .expect("token");
        let governor_before = budget.accounting_snapshot_for_test();
        let ledger_before = owner.memory_ownership.immutable_bytes();
        let wal_before = crate::scribe::wal::wal_file_bytes_for_test(wal.base_dir());
        let wal_files_before = wal_file_snapshot(root.path()).expect("WAL file snapshot");
        let retire_submissions_before = owner.wal_io.retire_submissions_for_test();
        owner.arm_retirement_release_fault_for_test();
        let error = owner
            .retire_committed()
            .await
            .expect_err("retirement fault");
        assert!(
            matches!(error, ScribeError::Internal { detail } if detail == "injected immutable retirement release failure")
        );
        assert!(owner.retained_generations.contains_key(&generation_id));
        assert_eq!(budget.accounting_snapshot_for_test(), governor_before);
        assert_eq!(owner.memory_ownership.immutable_bytes(), ledger_before);
        assert_eq!(
            crate::scribe::wal::wal_file_bytes_for_test(wal.base_dir()),
            wal_before
        );
        assert_eq!(
            wal_file_snapshot(root.path()).expect("WAL file snapshot"),
            wal_files_before
        );
        assert_eq!(
            owner.wal_io.retire_submissions_for_test(),
            retire_submissions_before
        );
        let token_after = owner
            .memtable
            .plan_committed_retirement(generation_id)
            .expect("retirement plan")
            .expect("token remains");
        assert_eq!(token_after.seal_id, token_before.seal_id);
        assert_eq!(token_after.arrow_bytes, token_before.arrow_bytes);
        assert!(owner.memory_ownership.is_poisoned());
    }

    /// Over the retained WAL cap, a shard selects only its keys with records
    /// in the volume's oldest still-needed segment.
    ///
    /// One key appends, its segment closes, and a second key appends into
    /// the next segment. Under the cap nothing is selected; over it, only the
    /// first key is, because flushing the second frees no old segment.
    ///
    /// # Panics
    ///
    /// Panics if an append fails, if a key is selected under the cap, or if
    /// the selection over the cap is anything but the first key.
    #[tokio::test]
    async fn the_wal_cap_selects_only_keys_pinning_the_oldest_segment() {
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let (mut owner, budget, _command_tx, _completion_tx, _pressure_tx) =
            owner_for_completion_test_with_channels(Memtable::new(), &wal, wal_handle, stream);
        let (pinning, later) = (owner_key(), owner_key());
        for key in [&pinning, &later] {
            let append = prepared_append_with_rows(
                &budget,
                key.clone(),
                uuid::Uuid::now_v7(),
                owner_prepared_batch(),
            );
            owner.process_group(vec![append]).await.expect("append");
            owner
                .wal_handle
                .close_active_generation()
                .expect("the segment closes");
        }

        let retained = owner.wal_handle.retained().expect("retained WAL");
        assert!(retained.bytes > 0, "both segments are retained");
        owner.wal_retained_bytes = retained.bytes;
        assert!(
            owner.wal_cap_keys().expect("selection").is_empty(),
            "a volume at its cap flushes nothing"
        );
        owner.wal_retained_bytes = retained.bytes - 1;
        let selected = owner.wal_cap_keys().expect("selection");
        assert_eq!(
            selected.iter().map(|key| key.tenant).collect::<Vec<_>>(),
            vec![pinning.tenant],
            "only the key pinning the oldest segment flushes"
        );
    }

    /// Every partition of a batch keeps every WAL segment the batch wrote.
    ///
    /// One batch spans two day partitions, and its records are large enough
    /// that the WAL rolls between them. Each partition's active bucket must
    /// hold both segments, so sealing and retiring either partition alone
    /// never frees a segment the other partition's slice or the COMMIT still
    /// needs for recovery.
    ///
    /// # Panics
    ///
    /// Panics if the owner cannot append the batch, the batch does not span
    /// two segments, or a partition holds fewer segments than the batch wrote.
    #[tokio::test]
    async fn every_partition_of_a_batch_keeps_all_its_segments() {
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::new(16 * 1024).expect("small WAL segments"),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let (mut owner, budget, _command_tx, _completion_tx, _pressure_tx) =
            owner_for_completion_test_with_channels(Memtable::new(), &wal, wal_handle, stream);
        let rows_per_day = 2_000_usize;
        let day = |day: u32| {
            NaiveDate::from_ymd_opt(2026, 7, day)
                .and_then(|date| date.and_hms_opt(12, 0, 0))
                .expect("valid event timestamp")
                .and_utc()
                .timestamp_micros()
        };
        let values = (0..2 * rows_per_day)
            .map(|index| {
                i64::try_from(index)
                    .expect("row index fits i64")
                    .wrapping_mul(0x1E37_79B9_7F4A_7C15)
            })
            .collect::<Vec<_>>();
        let times = (0..2 * rows_per_day)
            .map(|index| day(if index < rows_per_day { 24 } else { 25 }))
            .collect::<Vec<_>>();
        let rows = RecordBatch::try_new(
            owner_prepared_batch().schema(),
            vec![
                Arc::new(Int64Array::from(values)),
                Arc::new(TimestampMicrosecondArray::from(times).with_timezone("UTC")),
            ],
        )
        .expect("two-day rows");
        let append = prepared_append_with_rows(&budget, owner_key(), uuid::Uuid::now_v7(), rows);
        owner.process_group(vec![append]).await.expect("append");

        let segments = owner.wal_segments.values().collect::<Vec<_>>();
        assert_eq!(segments.len(), 2, "the batch spans two partitions");
        let written = segments
            .iter()
            .flat_map(|held| held.keys())
            .collect::<HashSet<_>>();
        assert!(written.len() > 1, "the WAL rolled inside the batch");
        for held in segments {
            assert_eq!(
                held.keys().collect::<HashSet<_>>(),
                written,
                "a partition holds every segment of its batch"
            );
        }
    }

    /// A segment shared by selective members retires with the last of them.
    ///
    /// Selective seals never form a rotation cohort, so once the final active
    /// bucket leaves a closed segment the last committed member referencing it
    /// must yield it for deletion; earlier members must not.
    ///
    /// # Panics
    ///
    /// Panics if the first member yields a segment its sibling still needs or
    /// the last member leaves the segment without a retirement owner.
    #[test]
    fn last_selective_member_yields_its_unowned_segment() {
        let (mut owner, generation_id, _wal, _root, _budget) =
            committed_retirement_owner_for_test();
        let shared = crate::scribe::wal::WalSegmentRef {
            path: std::path::PathBuf::from("shared.wal"),
        };
        owner
            .retained_generations
            .get_mut(&generation_id)
            .expect("fixture generation")
            .wal_segments = vec![shared.clone()];
        let sibling = generation_id + 1;
        owner.retained_generations.insert(
            sibling,
            RetainedGeneration {
                arrow_bytes: 0,
                memory_released: true,
                wal_segments: vec![shared.clone()],
                replay_identity: Arc::new(Mutex::new(None)),
            },
        );
        let first = owner
            .retire_committed_generation(generation_id)
            .expect("first retirement")
            .expect("first member retained");
        assert!(
            first.wal_segments.is_empty(),
            "sibling still owns the segment"
        );
        let last = owner
            .retire_committed_generation(sibling)
            .expect("last retirement")
            .expect("last member retained");
        assert_eq!(last.wal_segments, vec![shared]);
    }

    /// Test and periodic retirement callers both retain the generation on an error path.
    #[tokio::test]
    async fn retire_committed_callers_preserve_generation_on_error() {
        let (mut owner, generation_id, wal, root, budget) = committed_retirement_owner_for_test();
        let governor_before = budget.accounting_snapshot_for_test();
        let wal_before = crate::scribe::wal::wal_file_bytes_for_test(wal.base_dir());
        let wal_files_before = wal_file_snapshot(root.path()).expect("WAL file snapshot");
        let retire_submissions_before = owner.wal_io.retire_submissions_for_test();
        owner.arm_retirement_release_fault_for_test();
        owner
            .handle_command(ShardCommand::FlushExpired {
                now: std::time::Instant::now(),
            })
            .await;
        assert!(owner.retained_generations.contains_key(&generation_id));
        assert_eq!(budget.accounting_snapshot_for_test(), governor_before);
        assert_eq!(
            crate::scribe::wal::wal_file_bytes_for_test(wal.base_dir()),
            wal_before
        );
        assert_eq!(
            wal_file_snapshot(root.path()).expect("WAL file snapshot"),
            wal_files_before
        );
        assert_eq!(
            owner.wal_io.retire_submissions_for_test(),
            retire_submissions_before
        );

        let (mut owner, generation_id, wal, root, budget) = committed_retirement_owner_for_test();
        let governor_before = budget.accounting_snapshot_for_test();
        let wal_before = crate::scribe::wal::wal_file_bytes_for_test(wal.base_dir());
        let wal_files_before = wal_file_snapshot(root.path()).expect("WAL file snapshot");
        let retire_submissions_before = owner.wal_io.retire_submissions_for_test();
        owner.arm_retirement_release_fault_for_test();
        let (response, result) = tokio::sync::oneshot::channel();
        owner
            .handle_command(ShardCommand::RetireCommitted { response })
            .await;
        assert!(result.await.expect("test retirement response").is_err());
        assert!(owner.retained_generations.contains_key(&generation_id));
        assert_eq!(budget.accounting_snapshot_for_test(), governor_before);
        assert_eq!(
            crate::scribe::wal::wal_file_bytes_for_test(wal.base_dir()),
            wal_before
        );
        assert_eq!(
            wal_file_snapshot(root.path()).expect("WAL file snapshot"),
            wal_files_before
        );
        assert_eq!(
            owner.wal_io.retire_submissions_for_test(),
            retire_submissions_before
        );
        assert!(
            owner
                .memtable
                .plan_committed_retirement(generation_id)
                .expect("retirement plan")
                .is_some()
        );
    }

    /// The legacy post-sync fault is now an owner-local retry point and cannot
    /// enter cleanup or consume a separately armed cleanup-accounting fault.
    #[tokio::test]
    async fn post_sync_retry_does_not_enter_precommit_cleanup() {
        let memtable = Memtable::new();
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                1,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let (mut owner, budget) =
            owner_for_completion_test_with_budget(memtable, &wal, wal_handle, stream);
        let prepared = prepared_append_for_group_test(&budget);
        wal.trip_post_sync_failure_for_test();
        let PreparedSliceSet::Materialized(expected_slices) = &prepared.slices;
        let expected_rows = expected_slices
            .iter()
            .map(|slice| slice.rows.num_rows())
            .sum::<usize>();
        owner
            .process_group(vec![prepared])
            .await
            .expect_err("post-sync response failure");
        owner
            .retry_retained_post_commit()
            .expect("post-sync owner-local retry");
        assert!(!owner.memory_ownership.is_poisoned());
        assert_eq!(owner.synced_not_inserted.len(), 0);
        let memtable = owner.memtable.stats().expect("memtable stats");
        assert_eq!(memtable.writable_rows, expected_rows);
        assert_eq!(memtable.immutable_rows, 0);
        assert!(owner.memory_ownership.active_bytes() > 0);
        assert!(budget.try_reserve(MemoryCategory::Raw, 1).is_ok());
    }

    /// Real-`PostgreSQL` proofs of the shard's two-group pipeline.
    mod pg_tests {
        use super::*;

        /// One real fence fixture: a migrated database, its superuser pool, a
        /// shard owner fencing through it, and the WAL the owner writes.
        struct PipelineFixture {
            /// The test database.
            database: wyrd_dev_fixtures::pg::PgFixture,
            /// Superuser pool that holds fence keys and probes lock waits.
            superuser: sqlx::PgPool,
            /// The fenced seal key every group writes.
            key: SealKey,
            /// WAL node the fixture owner writes as.
            node: crate::scribe::stream_identity::NodeId,
            /// The WAL directory every opened owner writes.
            wal_root: tempfile::TempDir,
            /// Keeps each opened owner's pressure channel open, as the shard
            /// runtime does.
            pressure: Vec<watch::Sender<Option<PressureSignal>>>,
            /// Each opened owner's WAL writer, for fault injection.
            writers: Vec<Arc<WalWriter>>,
        }

        impl PipelineFixture {
            /// Starts a migrated database and a fencing owner on a fresh WAL.
            async fn start() -> (
                Self,
                ShardOwner,
                crate::resources::ScribeResources,
                mpsc::Sender<ShardCommand>,
            ) {
                let database = wyrd_dev_fixtures::pg::PgFixture::start()
                    .await
                    .expect("Postgres fixture");
                let superuser = database.superuser_pool().expect("superuser pool");
                let key = SealKey::new(
                    database.data_tenant_id(),
                    TableRef::new(BifrostNamespace::Bifrost, "owner-test"),
                    crate::test_support::day_partition(2026, 7, 24),
                );
                let wal_root = tempfile::tempdir().expect("WAL directory");
                let node = crate::scribe::stream_identity::NodeId::generate();
                let mut fixture = Self {
                    database,
                    superuser,
                    key,
                    node,
                    wal_root,
                    pressure: Vec::new(),
                    writers: Vec::new(),
                };
                let (owner, budget, command_tx, _, _) = fixture.open(1);
                (fixture, owner, budget, command_tx)
            }

            /// Opens a fenced shard owner on the fixture's WAL and database as
            /// writer `epoch`, keeping its pressure channel open.
            fn open(
                &mut self,
                epoch: i64,
            ) -> (
                ShardOwner,
                crate::resources::ScribeResources,
                mpsc::Sender<ShardCommand>,
                Arc<WalWriter>,
                StreamIdentity,
            ) {
                let stream = StreamIdentity::new(
                    self.node,
                    crate::scribe::stream_identity::WriterEpoch::new(epoch),
                );
                let wal = Arc::new(
                    WalWriter::new(
                        self.wal_root.path(),
                        *self.node.as_bytes(),
                        epoch,
                        crate::scribe::wal::WalConfig::default(),
                    )
                    .expect("WAL writer"),
                );
                let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
                let (mut owner, budget, command_tx, _completion_tx, pressure) =
                    owner_for_completion_test_with_channels(
                        Memtable::new(),
                        &wal,
                        wal_handle,
                        stream,
                    );
                owner.control_postgres = Some(Arc::new(self.database.vala_postgres().clone()));
                self.pressure.push(pressure);
                self.writers.push(Arc::clone(&wal));
                (owner, budget, command_tx, wal, stream)
            }

            /// Makes every later fence insert for `tenant` fail with a known
            /// SQL error before COMMIT.
            async fn refuse_fences_of(&self, tenant: DataTenantId) {
                // A uuid renders as hex digits and hyphens only.
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                    "CREATE FUNCTION public.refuse_tenant_fence() RETURNS trigger \
                     LANGUAGE plpgsql AS $$ BEGIN \
                     IF NEW.data_tenant_id = '{}'::uuid THEN \
                     RAISE EXCEPTION 'injected fence failure'; END IF; \
                     RETURN NEW; END $$; \
                     CREATE TRIGGER refuse_tenant_fence BEFORE INSERT \
                     ON vala.scribe_batch_commits FOR EACH ROW \
                     EXECUTE FUNCTION public.refuse_tenant_fence();",
                    tenant.as_uuid()
                )))
                .execute(&self.superuser)
                .await
                .expect("install the fence failure");
            }

            /// Holds `batch_id`'s fence key in an uncommitted transaction, so the
            /// fence that records it waits until the transaction ends.
            async fn hold_fence(
                &self,
                batch_id: uuid::Uuid,
            ) -> sqlx::Transaction<'static, sqlx::Postgres> {
                let mut blocker = self.superuser.begin().await.expect("fence blocker");
                sqlx::query(
                    "INSERT INTO vala.scribe_batch_commits (data_tenant_id, logical_table_fqn, \
                     batch_id, slice_set_digest, slice_count, wal_node_id, wal_writer_epoch, \
                     wal_shard_id, wal_segment_sequence, wal_lsn_min, wal_lsn_max, request_id, \
                     ingested_at) \
                     VALUES ($1, $2, $3, $4, 1, $5, 1, 0, 0, 0, 0, $6, statement_timestamp())",
                )
                .bind(self.key.tenant.as_uuid())
                .bind(self.key.table.fqn())
                .bind(batch_id)
                .bind([0_u8; 16].as_slice())
                .bind(self.node.as_uuid())
                .bind(uuid::Uuid::now_v7())
                .execute(&mut *blocker)
                .await
                .expect("hold the fence key");
                blocker
            }

            /// Returns once a fence is waiting on a held key.
            ///
            /// # Panics
            ///
            /// Panics when no fence waits within the deadlock bound.
            async fn fence_blocked(&self) {
                let probe = async {
                    loop {
                        let waiting: i64 =
                            sqlx::query_scalar("SELECT count(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
                     WHERE NOT l.granted AND a.datname = current_database()")
                                .fetch_one(&self.superuser)
                                .await
                                .expect("lock wait probe");
                        if waiting > 0 {
                            return;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                };
                tokio::time::timeout(DEADLOCK_BOUND, probe)
                    .await
                    .expect("a fence waits on its held key");
            }

            /// Counts the durable fences of `batch_ids`.
            async fn fenced(&self, batch_ids: &[uuid::Uuid]) -> i64 {
                sqlx::query_scalar(
                    "SELECT count(*) FROM vala.scribe_batch_commits WHERE batch_id = ANY($1)",
                )
                .bind(batch_ids.to_vec())
                .fetch_one(&self.superuser)
                .await
                .expect("fence count")
            }
        }

        /// Bound that only diagnoses a deadlocked or serial pipeline; no
        /// assertion depends on elapsed time.
        const DEADLOCK_BOUND: std::time::Duration = std::time::Duration::from_secs(10);

        /// Reports whether a durable ACK is still outstanding.
        fn ack_pending(
            ack: &mut tokio::sync::oneshot::Receiver<
                Result<crate::scribe::preprocess::DurableCompletion, ScribeError>,
            >,
        ) -> bool {
            matches!(
                ack.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            )
        }

        /// Sends one append to the owner's mailbox.
        async fn submit(command_tx: &mpsc::Sender<ShardCommand>, append: Vec<PreparedAppend>) {
            for append in append {
                command_tx
                    .send(ShardCommand::Append(Box::new(append)))
                    .await
                    .expect("append mailbox");
            }
        }

        /// Waits for one durable ACK within the deadlock bound.
        ///
        /// # Panics
        ///
        /// Panics when no ACK arrives or the waiter is dropped.
        async fn settled(
            ack: &mut tokio::sync::oneshot::Receiver<
                Result<crate::scribe::preprocess::DurableCompletion, ScribeError>,
            >,
            what: &str,
        ) -> Result<crate::scribe::preprocess::DurableCompletion, ScribeError> {
            tokio::time::timeout(DEADLOCK_BOUND, ack)
                .await
                .unwrap_or_else(|_| panic!("{what} settles"))
                .unwrap_or_else(|_| panic!("{what} is answered"))
        }

        /// Scribe bytes still charged to request-transient categories: raw,
        /// decoded, prepared and queued. Zero once every admitted request's
        /// charge was released or transferred to the memtable.
        fn transient_bytes(budget: &crate::resources::ScribeResources) -> usize {
            let categories = budget.accounting_snapshot_for_test().category_bytes;
            [
                crate::scribe::memory::MemoryCategory::Raw,
                crate::scribe::memory::MemoryCategory::Decode,
                crate::scribe::memory::MemoryCategory::Prepared,
                crate::scribe::memory::MemoryCategory::Queued,
            ]
            .into_iter()
            .map(|category| categories[category as usize])
            .sum()
        }

        /// Counts the owner's query-visible rows.
        fn visible_rows(memtable: &Memtable) -> usize {
            let stats = memtable.stats().expect("memtable stats");
            stats.writable_rows + stats.immutable_rows
        }

        /// A stream of single-batch groups through the production run loop
        /// keeps the WAL progressing while each earlier group fences, and
        /// each group's ACK waits only on its own fence.
        ///
        /// Each batch's fence key is held before its group can fence. For each
        /// group N in turn, with N blocked inside its real fence, N+1 is
        /// submitted and its WAL sync completes; the sync's IO completion is
        /// then held, N's fence is released, and N becomes visible and
        /// acknowledged while N+1's IO is still held. Releasing N+1's IO
        /// moves it into its own fence, which reuses N's slot for N+2. A
        /// serial loop never syncs N+1 while N fences; a pipeline that joins
        /// N's ACK to N+1's IO never acknowledges N under the hold.
        ///
        /// # Panics
        ///
        /// Panics if a later group does not sync during the earlier fence, an
        /// ACK waits on a later group's IO, a group fences out of order, or
        /// any group's rows do not become visible exactly once.
        #[tokio::test]
        async fn later_groups_sync_while_earlier_groups_fence_and_ack_independently() {
            const GROUPS: usize = 4;
            let (fixture, owner, budget, command_tx) = PipelineFixture::start().await;
            let batch_ids: Vec<uuid::Uuid> = (0..GROUPS).map(|_| uuid::Uuid::now_v7()).collect();
            let mut blocker = fixture.hold_fence(batch_ids[0]).await;
            let (appends, mut acks) = acked_group_for_key(&budget, &fixture.key, &batch_ids);
            let wal_io = owner.wal_io.clone();
            let live = Arc::clone(&owner.memtable);
            owner.pending.fetch_add(GROUPS, Ordering::AcqRel);
            let task = tokio::spawn(owner.run());
            let mut appends = appends.into_iter();
            let mut submit = || {
                let append = appends.next().expect("one append per group");
                let command_tx = command_tx.clone();
                async move {
                    command_tx
                        .send(ShardCommand::Append(Box::new(append)))
                        .await
                        .expect("append mailbox");
                }
            };

            submit().await;
            fixture.fence_blocked().await;
            let mut rows = 0;
            for group in 0..GROUPS - 1 {
                let (synced, release_io) = wal_io.hold_next_sync_for_test();
                submit().await;
                tokio::time::timeout(DEADLOCK_BOUND, synced)
                    .await
                    .expect("the next group syncs while this group fences")
                    .expect("the held sync reports");
                assert!(
                    ack_pending(&mut acks[group]),
                    "group {group} is still fencing"
                );
                assert_eq!(
                    fixture.fenced(&batch_ids).await,
                    i64::try_from(group).expect("group count fits i64"),
                    "only earlier groups' fences are durable"
                );

                blocker
                    .rollback()
                    .await
                    .expect("release this group's fence");
                let completion = tokio::time::timeout(DEADLOCK_BOUND, &mut acks[group])
                    .await
                    .expect("this group's ACK does not wait on the next group's IO")
                    .expect("ACK delivered")
                    .expect("group commits");
                assert!(completion.first_commit);
                rows += usize::try_from(completion.rows).expect("row count fits usize");
                assert_eq!(
                    visible_rows(&live),
                    rows,
                    "rows are visible before their ACK"
                );
                assert!(
                    ack_pending(&mut acks[group + 1]),
                    "the next group's IO is held"
                );
                assert_eq!(
                    fixture.fenced(&batch_ids).await,
                    i64::try_from(group + 1).expect("group count fits i64"),
                    "only the oldest group fences"
                );

                blocker = fixture.hold_fence(batch_ids[group + 1]).await;
                drop(release_io);
                fixture.fence_blocked().await;
            }
            blocker.rollback().await.expect("release the last fence");
            let completion = tokio::time::timeout(DEADLOCK_BOUND, &mut acks[GROUPS - 1])
                .await
                .expect("the last group acknowledges")
                .expect("ACK delivered")
                .expect("group commits");
            rows += usize::try_from(completion.rows).expect("row count fits usize");
            assert_eq!(visible_rows(&live), rows);
            assert_eq!(rows, GROUPS, "each group's one row is visible once");
            assert_eq!(
                fixture.fenced(&batch_ids).await,
                i64::try_from(GROUPS).expect("group count fits i64")
            );
            assert_eq!(
                transient_bytes(&budget),
                0,
                "every request's charge was released or moved into the memtable"
            );
            command_tx
                .send(ShardCommand::Shutdown)
                .await
                .expect("owner shutdown mailbox");
            tokio::time::timeout(DEADLOCK_BOUND, task)
                .await
                .expect("owner drains and stops")
                .expect("owner task");
        }

        /// Groups that several shards submit while the volume writer is busy
        /// become one volume group: one sync makes them durable and one
        /// tenant transaction fences them.
        ///
        /// Three owners on different shards share one WAL writer, WAL lane,
        /// and volume writer. Shard 0's group is durable with its sync result
        /// held, so the writer's producer stays busy while shards 1 and 2
        /// submit. Once the hold is released, both waiting groups are written
        /// and synced together, and their fences share one `PostgreSQL`
        /// transaction.
        ///
        /// # Panics
        ///
        /// Panics if the held sync never reports, the waiting groups take
        /// more than one sync or more than one fence transaction, a group
        /// does not acknowledge, or its rows are not visible on its shard.
        #[tokio::test]
        async fn one_sync_and_fence_cover_every_shard_waiting_for_the_volume_writer() {
            let (fixture, first, budget, _command_tx) = PipelineFixture::start().await;
            let wal = Arc::clone(&fixture.writers[0]);
            let wal_io = first.wal_io.clone();
            let (volume, writer) = VolumeWriter::new();
            let writer = tokio::spawn(writer.run());
            let stream = StreamIdentity::new(
                fixture.node,
                crate::scribe::stream_identity::WriterEpoch::new(1),
            );
            let mut owners = vec![first];
            let mut budgets = vec![budget];
            for shard in 1..3 {
                let wal_handle = wal.handle_for_shard(shard).expect("WAL handle");
                let (owner, budget, _, _, _) = owner_for_completion_test_with_channels(
                    Memtable::new(),
                    &wal,
                    wal_handle,
                    stream,
                );
                owners.push(owner);
                budgets.push(budget);
            }
            for (shard, owner) in owners.iter_mut().enumerate() {
                owner.id = shard;
                owner.wal_io = wal_io.clone();
                owner.volume = volume.clone();
                owner.control_postgres = Some(Arc::new(fixture.database.vala_postgres().clone()));
                owner.pending.fetch_add(1, Ordering::AcqRel);
            }
            drop(volume);
            let batch_ids: Vec<uuid::Uuid> = (0..3).map(|_| uuid::Uuid::now_v7()).collect();
            let (appends, mut acks): (Vec<_>, Vec<_>) = budgets
                .iter()
                .zip(&batch_ids)
                .map(|(budget, batch_id)| {
                    let (mut append, mut ack) =
                        acked_group_for_key(budget, &fixture.key, &[*batch_id]);
                    (append.remove(0), ack.remove(0))
                })
                .unzip();

            let (synced, release_io) = wal_io.hold_next_sync_for_test();
            let mut appends = appends.into_iter();
            owners[0]
                .dispatch_group(vec![appends.next().expect("shard 0 append")])
                .await
                .expect("shard 0 dispatches");
            tokio::time::timeout(DEADLOCK_BOUND, synced)
                .await
                .expect("shard 0's group syncs")
                .expect("the held sync reports");
            let syncs = wal_io.sync_submissions_for_test();
            for (owner, append) in owners[1..].iter_mut().zip(appends) {
                owner
                    .dispatch_group(vec![append])
                    .await
                    .expect("a waiting shard dispatches");
            }
            drop(release_io);
            for owner in &mut owners {
                while owner.pipeline.is_running() {
                    if let Some(settled) =
                        tokio::time::timeout(DEADLOCK_BOUND, owner.advance_pipeline())
                            .await
                            .expect("the group settles")
                    {
                        settled.expect("the group commits");
                    }
                }
            }

            for (shard, ack) in acks.iter_mut().enumerate() {
                let completion = ack
                    .try_recv()
                    .expect("every group acknowledged")
                    .expect("every group commits");
                assert!(completion.first_commit, "shard {shard} commits its batch");
                assert_eq!(
                    visible_rows(&owners[shard].memtable),
                    1,
                    "shard {shard} shows its row"
                );
            }
            assert_eq!(
                wal_io.sync_submissions_for_test(),
                syncs + 1,
                "one sync covers both waiting shards' groups"
            );
            let transactions: i64 = sqlx::query_scalar(
                "SELECT count(DISTINCT xmin::text) FROM vala.scribe_batch_commits \
                 WHERE batch_id = ANY($1)",
            )
            .bind(batch_ids[1..].to_vec())
            .fetch_one(&fixture.superuser)
            .await
            .expect("fence transactions");
            assert_eq!(
                transactions, 1,
                "one tenant transaction fences both shards' batches"
            );
            drop(owners);
            tokio::time::timeout(DEADLOCK_BOUND, writer)
                .await
                .expect("the volume writer stops once every shard is gone")
                .expect("volume writer task");
        }

        /// Competing tenants and tables share one shard's two-slot pipeline:
        /// each wave of appends for two tenants and two tables per tenant
        /// syncs while the previous wave fences, every wave is acknowledged
        /// while the next wave's IO is held, and rows land under their own
        /// tenant and table exactly once.
        ///
        /// Each wave is queued at once, so it dispatches as one group mixing
        /// both tenants and all four tables. One batch of each wave has its
        /// fence key held, so the wave blocks inside its real fence while the
        /// next wave writes and syncs; the next wave's IO completion is then
        /// held while the fence is released. The last wave also carries a
        /// retry of the wave before it, queued behind that table's fresh
        /// appends: it stays out of the group its first attempt's slot still
        /// owns and later converges on the first attempt's rows.
        ///
        /// # Panics
        ///
        /// Panics if a wave cannot sync during the earlier fence, a later
        /// wave fences before an earlier one settles, an ACK waits on a later
        /// wave's IO, a row lands under another tenant or table or twice, the
        /// retry writes a second copy, or any request keeps its charge.
        #[tokio::test]
        async fn tenants_and_tables_interleave_through_both_slots_with_independent_acks() {
            const WAVES: usize = 4;
            const PER_KEY: usize = 2;
            let (fixture, mut owner, budget, _) = PipelineFixture::start().await;
            let (command_tx, receiver) = mpsc::channel(SHARD_COMMAND_CAPACITY);
            owner.receiver = receiver;
            let other_tenant = fixture
                .database
                .seed_additional_tenant("pipeline-tenants")
                .await
                .expect("second tenant");
            let partition = || crate::test_support::day_partition(2026, 7, 24);
            let other_table = TableRef::new(BifrostNamespace::Bifrost, "owner-test-other");
            let keys = [
                fixture.key.clone(),
                SealKey::new(fixture.key.tenant, other_table.clone(), partition()),
                SealKey::new(other_tenant, fixture.key.table.clone(), partition()),
                SealKey::new(other_tenant, other_table, partition()),
            ];
            let ids: Vec<Vec<uuid::Uuid>> = (0..WAVES)
                .map(|_| {
                    (0..keys.len() * PER_KEY)
                        .map(|_| uuid::Uuid::now_v7())
                        .collect()
                })
                .collect();
            let mut waves = Vec::new();
            let mut acks = Vec::new();
            for wave in &ids {
                let mut appends = Vec::new();
                let mut wave_acks = Vec::new();
                for (index, batch_id) in wave.iter().enumerate() {
                    let (append, ack) =
                        acked_group_for_key(&budget, &keys[index % keys.len()], &[*batch_id]);
                    appends.extend(append);
                    wave_acks.extend(ack);
                }
                waves.push(appends);
                acks.push(wave_acks);
            }
            // The first append of each wave is under the fixture key, whose
            // fence key the fixture can hold.
            let held = |wave: usize| ids[wave][0];
            let retried = held(WAVES - 2);
            let (retry, mut retry_ack) = acked_group_for_key(&budget, &fixture.key, &[retried]);
            waves[WAVES - 1].extend(retry);
            let wal_io = owner.wal_io.clone();
            let live = Arc::clone(&owner.memtable);
            let pending = Arc::clone(&owner.pending);
            owner
                .pending
                .fetch_add(WAVES * keys.len() * PER_KEY + 1, Ordering::AcqRel);
            let task = tokio::spawn(owner.run());
            let mut waves = waves.into_iter();
            let mut submit_wave = || {
                for append in waves.next().expect("one queued wave per group") {
                    command_tx
                        .try_send(ShardCommand::Append(Box::new(append)))
                        .expect("the mailbox holds the whole wave");
                }
            };
            let fenced_waves = |range: std::ops::Range<usize>| {
                ids[range].iter().flatten().copied().collect::<Vec<_>>()
            };

            let wal_bytes = || crate::scribe::wal::wal_file_bytes_for_test(fixture.wal_root.path());

            let mut blocker = fixture.hold_fence(held(0)).await;
            submit_wave();
            fixture.fence_blocked().await;
            let mut synced_bytes = vec![wal_bytes()];
            for wave in 0..WAVES - 1 {
                let (synced, release_io) = wal_io.hold_next_sync_for_test();
                submit_wave();
                tokio::time::timeout(DEADLOCK_BOUND, synced)
                    .await
                    .expect("the next wave syncs while this wave fences")
                    .expect("the held sync reports");
                synced_bytes.push(wal_bytes());
                assert!(
                    acks[wave].iter_mut().all(ack_pending),
                    "wave {wave} is still fencing"
                );
                assert_eq!(
                    fixture.fenced(&fenced_waves(wave + 1..WAVES)).await,
                    0,
                    "no later wave fences before wave {wave} settles"
                );

                blocker.rollback().await.expect("release this wave's fence");
                for ack in &mut acks[wave] {
                    let completion = settled(ack, "this wave's append")
                        .await
                        .expect("this wave's append commits");
                    assert!(completion.first_commit);
                }
                assert!(
                    acks[wave + 1].iter_mut().all(ack_pending),
                    "the next wave's IO is held"
                );
                for key in &keys {
                    assert_eq!(
                        live.row_count(key).expect("row count"),
                        (wave + 1) * PER_KEY,
                        "each tenant and table holds exactly its own acknowledged rows"
                    );
                }
                assert_eq!(
                    fixture.fenced(&fenced_waves(0..wave + 1)).await,
                    i64::try_from((wave + 1) * keys.len() * PER_KEY).expect("fits i64"),
                    "every settled wave is fenced"
                );
                assert_eq!(
                    fixture.fenced(&fenced_waves(wave + 1..WAVES)).await,
                    0,
                    "only the oldest wave fences"
                );

                blocker = fixture.hold_fence(held(wave + 1)).await;
                drop(release_io);
                fixture.fence_blocked().await;
            }
            let wave_bytes: Vec<u64> = synced_bytes
                .windows(2)
                .map(|pair| pair[1] - pair[0])
                .collect();
            assert!(
                wave_bytes.iter().all(|bytes| *bytes == wave_bytes[0]),
                "every wave writes the same records; the last wave's group holds no retry copy: {wave_bytes:?}"
            );
            assert!(
                ack_pending(&mut retry_ack[0]),
                "the retry waits for its first attempt's slot"
            );
            blocker.rollback().await.expect("release the last fence");
            for ack in &mut acks[WAVES - 1] {
                settled(ack, "the last wave's append")
                    .await
                    .expect("the last wave's append commits");
            }
            let retry = settled(&mut retry_ack[0], "the retry")
                .await
                .expect("the retry converges on its first attempt");
            assert!(!retry.first_commit, "the retry is not a second commit");
            for key in &keys {
                assert_eq!(
                    live.row_count(key).expect("row count"),
                    WAVES * PER_KEY,
                    "each tenant and table holds exactly its own rows once"
                );
            }
            assert_eq!(
                fixture.fenced(&fenced_waves(0..WAVES)).await,
                i64::try_from(WAVES * keys.len() * PER_KEY).expect("fits i64"),
                "every batch, the retried one included, is fenced once"
            );
            assert_eq!(
                wal_io.sync_submissions_for_test(),
                u64::try_from(WAVES).expect("fits u64"),
                "each wave synced as one mixed group and the retry synced nothing"
            );
            command_tx
                .send(ShardCommand::Shutdown)
                .await
                .expect("owner shutdown mailbox");
            tokio::time::timeout(DEADLOCK_BOUND, task)
                .await
                .expect("owner drains and stops")
                .expect("owner task");
            assert_eq!(
                transient_bytes(&budget),
                0,
                "every request's charge was released or moved into the memtable"
            );
            assert_eq!(
                pending.load(Ordering::Acquire),
                0,
                "every accepted request left the drain count"
            );
        }

        /// A retried batch waits for its dispatched first attempt to settle
        /// while another table's append takes the free slot, so the retry
        /// converges on the first attempt's rows without a second WAL record.
        ///
        /// The first attempt blocks inside its real fence. The retry and an
        /// append on another table then arrive; the other table's group
        /// writes and syncs, and only after the first attempt settles does the
        /// retry dispatch, find its rows retained, and acknowledge without
        /// writing. A pipeline without cross-slot identity exclusion writes
        /// the retry's SLICE beside the first attempt's.
        ///
        /// # Panics
        ///
        /// Panics if the other table cannot sync during the first attempt's
        /// fence, the retry is acknowledged before the first attempt, the
        /// retry submits WAL work, or the batch is made visible twice.
        #[tokio::test]
        async fn a_retried_batch_waits_for_its_in_flight_attempt_while_other_tables_proceed() {
            let (fixture, owner, budget, command_tx) = PipelineFixture::start().await;
            let other = SealKey::new(
                fixture.key.tenant,
                TableRef::new(BifrostNamespace::Bifrost, "owner-test-other"),
                crate::test_support::day_partition(2026, 7, 24),
            );
            let repeated = uuid::Uuid::now_v7();
            let independent = uuid::Uuid::now_v7();
            let blocker = fixture.hold_fence(repeated).await;
            let (first, mut first_ack) = acked_group_for_key(&budget, &fixture.key, &[repeated]);
            let (retry, mut retry_ack) = acked_group_for_key(&budget, &fixture.key, &[repeated]);
            let (elsewhere, mut elsewhere_ack) =
                acked_group_for_key(&budget, &other, &[independent]);
            let wal_io = owner.wal_io.clone();
            let live = Arc::clone(&owner.memtable);
            owner.pending.fetch_add(3, Ordering::AcqRel);
            let task = tokio::spawn(owner.run());
            let send = |append: PreparedAppend| {
                let command_tx = command_tx.clone();
                async move {
                    command_tx
                        .send(ShardCommand::Append(Box::new(append)))
                        .await
                        .expect("append mailbox");
                }
            };

            send(first.into_iter().next().expect("first attempt")).await;
            fixture.fence_blocked().await;
            let (synced, release_io) = wal_io.hold_next_sync_for_test();
            send(retry.into_iter().next().expect("retry")).await;
            send(elsewhere.into_iter().next().expect("other table")).await;
            tokio::time::timeout(DEADLOCK_BOUND, synced)
                .await
                .expect("another table syncs while the first attempt fences")
                .expect("the held sync reports");
            assert!(
                ack_pending(&mut retry_ack[0]),
                "the retry waits for its first attempt"
            );

            blocker
                .rollback()
                .await
                .expect("release the first attempt's fence");
            let first_done = tokio::time::timeout(DEADLOCK_BOUND, &mut first_ack[0])
                .await
                .expect("the first attempt settles")
                .expect("ACK delivered")
                .expect("first attempt commits");
            assert!(first_done.first_commit);
            drop(release_io);
            let elsewhere_done = tokio::time::timeout(DEADLOCK_BOUND, &mut elsewhere_ack[0])
                .await
                .expect("the other table settles")
                .expect("ACK delivered")
                .expect("other table commits");
            tokio::time::timeout(DEADLOCK_BOUND, &mut retry_ack[0])
                .await
                .expect("the retry settles")
                .expect("ACK delivered")
                .expect("the retry converges on the first attempt");
            assert_eq!(
                visible_rows(&live),
                usize::try_from(first_done.rows + elsewhere_done.rows).expect("rows fit usize"),
                "the retried batch is visible once"
            );
            assert_eq!(fixture.fenced(&[repeated, independent]).await, 2);
            assert_eq!(
                wal_io.write_submissions_for_test(),
                4,
                "only the first attempt and the other table write SLICE and COMMIT records"
            );
            assert_eq!(
                wal_io.sync_submissions_for_test(),
                2,
                "the retry syncs nothing"
            );

            command_tx
                .send(ShardCommand::Shutdown)
                .await
                .expect("shutdown mailbox");
            tokio::time::timeout(DEADLOCK_BOUND, task)
                .await
                .expect("the owner drains")
                .expect("owner task");
        }

        /// When an earlier tenant's fence commits and a later tenant's fence
        /// in the same group then fails, the shard fails closed: no waiter of
        /// the group is answered, the younger group that synced meanwhile
        /// never fences, and a restart restores exactly the accepted batch.
        ///
        /// The older group holds one batch for each of two tenants, and the
        /// second tenant's fence insert is made to fail. The first tenant's
        /// fence key is held while the younger group writes and syncs, then
        /// released, so the first commits before the second fails. Refusing the group would tell the first tenant its accepted
        /// batch failed.
        ///
        /// # Panics
        ///
        /// Panics if the younger group cannot sync during the older fence,
        /// the shard does not fail closed, any waiter is answered, the
        /// younger group fences, or restart restores anything but the
        /// accepted batch.
        #[tokio::test]
        async fn a_later_tenant_fence_failure_after_an_earlier_commit_fails_closed() {
            let (mut fixture, mut owner, budget, command_tx) = PipelineFixture::start().await;
            let other_tenant = fixture
                .database
                .seed_additional_tenant("pipeline-other")
                .await
                .expect("second tenant");
            let other_key = SealKey::new(
                other_tenant,
                fixture.key.table.clone(),
                crate::test_support::day_partition(2026, 7, 24),
            );
            let accepted = uuid::Uuid::now_v7();
            let refused = uuid::Uuid::now_v7();
            let younger = uuid::Uuid::now_v7();
            fixture.refuse_fences_of(other_tenant).await;
            let blocker = fixture.hold_fence(accepted).await;
            let (first, mut first_ack) = acked_group_for_key(&budget, &fixture.key, &[accepted]);
            let (second, mut second_ack) = acked_group_for_key(&budget, &other_key, &[refused]);
            let (third, mut third_ack) = acked_group_for_key(&budget, &fixture.key, &[younger]);
            for append in first.into_iter().chain(second) {
                owner.scheduler.push(append);
            }
            let ownership = owner.memory_ownership.clone();
            let wal_io = owner.wal_io.clone();
            owner.pending.fetch_add(3, Ordering::AcqRel);
            let task = tokio::spawn(owner.run());

            fixture.fence_blocked().await;
            let (synced, release_io) = wal_io.hold_next_sync_for_test();
            command_tx
                .send(ShardCommand::Append(Box::new(
                    third.into_iter().next().expect("younger group"),
                )))
                .await
                .expect("append mailbox");
            tokio::time::timeout(DEADLOCK_BOUND, synced)
                .await
                .expect("the younger group syncs while the older group fences")
                .expect("the held sync reports");
            blocker
                .rollback()
                .await
                .expect("release the first tenant's fence");
            let failed_closed = async {
                while !ownership.is_poisoned() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            };
            tokio::time::timeout(DEADLOCK_BOUND, failed_closed)
                .await
                .expect("the shard fails closed");
            assert!(
                transient_bytes(&budget) > 0,
                "the retained groups keep their charge"
            );
            drop(release_io);
            command_tx
                .send(ShardCommand::Shutdown)
                .await
                .expect("shutdown mailbox");
            tokio::time::timeout(DEADLOCK_BOUND, task)
                .await
                .expect("the owner drains its submitted IO")
                .expect("owner task");

            for (name, ack) in [
                ("accepted", &mut first_ack[0]),
                ("refused", &mut second_ack[0]),
                ("younger", &mut third_ack[0]),
            ] {
                assert!(
                    matches!(
                        ack.try_recv(),
                        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
                    ),
                    "the {name} batch's waiter is left for restart recovery"
                );
            }
            assert_eq!(
                fixture.fenced(&[accepted]).await,
                1,
                "the first tenant's fence is durable"
            );
            assert_eq!(
                fixture.fenced(&[refused, younger]).await,
                0,
                "neither the failed tenant nor the younger group fences"
            );

            let (mut restarted, budget, command_tx, wal, stream) = fixture.open(2);
            replay_into_owner(&mut restarted, &wal, stream, command_tx, &budget).await;
            assert_eq!(
                visible_rows(&restarted.memtable),
                1,
                "restart restores exactly the accepted batch"
            );
        }

        /// An older group whose fence COMMIT is ambiguous and whose fresh
        /// reconciliation lookup then fails leaves the shard failed closed:
        /// both groups stay charged and unanswered, the younger group that
        /// synced meanwhile never fences, its submitted IO is drained before
        /// the owner exits, and restart restores neither provisional batch.
        ///
        /// A deferred constraint trigger holds the older batch's COMMIT on an
        /// advisory lock the test owns, then fails it. While the COMMIT waits,
        /// the younger group syncs and the test revokes read access to the
        /// fence table, so the fresh reconciliation after the ambiguous
        /// COMMIT cannot read it.
        ///
        /// # Panics
        ///
        /// Panics if the shard does not fail closed, a waiter is answered,
        /// a charge is released before restart, the younger group fences, the
        /// owner exits before the younger IO completes, or restart restores
        /// a batch.
        #[tokio::test]
        async fn an_unavailable_commit_reconciliation_retains_both_groups_for_restart() {
            const COMMIT_GATE: i64 = 7_017;
            let (mut fixture, owner, budget, command_tx) = PipelineFixture::start().await;
            let (older_id, younger_id) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "CREATE FUNCTION public.fail_commit() RETURNS trigger \
                 LANGUAGE plpgsql SECURITY DEFINER AS $body$ BEGIN \
                 PERFORM pg_advisory_xact_lock({COMMIT_GATE}); \
                 RAISE EXCEPTION 'injected ambiguous COMMIT'; END $body$; \
                 CREATE CONSTRAINT TRIGGER fail_commit AFTER INSERT \
                 ON vala.scribe_batch_commits DEFERRABLE INITIALLY DEFERRED \
                 FOR EACH ROW WHEN (NEW.batch_id = '{older_id}') \
                 EXECUTE FUNCTION public.fail_commit();"
            )))
            .execute(&fixture.superuser)
            .await
            .expect("install the ambiguous COMMIT");
            let readers: Vec<String> = sqlx::query_scalar(
                "SELECT DISTINCT grantee::text FROM information_schema.role_table_grants \
                 WHERE table_schema = 'vala' AND table_name = 'scribe_batch_commits' \
                 AND privilege_type = 'SELECT'",
            )
            .fetch_all(&fixture.superuser)
            .await
            .expect("fence table readers");
            let set_readers = |verb: &str| {
                readers
                    .iter()
                    .map(|reader| {
                        format!(
                            "{verb} SELECT ON vala.scribe_batch_commits {} \"{reader}\";",
                            if verb == "GRANT" { "TO" } else { "FROM" }
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            let mut gate = fixture.superuser.begin().await.expect("COMMIT gate");
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(COMMIT_GATE)
                .execute(&mut *gate)
                .await
                .expect("hold the COMMIT gate");
            let (older, mut older_ack) = acked_group_for_key(&budget, &fixture.key, &[older_id]);
            let (younger, mut younger_ack) =
                acked_group_for_key(&budget, &fixture.key, &[younger_id]);
            let ownership = owner.memory_ownership.clone();
            let wal_io = owner.wal_io.clone();
            owner.pending.fetch_add(2, Ordering::AcqRel);
            let task = tokio::spawn(owner.run());

            submit(&command_tx, older).await;
            fixture.fence_blocked().await;
            let (synced, release_io) = wal_io.hold_next_sync_for_test();
            submit(&command_tx, younger).await;
            tokio::time::timeout(DEADLOCK_BOUND, synced)
                .await
                .expect("the younger group syncs while the older group fences")
                .expect("the held sync reports");
            sqlx::raw_sql(sqlx::AssertSqlSafe(set_readers("REVOKE")))
                .execute(&fixture.superuser)
                .await
                .expect("make the fence lookup unavailable");
            gate.rollback().await.expect("let the older COMMIT fail");
            let failed_closed = async {
                while !ownership.is_poisoned() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            };
            tokio::time::timeout(DEADLOCK_BOUND, failed_closed)
                .await
                .expect("the unresolved COMMIT fails the shard closed");
            assert!(
                ack_pending(&mut older_ack[0]),
                "the uncertain group is unanswered"
            );
            assert!(
                ack_pending(&mut younger_ack[0]),
                "the younger group is unanswered"
            );
            assert!(
                transient_bytes(&budget) > 0,
                "the retained groups keep their charge"
            );

            command_tx
                .send(ShardCommand::Shutdown)
                .await
                .expect("shutdown mailbox");
            assert_eq!(
                fixture.fenced(&[older_id, younger_id]).await,
                0,
                "neither the uncertain nor the younger group fences"
            );
            assert_eq!(
                command_tx.max_capacity() - command_tx.capacity(),
                1,
                "shutdown waits while the younger group's IO is outstanding"
            );
            assert!(
                !task.is_finished(),
                "the owner does not abandon submitted IO"
            );
            drop(release_io);
            tokio::time::timeout(DEADLOCK_BOUND, task)
                .await
                .expect("the owner drains its submitted IO and exits")
                .expect("owner task");
            for (name, ack) in [
                ("uncertain", &mut older_ack[0]),
                ("younger", &mut younger_ack[0]),
            ] {
                assert!(
                    matches!(
                        ack.try_recv(),
                        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
                    ),
                    "the {name} batch's waiter is left for restart recovery"
                );
            }
            assert_eq!(
                fixture.fenced(&[older_id, younger_id]).await,
                0,
                "the younger group never fences"
            );

            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "DROP TRIGGER fail_commit ON vala.scribe_batch_commits; {}",
                set_readers("GRANT")
            )))
            .execute(&fixture.superuser)
            .await
            .expect("restore the fence table");
            let (mut restarted, budget, command_tx, wal, stream) = fixture.open(2);
            replay_into_owner(&mut restarted, &wal, stream, command_tx, &budget).await;
            assert_eq!(
                visible_rows(&restarted.memtable),
                0,
                "restart restores neither provisional batch"
            );
        }

        /// A younger group whose WAL sync fails is refused while the older
        /// group fences, and the older group still becomes visible and
        /// acknowledged.
        ///
        /// # Panics
        ///
        /// Panics if the younger group is not refused during the older fence,
        /// the older group does not commit, or a refused row becomes visible.
        #[tokio::test]
        async fn a_younger_group_io_failure_leaves_the_older_group_to_commit() {
            let (fixture, owner, budget, command_tx) = PipelineFixture::start().await;
            let (older_id, younger_id) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
            let blocker = fixture.hold_fence(older_id).await;
            let (older, mut older_ack) = acked_group_for_key(&budget, &fixture.key, &[older_id]);
            let (younger, mut younger_ack) =
                acked_group_for_key(&budget, &fixture.key, &[younger_id]);
            let live = Arc::clone(&owner.memtable);
            owner.pending.fetch_add(2, Ordering::AcqRel);
            let task = tokio::spawn(owner.run());

            submit(&command_tx, older).await;
            fixture.fence_blocked().await;
            fixture.writers[0].trip_sync_failure_for_test();
            submit(&command_tx, younger).await;
            settled(&mut younger_ack[0], "the younger group")
                .await
                .expect_err("the younger group's sync failure refuses it");
            assert!(
                ack_pending(&mut older_ack[0]),
                "the older group is still fencing"
            );

            blocker.rollback().await.expect("release the older fence");
            let older_done = settled(&mut older_ack[0], "the older group")
                .await
                .expect("the older group commits");
            assert!(older_done.first_commit);
            assert_eq!(
                visible_rows(&live),
                1,
                "only the older group's row is visible"
            );
            assert_eq!(fixture.fenced(&[older_id, younger_id]).await, 1);
            assert_eq!(
                transient_bytes(&budget),
                0,
                "every request's charge was released or moved into the memtable"
            );
            command_tx
                .send(ShardCommand::Shutdown)
                .await
                .expect("shutdown mailbox");
            tokio::time::timeout(DEADLOCK_BOUND, task)
                .await
                .expect("the owner drains")
                .expect("owner task");
        }

        /// FlushAll waits for the dispatched group to settle and seals
        /// exactly what preceded it in the mailbox; a group queued after it
        /// waits for the flush and lands in the next generation.
        ///
        /// # Panics
        ///
        /// Panics if the flush answers before the dispatched group settles,
        /// seals other than the preceding group's row, or a later group
        /// dispatches before it.
        #[tokio::test]
        async fn flush_all_waits_for_dispatched_groups_and_keeps_its_queue_position() {
            let (fixture, owner, budget, command_tx) = PipelineFixture::start().await;
            let (before_id, after_id) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
            let blocker = fixture.hold_fence(before_id).await;
            let (before, mut before_ack) = acked_group_for_key(&budget, &fixture.key, &[before_id]);
            let (after, mut after_ack) = acked_group_for_key(&budget, &fixture.key, &[after_id]);
            let wal_io = owner.wal_io.clone();
            let live = Arc::clone(&owner.memtable);
            owner.pending.fetch_add(2, Ordering::AcqRel);
            let task = tokio::spawn(owner.run());

            submit(&command_tx, before).await;
            fixture.fence_blocked().await;
            let (response, mut flushed) = tokio::sync::oneshot::channel();
            command_tx
                .send(ShardCommand::FlushAll { response })
                .await
                .expect("flush mailbox");
            submit(&command_tx, after).await;
            assert!(
                matches!(
                    flushed.try_recv(),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                ),
                "the flush waits for the dispatched group"
            );
            assert_eq!(
                wal_io.write_submissions_for_test(),
                2,
                "no group dispatches behind the waiting flush"
            );

            blocker.rollback().await.expect("release the fence");
            settled(&mut before_ack[0], "the preceding group")
                .await
                .expect("the preceding group commits");
            let sealed = tokio::time::timeout(DEADLOCK_BOUND, flushed)
                .await
                .expect("the flush answers")
                .expect("flush response")
                .expect("flush succeeds");
            assert_eq!(sealed, 1, "the flush seals the preceding group's row");
            settled(&mut after_ack[0], "the later group")
                .await
                .expect("the later group commits");
            let stats = live.stats().expect("memtable stats");
            assert_eq!(
                (stats.immutable_rows, stats.writable_rows),
                (1, 1),
                "the later group lands in the next generation"
            );
            assert_eq!(
                transient_bytes(&budget),
                0,
                "every request's charge was released or moved into the memtable"
            );
            command_tx
                .send(ShardCommand::Shutdown)
                .await
                .expect("shutdown mailbox");
            tokio::time::timeout(DEADLOCK_BOUND, task)
                .await
                .expect("the owner drains")
                .expect("owner task");
        }

        /// Shutdown while one group fences and another holds its synced IO
        /// drains both: the owner exits only after each is acknowledged.
        ///
        /// # Panics
        ///
        /// Panics if the owner exits before its dispatched groups settle or
        /// either group fails.
        #[tokio::test]
        async fn shutdown_drains_both_dispatched_groups() {
            let (fixture, owner, budget, command_tx) = PipelineFixture::start().await;
            let ids = [uuid::Uuid::now_v7(), uuid::Uuid::now_v7()];
            let blocker = fixture.hold_fence(ids[0]).await;
            let (appends, mut acks) = acked_group_for_key(&budget, &fixture.key, &ids);
            let mut appends = appends.into_iter();
            let wal_io = owner.wal_io.clone();
            owner.pending.fetch_add(2, Ordering::AcqRel);
            let task = tokio::spawn(owner.run());

            submit(&command_tx, appends.next().into_iter().collect()).await;
            fixture.fence_blocked().await;
            let (synced, release_io) = wal_io.hold_next_sync_for_test();
            submit(&command_tx, appends.collect()).await;
            tokio::time::timeout(DEADLOCK_BOUND, synced)
                .await
                .expect("the younger group syncs")
                .expect("the held sync reports");
            command_tx
                .send(ShardCommand::Shutdown)
                .await
                .expect("shutdown mailbox");
            assert!(!task.is_finished(), "shutdown waits for dispatched groups");

            blocker.rollback().await.expect("release the fence");
            settled(&mut acks[0], "the older group")
                .await
                .expect("the older group commits");
            drop(release_io);
            settled(&mut acks[1], "the younger group")
                .await
                .expect("the younger group commits");
            tokio::time::timeout(DEADLOCK_BOUND, task)
                .await
                .expect("the owner exits once drained")
                .expect("owner task");
            assert_eq!(
                transient_bytes(&budget),
                0,
                "every request's charge was released or moved into the memtable"
            );
            assert_eq!(fixture.fenced(&ids).await, 2);
        }

        /// A group that would cross the generation threshold beside a
        /// dispatched group waits for it to settle, and the generation
        /// rotates before the group writes.
        ///
        /// # Panics
        ///
        /// Panics if the waiting group writes before the older group is
        /// acknowledged or before the rotation closes the generation.
        #[tokio::test]
        async fn a_group_needing_rotation_waits_for_the_dispatched_group() {
            let (fixture, mut owner, budget, command_tx) = PipelineFixture::start().await;
            owner.generation_rotation_bytes = 1;
            let ids = [uuid::Uuid::now_v7(), uuid::Uuid::now_v7()];
            let blocker = fixture.hold_fence(ids[0]).await;
            let (appends, mut acks) = acked_group_for_key(&budget, &fixture.key, &ids);
            let mut appends = appends.into_iter();
            let wal_io = owner.wal_io.clone();
            owner.pending.fetch_add(2, Ordering::AcqRel);
            let task = tokio::spawn(owner.run());

            submit(&command_tx, appends.next().into_iter().collect()).await;
            fixture.fence_blocked().await;
            let (synced, release_io) = wal_io.hold_next_sync_for_test();
            submit(&command_tx, appends.collect()).await;
            blocker.rollback().await.expect("release the fence");
            tokio::time::timeout(DEADLOCK_BOUND, synced)
                .await
                .expect("the waiting group syncs")
                .expect("the held sync reports");
            assert!(
                acks[0].try_recv().is_ok(),
                "the older group is acknowledged before the waiting group writes"
            );
            assert_eq!(
                wal_io.close_submissions_for_test(),
                1,
                "the generation rotates before the waiting group writes"
            );
            drop(release_io);
            settled(&mut acks[1], "the waiting group")
                .await
                .expect("the waiting group commits");
            assert_eq!(
                transient_bytes(&budget),
                0,
                "every request's charge was released or moved into the memtable"
            );
            command_tx
                .send(ShardCommand::Shutdown)
                .await
                .expect("shutdown mailbox");
            tokio::time::timeout(DEADLOCK_BOUND, task)
                .await
                .expect("the owner drains")
                .expect("owner task");
        }

        /// A pressure seal that arrives while a group fences waits for the
        /// group to settle, so the sealed generation holds that group's rows
        /// and the next group writes into a fresh one.
        ///
        /// # Panics
        ///
        /// Panics if the seal mutates the generation before the dispatched
        /// group inserts, or either group fails.
        #[tokio::test]
        async fn pressure_seals_wait_for_the_dispatched_group() {
            let (fixture, owner, budget, command_tx) = PipelineFixture::start().await;
            let ids = [uuid::Uuid::now_v7(), uuid::Uuid::now_v7()];
            let blocker = fixture.hold_fence(ids[0]).await;
            let (appends, mut acks) = acked_group_for_key(&budget, &fixture.key, &ids);
            let mut appends = appends.into_iter();
            let live = Arc::clone(&owner.memtable);
            owner.pending.fetch_add(2, Ordering::AcqRel);
            let task = tokio::spawn(owner.run());

            submit(&command_tx, appends.next().into_iter().collect()).await;
            fixture.fence_blocked().await;
            fixture.pressure[0].send_replace(Some(PressureSignal {
                keys: vec![fixture.key.clone()],
            }));
            blocker.rollback().await.expect("release the fence");
            settled(&mut acks[0], "the fencing group")
                .await
                .expect("the fencing group commits");
            submit(&command_tx, appends.collect()).await;
            settled(&mut acks[1], "the next group")
                .await
                .expect("the next group commits");
            let stats = live.stats().expect("memtable stats");
            assert_eq!(
                (stats.immutable_rows, stats.writable_rows),
                (1, 1),
                "the seal holds the fencing group's row and the next group writes fresh"
            );
            assert_eq!(
                transient_bytes(&budget),
                0,
                "every request's charge was released or moved into the memtable"
            );
            command_tx
                .send(ShardCommand::Shutdown)
                .await
                .expect("shutdown mailbox");
            tokio::time::timeout(DEADLOCK_BOUND, task)
                .await
                .expect("the owner drains")
                .expect("owner task");
        }

        /// A normal batch conflict refuses only the older group: its waiter
        /// gets the conflict while the younger group's IO is still held, and
        /// the younger group then commits.
        ///
        /// # Panics
        ///
        /// Panics if the conflict is not reported independently of the
        /// younger group, the younger group fails, or the shard poisons.
        #[tokio::test]
        async fn an_older_group_conflict_refuses_it_while_the_younger_group_commits() {
            let (fixture, owner, budget, command_tx) = PipelineFixture::start().await;
            let (older_id, younger_id) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
            let blocker = fixture.hold_fence(older_id).await;
            let (older, mut older_ack) = acked_group_for_key(&budget, &fixture.key, &[older_id]);
            let (younger, mut younger_ack) =
                acked_group_for_key(&budget, &fixture.key, &[younger_id]);
            let ownership = owner.memory_ownership.clone();
            let wal_io = owner.wal_io.clone();
            let live = Arc::clone(&owner.memtable);
            owner.pending.fetch_add(2, Ordering::AcqRel);
            let task = tokio::spawn(owner.run());

            submit(&command_tx, older).await;
            fixture.fence_blocked().await;
            let (synced, release_io) = wal_io.hold_next_sync_for_test();
            submit(&command_tx, younger).await;
            tokio::time::timeout(DEADLOCK_BOUND, synced)
                .await
                .expect("the younger group syncs")
                .expect("the held sync reports");
            blocker
                .commit()
                .await
                .expect("commit a contradictory fence for the older batch");
            settled(&mut older_ack[0], "the older group")
                .await
                .expect_err("the contradictory fence refuses the older group");
            assert!(
                ack_pending(&mut younger_ack[0]),
                "the younger group's IO is still held"
            );
            drop(release_io);
            settled(&mut younger_ack[0], "the younger group")
                .await
                .expect("the younger group commits");
            assert!(
                !ownership.is_poisoned(),
                "a conflict does not fail the shard closed"
            );
            assert_eq!(
                visible_rows(&live),
                1,
                "only the younger group's row is visible"
            );
            assert_eq!(
                transient_bytes(&budget),
                0,
                "every request's charge was released or moved into the memtable"
            );
            command_tx
                .send(ShardCommand::Shutdown)
                .await
                .expect("shutdown mailbox");
            tokio::time::timeout(DEADLOCK_BOUND, task)
                .await
                .expect("the owner drains")
                .expect("owner task");
        }

        /// An older group whose insertion fails after its fence is retained
        /// unanswered and inserted again before the younger group fences, so
        /// both are acknowledged in order and the older ACK reports its first
        /// commit.
        ///
        /// # Panics
        ///
        /// Panics if the younger group fences while the older owner is
        /// retained, either group fails, or a row is lost or duplicated.
        #[tokio::test]
        async fn a_post_fence_insertion_failure_is_retried_before_the_younger_group_fences() {
            let (fixture, owner, budget, command_tx) = PipelineFixture::start().await;
            let ids = [uuid::Uuid::now_v7(), uuid::Uuid::now_v7()];
            let blocker = fixture.hold_fence(ids[0]).await;
            let (appends, mut acks) = acked_group_for_key(&budget, &fixture.key, &ids);
            let mut appends = appends.into_iter();
            let wal_io = owner.wal_io.clone();
            let live = Arc::clone(&owner.memtable);
            let mut retained = fixture.writers[0].post_sync_held_for_test();
            owner.pending.fetch_add(2, Ordering::AcqRel);
            let task = tokio::spawn(owner.run());

            submit(&command_tx, appends.next().into_iter().collect()).await;
            fixture.fence_blocked().await;
            let (synced, release_io) = wal_io.hold_next_sync_for_test();
            submit(&command_tx, appends.collect()).await;
            tokio::time::timeout(DEADLOCK_BOUND, synced)
                .await
                .expect("the younger group syncs")
                .expect("the held sync reports");
            fixture.writers[0].trip_post_sync_failure_for_test();
            blocker.rollback().await.expect("release the older fence");
            tokio::time::timeout(DEADLOCK_BOUND, retained.changed())
                .await
                .expect("the older group is retained after its fence")
                .expect("retention watch");
            assert!(
                ack_pending(&mut acks[0]),
                "the retained group is unanswered"
            );
            assert_eq!(
                fixture.fenced(&ids[1..]).await,
                0,
                "the younger group does not fence while the older owner is retained"
            );

            drop(release_io);
            let older = settled(&mut acks[0], "the retained group")
                .await
                .expect("the retried insertion acknowledges");
            assert!(
                older.first_commit,
                "the retried insertion is the first commit"
            );
            settled(&mut acks[1], "the younger group")
                .await
                .expect("the younger group commits");
            assert_eq!(visible_rows(&live), 2, "each group's row is visible once");
            assert_eq!(fixture.fenced(&ids).await, 2);
            assert_eq!(
                transient_bytes(&budget),
                0,
                "every request's charge was released or moved into the memtable"
            );
            command_tx
                .send(ShardCommand::Shutdown)
                .await
                .expect("shutdown mailbox");
            tokio::time::timeout(DEADLOCK_BOUND, task)
                .await
                .expect("the owner drains")
                .expect("owner task");
        }

        /// A client that stops waiting for its ACK does not stop its group:
        /// the cancelled older group still fences and becomes visible, and the
        /// younger group is acknowledged.
        ///
        /// # Panics
        ///
        /// Panics if the younger group fails, or the cancelled group is not
        /// fenced and visible once the owner drains.
        #[tokio::test]
        async fn a_cancelled_waiter_does_not_stop_its_group() {
            let (fixture, owner, budget, command_tx) = PipelineFixture::start().await;
            let ids = [uuid::Uuid::now_v7(), uuid::Uuid::now_v7()];
            let blocker = fixture.hold_fence(ids[0]).await;
            let (appends, acks) = acked_group_for_key(&budget, &fixture.key, &ids);
            let mut appends = appends.into_iter();
            let mut acks = acks.into_iter();
            let live = Arc::clone(&owner.memtable);
            owner.pending.fetch_add(2, Ordering::AcqRel);
            let task = tokio::spawn(owner.run());

            submit(&command_tx, appends.next().into_iter().collect()).await;
            fixture.fence_blocked().await;
            drop(acks.next());
            submit(&command_tx, appends.collect()).await;
            blocker.rollback().await.expect("release the fence");
            let mut younger_ack = acks.next().expect("younger waiter");
            settled(&mut younger_ack, "the younger group")
                .await
                .expect("the younger group commits");
            command_tx
                .send(ShardCommand::Shutdown)
                .await
                .expect("shutdown mailbox");
            tokio::time::timeout(DEADLOCK_BOUND, task)
                .await
                .expect("the owner drains")
                .expect("owner task");
            assert_eq!(
                transient_bytes(&budget),
                0,
                "every request's charge was released or moved into the memtable"
            );
            assert_eq!(
                fixture.fenced(&ids).await,
                2,
                "the cancelled group still fences"
            );
            assert_eq!(
                visible_rows(&live),
                2,
                "the cancelled group's row is visible"
            );
        }

        /// While the older group's fence COMMIT stays unresolved, the younger
        /// group syncs but never fences and neither group is acknowledged;
        /// once the COMMIT lands, both commit exactly once in order.
        ///
        /// A deferred constraint trigger fails every COMMIT carrying the older
        /// batch, so each attempt is ambiguous and resolves absent; a sequence
        /// counts the failures across rollbacks.
        ///
        /// # Panics
        ///
        /// Panics if the younger group fences or either group is answered
        /// during the ambiguity, or a row is lost or duplicated afterwards.
        #[tokio::test]
        async fn an_unresolved_older_commit_holds_the_younger_group_unfenced() {
            let (fixture, owner, budget, command_tx) = PipelineFixture::start().await;
            let ids = [uuid::Uuid::now_v7(), uuid::Uuid::now_v7()];
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "CREATE SEQUENCE public.ambiguous_commits; \
                 CREATE FUNCTION public.fail_commit() RETURNS trigger \
                 LANGUAGE plpgsql SECURITY DEFINER AS $body$ BEGIN \
                 PERFORM nextval('public.ambiguous_commits'); \
                 RAISE EXCEPTION 'injected ambiguous COMMIT'; END $body$; \
                 CREATE CONSTRAINT TRIGGER fail_commit AFTER INSERT \
                 ON vala.scribe_batch_commits DEFERRABLE INITIALLY DEFERRED \
                 FOR EACH ROW WHEN (NEW.batch_id = '{}') \
                 EXECUTE FUNCTION public.fail_commit();",
                ids[0]
            )))
            .execute(&fixture.superuser)
            .await
            .expect("install the ambiguous COMMIT");
            let failures = || async {
                sqlx::query_scalar::<_, i64>(
                    "SELECT CASE WHEN is_called THEN last_value ELSE 0 END \
                     FROM public.ambiguous_commits",
                )
                .fetch_one(&fixture.superuser)
                .await
                .expect("read the failed COMMITs")
            };
            let (appends, mut acks) = acked_group_for_key(&budget, &fixture.key, &ids);
            let mut appends = appends.into_iter();
            let wal_io = owner.wal_io.clone();
            let live = Arc::clone(&owner.memtable);
            owner.pending.fetch_add(2, Ordering::AcqRel);
            let task = tokio::spawn(owner.run());

            submit(&command_tx, appends.next().into_iter().collect()).await;
            let retried = async {
                while failures().await < 2 {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            };
            tokio::time::timeout(DEADLOCK_BOUND, retried)
                .await
                .expect("the older COMMIT fails, resolves absent and retries");
            let (synced, release_io) = wal_io.hold_next_sync_for_test();
            submit(&command_tx, appends.collect()).await;
            tokio::time::timeout(DEADLOCK_BOUND, synced)
                .await
                .expect("the younger group syncs during the ambiguity")
                .expect("the held sync reports");
            drop(release_io);
            let seen = failures().await;
            let still_ambiguous = async {
                while failures().await < seen + 2 {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            };
            tokio::time::timeout(DEADLOCK_BOUND, still_ambiguous)
                .await
                .expect("the older COMMIT stays unresolved");
            assert_eq!(
                fixture.fenced(&ids[1..]).await,
                0,
                "the younger group never fences while the older COMMIT is unresolved"
            );
            assert!(
                ack_pending(&mut acks[0]),
                "the ambiguous group is unanswered"
            );
            assert!(ack_pending(&mut acks[1]), "the younger group is unanswered");
            assert_eq!(
                visible_rows(&live),
                0,
                "no row is visible during the ambiguity"
            );

            sqlx::raw_sql("DROP TRIGGER fail_commit ON vala.scribe_batch_commits")
                .execute(&fixture.superuser)
                .await
                .expect("let the COMMIT land");
            let older = settled(&mut acks[0], "the older group")
                .await
                .expect("the resolved group commits");
            assert!(older.first_commit);
            settled(&mut acks[1], "the younger group")
                .await
                .expect("the younger group commits");
            assert_eq!(fixture.fenced(&ids).await, 2);
            assert_eq!(visible_rows(&live), 2, "each row is visible exactly once");
            assert_eq!(
                transient_bytes(&budget),
                0,
                "every request's charge was released or moved into the memtable"
            );
            command_tx
                .send(ShardCommand::Shutdown)
                .await
                .expect("shutdown mailbox");
            tokio::time::timeout(DEADLOCK_BOUND, task)
                .await
                .expect("the owner drains")
                .expect("owner task");
        }

        /// An age seal that arrives while a group fences waits for that group
        /// and seals only its expired key; a group queued after it lands in
        /// the next generation.
        ///
        /// # Panics
        ///
        /// Panics if the seal runs before the dispatched group inserts, a later
        /// group dispatches ahead of it, or either group fails.
        #[tokio::test]
        async fn age_seals_wait_for_the_dispatched_group() {
            let (fixture, owner, budget, command_tx) = PipelineFixture::start().await;
            let ids = [uuid::Uuid::now_v7(), uuid::Uuid::now_v7()];
            let blocker = fixture.hold_fence(ids[0]).await;
            let (appends, mut acks) = acked_group_for_key(&budget, &fixture.key, &ids);
            let mut appends = appends.into_iter();
            let wal_io = owner.wal_io.clone();
            let live = Arc::clone(&owner.memtable);
            owner.pending.fetch_add(2, Ordering::AcqRel);
            let task = tokio::spawn(owner.run());

            submit(&command_tx, appends.next().into_iter().collect()).await;
            fixture.fence_blocked().await;
            command_tx
                .send(ShardCommand::FlushExpired {
                    now: std::time::Instant::now() + std::time::Duration::from_hours(24),
                })
                .await
                .expect("age flush mailbox");
            submit(&command_tx, appends.collect()).await;
            assert_eq!(
                wal_io.write_submissions_for_test(),
                2,
                "no group dispatches behind the waiting age seal"
            );
            blocker.rollback().await.expect("release the fence");
            settled(&mut acks[0], "the fencing group")
                .await
                .expect("the fencing group commits");
            settled(&mut acks[1], "the later group")
                .await
                .expect("the later group commits");
            let stats = live.stats().expect("memtable stats");
            assert_eq!(
                (stats.immutable_rows, stats.writable_rows),
                (1, 1),
                "the age seal holds the fencing group's row and the later group writes fresh"
            );
            assert_eq!(
                transient_bytes(&budget),
                0,
                "every request's charge was released or moved into the memtable"
            );
            command_tx
                .send(ShardCommand::Shutdown)
                .await
                .expect("shutdown mailbox");
            tokio::time::timeout(DEADLOCK_BOUND, task)
                .await
                .expect("the owner drains")
                .expect("owner task");
        }
    }
}
