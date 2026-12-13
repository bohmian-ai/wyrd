use super::{
    Arc, ByteArena, DENSE_INT_GROUP_LIMIT, DataFusionError, DataFusionResult, DataType,
    DictWorkerGroupTable, FlatTagTable, FusedGroupKey, GlobalDictStream, IngestBudget,
    IngestReservationPool, Int64GroupKey, MemoryPool, MergeGroupKey, PartitionPlan, PayloadStats,
    RiderChunk, RiderColSpec, RiderKind, RiderState, TileColumn, TileValidity, TrackedReservation,
    TypedDictDistinctStream, TypedDistinctStream, flat_tag_table_next_growth_peak, table_hash,
    vec_growth_bytes_for,
};

/// Column-major typed rider accumulator storage inside [`WorkerGroupTable`],
/// eliminating per-row [`RiderState`] enum dispatch on `COUNT(*)`, `COUNT(col)`,
/// `SUM`, `AVG`, `MIN`, and `MAX` rider folding.
pub(super) enum WorkerRiderCol {
    /// Dense `COUNT(*)` / `COUNT(col)` accumulator per group slot.
    Count(Vec<i64>),
    /// Dense signed 64-bit `SUM` accumulator per group slot.
    SumI64 {
        /// Running wrapping sums.
        sums: Vec<i64>,
        /// Per-slot non-null presence flags.
        has_val: Vec<bool>,
    },
    /// Dense unsigned 64-bit `SUM` accumulator per group slot.
    SumU64 {
        /// Running wrapping sums.
        sums: Vec<u64>,
        /// Per-slot non-null presence flags.
        has_val: Vec<bool>,
    },
    /// Dense floating-point `SUM` accumulator per group slot.
    SumF64 {
        /// Running sums.
        sums: Vec<f64>,
        /// Per-slot non-null presence flags.
        has_val: Vec<bool>,
    },
    /// Dense `AVG` accumulator storing `(sum: f64, count: u64)` per group slot.
    Avg {
        /// Running sums cast to `f64`.
        sums: Vec<f64>,
        /// Non-null value counts.
        counts: Vec<u64>,
    },
    /// Dense signed 64-bit `MIN` accumulator per group slot.
    MinI64 {
        /// Minimum observed values.
        vals: Vec<i64>,
        /// Per-slot non-null presence flags.
        has_val: Vec<bool>,
    },
    /// Dense signed 64-bit `MAX` accumulator per group slot.
    MaxI64 {
        /// Maximum observed values.
        vals: Vec<i64>,
        /// Per-slot non-null presence flags.
        has_val: Vec<bool>,
    },
    /// Dense unsigned 64-bit `MIN` accumulator per group slot.
    MinU64 {
        /// Minimum observed values.
        vals: Vec<u64>,
        /// Per-slot non-null presence flags.
        has_val: Vec<bool>,
    },
    /// Dense unsigned 64-bit `MAX` accumulator per group slot.
    MaxU64 {
        /// Maximum observed values.
        vals: Vec<u64>,
        /// Per-slot non-null presence flags.
        has_val: Vec<bool>,
    },
    /// Dense floating-point `MIN` accumulator per group slot.
    MinF64 {
        /// Minimum observed values.
        vals: Vec<f64>,
        /// Per-slot non-null presence flags.
        has_val: Vec<bool>,
    },
    /// Dense floating-point `MAX` accumulator per group slot.
    MaxF64 {
        /// Maximum observed values.
        vals: Vec<f64>,
        /// Per-slot non-null presence flags.
        has_val: Vec<bool>,
    },
}

