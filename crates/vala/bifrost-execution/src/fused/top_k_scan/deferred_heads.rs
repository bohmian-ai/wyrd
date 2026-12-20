/// How [`Phase1SegmentIngestor::ingest_dict_heads`] ingests one
/// dictionary-key segment.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DictHeadsPass {
    /// Row loop over decoded codes.
    Rows,
    /// Entry-level heads, counted now.
    Entries,
    /// Entry-level heads, suspended after ranking when any entry or NULL
    /// still competes, so no code is read until the segment is resumed.
    Suspend,
}

/// Outcome of [`Phase1SegmentIngestor::ingest_dict_head_entries`].
enum EntryHeads {
    /// The segment's competing rows are all admitted (or none compete).
    Complete,
    /// The head window cannot prove it holds the segment's first
    /// `heap_limit` rows; the row fallback must cover the rest.
    Fallback,
    /// Ranked but not counted: the segment's best competing key (`NULL` when
    /// a NULL row may rank first or no entry competes).
    Suspended(SortVal),
}

/// One key-only dictionary-head segment suspended after ranking: the
/// retained key column, the lifted row-filter selection, and its best ranked
/// key. No code of it has been read.
///
/// Records order by `best` under `opts`, ties by arrival, so the store's
/// max-heap keeps the most displaceable record on top and a drain resumes
/// equal keys in arrival order.
struct DeferredDictSegment {
    /// One-column projection holding the segment's dictionary key column.
    key: DecodedSegment,
    /// Copied row-filter verdicts (`None` selects every row).
    selected: Option<Vec<bool>>,
    /// Physical file index of the segment.
    file_idx: u32,
    /// Best key the segment's ranked entries (or NULLs) can contribute.
    best: SortVal,
    /// Primary sort options `best` is ranked under.
    opts: SortOptions,
    /// Arrival position within the store.
    seq: usize,
    /// Bytes charged for this record alone, `best` included; its dictionary
    /// values and the store's backing allocation are charged apart.
    bytes: usize,
    /// Charge token of the record's dictionary values array, holding its
    /// bytes: shared by every record retaining the array, released with the
    /// last one.
    values: Arc<usize>,
}

impl PartialEq for DeferredDictSegment {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for DeferredDictSegment {}

impl PartialOrd for DeferredDictSegment {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DeferredDictSegment {
    fn cmp(&self, other: &Self) -> Ordering {
        self.best
            .cmp_with(&other.best, self.opts)
            .then(self.seq.cmp(&other.seq))
    }
}

/// Worker-local store of suspended key-only dictionary-head segments.
///
/// Ranking reads no code, so a segment whose entries still compete is
/// suspended instead of counted, however many are suspended: retention is
/// governed by pool admission alone. A suspension the pool refuses drains
/// the store and counts the segment directly. Draining resumes the suspended
/// segments best key first against the then-current heap: once winners fill
/// it, every later segment is displaced and dropped without ranking or
/// reading a code. Whenever the heap's boundary improves, suspended segments
/// it displaces are pruned the same way before the next suspension. Every
/// resumed segment runs the exact entry-level ingestion (row fallback
/// included), so the result never depends on the order segments arrived.
///
/// Invariant: [`Self::charged_bytes`] covers every retained record, each
/// distinct dictionary values array until its last retaining record drops,
/// and the backing allocation (both allocations while it is replaced) until
/// it drops; the owning worker adds it to each reservation sync, and it
/// returns to `0` when the store drains.
#[derive(Default)]
struct DeferredDictHeads {
    /// Suspended segments, most displaceable on top.
    segments: BinaryHeap<DeferredDictSegment>,
    /// Address and charge token of the most recently suspended values array,
    /// so consecutive segments of one dictionary share one charge in O(1).
    last_values: Option<(usize, Weak<usize>)>,
    /// Segments suspended since the store was last drained.
    arrivals: usize,
    /// Largest scratch (and estimated heap fill) resuming a retained record
    /// may take: checked, not held, at each suspension so its admission
    /// covers the later drain.
    resume_reserve: usize,
    /// Bytes retained by records and their distinct dictionary values.
    charged: usize,
    /// Bytes of the `segments` allocation, kept charged while a drain
    /// iterates it.
    backing: usize,
}

impl DeferredDictHeads {
    /// Bytes this store currently retains.
    const fn charged_bytes(&self) -> usize {
        self.charged.saturating_add(self.backing)
    }

