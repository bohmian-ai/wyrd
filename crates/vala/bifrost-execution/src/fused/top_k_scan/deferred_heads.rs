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

/// Computes bytes added by growing a `Vec` from `cap` (with `len == cap`) by
/// doubling, returning `0` when spare capacity exists.
fn growth_bytes_for(len: usize, cap: usize, elem_size: usize) -> usize {
    if len == cap { cap.saturating_add(cap.max(2)).saturating_mul(elem_size) } else { 0 }
}

/// Decodes strictly ascending front-coded dictionary `codes_asc` through
/// restart blocks, charging `tracked` before allocating the output vector and
/// each copied key payload. Reverses the result when `descending` so entries
/// are ordered best-first.
///
/// # Errors
///
/// Returns [`DataFusionError`] if decoding fails, an entry is NULL, or
/// `tracked` refuses memory admission.
fn decode_ordered_dict_keys(
    dict: &crate::vortex_scan::DeferredFrontCoded,
    codes_asc: &[u32],
    descending: bool,
    (ctx, decode): (&mut ExecutionCtx, &MemoryReservation),
    (tracked, live_base): (&mut FusedReservation, usize),
) -> DataFusionResult<(Vec<(u32, SortVal)>, usize)> {
    let vec_bytes = codes_asc.len().saturating_mul(size_of::<(u32, SortVal)>());
    tracked.sync(live_base.saturating_add(vec_bytes))?;
    let (mut out, mut key_bytes) = (Vec::with_capacity(codes_asc.len()), 0_usize);
    dict.visit_codes(codes_asc, ctx, decode, |code, entry| {
        let bytes = entry.ok_or_else(|| {
            DataFusionError::Internal("sorted front-coded dictionary holds a NULL".to_owned())
        })?;
        key_bytes = key_bytes.saturating_add(bytes.len());
        tracked.sync(live_base.saturating_add(vec_bytes).saturating_add(key_bytes))?;
        out.push((code, SortVal::Bytes(bytes.to_vec())));
        Ok(())
    })?;
    if descending { out.reverse(); }
    Ok((out, key_bytes))
}

/// Proven full-domain lazy front-coded dictionary suspended in
/// [`DeferredDictHeads`] until global merge proves its entries survive.
struct DeferredDomainRecord {
    /// Whole-dictionary identity and backing slice handle.
    dict: crate::vortex_scan::DeferredFrontCoded,
    /// Physical file index containing this domain's batch.
    file_idx: u32,
    /// Constituent code segments covering every delivered row of this domain.
    segments: Vec<DomainCodeSeg>,
    /// Winning `(code, key)` entries ordered best-first (at most `fetch + skip`).
    entries: Vec<(u32, SortVal)>,
    /// Primary sort options `entries` are ordered under.
    opts: SortOptions,
    /// Arrival position within the store.
    seq: usize,
    /// Charged bytes for segments, entries, and keys (`values` charged separately).
    bytes: usize,
    /// Shared charge token for this dictionary's values array.
    values: Arc<usize>,
}

impl DeferredDomainRecord {
    /// Best key this domain can contribute.
    #[inline] fn best(&self) -> &SortVal { &self.entries[0].1 }

    /// Computes bytes charged for `segments` (capacity + code arrays + validity bitmaps).
    fn segment_bytes(segments: &[DomainCodeSeg]) -> usize {
        segments.iter().fold(segments.len().saturating_mul(size_of::<DomainCodeSeg>()), |acc, (codes, mask, _, _)| {
            let v = if matches!(mask, Mask::Values(_)) { mask.len().div_ceil(8) } else { 0 };
            acc.saturating_add(usize::try_from(codes.to_array_ref().nbytes()).unwrap_or(usize::MAX))
                .saturating_add(v)
        })
    }