impl WorkerRiderCol {
    /// Creates an empty columnar rider accumulator matching `kind`.
    #[must_use]
    pub(super) fn for_kind(kind: &RiderKind) -> Self {
        match kind {
            RiderKind::CountStar | RiderKind::Count { .. } => Self::Count(Vec::new()),
            RiderKind::Sum { output_type, .. } => match output_type {
                DataType::UInt64 => Self::SumU64 {
                    sums: Vec::new(),
                    has_val: Vec::new(),
                },
                DataType::Float64 => Self::SumF64 {
                    sums: Vec::new(),
                    has_val: Vec::new(),
                },
                _ => Self::SumI64 {
                    sums: Vec::new(),
                    has_val: Vec::new(),
                },
            },
            RiderKind::Avg { .. } => Self::Avg {
                sums: Vec::new(),
                counts: Vec::new(),
            },
            RiderKind::Min { data_type } => match data_type {
                DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                    Self::MinU64 {
                        vals: Vec::new(),
                        has_val: Vec::new(),
                    }
                }
                DataType::Float32 | DataType::Float64 => Self::MinF64 {
                    vals: Vec::new(),
                    has_val: Vec::new(),
                },
                _ => Self::MinI64 {
                    vals: Vec::new(),
                    has_val: Vec::new(),
                },
            },
            RiderKind::Max { data_type } => match data_type {
                DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                    Self::MaxU64 {
                        vals: Vec::new(),
                        has_val: Vec::new(),
                    }
                }
                DataType::Float32 | DataType::Float64 => Self::MaxF64 {
                    vals: Vec::new(),
                    has_val: Vec::new(),
                },
                _ => Self::MaxI64 {
                    vals: Vec::new(),
                    has_val: Vec::new(),
                },
            },
        }
    }

    /// Computes additional heap bytes required to append one new group slot.
    #[inline]
    #[must_use]
    pub(super) fn growth_bytes_for_one(&self) -> usize {
        match self {
            Self::Count(v) => vec_growth_bytes_for(v, 1),
            Self::SumI64 { sums, has_val } => {
                vec_growth_bytes_for(sums, 1).saturating_add(vec_growth_bytes_for(has_val, 1))
            }
            Self::SumU64 { sums, has_val } => {
                vec_growth_bytes_for(sums, 1).saturating_add(vec_growth_bytes_for(has_val, 1))
            }
            Self::SumF64 { sums, has_val } => {
                vec_growth_bytes_for(sums, 1).saturating_add(vec_growth_bytes_for(has_val, 1))
            }
            Self::Avg { sums, counts } => {
                vec_growth_bytes_for(sums, 1).saturating_add(vec_growth_bytes_for(counts, 1))
            }
            Self::MinI64 { vals, has_val } | Self::MaxI64 { vals, has_val } => {
                vec_growth_bytes_for(vals, 1).saturating_add(vec_growth_bytes_for(has_val, 1))
            }
            Self::MinU64 { vals, has_val } | Self::MaxU64 { vals, has_val } => {
                vec_growth_bytes_for(vals, 1).saturating_add(vec_growth_bytes_for(has_val, 1))
            }
            Self::MinF64 { vals, has_val } | Self::MaxF64 { vals, has_val } => {
                vec_growth_bytes_for(vals, 1).saturating_add(vec_growth_bytes_for(has_val, 1))
            }
        }
    }

    /// Appends one zero-initialized group slot.
    #[inline]
    pub(super) fn push_empty(&mut self) {
        match self {
            Self::Count(v) => v.push(0),
            Self::SumI64 { sums, has_val } => {
                sums.push(0);
                has_val.push(false);
            }
            Self::SumU64 { sums, has_val } => {
                sums.push(0);
                has_val.push(false);
            }
            Self::SumF64 { sums, has_val } => {
                sums.push(0.0);
                has_val.push(false);
            }
            Self::Avg { sums, counts } => {
                sums.push(0.0);
                counts.push(0);
            }
            Self::MinI64 { vals, has_val } => {
                vals.push(i64::MAX);
                has_val.push(false);
            }
            Self::MaxI64 { vals, has_val } => {
                vals.push(i64::MIN);
                has_val.push(false);
            }
            Self::MinU64 { vals, has_val } => {
                vals.push(u64::MAX);
                has_val.push(false);
            }
            Self::MaxU64 { vals, has_val } => {
                vals.push(0);
                has_val.push(false);
            }
            Self::MinF64 { vals, has_val } => {
                vals.push(f64::INFINITY);
                has_val.push(false);
            }
            Self::MaxF64 { vals, has_val } => {
                vals.push(f64::NEG_INFINITY);
                has_val.push(false);
            }
        }
    }

    /// Returns total heap bytes retained by this columnar rider vector.
    #[inline]
    #[must_use]
    pub(super) fn allocated_bytes(&self) -> usize {
        match self {
            Self::Count(v) => v.capacity().saturating_mul(size_of::<i64>()),
            Self::SumI64 { sums, has_val } => sums
                .capacity()
                .saturating_mul(size_of::<i64>())
                .saturating_add(has_val.capacity()),
            Self::SumU64 { sums, has_val } => sums
                .capacity()
                .saturating_mul(size_of::<u64>())
                .saturating_add(has_val.capacity()),
            Self::SumF64 { sums, has_val } => sums
                .capacity()
                .saturating_mul(size_of::<f64>())
                .saturating_add(has_val.capacity()),
            Self::Avg { sums, counts } => sums
                .capacity()
                .saturating_mul(size_of::<f64>())
                .saturating_add(counts.capacity().saturating_mul(size_of::<u64>())),
            Self::MinI64 { vals, has_val } | Self::MaxI64 { vals, has_val } => vals
                .capacity()
                .saturating_mul(size_of::<i64>())
                .saturating_add(has_val.capacity()),
            Self::MinU64 { vals, has_val } | Self::MaxU64 { vals, has_val } => vals
                .capacity()
                .saturating_mul(size_of::<u64>())
                .saturating_add(has_val.capacity()),
            Self::MinF64 { vals, has_val } | Self::MaxF64 { vals, has_val } => vals
                .capacity()
                .saturating_mul(size_of::<f64>())
                .saturating_add(has_val.capacity()),
        }
    }

    /// Materializes slot `slot` into a [`RiderState`] for partition handoff.
    #[inline]
    #[must_use]
    pub(super) fn to_rider_state(&self, slot: usize) -> RiderState {
        match self {
            Self::Count(v) => RiderState::Count(v[slot]),
            Self::SumI64 { sums, has_val } => RiderState::SumI64 {
                sum: sums[slot],
                has_value: has_val[slot],
            },
            Self::SumU64 { sums, has_val } => RiderState::SumU64 {
                sum: sums[slot],
                has_value: has_val[slot],
            },
            Self::SumF64 { sums, has_val } => RiderState::SumF64 {
                sum: sums[slot],
                has_value: has_val[slot],
            },
            Self::Avg { sums, counts } => RiderState::Avg {
                sum: sums[slot],
                count: counts[slot],
            },
            Self::MinI64 { vals, has_val } => RiderState::MinI64 {
                value: vals[slot],
                has_value: has_val[slot],
            },
            Self::MaxI64 { vals, has_val } => RiderState::MaxI64 {
                value: vals[slot],
                has_value: has_val[slot],
            },
            Self::MinU64 { vals, has_val } => RiderState::MinU64 {
                value: vals[slot],
                has_value: has_val[slot],
            },
            Self::MaxU64 { vals, has_val } => RiderState::MaxU64 {
                value: vals[slot],
                has_value: has_val[slot],
            },
            Self::MinF64 { vals, has_val } => RiderState::MinF64 {
                value: vals[slot],
                has_value: has_val[slot],
            },
            Self::MaxF64 { vals, has_val } => RiderState::MaxF64 {
                value: vals[slot],
                has_value: has_val[slot],
            },
        }
    }

    /// Merges one partial [`RiderState`] into slot `slot`.
    pub(super) fn merge_from_state(&mut self, slot: usize, src: &RiderState) {
        let mut st = self.to_rider_state(slot);
        st.merge_from(src);
        match (self, st) {
            (Self::Count(v), RiderState::Count(c)) => v[slot] = c,
            (Self::SumI64 { sums, has_val }, RiderState::SumI64 { sum, has_value }) => {
                sums[slot] = sum;
                has_val[slot] = has_value;
            }
            (Self::SumU64 { sums, has_val }, RiderState::SumU64 { sum, has_value }) => {
                sums[slot] = sum;
                has_val[slot] = has_value;
            }
            (Self::SumF64 { sums, has_val }, RiderState::SumF64 { sum, has_value }) => {
                sums[slot] = sum;
                has_val[slot] = has_value;
            }
            (Self::Avg { sums, counts }, RiderState::Avg { sum, count }) => {
                sums[slot] = sum;
                counts[slot] = count;
            }
            (Self::MinI64 { vals, has_val }, RiderState::MinI64 { value, has_value })
            | (Self::MaxI64 { vals, has_val }, RiderState::MaxI64 { value, has_value }) => {
                vals[slot] = value;
                has_val[slot] = has_value;
            }
            (Self::MinU64 { vals, has_val }, RiderState::MinU64 { value, has_value })
            | (Self::MaxU64 { vals, has_val }, RiderState::MaxU64 { value, has_value }) => {
                vals[slot] = value;
                has_val[slot] = has_value;
            }
            (Self::MinF64 { vals, has_val }, RiderState::MinF64 { value, has_value })
            | (Self::MaxF64 { vals, has_val }, RiderState::MaxF64 { value, has_value }) => {
                vals[slot] = value;
                has_val[slot] = has_value;
            }
            _ => {}
        }
    }

    /// Folds an entire `num_rows` tile for one rider column directly into
    /// dense group slots `slots[..num_rows]` without per-row [`RiderKind`] or
    /// [`RiderState`] enum dispatch.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if a rider column is missing or
    /// mismatched, or [`DataFusionError::Execution`] for unsupported input types.
    pub(super) fn fold_tile(
        &mut self,
        rider_spec: &RiderColSpec,
        cols: &[Option<TileColumn<'_>>],
        slots: &[usize],
        num_rows: usize,
    ) -> DataFusionResult<()> {
        let slots = &slots[..num_rows];
        let get_col = |label: &str| -> DataFusionResult<&TileColumn<'_>> {
            let col_idx = rider_spec.col_idx.ok_or_else(|| {
                DataFusionError::Internal(format!("{label} rider missing col_idx"))
            })?;
            cols.get(col_idx).and_then(Option::as_ref).ok_or_else(|| {
                DataFusionError::Internal(format!(
                    "missing rider column {col_idx} in fused distinct tile"
                ))
            })
        };
        match (&rider_spec.kind, self) {
            (RiderKind::CountStar, Self::Count(counts)) => {
                for &slot in slots {
                    counts[slot] = counts[slot].wrapping_add(1);
                }
            }
            (RiderKind::Count { .. }, Self::Count(counts)) => {
                let col = get_col("COUNT(col)")?;
                match col {
                    TileColumn::I8(t) if matches!(t.validity, TileValidity::AllValid) => {
                        for &slot in slots {
                            counts[slot] = counts[slot].wrapping_add(1);
                        }
                    }
                    TileColumn::I16(t) if matches!(t.validity, TileValidity::AllValid) => {
                        for &slot in slots {
                            counts[slot] = counts[slot].wrapping_add(1);
                        }
                    }
                    TileColumn::I32(t) if matches!(t.validity, TileValidity::AllValid) => {
                        for &slot in slots {
                            counts[slot] = counts[slot].wrapping_add(1);
                        }
                    }
                    TileColumn::I64(t) if matches!(t.validity, TileValidity::AllValid) => {
                        for &slot in slots {
                            counts[slot] = counts[slot].wrapping_add(1);
                        }
                    }
                    TileColumn::U8(t) if matches!(t.validity, TileValidity::AllValid) => {
                        for &slot in slots {
                            counts[slot] = counts[slot].wrapping_add(1);
                        }
                    }
                    TileColumn::U16(t) if matches!(t.validity, TileValidity::AllValid) => {
                        for &slot in slots {
                            counts[slot] = counts[slot].wrapping_add(1);
                        }
                    }
                    TileColumn::U32(t) if matches!(t.validity, TileValidity::AllValid) => {
                        for &slot in slots {
                            counts[slot] = counts[slot].wrapping_add(1);
                        }
                    }
                    TileColumn::U64(t) if matches!(t.validity, TileValidity::AllValid) => {
                        for &slot in slots {
                            counts[slot] = counts[slot].wrapping_add(1);
                        }
                    }
                    _ => {
                        for (r, &slot) in slots.iter().enumerate() {
                            if !col.is_null(r) {
                                counts[slot] = counts[slot].wrapping_add(1);
                            }
                        }
                    }
                }
            }
            (RiderKind::Sum { .. }, Self::SumI64 { sums, has_val }) => {
                let col = get_col("SUM(col)")?;
                if let Some(vals) = col.as_contiguous_i64_slice(num_rows) {
                    for (&slot, &v) in slots.iter().zip(vals) {
                        sums[slot] = sums[slot].wrapping_add(v);
                        has_val[slot] = true;
                    }
                } else if let Some(vals) = col.as_contiguous_i32_slice(num_rows) {
                    for (&slot, &v) in slots.iter().zip(vals) {
                        sums[slot] = sums[slot].wrapping_add(i64::from(v));
                        has_val[slot] = true;
                    }
                } else {
                    for (r, &slot) in slots.iter().enumerate() {
                        if let Some(v) = col.extract_i64(r)? {
                            sums[slot] = sums[slot].wrapping_add(v);
                            has_val[slot] = true;
                        }
                    }
                }
            }
            (RiderKind::Sum { .. }, Self::SumU64 { sums, has_val }) => {
                let col = get_col("SUM(col)")?;
                for (r, &slot) in slots.iter().enumerate() {
                    if let Some(v) = col.extract_u64(r)? {
                        sums[slot] = sums[slot].wrapping_add(v);
                        has_val[slot] = true;
                    }
                }
            }
            (RiderKind::Sum { .. }, Self::SumF64 { sums, has_val }) => {
                let col = get_col("SUM(col)")?;
                if let Some(vals) = col.as_contiguous_f64_slice(num_rows) {
                    for (&slot, &v) in slots.iter().zip(vals) {
                        sums[slot] += v;
                        has_val[slot] = true;
                    }
                } else {
                    for (r, &slot) in slots.iter().enumerate() {
                        if let Some(v) = col.extract_f64(r)? {
                            sums[slot] += v;
                            has_val[slot] = true;
                        }
                    }
                }
            }
            (RiderKind::Avg { .. }, Self::Avg { sums, counts }) => {
                let col = get_col("AVG(col)")?;
                if let Some(vals) = col.as_contiguous_i64_slice(num_rows) {
                    for (&slot, &v) in slots.iter().zip(vals) {
                        sums[slot] += v as f64;
                        counts[slot] = counts[slot].saturating_add(1);
                    }
                } else if let Some(vals) = col.as_contiguous_i32_slice(num_rows) {
                    for (&slot, &v) in slots.iter().zip(vals) {
                        sums[slot] += f64::from(v);
                        counts[slot] = counts[slot].saturating_add(1);
                    }
                } else if let Some(vals) = col.as_contiguous_f64_slice(num_rows) {
                    for (&slot, &v) in slots.iter().zip(vals) {
                        sums[slot] += v;
                        counts[slot] = counts[slot].saturating_add(1);
                    }
                } else {
                    for (r, &slot) in slots.iter().enumerate() {
                        if let Some(v) = col.extract_f64(r)? {
                            sums[slot] += v;
                            counts[slot] = counts[slot].saturating_add(1);
                        }
                    }
                }
            }
            (RiderKind::Min { .. }, Self::MinI64 { vals, has_val }) => {
                let col = get_col("MIN(col)")?;
                for (r, &slot) in slots.iter().enumerate() {
                    if let Some(v) = col.extract_i64(r)? {
                        if !has_val[slot] || v < vals[slot] {
                            vals[slot] = v;
                        }
                        has_val[slot] = true;
                    }
                }
            }
            (RiderKind::Max { .. }, Self::MaxI64 { vals, has_val }) => {
                let col = get_col("MAX(col)")?;
                for (r, &slot) in slots.iter().enumerate() {
                    if let Some(v) = col.extract_i64(r)? {
                        if !has_val[slot] || v > vals[slot] {
                            vals[slot] = v;
                        }
                        has_val[slot] = true;
                    }
                }
            }
            (RiderKind::Min { .. }, Self::MinU64 { vals, has_val }) => {
                let col = get_col("MIN(col)")?;
                for (r, &slot) in slots.iter().enumerate() {
                    if let Some(v) = col.extract_u64(r)? {
                        if !has_val[slot] || v < vals[slot] {
                            vals[slot] = v;
                        }
                        has_val[slot] = true;
                    }
                }
            }
            (RiderKind::Max { .. }, Self::MaxU64 { vals, has_val }) => {
                let col = get_col("MAX(col)")?;
                for (r, &slot) in slots.iter().enumerate() {
                    if let Some(v) = col.extract_u64(r)? {
                        if !has_val[slot] || v > vals[slot] {
                            vals[slot] = v;
                        }
                        has_val[slot] = true;
                    }
                }
            }
            (RiderKind::Min { .. }, Self::MinF64 { vals, has_val }) => {
                let col = get_col("MIN(col)")?;
                for (r, &slot) in slots.iter().enumerate() {
                    if let Some(v) = col.extract_f64(r)? {
                        if !has_val[slot] || v.total_cmp(&vals[slot]) == std::cmp::Ordering::Less {
                            vals[slot] = v;
                        }
                        has_val[slot] = true;
                    }
                }
            }
            (RiderKind::Max { .. }, Self::MaxF64 { vals, has_val }) => {
                let col = get_col("MAX(col)")?;
                for (r, &slot) in slots.iter().enumerate() {
                    if let Some(v) = col.extract_f64(r)? {
                        if !has_val[slot] || v.total_cmp(&vals[slot]) == std::cmp::Ordering::Greater
                        {
                            vals[slot] = v;
                        }
                        has_val[slot] = true;
                    }
                }
            }
            (kind, _) => {
                return Err(DataFusionError::Internal(format!(
                    "mismatched columnar rider kind {kind:?}"
                )));
            }
        }
        Ok(())
    }
}

