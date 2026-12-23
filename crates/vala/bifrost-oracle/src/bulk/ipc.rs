//! Incremental streaming Arrow IPC decoder for Bifrost bulk load.
//!
//! Reads chunks from an async byte stream (`Stream<Item = Result<Bytes, E>>`),
//! enforces an idle-read timeout per chunk, caps both the buffered wire message
//! size and the decoded `RecordBatch` memory size, and pre-reserves decoded
//! batch memory from the shared [`MemoryPool`] before pushing into a bounded
//! channel so backpressure propagates directly to the caller's TCP connection.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fmt::Display;
use std::ops::ControlFlow;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, LazyLock, Mutex, Weak};

use arrow::array::{ArrayData, ArrayDataBuilder, ArrayRef, RecordBatchOptions, make_array};
use arrow::buffer::{BooleanBuffer, Buffer, NullBuffer};
use arrow::datatypes::Schema;
use arrow::ipc::reader::StreamDecoder;
use arrow::record_batch::RecordBatch;
use bytes::{Bytes, BytesMut};
use datafusion::execution::memory_pool::{
    MemoryConsumer, MemoryLimit, MemoryPool, MemoryReservation,
};
use futures_util::{Stream, StreamExt as _};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{BulkIngestConfig, BulkIngestError};

/// Number of independent hash-sharded buckets in [`LIVE_GOVERNED_ALLOCATIONS`].
const LIVE_ALLOCATION_SHARDS: usize = 64;

/// One live entry in a shard of [`LIVE_GOVERNED_ALLOCATIONS`], mapping either a
/// primary allocation base or a nonzero-offset [`ChargedBufferOwner`] view base
/// to its canonical backing allocation `[reg_base, reg_end)` and weak charge.
struct LiveAllocationEntry {
    /// Canonical backing allocation base address.
    reg_base: usize,
    /// Canonical backing allocation exclusive end address.
    reg_end: usize,
    /// Weak handle to the owning [`ChargedAllocation`].
    weak: Weak<ChargedAllocation>,
}

/// One shard of the process-wide weak registry of live governed allocations.
type LiveAllocationShard = Mutex<HashMap<usize, LiveAllocationEntry>>;

/// Process-wide 64-shard weak registry of currently live governed backing
/// allocations, keyed by allocation (or nonzero-offset view) base address.
///
/// Entries are removed synchronously in [`ChargedAllocation::drop`] *before*
/// the owning [`ChargedBufferOwner`] drops its underlying Arrow [`Buffer`],
/// preventing allocator address-reuse races while allowing concurrent spill,
/// merge, and writer threads to operate without serializing on one global mutex.
static LIVE_GOVERNED_ALLOCATIONS: LazyLock<[LiveAllocationShard; LIVE_ALLOCATION_SHARDS]> =
    LazyLock::new(|| std::array::from_fn(|_| Mutex::new(HashMap::new())));

/// Maps an allocation or view base address to one of the 64 shards in
/// [`LIVE_GOVERNED_ALLOCATIONS`].
#[inline]
#[must_use]
const fn allocation_shard_index(base: usize) -> usize {
    ((base >> 6) ^ (base >> 12) ^ (base >> 18)) & (LIVE_ALLOCATION_SHARDS - 1)
}

/// One shared [`MemoryPool`] reservation bound to a single immutable backing
/// allocation.
///
/// Dropped only when the last Arrow [`Buffer`], [`Bytes`], or Vortex
/// `ByteBuffer` view referencing the backing allocation drops.
struct ChargedAllocation {
    /// Governed memory reservation covering the full backing allocation bytes.
    _reservation: MemoryReservation,
    /// Allocation base address registered in [`LIVE_GOVERNED_ALLOCATIONS`].
    registry_base: usize,
    /// Allocation exclusive end address (`registry_base + backing_bytes`).
    registry_end: usize,
    /// Nonzero-offset [`ChargedBufferOwner`] view base addresses registered in
    /// other shards (empty in the common full-buffer case).
    view_bases: Mutex<Vec<usize>>,
}

impl Drop for ChargedAllocation {
    fn drop(&mut self) {
        let primary_shard = allocation_shard_index(self.registry_base);
        if let Ok(mut guard) = LIVE_GOVERNED_ALLOCATIONS[primary_shard].lock()
            && let Some(entry) = guard.get(&self.registry_base)
            && entry.reg_base == self.registry_base
            && entry.reg_end == self.registry_end
            && entry.weak.strong_count() == 0
        {
            guard.remove(&self.registry_base);
        }
        let views = self
            .view_bases
            .get_mut()
            .map(std::mem::take)
            .unwrap_or_default();
        for view_base in views {
            let shard_idx = allocation_shard_index(view_base);
            if let Ok(mut guard) = LIVE_GOVERNED_ALLOCATIONS[shard_idx].lock()
                && let Some(entry) = guard.get(&view_base)
                && entry.reg_base == self.registry_base
                && entry.reg_end == self.registry_end
                && entry.weak.strong_count() == 0
            {
                guard.remove(&view_base);
            }
        }
    }
}

/// Registers a nonzero-offset [`ChargedBufferOwner`] view base address in its
/// target shard so subsequent lookups of that wrapped buffer resolve to the
/// canonical `[charge.registry_base, charge.registry_end)` allocation in O(1).
fn register_nonzero_offset_view(charge: &Arc<ChargedAllocation>, view_base: usize) {
    if view_base == charge.registry_base {
        return;
    }
    let shard_idx = allocation_shard_index(view_base);
    {
        let mut shard = LIVE_GOVERNED_ALLOCATIONS[shard_idx]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        shard.insert(
            view_base,
            LiveAllocationEntry {
                reg_base: charge.registry_base,
                reg_end: charge.registry_end,
                weak: Arc::downgrade(charge),
            },
        );
    }
    let mut views = charge
        .view_bases
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !views.contains(&view_base) {
        views.push(view_base);
    }
}

/// Safe `Bytes::from_owner` owner that pins one original Arrow [`Buffer`] and
/// its shared [`ChargedAllocation`].
///
/// Field declaration order is load-bearing: `_charge` is declared **before**
/// `backing` so when the final owner drops, `ChargedAllocation::drop`
/// unregisters `[base, end)` from [`LIVE_GOVERNED_ALLOCATIONS`] while `backing`
/// still holds the address range alive, eliminating allocator ABA reuse races.
struct ChargedBufferOwner {
    /// Shared reservation released only when the last view of this allocation drops.
    _charge: Arc<ChargedAllocation>,
    /// Original immutable Arrow backing buffer retained without copying.
    backing: Buffer,
}

impl AsRef<[u8]> for ChargedBufferOwner {
    fn as_ref(&self) -> &[u8] {
        self.backing.as_slice()
    }
}

/// Returns the underlying Arrow backing allocation `[base, end)` for `buf`,
/// using [`Buffer::data_ptr`] and [`Buffer::capacity`] rather than the sliced
/// view pointer [`Buffer::as_ptr`], or `None` when `buf` is empty or external.
fn buffer_backing_range(buf: &Buffer) -> Option<(usize, usize)> {
    if buf.is_empty() || buf.capacity() == 0 {
        return None;
    }
    let base = buf.data_ptr().as_ptr() as usize;
    let end = base.saturating_add(buf.capacity());
    Some((base, end))
}

/// Looks up `[backing_base, backing_end)` inside its owning shard of
/// [`LIVE_GOVERNED_ALLOCATIONS`], atomically upgrading its weak handle so
/// concurrent drops cannot race with reuse.
fn lookup_live_governed_range_in_shard(
    shard: &HashMap<usize, LiveAllocationEntry>,
    backing_base: usize,
    backing_end: usize,
) -> Option<(usize, usize, Arc<ChargedAllocation>)> {
    let entry = shard.get(&backing_base)?;
    if backing_end <= entry.reg_end {
        let charge = entry.weak.upgrade()?;
        Some((entry.reg_base, entry.reg_end, charge))
    } else {
        None
    }
}

/// Recursively collects every non-empty Arrow [`Buffer`] backing range
/// `(base, end)` referenced by `data` into `out` without acquiring any locks.
fn collect_raw_buffer_ranges(data: &ArrayData, out: &mut Vec<(usize, usize)>) {
    for buf in data.buffers() {
        if let Some(range) = buffer_backing_range(buf) {
            out.push(range);
        }
    }
    if let Some(nulls) = data.nulls()
        && let Some(range) = buffer_backing_range(nulls.buffer())
    {
        out.push(range);
    }
    for child in data.child_data() {
        collect_raw_buffer_ranges(child, out);
    }
}

/// Rebuilds `data` through safe Arrow builders, replacing each newly governed
/// or newly aliased [`Buffer`] with a zero-copy
/// `Buffer::from(Bytes::from_owner(...))` view pinning its shared
/// [`ChargedAllocation`].
fn rewrap_array_data(
    data: &ArrayData,
    new_charges: &HashMap<(usize, usize), Arc<ChargedAllocation>>,
    alias_charges: &HashMap<(usize, usize), Arc<ChargedAllocation>>,
) -> Result<ArrayData, BulkIngestError> {
    let wrap_buf = |buf: &Buffer| -> Buffer {
        let Some((base, end)) = buffer_backing_range(buf) else {
            return buf.clone();
        };
        let charge = new_charges
            .get(&(base, end))
            .or_else(|| alias_charges.get(&(base, end)));
        if let Some(charge) = charge {
            let view_base = buf.as_ptr() as usize;
            if view_base != charge.registry_base {
                register_nonzero_offset_view(charge, view_base);
            }
            let owner = ChargedBufferOwner {
                _charge: Arc::clone(charge),
                backing: buf.clone(),
            };
            Buffer::from(Bytes::from_owner(owner))
        } else {
            buf.clone()
        }
    };

    let new_buffers: Vec<Buffer> = data.buffers().iter().map(&wrap_buf).collect();
    let new_nulls = data.nulls().map(|nulls| {
        let wrapped = wrap_buf(nulls.buffer());
        NullBuffer::new(BooleanBuffer::new(wrapped, nulls.offset(), nulls.len()))
    });
    let mut new_children = Vec::with_capacity(data.child_data().len());
    for child in data.child_data() {
        new_children.push(rewrap_array_data(child, new_charges, alias_charges)?);
    }

    ArrayDataBuilder::new(data.data_type().clone())
        .len(data.len())
        .offset(data.offset())
        .buffers(new_buffers)
        .nulls(new_nulls)
        .child_data(new_children)
        .build()
        .map_err(|error| BulkIngestError::Internal {
            detail: format!("rebuild governed Arrow ArrayData: {error}"),
        })
}

/// One raw backing buffer range, `[base, end)` in address space.
type BufferRange = (usize, usize);

/// Collects each batch's raw backing buffer ranges, plus every batch's ranges
/// together sorted by allocation shard and deduplicated.
fn collect_batch_ranges(batches: &[RecordBatch]) -> (Vec<Vec<BufferRange>>, Vec<BufferRange>) {
    let mut per_batch_ranges: Vec<Vec<(usize, usize)>> = Vec::with_capacity(batches.len());
    let mut all_ranges: Vec<(usize, usize)> = Vec::new();
    for batch in batches {
        let mut ranges = Vec::with_capacity(batch.num_columns() * 2);
        for col in batch.columns() {
            collect_raw_buffer_ranges(&col.to_data(), &mut ranges);
        }
        all_ranges.extend_from_slice(&ranges);
        per_batch_ranges.push(ranges);
    }

    all_ranges.sort_unstable_by_key(|&(base, end)| (allocation_shard_index(base), base, end));
    all_ranges.dedup();
    (per_batch_ranges, all_ranges)
}

