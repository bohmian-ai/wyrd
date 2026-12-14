//! Exact typed owner sizing and descending admitted-payload least-loaded
//! partition scheduling for grouped `COUNT(DISTINCT)` merges.

use super::{
    ArenaStr, CancelOnDropGuard, CancellationToken, DataFusionError, DataFusionResult,
    DictDedupScratch, DistinctDedupScratch, DistinctExecutionMetrics, DistinctTopKSpec, MemoryPool,
    MergeGroupKey, MergePhaseGrant, MergeQueue, OwnerRegionShare, TrackedReservation,
    acquire_distinct_merge_grant, collect_worker_results_prefer_root_cause,
    estimate_flat_tag_table_bytes, schedule_vec,
};

/// One populated partition annotated with its exact admitted payload bytes,
/// active layout sizes, and simultaneous working-set requirement.
pub(super) struct SizedPartitionWork<W> {
    /// Total admitted payload bytes retained by this partition's chunks.
    pub(super) admitted_payload_bytes: usize,
    /// Total distinct pairs across all distinct columns in this partition.
    pub(super) pairs: usize,
    /// Total rider rows in this partition.
    pub(super) rows: usize,
    /// Per-layout (`[i32, i64, u64, ArenaStr]`) maximum pair count in this partition.
    pub(super) layout_sizes: [usize; 4],
    /// Maximum simultaneous working-set bytes required to fold this partition.
    pub(super) simultaneous_bytes: usize,
    /// Partition work payload transferred to its assigned owner.
    pub(super) work: W,
}

/// Ordered partition assignment and exact local sizing for one merge owner.
pub(super) struct OwnerAssignment<W> {
    /// Partitions assigned to this owner in descending admitted payload order.
    pub(super) partitions: Vec<W>,
    /// Element-wise maximum pair count per layout across THIS owner's partitions.
    pub(super) layout_sizes: [usize; 4],
    /// Maximum simultaneous working-set requirement across THIS owner's partitions.
    pub(super) max_simultaneous_bytes: usize,
    /// Total admitted payload bytes assigned to this owner.
    pub(super) total_payload_bytes: usize,
    /// Total partition rows/pairs assigned to this owner.
    pub(super) total_rows: usize,
}

impl<W> OwnerAssignment<W> {
    /// Creates an empty owner assignment with zero load and zero layout sizes.
    fn empty() -> Self {
        Self {
            partitions: Vec::new(),
            layout_sizes: [0; 4],
            max_simultaneous_bytes: 0,
            total_payload_bytes: 0,
            total_rows: 0,
        }
    }
}

/// Final admitted grant and per-owner working-set budgets derived from
/// [`OwnerAssignment`]s.
pub(super) struct ScheduledMergePlan {
    /// Phase reservation shared across all active owners.
    pub(super) grant: Arc<MergePhaseGrant>,
    /// Per-owner working-set region share (after subtracting Top-K heap reserve).
    pub(super) owner_shares: Vec<OwnerRegionShare>,
    /// Per-owner initial Top-K heap entry capacity.
    pub(super) owner_heap_caps: Vec<usize>,
}

use std::sync::Arc;

/// Estimates the exact accumulator-side bytes paired with one owner-region leaf
/// holding `n` distinct entries of key width `key_size`.
#[inline]
fn leaf_acc_bytes(n: usize, key_size: usize) -> usize {
    if n == 0 {
        return 0;
    }
    let vec_cap = n.next_power_of_two().max(4);
    estimate_flat_tag_table_bytes(n)
        .saturating_add(vec_cap.saturating_mul(key_size))
        .saturating_add(vec_cap.saturating_mul(size_of::<u64>()))
        .saturating_add(vec_cap.saturating_mul(size_of::<u64>()))
}

/// Computes each active physical layout's (`[i32, i64, u64, ArenaStr]`)
/// independent pair-scratch and leaf working-set requirement in bytes for
/// grouped key `K`.
#[must_use]
pub(super) fn typed_pair_lane_requirements<K: MergeGroupKey>(sizes: [usize; 4]) -> [usize; 4] {
    let key_size = size_of::<K>();
    [
        if sizes[0] > 0 {
            DistinctDedupScratch::<K, i32>::estimate_capacity_bytes(sizes[0])
                .saturating_add(leaf_acc_bytes(sizes[0], key_size))
        } else {
            0
        },
        if sizes[1] > 0 {
            DistinctDedupScratch::<K, i64>::estimate_capacity_bytes(sizes[1])
                .saturating_add(leaf_acc_bytes(sizes[1], key_size))
        } else {
            0
        },
        if sizes[2] > 0 {
            DistinctDedupScratch::<K, u64>::estimate_capacity_bytes(sizes[2])
                .saturating_add(leaf_acc_bytes(sizes[2], key_size))
        } else {
            0
        },
        if sizes[3] > 0 {
            DistinctDedupScratch::<K, ArenaStr>::estimate_capacity_bytes(sizes[3])
                .saturating_add(leaf_acc_bytes(sizes[3], key_size))
        } else {
            0
        },
    ]
}