/// Compact per-worker group table generic over [`MergeGroupKey`] that folds
/// ordinary riders immediately during scan into columnar [`WorkerRiderCol`]s
/// (or records unique group presence for all-`NULL` distinct rows when
/// `riders.is_empty()`), eliminating per-row rider-stream writes and per-row
/// [`RiderState`] enum dispatch.
pub(super) struct WorkerGroupTable<K: MergeGroupKey> {
    /// Open-addressed hash table mapping `table_hash(group_hash)` to group slot.
    table: FlatTagTable<u32>,
    /// Unique group keys observed by this worker.
    keys: Vec<K>,
    /// Cached 64-bit group hashes parallel to `keys`.
    hashes: Vec<u64>,
    /// Column-major per-group rider accumulators (`len == rider_kinds.len()`).
    pub(super) rider_cols: Vec<WorkerRiderCol>,
    /// 1-slot MRU cache `(last_key, last_slot)` for consecutive identical groups.
    last: Option<(K, usize)>,
    /// Optional dense direct-index table for small non-negative integer group
    /// keys (`0..DENSE_INT_GROUP_LIMIT`, sentinel `u32::MAX`), lazily allocated
    /// only for [`Int64GroupKey`] tables with riders.
    dense_slots: Vec<u32>,
}

impl<K: MergeGroupKey> WorkerGroupTable<K> {
    /// Creates an empty [`WorkerGroupTable<K>`] for `rider_kinds`.
    #[must_use]
    pub(super) fn new(rider_kinds: &[RiderKind]) -> Self {
        Self {
            table: FlatTagTable::new(),
            keys: Vec::new(),
            hashes: Vec::new(),
            rider_cols: rider_kinds.iter().map(WorkerRiderCol::for_kind).collect(),
            last: None,
            dense_slots: Vec::new(),
        }
    }