    /// Computes bytes charged for `entries` (capacity + key payloads).
    fn entry_bytes(entries: &[(u32, SortVal)]) -> usize {
        entries.iter().fold(entries.len().saturating_mul(size_of::<(u32, SortVal)>()), |acc, (_, k)| acc.saturating_add(k.heap_bytes()))
    }

    /// Computes exact owned bytes of `segments` and `entries` using vector capacities.
    fn owned_bytes(segments: &Vec<DomainCodeSeg>, entries: &Vec<(u32, SortVal)>) -> usize {
        Self::segment_bytes(segments)
            .saturating_add(segments.capacity().saturating_sub(segments.len()).saturating_mul(size_of::<DomainCodeSeg>()))
            .saturating_add(Self::entry_bytes(entries))
            .saturating_add(entries.capacity().saturating_sub(entries.len()).saturating_mul(size_of::<(u32, SortVal)>()))
    }
}

impl PartialEq for DeferredDomainRecord { fn eq(&self, o: &Self) -> bool { self.cmp(o) == Ordering::Equal } }
impl Eq for DeferredDomainRecord {}
impl PartialOrd for DeferredDomainRecord { fn partial_cmp(&self, o: &Self) -> Option<Ordering> { Some(self.cmp(o)) } }
impl Ord for DeferredDomainRecord {
    fn cmp(&self, o: &Self) -> Ordering { self.best().cmp_with(o.best(), self.opts).then(self.seq.cmp(&o.seq)) }
}

/// One suspended item merged globally best-key-first in [`PendingDictHeads::drain`].
enum PendingItem {
    /// Ordinary ranked dictionary-head segment.
    Seg(DeferredDictSegment),
    /// Proven full-domain lazy dictionary.
    Domain(DeferredDomainRecord),
}

impl PendingItem {
    /// Ordering key triple `(best, opts, seq)`.
    fn key(&self) -> (&SortVal, SortOptions, usize) {
        match self {
            Self::Seg(s) => (&s.best, s.opts, s.seq),
            Self::Domain(d) => (d.best(), d.opts, d.seq),
        }
    }
}