/// Returns the end of the run of `ranges` starting at `start` that share one
/// allocation shard; `ranges` is sorted by shard.
fn shard_run_end(ranges: &[(usize, usize)], start: usize) -> usize {
    let shard_idx = allocation_shard_index(ranges[start].0);
    let mut end = start + 1;
    while end < ranges.len() && allocation_shard_index(ranges[end].0) == shard_idx {
        end += 1;
    }
    end
}

/// Resolves every shard-sorted range in `all_ranges` against the live
/// governed-allocation registry, locking each shard once: a registered range
/// resolves to its registered extent (pinning an exact-extent alias charge),
/// and an unregistered one resolves to itself and is recorded as ungoverned.
fn resolve_live_ranges(
    all_ranges: &[(usize, usize)],
    ungoverned: &mut Vec<(usize, usize)>,
    alias_charges: &mut HashMap<(usize, usize), Arc<ChargedAllocation>>,
    resolved_ranges: &mut HashMap<(usize, usize), (usize, usize)>,
) {
    let mut idx = 0_usize;
    while idx < all_ranges.len() {
        let end_idx = shard_run_end(all_ranges, idx);
        let shard = LIVE_GOVERNED_ALLOCATIONS[allocation_shard_index(all_ranges[idx].0)]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for &(base, end) in &all_ranges[idx..end_idx] {
            if let Some((reg_base, reg_end, charge)) =
                lookup_live_governed_range_in_shard(&shard, base, end)
            {
                resolved_ranges.insert((base, end), (reg_base, reg_end));
                // When `buf`'s backing matches the registered `[reg_base, reg_end)`
                // exactly, `buf` may be an unwrapped alias/view of the original
                // allocation; pin `charge` onto it too so dropping an earlier view
                // cannot drop the reservation early. Sub-ranges strictly inside
                // `[reg_base, reg_end)` are already `ChargedBufferOwner` views.
                if base == reg_base && end == reg_end {
                    alias_charges.entry((base, end)).or_insert(charge);
                }
            } else {
                resolved_ranges.insert((base, end), (base, end));
                ungoverned.push((base, end));
            }
        }
        drop(shard);
        idx = end_idx;
    }
}

/// Returns the deduplicated backing byte count of `ranges` after resolving
/// each through `resolved` to its canonical registered extent.
fn canonical_backing_bytes(
    ranges: &[(usize, usize)],
    resolved: &HashMap<(usize, usize), (usize, usize)>,
) -> usize {
    let mut canonical = BTreeSet::new();
    for &range in ranges {
        canonical.insert(resolved.get(&range).copied().unwrap_or(range));
    }
    canonical
        .into_iter()
        .map(|(base, end)| end.saturating_sub(base))
        .fold(0_usize, usize::saturating_add)
}

/// Registers every shard-sorted `ungoverned` range as a new
/// [`ChargedAllocation`] split from `source_res`, locking each shard once. A
/// range another thread registered since resolution adopts that registration
/// instead, and an empty range is skipped.
fn register_ungoverned_ranges(
    ungoverned: &[(usize, usize)],
    source_res: &MemoryReservation,
    resolved_ranges: &mut HashMap<(usize, usize), (usize, usize)>,
    alias_charges: &mut HashMap<(usize, usize), Arc<ChargedAllocation>>,
    new_charges: &mut HashMap<(usize, usize), Arc<ChargedAllocation>>,
) {
    let mut u_idx = 0_usize;
    while u_idx < ungoverned.len() {
        let u_end = shard_run_end(ungoverned, u_idx);
        let mut shard = LIVE_GOVERNED_ALLOCATIONS[allocation_shard_index(ungoverned[u_idx].0)]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for &(base, end) in &ungoverned[u_idx..u_end] {
            if let Some((reg_base, reg_end, existing)) =
                lookup_live_governed_range_in_shard(&shard, base, end)
            {
                resolved_ranges.insert((base, end), (reg_base, reg_end));
                if base == reg_base && end == reg_end {
                    alias_charges.entry((base, end)).or_insert(existing);
                }
                continue;
            }
            let group_bytes = end.saturating_sub(base);
            if group_bytes == 0 {
                continue;
            }
            let reservation = source_res.split(group_bytes);
            let charge = Arc::new(ChargedAllocation {
                _reservation: reservation,
                registry_base: base,
                registry_end: end,
                view_bases: Mutex::new(Vec::new()),
            });
            shard.insert(
                base,
                LiveAllocationEntry {
                    reg_base: base,
                    reg_end: end,
                    weak: Arc::downgrade(&charge),
                },
            );
            new_charges.insert((base, end), charge);
        }
        drop(shard);
        u_idx = u_end;
    }
}

/// Internal worker backing [`govern_batch_with_size_from_workspace`] and
/// [`ReservedBatch`] constructors: attaches deduplicated [`ChargedAllocation`]
/// owners across every ungoverned backing allocation in `batches`, returning
/// each governed `RecordBatch` paired with its exact deduplicated backing byte
/// count without additional registry locks.
///
/// # Errors
///
/// Returns [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses the
/// backing-capacity reservation, or [`BulkIngestError::Internal`] if rebuilding
/// Arrow array views fails.
fn govern_batches_with_sizes_from_workspace(
    batches: Vec<RecordBatch>,
    memory_pool: &Arc<dyn MemoryPool>,
    consumer_name: &str,
    workspace: Option<MemoryReservation>,
) -> Result<Vec<(RecordBatch, usize)>, BulkIngestError> {
    let (per_batch_ranges, all_ranges) = collect_batch_ranges(&batches);
    let mut ungoverned: Vec<(usize, usize)> = Vec::new();
    let mut alias_charges: HashMap<(usize, usize), Arc<ChargedAllocation>> = HashMap::new();
    let mut resolved_ranges: HashMap<(usize, usize), (usize, usize)> =
        HashMap::with_capacity(all_ranges.len());
    resolve_live_ranges(
        &all_ranges,
        &mut ungoverned,
        &mut alias_charges,
        &mut resolved_ranges,
    );

    if ungoverned.is_empty() && alias_charges.is_empty() {
        drop(workspace);
        return Ok(batches
            .into_iter()
            .zip(per_batch_ranges)
            .map(|(batch, ranges)| {
                let bytes = canonical_backing_bytes(&ranges, &resolved_ranges);
                (batch, bytes)
            })
            .collect());
    }

    let mut new_charges: HashMap<(usize, usize), Arc<ChargedAllocation>> =
        HashMap::with_capacity(ungoverned.len());
    if ungoverned.is_empty() {
        drop(workspace);
    } else {
        let total_needed: usize = ungoverned
            .iter()
            .map(|&(base, end)| end.saturating_sub(base))
            .fold(0_usize, usize::saturating_add);

        let source_res = match workspace {
            Some(res) => res,
            None => MemoryConsumer::new(consumer_name).register(memory_pool),
        };
        let current = source_res.size();
        if total_needed > current {
            source_res
                .try_grow(total_needed - current)
                .map_err(|error| BulkIngestError::CapacityExceeded {
                    detail: format!("{consumer_name} memory limit reached: {error}"),
                })?;
        }

        register_ungoverned_ranges(
            &ungoverned,
            &source_res,
            &mut resolved_ranges,
            &mut alias_charges,
            &mut new_charges,
        );
        // Release unused workspace bytes ONLY after all materialized batches'
        // allocations have been transferred to `ChargedAllocation` owners.
        drop(source_res);
    }

    let mut governed_batches = Vec::with_capacity(batches.len());
    for (batch, ranges) in batches.into_iter().zip(per_batch_ranges) {
        let mut new_columns = Vec::with_capacity(batch.num_columns());
        for col in batch.columns() {
            let rewrapped = rewrap_array_data(&col.to_data(), &new_charges, &alias_charges)?;
            new_columns.push(make_array(rewrapped));
        }
        let governed = RecordBatch::try_new_with_options(
            batch.schema(),
            new_columns,
            &RecordBatchOptions::new().with_row_count(Some(batch.num_rows())),
        )
        .map_err(|error| BulkIngestError::Internal {
            detail: format!("construct governed RecordBatch: {error}"),
        })?;
        let backing_bytes = canonical_backing_bytes(&ranges, &resolved_ranges);
        governed_batches.push((governed, backing_bytes));
    }
    Ok(governed_batches)
}

/// Attaches one deduplicated [`ChargedAllocation`] to every ungoverned backing
/// allocation in `batch`, transferring bytes out of `workspace` (growing it if
/// needed and dropping any unused remainder) so there is no transient double
/// charge during handoff, and returns `(governed_batch, backing_bytes)`.
///
/// Any buffer already backed by a live [`ChargedAllocation`] (for example via
/// zero-copy slicing, nonzero-offset views, or column reuse) retains its
/// existing charge without re-charging.
///
/// # Errors
///
/// Returns [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses the
/// backing-capacity reservation, or [`BulkIngestError::Internal`] if rebuilding
/// Arrow array views fails.
pub(crate) fn govern_batch_with_size_from_workspace(
    batch: RecordBatch,
    memory_pool: &Arc<dyn MemoryPool>,
    consumer_name: &str,
    workspace: Option<MemoryReservation>,
) -> Result<(RecordBatch, usize), BulkIngestError> {
    let mut batches = govern_batches_with_sizes_from_workspace(
        vec![batch],
        memory_pool,
        consumer_name,
        workspace,
    )?;
    Ok(batches.pop().expect("single batch input yields one batch"))
}