    /// Estimates `(table_peak, vec_growth)` if inserting one new group triggers
    /// [`FlatTagTable::grow`] (full replacement peak while the old table stays
    /// live) or independent vector growth across `keys`, `hashes`, and
    /// `rider_cols`.
    #[inline]
    fn next_insert_peak_growth_bytes(&self) -> (usize, usize) {
        let table_peak = flat_tag_table_next_growth_peak(&self.table);
        let rider_growth: usize = self
            .rider_cols
            .iter()
            .map(WorkerRiderCol::growth_bytes_for_one)
            .sum();
        let vec_growth = vec_growth_bytes_for(&self.keys, 1)
            .saturating_add(vec_growth_bytes_for(&self.hashes, 1))
            .saturating_add(rider_growth);
        (table_peak, vec_growth)
    }

    /// Probes or inserts `(key, hash)`, pre-admitting any `FlatTagTable`
    /// replacement peak and independent vector growth through `budget` BEFORE
    /// inserting a new group, then releasing any transient old-table overlap,
    /// and returning the dense slot index.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if inserting a new group
    /// exceeds the query memory pool; `self` remains unchanged on refusal.
    ///
    /// # Panics
    ///
    /// Panics if a single worker accumulates more than `u32::MAX` distinct groups.
    #[inline]
    pub(super) fn try_probe_or_insert(
        &mut self,
        key: K,
        hash: u64,
        arena: &ByteArena,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<usize> {
        if let Some((last_k, last_slot)) = self.last
            && last_k.eq_key(key, arena)
        {
            return Ok(last_slot);
        }
        let th = table_hash(hash);
        let keys_ref: &[K] = &self.keys;
        let hashes_ref: &[u64] = &self.hashes;
        if let Some(&existing) = self.table.find(th, |&slot| {
            let s = slot as usize;
            hashes_ref[s] == hash && keys_ref[s].eq_key(key, arena)
        }) {
            let slot = existing as usize;
            self.last = Some((key, slot));
            return Ok(slot);
        }
        let (table_peak, vec_growth) = self.next_insert_peak_growth_bytes();
        let old_table_bytes = if table_peak > 0 {
            self.table.allocation_size()
        } else {
            0
        };
        budget.pre_admit(table_peak.saturating_add(vec_growth))?;
        let next_idx = u32::try_from(self.keys.len()).expect("worker group count fits in u32");
        let keys_ref: &[K] = &self.keys;
        let hashes_ref: &[u64] = &self.hashes;
        let (&mut idx, inserted) = self.table.get_or_insert_with(
            th,
            |&slot| {
                let s = slot as usize;
                hashes_ref[s] == hash && keys_ref[s].eq_key(key, arena)
            },
            |&slot| table_hash(hashes_ref[slot as usize]),
            || next_idx,
        );
        let slot = idx as usize;
        if inserted {
            self.keys.push(key);
            self.hashes.push(hash);
            for col in &mut self.rider_cols {
                col.push_empty();
            }
            if old_table_bytes > 0 {
                budget.release_transient(old_table_bytes);
            }
        }
        self.last = Some((key, slot));
        Ok(slot)
    }

    /// Resolves dense group slots for `num_rows` keys into `slots_out`, hoisting
    /// the 1-slot consecutive-run cache into a local register so repeated
    /// adjacent keys avoid reloading `self.last` or probing [`FlatTagTable`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if inserting a new group
    /// exceeds `budget`.
    pub(super) fn resolve_slots_batch(
        &mut self,
        row_keys: &[K],
        row_hashes: &[u64],
        num_rows: usize,
        slots_out: &mut Vec<usize>,
        arena: &ByteArena,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        slots_out.clear();
        let mut last = self.last;
        for r in 0..num_rows {
            let key = row_keys[r];
            if let Some((last_k, last_slot)) = last
                && last_k.eq_key(key, arena)
            {
                slots_out.push(last_slot);
                continue;
            }
            let slot = self.try_probe_or_insert(key, row_hashes[r], arena, budget)?;
            last = Some((key, slot));
            slots_out.push(slot);
        }
        self.last = last;
        Ok(())
    }

    /// Folds an entire `num_rows` tile across all rider columns using resolved
    /// dense group `slots[..num_rows]` with zero per-row [`RiderState`] enum
    /// dispatch.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if any rider column is missing or unsupported.
    pub(super) fn fold_riders_tile(
        &mut self,
        rider_specs: &[RiderColSpec],
        cols: &[Option<TileColumn<'_>>],
        slots: &[usize],
        num_rows: usize,
    ) -> DataFusionResult<()> {
        for (col, spec) in self.rider_cols.iter_mut().zip(rider_specs.iter()) {
            col.fold_tile(spec, cols, slots, num_rows)?;
        }
        Ok(())
    }

    /// Merges a slice of partial [`RiderState`]s into group `slot` (tests only).
    #[cfg(test)]
    pub(super) fn merge_partial_riders(&mut self, slot: usize, riders: &[RiderState]) {
        for (col, src) in self.rider_cols.iter_mut().zip(riders.iter()) {
            col.merge_from_state(slot, src);
        }
    }

    /// Returns the number of unique groups currently stored in this worker table.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(super) fn len(&self) -> usize {
        self.keys.len()
    }

    /// Estimates heap bytes retained by this worker group table.
    #[inline]
    #[must_use]
    pub(super) fn allocated_bytes(&self) -> usize {
        let rider_bytes: usize = self
            .rider_cols
            .iter()
            .map(WorkerRiderCol::allocated_bytes)
            .sum();
        self.table
            .allocation_size()
            .saturating_add(self.keys.capacity().saturating_mul(size_of::<K>()))
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.dense_slots.capacity().saturating_mul(size_of::<u32>()))
            .saturating_add(rider_bytes)
    }

