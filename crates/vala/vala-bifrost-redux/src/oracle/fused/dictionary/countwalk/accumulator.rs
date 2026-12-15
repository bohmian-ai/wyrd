use super::{
    AggLaneLayout, AggLaneSlot, Arc, Array, ArrayRef, BinaryArray, BinaryViewArray,
    COMPACT_DERIVED_INLINE_MAX, CancellationToken, CompactDerivedRep, DataFusionError,
    DataFusionResult, DeferredStringExtremum, DerivedDictKeyCache, DerivedFpGroupKeys,
    DerivedFpRep, DictGroupAccumulator, DictGroupAggKind, DictHavingCountFloor, DictRegistry,
    DictTopKSpec, GroupKey, GroupKeyTable, LEN_MINMAX_EMPTY, LargeBinaryArray, LargeStringArray,
    LengthMetric, LengthSumCount, MergeSlotRemapScratch, RADIX_CANCEL_POLL_MASK,
    STRING_ARENA_SLAB_BYTES, StringArena, StringArray, StringViewArray,
};

impl DictGroupAccumulator {
    /// Builds the dense lane layout metadata for `aggs`.
    fn build_lane_layout(aggs: &[DictGroupAggKind]) -> AggLaneLayout {
        let mut agg_slots = Vec::with_capacity(aggs.len());
        let mut num_count = 0_usize;
        let mut num_ext = 0_usize;
        let mut num_len_sum = 0_usize;
        let mut num_len_minmax = 0_usize;
        let mut has_count_same_col = false;
        let mut has_byte_len_agg = false;
        let mut has_char_len_agg = false;
        for kind in aggs {
            match kind {
                DictGroupAggKind::CountStar => {
                    agg_slots.push(AggLaneSlot::Count(num_count));
                    num_count += 1;
                }
                DictGroupAggKind::CountSameCol => {
                    agg_slots.push(AggLaneSlot::Count(num_count));
                    num_count += 1;
                    has_count_same_col = true;
                }
                DictGroupAggKind::MinSameCol { .. } | DictGroupAggKind::MaxSameCol { .. } => {
                    agg_slots.push(AggLaneSlot::Extremum(num_ext));
                    num_ext += 1;
                }
                DictGroupAggKind::AvgLengthSameCol { metric }
                | DictGroupAggKind::SumLengthSameCol { metric, .. } => {
                    agg_slots.push(AggLaneSlot::LenSum(num_len_sum));
                    num_len_sum += 1;
                    match metric {
                        LengthMetric::ByteLength => has_byte_len_agg = true,
                        LengthMetric::CharLength => has_char_len_agg = true,
                    }
                }
                DictGroupAggKind::MinLengthSameCol { metric, .. }
                | DictGroupAggKind::MaxLengthSameCol { metric, .. } => {
                    agg_slots.push(AggLaneSlot::LenMinMax(num_len_minmax));
                    num_len_minmax += 1;
                    match metric {
                        LengthMetric::ByteLength => has_byte_len_agg = true,
                        LengthMetric::CharLength => has_char_len_agg = true,
                    }
                }
            }
        }
        AggLaneLayout {
            agg_slots,
            num_count,
            num_ext,
            num_len_sum,
            num_len_minmax,
            has_count_same_col,
            has_byte_len_agg,
            has_char_len_agg,
        }
    }

    /// Conservative worst-case heap byte growth when inserting up to
    /// `additional_groups` non-null groups plus one possible `NULL` group with
    /// candidate string key byte lengths `string_lengths`.
    ///
    /// Computes impending metadata capacity growth (`keys`, `hashes`,
    /// `buckets`, dense count/extremum lanes) separately from exact Next-Fit
    /// [`StringArena`] slab growth so existing arena payload bytes are never
    /// double-charged, fragmented mid-sized strings never under-admit, and
    /// multi-slab URL batches avoid `2 * payload` over-reservation.
    #[must_use]
    pub(crate) fn worst_case_growth_bytes_for_lengths(
        &self,
        additional_groups: usize,
        string_lengths: impl IntoIterator<Item = usize>,
    ) -> usize {
        let max_new = additional_groups.saturating_add(1);
        let new_len = self.len().saturating_add(max_new);
        let mut lane_growth = 0_usize;
        for lane in &self.count_lanes {
            if new_len > lane.capacity() {
                let next_cap = new_len
                    .next_power_of_two()
                    .max(lane.capacity().saturating_mul(2))
                    .max(4);
                lane_growth = lane_growth.saturating_add(
                    next_cap
                        .saturating_sub(lane.capacity())
                        .saturating_mul(size_of::<u64>()),
                );
            }
        }
        for lane in &self.extremum_lanes {
            if new_len > lane.capacity() {
                let next_cap = new_len
                    .next_power_of_two()
                    .max(lane.capacity().saturating_mul(2))
                    .max(4);
                lane_growth = lane_growth.saturating_add(
                    next_cap
                        .saturating_sub(lane.capacity())
                        .saturating_mul(size_of::<DeferredStringExtremum>()),
                );
            }
        }
        for lane in &self.len_sum_lanes {
            if new_len > lane.capacity() {
                let next_cap = new_len
                    .next_power_of_two()
                    .max(lane.capacity().saturating_mul(2))
                    .max(4);
                lane_growth = lane_growth.saturating_add(
                    next_cap
                        .saturating_sub(lane.capacity())
                        .saturating_mul(size_of::<LengthSumCount>()),
                );
            }
        }
        for lane in &self.len_minmax_lanes {
            if new_len > lane.capacity() {
                let next_cap = new_len
                    .next_power_of_two()
                    .max(lane.capacity().saturating_mul(2))
                    .max(4);
                lane_growth = lane_growth.saturating_add(
                    next_cap
                        .saturating_sub(lane.capacity())
                        .saturating_mul(size_of::<u64>()),
                );
            }
        }
        let (keys_meta_growth, arena_growth) = if let Some(ref dfp) = self.derived_fp_keys {
            (
                dfp.worst_case_growth_bytes(max_new),
                dfp.estimate_owned_arena_growth(string_lengths),
            )
        } else {
            (
                self.keys.worst_case_meta_growth_bytes(max_new),
                self.keys
                    .arena()
                    .estimate_growth_for_lengths(string_lengths),
            )
        };
        lane_growth
            .saturating_add(keys_meta_growth)
            .saturating_add(arena_growth)
    }