/// Attaches deduplicated [`ChargedAllocation`] owners to every column in
/// `batch` that is not pointer-identical (`Arc::ptr_eq`) to an already-governed
/// column in `already_governed`, transferring newly allocated bytes out of
/// `workspace` and returning `(governed_batch, backing_bytes)`.
///
/// Preserves exact backing identity and `FIND-R12-01` alias pinning for any
/// newly allocated, cast, or stamped columns while avoiding redundant registry
/// shard locks, double wrapping, and `ArrayDataBuilder::build` re-validation
/// on unchanged caller columns that were already governed during IPC decode.
///
/// # Errors
///
/// Returns [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses the
/// backing-capacity reservation, or [`BulkIngestError::Internal`] if rebuilding
/// Arrow array views fails.
pub(crate) fn govern_batch_preserving_governed_columns(
    batch: RecordBatch,
    already_governed: &ReservedBatch,
    memory_pool: &Arc<dyn MemoryPool>,
    consumer_name: &str,
    workspace: Option<MemoryReservation>,
) -> Result<(RecordBatch, usize), BulkIngestError> {
    let orig_cols = already_governed.batch.columns();
    let mut known_ptrs: Vec<usize> = orig_cols
        .iter()
        .map(|col| Arc::as_ptr(col).cast::<()>() as usize)
        .collect();
    known_ptrs.sort_unstable();
    known_ptrs.dedup();

    let num_cols = batch.num_columns();
    let mut is_preserved = Vec::with_capacity(num_cols);
    let mut new_col_indices = Vec::new();
    let mut preserved_count = 0_usize;

    for (idx, col) in batch.columns().iter().enumerate() {
        let ptr = Arc::as_ptr(col).cast::<()>() as usize;
        if known_ptrs.binary_search(&ptr).is_ok() {
            is_preserved.push(true);
            preserved_count += 1;
        } else {
            is_preserved.push(false);
            new_col_indices.push(idx);
        }
    }

    if new_col_indices.is_empty() {
        drop(workspace);
        let backing_bytes = if preserved_count == orig_cols.len() {
            already_governed.backing_bytes
        } else {
            batch_backing_bytes(&batch)
        };
        return Ok((batch, backing_bytes));
    }

    let schema = batch.schema();
    let new_fields: Vec<_> = new_col_indices
        .iter()
        .map(|&idx| schema.field(idx).clone())
        .collect();
    let new_columns: Vec<ArrayRef> = new_col_indices
        .iter()
        .map(|&idx| batch.column(idx).clone())
        .collect();
    let new_cols_schema = Arc::new(Schema::new(new_fields));
    let new_cols_batch = RecordBatch::try_new_with_options(
        new_cols_schema,
        new_columns,
        &RecordBatchOptions::new().with_row_count(Some(batch.num_rows())),
    )
    .map_err(|error| BulkIngestError::Internal {
        detail: format!("construct newly allocated columns RecordBatch: {error}"),
    })?;

    let (governed_new, new_backing_bytes) = govern_batch_with_size_from_workspace(
        new_cols_batch,
        memory_pool,
        consumer_name,
        workspace,
    )?;

    let mut final_columns: Vec<ArrayRef> = Vec::with_capacity(num_cols);
    let mut new_pos = 0_usize;
    for (idx, preserved) in is_preserved.into_iter().enumerate() {
        if preserved {
            final_columns.push(batch.column(idx).clone());
        } else {
            final_columns.push(governed_new.column(new_pos).clone());
            new_pos += 1;
        }
    }

    let governed = RecordBatch::try_new_with_options(
        schema,
        final_columns,
        &RecordBatchOptions::new().with_row_count(Some(batch.num_rows())),
    )
    .map_err(|error| BulkIngestError::Internal {
        detail: format!("construct governed stamped RecordBatch: {error}"),
    })?;

    let backing_bytes = if preserved_count == orig_cols.len() {
        already_governed
            .backing_bytes
            .saturating_add(new_backing_bytes)
    } else {
        batch_backing_bytes(&governed)
    };
    Ok((governed, backing_bytes))
}

/// Computes the deduplicated backing-allocation byte size retained across a
/// slice of `batches`.
///
/// Multiple slices or nonzero-offset views referencing the same underlying
/// backing allocation are counted once at full retained backing capacity.
#[must_use]
pub(crate) fn batches_backing_bytes(batches: &[RecordBatch]) -> usize {
    let mut raw_ranges = Vec::new();
    for batch in batches {
        for col in batch.columns() {
            collect_raw_buffer_ranges(&col.to_data(), &mut raw_ranges);
        }
    }
    raw_ranges.sort_unstable_by_key(|&(base, end)| (allocation_shard_index(base), base, end));
    raw_ranges.dedup();

    let mut canonical = BTreeSet::new();
    let mut idx = 0_usize;
    while idx < raw_ranges.len() {
        let shard_idx = allocation_shard_index(raw_ranges[idx].0);
        let mut end_idx = idx + 1;
        while end_idx < raw_ranges.len()
            && allocation_shard_index(raw_ranges[end_idx].0) == shard_idx
        {
            end_idx += 1;
        }
        let shard = LIVE_GOVERNED_ALLOCATIONS[shard_idx]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for &(base, end) in &raw_ranges[idx..end_idx] {
            if let Some((reg_base, reg_end, _)) =
                lookup_live_governed_range_in_shard(&shard, base, end)
            {
                canonical.insert((reg_base, reg_end));
            } else {
                canonical.insert((base, end));
            }
        }
        drop(shard);
        idx = end_idx;
    }

    canonical
        .into_iter()
        .map(|(base, end)| end.saturating_sub(base))
        .fold(0_usize, usize::saturating_add)
}

/// Computes the deduplicated backing-allocation byte size retained by `batch`.
///
/// Distinct columns or slices sharing one backing allocation are counted once
/// at full retained backing capacity rather than multiplied by column count or
/// scaled down by a slice's row fraction.
#[must_use]
pub(crate) fn batch_backing_bytes(batch: &RecordBatch) -> usize {
    batches_backing_bytes(std::slice::from_ref(batch))
}

/// One decoded or transformed Arrow batch whose backing allocations carry
/// shared [`MemoryPool`] charges.
///
/// Each immutable backing buffer in `batch` is pinned via
/// `Bytes::from_owner` -> `Buffer::from(Bytes)` -> Vortex `from_arrow_owner`,
/// so zero-copy slices, merge pending views, and Vortex queues/layout buffers
/// keep the full backing charge alive until the final borrower drops.
pub(crate) struct ReservedBatch {
    /// Decoded or transformed Arrow record batch with governed backing buffers.
    pub(crate) batch: RecordBatch,
    /// Cached deduplicated backing-allocation bytes retained by `batch` for
    /// O(1) lock-free [`Self::reserved_bytes`].
    backing_bytes: usize,
}

impl ReservedBatch {
    /// Constructs a [`ReservedBatch`] directly from an already-governed
    /// `RecordBatch` and its known deduplicated `backing_bytes` without
    /// re-walking buffers or locking [`LIVE_GOVERNED_ALLOCATIONS`].
    #[must_use]
    pub(crate) const fn from_already_governed(batch: RecordBatch, backing_bytes: usize) -> Self {
        Self {
            batch,
            backing_bytes,
        }
    }

    /// Wraps `batch` in a [`ReservedBatch`], attaching shared [`MemoryPool`]
    /// charges to every ungoverned backing allocation in `batch`.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses
    /// the backing reservation.
    pub(crate) fn try_new(
        batch: RecordBatch,
        memory_pool: &Arc<dyn MemoryPool>,
        consumer_name: &str,
    ) -> Result<Self, BulkIngestError> {
        let (governed, backing_bytes) =
            govern_batch_with_size_from_workspace(batch, memory_pool, consumer_name, None)?;
        Ok(Self {
            batch: governed,
            backing_bytes,
        })
    }

    /// Wraps `batch` in a [`ReservedBatch`], transferring ownership from an
    /// already pre-reserved `workspace` reservation into per-allocation
    /// [`ChargedAllocation`] owners and releasing any unused workspace bytes.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses
    /// additional backing bytes beyond `workspace`.
    pub(crate) fn try_new_from_workspace(
        batch: RecordBatch,
        memory_pool: &Arc<dyn MemoryPool>,
        consumer_name: &str,
        workspace: MemoryReservation,
    ) -> Result<Self, BulkIngestError> {
        let (governed, backing_bytes) = govern_batch_with_size_from_workspace(
            batch,
            memory_pool,
            consumer_name,
            Some(workspace),
        )?;
        Ok(Self {
            batch: governed,
            backing_bytes,
        })
    }

    /// Wraps all materialized sibling `batches` together, transferring bytes
    /// from `workspace` across every sibling allocation before releasing any
    /// unused workspace balance.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses
    /// additional backing bytes beyond `workspace`, or
    /// [`BulkIngestError::Internal`] if rebuilding Arrow array views fails.
    pub(crate) fn try_new_vec_from_workspace(
        batches: Vec<RecordBatch>,
        memory_pool: &Arc<dyn MemoryPool>,
        consumer_name: &str,
        workspace: Option<MemoryReservation>,
    ) -> Result<Vec<Self>, BulkIngestError> {
        let governed = govern_batches_with_sizes_from_workspace(
            batches,
            memory_pool,
            consumer_name,
            workspace,
        )?;
        Ok(governed
            .into_iter()
            .map(|(batch, backing_bytes)| Self {
                batch,
                backing_bytes,
            })
            .collect())
    }

    /// Splits this batch at row index `split_at`, returning two zero-copy
    /// slices that share the exact same underlying governed backing charges.
    ///
    /// # Panics
    ///
    /// Panics if `split_at == 0` or `split_at >= self.batch.num_rows()`.
    pub(crate) fn split_at(self, split_at: usize) -> (Self, Self) {
        let total_rows = self.batch.num_rows();
        assert!(
            split_at > 0 && split_at < total_rows,
            "split_at ({split_at}) must be strictly inside 0..{total_rows}"
        );
        let left_batch = self.batch.slice(0, split_at);
        let right_batch = self.batch.slice(split_at, total_rows - split_at);
        (
            Self {
                batch: left_batch,
                backing_bytes: self.backing_bytes,
            },
            Self {
                batch: right_batch,
                backing_bytes: self.backing_bytes,
            },
        )
    }

    /// Returns the cached deduplicated backing-allocation bytes retained by
    /// this batch in O(1) without locking [`LIVE_GOVERNED_ALLOCATIONS`].
    #[must_use]
    pub(crate) const fn reserved_bytes(&self) -> usize {
        self.backing_bytes
    }
}

/// Reserves `bytes` from `memory_pool` under `consumer_name` before performing
/// a bulk-load allocation.
///
/// Dropping the returned [`MemoryReservation`] automatically returns the
/// reserved bytes to `memory_pool` on both normal and error/abort paths.
///
/// # Errors
///
/// Returns [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses
/// `bytes`.
pub(crate) fn reserve_pool_bytes(
    memory_pool: &Arc<dyn MemoryPool>,
    consumer_name: &str,
    bytes: usize,
) -> Result<MemoryReservation, BulkIngestError> {
    let reservation = MemoryConsumer::new(consumer_name).register(memory_pool);
    if bytes > 0 {
        reservation
            .try_grow(bytes)
            .map_err(|error| BulkIngestError::CapacityExceeded {
                detail: format!("{consumer_name} memory limit reached: {error}"),
            })?;
    }
    Ok(reservation)
}

/// Arrow IPC stream continuation marker (`0xFFFFFFFF` in little-endian).
const IPC_CONTINUATION_MARKER: [u8; 4] = [0xFF, 0xFF, 0xFF, 0xFF];

/// Classification of a complete Arrow IPC message frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameKind {
    /// Leading Arrow IPC `Schema` message, recording whether any column (or
    /// nested child field) uses dictionary encoding.
    Schema {
        /// `true` when the schema contains any dictionary-encoded field.
        has_dictionaries: bool,
    },
    /// Other non-data metadata message.
    Other,
    /// Arrow IPC `RecordBatch` carrying row data.
    RecordBatch,
    /// Arrow IPC `DictionaryBatch` retained by [`StreamDecoder`] for the
    /// lifetime of the stream.
    DictionaryBatch,
}

/// Returns `true` if `field` or any nested child field declares an Arrow IPC
/// dictionary encoding descriptor.
fn ipc_field_has_dictionary(field: &arrow::ipc::Field<'_>) -> bool {
    if field.dictionary().is_some() {
        return true;
    }
    field.children().is_some_and(|children| {
        children
            .iter()
            .any(|child| ipc_field_has_dictionary(&child))
    })
}

/// Returns `true` if `schema` contains any dictionary-encoded field (including
/// nested fields).
fn ipc_schema_has_dictionary(schema: &arrow::ipc::Schema<'_>) -> bool {
    schema
        .fields()
        .is_some_and(|fields| fields.iter().any(|field| ipc_field_has_dictionary(&field)))
}