    /// Partitions this worker's unique group states into `plan.num_partitions()`
    /// compact [`RiderChunk<K>`]s (one entry per unique group, never per input
    /// row), strictly pre-admitting destination chunk capacities against
    /// `memory_pool` while `self` remains live, then transferring the
    /// destination reservation into `ingest_pool` and releasing `self`'s old
    /// table charge after drop.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving the
    /// partitioned destination chunks exceeds `memory_pool`.
    pub(super) fn into_partitioned_rider_chunks(
        self,
        plan: PartitionPlan,
        memory_pool: &Arc<dyn MemoryPool>,
        ingest_pool: &IngestReservationPool,
    ) -> DataFusionResult<Vec<RiderChunk<K>>> {
        let num_riders = self.rider_cols.len();
        let old_table_bytes = self.allocated_bytes();
        let num_parts = plan.num_partitions();
        let mut index = TrackedReservation::new("FusedDistinct::rider directories", memory_pool);
        let parts_bytes = num_parts * size_of::<RiderChunk<K>>();
        index.try_grow_to(parts_bytes + num_parts * size_of::<usize>())?;
        let mut counts = vec![0usize; num_parts];
        for &hash in &self.hashes {
            let p = plan.partition_for_hash(hash);
            counts[p] += 1;
        }
        let row_bytes =
            size_of::<K>().saturating_add(num_riders.saturating_mul(size_of::<RiderState>()));
        let est_dst_bytes: usize = counts.iter().map(|&c| c.saturating_mul(row_bytes)).sum();
        let mut handoff_res = TrackedReservation::new("FusedDistinct::rider_handoff", memory_pool);
        handoff_res.try_grow_to(est_dst_bytes)?;

        let (rider_depot, _) =
            crate::oracle::memory::RegionDepot::for_pool(Arc::clone(memory_pool));
        let mut parts: Vec<RiderChunk<K>> = (0..num_parts)
            .map(|p| {
                RiderChunk::with_capacity_in(counts[p], num_riders, Some(Arc::clone(&rider_depot)))
            })
            .collect();
        let mut row_buf: Vec<RiderState> = Vec::with_capacity(num_riders);
        for (slot, (&key, &hash)) in self.keys.iter().zip(self.hashes.iter()).enumerate() {
            let p = plan.partition_for_hash(hash);
            row_buf.clear();
            for col in &self.rider_cols {
                row_buf.push(col.to_rider_state(slot));
            }
            parts[p].push_row(key, &row_buf);
        }
        let actual_dst_bytes: usize = parts.iter().map(RiderChunk::allocated_bytes).sum();
        drop(self);
        handoff_res.sync_exact(actual_dst_bytes)?;
        ingest_pool.push_reservation(handoff_res)?;
        ingest_pool.release(old_table_bytes);
        drop(counts);
        index.sync_exact(parts_bytes)?;
        ingest_pool.push_reservation(index)?;
        Ok(parts)
    }
}

