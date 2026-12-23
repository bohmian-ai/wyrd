//! Shard mailboxes, shard-set routing, and tenant-table round-robin scheduling.

use std::collections::{HashMap, HashSet, VecDeque};

use tokio::sync::mpsc;
use wyrd_spec::ids::DataTenantId;

use crate::catalog::TableRef;
use crate::scribe::preprocess::PreparedAppend;
use crate::scribe::profile::{GROUP_CLOSE_TOTAL, record_group_size};
use crate::scribe::routing::shard_for;

/// Capacity of one shard command mailbox.
pub const SHARD_COMMAND_CAPACITY: usize = 256;

/// Maximum requests in one tenant scheduling group.
pub const MAX_GROUP_ITEMS: usize = 64;

/// Mailbox commands a shard routes before it again services ready group
/// completions, so a mailbox backlog cannot delay a ready ACK.
pub(super) const MAILBOX_SERVICE_CHUNK: usize = MAX_GROUP_ITEMS;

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
    pub(super) sender: mpsc::Sender<T>,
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

    /// Return the canonical shard for one authenticated tenant/table.
    ///
    /// Every batch of the table, a retry included, lands on this shard.
    #[must_use]
    pub fn shard_for(&self, tenant: DataTenantId, table: &TableRef) -> &ScribeShard<T> {
        &self.shards[shard_for(tenant, table, self.shards.len())]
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
    pub(super) fn queued(&self) -> (usize, usize) {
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
    pub(super) fn record_closed(&self, group: &[T]) {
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