    /// Creates an empty accumulator for `aggs`.
    #[must_use]
    pub(crate) fn new(aggs: &[DictGroupAggKind]) -> Self {
        let layout = Self::build_lane_layout(aggs);
        Self {
            keys: GroupKeyTable::new(),
            count_lanes: (0..layout.num_count).map(|_| Vec::new()).collect(),
            extremum_lanes: (0..layout.num_ext).map(|_| Vec::new()).collect(),
            len_sum_lanes: (0..layout.num_len_sum).map(|_| Vec::new()).collect(),
            len_minmax_lanes: (0..layout.num_len_minmax).map(|_| Vec::new()).collect(),
            agg_slots: layout.agg_slots,
            registry: DictRegistry::default(),
            aggs: aggs.to_vec(),
            has_count_same_col: layout.has_count_same_col,
            has_byte_len_agg: layout.has_byte_len_agg,
            has_char_len_agg: layout.has_char_len_agg,
            owned_extremum_bytes: 0,
            derived_key_cache: None,
            derived_fp_keys: None,
            #[cfg(test)]
            char_len_evals: 0,
            #[cfg(test)]
            derived_key_interns: 0,
            #[cfg(test)]
            native_derived_flushes: 0,
            #[cfg(test)]
            dense_walk_flushes: 0,
            #[cfg(test)]
            sparse_walk_flushes: 0,
        }
    }