impl WorkerGroupTable<Int64GroupKey> {
    /// Resolves dense group slots for `num_rows` [`Int64GroupKey`]s into
    /// `slots_out`, checking a hoisted 1-register consecutive-run cache first,
    /// then a lazily pre-admitted dense direct-index lookup array for small
    /// non-negative integer keys (`0..DENSE_INT_GROUP_LIMIT`, e.g. `RegionID`
    /// and `AdvEngineID`), and falling back to [`FlatTagTable`] only on misses.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if lazily allocating
    /// [`Self::dense_slots`] or inserting a new group exceeds `budget`.
    ///
    /// # Panics
    ///
    /// Panics if a worker accumulates more than `u32::MAX - 1` distinct groups.
    pub(super) fn resolve_int64_slots_batch(
        &mut self,
        row_keys: &[Int64GroupKey],
        row_hashes: &[u64],
        num_rows: usize,
        slots_out: &mut Vec<usize>,
        arena: &ByteArena,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        const UNRESOLVED: u32 = u32::MAX;
        slots_out.clear();
        let mut last = self.last;
        for r in 0..num_rows {
            let key = row_keys[r];
            if let Some((last_k, last_slot)) = last
                && last_k == key
            {
                slots_out.push(last_slot);
                continue;
            }
            if let Int64GroupKey(Some(v)) = key
                && v >= 0
                && let Ok(idx) = usize::try_from(v)
                && idx < DENSE_INT_GROUP_LIMIT
            {
                if !self.dense_slots.is_empty() {
                    let cached = self.dense_slots[idx];
                    if cached != UNRESOLVED {
                        let slot = cached as usize;
                        last = Some((key, slot));
                        slots_out.push(slot);
                        continue;
                    }
                    let slot = self.try_probe_or_insert(key, row_hashes[r], arena, budget)?;
                    self.dense_slots[idx] =
                        u32::try_from(slot).expect("worker group slot fits in u32");
                    last = Some((key, slot));
                    slots_out.push(slot);
                    continue;
                }
                let slot = self.try_probe_or_insert(key, row_hashes[r], arena, budget)?;
                // Lazily allocate the 64 KiB dense table once multiple groups
                // exist so tiny single-group / tight-pool paths stay minimal.
                if !self.rider_cols.is_empty() && self.keys.len() >= 2 {
                    let dense_bytes = DENSE_INT_GROUP_LIMIT.saturating_mul(size_of::<u32>());
                    if budget.pre_admit(dense_bytes).is_ok() {
                        let mut dense = vec![UNRESOLVED; DENSE_INT_GROUP_LIMIT];
                        for (s, &k) in self.keys.iter().enumerate() {
                            if let Int64GroupKey(Some(kv)) = k
                                && kv >= 0
                                && let Ok(ki) = usize::try_from(kv)
                                && ki < DENSE_INT_GROUP_LIMIT
                            {
                                dense[ki] =
                                    u32::try_from(s).expect("worker group slot fits in u32");
                            }
                        }
                        self.dense_slots = dense;
                    }
                }
                last = Some((key, slot));
                slots_out.push(slot);
                continue;
            }
            let slot = self.try_probe_or_insert(key, row_hashes[r], arena, budget)?;
            last = Some((key, slot));
            slots_out.push(slot);
        }
        self.last = last;
        Ok(())
    }
}