impl PartialEq for PendingItem { fn eq(&self, o: &Self) -> bool { self.cmp(o) == Ordering::Equal } }
impl Eq for PendingItem {}
impl PartialOrd for PendingItem { fn partial_cmp(&self, o: &Self) -> Option<Ordering> { Some(self.cmp(o)) } }
impl Ord for PendingItem {
    fn cmp(&self, o: &Self) -> Ordering {
        let ((ba, oa, sa), (bb, _, sb)) = (self.key(), o.key());
        ba.cmp_with(bb, oa).then(sa.cmp(&sb))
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
    /// Suspended proven full-domain lazy dictionaries, most displaceable on top.
    domains: BinaryHeap<DeferredDomainRecord>,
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
    fn suspension_bytes(&self, column: &VortexColumn, rows: SegmentRows<'_>, resume: usize) -> usize {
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
        let window = heap_limit.max(1).saturating_mul(2 * size_of::<(u32, u32)>());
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

    /// Releases `record_bytes` and, if `token` is the last holder, `*token`.
    fn release_record(&mut self, record_bytes: usize, token: &Arc<usize>) {
        let values = if Arc::strong_count(token) == 1 { **token } else { 0 };
        self.charged = self.charged.saturating_sub(record_bytes.saturating_add(values));
    }

    /// Drops `seg`, releasing its record and (when last) dictionary values charges.
    fn release(&mut self, seg: DeferredDictSegment) {
        self.release_record(seg.bytes, &seg.values);
    }

    /// Drops `dom`, releasing its record and (when last) dictionary values charges.
    fn release_domain(&mut self, dom: DeferredDomainRecord) {
        self.release_record(dom.bytes, &dom.values);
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
        while self
            .domains
            .peek()
            .is_some_and(|d| d.best().cmp_with(worst, d.opts) != Ordering::Less)
        {
            if let Some(dom) = self.domains.pop() {
                #[cfg(test)] FULL_DOMAIN_SKIPPED_DOMAINS.fetch_add(1, AtomicOrdering::Relaxed);
                self.release_domain(dom);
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
    /// `heads`' segments and domains best key last, filled when global drain starts.
    sorted: Vec<PendingItem>,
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
        if store.heads.segments.is_empty() && store.heads.domains.is_empty() {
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
            let count = store.heads.segments.len().saturating_add(store.heads.domains.len());
            self.dir.reserve_list(&mut store.sorted, count)?;
            store.sorted.clear();
            store.sorted.extend(std::mem::take(&mut store.heads.segments).into_iter().map(PendingItem::Seg));
            store.sorted.extend(std::mem::take(&mut store.heads.domains).into_iter().map(PendingItem::Domain));
            store.sorted.sort_unstable();
            store.sorted.reverse();
            heads.extend(store.sorted.pop().map(|item| Reverse((item, idx))));
        }
        let mut heads = BinaryHeap::from(heads);
        while let Some(Reverse((item, idx))) = heads.pop() {
            let store = &mut self.stores[idx];
            let resumed = match item {
                PendingItem::Seg(seg) => {
                    let r = ingestor.resume_deferred_dict_heads(&seg, 0);
                    store.heads.release(seg);
                    r
                }
                PendingItem::Domain(dom) => {
                    let r = ingestor.resume_full_domain(&dom, 0);
                    store.heads.release_domain(dom);
                    r
                }
            };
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
        let fill = open_slots.saturating_mul(size_of::<SortVal>().saturating_add(best.heap_bytes()));
        let reserve = self.deferred.reserve_bytes(resume.saturating_add(fill));
        self.tracked.sync(live.saturating_add(added).saturating_add(reserve))?;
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
            deferred.segments.reserve_exact(capacity - deferred.segments.len());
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
        deferred.backing = deferred.segments.capacity() * size_of::<DeferredDictSegment>()
            + deferred.domains.capacity() * size_of::<DeferredDomainRecord>();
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
        let count = self.deferred.segments.len().saturating_add(self.deferred.domains.len());
        self.tracked.sync(self.live_heap_bytes(extra_scratch_bytes.saturating_add(count.saturating_mul(size_of::<PendingItem>()))))?;
        let mut items = Vec::with_capacity(count);
        items.extend(std::mem::take(&mut self.deferred.segments).into_iter().map(PendingItem::Seg));
        items.extend(std::mem::take(&mut self.deferred.domains).into_iter().map(PendingItem::Domain));
        items.sort_unstable();
        let mut drained = Ok(());
        for item in items {
            match item {
                PendingItem::Seg(seg) => {
                    if drained.is_ok() { drained = self.resume_deferred_dict_heads(&seg, extra_scratch_bytes); }
                    self.deferred.release(seg);
                }
                PendingItem::Domain(dom) => {
                    if drained.is_ok() { drained = self.resume_full_domain(&dom, extra_scratch_bytes); }
                    self.deferred.release_domain(dom);
                }
            }
        }
        self.deferred.charged = 0;
        self.deferred.backing = 0;
        self.deferred.last_values = None;
        self.deferred.arrivals = 0;
        self.deferred.resume_reserve = 0;
        drained
    }

    /// Resumes one suspended proven full-domain dictionary against the current
    /// heap, skipping it with zero code visits if the full heap already beats
    /// its best key; otherwise counting multiplicity once across all constituent
    /// segments with cancellation polling and expanding winners best-first.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, out-of-range code, or
    /// memory reservation failure.
    fn resume_full_domain(
        &mut self,
        dom: &DeferredDomainRecord,
        extra_scratch_bytes: usize,
    ) -> DataFusionResult<()> {
        check_cancelled(self.cancel)?;
        if self.full_heap_worst_primary().is_some_and(|w| dom.best().cmp_with(w, dom.opts) != Ordering::Less) {
            #[cfg(test)] FULL_DOMAIN_SKIPPED_DOMAINS.fetch_add(1, AtomicOrdering::Relaxed);
            return Ok(());
        }
        let mut heads = Vec::new();
        let heads_bytes = dom.entries.len().saturating_mul(size_of::<(u32, u32)>());
        let mut extra = extra_scratch_bytes.saturating_add(heads_bytes);
        self.tracked.sync(self.live_heap_bytes(extra))?;
        heads.reserve_exact(dom.entries.len());
        if dom.opts.descending { heads.extend(dom.entries.iter().rev().map(|&(c, _)| (c, 0))); }
        else { heads.extend(dom.entries.iter().map(|&(c, _)| (c, 0))); }
        let table_len = head_table_len(&heads);
        extra = extra.saturating_add(table_len.saturating_mul(size_of::<u32>()));
        self.tracked.sync(self.live_heap_bytes(extra))?;
        let mut table = Vec::new();
        push_head_table(&heads, &mut table);
        #[cfg(test)] FULL_DOMAIN_COUNTED_DOMAINS.fetch_add(1, AtomicOrdering::Relaxed);
        for (codes, mask, offset, len) in &dom.segments {
            check_cancelled(self.cancel)?;
            count_dict_heads((codes, mask, *offset, *len), (None, dom.dict.len()), None, (self.ctx, self.cancel), &mut heads, &table, (|_| false, |_| false))?;
            #[cfg(test)] FULL_DOMAIN_COUNT_VISITS.fetch_add(*len, AtomicOrdering::Relaxed);
        }
        let dummy = DecodedSegment { len: 0, columns: Vec::new() };
        let rows = SegmentRows { seg: &dummy, row_indices: None, file_idx: dom.file_idx, selected: None, extra_scratch_bytes: extra };
        for step in 0..heads.len() {
            let (code, count) = heads[if dom.opts.descending { heads.len() - 1 - step } else { step }];
            if count > 0 && !self.admit_key_copies(rows, (u64::from(code), &dom.entries[step].1), count as usize)? {
                break;
            }
        }
        Ok(())
    }

    /// Suspends one proven full-domain lazy dictionary in `self.deferred`
    /// after charging its segments, entries, values, and backing growth.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `self.tracked`
    /// refuses the reservation; `self.deferred` is then unchanged.
    fn suspend_full_domain(
        &mut self,
        dom: (crate::vortex_scan::DeferredFrontCoded, u32, Vec<DomainCodeSeg>, Vec<(u32, SortVal)>, usize),
        extra_scratch_bytes: usize,
    ) -> DataFusionResult<()> {
        let (dict, file_idx, segments, entries, values_bytes) = dom;
        let record_bytes = DeferredDomainRecord::owned_bytes(&segments, &entries);
        let cap = self.deferred.domains.capacity();
        let growth = growth_bytes_for(self.deferred.domains.len(), cap, size_of::<DeferredDomainRecord>());
        let live = self.live_heap_bytes(extra_scratch_bytes);
        self.tracked.sync(live.saturating_add(record_bytes).saturating_add(values_bytes).saturating_add(growth))?;
        let d = &mut *self.deferred;
        if growth > 0 { d.domains.reserve_exact(cap.max(2)); }
        let seq = d.arrivals;
        d.arrivals += 1;
        d.charged = d.charged.saturating_add(record_bytes).saturating_add(values_bytes);
        d.domains.push(DeferredDomainRecord {
            dict, file_idx, segments, entries, opts: self.spec.sort_options[0],
            seq, bytes: record_bytes, values: Arc::new(values_bytes),
        });
        d.backing = d.segments.capacity().saturating_mul(size_of::<DeferredDictSegment>())
            .saturating_add(d.domains.capacity().saturating_mul(size_of::<DeferredDomainRecord>()));
        Ok(())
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
}