/// Computes each active physical layout's (`[i32, i64, u64, ArenaStr]`)
/// independent pair-scratch and leaf working-set requirement in bytes for
/// dictionary-keyed merges.
#[must_use]
pub(super) fn dict_pair_lane_requirements(sizes: [usize; 4]) -> [usize; 4] {
    let key_size = size_of::<super::DictCodeRef>();
    [
        if sizes[0] > 0 {
            DictDedupScratch::<i32>::estimate_capacity_bytes(sizes[0])
                .saturating_add(leaf_acc_bytes(sizes[0], key_size))
        } else {
            0
        },
        if sizes[1] > 0 {
            DictDedupScratch::<i64>::estimate_capacity_bytes(sizes[1])
                .saturating_add(leaf_acc_bytes(sizes[1], key_size))
        } else {
            0
        },
        if sizes[2] > 0 {
            DictDedupScratch::<u64>::estimate_capacity_bytes(sizes[2])
                .saturating_add(leaf_acc_bytes(sizes[2], key_size))
        } else {
            0
        },
        if sizes[3] > 0 {
            DictDedupScratch::<ArenaStr>::estimate_capacity_bytes(sizes[3])
                .saturating_add(leaf_acc_bytes(sizes[3], key_size))
        } else {
            0
        },
    ]
}

/// Distributes `total_bytes` across active physical lanes proportionally to
/// their individual requirements `lane_reqs` while preserving each active
/// lane's 1-entry minimum floor `min_floors` when affordable so bounded
/// refinement continues cleanly under memory pressure.
#[must_use]
pub(super) fn allocate_lane_budgets(
    lane_reqs: [usize; 4],
    min_floors: [usize; 4],
    total_bytes: usize,
) -> [usize; 4] {
    let total_req = lane_reqs.into_iter().fold(0_usize, usize::saturating_add);
    if total_req == 0 || total_bytes == 0 {
        return [0; 4];
    }
    if total_bytes >= total_req {
        let surplus = total_bytes.saturating_sub(total_req);
        if surplus == 0 {
            return lane_reqs;
        }
        let denom = u128::try_from(total_req).unwrap_or(1).max(1);
        let sur = u128::try_from(surplus).unwrap_or(0);
        let mut out = [0_usize; 4];
        let mut assigned = 0_usize;
        let mut largest_idx = 0_usize;
        for i in 0..4 {
            if lane_reqs[i] > lane_reqs[largest_idx] {
                largest_idx = i;
            }
            if lane_reqs[i] > 0 {
                let extra =
                    usize::try_from(u128::try_from(lane_reqs[i]).unwrap_or(0) * sur / denom)
                        .unwrap_or(0);
                out[i] = lane_reqs[i].saturating_add(extra);
                assigned = assigned.saturating_add(out[i]);
            }
        }
        let rem = total_bytes.saturating_sub(assigned);
        out[largest_idx] = out[largest_idx].saturating_add(rem);
        return out;
    }
    let floor_sum = min_floors.into_iter().fold(0_usize, usize::saturating_add);
    if total_bytes < floor_sum {
        let denom = u128::try_from(total_req).unwrap_or(1).max(1);
        let budget = u128::try_from(total_bytes).unwrap_or(0);
        return lane_reqs.map(|req| {
            if req == 0 {
                0
            } else {
                usize::try_from(u128::try_from(req).unwrap_or(0) * budget / denom).unwrap_or(0)
            }
        });
    }
    let remaining = total_bytes.saturating_sub(floor_sum);
    let extras = [
        lane_reqs[0].saturating_sub(min_floors[0]),
        lane_reqs[1].saturating_sub(min_floors[1]),
        lane_reqs[2].saturating_sub(min_floors[2]),
        lane_reqs[3].saturating_sub(min_floors[3]),
    ];
    let extra_sum = extras.into_iter().fold(0_usize, usize::saturating_add);
    if extra_sum == 0 {
        return min_floors;
    }
    let denom = u128::try_from(extra_sum).unwrap_or(1);
    let rem = u128::try_from(remaining).unwrap_or(0);
    [0, 1, 2, 3].map(|i| {
        if lane_reqs[i] == 0 {
            0
        } else {
            let share =
                usize::try_from(u128::try_from(extras[i]).unwrap_or(0) * rem / denom).unwrap_or(0);
            min_floors[i].saturating_add(share)
        }
    })
}