/// Returns the `effective_cpu`-scaled number of parallel blocking Arrow IPC
/// `RecordBatch` decode workers for non-dictionary schemas
/// (`(effective_cpu / 4).max(2)`).
#[must_use]
fn ipc_decode_worker_count(effective_cpu: usize) -> usize {
    (effective_cpu.max(1) / 4).max(2)
}

/// Cached header metadata for an in-progress Arrow IPC frame whose FlatBuffer
/// header has already been parsed and validated while awaiting remaining body
/// bytes.
#[derive(Debug, Clone, Copy)]
struct PendingFrameHeader {
    /// Total wire byte length (`prefix_len + meta_len + body_len`).
    total_wire_len: usize,
    /// Pre-validated declared decoded bytes for uncompressed batches and
    /// non-batch frames (`None` for compressed batches whose per-buffer 8-byte
    /// uncompressed length prefixes are read once the full body arrives).
    uncompressed_decoded_bytes: Option<usize>,
    /// Classification of this IPC message.
    kind: FrameKind,
}

/// Result of inspecting the leading Arrow IPC message frame in `wire_buf`
/// before handing bytes to [`StreamDecoder`].
enum PeekedFrame {
    /// More wire bytes are needed before the FlatBuffer message header is
    /// complete.
    Incomplete,
    /// The FlatBuffer message header has been parsed and validated, and
    /// `wire_buf` is awaiting the remaining body bytes up to
    /// `PendingFrameHeader::total_wire_len`.
    AwaitingBody(PendingFrameHeader),
    /// Arrow IPC end-of-stream marker (`8` bytes for continuation-framed,
    /// `4` bytes for legacy framing).
    EndOfStream {
        /// Exact wire byte length of the EOS marker.
        wire_len: usize,
    },
    /// Complete Arrow IPC message ready for [`StreamDecoder::decode`].
    CompleteMessage {
        /// Total wire byte length (`prefix_len + meta_len + body_len`).
        wire_len: usize,
        /// Declared decoded buffer bytes for a `RecordBatch` or
        /// `DictionaryBatch` message, or `0` for schema/other messages.
        declared_decoded_bytes: usize,
        /// Classification of this IPC message.
        kind: FrameKind,
    },
}

/// Parses the leading Arrow IPC length prefix in `buf` into its prefix and
/// metadata lengths, or breaks with the frame to report when more bytes are
/// needed or the prefix is an end-of-stream marker. Continuation-framed
/// prefixes are `8` bytes; legacy prefixes are `4` bytes and must be 8-aligned.
///
/// # Errors
///
/// Returns [`BulkIngestError::InvalidStream`] when the prefix is negative,
/// misaligned, or (before the schema) larger than one wire message, and
/// [`BulkIngestError::PayloadTooLarge`] when it cannot be represented.
fn frame_prefix(
    buf: &[u8],
    config: &BulkIngestConfig,
    has_seen_schema: bool,
) -> Result<ControlFlow<PeekedFrame, (usize, usize)>, BulkIngestError> {
    if buf.len() < 4 {
        return Ok(ControlFlow::Break(PeekedFrame::Incomplete));
    }

    if buf[..4] == IPC_CONTINUATION_MARKER {
        if buf.len() < 8 {
            return Ok(ControlFlow::Break(PeekedFrame::Incomplete));
        }
        let raw_len = i32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
        if raw_len < 0 {
            return Err(BulkIngestError::InvalidStream {
                detail: format!("negative Arrow IPC metadata length ({raw_len})"),
            });
        }
        let len = usize::try_from(raw_len).map_err(|_| BulkIngestError::PayloadTooLarge {
            bytes: usize::MAX,
            limit: config.max_wire_message_bytes,
        })?;
        if len == 0 {
            return Ok(ControlFlow::Break(PeekedFrame::EndOfStream { wire_len: 8 }));
        }
        Ok(ControlFlow::Continue((8usize, len)))
    } else {
        let raw_len = i32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        if raw_len == 0 {
            return Ok(ControlFlow::Break(PeekedFrame::EndOfStream { wire_len: 4 }));
        }
        if raw_len < 0 || raw_len % 8 != 0 {
            return Err(BulkIngestError::InvalidStream {
                detail: "invalid Arrow IPC message framing".to_owned(),
            });
        }
        let len = usize::try_from(raw_len).map_err(|_| BulkIngestError::InvalidStream {
            detail: "invalid Arrow IPC metadata length".to_owned(),
        })?;
        if !has_seen_schema && len > config.max_wire_message_bytes {
            return Err(BulkIngestError::InvalidStream {
                detail: "invalid Arrow IPC leading schema framing".to_owned(),
            });
        }
        Ok(ControlFlow::Continue((4usize, len)))
    }
}

/// Validates a message's declared `raw_body_len` and returns the body length
/// and the message's total wire length after the `header_end` bytes of
/// prefix and metadata.
///
/// # Errors
///
/// Returns [`BulkIngestError::InvalidStream`] for a negative body length, and
/// [`BulkIngestError::PayloadTooLarge`] when the total wire length overflows
/// or exceeds `config.max_wire_message_bytes`.
fn message_wire_len(
    raw_body_len: i64,
    header_end: usize,
    config: &BulkIngestConfig,
) -> Result<(usize, usize), BulkIngestError> {
    if raw_body_len < 0 {
        return Err(BulkIngestError::InvalidStream {
            detail: format!("negative Arrow IPC bodyLength ({raw_body_len})"),
        });
    }
    let body_len = usize::try_from(raw_body_len).map_err(|_| BulkIngestError::PayloadTooLarge {
        bytes: usize::MAX,
        limit: config.max_wire_message_bytes,
    })?;
    let total_wire_len =
        header_end
            .checked_add(body_len)
            .ok_or(BulkIngestError::PayloadTooLarge {
                bytes: usize::MAX,
                limit: config.max_wire_message_bytes,
            })?;
    if total_wire_len > config.max_wire_message_bytes {
        return Err(BulkIngestError::PayloadTooLarge {
            bytes: total_wire_len,
            limit: config.max_wire_message_bytes,
        });
    }
    Ok((body_len, total_wire_len))
}

/// Inspects the leading Arrow IPC stream message in `buf` before decoding so
/// oversized wire messages and oversized decoded batches (including compressed
/// frames) are rejected prior to Arrow allocation or decompression.
///
/// # Errors
///
/// Returns [`BulkIngestError::PayloadTooLarge`] when the framed message wire
/// length exceeds `config.max_wire_message_bytes` or when a `RecordBatch`'s
/// declared decoded buffer sum exceeds `config.max_decoded_frame_bytes`, and
/// [`BulkIngestError::InvalidStream`] when framing or FlatBuffer metadata is
/// malformed.
fn inspect_leading_frame(
    buf: &[u8],
    config: &BulkIngestConfig,
    has_seen_schema: bool,
) -> Result<PeekedFrame, BulkIngestError> {
    let (prefix_len, meta_len) = match frame_prefix(buf, config, has_seen_schema)? {
        ControlFlow::Continue(lengths) => lengths,
        ControlFlow::Break(frame) => return Ok(frame),
    };

    let header_end = prefix_len
        .checked_add(meta_len)
        .ok_or(BulkIngestError::PayloadTooLarge {
            bytes: usize::MAX,
            limit: config.max_wire_message_bytes,
        })?;
    if header_end > config.max_wire_message_bytes {
        return Err(BulkIngestError::PayloadTooLarge {
            bytes: header_end,
            limit: config.max_wire_message_bytes,
        });
    }
    if buf.len() < header_end {
        return Ok(PeekedFrame::Incomplete);
    }

    let message = arrow::ipc::root_as_message(&buf[prefix_len..header_end]).map_err(|error| {
        BulkIngestError::InvalidStream {
            detail: format!("invalid Arrow IPC message metadata: {error}"),
        }
    })?;

    let (body_len, total_wire_len) = message_wire_len(message.bodyLength(), header_end, config)?;

    if let Some(record_batch) = message.header_as_record_batch() {
        return inspect_batch_decoded_bytes(
            &record_batch,
            buf,
            header_end,
            body_len,
            total_wire_len,
            config,
            FrameKind::RecordBatch,
        );
    }

    if let Some(dict_batch) = message.header_as_dictionary_batch() {
        let Some(record_batch) = dict_batch.data() else {
            return Err(BulkIngestError::InvalidStream {
                detail: "Arrow IPC DictionaryBatch is missing its data RecordBatch".to_owned(),
            });
        };
        return inspect_batch_decoded_bytes(
            &record_batch,
            buf,
            header_end,
            body_len,
            total_wire_len,
            config,
            FrameKind::DictionaryBatch,
        );
    }

    let kind = if let Some(schema) = message.header_as_schema() {
        FrameKind::Schema {
            has_dictionaries: ipc_schema_has_dictionary(&schema),
        }
    } else {
        FrameKind::Other
    };

    if buf.len() < total_wire_len {
        return Ok(PeekedFrame::AwaitingBody(PendingFrameHeader {
            total_wire_len,
            uncompressed_decoded_bytes: Some(0),
            kind,
        }));
    }
    Ok(PeekedFrame::CompleteMessage {
        wire_len: total_wire_len,
        declared_decoded_bytes: 0,
        kind,
    })
}

/// Recursively sums `Buffer::len()` across `data`'s buffers, null bitmap, and
/// child arrays.
fn array_data_buffer_bytes(data: &ArrayData) -> usize {
    let own: usize = data.buffers().iter().map(Buffer::len).sum();
    let nulls = data.nulls().map_or(0, |n| n.buffer().len());
    let children: usize = data.child_data().iter().map(array_data_buffer_bytes).sum();
    own.saturating_add(nulls).saturating_add(children)
}

/// Sums the logical byte length (`buf.len()`) of every buffer across all
/// columns (and child arrays) of `batch`.
///
/// Unlike [`RecordBatch::get_array_memory_size`], which sums `buf.capacity()`
/// per buffer and therefore multiplies a shared zero-copy IPC frame allocation
/// by the number of incompressible columns, this returns the exact decoded
/// payload size of the batch.
#[must_use]
pub(crate) fn batch_buffer_bytes(batch: &RecordBatch) -> usize {
    batch
        .columns()
        .iter()
        .map(|col| array_data_buffer_bytes(&col.to_data()))
        .fold(0usize, usize::saturating_add)
}

/// Computes the logical buffer byte size of a potentially sliced `RecordBatch`,
/// accounting for each column's active row slice rather than its un-sliced
/// parent buffer length.
///
/// Falls back to [`batch_buffer_bytes`] for layouts where Arrow's slice sizing
/// returns an error.
#[must_use]
pub(crate) fn batch_slice_buffer_bytes(batch: &RecordBatch) -> usize {
    batch
        .columns()
        .iter()
        .map(|col| {
            let data = col.to_data();
            data.get_slice_memory_size()
                .unwrap_or_else(|_| array_data_buffer_bytes(&data))
        })
        .fold(0usize, usize::saturating_add)
}