    /// Bytes retaining dictionary key `column` of `rows` would add: the
    /// record, the backing replacement, the dictionary values unless the
    /// previous suspension already retains the same values array, and the
    /// drain's resume scratch ([`Self::reserve_bytes`] of `resume`).
    fn suspension_bytes(
        &self,
        column: &VortexColumn,
        rows: SegmentRows<'_>,
        resume: usize,
    ) -> usize {
        let (record, values) = Self::record_bytes(column, rows);
        record
            .saturating_add(self.growth_bytes())
            .saturating_add(self.values_charge(column, values))
            .saturating_add(self.reserve_bytes(resume))
    }

    /// Scratch the drain may take resuming any retained record once a record
    /// needing `resume` bytes joins them.
    fn reserve_bytes(&self, resume: usize) -> usize {
        self.resume_reserve.max(resume)
    }

    /// Upper bound of the scratch resuming a record of `rows` takes: the
    /// doubled head window of `heap_limit`, and one id per row plus a slot
    /// table of up to `table_bound` entries.
    fn resume_bytes(rows: SegmentRows<'_>, heap_limit: usize, table_bound: usize) -> usize {
        let window = heap_limit
            .max(1)
            .saturating_mul(2 * size_of::<(u32, u32)>());
        let ids = rows.seg.len.saturating_add(table_bound);
        window.saturating_add(ids.saturating_mul(size_of::<u32>()))
    }

    /// Capacity the backing allocation is replaced with when the next record
    /// is suspended, or `None` while it has spare capacity.
    fn grown_capacity(&self) -> Option<usize> {
        let capacity = self.segments.capacity();
        (self.segments.len() == capacity).then(|| capacity.saturating_add(capacity.max(2)))
    }

    /// Bytes the next suspension's backing replacement adds on top of the
    /// charged backing: the whole new allocation, live beside the old one
    /// while the records move; `0` while it has spare capacity.
    fn growth_bytes(&self) -> usize {
        self.grown_capacity()
            .map_or(0, |c| c.saturating_mul(size_of::<DeferredDictSegment>()))
    }

    /// Charge token already covering `column`'s dictionary values array, when
    /// the previous suspension retains the same array.
    fn shared_values(&self, column: &VortexColumn) -> Option<Arc<usize>> {
        let VortexColumn::Dict { values, .. } = column else {
            return None;
        };
        // ponytail: only the previous suspension's array is recognised, so a
        // non-consecutive repeat is charged again (over-, never under-charged);
        // key tokens by address if interleaved dictionaries appear.
        let (addr, token) = self.last_values.as_ref()?;
        (*addr == values.addr()).then(|| token.upgrade()).flatten()
    }

    /// Returns `values_bytes` unless the previous suspension retains
    /// `column`'s dictionary values array, which is then charged already.
    fn values_charge(&self, column: &VortexColumn, values_bytes: usize) -> usize {
        match column {
            VortexColumn::Dict { .. } if self.shared_values(column).is_none() => values_bytes,
            _ => 0,
        }
    }

    /// Drops `seg`, releasing its record charge and, when it is the last
    /// record retaining them, its dictionary values' charge.
    fn release(&mut self, seg: DeferredDictSegment) {
        let values = if Arc::strong_count(&seg.values) == 1 {
            *seg.values
        } else {
            0
        };
        self.charged = self
            .charged
            .saturating_sub(seg.bytes.saturating_add(values));
    }

    /// Drops, without ranking or reading a code, every suspended segment
    /// whose best key cannot strictly beat full heap boundary `worst`.
    fn prune(&mut self, worst: Option<&SortVal>) {
        let Some(worst) = worst else {
            return;
        };
        while self
            .segments
            .peek()
            .is_some_and(|s| s.best.cmp_with(worst, s.opts) != Ordering::Less)
        {
            if let Some(seg) = self.segments.pop() {
                self.release(seg);
            }
        }
    }