/// Calculates the exact active-layout pair-scratch working-set requirement for
/// grouped key `K` using [`DistinctDedupScratch::estimate_capacity_bytes`],
/// summing each active physical value layout independently and adding string
/// payload once.
#[must_use]
pub(crate) fn estimate_typed_pair_region_bytes<K: MergeGroupKey>(
    sizes: [usize; 4],
    payload_largest: usize,
) -> usize {
    let lanes = typed_pair_lane_requirements::<K>(sizes);
    let total = lanes.into_iter().fold(0_usize, usize::saturating_add);
    let string_payload = if sizes[3] > 0 { payload_largest } else { 0 };
    total.saturating_add(string_payload)
}

/// Calculates the exact active-layout pair-scratch working-set requirement for
/// dictionary-keyed merges using [`DictDedupScratch::estimate_capacity_bytes`],
/// summing each active physical value layout independently and adding string
/// payload once.
#[must_use]
pub(crate) fn estimate_dict_pair_region_bytes(sizes: [usize; 4], payload_largest: usize) -> usize {
    let lanes = dict_pair_lane_requirements(sizes);
    let total = lanes.into_iter().fold(0_usize, usize::saturating_add);
    let string_payload = if sizes[3] > 0 { payload_largest } else { 0 };
    total.saturating_add(string_payload)
}

/// Sorts partitions in descending admitted payload order and assigns each
/// partition to the currently least-loaded eligible owner (breaking ties by
/// stable owner index `0..width`).
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving the owner
/// assignment directories fails.
pub(super) fn assign_partitions_descending<W>(
    mut sized_parts: Vec<SizedPartitionWork<W>>,
    cpu_budget: usize,
    charge: &mut TrackedReservation,
    metrics: Option<&DistinctExecutionMetrics>,
) -> DataFusionResult<Vec<OwnerAssignment<W>>> {
    if sized_parts.is_empty() {
        return Ok(Vec::new());
    }
    sized_parts.sort_unstable_by(|a, b| {
        b.admitted_payload_bytes
            .cmp(&a.admitted_payload_bytes)
            .then_with(|| b.pairs.cmp(&a.pairs))
            .then_with(|| b.rows.cmp(&a.rows))
    });
    let width = cpu_budget.min(sized_parts.len()).max(1);
    let mut owners: Vec<OwnerAssignment<W>> = schedule_vec(charge, width)?;
    for _ in 0..width {
        owners.push(OwnerAssignment::empty());
    }
    for part in sized_parts {
        // `min_by_key` picks the first minimum, breaking ties by stable owner index.
        let owner_idx = owners
            .iter()
            .enumerate()
            .min_by_key(|(_, o)| o.total_payload_bytes)
            .map_or(0, |(idx, _)| idx);
        let owner = &mut owners[owner_idx];
        charge.reserve_list(&mut owner.partitions, 1)?;
        let part_rows = part.pairs.saturating_add(part.rows);
        if let Some(m) = metrics {
            m.record_owner_assignment(part_rows, part.admitted_payload_bytes);
        }
        owner.total_payload_bytes = owner
            .total_payload_bytes
            .saturating_add(part.admitted_payload_bytes);
        owner.total_rows = owner.total_rows.saturating_add(part_rows);
        for (dst, src) in owner.layout_sizes.iter_mut().zip(part.layout_sizes) {
            *dst = (*dst).max(src);
        }
        owner.max_simultaneous_bytes = owner.max_simultaneous_bytes.max(part.simultaneous_bytes);
        owner.partitions.push(part.work);
    }
    Ok(owners)
}