/// Computes declared decoded buffer bytes for a `RecordBatch` payload (shared
/// by both `MessageHeader::RecordBatch` and `MessageHeader::DictionaryBatch`),
/// rejecting frames above `config.max_decoded_frame_bytes` before Arrow
/// allocates or decompresses them.
///
/// # Errors
///
/// Returns [`BulkIngestError::PayloadTooLarge`] when declared decoded bytes
/// exceed `config.max_decoded_frame_bytes`, and
/// [`BulkIngestError::InvalidStream`] when buffer descriptors are malformed.
fn inspect_batch_decoded_bytes(
    record_batch: &arrow::ipc::RecordBatch<'_>,
    buf: &[u8],
    header_end: usize,
    body_len: usize,
    total_wire_len: usize,
    config: &BulkIngestConfig,
    kind: FrameKind,
) -> Result<PeekedFrame, BulkIngestError> {
    if record_batch.compression().is_none() {
        let declared_decoded_bytes = uncompressed_buffer_bytes(record_batch, body_len)?;
        if declared_decoded_bytes > config.max_decoded_frame_bytes {
            return Err(BulkIngestError::PayloadTooLarge {
                bytes: declared_decoded_bytes,
                limit: config.max_decoded_frame_bytes,
            });
        }
        if buf.len() < total_wire_len {
            return Ok(PeekedFrame::AwaitingBody(PendingFrameHeader {
                total_wire_len,
                uncompressed_decoded_bytes: Some(declared_decoded_bytes),
                kind,
            }));
        }
        return Ok(PeekedFrame::CompleteMessage {
            wire_len: total_wire_len,
            declared_decoded_bytes,
            kind,
        });
    }

    if buf.len() < total_wire_len {
        return Ok(PeekedFrame::AwaitingBody(PendingFrameHeader {
            total_wire_len,
            uncompressed_decoded_bytes: None,
            kind,
        }));
    }
    let declared_decoded_bytes = compressed_buffer_decoded_bytes(
        record_batch,
        &buf[header_end..total_wire_len],
        config.max_decoded_frame_bytes,
    )?;
    if declared_decoded_bytes > config.max_decoded_frame_bytes {
        return Err(BulkIngestError::PayloadTooLarge {
            bytes: declared_decoded_bytes,
            limit: config.max_decoded_frame_bytes,
        });
    }
    Ok(PeekedFrame::CompleteMessage {
        wire_len: total_wire_len,
        declared_decoded_bytes,
        kind,
    })
}

/// Validates one Arrow IPC `Buffer` `(offset, length)` descriptor against
/// `body_len`, returning `(offset, length)`.
///
/// # Errors
///
/// Returns [`BulkIngestError::InvalidStream`] when `offset` or `length` is
/// negative, overflows `usize`, or lies outside `0..=body_len`.
pub(super) fn validate_ipc_buffer_range(
    offset: i64,
    length: i64,
    body_len: usize,
) -> Result<(usize, usize), BulkIngestError> {
    let offset = usize::try_from(offset).map_err(|_| BulkIngestError::InvalidStream {
        detail: "negative Arrow IPC buffer offset".to_owned(),
    })?;
    let length = usize::try_from(length).map_err(|_| BulkIngestError::InvalidStream {
        detail: "negative Arrow IPC buffer length".to_owned(),
    })?;
    let end = offset
        .checked_add(length)
        .ok_or_else(|| BulkIngestError::InvalidStream {
            detail: "Arrow IPC buffer range overflow".to_owned(),
        })?;
    if end > body_len {
        return Err(BulkIngestError::InvalidStream {
            detail: format!(
                "Arrow IPC buffer range {offset}..{end} exceeds body length {body_len}"
            ),
        });
    }
    Ok((offset, length))
}

/// Parses the 8-byte little-endian uncompressed length header of a non-empty
/// compressed Arrow IPC buffer (`-1` denotes uncompressed inline payload of
/// `compressed_len - 8`).
///
/// # Errors
///
/// Returns [`BulkIngestError::InvalidStream`] for invalid negative lengths
/// (`< -1`) or `compressed_len < 8`, and [`BulkIngestError::PayloadTooLarge`]
/// when the declared uncompressed length overflows `usize`.
pub(super) fn parse_compressed_ipc_buffer_len(
    header: [u8; 8],
    compressed_len: usize,
    max_decoded_frame_bytes: usize,
) -> Result<usize, BulkIngestError> {
    if compressed_len < 8 {
        return Err(BulkIngestError::InvalidStream {
            detail: format!(
                "compressed Arrow IPC buffer length ({compressed_len}) smaller than 8-byte header"
            ),
        });
    }
    let raw_uncompressed = i64::from_le_bytes(header);
    if raw_uncompressed == -1 {
        Ok(compressed_len - 8)
    } else if raw_uncompressed >= 0 {
        usize::try_from(raw_uncompressed).map_err(|_| BulkIngestError::PayloadTooLarge {
            bytes: usize::MAX,
            limit: max_decoded_frame_bytes,
        })
    } else {
        Err(BulkIngestError::InvalidStream {
            detail: format!(
                "invalid negative uncompressed length ({raw_uncompressed}) in compressed Arrow IPC buffer"
            ),
        })
    }
}

/// Sums declared buffer byte lengths for an uncompressed Arrow IPC `RecordBatch`.
///
/// # Errors
///
/// Returns [`BulkIngestError::InvalidStream`] when any buffer descriptor has a
/// negative offset/length or lies outside `body_len`.
pub(super) fn uncompressed_buffer_bytes(
    record_batch: &arrow::ipc::RecordBatch<'_>,
    body_len: usize,
) -> Result<usize, BulkIngestError> {
    let Some(buffers) = record_batch.buffers() else {
        return Ok(0);
    };
    let mut total: usize = 0;
    for buf in buffers {
        let (_, length) = validate_ipc_buffer_range(buf.offset(), buf.length(), body_len)?;
        total = total.saturating_add(length);
    }
    Ok(total)
}

/// Sums declared uncompressed buffer byte lengths for a compressed Arrow IPC
/// `RecordBatch` by reading each buffer's 8-byte little-endian uncompressed
/// length prefix without decompressing.
///
/// # Errors
///
/// Returns [`BulkIngestError::InvalidStream`] when any compressed buffer slice
/// is out of bounds, shorter than 8 bytes (when non-empty), or carries an
/// invalid negative length prefix (`< -1`), and
/// [`BulkIngestError::PayloadTooLarge`] when a declared length overflows
/// `usize`.
pub(super) fn compressed_buffer_decoded_bytes(
    record_batch: &arrow::ipc::RecordBatch<'_>,
    body: &[u8],
    max_decoded_frame_bytes: usize,
) -> Result<usize, BulkIngestError> {
    let Some(buffers) = record_batch.buffers() else {
        return Ok(0);
    };
    let mut total: usize = 0;
    for buf in buffers {
        let (offset, length) = validate_ipc_buffer_range(buf.offset(), buf.length(), body.len())?;
        if length == 0 {
            continue;
        }
        if length < 8 {
            return Err(BulkIngestError::InvalidStream {
                detail: format!(
                    "compressed Arrow IPC buffer length ({length}) smaller than 8-byte header"
                ),
            });
        }
        let header: [u8; 8] =
            body[offset..offset + 8]
                .try_into()
                .map_err(|_| BulkIngestError::InvalidStream {
                    detail: "compressed Arrow IPC buffer header slice failed".to_owned(),
                })?;
        let decoded_len = parse_compressed_ipc_buffer_len(header, length, max_decoded_frame_bytes)?;
        total = total.saturating_add(decoded_len);
    }
    Ok(total)
}

/// One framed Arrow IPC message handed from the async socket reader to the
/// ordered blocking IPC decoder task, carrying its live wire and pre-reserved
/// decoded-batch [`MemoryReservation`]s.
enum DecodeFrameWork {
    /// Arrow IPC end-of-stream marker (`4` or `8` bytes).
    EndOfStream {
        /// Framed end-of-stream bytes.
        frame: Bytes,
        /// Live wire reservation covering `frame.len()` bytes until decoded.
        wire_reservation: MemoryReservation,
    },
    /// Complete Arrow IPC message (`Schema`, `DictionaryBatch`, or
    /// `RecordBatch`).
    Message {
        /// Framed message bytes (`prefix + metadata + body`).
        frame: Bytes,
        /// Live wire reservation covering `frame.len()` bytes until decoded.
        wire_reservation: MemoryReservation,
        /// Pre-reserved decoded batch workspace (present for `RecordBatch`).
        batch_reservation: Option<MemoryReservation>,
        /// Classification of this IPC message frame.
        kind: FrameKind,
    },
}

/// Decodes one complete Arrow IPC message frame using `decoder`, releases
/// `wire_reservation`, enforces `max_decoded_frame_bytes`, and transfers
/// `batch_reservation` onto a governed [`ReservedBatch`] when a batch is
/// produced.
///
/// # Errors
///
/// Returns [`BulkIngestError::InvalidStream`] on malformed frames or
/// unconsumed bytes, [`BulkIngestError::PayloadTooLarge`] when decoded bytes
/// exceed `max_decoded_frame_bytes`, or [`BulkIngestError::CapacityExceeded`]
/// / [`BulkIngestError::Internal`] when memory governance fails.
fn decode_message_frame(
    decoder: &mut StreamDecoder,
    frame: Bytes,
    wire_reservation: MemoryReservation,
    batch_reservation: Option<MemoryReservation>,
    memory_pool: &Arc<dyn MemoryPool>,
    max_decoded_frame_bytes: usize,
) -> Result<Option<ReservedBatch>, BulkIngestError> {
    let mut pending = Buffer::from(frame);
    let mut decoded_batch = None;
    while !pending.is_empty() {
        let before = pending.len();
        // Catch panics from arrow-ipc on malformed caller input, matching
        // `scribe::preprocess::NativeSliceProducer::decode_next`.
        let decoded = catch_unwind(AssertUnwindSafe(|| decoder.decode(&mut pending)))
            .map_err(|_| BulkIngestError::InvalidStream {
                detail: "malformed Arrow IPC frame".to_owned(),
            })?
            .map_err(|error| BulkIngestError::InvalidStream {
                detail: format!("invalid Arrow IPC frame: {error}"),
            })?;
        if let Some(batch) = decoded {
            decoded_batch = Some(batch);
            break;
        }
        if pending.len() == before {
            break;
        }
    }
    let unconsumed = pending.len();
    drop(pending);
    drop(wire_reservation);
    if unconsumed > 0 {
        return Err(BulkIngestError::InvalidStream {
            detail: format!(
                "Arrow IPC decoder left {unconsumed} unconsumed bytes in complete frame"
            ),
        });
    }

    let Some(batch) = decoded_batch else {
        return Ok(None);
    };
    let decoded_bytes = batch_buffer_bytes(&batch);
    if decoded_bytes > max_decoded_frame_bytes {
        return Err(BulkIngestError::PayloadTooLarge {
            bytes: decoded_bytes,
            limit: max_decoded_frame_bytes,
        });
    }
    let reserved = match batch_reservation {
        Some(ws) => {
            ReservedBatch::try_new_from_workspace(batch, memory_pool, "bifrost-bulk-ipc-batch", ws)?
        }
        None => ReservedBatch::try_new(batch, memory_pool, "bifrost-bulk-ipc-batch")?,
    };
    Ok(Some(reserved))
}