    /// Bytes a suspended record of dictionary key `column` of `rows` owns
    /// (the column, code, validity, remap, and copied selection buffers, and
    /// its values charge token), and the bytes of its dictionary values
    /// array.
    fn record_bytes(column: &VortexColumn, rows: SegmentRows<'_>) -> (usize, usize) {
        let VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            compacted,
            ..
        } = column
        else {
            return (0, 0);
        };
        let nbytes = |a: &VortexArrayRef| usize::try_from(a.nbytes()).unwrap_or(usize::MAX);
        let validity = match codes_validity {
            Mask::Values(v) => v.bit_buffer().len().div_ceil(8),
            Mask::AllTrue(_) | Mask::AllFalse(_) => 0,
        };
        let remap = compacted.as_ref().map_or(0, |c| {
            (c.remap.len() * size_of::<u32>()).saturating_add(nbytes(&c.unique_values))
        });
        let record = size_of::<VortexColumn>()
            .saturating_add(size_of::<[usize; 3]>())
            .saturating_add(nbytes(&codes.to_array_ref()))
            .saturating_add(validity)
            .saturating_add(remap)
            .saturating_add(rows.selected.map_or(0, <[bool]>::len));
        (record, nbytes(values))
    }
}

/// One finished worker's [`DeferredDictHeads`] and the reservation holding
/// exactly its [`DeferredDictHeads::charged_bytes`], handed to
/// [`PendingDictHeads`] instead of being drained worker-locally.
struct PendingStore {
    /// The worker's suspended segments, most displaceable on top.
    heads: DeferredDictHeads,
    /// `heads`' segments best key last, filled when the global drain starts;
    /// it reuses the store's backing allocation, already charged.
    sorted: Vec<DeferredDictSegment>,
    /// Reservation holding `heads`' charge.
    res: FusedReservation,
}

impl PendingStore {
    /// Moves `heads`' charge out of worker reservation `tracked` with no
    /// release between owners.
    ///
    /// # Panics
    ///
    /// Panics if `tracked` holds fewer bytes than `heads` charges.
    fn split_from(heads: DeferredDictHeads, tracked: &mut FusedReservation) -> Self {
        let res = tracked.split(heads.charged_bytes());
        Self {
            heads,
            sorted: Vec::new(),
            res,
        }
    }

    /// Settles the reservation to the store's remaining charge.
    ///
    /// # Errors
    ///
    /// Never in practice: the charge only shrinks; a pool error is forwarded.
    fn settle(&mut self) -> DataFusionResult<()> {
        self.res.sync_exact(self.heads.charged_bytes())
    }
}

/// Suspended dictionary-head segments of every finished Phase 1 worker,
/// awaiting one global drain.
///
/// Each worker's store joins once its heap has merged into the global heap,
/// and every held store is pruned against the global boundary first, so a
/// segment another worker's winners displace is dropped without a code read.
/// [`Self::drain`] then resumes segments best key first across all workers
/// against the global heap.
///
/// Invariant: each [`PendingStore::res`] holds its store's charge and `dir`
/// the directory backing; dropping releases both.
struct PendingDictHeads {
    /// Non-empty finished-worker stores.
    stores: Vec<PendingStore>,
    /// Reservation holding the `stores` backing allocation.
    dir: FusedReservation,
}

impl PendingDictHeads {
    /// Creates an empty directory charged against `pool`.
    fn new(pool: &Arc<dyn MemoryPool>) -> Self {
        Self {
            stores: Vec::new(),
            dir: FusedReservation::new("VortexTopKScanExec[deferred_heads]", pool),
        }
    }