    /// Creates an empty accumulator pre-sized for `expected_groups` distinct
    /// groups (test helper).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_capacity(aggs: &[DictGroupAggKind], expected_groups: usize) -> Self {
        Self::with_capacity_and_arena(aggs, expected_groups, expected_groups.saturating_mul(16))
    }

    /// Creates an empty accumulator pre-sized for `expected_groups` distinct
    /// groups and `arena_bytes` of out-of-line string key payload.
    #[must_use]
    pub(crate) fn with_capacity_and_arena(
        aggs: &[DictGroupAggKind],
        expected_groups: usize,
        arena_bytes: usize,
    ) -> Self {
        let layout = Self::build_lane_layout(aggs);
        Self {
            keys: GroupKeyTable::with_capacity_and_arena(expected_groups, arena_bytes),
            count_lanes: (0..layout.num_count)
                .map(|_| Vec::with_capacity(expected_groups))
                .collect(),
            extremum_lanes: (0..layout.num_ext)
                .map(|_| Vec::with_capacity(expected_groups))
                .collect(),
            len_sum_lanes: (0..layout.num_len_sum)
                .map(|_| Vec::with_capacity(expected_groups))
                .collect(),
            len_minmax_lanes: (0..layout.num_len_minmax)
                .map(|_| Vec::with_capacity(expected_groups))
                .collect(),
            agg_slots: layout.agg_slots,
            registry: DictRegistry::default(),
            aggs: aggs.to_vec(),
            has_count_same_col: layout.has_count_same_col,
            has_byte_len_agg: layout.has_byte_len_agg,
            has_char_len_agg: layout.has_char_len_agg,
            owned_extremum_bytes: 0,
            derived_key_cache: None,
            derived_fp_keys: None,
            #[cfg(test)]
            char_len_evals: 0,
            #[cfg(test)]
            derived_key_interns: 0,
            #[cfg(test)]
            native_derived_flushes: 0,
            #[cfg(test)]
            dense_walk_flushes: 0,
            #[cfg(test)]
            sparse_walk_flushes: 0,
        }
    }

    /// Clears all accumulated groups and pinned dictionary handles while
    /// retaining bounded table, lane, and first-slab arena capacity for
    /// cache-resident reuse across radix merge partitions.
    pub(crate) fn clear_retain_capacity(&mut self) {
        self.keys.clear_retain_capacity();
        if let Some(ref mut dfp) = self.derived_fp_keys {
            dfp.clear_retain_capacity();
        }
        for lane in &mut self.count_lanes {
            lane.clear();
        }
        for lane in &mut self.extremum_lanes {
            lane.clear();
        }
        for lane in &mut self.len_sum_lanes {
            lane.clear();
        }
        for lane in &mut self.len_minmax_lanes {
            lane.clear();
        }
        self.registry.clear_retain_capacity();
        self.owned_extremum_bytes = 0;
    }

    /// Returns `true` when this accumulator stores derived `Fp128` group keys
    /// instead of standard [`GroupKeyTable`] keys.
    #[inline]
    #[must_use]
    pub(crate) fn is_derived_fp(&self) -> bool {
        self.derived_fp_keys.is_some()
    }

    /// Returns the active [`crate::oracle::vortex_engine::dict_eval::PrefixDelimPattern`]
    /// when this accumulator stores derived `Fp128` group keys.
    #[inline]
    #[must_use]
    pub(crate) fn derived_fp_pattern(
        &self,
    ) -> Option<crate::oracle::vortex_engine::dict_eval::PrefixDelimPattern> {
        self.derived_fp_keys.as_ref().map(|dfp| dfp.pattern)
    }

    /// Initializes empty derived `Fp128` key storage for `pattern` before the
    /// first radix merge partition so [`Self::reserve_for_empty_merge`]
    /// pre-sizes derived key tables on partition 0.
    pub(crate) fn init_derived_fp_pattern(
        &mut self,
        pattern: crate::oracle::vortex_engine::dict_eval::PrefixDelimPattern,
    ) {
        if self.derived_fp_keys.is_none() && self.keys.len() == 0 {
            self.derived_fp_keys = Some(DerivedFpGroupKeys::new(pattern));
        }
    }

    /// Ensures this currently empty accumulator has enough capacity for
    /// `expected_groups` distinct entries and `arena_bytes` of out-of-line
    /// string payload without mid-merge rehashing, returning `true` when the
    /// underlying table or lanes grew.
    ///
    /// When `is_derived_fp` is `true` (or [`Self::is_derived_fp`] is already
    /// set), skips standard [`GroupKeyTable`] allocation so derived-key merges
    /// do not allocate unused standard key storage.
    pub(crate) fn reserve_for_empty_merge(
        &mut self,
        expected_groups: usize,
        arena_bytes: usize,
        is_derived_fp: bool,
    ) -> bool {
        debug_assert!(self.is_empty());
        let before = self.allocated_bytes();
        if let Some(ref mut dfp) = self.derived_fp_keys {
            dfp.reserve_for_empty_merge(expected_groups, arena_bytes);
        } else if !is_derived_fp {
            self.keys
                .reserve_for_empty_merge(expected_groups, arena_bytes);
        }
        for lane in &mut self.count_lanes {
            if expected_groups > lane.capacity() {
                lane.reserve_exact(expected_groups);
            }
        }
        for lane in &mut self.extremum_lanes {
            if expected_groups > lane.capacity() {
                lane.reserve_exact(expected_groups);
            }
        }
        for lane in &mut self.len_sum_lanes {
            if expected_groups > lane.capacity() {
                lane.reserve_exact(expected_groups);
            }
        }
        for lane in &mut self.len_minmax_lanes {
            if expected_groups > lane.capacity() {
                lane.reserve_exact(expected_groups);
            }
        }
        self.allocated_bytes() > before
    }

    /// Borrows the pinned [`DictRegistry`].
    #[inline]
    #[must_use]
    pub(crate) fn registry(&self) -> &DictRegistry {
        &self.registry
    }

    /// Estimates worst-case heap byte growth of [`Self::registry`] when
    /// registering up to `additional_dicts` new dictionary slices.
    #[inline]
    #[must_use]
    pub(crate) fn registry_growth_bytes(&self, additional_dicts: usize) -> usize {
        self.registry.worst_case_growth_bytes(additional_dicts)
    }

    /// Attaches a query-scoped [`DerivedDictKeyCache`] shared across workers.
    pub(crate) fn set_derived_key_cache(&mut self, cache: Option<Arc<DerivedDictKeyCache>>) {
        self.derived_key_cache = cache;
    }

    /// Drops any attached [`DerivedDictKeyCache`] reference so cache memory
    /// reservations are released immediately once worker scanning completes.
    pub(crate) fn clear_derived_key_cache(&mut self) {
        self.derived_key_cache = None;
    }

    /// Returns the diagnostic count of hash-table intern calls performed on
    /// derived `key_expr` runs (for testing adjacent-run collapse).
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn derived_key_interns(&self) -> usize {
        self.derived_key_interns
    }

    /// Returns the diagnostic count of Pass-2 flushes executed through the
    /// native zero-copy derived-key fast path (for testing Q28 fast-path wiring).
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn native_derived_flushes(&self) -> usize {
        self.native_derived_flushes
    }

    /// Returns `(dense_flushes, sparse_flushes)` recorded during Pass-2
    /// `consume_live_codes` (for testing adaptive sparse vs dense walks).
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn walk_mode_counts(&self) -> (usize, usize) {
        (self.dense_walk_flushes, self.sparse_walk_flushes)
    }

    /// Returns the out-of-line key payload byte length for group `gid`,
    /// covering both [`Self::derived_fp_keys`] owned fallback representatives
    /// and standard [`GroupKeyTable`] out-of-line string keys.
    #[inline]
    #[must_use]
    pub(crate) fn out_of_line_key_bytes_at(&self, gid: usize) -> usize {
        if let Some(ref dfp) = self.derived_fp_keys {
            match dfp.reps[gid] {
                DerivedFpRep::Owned { len, .. } => len as usize,
                DerivedFpRep::DictCode { .. } => dfp.compact_reps[gid].exact_arena_len(),
                DerivedFpRep::Null => 0,
            }
        } else {
            self.keys.keys()[gid].out_of_line_bytes()
        }
    }

    /// Iterates per-group out-of-line key payload byte lengths across all
    /// groups in this accumulator for merge pre-admission accounting.
    #[inline]
    pub(crate) fn out_of_line_key_lengths(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.len()).map(move |g| self.out_of_line_key_bytes_at(g))
    }

    /// Returns the number of distinct groups currently stored.
    #[inline]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.derived_fp_keys
            .as_ref()
            .map_or_else(|| self.keys.len(), DerivedFpGroupKeys::len)
    }

    /// Returns `true` if no groups have been accumulated yet.
    #[inline]
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Borrows the underlying cross-file [`GroupKeyTable`].
    #[inline]
    #[must_use]
    pub(crate) fn keys(&self) -> &GroupKeyTable {
        &self.keys
    }

    /// Returns the cached 64-bit hash for `group_idx`, sourcing `fp_lo` from
    /// [`Self::derived_fp_keys`] when active or [`GroupKeyTable::hashes`]
    /// otherwise.
    #[inline]
    #[must_use]
    pub(crate) fn group_hash(&self, group_idx: usize) -> u64 {
        if let Some(ref dfp) = self.derived_fp_keys {
            dfp.fps[group_idx][0]
        } else {
            self.keys.hashes()[group_idx]
        }
    }

    /// Returns `true` if any configured aggregate tracks a deferred string
    /// extremum (`MIN` or `MAX`) requiring [`DictRegistry`] pinning.
    #[inline]
    #[must_use]
    pub(crate) fn has_extremum(&self) -> bool {
        !self.extremum_lanes.is_empty()
    }

    /// Returns `true` if any configured aggregate tracks a length-derived
    /// aggregate (`AVG`/`SUM`/`MIN`/`MAX` of `char_length`/`octet_length`).
    #[inline]
    #[must_use]
    pub(crate) const fn has_length_agg(&self) -> bool {
        self.has_byte_len_agg || self.has_char_len_agg
    }

    /// Validates that `spec.count_agg_idx` names a `COUNT(*)` or `COUNT(col)`
    /// aggregate in `self.aggs`.
    #[inline]
    #[must_use]
    pub(crate) fn supports_top_k(&self, spec: DictTopKSpec) -> bool {
        matches!(
            self.agg_slots.get(spec.count_agg_idx),
            Some(AggLaneSlot::Count(_))
        )
    }

    /// Validates that `floor.count_agg_idx` names a `COUNT(*)` or `COUNT(col)`
    /// aggregate in `self.aggs`.
    #[inline]
    #[must_use]
    pub(crate) fn supports_having_count_floor(&self, floor: DictHavingCountFloor) -> bool {
        matches!(
            self.agg_slots.get(floor.count_agg_idx),
            Some(AggLaneSlot::Count(_))
        )
    }

    /// Computes a conservative upper bound on heap bytes required by a
    /// destination [`DictGroupAccumulator`] constructed via
    /// [`Self::with_capacity_and_arena`] and populated via
    /// [`Self::merge_selected_from_cancellable_with_scratch`], returning
    /// `(estimated_total_bytes, exact_payload_bytes)`.
    ///
    /// Polls `cancel` cooperatively every 4,096 selected entries.
    ///
    /// Returns `(num_count, num_ext, num_len_sum, num_len_minmax)` lane counts
    /// for `aggs`.
    #[cfg(test)]
    fn count_agg_lanes(aggs: &[DictGroupAggKind]) -> (usize, usize, usize, usize) {
        let (mut num_count, mut num_ext, mut num_len_sum, mut num_len_minmax) = (0, 0, 0, 0);
        for kind in aggs {
            match kind {
                DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol => num_count += 1,
                DictGroupAggKind::MinSameCol { .. } | DictGroupAggKind::MaxSameCol { .. } => {
                    num_ext += 1;
                }
                DictGroupAggKind::AvgLengthSameCol { .. }
                | DictGroupAggKind::SumLengthSameCol { .. } => num_len_sum += 1,
                DictGroupAggKind::MinLengthSameCol { .. }
                | DictGroupAggKind::MaxLengthSameCol { .. } => num_len_minmax += 1,
            }
        }
        (num_count, num_ext, num_len_sum, num_len_minmax)
    }

    /// Estimates merged dictionary registry overhead across `sources`.
    #[cfg(test)]
    fn estimate_merged_registry_bytes(sources: &[Self]) -> usize {
        let total_dicts: usize = sources.iter().map(|s| s.registry.dicts().len()).sum();
        if total_dicts == 0 {
            return 0;
        }
        let total_varbinview_bytes: usize =
            sources.iter().map(|s| s.registry.varbinview_bytes()).sum();
        DictRegistry::estimate_bytes(total_dicts)
            .saturating_add(total_varbinview_bytes)
            .saturating_add(total_dicts.saturating_mul(size_of::<Option<u32>>()))
            .saturating_add(
                sources
                    .len()
                    .saturating_mul(size_of::<Option<Vec<Option<u32>>>>()),
            )
    }

    /// Returns `(derived_owned_bytes, derived_rep_bytes)` upper bounds for one
    /// derived-fingerprint group `g` in `src` when merging `selected_len` groups.
    #[cfg(test)]
    fn derived_fp_selection_bytes(
        src: &Self,
        src_dfp: &DerivedFpGroupKeys,
        g: usize,
        selected_len: usize,
    ) -> (usize, usize) {
        match src_dfp.reps[g] {
            DerivedFpRep::Owned { len, .. } => (len as usize, 0),
            DerivedFpRep::DictCode { slot, code } => {
                let rep_b = match src_dfp.compact_reps[g] {
                    CompactDerivedRep::Arena { len, .. } => len as usize,
                    CompactDerivedRep::PrefixOnly { len, .. } if selected_len >= 2 => len as usize,
                    CompactDerivedRep::Unresolved if selected_len >= 2 => src
                        .registry
                        .get(slot)
                        .byte_len(code)
                        .ok()
                        .flatten()
                        .and_then(|l| usize::try_from(l).ok())
                        .filter(|&l| l > COMPACT_DERIVED_INLINE_MAX)
                        .unwrap_or(0),
                    _ => 0,
                };
                (0, rep_b)
            }
            DerivedFpRep::Null => (0, 0),
        }
    }

    /// Estimates memory required for a fresh radix destination over `selected`,
    /// polling `cancel` periodically.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
    #[cfg(test)]
    pub(crate) fn estimate_radix_dest_bytes_cancellable(
        sources: &[Self],
        selected: &[(u32, u32)],
        aggs: &[DictGroupAggKind],
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<(usize, usize)> {
        let n = selected.len();
        if n == 0 {
            return Ok((0, 0));
        }
        let (num_count, num_ext, num_len_sum, num_len_minmax) = Self::count_agg_lanes(aggs);
        let has_extremum = num_ext > 0;
        let is_derived_fp = sources.iter().any(|s| s.derived_fp_keys.is_some());
        let table_meta = if is_derived_fp {
            DerivedFpGroupKeys::estimate_growth_peak_bytes(n)
        } else {
            GroupKeyTable::estimate_table_bytes(n)
                .saturating_add(n.saturating_mul(size_of::<GroupKey>()))
                .saturating_add(n.saturating_mul(size_of::<u64>()))
        };

        let mut stats = ReusedDestScanStats::default();
        let mut derived_owned_bytes = 0_usize;
        for (idx, &(src_u32, grp_u32)) in selected.iter().enumerate() {
            if (idx & RADIX_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let src = &sources[src_u32 as usize];
            let g = grp_u32 as usize;
            if let Some(ref src_dfp) = src.derived_fp_keys {
                let (owned_b, rep_b) = Self::derived_fp_selection_bytes(src, src_dfp, g, n);
                derived_owned_bytes = derived_owned_bytes.saturating_add(owned_b);
                stats.derived_rep_arena_bytes = stats.derived_rep_arena_bytes.saturating_add(rep_b);
            } else {
                stats.record_key_bytes(src.keys.keys()[g].out_of_line_bytes());
            }
            if has_extremum {
                for lane in &src.extremum_lanes {
                    stats.owned_ext_bytes = stats
                        .owned_ext_bytes
                        .saturating_add(lane[g].allocated_bytes());
                }
            }
        }
        let exact_payload_bytes = if is_derived_fp {
            stats.derived_rep_arena_bytes
        } else {
            stats.exact_payload_bytes()
        };
        let arena_bytes = if is_derived_fp {
            DerivedFpGroupKeys::estimate_fresh_owned_arena_peak_bytes(derived_owned_bytes)
                .saturating_add(DerivedFpGroupKeys::estimate_fresh_owned_arena_peak_bytes(
                    stats.derived_rep_arena_bytes,
                ))
        } else {
            StringArena::estimate_fresh_slab_bytes(
                stats.regular_payload_bytes,
                stats.regular_count,
                stats.max_regular_len,
                stats.oversized_bytes,
                stats.oversized_count,
            )
        };
        let lane_bytes = n
            .saturating_mul(num_count)
            .saturating_mul(size_of::<u64>())
            .saturating_add(
                n.saturating_mul(num_ext)
                    .saturating_mul(size_of::<DeferredStringExtremum>()),
            )
            .saturating_add(
                n.saturating_mul(num_len_sum)
                    .saturating_mul(size_of::<LengthSumCount>()),
            )
            .saturating_add(
                n.saturating_mul(num_len_minmax)
                    .saturating_mul(size_of::<u64>()),
            )
            .saturating_add(stats.owned_ext_bytes);
        let registry_bytes = Self::estimate_merged_registry_bytes(sources);
        let total = table_meta
            .saturating_add(arena_bytes)
            .saturating_add(lane_bytes)
            .saturating_add(registry_bytes);
        Ok((total, exact_payload_bytes))
    }
}

/// Aggregated key-payload and dictionary-participation metrics collected while
/// scanning selected `(src_idx, grp_idx)` pairs for reused-destination sizing.
#[derive(Default)]
struct ReusedDestScanStats {
    /// Total bytes of regular (`<= STRING_ARENA_SLAB_BYTES`) out-of-line keys.
    regular_payload_bytes: usize,
    /// Number of regular out-of-line keys.
    regular_count: usize,
    /// Longest regular out-of-line key byte length.
    max_regular_len: usize,
    /// Total bytes of oversized (`> STRING_ARENA_SLAB_BYTES`) out-of-line keys.
    oversized_bytes: usize,
    /// Number of oversized out-of-line keys.
    oversized_count: usize,
    /// Total heap bytes owned by fallback extremum values.
    owned_ext_bytes: usize,
    /// Number of distinct participating source dictionaries.
    participating_dicts: usize,
    /// Heap bytes owned by participating source dictionaries.
    participating_varbinview_bytes: usize,
    /// Upper-bound out-of-line derived representative arena bytes needed for
    /// `CompactDerivedRep::Arena` and cross-provenance long derived keys.
    derived_rep_arena_bytes: usize,
}

impl ReusedDestScanStats {
    /// Records one non-zero key payload length into regular vs oversized
    /// bucket totals.
    #[inline]
    fn record_key_bytes(&mut self, key_bytes: usize) {
        if key_bytes == 0 {
            return;
        }
        if key_bytes > STRING_ARENA_SLAB_BYTES {
            self.oversized_bytes = self.oversized_bytes.saturating_add(key_bytes);
            self.oversized_count = self.oversized_count.saturating_add(1);
        } else {
            self.regular_payload_bytes = self.regular_payload_bytes.saturating_add(key_bytes);
            self.regular_count = self.regular_count.saturating_add(1);
            self.max_regular_len = self.max_regular_len.max(key_bytes);
        }
    }

    /// Marks `(src_idx, dict_slot)` as participating if not already seen in
    /// the current partition.
    #[inline]
    fn record_dict_if_new(
        &mut self,
        src: &DictGroupAccumulator,
        src_idx: usize,
        dict_slot: u32,
        remap_scratch: &mut MergeSlotRemapScratch,
    ) {
        if remap_scratch.mark_seen(src_idx, dict_slot) {
            self.participating_dicts = self.participating_dicts.saturating_add(1);
            self.participating_varbinview_bytes = self
                .participating_varbinview_bytes
                .saturating_add(src.registry.get(dict_slot).owned_heap_bytes());
        }
    }

    /// Returns total out-of-line key payload bytes across regular and
    /// oversized keys.
    #[inline]
    const fn exact_payload_bytes(&self) -> usize {
        self.regular_payload_bytes
            .saturating_add(self.oversized_bytes)
    }
}

impl DictGroupAccumulator {
    /// Scans `selected` `(src_idx, grp_idx)` pairs to measure key payload
    /// distributions, owned extremum bytes, and distinct participating
    /// dictionaries while polling cooperative cancellation.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
    fn scan_reused_dest_selection(
        &self,
        sources: &[Self],
        selected: &[(u32, u32)],
        remap_scratch: &mut MergeSlotRemapScratch,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<ReusedDestScanStats> {
        let has_extremum = !self.extremum_lanes.is_empty();
        let track_dicts = !remap_scratch.is_empty();
        if track_dicts {
            remap_scratch.begin_partition();
        }
        let mut stats = ReusedDestScanStats::default();
        for (idx, &(src_u32, grp_u32)) in selected.iter().enumerate() {
            if (idx & RADIX_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let src_idx = src_u32 as usize;
            let src = &sources[src_idx];
            let g = grp_u32 as usize;
            let key_bytes = if let Some(ref src_dfp) = src.derived_fp_keys {
                match src_dfp.reps[g] {
                    DerivedFpRep::DictCode {
                        slot: dict_slot,
                        code,
                    } => {
                        if track_dicts {
                            stats.record_dict_if_new(src, src_idx, dict_slot, remap_scratch);
                        }
                        let rep_b = match src_dfp.compact_reps[g] {
                            CompactDerivedRep::Arena { len, .. } => len as usize,
                            CompactDerivedRep::PrefixOnly { len, .. } if selected.len() >= 2 => {
                                len as usize
                            }
                            CompactDerivedRep::Unresolved if selected.len() >= 2 => src
                                .registry
                                .get(dict_slot)
                                .byte_len(code)
                                .ok()
                                .flatten()
                                .and_then(|l| usize::try_from(l).ok())
                                .filter(|&l| l > COMPACT_DERIVED_INLINE_MAX)
                                .unwrap_or(0),
                            _ => 0,
                        };
                        stats.derived_rep_arena_bytes =
                            stats.derived_rep_arena_bytes.saturating_add(rep_b);
                        0
                    }
                    DerivedFpRep::Owned { len, .. } => len as usize,
                    DerivedFpRep::Null => 0,
                }
            } else {
                let key = src.keys.keys()[g];
                if track_dicts && let GroupKey::DictStr(dict_key) = key {
                    stats.record_dict_if_new(src, src_idx, dict_key.dict_slot(), remap_scratch);
                }
                key.out_of_line_bytes()
            };
            stats.record_key_bytes(key_bytes);
            if has_extremum {
                for lane in &src.extremum_lanes {
                    let ext = &lane[g];
                    stats.owned_ext_bytes =
                        stats.owned_ext_bytes.saturating_add(ext.allocated_bytes());
                    if track_dicts && let DeferredStringExtremum::DictRef { dict_slot, .. } = ext {
                        stats.record_dict_if_new(src, src_idx, *dict_slot, remap_scratch);
                    }
                }
            }
        }
        Ok(stats)
    }

    /// Estimates arena bytes required when reusing this empty accumulator for
    /// `stats`.
    #[must_use]
    fn estimate_reused_arena_bytes(
        &self,
        is_derived_fp: bool,
        stats: &ReusedDestScanStats,
    ) -> usize {
        if is_derived_fp {
            let exact_payload_bytes = stats.exact_payload_bytes();
            let rep_arena_bytes = stats.derived_rep_arena_bytes;
            self.keys
                .arena()
                .chunks_header_bytes()
                .saturating_add(self.keys.arena().slab_bytes())
                .saturating_add(self.derived_fp_keys.as_ref().map_or_else(
                    || {
                        DerivedFpGroupKeys::estimate_fresh_owned_arena_peak_bytes(
                            exact_payload_bytes,
                        )
                        .saturating_add(
                            DerivedFpGroupKeys::estimate_fresh_owned_arena_peak_bytes(
                                rep_arena_bytes,
                            ),
                        )
                    },
                    |dfp| {
                        dfp.estimate_owned_arena_growth(std::iter::once(exact_payload_bytes))
                            .saturating_add(dfp.estimate_rep_arena_growth(rep_arena_bytes))
                    },
                ))
        } else {
            let fresh_arena_bytes = StringArena::estimate_fresh_slab_bytes(
                stats.regular_payload_bytes,
                stats.regular_count,
                stats.max_regular_len,
                stats.oversized_bytes,
                stats.oversized_count,
            );
            self.keys
                .arena()
                .chunks_header_bytes()
                .saturating_add(self.keys.arena().slab_bytes().max(fresh_arena_bytes))
        }
    }

    /// Estimates key-table and dense-lane bytes required when reusing this
    /// empty accumulator for `n` selected groups.
    #[must_use]
    fn estimate_reused_table_and_lane_bytes(
        &self,
        n: usize,
        is_derived_fp: bool,
        owned_ext_bytes: usize,
    ) -> usize {
        let (table_bytes, keys_bytes, hashes_bytes) = if is_derived_fp {
            let derived_peak = self.derived_fp_keys.as_ref().map_or_else(
                || DerivedFpGroupKeys::estimate_growth_peak_bytes(n),
                |dfp| {
                    dfp.allocated_bytes()
                        .saturating_add(dfp.worst_case_growth_bytes(n))
                },
            );
            (
                derived_peak.saturating_add(self.keys.table_allocated_bytes()),
                self.keys
                    .keys_capacity()
                    .saturating_mul(size_of::<GroupKey>()),
                self.keys.hashes_capacity().saturating_mul(size_of::<u64>()),
            )
        } else {
            (
                self.keys
                    .table_allocated_bytes()
                    .max(GroupKeyTable::estimate_table_bytes(n)),
                self.keys
                    .keys_capacity()
                    .max(n)
                    .saturating_mul(size_of::<GroupKey>()),
                self.keys
                    .hashes_capacity()
                    .max(n)
                    .saturating_mul(size_of::<u64>()),
            )
        };
        let count_bytes: usize = self
            .count_lanes
            .iter()
            .map(|lane| lane.capacity().max(n).saturating_mul(size_of::<u64>()))
            .sum();
        let ext_bytes: usize = self
            .extremum_lanes
            .iter()
            .map(|lane| {
                lane.capacity()
                    .max(n)
                    .saturating_mul(size_of::<DeferredStringExtremum>())
            })
            .sum::<usize>()
            .saturating_add(owned_ext_bytes);
        let len_sum_bytes: usize = self
            .len_sum_lanes
            .iter()
            .map(|lane| {
                lane.capacity()
                    .max(n)
                    .saturating_mul(size_of::<LengthSumCount>())
            })
            .sum();
        let len_minmax_bytes: usize = self
            .len_minmax_lanes
            .iter()
            .map(|lane| lane.capacity().max(n).saturating_mul(size_of::<u64>()))
            .sum();
        table_bytes
            .saturating_add(keys_bytes)
            .saturating_add(hashes_bytes)
            .saturating_add(count_bytes)
            .saturating_add(ext_bytes)
            .saturating_add(len_sum_bytes)
            .saturating_add(len_minmax_bytes)
    }

    /// Computes an exact component-wise upper bound on total heap bytes
    /// required when reusing this currently empty accumulator for `selected`,
    /// taking `max(retained_component_bytes, needed_component_bytes)` per
    /// component (`table`, `keys`, `hashes`, `count_lanes`, `extremum_lanes`,
    /// `arena`, `registry`) plus the worker's reusable remap scratch.
    ///
    /// Sizes dictionary registry growth from only the participating
    /// `(src_idx, dict_slot)` dictionaries referenced by `selected` rather than
    /// summing all source dictionaries.
    ///
    /// Prevents under-admission when a prior leaf retained large key/lane
    /// capacities and the next leaf requires fresh arena or registry growth.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
    pub(crate) fn estimate_reused_dest_bytes_cancellable(
        &self,
        sources: &[Self],
        selected: &[(u32, u32)],
        remap_scratch: &mut MergeSlotRemapScratch,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<(usize, usize)> {
        debug_assert!(self.is_empty());
        let n = selected.len();
        if n == 0 {
            return Ok((
                self.allocated_bytes()
                    .saturating_add(remap_scratch.allocated_bytes()),
                0,
            ));
        }

        let stats = self.scan_reused_dest_selection(sources, selected, remap_scratch, cancel)?;
        let is_derived_fp =
            self.derived_fp_keys.is_some() || sources.iter().any(|s| s.derived_fp_keys.is_some());
        let exact_payload_bytes = if is_derived_fp {
            stats.derived_rep_arena_bytes
        } else {
            stats.exact_payload_bytes()
        };
        let arena_bytes = self.estimate_reused_arena_bytes(is_derived_fp, &stats);
        let table_and_lanes =
            self.estimate_reused_table_and_lane_bytes(n, is_derived_fp, stats.owned_ext_bytes);
        let needed_registry = DictRegistry::estimate_bytes(stats.participating_dicts)
            .saturating_add(stats.participating_varbinview_bytes);
        let registry_bytes = self
            .registry
            .allocated_bytes()
            .max(needed_registry)
            .saturating_add(remap_scratch.allocated_bytes());

        let total = table_and_lanes
            .saturating_add(arena_bytes)
            .saturating_add(registry_bytes);
        Ok((total, exact_payload_bytes))
    }

    /// Appends one zero-initialized group slot across all dense aggregate lanes.
    #[inline]
    pub(super) fn push_new_group(&mut self) {
        for lane in &mut self.count_lanes {
            lane.push(0);
        }
        for lane in &mut self.extremum_lanes {
            lane.push(DeferredStringExtremum::Empty);
        }
        for lane in &mut self.len_sum_lanes {
            lane.push(LengthSumCount::default());
        }
        for lane in &mut self.len_minmax_lanes {
            lane.push(LEN_MINMAX_EMPTY);
        }
    }

    /// Computes exact worst-case accumulator growth for an Arrow string/binary
    /// (or scalar) column by walking its per-row byte lengths with zero heap
    /// allocations.
    #[must_use]
    pub(crate) fn estimate_arrow_growth(&self, col: &ArrayRef) -> usize {
        fn estimate_accessor<A>(acc: &DictGroupAccumulator, arr: A) -> usize
        where
            A: arrow::array::ArrayAccessor,
            A::Item: AsRef<[u8]>,
        {
            let len = arr.len();
            acc.worst_case_growth_bytes_for_lengths(
                len,
                (0..len).map(|i| {
                    if arr.is_null(i) {
                        0
                    } else {
                        arr.value(i).as_ref().len()
                    }
                }),
            )
        }

        let any = col.as_any();
        if let Some(arr) = any.downcast_ref::<StringArray>() {
            estimate_accessor(self, arr)
        } else if let Some(arr) = any.downcast_ref::<StringViewArray>() {
            estimate_accessor(self, arr)
        } else if let Some(arr) = any.downcast_ref::<LargeStringArray>() {
            estimate_accessor(self, arr)
        } else if let Some(arr) = any.downcast_ref::<BinaryArray>() {
            estimate_accessor(self, arr)
        } else if let Some(arr) = any.downcast_ref::<BinaryViewArray>() {
            estimate_accessor(self, arr)
        } else if let Some(arr) = any.downcast_ref::<LargeBinaryArray>() {
            estimate_accessor(self, arr)
        } else {
            self.worst_case_growth_bytes_for_lengths(col.len(), std::iter::empty())
        }
    }
}