/// Decodes an Arrow IPC end-of-stream marker on `decoder`, releases
/// `wire_reservation`, and rejects any trailing unconsumed bytes.
///
/// # Errors
///
/// Returns [`BulkIngestError::InvalidStream`] when the marker is malformed or
/// leaves trailing unconsumed bytes.
fn decode_eos_frame(
    decoder: &mut StreamDecoder,
    frame: Bytes,
    wire_reservation: MemoryReservation,
) -> Result<(), BulkIngestError> {
    let mut pending = Buffer::from(frame);
    let _ = catch_unwind(AssertUnwindSafe(|| decoder.decode(&mut pending)))
        .map_err(|_| BulkIngestError::InvalidStream {
            detail: "malformed Arrow IPC end-of-stream marker".to_owned(),
        })?
        .map_err(|error| BulkIngestError::InvalidStream {
            detail: format!("invalid Arrow IPC end-of-stream marker: {error}"),
        })?;
    let unconsumed = pending.len();
    drop(pending);
    drop(wire_reservation);
    if unconsumed > 0 {
        return Err(BulkIngestError::InvalidStream {
            detail: format!(
                "trailing unconsumed bytes ({unconsumed}) after Arrow IPC end-of-stream"
            ),
        });
    }
    Ok(())
}

/// Sends one decoded [`ReservedBatch`] to `tx` on `runtime` while observing
/// `cancel`.
///
/// # Errors
///
/// Returns [`BulkIngestError::ShuttingDown`] when `cancel` fires or `tx` is
/// closed.
fn send_decoded_batch(
    tx: &mpsc::Sender<ReservedBatch>,
    reserved: ReservedBatch,
    cancel: &CancellationToken,
    runtime: &tokio::runtime::Handle,
) -> Result<(), BulkIngestError> {
    runtime.block_on(async {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(BulkIngestError::ShuttingDown),
            sent = tx.send(reserved) => {
                sent.map_err(|_| BulkIngestError::ShuttingDown)
            }
        }
    })
}

/// One `RecordBatch` frame dispatched to a parallel blocking decode worker.
struct ParallelDecodeJob {
    /// Framed Arrow IPC `RecordBatch` bytes.
    frame: Bytes,
    /// Live wire reservation covering `frame.len()` bytes until decoded.
    wire_reservation: MemoryReservation,
    /// Pre-reserved decoded batch workspace.
    batch_reservation: Option<MemoryReservation>,
    /// One-shot channel delivering the decoded result to the FIFO collector.
    result_tx: std::sync::mpsc::SyncSender<Result<Option<ReservedBatch>, BulkIngestError>>,
}

/// Shared FIFO work queue feeding parallel Arrow IPC decode workers.
struct SharedDecodeQueue {
    /// Mutex-protected pending jobs and closed flag.
    state: Mutex<SharedDecodeQueueState>,
    /// Condition variable waking idle workers on new jobs or queue close.
    ready: Condvar,
}

/// Interior state of [`SharedDecodeQueue`].
struct SharedDecodeQueueState {
    /// Queued `RecordBatch` decode jobs awaiting a worker.
    jobs: VecDeque<ParallelDecodeJob>,
    /// `true` once no further jobs will be enqueued.
    closed: bool,
}

impl SharedDecodeQueue {
    /// Constructs an empty open [`SharedDecodeQueue`].
    fn new() -> Self {
        Self {
            state: Mutex::new(SharedDecodeQueueState {
                jobs: VecDeque::new(),
                closed: false,
            }),
            ready: Condvar::new(),
        }
    }

    /// Enqueues `job` and wakes one waiting worker.
    fn push(&self, job: ParallelDecodeJob) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.jobs.push_back(job);
        drop(guard);
        self.ready.notify_one();
    }

    /// Removes and returns the next job, blocking until one arrives or the
    /// queue is closed.
    fn pop(&self) -> Option<ParallelDecodeJob> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if let Some(job) = guard.jobs.pop_front() {
                return Some(job);
            }
            if guard.closed {
                return None;
            }
            guard = self
                .ready
                .wait(guard)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Marks the queue closed and wakes all waiting workers.
    fn close(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.closed = true;
        drop(guard);
        self.ready.notify_all();
    }
}

/// Ordered item handed from the dispatcher to the FIFO collector thread.
enum CollectorItem {
    /// One-shot receiver for a `RecordBatch` decoding on a parallel worker.
    Parallel(std::sync::mpsc::Receiver<Result<Option<ReservedBatch>, BulkIngestError>>),
    /// Batch already decoded synchronously on the dispatcher fallback path.
    Direct(ReservedBatch),
}

/// Primes a fresh [`StreamDecoder`] with the already-validated `schema_frame`
/// for a parallel non-dictionary decode worker.
///
/// # Errors
///
/// Returns [`BulkIngestError::InvalidStream`] if priming fails unexpectedly.
fn init_worker_decoder(schema_frame: Bytes) -> Result<StreamDecoder, BulkIngestError> {
    let mut decoder = StreamDecoder::new();
    let mut pending = Buffer::from(schema_frame);
    while !pending.is_empty() {
        let before = pending.len();
        let _ = catch_unwind(AssertUnwindSafe(|| decoder.decode(&mut pending)))
            .map_err(|_| BulkIngestError::InvalidStream {
                detail: "malformed Arrow IPC schema frame".to_owned(),
            })?
            .map_err(|error| BulkIngestError::InvalidStream {
                detail: format!("invalid Arrow IPC schema frame: {error}"),
            })?;
        if pending.len() == before {
            break;
        }
    }
    Ok(decoder)
}

/// Configuration and shared resources for [`run_parallel_ipc_decoder`].
struct ParallelDecodeContext {
    /// Leading non-dictionary Arrow IPC `Schema` frame bytes used to prime
    /// each worker's independent [`StreamDecoder`].
    schema_frame: Bytes,
    /// Shared memory pool governing decoded batch reservations.
    memory_pool: Arc<dyn MemoryPool>,
    /// Hard decoded-batch memory limit enforced per batch.
    max_decoded_frame_bytes: usize,
    /// Number of parallel blocking decode worker threads.
    worker_count: usize,
    /// Cancellation token shared across dispatcher, workers, and collector.
    cancel: CancellationToken,
    /// Tokio runtime handle used for cancellable channel sends/receives.
    runtime: tokio::runtime::Handle,
}

/// Decodes non-dictionary Arrow IPC `RecordBatch` frames in parallel across
/// `ctx.worker_count` blocking workers while preserving exact FIFO stream
/// order, pre-allocation [`MemoryPool`] governance, cancellation, and error
/// propagation.
///
/// # Errors
///
/// Propagates [`BulkIngestError::InvalidStream`],
/// [`BulkIngestError::PayloadTooLarge`], [`BulkIngestError::CapacityExceeded`],
/// or [`BulkIngestError::ShuttingDown`].
fn run_parallel_ipc_decoder(
    ctx: ParallelDecodeContext,
    mut primary_decoder: StreamDecoder,
    mut decode_rx: mpsc::Receiver<DecodeFrameWork>,
    tx: mpsc::Sender<ReservedBatch>,
) -> Result<u64, BulkIngestError> {
    let queue = Arc::new(SharedDecodeQueue::new());
    let (order_tx, order_rx) =
        std::sync::mpsc::sync_channel::<CollectorItem>(ctx.worker_count.max(2));

    let (dispatch_result, collector_result) = std::thread::scope(|scope| {
        let mut worker_handles = Vec::with_capacity(ctx.worker_count);
        for _ in 0..ctx.worker_count {
            let worker_queue = Arc::clone(&queue);
            let worker_schema = ctx.schema_frame.clone();
            let worker_pool = Arc::clone(&ctx.memory_pool);
            let worker_cancel = ctx.cancel.clone();
            let max_decoded_frame_bytes = ctx.max_decoded_frame_bytes;
            worker_handles.push(scope.spawn(move || {
                run_decode_worker(
                    &worker_queue,
                    worker_schema,
                    &worker_pool,
                    max_decoded_frame_bytes,
                    &worker_cancel,
                );
            }));
        }

        let collector_cancel = ctx.cancel.clone();
        let collector_runtime = ctx.runtime.clone();
        let collector_handle = scope.spawn(move || -> Result<u64, BulkIngestError> {
            run_decode_collector(&order_rx, &tx, &collector_cancel, &collector_runtime)
        });

        let dispatch_res = dispatch_parallel_decode(
            &ctx,
            &mut primary_decoder,
            &mut decode_rx,
            &queue,
            &order_tx,
        );

        queue.close();
        drop(order_tx);

        let collector_res = collector_handle.join().unwrap_or_else(|_| {
            Err(BulkIngestError::Internal {
                detail: "bulk load IPC collector thread panicked".to_owned(),
            })
        });
        for handle in worker_handles {
            let _ = handle.join();
        }
        (dispatch_res, collector_res)
    });

    if let Err(err) = &collector_result
        && !matches!(err, BulkIngestError::ShuttingDown)
    {
        return collector_result;
    }
    dispatch_result?;
    let total_batches = collector_result?;

    if ctx.cancel.is_cancelled() {
        return Err(BulkIngestError::ShuttingDown);
    }
    primary_decoder
        .finish()
        .map_err(|error| BulkIngestError::InvalidStream {
            detail: format!("truncated or malformed Arrow IPC stream: {error}"),
        })?;
    Ok(total_batches)
}

/// Runs one parallel decode worker: primes an independent [`StreamDecoder`]
/// with `schema_frame`, then decodes queued `RecordBatch` jobs until the queue
/// closes, answering each job on its one-shot channel (with
/// [`BulkIngestError::ShuttingDown`] once `cancel` fires).
fn run_decode_worker(
    queue: &SharedDecodeQueue,
    schema_frame: Bytes,
    memory_pool: &Arc<dyn MemoryPool>,
    max_decoded_frame_bytes: usize,
    cancel: &CancellationToken,
) {
    let mut decoder_result = init_worker_decoder(schema_frame);
    while let Some(job) = queue.pop() {
        if cancel.is_cancelled() {
            let _ = job.result_tx.send(Err(BulkIngestError::ShuttingDown));
            continue;
        }
        let outcome = match &mut decoder_result {
            Ok(decoder) => decode_message_frame(
                decoder,
                job.frame,
                job.wire_reservation,
                job.batch_reservation,
                memory_pool,
                max_decoded_frame_bytes,
            ),
            Err(err) => Err(BulkIngestError::InvalidStream {
                detail: format!("worker schema init failed: {err}"),
            }),
        };
        let _ = job.result_tx.send(outcome);
    }
}