/// Specialized worker-local distinct + rider storage separating zero-overhead
/// global (`()`), specialized primitive integer ([`Int64GroupKey`]), and
/// general ([`FusedGroupKey`]) aggregation with immediate columnar rider folding.
pub(super) enum DistinctStreamSet {
    /// Global (`group_col.is_none()`) state using zero-size `()` keys and
    /// direct scalar rider folding (empty `riders` when `spec.riders.is_empty()`).
    Global {
        /// Direct scalar rider accumulators (`len == spec.riders.len()`).
        riders: Vec<RiderState>,
        /// Isolated global distinct streams keyed by `()`.
        streams: Vec<TypedDistinctStream<()>>,
        /// Compact 16-byte `(val_hash, dict_id, code)` streams for global
        /// `COUNT(DISTINCT bytes)` dictionary domains (`len == streams.len()`).
        dict_streams: Vec<GlobalDictStream>,
    },
    /// Specialized primitive integer/temporal grouped state keyed by compact
    /// [`Int64GroupKey`] (zero [`FusedGroupKey`] enum dispatch).
    GroupedInt64 {
        /// Compact per-worker group table keyed by [`Int64GroupKey`].
        groups: WorkerGroupTable<Int64GroupKey>,
        /// Isolated grouped distinct streams keyed by [`Int64GroupKey`].
        streams: Vec<TypedDistinctStream<Int64GroupKey>>,
    },
    /// Specialized dictionary-encoded string/binary grouped state keyed by
    /// compact 8-byte [`DictCodeRef`] with zero [`ByteArena`] group-key copies.
    GroupedDict {
        /// Compact per-worker group table keyed by [`DictCodeRef`].
        groups: Box<DictWorkerGroupTable>,
        /// Isolated grouped distinct streams keyed by [`DictCodeRef`].
        streams: Vec<TypedDictDistinctStream>,
    },
    /// General grouped state keyed by [`FusedGroupKey`] (`UInt64`, strings,
    /// binaries, dictionaries).
    Grouped {
        /// Compact per-worker group table keyed by [`FusedGroupKey`].
        groups: WorkerGroupTable<FusedGroupKey>,
        /// Isolated grouped distinct streams keyed by [`FusedGroupKey`].
        streams: Vec<TypedDistinctStream<FusedGroupKey>>,
    },
}