    /// Prunes `store` against full global heap boundary `worst` in O(1) over
    /// the held directory, then holds `store` unless pruning emptied it.
    /// Cross-store displacement happens once during [`Self::drain`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the directory cannot
    /// grow; `store` is then dropped with its charge.
    fn push(&mut self, mut store: PendingStore, worst: Option<&SortVal>) -> DataFusionResult<()> {
        if worst.is_some() {
            store.heads.prune(worst);
            store.settle()?;
        }
        if store.heads.segments.is_empty() {
            return Ok(());
        }
        self.dir.reserve_list(&mut self.stores, 1)?;
        self.stores.push(store);
        Ok(())
    }

    /// True when no worker left a suspended segment.
    const fn is_empty(&self) -> bool {
        self.stores.is_empty()
    }

    /// Resumes every held segment through `ingestor` (bound to the global
    /// heap) best key first across all stores, releasing each segment's
    /// charge once it is resumed or displaced.
    ///
    /// A k-way merge holds one head segment per store in a min-heap charged
    /// on the directory, so selection costs O(segments log stores); equal
    /// heads resume in store order.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the directory
    /// cannot admit the merge heap; otherwise the same as
    /// [`Phase1SegmentIngestor::drain_deferred_dict_heads`]. The remaining
    /// charges release as `self` drops.
    fn drain(mut self, ingestor: &mut Phase1SegmentIngestor<'_>) -> DataFusionResult<()> {
        let mut heads = Vec::new();
        self.dir.reserve_list(&mut heads, self.stores.len())?;
        for (idx, store) in self.stores.iter_mut().enumerate() {
            let mut sorted = std::mem::take(&mut store.heads.segments).into_sorted_vec();
            sorted.reverse();
            store.sorted = sorted;
            heads.extend(store.sorted.pop().map(|seg| Reverse((seg, idx))));
        }
        let mut heads = BinaryHeap::from(heads);
        while let Some(Reverse((seg, idx))) = heads.pop() {
            let store = &mut self.stores[idx];
            let resumed = ingestor.resume_deferred_dict_heads(&seg, 0);
            store.heads.release(seg);
            resumed?;
            store.settle()?;
            heads.extend(store.sorted.pop().map(|next| Reverse((next, idx))));
        }
        Ok(())
    }
}

impl Phase1SegmentIngestor<'_> {
    /// Returns the best key ranked head window `heads` (sorted by id) can
    /// contribute: `NULL` when no entry competes or a NULL row may rank
    /// first (`may_null`), else the first (or, descending, last) entry. The
    /// entry's bytes are charged on top of `rows`' live scratch before they
    /// are copied.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the reservation
    /// cannot grow for the copied key.
    fn best_dict_head(
        &mut self,
        rows: SegmentRows<'_>,
        heads: &[(u32, u32)],
        dict_bytes: &RetiringProbeDict,
        (sorted, may_null): (bool, bool),
    ) -> DataFusionResult<SortVal> {
        let opts = self.spec.sort_options[0];
        let bytes = |h: &&(u32, u32)| dict_bytes.values.bytes_at(h.0 as usize);
        let best = match (sorted, opts.descending) {
            _ if opts.nulls_first && may_null => None,
            (true, false) => heads.first(),
            (true, true) => heads.last(),
            (false, false) => heads.iter().min_by_key(bytes),
            (false, true) => heads.iter().max_by_key(bytes),
        };
        let Some(key) = best.map(|h| bytes(&h)) else {
            return Ok(SortVal::Null);
        };
        let live = self.live_heap_bytes(rows.extra_scratch_bytes);
        self.tracked.sync(live.saturating_add(key.len()))?;
        Ok(SortVal::Bytes(key.to_vec()))
    }