/// Runs the ordered collector: receives each dispatched item in stream order,
/// waits for a parallel result where needed, and forwards every decoded batch
/// to `tx`, returning the number of batches forwarded.
///
/// # Errors
///
/// Returns [`BulkIngestError::ShuttingDown`] once `cancel` fires or a worker
/// result channel closes, or the first worker decode or forwarding error; any
/// error cancels `cancel` first.
fn run_decode_collector(
    order_rx: &std::sync::mpsc::Receiver<CollectorItem>,
    tx: &mpsc::Sender<ReservedBatch>,
    cancel: &CancellationToken,
    runtime: &tokio::runtime::Handle,
) -> Result<u64, BulkIngestError> {
    let mut total_batches: u64 = 0;
    while let Ok(item) = order_rx.recv() {
        if cancel.is_cancelled() {
            return Err(BulkIngestError::ShuttingDown);
        }
        let maybe_batch = match item {
            CollectorItem::Parallel(result_rx) => match result_rx.recv() {
                Ok(Ok(batch)) => batch,
                Ok(Err(err)) => {
                    cancel.cancel();
                    return Err(err);
                }
                Err(_) => {
                    cancel.cancel();
                    return Err(BulkIngestError::ShuttingDown);
                }
            },
            CollectorItem::Direct(batch) => Some(batch),
        };
        if let Some(reserved) = maybe_batch {
            if let Err(err) = send_decoded_batch(tx, reserved, cancel, runtime) {
                cancel.cancel();
                return Err(err);
            }
            total_batches = total_batches.saturating_add(1);
        }
    }
    if cancel.is_cancelled() {
        return Err(BulkIngestError::ShuttingDown);
    }
    Ok(total_batches)
}

/// Runs the dispatcher: routes each frame from `decode_rx` in stream order,
/// queuing `RecordBatch` frames for the parallel workers until the first
/// non-`RecordBatch` message or the end-of-stream marker, after which frames
/// decode sequentially on `primary_decoder`. Returns once the input ends,
/// `cancel` fires, or the collector stops accepting items.
///
/// # Errors
///
/// Returns [`BulkIngestError::ShuttingDown`] when cancellation is observed
/// after a frame arrives, or the sequential decode error; a decode error
/// cancels `ctx.cancel` first.
fn dispatch_parallel_decode(
    ctx: &ParallelDecodeContext,
    primary_decoder: &mut StreamDecoder,
    decode_rx: &mut mpsc::Receiver<DecodeFrameWork>,
    queue: &SharedDecodeQueue,
    order_tx: &std::sync::mpsc::SyncSender<CollectorItem>,
) -> Result<(), BulkIngestError> {
    let cancel = &ctx.cancel;
    let mut saw_eos = false;
    let mut fallback_sequential = false;
    loop {
        let next_work = ctx.runtime.block_on(async {
            tokio::select! {
                biased;
                () = cancel.cancelled() => None,
                work = decode_rx.recv() => work,
            }
        });
        let Some(work) = next_work else {
            return Ok(());
        };
        if cancel.is_cancelled() {
            return Err(BulkIngestError::ShuttingDown);
        }
        match work {
            DecodeFrameWork::EndOfStream {
                frame,
                wire_reservation,
            } => {
                if let Err(err) = decode_eos_frame(primary_decoder, frame, wire_reservation) {
                    cancel.cancel();
                    return Err(err);
                }
                saw_eos = true;
            }
            DecodeFrameWork::Message {
                frame,
                wire_reservation,
                batch_reservation,
                kind: FrameKind::RecordBatch,
            } if !saw_eos && !fallback_sequential => {
                let (result_tx, result_rx) = std::sync::mpsc::sync_channel(1);
                queue.push(ParallelDecodeJob {
                    frame,
                    wire_reservation,
                    batch_reservation,
                    result_tx,
                });
                if order_tx.send(CollectorItem::Parallel(result_rx)).is_err() {
                    // Collector exited early (error or cancellation).
                    return Ok(());
                }
            }
            DecodeFrameWork::Message {
                frame,
                wire_reservation,
                batch_reservation,
                kind: _,
            } => {
                fallback_sequential = true;
                match decode_message_frame(
                    primary_decoder,
                    frame,
                    wire_reservation,
                    batch_reservation,
                    &ctx.memory_pool,
                    ctx.max_decoded_frame_bytes,
                ) {
                    Ok(Some(reserved)) => {
                        if order_tx.send(CollectorItem::Direct(reserved)).is_err() {
                            return Ok(());
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        cancel.cancel();
                        return Err(err);
                    }
                }
            }
        }
    }
}

/// Decodes one frame on the sequential `decoder` and forwards any decoded
/// batch to `tx`, returning the number of batches forwarded (`0` or `1`).
///
/// # Errors
///
/// Propagates the decode error or the forwarding error.
fn decode_sequential_work(
    work: DecodeFrameWork,
    decoder: &mut StreamDecoder,
    memory_pool: &Arc<dyn MemoryPool>,
    max_decoded_frame_bytes: usize,
    tx: &mpsc::Sender<ReservedBatch>,
    cancel: &CancellationToken,
    runtime: &tokio::runtime::Handle,
) -> Result<u64, BulkIngestError> {
    match work {
        DecodeFrameWork::EndOfStream {
            frame,
            wire_reservation,
        } => {
            decode_eos_frame(decoder, frame, wire_reservation)?;
            Ok(0)
        }
        DecodeFrameWork::Message {
            frame,
            wire_reservation,
            batch_reservation,
            kind: _,
        } => {
            let Some(reserved) = decode_message_frame(
                decoder,
                frame,
                wire_reservation,
                batch_reservation,
                memory_pool,
                max_decoded_frame_bytes,
            )?
            else {
                return Ok(0);
            };
            send_decoded_batch(tx, reserved, cancel, runtime)?;
            Ok(1)
        }
    }
}

/// RAII guard cancelling the blocking IPC decoder task if
/// [`stream_ipc_to_channel`] is dropped mid-flight.
struct DecoderCancelGuard {
    /// Child cancellation token shared with the blocking decoder task.
    cancel: CancellationToken,
    /// Disarmed once the decoder task has been awaited cleanly.
    armed: bool,
}

impl Drop for DecoderCancelGuard {
    fn drop(&mut self) {
        if self.armed {
            self.cancel.cancel();
        }
    }
}

/// Runs the ordered blocking Arrow IPC decoder loop, decompressing LZ4/ZSTD
/// frames off the Tokio async worker thread so socket reads, IPC decoding, and
/// `run_bulk_writer` overlap cleanly.
///
/// For non-dictionary schemas, dispatches `RecordBatch` frames across
/// `worker_count` parallel blocking workers while preserving exact FIFO order.
/// Dictionary-encoded schemas decode sequentially on one [`StreamDecoder`].
///
/// # Errors
///
/// Propagates [`BulkIngestError::InvalidStream`],
/// [`BulkIngestError::PayloadTooLarge`], [`BulkIngestError::CapacityExceeded`],
/// or [`BulkIngestError::ShuttingDown`].
fn run_blocking_ipc_decoder(
    mut decode_rx: mpsc::Receiver<DecodeFrameWork>,
    tx: mpsc::Sender<ReservedBatch>,
    memory_pool: Arc<dyn MemoryPool>,
    max_decoded_frame_bytes: usize,
    worker_count: usize,
    cancel: CancellationToken,
    runtime: tokio::runtime::Handle,
) -> Result<u64, BulkIngestError> {
    let mut decoder = StreamDecoder::new();
    let mut total_batches: u64 = 0;

    if let Some(first_work) = decode_rx.blocking_recv() {
        if cancel.is_cancelled() {
            return Err(BulkIngestError::ShuttingDown);
        }
        match first_work {
            DecodeFrameWork::Message {
                frame,
                wire_reservation,
                batch_reservation,
                kind:
                    FrameKind::Schema {
                        has_dictionaries: false,
                    },
            } if worker_count > 1 => {
                let schema_frame = frame.clone();
                if let Some(reserved) = decode_message_frame(
                    &mut decoder,
                    frame,
                    wire_reservation,
                    batch_reservation,
                    &memory_pool,
                    max_decoded_frame_bytes,
                )? {
                    send_decoded_batch(&tx, reserved, &cancel, &runtime)?;
                    total_batches = total_batches.saturating_add(1);
                }
                let parallel_batches = run_parallel_ipc_decoder(
                    ParallelDecodeContext {
                        schema_frame,
                        memory_pool,
                        max_decoded_frame_bytes,
                        worker_count,
                        cancel,
                        runtime,
                    },
                    decoder,
                    decode_rx,
                    tx,
                )?;
                return Ok(total_batches.saturating_add(parallel_batches));
            }
            work => {
                let forwarded = decode_sequential_work(
                    work,
                    &mut decoder,
                    &memory_pool,
                    max_decoded_frame_bytes,
                    &tx,
                    &cancel,
                    &runtime,
                )?;
                total_batches = total_batches.saturating_add(forwarded);
            }
        }
    }

    while let Some(work) = decode_rx.blocking_recv() {
        if cancel.is_cancelled() {
            return Err(BulkIngestError::ShuttingDown);
        }
        let forwarded = decode_sequential_work(
            work,
            &mut decoder,
            &memory_pool,
            max_decoded_frame_bytes,
            &tx,
            &cancel,
            &runtime,
        )?;
        total_batches = total_batches.saturating_add(forwarded);
    }

    if cancel.is_cancelled() {
        return Err(BulkIngestError::ShuttingDown);
    }

    decoder
        .finish()
        .map_err(|error| BulkIngestError::InvalidStream {
            detail: format!("truncated or malformed Arrow IPC stream: {error}"),
        })?;

    Ok(total_batches)
}

/// Incrementally decodes an Arrow IPC byte stream into bounded, memory-reserved
/// batches and sends them to `tx`.
///
/// Enforces:
/// 1. Per-chunk idle-read timeout (`config.idle_read_timeout`).
/// 2. Hard wire-message buffer cap (`config.max_wire_message_bytes`).
/// 3. Pre-decode hard decoded-batch memory cap (`config.max_decoded_frame_bytes`).
/// 4. [`MemoryPool`] pre-reservation before decoding and queuing each batch.
///
/// Frames wire messages on the async task and dispatches complete frames onto a
/// bounded ordered blocking decoder task so socket reads, LZ4 decompression,
/// and `run_bulk_writer` overlap while backpressure propagates directly to the
/// caller's TCP connection.
///
/// # Errors
///
/// Returns:
/// - [`BulkIngestError::Timeout`] when no stream chunk arrives within
///   `config.idle_read_timeout`.
/// - [`BulkIngestError::PayloadTooLarge`] when a wire IPC message or decoded
///   batch exceeds its configured byte cap.
/// - [`BulkIngestError::CapacityExceeded`] when `memory_pool` cannot reserve
///   the wire buffer or decoded batch memory.
/// - [`BulkIngestError::InvalidStream`] when the transport stream errors, the
///   IPC framing is malformed or truncated, or no batches are decoded.
/// - [`BulkIngestError::ShuttingDown`] when `cancel` is triggered before the
///   stream finishes.
pub(crate) async fn stream_ipc_to_channel<S, E>(
    body: S,
    tx: mpsc::Sender<ReservedBatch>,
    memory_pool: Arc<dyn MemoryPool>,
    config: &BulkIngestConfig,
    effective_cpu: usize,
    cancel: CancellationToken,
) -> Result<u64, BulkIngestError>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: Display,
{
    let worker_count = ipc_decode_worker_count(effective_cpu);
    let decode_queue_cap = config.channel_capacity.max(worker_count);
    let (decode_tx, decode_rx) = mpsc::channel::<DecodeFrameWork>(decode_queue_cap);
    let decoder_cancel = cancel.child_token();
    let mut decoder_guard = DecoderCancelGuard {
        cancel: decoder_cancel.clone(),
        armed: true,
    };
    let runtime = tokio::runtime::Handle::current();
    let decoder_pool = Arc::clone(&memory_pool);
    let max_decoded_frame_bytes = config.max_decoded_frame_bytes;
    let decoder_task_cancel = decoder_cancel.clone();
    let decoder_handle = tokio::task::spawn_blocking(move || {
        run_blocking_ipc_decoder(
            decode_rx,
            tx,
            decoder_pool,
            max_decoded_frame_bytes,
            worker_count,
            decoder_task_cancel,
            runtime,
        )
    });

    let mut state = IpcStreamState {
        wire_buf: BytesMut::new(),
        wire_reservation: MemoryConsumer::new("bifrost-bulk-ipc-wire").register(&memory_pool),
        dict_reservation: MemoryConsumer::new("bifrost-bulk-ipc-dict").register(&memory_pool),
        has_seen_schema: false,
        pending_frame: None,
        decode_tx: Some(decode_tx),
        memory_pool,
        config,
        cancel,
    };

    let frame_result = state.read_and_frame_stream(body).await;
    // Close the decode queue so the blocking decoder finishes (on normal EOF)
    // or unwinds immediately (on error/cancel).
    drop(state.decode_tx.take());
    if frame_result.is_err() {
        decoder_cancel.cancel();
    }

    let decode_result = decoder_handle
        .await
        .map_err(|error| BulkIngestError::Internal {
            detail: format!("bulk load IPC decoder task panicked: {error}"),
        })?;
    decoder_guard.armed = false;
    drop(state);

    match (frame_result, decode_result) {
        (Ok(()), Ok(total_batches)) => Ok(total_batches),
        (Ok(()), Err(decode_err)) => Err(decode_err),
        (Err(frame_err), Ok(_)) => Err(frame_err),
        (Err(frame_err), Err(decode_err)) => {
            if matches!(frame_err, BulkIngestError::ShuttingDown) {
                Err(decode_err)
            } else {
                Err(frame_err)
            }
        }
    }
}

/// Stateful incremental Arrow IPC framer holding wire buffer, memory
/// reservations, and bounded channel sender to the blocking decoder task.
struct IpcStreamState<'a> {
    /// Undecoded wire bytes awaiting more input; every byte here is reserved in
    /// `wire_reservation`.
    wire_buf: BytesMut,
    /// Shared-pool reservation covering `wire_buf` across fragmented chunks
    /// until each complete message is split off to the blocking decoder.
    wire_reservation: MemoryReservation,
    /// Shared-pool reservation covering decoded `DictionaryBatch` arrays
    /// retained inside the blocking `StreamDecoder` until `IpcStreamState` drops.
    dict_reservation: MemoryReservation,
    /// Whether the leading non-batch schema message has been framed.
    has_seen_schema: bool,
    /// Cached header metadata for an in-progress frame awaiting its remaining
    /// body bytes so `wire_buf` reserves once per frame and skips redundant
    /// FlatBuffer verification on intermediate chunks.
    pending_frame: Option<PendingFrameHeader>,
    /// Bounded ordered queue delivering framed IPC messages to the blocking
    /// decoder task (`None` once closed for EOF/teardown).
    decode_tx: Option<mpsc::Sender<DecodeFrameWork>>,
    /// Shared memory pool governing decoded batch reservations.
    memory_pool: Arc<dyn MemoryPool>,
    /// Bulk-load bounds and timeouts.
    config: &'a BulkIngestConfig,
    /// Cancellation token signalling shutdown or writer failure.
    cancel: CancellationToken,
}