/// Reserves the exact sum of simultaneous per-owner requirements across
/// `owners` and derives each owner's proportional [`OwnerRegionShare`] and
/// Top-K heap capacity without over-sizing every owner for the global worst
/// partition.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if pool admission fails.
pub(super) fn acquire_scheduled_merge_plan<W>(
    pool: &Arc<dyn MemoryPool>,
    owners: &[OwnerAssignment<W>],
    retained_payload: usize,
    heap: Option<(DistinctTopKSpec, usize)>,
) -> DataFusionResult<ScheduledMergePlan> {
    let width = owners.len().max(1);
    let any_strings = owners.iter().any(|o| o.layout_sizes[3] > 0);
    let string_retained = if any_strings { retained_payload } else { 0 };
    let mut owner_reqs: Vec<(usize, usize, usize)> = Vec::with_capacity(width);
    let mut total_requested = 0usize;
    for owner in owners {
        let string_floor = if owner.layout_sizes[3] > 0 {
            retained_payload.saturating_mul(2)
        } else {
            0
        };
        let working = owner
            .max_simultaneous_bytes
            .max(1)
            .saturating_mul(2)
            .saturating_add(string_floor);
        let (entries, entry_bytes) = heap.map_or((0, 1), |(tk, bytes)| {
            (
                tk.keep_count().min(owner.total_rows.max(1)),
                bytes.saturating_mul(2),
            )
        });
        let req = working
            .saturating_add(entries.saturating_mul(entry_bytes))
            .saturating_add(7)
            & !7;
        owner_reqs.push((req, entries, entry_bytes));
        total_requested = total_requested.saturating_add(req);
    }
    if owners.is_empty() {
        owner_reqs.push((8, 0, 1));
        total_requested = 8;
    }

    let grant = acquire_distinct_merge_grant(
        pool,
        "FusedDistinct::grouped_merge_grant",
        width,
        Some(total_requested.saturating_add(string_retained)),
    )?;
    let admitted = grant.admitted_bytes();
    let mut owner_shares = Vec::with_capacity(owner_reqs.len());
    let mut owner_heap_caps = Vec::with_capacity(owner_reqs.len());
    for &(req, entries, entry_bytes) in &owner_reqs {
        let budget = if admitted >= total_requested {
            req
        } else if total_requested > 0 {
            let scaled = (u128::try_from(req).unwrap_or(0) * u128::try_from(admitted).unwrap_or(0))
                / u128::try_from(total_requested).unwrap_or(1);
            usize::try_from(scaled).unwrap_or(admitted)
        } else {
            admitted / width
        };
        let working_floor = req.saturating_sub(entries.saturating_mul(entry_bytes));
        let heap_cap =
            entries.min(budget.saturating_sub(working_floor.min(budget / 2)) / entry_bytes.max(1));
        let share_bytes = budget.saturating_sub(heap_cap.saturating_mul(entry_bytes));
        owner_shares.push(OwnerRegionShare::with_budget(share_bytes, width));
        owner_heap_caps.push(heap_cap);
    }

    Ok(ScheduledMergePlan {
        grant: Arc::new(grant),
        owner_shares,
        owner_heap_caps,
    })
}

/// Runs each owner's pre-assigned [`OwnerAssignment`] in parallel (or inline
/// when `owners.len() <= 1`), propagating cancellation and preferring the root
/// cause error over sibling cancellation errors.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, admission failure, panic, or
/// any worker error.
pub(super) fn run_assigned_merge_workers_sync<W, Out, WorkerFn>(
    owners: Vec<OwnerAssignment<W>>,
    owner_shares: Vec<OwnerRegionShare>,
    owner_heap_caps: Vec<usize>,
    cancel: Option<&CancellationToken>,
    task_label: &'static str,
    memory_pool: &Arc<dyn MemoryPool>,
    worker_fn: WorkerFn,
) -> DataFusionResult<MergeQueue<Out>>
where
    W: Send,
    Out: Send,
    WorkerFn: Fn(OwnerAssignment<W>, OwnerRegionShare, usize, CancellationToken) -> DataFusionResult<Out>
        + Sync,
{
    if !owners.is_empty() && cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let width = owners.len();
    let mut outputs = MergeQueue::new(memory_pool, width)?;
    if width == 0 {
        return Ok(outputs);
    }
    let child_cancel = match cancel {
        Some(parent) => parent.child_token(),
        None => CancellationToken::new(),
    };
    let _cancel_on_drop = CancelOnDropGuard(child_cancel.clone());

    if width == 1 {
        let owner = owners.into_iter().next().expect("width == 1");
        let share = owner_shares[0];
        let heap_cap = owner_heap_caps[0];
        outputs.push(worker_fn(owner, share, heap_cap, child_cancel)?)?;
        return Ok(outputs);
    }

    let mut handle_charge = TrackedReservation::new("FusedDistinct::worker_handles", memory_pool);
    std::thread::scope(|s| {
        let mut handles = schedule_vec(&mut handle_charge, width)?;
        for ((owner, share), heap_cap) in owners.into_iter().zip(owner_shares).zip(owner_heap_caps)
        {
            let cancel_c = child_cancel.clone();
            let worker_fn_ref = &worker_fn;
            handles.push(s.spawn(move || {
                let res = worker_fn_ref(owner, share, heap_cap, cancel_c.clone());
                if res.is_err() {
                    cancel_c.cancel();
                }
                res
            }));
        }
        let mut results = Vec::with_capacity(width);
        collect_worker_results_prefer_root_cause(
            handles.into_iter().map(|h| {
                h.join().map_err(|_| {
                    child_cancel.cancel();
                    DataFusionError::Execution(format!("{task_label} worker panicked"))
                })?
            }),
            |out| results.push(out),
        )?;
        for out in results {
            outputs.push(out)?;
        }
        Ok::<(), DataFusionError>(())
    })?;
    Ok(outputs)
}