    /// Retains dictionary key `column` of `rows`, ranked to `best`, in the
    /// worker's [`DeferredDictHeads`]: its record, its dictionary values
    /// unless the previous suspension retains them, and any backing
    /// replacement (old and new allocations together) are charged with
    /// `best` before the record is stored. The drain's resume scratch
    /// ([`DeferredDictHeads::reserve_bytes`] of `resume`, plus filling the
    /// heap's open slots with keys as long as `best`) must fit beside them,
    /// so a pool that admits the suspension admits its drain.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the reservation
    /// cannot grow; the store is then unchanged.
    fn suspend_dict_heads(
        &mut self,
        rows: SegmentRows<'_>,
        column: &VortexColumn,
        (best, resume): (SortVal, usize),
    ) -> DataFusionResult<()> {
        let VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            compacted,
            offset,
            len,
        } = column
        else {
            return Ok(());
        };
        let (record, values_bytes) = DeferredDictHeads::record_bytes(column, rows);
        let record = record.saturating_add(best.heap_bytes());
        let shared = self.deferred.shared_values(column);
        let values_charge = if shared.is_some() { 0 } else { values_bytes };
        let added = record
            .saturating_add(values_charge)
            .saturating_add(self.deferred.growth_bytes());
        let live = self.live_heap_bytes(rows.extra_scratch_bytes);
        let open_slots = self.spec.heap_limit().saturating_sub(self.heap.len());
        let fill =
            open_slots.saturating_mul(size_of::<SortVal>().saturating_add(best.heap_bytes()));
        let reserve = self.deferred.reserve_bytes(resume.saturating_add(fill));
        self.tracked
            .sync(live.saturating_add(added).saturating_add(reserve))?;
        let key = VortexColumn::Dict {
            codes: codes.clone(),
            codes_validity: codes_validity.clone(),
            values: values.clone(),
            compacted: compacted.clone(),
            offset: *offset,
            len: *len,
        };
        let token = shared.unwrap_or_else(|| Arc::new(values_bytes));
        let deferred = &mut *self.deferred;
        if let Some(capacity) = deferred.grown_capacity() {
            deferred
                .segments
                .reserve_exact(capacity - deferred.segments.len());
        }
        deferred.last_values = Some((values.addr(), Arc::downgrade(&token)));
        deferred.segments.push(DeferredDictSegment {
            key: DecodedSegment {
                len: rows.seg.len,
                columns: vec![key],
            },
            selected: rows.selected.map(<[bool]>::to_vec),
            file_idx: rows.file_idx,
            best,
            opts: self.spec.sort_options[0],
            seq: deferred.arrivals,
            bytes: record,
            values: token,
        });
        deferred.charged = deferred
            .charged
            .saturating_add(record)
            .saturating_add(values_charge);
        deferred.backing = deferred.segments.capacity() * size_of::<DeferredDictSegment>();
        deferred.arrivals += 1;
        deferred.resume_reserve = reserve;
        Ok(())
    }

    /// Prunes every suspended segment the full heap's current boundary
    /// displaces ([`DeferredDictHeads::prune`]).
    fn prune_deferred_dict_heads(&mut self) {
        let worst = (self.heap.len() >= self.spec.heap_limit())
            .then(|| self.heap.peek())
            .flatten()
            .map(|w| &w.keys[0]);
        self.deferred.prune(worst);
    }

    /// Resumes every suspended segment, best key first, through the exact
    /// entry-level ingestion against the current heap, then empties the
    /// store. Once the heap's boundary displaces a segment, it and every
    /// later one drop without ranking or reading a code.
    /// `extra_scratch_bytes` is the caller's live scratch kept charged
    /// meanwhile. Each record's charge is released once it is resumed or
    /// dropped, a shared dictionary values array's once its last retaining
    /// record is, and the backing allocation's once it drops.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] on cancellation, decode or reservation
    /// failure, or [`DataFusionError::Internal`] if a suspended segment no
    /// longer takes the dictionary-head path.
    fn drain_deferred_dict_heads(&mut self, extra_scratch_bytes: usize) -> DataFusionResult<()> {
        let pending = std::mem::take(&mut self.deferred.segments).into_sorted_vec();
        let mut drained = Ok(());
        for seg in pending {
            if drained.is_ok() {
                drained = self.resume_deferred_dict_heads(&seg, extra_scratch_bytes);
            }
            self.deferred.release(seg);
        }
        self.deferred.charged = 0;
        self.deferred.backing = 0;
        self.deferred.last_values = None;
        self.deferred.arrivals = 0;
        self.deferred.resume_reserve = 0;
        drained
    }

    /// Resumes suspended segment `seg` for [`Self::drain_deferred_dict_heads`]
    /// unless the full heap's boundary already displaces its best key.
    ///
    /// # Errors
    ///
    /// Same as [`Self::drain_deferred_dict_heads`].
    fn resume_deferred_dict_heads(
        &mut self,
        seg: &DeferredDictSegment,
        extra_scratch_bytes: usize,
    ) -> DataFusionResult<()> {
        check_cancelled(self.cancel)?;
        if self
            .full_heap_worst_primary()
            .is_some_and(|w| seg.best.cmp_with(w, seg.opts) != Ordering::Less)
        {
            return Ok(());
        }
        let rows = SegmentRows {
            seg: &seg.key,
            row_indices: None,
            file_idx: seg.file_idx,
            selected: seg.selected.as_deref(),
            extra_scratch_bytes,
        };
        let resumed = self.ingest_dict_key(rows, &seg.key.columns[0], false);
        self.resolver.retire_span();
        if resumed? {
            Ok(())
        } else {
            Err(DataFusionError::Internal(
                "suspended dictionary-head segment left the dictionary path".to_owned(),
            ))
        }
    }
}