impl IpcStreamState<'_> {
    /// Reads chunks from `body`, enforces idle-read timeouts and wire bounds,
    /// and dispatches all complete IPC frames into `self.decode_tx`.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError`] on timeout, oversized frame, memory-pool
    /// refusal, malformed/empty/truncated stream, or cancellation.
    async fn read_and_frame_stream<S, E>(&mut self, mut body: S) -> Result<(), BulkIngestError>
    where
        S: Stream<Item = Result<Bytes, E>> + Unpin,
        E: Display,
    {
        let mut saw_any_bytes = false;

        loop {
            let next_chunk = tokio::select! {
                biased;
                () = self.cancel.cancelled() => {
                    return Err(BulkIngestError::ShuttingDown);
                }
                timed = tokio::time::timeout(self.config.idle_read_timeout, body.next()) => {
                    match timed {
                        Ok(chunk) => chunk,
                        Err(_) => {
                            return Err(BulkIngestError::Timeout {
                                detail: format!(
                                    "no Arrow IPC chunk received within {:?}",
                                    self.config.idle_read_timeout
                                ),
                            });
                        }
                    }
                }
            };

            let Some(chunk_result) = next_chunk else {
                break;
            };
            let chunk = chunk_result.map_err(|error| BulkIngestError::InvalidStream {
                detail: format!("failed reading Arrow IPC stream body: {error}"),
            })?;
            if chunk.is_empty() {
                continue;
            }
            saw_any_bytes = true;

            // Slice incoming chunks so even a single oversized network chunk cannot
            // exceed `max_wire_message_bytes` before being inspected and decoded.
            let mut offset = 0usize;
            while offset < chunk.len() {
                let max_step = self
                    .config
                    .max_wire_message_bytes
                    .saturating_sub(self.wire_buf.len())
                    .max(1);
                let end = (offset + max_step).min(chunk.len());
                let slice = &chunk[offset..end];
                offset = end;

                let next_wire_len = self.wire_buf.len().saturating_add(slice.len());
                if next_wire_len > self.config.max_wire_message_bytes {
                    return Err(BulkIngestError::PayloadTooLarge {
                        bytes: next_wire_len,
                        limit: self.config.max_wire_message_bytes,
                    });
                }
                self.wire_reservation
                    .try_grow(slice.len())
                    .map_err(|error| BulkIngestError::CapacityExceeded {
                        detail: format!("bulk load wire buffer memory limit reached: {error}"),
                    })?;
                self.wire_buf.extend_from_slice(slice);

                self.drain_framed_messages().await?;
            }
        }

        if !saw_any_bytes {
            return Err(BulkIngestError::InvalidStream {
                detail: "Arrow IPC stream body is empty".to_owned(),
            });
        }

        if !self.wire_buf.is_empty() {
            self.drain_framed_messages().await?;
        }

        if !self.wire_buf.is_empty() {
            return Err(BulkIngestError::InvalidStream {
                detail: format!(
                    "truncated or trailing unconsumed bytes ({}) in Arrow IPC stream",
                    self.wire_buf.len()
                ),
            });
        }

        Ok(())
    }

    /// Dispatches all complete Arrow IPC frames currently available in
    /// `self.wire_buf` onto the bounded blocking decoder channel.
    ///
    /// Inspects each complete frame's wire and declared decoded lengths before
    /// sending and pre-reserves decoded batch bytes in `self.memory_pool` prior
    /// to allocation/decompression.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::PayloadTooLarge`] when wire message bytes or
    /// a decoded batch exceed their caps, [`BulkIngestError::CapacityExceeded`]
    /// when `self.memory_pool` refuses the batch reservation,
    /// [`BulkIngestError::InvalidStream`] on malformed IPC framing, or
    /// [`BulkIngestError::ShuttingDown`] when `self.cancel` fires or the
    /// blocking decoder closes its receiver.
    async fn drain_framed_messages(&mut self) -> Result<(), BulkIngestError> {
        while !self.wire_buf.is_empty() {
            let peeked = if let Some(pending) = self.pending_frame {
                if self.wire_buf.len() < pending.total_wire_len {
                    break;
                }
                self.pending_frame = None;
                if let Some(declared_decoded_bytes) = pending.uncompressed_decoded_bytes {
                    PeekedFrame::CompleteMessage {
                        wire_len: pending.total_wire_len,
                        declared_decoded_bytes,
                        kind: pending.kind,
                    }
                } else {
                    inspect_leading_frame(&self.wire_buf, self.config, self.has_seen_schema)?
                }
            } else {
                inspect_leading_frame(&self.wire_buf, self.config, self.has_seen_schema)?
            };

            match peeked {
                PeekedFrame::Incomplete => break,
                PeekedFrame::AwaitingBody(pending) => {
                    let pool_headroom = match self.memory_pool.memory_limit() {
                        MemoryLimit::Finite(limit) => {
                            limit.saturating_sub(self.memory_pool.reserved())
                        }
                        MemoryLimit::Infinite | MemoryLimit::Unknown => usize::MAX,
                    };
                    let needed = pending
                        .total_wire_len
                        .saturating_sub(self.wire_buf.len())
                        .min(pool_headroom);
                    if needed > 0 {
                        self.wire_buf.reserve(needed);
                    }
                    self.pending_frame = Some(pending);
                    break;
                }
                PeekedFrame::EndOfStream { wire_len } => {
                    let frame = self.wire_buf.split_to(wire_len).freeze();
                    let wire_reservation = self.wire_reservation.split(wire_len);
                    self.send_decode_work(DecodeFrameWork::EndOfStream {
                        frame,
                        wire_reservation,
                    })
                    .await?;
                }
                PeekedFrame::CompleteMessage {
                    wire_len,
                    declared_decoded_bytes,
                    kind,
                } => {
                    if wire_len > self.config.max_wire_message_bytes {
                        return Err(BulkIngestError::PayloadTooLarge {
                            bytes: wire_len,
                            limit: self.config.max_wire_message_bytes,
                        });
                    }

                    // Pre-reserve declared decoded bytes BEFORE Arrow allocates
                    // or decompresses the batch or dictionary.
                    let batch_reservation = match kind {
                        FrameKind::RecordBatch => {
                            let reservation = MemoryConsumer::new("bifrost-bulk-ipc-batch")
                                .register(&self.memory_pool);
                            reservation
                                .try_grow(declared_decoded_bytes)
                                .map_err(|error| BulkIngestError::CapacityExceeded {
                                    detail: format!(
                                        "bulk load batch memory limit reached: {error}"
                                    ),
                                })?;
                            Some(reservation)
                        }
                        FrameKind::DictionaryBatch => {
                            self.dict_reservation
                                .try_grow(declared_decoded_bytes)
                                .map_err(|error| BulkIngestError::CapacityExceeded {
                                    detail: format!(
                                        "bulk load dictionary memory limit reached: {error}"
                                    ),
                                })?;
                            None
                        }
                        FrameKind::Schema { .. } | FrameKind::Other => None,
                    };

                    let frame = self.wire_buf.split_to(wire_len).freeze();
                    let wire_reservation = self.wire_reservation.split(wire_len);
                    if matches!(kind, FrameKind::Schema { .. } | FrameKind::Other) {
                        self.has_seen_schema = true;
                    }
                    self.send_decode_work(DecodeFrameWork::Message {
                        frame,
                        wire_reservation,
                        batch_reservation,
                        kind,
                    })
                    .await?;
                }
            }
        }

        Ok(())
    }

    /// Sends one [`DecodeFrameWork`] item to the blocking decoder task while
    /// respecting cancellation.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::ShuttingDown`] when `self.cancel` fires or
    /// the blocking decoder has already exited.
    async fn send_decode_work(&self, work: DecodeFrameWork) -> Result<(), BulkIngestError> {
        let Some(decode_tx) = self.decode_tx.as_ref() else {
            return Err(BulkIngestError::ShuttingDown);
        };
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Err(BulkIngestError::ShuttingDown),
            sent = decode_tx.send(work) => {
                sent.map_err(|_| BulkIngestError::ShuttingDown)
            }
        }
    }
}

#[cfg(test)]
mod tests;