impl DistinctStreamSet {
    /// Reduces byte-stream metadata in time proportional to column count.
    pub(super) fn include_payload(&self, stats: &mut PayloadStats) {
        fn typed<K: MergeGroupKey>(streams: &[TypedDistinctStream<K>], stats: &mut PayloadStats) {
            for stream in streams {
                if let TypedDistinctStream::Bytes(bytes) = stream {
                    stats.include(bytes.payload);
                }
            }
        }
        match self {
            Self::Global { streams, .. } => typed(streams, stats),
            Self::Grouped { streams, .. } => typed(streams, stats),
            Self::GroupedInt64 { streams, .. } => typed(streams, stats),
            Self::GroupedDict { streams, .. } => {
                for stream in streams {
                    if let TypedDictDistinctStream::Bytes(bytes) = stream {
                        stats.include(bytes.payload);
                    }
                }
            }
        }
    }

    /// Releases worker-local [`LocalDedupFront`] buffers across all streams
    /// before merge begins.
    pub(super) fn release_dedup_fronts(&mut self) {
        match self {
            Self::Global {
                streams,
                dict_streams,
                ..
            } => {
                for s in streams {
                    s.release_dedup_front();
                }
                for ds in dict_streams {
                    ds.release_dedup_front();
                }
            }
            Self::GroupedInt64 { streams, .. } => {
                for s in streams {
                    s.release_dedup_front();
                }
            }
            Self::GroupedDict { streams, .. } => {
                for s in streams {
                    s.release_dedup_front();
                }
            }
            Self::Grouped { streams, .. } => {
                for s in streams {
                    s.release_dedup_front();
                }
            }
        }
    }

    /// Estimates heap bytes currently retained by this stream set.
    pub(super) fn allocated_bytes(&self) -> usize {
        match self {
            Self::Global {
                riders,
                streams,
                dict_streams,
            } => {
                let rider_bytes = riders.capacity().saturating_mul(size_of::<RiderState>());
                let dist_bytes: usize = streams
                    .iter()
                    .map(TypedDistinctStream::allocated_bytes)
                    .sum();
                let dict_bytes: usize = dict_streams
                    .iter()
                    .map(GlobalDictStream::allocated_bytes)
                    .sum();
                rider_bytes
                    .saturating_add(dist_bytes)
                    .saturating_add(dict_bytes)
            }
            Self::GroupedInt64 { groups, streams } => {
                let dist_bytes: usize = streams
                    .iter()
                    .map(TypedDistinctStream::allocated_bytes)
                    .sum();
                groups.allocated_bytes().saturating_add(dist_bytes)
            }
            Self::GroupedDict { groups, streams } => {
                let dist_bytes: usize = streams
                    .iter()
                    .map(TypedDictDistinctStream::allocated_bytes)
                    .sum();
                groups.allocated_bytes().saturating_add(dist_bytes)
            }
            Self::Grouped { groups, streams } => {
                let dist_bytes: usize = streams
                    .iter()
                    .map(TypedDistinctStream::allocated_bytes)
                    .sum();
                groups.allocated_bytes().saturating_add(dist_bytes)
            }
        }
    }
}