/// Per-execution test counters of dictionary-head work, shared by every
/// worker of one [`VortexTopKScanExec`] so concurrent executions never mix.
#[cfg(test)]
#[derive(Default)]
struct DictHeadWork {
    /// Entry-level ranking passes (a resumed segment ranks again).
    entry_segments: AtomicUsize,
    /// Dictionary entries in the domains of those passes.
    domain_entries: AtomicUsize,
    /// Head entries whose multiplicity was counted.
    counted_entries: AtomicUsize,
    /// Codes read to count head multiplicities.
    code_visits: AtomicUsize,
    /// Entry-level passes that fell back to rows.
    row_fallbacks: AtomicUsize,
    /// Codes decoded by those row fallbacks.
    fallback_visits: AtomicUsize,
    /// Snapshot of the most recently completed whole-dictionary execution,
    /// replaced atomically as a single unit so repeated plan executions never
    /// mix cumulative counts with single-execution summaries.
    whole_snapshot: std::sync::Mutex<WholeDictWorkSnapshot>,
}

/// Snapshot of execution-local whole-dictionary head work counters.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct WholeDictWorkSnapshot {
    /// Whether whole-dictionary heads admitted and ran.
    admitted: bool,
    /// Total proven dictionary slices discovered.
    slices_total: usize,
    /// Dictionary entries ranked.
    entries_ranked: usize,
    /// Row codes visited during ranking.
    ranking_code_visits: usize,
    /// Distinct winning `part_id`s selected.
    selected_parts: usize,
    /// Parts actually tallied.
    tallied_parts: usize,
    /// Row codes visited during tally.
    tally_code_visits: usize,
    /// Tallied part visits outside the selected set.
    unselected_part_visits: usize,
    /// Duplicate part claims during parallel tally.
    duplicate_part_claims: usize,
    /// Output rows materialized after applying `OFFSET` and `LIMIT`.
    emitted_rows: usize,
}

#[cfg(test)]
impl DictHeadWork {
    /// Adds `n` to `counter`.
    fn add(counter: &AtomicUsize, n: usize) {
        counter.fetch_add(n, AtomicOrdering::Relaxed);
    }

    /// Returns `[entry_segments, domain_entries, counted_entries,
    /// code_visits, row_fallbacks, fallback_visits]`.
    fn snapshot(&self) -> [usize; 6] {
        [
            &self.entry_segments,
            &self.domain_entries,
            &self.counted_entries,
            &self.code_visits,
            &self.row_fallbacks,
            &self.fallback_visits,
        ]
        .map(|c| c.load(AtomicOrdering::Relaxed))
    }

    /// Atomically publishes the complete snapshot from one whole-dictionary
    /// execution.
    fn publish_whole_snapshot(&self, snapshot: WholeDictWorkSnapshot) {
        *self
            .whole_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
    }

    /// Returns the execution-local whole-dictionary head work snapshot.
    fn whole_snapshot(&self) -> WholeDictWorkSnapshot {
        *self
            .whole_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
