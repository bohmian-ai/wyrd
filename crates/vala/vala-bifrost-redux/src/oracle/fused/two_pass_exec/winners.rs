impl WinningRows {
    /// Returns the number of winning rows stored in this partition result.
    #[inline]
    fn len(&self) -> usize {
        self.counts.len()
    }

    /// Computes exact total retained heap bytes across winning key columns,
    /// counts, riders, string arena, and dictionary registry.
    fn allocated_bytes(&self) -> usize {
        self.cols
            .iter()
            .map(CompactKeyCol::allocated_bytes)
            .sum::<usize>()
            .saturating_add(self.counts.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(
                self.riders
                    .capacity()
                    .saturating_mul(size_of::<RiderState>()),
            )
            .saturating_add(self.arena.allocated_bytes())
            .saturating_add(self.dicts.allocated_bytes())
    }

    /// Scans `winning_slots` in `table` to compute required arena bytes and
    /// mark which dictionary slots are referenced by winning rows.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
    fn scan_table_requirements(
        table: &CompositeGroupTable,
        winning_slots: &[usize],
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<(usize, Vec<bool>)> {
        let mut arena_needed = 0usize;
        let mut used_dict_slots = vec![false; table.dicts.dicts().len()];
        for (i, &slot) in winning_slots.iter().enumerate() {
            if (i & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            for col in &table.cols {
                arena_needed =
                    arena_needed.saturating_add(col.extra_arena_bytes_at(slot, &table.arena));
                if let CompactKeyCol::Bytes(v) = col
                    && let Some(CompactBytesKey::Dict { dict_slot, .. }) = v[slot]
                {
                    used_dict_slots[dict_slot as usize] = true;
                }
            }
        }
        Ok((arena_needed, used_dict_slots))
    }

    /// Copies ONLY `winning_slots` from `table` into a compact [`WinningRows`]
    /// governed by its own [`FusedReservation`] so the caller can drop `table`
    /// immediately afterwards, preserving zero-copy dictionary representatives
    /// until final batch emission and polling `cancel` every 4,096 entries.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool
    /// refuses the compact winner storage, or [`DataFusionError::Execution`] on
    /// cancellation.
    fn try_from_table_slots(
        table: &CompositeGroupTable,
        winning_slots: &[usize],
        winning_acc: &[AccSlot],
        pool: &Arc<dyn MemoryPool>,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Self> {
        let n = winning_slots.len();
        let src_dict_len = table.dicts.dicts().len();
        let mut reservation = FusedReservation::new("FusedTwoPassTopK::pass2_winners", pool);
        let used_flags_bytes = src_dict_len.saturating_mul(size_of::<bool>());
        if used_flags_bytes > 0 {
            reservation.sync(used_flags_bytes)?;
        }
        let (arena_needed, used_dict_slots) =
            Self::scan_table_requirements(table, winning_slots, cancel)?;
        let dict_count = used_dict_slots.iter().filter(|&&b| b).count();
        let dict_payload_bytes: usize = used_dict_slots
            .iter()
            .enumerate()
            .filter(|&(_, &used)| used)
            .map(|(idx, _)| table.dicts.dicts()[idx].owned_heap_bytes())
            .sum();
        let col_vec_bytes: usize = table
            .cols
            .iter()
            .map(|c| n.saturating_mul(c.elem_bytes()))
            .sum();
        let mut dicts = DictRegistry::default();
        let dict_growth = dicts
            .worst_case_growth_bytes(dict_count)
            .saturating_add(dict_payload_bytes);
        let slot_map_bytes = src_dict_len.saturating_mul(size_of::<u32>());
        let num_riders = table.rider_kinds.len();
        let riders_est_bytes = n
            .saturating_mul(num_riders)
            .saturating_mul(size_of::<RiderState>());
        let est_bytes = n
            .saturating_mul(size_of::<u64>())
            .saturating_add(riders_est_bytes)
            .saturating_add(col_vec_bytes)
            .saturating_add(arena_needed)
            .saturating_add(dict_growth)
            .saturating_add(used_flags_bytes)
            .saturating_add(slot_map_bytes);
        reservation.sync(est_bytes)?;

        let mut dict_slot_map = vec![0u32; src_dict_len];
        for (src_idx, &used) in used_dict_slots.iter().enumerate() {
            if (src_idx & DICT_CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            if used {
                dict_slot_map[src_idx] = dicts.register(table.dicts.dicts()[src_idx].clone());
            }
        }
        drop(used_dict_slots);

        let mut cols: Vec<CompactKeyCol> = table
            .cols
            .iter()
            .map(|c| CompactKeyCol::with_capacity(c.family(), n))
            .collect();
        let mut counts = Vec::with_capacity(n);
        let mut riders = Vec::with_capacity(n.saturating_mul(num_riders));
        let mut arena = StringArena::with_capacity(arena_needed);
        for (i, (&slot, acc)) in winning_slots.iter().zip(winning_acc).enumerate() {
            if (i & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            for (dst_col, src_col) in cols.iter_mut().zip(&table.cols) {
                dst_col.push_from_other(&mut arena, src_col, slot, &table.arena, &dict_slot_map)?;
            }
            counts.push(acc.lo);
            if num_riders > 0 {
                let base = slot * num_riders;
                riders.extend_from_slice(&table.riders[base..base + num_riders]);
            }
        }
        drop(dict_slot_map);
        let mut out = Self {
            cols,
            counts,
            riders,
            num_riders,
            arena,
            dicts,
            reservation,
        };
        let actual = out.allocated_bytes();
        out.reservation.sync_exact(actual)?;
        Ok(out)
    }

    /// Scans `refs` across `parts` to measure arena bytes, upper-bound
    /// dictionary reference count, and dictionary payload bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
    fn measure_winner_refs_requirements(
        parts: &[Self],
        refs: &[(usize, usize)],
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<(usize, usize, usize)> {
        let mut arena_needed = 0usize;
        let mut raw_ref_count = 0usize;
        let mut dict_payload_upper_bound = 0usize;
        for (i, &(p_idx, row_idx)) in refs.iter().enumerate() {
            if (i & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            let part = &parts[p_idx];
            for col in &part.cols {
                arena_needed =
                    arena_needed.saturating_add(col.extra_arena_bytes_at(row_idx, &part.arena));
                if let CompactKeyCol::Bytes(v) = col
                    && let Some(CompactBytesKey::Dict { dict_slot, .. }) = v[row_idx]
                {
                    raw_ref_count = raw_ref_count.saturating_add(1);
                    dict_payload_upper_bound = dict_payload_upper_bound
                        .saturating_add(part.dicts.get(dict_slot).owned_heap_bytes());
                }
            }
        }
        Ok((arena_needed, raw_ref_count, dict_payload_upper_bound))
    }

    /// Registers only the dictionaries referenced by `refs` into `dicts` and
    /// returns the sparse `(part_idx, src_slot) -> dst_slot` remap table.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
    fn register_winner_ref_dicts(
        parts: &[Self],
        refs: &[(usize, usize)],
        raw_ref_count: usize,
        dicts: &mut DictRegistry,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<HashMap<(usize, u32), u32>> {
        let mut remap: HashMap<(usize, u32), u32> = HashMap::with_capacity(raw_ref_count);
        let mut registered = 0usize;
        for (i, &(p_idx, row_idx)) in refs.iter().enumerate() {
            if (i & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            let part = &parts[p_idx];
            for col in &part.cols {
                if let CompactKeyCol::Bytes(v) = col
                    && let Some(CompactBytesKey::Dict { dict_slot, .. }) = v[row_idx]
                    && let std::collections::hash_map::Entry::Vacant(e) =
                        remap.entry((p_idx, dict_slot))
                {
                    if (registered & DICT_CANCEL_POLL_MASK) == 0 {
                        check_cancelled(cancel)?;
                    }
                    let dst_slot = dicts.register(part.dicts.get(dict_slot).clone());
                    e.insert(dst_slot);
                    registered = registered.saturating_add(1);
                }
            }
        }
        Ok(remap)
    }

    /// Appends one winning key row `(p_idx, row_idx)` from `part` into `cols`
    /// and `arena`, remapping zero-copy dictionary slots through `remap`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] on column family mismatch.
    fn copy_winner_ref_row(
        cols: &mut [CompactKeyCol],
        part: &Self,
        p_idx: usize,
        row_idx: usize,
        arena: &mut StringArena,
        remap: &HashMap<(usize, u32), u32>,
    ) -> DataFusionResult<()> {
        for (dst_col, src_col) in cols.iter_mut().zip(&part.cols) {
            match (dst_col, src_col) {
                (CompactKeyCol::Int64(dst), CompactKeyCol::Int64(src)) => {
                    dst.push(src[row_idx]);
                }
                (CompactKeyCol::UInt64(dst), CompactKeyCol::UInt64(src)) => {
                    dst.push(src[row_idx]);
                }
                (CompactKeyCol::Bool(dst), CompactKeyCol::Bool(src)) => {
                    dst.push(src[row_idx]);
                }
                (CompactKeyCol::Bytes(dst), CompactKeyCol::Bytes(src)) => match src[row_idx] {
                    None => dst.push(None),
                    Some(CompactBytesKey::Arena(k)) => {
                        let mut buf = [0u8; INLINE_STR_MAX];
                        let bytes = k.as_bytes(&part.arena, &mut buf);
                        dst.push(Some(CompactBytesKey::Arena(
                            HashedStringKey::from_bytes_with_hash(bytes, k.hash(), arena),
                        )));
                    }
                    Some(CompactBytesKey::Dict {
                        hash,
                        dict_slot,
                        code,
                    }) => {
                        let mapped = remap[&(p_idx, dict_slot)];
                        dst.push(Some(CompactBytesKey::Dict {
                            hash,
                            dict_slot: mapped,
                            code,
                        }));
                    }
                },
                _ => {
                    return Err(DataFusionError::Internal(
                        "winning rows compaction column type mismatch".to_owned(),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Compacts a slice of `(part_idx, row_idx)` winner references from `parts`
    /// into a single [`WinningRows`] (used when a bounded owner partition split
    /// into sub-partitions and reduces their winners back to `<= retention`).
    ///
    /// Imports ONLY dictionaries actually referenced by the selected winning
    /// rows using O(1) pointer-keyed deduplication, pre-admitting all temporary
    /// remap buffers and retained dictionary entries before allocation and
    /// polling `cancel` cooperatively.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool
    /// refuses the compact winner storage, or [`DataFusionError::Execution`] on
    /// cancellation.
    fn try_from_winner_refs(
        parts: &[Self],
        refs: &[(usize, usize)],
        pool: &Arc<dyn MemoryPool>,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Self> {
        let n = refs.len();
        let num_cols = parts.first().map_or(0, |p| p.cols.len());
        let mut reservation = FusedReservation::new("FusedTwoPassTopK::pass2_winners", pool);

        let (arena_needed, raw_ref_count, dict_payload_upper_bound) =
            Self::measure_winner_refs_requirements(parts, refs, cancel)?;

        let col_vec_bytes: usize = parts.first().map_or(0, |p| {
            p.cols
                .iter()
                .map(|c| n.saturating_mul(c.elem_bytes()))
                .sum()
        });
        let mut dicts = DictRegistry::default();
        let dict_growth = dicts
            .worst_case_growth_bytes(raw_ref_count)
            .saturating_add(dict_payload_upper_bound);
        let remap_bytes = estimate_hashmap_bytes::<(usize, u32), u32>(raw_ref_count);
        let num_riders = parts.first().map_or(0, |p| p.num_riders);
        let riders_est_bytes = n
            .saturating_mul(num_riders)
            .saturating_mul(size_of::<RiderState>());
        let est_bytes = n
            .saturating_mul(size_of::<u64>())
            .saturating_add(riders_est_bytes)
            .saturating_add(col_vec_bytes)
            .saturating_add(arena_needed)
            .saturating_add(dict_growth)
            .saturating_add(remap_bytes);
        reservation.sync(est_bytes)?;

        let remap =
            Self::register_winner_ref_dicts(parts, refs, raw_ref_count, &mut dicts, cancel)?;

        let mut cols: Vec<CompactKeyCol> = if let Some(first) = parts.first() {
            first
                .cols
                .iter()
                .map(|c| CompactKeyCol::with_capacity(c.family(), n))
                .collect()
        } else {
            Vec::with_capacity(num_cols)
        };
        let mut counts = Vec::with_capacity(n);
        let mut riders = Vec::with_capacity(n.saturating_mul(num_riders));
        let mut arena = StringArena::with_capacity(arena_needed);
        for (i, &(p_idx, row_idx)) in refs.iter().enumerate() {
            if (i & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            let part = &parts[p_idx];
            Self::copy_winner_ref_row(&mut cols, part, p_idx, row_idx, &mut arena, &remap)?;
            counts.push(part.counts[row_idx]);
            if num_riders > 0 {
                let base = row_idx * num_riders;
                riders.extend_from_slice(&part.riders[base..base + num_riders]);
            }
        }
        drop(remap);
        let mut out = Self {
            cols,
            counts,
            riders,
            num_riders,
            arena,
            dicts,
            reservation,
        };
        let actual = out.allocated_bytes();
        out.reservation.sync_exact(actual)?;
        Ok(out)
    }

    /// Estimates output Arrow batch bytes for `indices` across every unique
    /// projected column in `spec.output_col_map`.
    fn estimate_emit_bytes(&self, spec: &FusedTwoPassTopKSpec, indices: &[usize]) -> usize {
        estimate_output_batch_bytes_inner(spec, indices.len(), |group_pos, is_view| {
            let mut total_payload = 0usize;
            let mut out_of_line = 0usize;
            if let CompactKeyCol::Bytes(v) = &self.cols[group_pos] {
                let mut inline_buf = [0u8; INLINE_STR_MAX];
                for &idx in indices {
                    if let Some(k) = v[idx] {
                        let len = k.as_bytes(&self.arena, &self.dicts, &mut inline_buf).len();
                        total_payload = total_payload.saturating_add(len);
                        if len > INLINE_STR_MAX {
                            out_of_line = out_of_line.saturating_add(len);
                        }
                    }
                }
                if is_view {
                    let Some(bs) = view_builder_fixed_block_size(out_of_line) else {
                        return 0;
                    };
                    return exact_view_builder_block_bytes(
                        indices.iter().filter_map(|&idx| {
                            v[idx].map(|k| {
                                k.as_bytes(&self.arena, &self.dicts, &mut inline_buf).len()
                            })
                        }),
                        bs as usize,
                    );
                }
            }
            total_payload
        })
    }
}

/// Estimates output Arrow batch bytes for multi-partition winner references
/// `refs` (`(part_idx, row_idx)`) across every unique projected column in
/// `spec.output_col_map`.
fn estimate_multi_partition_emit_bytes(
    spec: &FusedTwoPassTopKSpec,
    parts: &[WinningRows],
    refs: &[(usize, usize)],
) -> usize {
    estimate_output_batch_bytes_inner(spec, refs.len(), |group_pos, is_view| {
        let mut total_payload = 0usize;
        let mut out_of_line = 0usize;
        let mut inline_buf = [0u8; INLINE_STR_MAX];
        for &(p_idx, row_idx) in refs {
            if let CompactKeyCol::Bytes(v) = &parts[p_idx].cols[group_pos]
                && let Some(k) = v[row_idx]
            {
                let len = k
                    .as_bytes(&parts[p_idx].arena, &parts[p_idx].dicts, &mut inline_buf)
                    .len();
                total_payload = total_payload.saturating_add(len);
                if len > INLINE_STR_MAX {
                    out_of_line = out_of_line.saturating_add(len);
                }
            }
        }
        if is_view {
            let Some(bs) = view_builder_fixed_block_size(out_of_line) else {
                return 0;
            };
            return exact_view_builder_block_bytes(
                refs.iter().filter_map(|&(p_idx, row_idx)| {
                    if let CompactKeyCol::Bytes(v) = &parts[p_idx].cols[group_pos] {
                        v[row_idx].map(|k| {
                            k.as_bytes(&parts[p_idx].arena, &parts[p_idx].dicts, &mut inline_buf)
                                .len()
                        })
                    } else {
                        None
                    }
                }),
                bs as usize,
            );
        }
        total_payload
    })
}

/// Computes the explicit fixed data-block size (`16 KiB..=2 MiB`) for Arrow
/// `StringViewBuilder` / `BinaryViewBuilder` when out-of-line (`> 12 B`)
/// strings exist, or `None` when all values fit inline.
#[inline]
#[must_use]
fn view_builder_fixed_block_size(out_of_line_bytes: usize) -> Option<u32> {
    if out_of_line_bytes == 0 {
        None
    } else {
        let clamped = out_of_line_bytes.clamp(16 * 1024, 2 * 1024 * 1024);
        Some(u32::try_from(clamped).expect("clamped block size fits in u32"))
    }
}

/// Simulates exact Next-Fit fixed data-block packing for Arrow
/// `StringViewBuilder` / `BinaryViewBuilder` configured with
/// `.with_fixed_block_size(block_size)` over actual winner byte lengths,
/// accurately accounting for block fragmentation and oversized (`> block_size`)
/// values with zero heap allocations.
fn exact_view_builder_block_bytes(
    lengths: impl IntoIterator<Item = usize>,
    block_size: usize,
) -> usize {
    let mut total_bytes = 0usize;
    let mut cur_used = 0usize;
    for len in lengths {
        if len <= INLINE_STR_MAX {
            continue;
        }
        if cur_used == 0 || cur_used.saturating_add(len) > block_size {
            total_bytes = total_bytes.saturating_add(len.max(block_size));
            cur_used = if len >= block_size { 0 } else { len };
        } else {
            cur_used = cur_used.saturating_add(len);
        }
    }
    total_bytes
}

/// Estimates Arrow output buffer + conversion bytes for one rider column of
/// `dt` across `num_rows`.
fn estimate_rider_output_col_bytes(
    dt: &DataType,
    num_rows: usize,
    null_bitmap_bytes: usize,
) -> usize {
    let elem_pair = match dt {
        DataType::Int8 | DataType::UInt8 => size_of::<Option<i8>>() + size_of::<i8>(),
        DataType::Int16 | DataType::UInt16 => size_of::<Option<i16>>() + size_of::<i16>(),
        DataType::Int32 | DataType::UInt32 | DataType::Float32 | DataType::Date32 => {
            size_of::<Option<i32>>() + size_of::<i32>()
        }
        _ => size_of::<Option<i64>>() + size_of::<i64>(),
    };
    num_rows
        .saturating_mul(elem_pair)
        .saturating_add(null_bitmap_bytes)
        .saturating_add(64)
}

/// Estimates Arrow output buffer + conversion bytes for one group key column of
/// `dt` at `pos` across `num_rows`.
fn estimate_group_output_col_bytes(
    dt: &DataType,
    num_rows: usize,
    null_bitmap_bytes: usize,
    pos: usize,
    bytes_for_group: &mut impl FnMut(usize, bool) -> usize,
) -> usize {
    match dt {
        DataType::Utf8 | DataType::Binary => bytes_for_group(pos, false)
            .saturating_add(num_rows.saturating_add(1).saturating_mul(size_of::<i32>()))
            .saturating_add(null_bitmap_bytes)
            .saturating_add(64),
        DataType::LargeUtf8 | DataType::LargeBinary => bytes_for_group(pos, false)
            .saturating_add(num_rows.saturating_add(1).saturating_mul(size_of::<i64>()))
            .saturating_add(null_bitmap_bytes)
            .saturating_add(64),
        DataType::Utf8View | DataType::BinaryView => bytes_for_group(pos, true)
            .saturating_add(num_rows.saturating_mul(16))
            .saturating_add(null_bitmap_bytes)
            .saturating_add(128),
        DataType::Boolean => num_rows
            .div_ceil(8)
            .saturating_add(null_bitmap_bytes)
            .saturating_add(64),
        DataType::Int8 | DataType::UInt8 => num_rows
            .saturating_mul(size_of::<Option<i8>>() + size_of::<i8>())
            .saturating_add(null_bitmap_bytes)
            .saturating_add(64),
        DataType::Int16 | DataType::UInt16 => num_rows
            .saturating_mul(size_of::<Option<i16>>() + size_of::<i16>())
            .saturating_add(null_bitmap_bytes)
            .saturating_add(64),
        DataType::Int32 | DataType::UInt32 | DataType::Date32 => num_rows
            .saturating_mul(size_of::<Option<i32>>() + size_of::<i32>())
            .saturating_add(null_bitmap_bytes)
            .saturating_add(64),
        _ => num_rows
            .saturating_mul(size_of::<Option<i64>>() + size_of::<i64>())
            .saturating_add(null_bitmap_bytes)
            .saturating_add(64),
    }
}

/// Shared accurate output Arrow allocation estimator covering every unique
/// projected column in `spec.output_col_map` (buffers, offsets, null bitmaps,
/// alignment, exact Next-Fit fixed view-builder blocks, and temporary
/// conversion vectors).
fn estimate_output_batch_bytes_inner(
    spec: &FusedTwoPassTopKSpec,
    num_rows: usize,
    mut bytes_for_group: impl FnMut(usize, bool) -> usize,
) -> usize {
    let mut total = spec
        .output_col_map
        .len()
        .saturating_mul(size_of::<ArrayRef>());
    let mut seen_group = vec![false; spec.group_scan_cols.len()];
    let mut seen_count = false;
    let mut seen_rider = vec![false; spec.riders.len()];
    let null_bitmap_bytes = num_rows.div_ceil(8).saturating_add(64);

    for (out_idx, mapping) in spec.output_col_map.iter().enumerate() {
        match *mapping {
            TwoPassOutputCol::CountStar => {
                if seen_count {
                    continue;
                }
                seen_count = true;
                total = total
                    .saturating_add(num_rows.saturating_mul(size_of::<i64>()))
                    .saturating_add(64);
            }
            TwoPassOutputCol::Rider(r_idx) => {
                if seen_rider[r_idx] {
                    continue;
                }
                seen_rider[r_idx] = true;
                let dt = spec.output_schema.field(out_idx).data_type();
                total = total.saturating_add(estimate_rider_output_col_bytes(
                    dt,
                    num_rows,
                    null_bitmap_bytes,
                ));
            }
            TwoPassOutputCol::GroupCol(pos) => {
                if seen_group[pos] {
                    continue;
                }
                seen_group[pos] = true;
                let dt = spec.output_schema.field(out_idx).data_type();
                total = total.saturating_add(estimate_group_output_col_bytes(
                    dt,
                    num_rows,
                    null_bitmap_bytes,
                    pos,
                    &mut bytes_for_group,
                ));
            }
        }
    }
    total
}

/// Runs bounded [`StreamingTopK`] over a completed [`CompositeGroupTable`],
/// extracts `<= retention` [`WinningRows`], and drops `table` immediately so
/// its full reservation is released before returning.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or memory exhaustion.
fn extract_table_winners(
    mut table: CompositeGroupTable,
    spec: &FusedTwoPassTopKSpec,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<Option<WinningRows>> {
    if table.is_empty() {
        return Ok(None);
    }
    let retention = spec
        .admission_spec
        .offset()
        .saturating_add(spec.admission_spec.limit())
        .min(table.len());
    if retention == 0 {
        return Ok(None);
    }

    let topk_spec = build_two_pass_topk_spec(spec, retention);
    let num_key_cols = spec.group_scan_cols.len();
    let aggs = [AggKind::CountStar];
    let base_bytes = table.allocated_bytes();
    let mut topk = StreamingTopK::<usize>::try_new(
        &topk_spec,
        num_key_cols,
        &aggs,
        &mut table.reservation,
        base_bytes,
    )?;
    let empty_store = StrStore::new(&[], &[]);
    let scalar_pos = spec.scalar_group_pos;
    let mut inline_buf = [0u8; INLINE_STR_MAX];

    for slot in 0..table.len() {
        if (slot & CANCEL_POLL_MASK) == 0 {
            check_cancelled(Some(cancel))?;
        }
        let count = table.counts[slot];
        let acc_slots = [AccSlot { lo: count, hi: 0 }];
        let scalar_val = borrowed_col_sort_val(
            &table.cols[scalar_pos],
            &table.arena,
            &table.dicts,
            slot,
            &mut inline_buf,
        );
        topk.push_candidate(
            slot,
            &acc_slots,
            |_| scalar_val,
            &empty_store,
            &mut table.reservation,
            base_bytes,
        )?;
    }

    let (winning_slots, winning_acc) =
        topk.finish_cancellable(&mut table.reservation, base_bytes, Some(cancel))?;
    let winners = WinningRows::try_from_table_slots(
        &table,
        &winning_slots,
        &winning_acc,
        pool,
        Some(cancel),
    )?;
    drop(winning_slots);
    drop(winning_acc);
    drop(table);
    Ok(Some(winners))
}

/// Shared immutable and mutable state threaded across recursive 8-way Pass-2
/// owner sub-partition splits.
struct BoundedOwnerSplitCtx<'a> {
    shards: &'a [CompositeGroupTable],
    spec: &'a FusedTwoPassTopKSpec,
    pool: &'a Arc<dyn MemoryPool>,
    cancel: &'a CancellationToken,
    owner_group_limit: usize,
    out_winners: Vec<WinningRows>,
    split_count: usize,
    max_observed_groups: usize,
    /// Test-only hook invoked once a recursive sub-partition (`split_depth >= 1`)
    /// has merged entries into a live bounded table (with live reservation held).
    #[cfg(test)]
    on_subpartition_live: Option<&'a dyn Fn(u8, usize)>,
}

/// Folds `ctx.shards` for recursive hash-bit sub-partition `(split_depth,
/// split_path)` into a bounded [`CompositeGroupTable`] (`<= owner_group_limit`
/// groups). When the sub-partition overflows `owner_group_limit`, drops the
/// partial table immediately and recursively splits 8-way on the next 3 hash
/// bits; returns [`DataFusionError::ResourcesExhausted`] if
/// [`MAX_OWNER_SPLIT_DEPTH`] is exhausted while still exceeding the ceiling.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, max-depth owner-bound
/// exhaustion, or memory exhaustion.
fn fold_bounded_owner_subpartition(
    ctx: &mut BoundedOwnerSplitCtx<'_>,
    split_depth: u8,
    split_path: u64,
) -> DataFusionResult<()> {
    check_cancelled(Some(ctx.cancel))?;
    let rider_kinds = ctx
        .shards
        .first()
        .map_or_else(|| Arc::from([]), |s| Arc::clone(&s.rider_kinds));
    let mut dst =
        CompositeGroupTable::try_new_with_riders(&ctx.spec.group_scan_cols, rider_kinds, ctx.pool)?;
    let enforce_limit = ctx.owner_group_limit.max(1);
    let mut overflowed = false;
    for src in ctx.shards {
        if src.is_empty() {
            continue;
        }
        if !dst.merge_filtered_bounded(
            src,
            split_depth,
            split_path,
            enforce_limit,
            Some(ctx.cancel),
        )? {
            overflowed = true;
            break;
        }
    }
    if overflowed {
        // Release the partial table and its reservation immediately before
        // recursing into 8 disjoint hash-bit sub-partitions or failing closed.
        drop(dst);
        if split_depth >= MAX_OWNER_SPLIT_DEPTH {
            return Err(DataFusionError::ResourcesExhausted(format!(
                "Pass-2 bounded owner merge exhausted max split depth ({MAX_OWNER_SPLIT_DEPTH}) \
                 while exceeding owner group ceiling ({enforce_limit})"
            )));
        }
        ctx.split_count = ctx.split_count.saturating_add(1);
        for sub in 0..OWNER_SPLIT_FANOUT {
            let next_path = (split_path << 3) | (sub as u64);
            fold_bounded_owner_subpartition(ctx, split_depth + 1, next_path)?;
        }
        return Ok(());
    }
    #[cfg(test)]
    if split_depth >= 1
        && !dst.is_empty()
        && let Some(hook) = ctx.on_subpartition_live
    {
        hook(split_depth, dst.len());
    }
    ctx.max_observed_groups = ctx.max_observed_groups.max(dst.len());
    if let Some(w) = extract_table_winners(dst, ctx.spec, ctx.pool, ctx.cancel)? {
        ctx.out_winners.push(w);
    }
    Ok(())
}

/// Reduces multiple sub-partition [`WinningRows`] into one compact
/// [`WinningRows`] of at most `offset + limit` rows via bounded
/// [`StreamingTopK`].
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or memory exhaustion.
fn reduce_owner_sub_winners(
    sub_winners: Vec<WinningRows>,
    spec: &FusedTwoPassTopKSpec,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<Option<WinningRows>> {
    if sub_winners.is_empty() {
        return Ok(None);
    }
    if sub_winners.len() == 1 {
        return Ok(sub_winners.into_iter().next());
    }
    let total_rows: usize = sub_winners.iter().map(WinningRows::len).sum();
    let retention = spec
        .admission_spec
        .offset()
        .saturating_add(spec.admission_spec.limit())
        .min(total_rows);
    if retention == 0 {
        return Ok(None);
    }

    let topk_spec = build_two_pass_topk_spec(spec, retention);
    let num_key_cols = spec.group_scan_cols.len();
    let aggs = [AggKind::CountStar];
    let mut topk_res = FusedReservation::new("FusedTwoPassTopK::owner_reduce", pool);
    let mut topk = StreamingTopK::<(usize, usize)>::try_new(
        &topk_spec,
        num_key_cols,
        &aggs,
        &mut topk_res,
        0,
    )?;
    let empty_store = StrStore::new(&[], &[]);
    let scalar_pos = spec.scalar_group_pos;
    let mut inline_buf = [0u8; INLINE_STR_MAX];
    let mut seen = 0usize;

    for (p_idx, winners) in sub_winners.iter().enumerate() {
        for row_idx in 0..winners.len() {
            if (seen & CANCEL_POLL_MASK) == 0 {
                check_cancelled(Some(cancel))?;
            }
            seen += 1;
            let acc_slots = [AccSlot {
                lo: winners.counts[row_idx],
                hi: 0,
            }];
            let scalar_val = borrowed_col_sort_val(
                &winners.cols[scalar_pos],
                &winners.arena,
                &winners.dicts,
                row_idx,
                &mut inline_buf,
            );
            topk.push_candidate(
                (p_idx, row_idx),
                &acc_slots,
                |_| scalar_val,
                &empty_store,
                &mut topk_res,
                0,
            )?;
        }
    }

    let (winning_refs, _winning_acc) = topk.finish_cancellable(&mut topk_res, 0, Some(cancel))?;
    let merged =
        WinningRows::try_from_winner_refs(&sub_winners, &winning_refs, pool, Some(cancel))?;
    drop(winning_refs);
    drop(topk_res);
    drop(sub_winners);
    Ok(Some(merged))
}

/// Merges one Pass-2 owner partition's worker shards with a bounded owner
/// group ceiling (`owner_group_limit`), triggering recursive 8-way hash-bit
/// splitting on overflow, feeding each completed table directly into bounded
/// [`StreamingTopK`] (`retention = offset + limit`), and dropping full group
/// tables immediately.
///
/// Returns `(winners, split_count, max_observed_groups)`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or memory exhaustion.
fn finalize_pass2_owner_partition_with_limit(
    mut shards: Vec<CompositeGroupTable>,
    spec: &FusedTwoPassTopKSpec,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
    owner_group_limit: usize,
) -> DataFusionResult<(Option<WinningRows>, usize, usize)> {
    let total_groups: usize = shards.iter().map(CompositeGroupTable::len).sum();
    if total_groups == 0 {
        return Ok((None, 0, 0));
    }

    // Fast path: combined groups fit within the owner ceiling without
    // splitting; reuse the largest worker shard in-place.
    if total_groups <= owner_group_limit {
        let best_idx = shards
            .iter()
            .enumerate()
            .max_by_key(|(_, s)| s.len())
            .map_or(0, |(idx, _)| idx);
        let mut dst = shards.swap_remove(best_idx);
        for src in shards {
            if !src.is_empty() {
                dst.merge_from(src, Some(cancel))?;
            }
        }
        let max_groups = dst.len();
        let winners = extract_table_winners(dst, spec, pool, cancel)?;
        return Ok((winners, 0, max_groups));
    }

    // Bounded path: fold through `fold_bounded_owner_subpartition`, splitting
    // 8-way on overflow so no merged owner table exceeds `owner_group_limit`.
    let mut split_ctx = BoundedOwnerSplitCtx {
        shards: &shards,
        spec,
        pool,
        cancel,
        owner_group_limit,
        out_winners: Vec::new(),
        split_count: 0,
        max_observed_groups: 0,
        #[cfg(test)]
        on_subpartition_live: None,
    };
    fold_bounded_owner_subpartition(&mut split_ctx, 0, 0)?;
    let BoundedOwnerSplitCtx {
        out_winners: sub_winners,
        split_count,
        max_observed_groups,
        ..
    } = split_ctx;
    drop(shards);
    let winners = reduce_owner_sub_winners(sub_winners, spec, pool, cancel)?;
    Ok((winners, split_count, max_observed_groups))
}

/// Merges one Pass-2 owner partition's worker shards under
/// [`DEFAULT_OWNER_MERGE_GROUP_LIMIT`], feeding completed tables directly into
/// bounded [`StreamingTopK`] and dropping full [`CompositeGroupTable`]s
/// immediately.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or memory exhaustion.
fn finalize_pass2_owner_partition(
    shards: Vec<CompositeGroupTable>,
    spec: Arc<FusedTwoPassTopKSpec>,
    pool: Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<Option<WinningRows>> {
    let (winners, _splits, _max_groups) = finalize_pass2_owner_partition_with_limit(
        shards,
        &spec,
        &pool,
        cancel,
        DEFAULT_OWNER_MERGE_GROUP_LIMIT,
    )?;
    Ok(winners)
}

/// Produces a zero-allocation [`BorrowedSortVal`] for `col` at group `slot`
/// without borrowing the full [`CompositeGroupTable`].
#[inline]
fn borrowed_col_sort_val<'a>(
    col: &'a CompactKeyCol,
    arena: &'a StringArena,
    dicts: &'a DictRegistry,
    slot: usize,
    inline_buf: &'a mut [u8; INLINE_STR_MAX],
) -> BorrowedSortVal<'a> {
    match col {
        CompactKeyCol::Int64(v) => BorrowedSortVal::I64(v[slot]),
        CompactKeyCol::UInt64(v) => BorrowedSortVal::U64(v[slot]),
        CompactKeyCol::Bool(v) => BorrowedSortVal::I64(v[slot].map(i64::from)),
        CompactKeyCol::Bytes(v) => {
            BorrowedSortVal::Slice(v[slot].map(|k| k.as_bytes(arena, dicts, inline_buf)))
        }
    }
}

/// Shared immutable configuration for Pass-2 parallel workers.
struct Pass2WorkerConfig {
    spec: Arc<FusedTwoPassTopKSpec>,
    rider_kinds: Arc<[RiderKind]>,
    object_store: Arc<dyn ObjectStore>,
    pool: Arc<dyn MemoryPool>,
    admission: Arc<CompactAdmitSet>,
    diag: Option<TwoPassDiagCounters>,
    substrate: TwoPassSubstrateMetrics,
}

/// Runs Pass 2 in parallel across [`MorselScheduler`] + `JoinSet` workers with
/// working-set-sized hash-partitioned worker shards, drops `admission`
/// immediately once scanning finishes, runs disjoint parallel bounded owner
/// merges (with recursive 8-way splitting on overflow) that feed directly into
/// bounded [`StreamingTopK`], and drops every full [`CompositeGroupTable`]
/// immediately after extracting its `<= offset + limit` [`WinningRows`].
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, scan/decode error, or memory
/// exhaustion after cancelling, aborting, and draining all sibling tasks.
async fn run_pass2_parallel_topk(
    shared: Arc<Pass2WorkerConfig>,
    cancel: Option<CancellationToken>,
    target_partitions: usize,
) -> DataFusionResult<Vec<WinningRows>> {
    let spec = Arc::clone(&shared.spec);
    let pool_owned = Arc::clone(&shared.pool);
    let pool = &pool_owned;
    let admitted_key_count = shared.admission.admitted_key_count();
    let num_group_cols = spec.group_scan_cols.len();
    let num_riders = spec.riders.len();
    let retention_bound = spec
        .admission_spec
        .offset()
        .saturating_add(spec.admission_spec.limit());

    let (num_partitions, worker_shards) = collect_parallel_morsel_workers(
        &spec.file_scan_config,
        target_partitions,
        pool,
        cancel.as_ref(),
        move |worker_count| {
            pass2_owner_partition_count(
                worker_count,
                admitted_key_count,
                num_group_cols,
                num_riders,
                retention_bound,
            )
        },
        |worker_idx, num_parts, seed, scheduler, worker_cancel| {
            let cfg = Arc::clone(&shared);
            async move {
                run_pass2_worker(worker_idx, num_parts, seed, scheduler, worker_cancel, cfg).await
            }
        },
    )
    .await?;

    // Pass-2 scanning is complete; drop `shared` (releasing `CompactAdmitSet`
    // and its Pass-1 reservation) BEFORE parallel owner merges and Top-K begin.
    drop(shared);

    if worker_shards.is_empty() {
        return Ok(Vec::new());
    }

    let mut buckets: Vec<Vec<CompositeGroupTable>> =
        (0..num_partitions).map(|_| Vec::new()).collect();
    for ws in worker_shards {
        for (p, shard) in ws.shards.into_iter().enumerate() {
            if !shard.is_empty() {
                buckets[p].push(shard);
            }
        }
    }

    let owner_tasks: Vec<_> = buckets
        .into_iter()
        .filter(|b| !b.is_empty())
        .map(|shards| {
            let spec_clone = Arc::clone(&spec);
            let pool_clone = Arc::clone(pool);
            move |tok: CancellationToken| {
                finalize_pass2_owner_partition(shards, spec_clone, pool_clone, &tok)
            }
        })
        .collect();

    let results = run_parallel_owner_tasks(owner_tasks, target_partitions, cancel.as_ref()).await?;
    Ok(results.into_iter().flatten().collect())
}

/// Per-worker mutable context passed through Pass-2 scan and scalar probing.
struct Pass2BatchCtx<'a> {
    spec: &'a FusedTwoPassTopKSpec,
    admission: &'a CompactAdmitSet,
    shards: &'a mut Pass2WorkerShards,
    /// Dedicated reservation for worker-local auxiliary buffers (`scratch`,
    /// `admitted_rows`, Vortex `take_indices`, and row probe vectors) kept
    /// independent of shard table reservations so table reconciliation never
    /// drops live aux charges.
    aux_reservation: &'a mut FusedReservation,
    scratch: &'a mut ScalarTileScratch,
    admitted_rows: &'a mut Vec<u32>,
    ctx: &'a mut ExecutionCtx,
    cancel: Option<&'a CancellationToken>,
    diag: Option<&'a TwoPassDiagCounters>,
}

impl Pass2BatchCtx<'_> {
    /// Returns the narrower scalar-probing context view without shard ownership.
    fn probe_ctx(&mut self) -> Pass2ScalarProbeCtx<'_> {
        Pass2ScalarProbeCtx {
            admission: self.admission,
            aux_reservation: self.aux_reservation,
            scratch: self.scratch,
            admitted_rows: self.admitted_rows,
            admitted_fixed: None,
            extra_fixed_bytes: 0,
            ctx: self.ctx,
            cancel: self.cancel,
        }
    }
}

/// Executes one Pass-2 worker starting from `seed` and draining remaining
/// morsels from `scheduler`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, scan/decode error, or memory
/// exhaustion.
async fn run_pass2_worker(
    worker_idx: usize,
    num_partitions: usize,
    seed: Morsel,
    scheduler: Arc<MorselScheduler>,
    cancel: CancellationToken,
    cfg: Arc<Pass2WorkerConfig>,
) -> DataFusionResult<Pass2WorkerShards> {
    let _overlap_guard = cfg.diag.as_ref().map(TwoPassDiagCounters::enter_worker);
    let mut shards = Pass2WorkerShards::try_new_with_riders(
        &cfg.spec.group_scan_cols,
        Arc::clone(&cfg.rider_kinds),
        num_partitions,
        &cfg.pool,
    )?;
    let mut aux_reservation = FusedReservation::new("FusedTwoPassTopK::pass2_aux", &cfg.pool);
    let mut scratch = ScalarTileScratch::default();
    let mut admitted_rows: Vec<u32> = Vec::new();
    let vx_session = cfg.spec.vortex_source.vortex_session().clone();
    let mut ctx = vx_session.create_execution_ctx();

    let mut w_files_opened = 0usize;
    let mut w_scans_built = 0usize;
    let mut w_segments_scanned = 0usize;
    let mut w_bytes_read = 0usize;
    let mut next_morsel = Some(seed);
    while let Some(morsel) = next_morsel {
        if cancel.is_cancelled() {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let morsel_units = morsel.units;
        w_files_opened = w_files_opened.saturating_add(1);
        w_scans_built = w_scans_built.saturating_add(1);
        w_bytes_read = w_bytes_read.saturating_add(file_scanned_bytes(&morsel.file));
        let open_fut = cfg.spec.vortex_source.open_scan_batches(
            Arc::clone(&cfg.object_store),
            &cfg.spec.file_scan_config,
            morsel.group_idx,
            morsel.file,
        )?;
        let mut batch_stream = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            res = open_fut => res?,
        };
        let mut morsel_batches = 0usize;
        loop {
            let next_item = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                item = batch_stream.next() => item,
            };
            let Some(item) = next_item else {
                break;
            };
            let scan_batch = item?;
            morsel_batches = morsel_batches.saturating_add(1);
            w_segments_scanned = w_segments_scanned.saturating_add(1);
            let mut batch_ctx = Pass2BatchCtx {
                spec: &cfg.spec,
                admission: &cfg.admission,
                shards: &mut shards,
                aux_reservation: &mut aux_reservation,
                scratch: &mut scratch,
                admitted_rows: &mut admitted_rows,
                ctx: &mut ctx,
                cancel: Some(&cancel),
                diag: cfg.diag.as_ref(),
            };
            consume_pass2_scan_batch(scan_batch, &mut batch_ctx)?;
        }
        if morsel_batches == 0 {
            scheduler.record_skipped_for_worker(worker_idx, morsel_units);
        }
        next_morsel = scheduler.next_for_worker(worker_idx);
    }

    cfg.substrate.files_opened.add(w_files_opened);
    cfg.substrate.scans_built.add(w_scans_built);
    cfg.substrate.segments_scanned.add(w_segments_scanned);
    cfg.substrate.bytes_read.add(w_bytes_read);

    drop(admitted_rows);
    drop(scratch);
    drop(aux_reservation);
    Ok(shards)
}

/// Pre-admits Pass-2 worker auxiliary buffers (`tile_scratch`, `admitted_rows`,
/// row probe vector, and owned/borrowed column-reference vectors) against
/// `aux_reservation` before allocating, returning the settled base byte count.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool refuses
/// the projected auxiliary buffer bytes.
fn pre_admit_pass2_aux(
    bctx: &mut Pass2BatchCtx<'_>,
    span_len: usize,
    include_tile_scratch: bool,
) -> DataFusionResult<usize> {
    let counts = (bctx.spec.group_scan_cols.len(), bctx.spec.riders.len());
    let mut pctx = bctx.probe_ctx();
    pre_admit_aux_buffers(&mut pctx, counts, span_len, include_tile_scratch)
}

/// Pre-admits worker auxiliary buffers (`tile_scratch`, `admitted_rows`, and
/// column-reference vectors) against `aux_reservation` before allocating.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool refuses
/// the projected auxiliary buffer bytes.
fn pre_admit_aux_buffers(
    pctx: &mut Pass2ScalarProbeCtx<'_>,
    col_counts: (usize, usize),
    span_len: usize,
    include_tile_scratch: bool,
) -> DataFusionResult<usize> {
    let (num_group_cols, num_riders) = col_counts;
    let cur_scratch = pctx.scratch.allocated_bytes();
    let tile_scratch_bytes = if include_tile_scratch
        && matches!(
            pctx.admission,
            CompactAdmitSet::I64(_) | CompactAdmitSet::U64(_)
        ) {
        cur_scratch.max(size_of::<PrimitiveTileScratch<i64>>())
    } else {
        cur_scratch
    };
    let next_admitted_cap = pctx.admitted_rows.capacity().max(span_len);
    let admitted_growing = next_admitted_cap > pctx.admitted_rows.capacity();
    let admitted_bytes = if admitted_growing {
        pctx.admitted_rows
            .capacity()
            .saturating_add(next_admitted_cap)
            .saturating_mul(size_of::<u32>())
    } else {
        next_admitted_cap.saturating_mul(size_of::<u32>())
    };
    let aux_vecs_bytes = num_group_cols
        .saturating_mul(
            size_of::<BorrowedKeyVal<'_>>()
                .saturating_add(size_of::<ArrayRef>())
                .saturating_add(size_of::<&dyn Array>()),
        )
        .saturating_add(num_riders.saturating_mul(
            size_of::<Option<Pass2RiderCol>>().saturating_add(size_of::<Option<&dyn Array>>()),
        ));
    let fixed_bytes = pctx
        .admitted_fixed_capacity_bytes()
        .saturating_add(pctx.extra_fixed_bytes);
    let peak = tile_scratch_bytes
        .saturating_add(admitted_bytes)
        .saturating_add(fixed_bytes)
        .saturating_add(aux_vecs_bytes);
    pctx.aux_reservation.sync(peak)?;
    if admitted_growing {
        pctx.admitted_rows
            .reserve_exact(next_admitted_cap - pctx.admitted_rows.len());
    }
    let settled = tile_scratch_bytes
        .saturating_add(pctx.admitted_rows.capacity().saturating_mul(size_of::<u32>()))
        .saturating_add(fixed_bytes)
        .saturating_add(aux_vecs_bytes);
    if admitted_growing {
        pctx.aux_reservation.sync_exact(settled)?;
    }
    Ok(settled)
}

/// Returns `true` when `dt` is a variable-length string or binary Arrow type.
#[inline]
fn is_varlen_arrow_type(dt: &DataType) -> bool {
    matches!(
        dt,
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    )
}

/// Consumes an already-decoded Pass-2 Arrow [`RecordBatch`], filtering rows by
/// `bctx.admission` before aggregating surviving groups.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn consume_pass2_arrow_batch(
    rb: &RecordBatch,
    scalar_scan_col: usize,
    bctx: &mut Pass2BatchCtx<'_>,
) -> DataFusionResult<()> {
    let num_rows = rb.num_rows();
    if num_rows == 0 {
        return Ok(());
    }
    bctx.admitted_rows.clear();
    let _base_aux = pre_admit_pass2_aux(bctx, num_rows, false)?;
    collect_admitted_rows_arrow(
        rb.column(scalar_scan_col).as_ref(),
        None,
        bctx.admission,
        bctx.admitted_rows,
        bctx.cancel,
    )?;
    if let Some(d) = bctx.diag {
        // Direct Arrow batches already carry decoded composite columns,
        // so count all rows as decoded and zero as rejected before decode.
        d.pass2_decoded_composite_rows.add(num_rows);
        d.generic_decode_spans.add(1);
    }
    if bctx.admitted_rows.is_empty() {
        return Ok(());
    }
    if bctx.spec.group_computed_cols.iter().any(Option::is_some) {
        return consume_pass2_arrow_batch_computed(rb, bctx);
    }
    let group_arrays: Vec<&dyn Array> = bctx
        .spec
        .group_scan_cols
        .iter()
        .map(|&(scan_col, _)| rb.column(scan_col).as_ref())
        .collect();
    let rider_arrays: Vec<Option<&dyn Array>> = bctx
        .spec
        .riders
        .iter()
        .map(|r| r.col_idx.map(|scan_col| rb.column(scan_col).as_ref()))
        .collect();
    if let Some(d) = bctx.diag
        && group_arrays
            .iter()
            .any(|arr| is_varlen_arrow_type(arr.data_type()))
    {
        d.full_string_fallback_rows.add(bctx.admitted_rows.len());
    }
    aggregate_admitted_arrow_rows(
        &group_arrays,
        &rider_arrays,
        None,
        bctx.admitted_rows,
        bctx.shards,
        bctx.cancel,
    )
}

/// Evaluates computed group expressions ONLY on `bctx.admitted_rows` for an
/// Arrow Pass-2 [`RecordBatch`] and aggregates the surviving compacted rows.
fn consume_pass2_arrow_batch_computed(
    rb: &RecordBatch,
    bctx: &mut Pass2BatchCtx<'_>,
) -> DataFusionResult<()> {
    let take_idx = UInt32Array::from(bctx.admitted_rows.clone());
    let surviving = bctx.admitted_rows.len();
    let mut owned_groups: Vec<ArrayRef> = Vec::with_capacity(bctx.spec.group_scan_cols.len());
    for (pos, &(scan_col, _)) in bctx.spec.group_scan_cols.iter().enumerate() {
        let taken = arrow::compute::take(rb.column(scan_col).as_ref(), &take_idx, None)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
        let final_arr = if let Some(comp) = bctx.spec.group_computed_col(pos) {
            eval_computed_group_arrow(comp, &taken)?
        } else {
            taken
        };
        owned_groups.push(final_arr);
    }
    let mut owned_riders: Vec<Option<ArrayRef>> = Vec::with_capacity(bctx.spec.riders.len());
    for r in &bctx.spec.riders {
        owned_riders.push(match r.col_idx {
            Some(scan_col) => Some(
                arrow::compute::take(rb.column(scan_col).as_ref(), &take_idx, None)
                    .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?,
            ),
            None => None,
        });
    }
    let group_arrays: Vec<&dyn Array> = owned_groups.iter().map(Arc::as_ref).collect();
    let rider_arrays: Vec<Option<&dyn Array>> =
        owned_riders.iter().map(|o| o.as_deref()).collect();
    if let Some(d) = bctx.diag
        && group_arrays
            .iter()
            .any(|arr| is_varlen_arrow_type(arr.data_type()))
    {
        d.full_string_fallback_rows.add(surviving);
    }
    let seq_rows: Vec<u32> = (0..u32::try_from(surviving).unwrap_or(u32::MAX)).collect();
    aggregate_admitted_arrow_rows(
        &group_arrays,
        &rider_arrays,
        None,
        &seq_rows,
        bctx.shards,
        bctx.cancel,
    )
}

/// Evaluates one proven-infallible computed group expression onto a compacted
/// Pass-2 surviving-rows Arrow array, using [`TwoPassComputedKernel`] when applicable.
fn eval_computed_group_arrow(
    comp: &TwoPassComputedGroupCol,
    input_arr: &ArrayRef,
) -> DataFusionResult<ArrayRef> {
    if let Some(kernel) = comp.native_kernel
        && let Some(out) = try_eval_native_computed_group(kernel, input_arr, &comp.output_dt)
    {
        return Ok(out);
    }
    let len = input_arr.len();
    let batch = RecordBatch::try_new(Arc::clone(&comp.input_schema), vec![Arc::clone(input_arr)])?;
    comp.expr.evaluate(&batch)?.into_array(len)
}

/// Evaluates [`TwoPassComputedKernel`] natively over surviving `Int32`/`Int64`/
/// `TimestampSecond` arrays without constructing a `RecordBatch`.
fn try_eval_native_computed_group(
    kernel: TwoPassComputedKernel,
    input_arr: &ArrayRef,
    output_dt: &DataType,
) -> Option<ArrayRef> {
    match kernel {
        TwoPassComputedKernel::TimestampSecondsPart { unit_sec, modulus } => {
            let eval = |secs: i64| -> i32 {
                i32::try_from(secs.div_euclid(unit_sec).rem_euclid(modulus))
                    .unwrap_or_default()
            };
            let vals_i32: Vec<i32> = if let Some(a) = input_arr.as_any().downcast_ref::<Int32Array>()
            {
                a.values().iter().map(|&v| eval(i64::from(v))).collect()
            } else if let Some(a) = input_arr.as_any().downcast_ref::<Int64Array>() {
                a.values().iter().map(|&v| eval(v)).collect()
            } else {
                let a = input_arr.as_any().downcast_ref::<TimestampSecondArray>()?;
                a.values().iter().map(|&v| eval(v)).collect()
            };
            let nulls = input_arr.nulls().cloned();
            match output_dt {
                DataType::Int32 => Some(Arc::new(Int32Array::new(vals_i32.into(), nulls))),
                DataType::Int64 => Some(Arc::new(Int64Array::new(
                    vals_i32.into_iter().map(i64::from).collect(),
                    nulls,
                ))),
                DataType::Float64 => Some(Arc::new(Float64Array::new(
                    vals_i32.into_iter().map(f64::from).collect(),
                    nulls,
                ))),
                _ => None,
            }
        }
        TwoPassComputedKernel::TimestampSecondsTrunc { step_sec } => {
            if !matches!(output_dt, DataType::Timestamp(TimeUnit::Second, None)) {
                return None;
            }
            let eval = |secs: i64| -> i64 { secs.div_euclid(step_sec).saturating_mul(step_sec) };
            let vals_i64: Vec<i64> = if let Some(a) = input_arr.as_any().downcast_ref::<Int32Array>()
            {
                a.values().iter().map(|&v| eval(i64::from(v))).collect()
            } else if let Some(a) = input_arr.as_any().downcast_ref::<Int64Array>() {
                a.values().iter().map(|&v| eval(v)).collect()
            } else {
                let a = input_arr.as_any().downcast_ref::<TimestampSecondArray>()?;
                a.values().iter().map(|&v| eval(v)).collect()
            };
            Some(Arc::new(TimestampSecondArray::new(
                vals_i64.into(),
                input_arr.nulls().cloned(),
            )))
        }
    }
}

/// Decodes Pass-2 group columns for surviving rows of `struct_arr` over
/// `base_span`, preserving zero-copy Vortex dictionary slices and returning
/// `(col_inputs, reused_full_scalar)`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on Vortex/Arrow decode failure or memory
/// exhaustion.
fn decode_pass2_group_cols(
    struct_arr: &StructArray,
    base_span: std::ops::Range<usize>,
    scalar_arrow: Option<&ArrayRef>,
    take_indices: Option<&VortexArrayRef>,
    bctx: &mut Pass2BatchCtx<'_>,
) -> DataFusionResult<(Vec<Pass2ColData>, bool)> {
    let base_off = base_span.start;
    let base_len = base_span.len();
    let use_take = take_indices.is_some();
    let surviving = bctx.admitted_rows.len();
    let mut col_inputs: Vec<Pass2ColData> = Vec::with_capacity(bctx.spec.group_scan_cols.len());
    let mut reused_full_scalar = false;
    let mut saw_full_string_fallback = false;

    for (pos, &(scan_col, _)) in bctx.spec.group_scan_cols.iter().enumerate() {
        let comp_opt = bctx.spec.group_computed_col(pos);
        if comp_opt.is_none()
            && pos == bctx.spec.scalar_group_pos
            && let Some(arr) = scalar_arrow
        {
            col_inputs.push(Pass2ColData::Arrow(Arc::clone(arr)));
            reused_full_scalar = use_take;
            continue;
        }
        let field_arr = struct_arr.unmasked_field(scan_col);
        let sliced = if base_off == 0 && base_len == field_arr.len() {
            field_arr.clone()
        } else {
            field_arr
                .slice(base_off..base_off + base_len)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        };
        if comp_opt.is_none() {
            let unwrapped = unwrap_shared(sliced.clone());
            if let Some(dict_arr) = unwrapped.as_opt::<Dict>()
                && let Some(dict_slice) =
                    resolve_pass2_dict_values_slice(dict_arr.values(), bctx.ctx)?
            {
                let codes_arr = dict_arr.codes().clone();
                let target_codes = if let Some(idx_arr) = take_indices {
                    codes_arr
                        .take(idx_arr.clone())
                        .map_err(|e| DataFusionError::External(Box::new(e)))?
                } else {
                    codes_arr
                };
                let arrow_codes = target_codes
                    .execute_arrow(None, bctx.ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                let dict_slot = bctx.shards.register_worker_dict(dict_slice)?;
                col_inputs.push(Pass2ColData::Dict {
                    codes: arrow_codes,
                    dict_slot,
                });
                continue;
            }
        }
        let target = if let Some(idx_arr) = take_indices {
            sliced
                .take(idx_arr.clone())
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        } else {
            sliced
        };
        let mut arrow_col = target
            .execute_arrow(None, bctx.ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        if let Some(comp) = comp_opt {
            arrow_col = eval_computed_group_arrow(comp, &arrow_col)?;
        }
        if is_varlen_arrow_type(arrow_col.data_type()) {
            saw_full_string_fallback = true;
        }
        col_inputs.push(Pass2ColData::Arrow(arrow_col));
    }
    if saw_full_string_fallback && let Some(d) = bctx.diag {
        d.full_string_fallback_rows.add(surviving);
    }
    Ok((col_inputs, reused_full_scalar))
}

/// Decodes Pass-2 scalar rider columns for surviving rows of `struct_arr` over
/// `base_span`, reusing already-decoded Arrow group or rider columns when they
/// share a `scan_col`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on Vortex/Arrow decode failure.
fn decode_pass2_rider_cols(
    struct_arr: &StructArray,
    base_span: std::ops::Range<usize>,
    col_inputs: &[Pass2ColData],
    reused_full_scalar: bool,
    take_indices: Option<&VortexArrayRef>,
    bctx: &mut Pass2BatchCtx<'_>,
) -> DataFusionResult<Vec<Option<Pass2RiderCol>>> {
    let base_off = base_span.start;
    let base_len = base_span.len();
    let use_take = take_indices.is_some();
    let mut rider_cols: Vec<Option<Pass2RiderCol>> = Vec::with_capacity(bctx.spec.riders.len());
    for (r_idx, rider) in bctx.spec.riders.iter().enumerate() {
        let Some(scan_col) = rider.col_idx else {
            rider_cols.push(None);
            continue;
        };
        if let Some(prev) =
            bctx.spec.riders[..r_idx]
                .iter()
                .enumerate()
                .find_map(|(prev_idx, prev_r)| {
                    (prev_r.col_idx == Some(scan_col))
                        .then(|| rider_cols[prev_idx].as_ref())
                        .flatten()
                })
        {
            rider_cols.push(Some(prev.clone()));
            continue;
        }
        if let Some((g_pos, Pass2ColData::Arrow(arr))) = bctx
            .spec
            .group_scan_cols
            .iter()
            .enumerate()
            .find_map(|(pos, &(g_col, _))| {
                (g_col == scan_col && bctx.spec.group_computed_col(pos).is_none())
                    .then(|| (pos, &col_inputs[pos]))
            })
        {
            let is_full_span =
                !use_take || (reused_full_scalar && g_pos == bctx.spec.scalar_group_pos);
            rider_cols.push(Some(Pass2RiderCol {
                array: Arc::clone(arr),
                is_full_span,
            }));
            continue;
        }
        let field_arr = struct_arr.unmasked_field(scan_col);
        let sliced = if base_off == 0 && base_len == field_arr.len() {
            field_arr.clone()
        } else {
            field_arr
                .slice(base_off..base_off + base_len)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        };
        let target = if let Some(idx_arr) = take_indices {
            sliced
                .take(idx_arr.clone())
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        } else {
            sliced
        };
        let arrow_col = target
            .execute_arrow(None, bctx.ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        rider_cols.push(Some(Pass2RiderCol {
            array: arrow_col,
            is_full_span: !use_take,
        }));
    }
    Ok(rider_cols)
}

/// Decodes surviving composite group and rider columns for `span` (using
/// Vortex `take` when only a subset of rows survived) and aggregates them into
/// `bctx.shards`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn decode_and_aggregate_pass2_span(
    struct_arr: &StructArray,
    span: std::ops::Range<usize>,
    base_aux: usize,
    scalar_arrow: Option<&ArrayRef>,
    ancestor_mask: Option<&vortex::mask::Mask>,
    bctx: &mut Pass2BatchCtx<'_>,
) -> DataFusionResult<()> {
    let surviving = bctx.admitted_rows.len();
    let use_take = surviving < span.len();
    let take_bytes = if use_take {
        surviving.saturating_mul(size_of::<u32>())
    } else {
        0
    };
    if take_bytes > 0 {
        bctx.aux_reservation
            .sync(base_aux.saturating_add(take_bytes))?;
    }
    let take_indices: Option<VortexArrayRef> = use_take
        .then(|| PrimitiveArray::from_iter(bctx.admitted_rows.iter().copied()).into_array());

    let (col_inputs, reused_full_scalar) = decode_pass2_group_cols(
        struct_arr,
        span.clone(),
        scalar_arrow,
        take_indices.as_ref(),
        bctx,
    )?;
    let rider_cols = decode_pass2_rider_cols(
        struct_arr,
        span,
        &col_inputs,
        reused_full_scalar,
        take_indices.as_ref(),
        bctx,
    )?;

    drop(take_indices);
    if take_bytes > 0 {
        bctx.aux_reservation.sync_exact(base_aux)?;
    }

    if use_take {
        aggregate_taken_pass2_cols(
            &col_inputs,
            &rider_cols,
            reused_full_scalar.then_some(bctx.spec.scalar_group_pos),
            ancestor_mask,
            bctx.admitted_rows,
            bctx.shards,
            bctx.cancel,
        )
    } else {
        aggregate_admitted_pass2_cols(
            &col_inputs,
            &rider_cols,
            ancestor_mask,
            bctx.admitted_rows,
            bctx.shards,
            bctx.cancel,
        )
    }
}

/// Consumes one peeled Vortex struct span in Pass 2: probes only the scalar
/// column first, short-circuits on zero survivors, and decodes only surviving
/// rows of composite group and rider columns via Vortex `take`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn consume_pass2_vortex_span(
    leaf: VortexArrayRef,
    base_off: usize,
    base_len: usize,
    scalar_scan_col: usize,
    bctx: &mut Pass2BatchCtx<'_>,
) -> DataFusionResult<()> {
    check_cancelled(bctx.cancel)?;
    let struct_arr = leaf
        .execute::<StructArray>(bctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let struct_validity = struct_arr
        .as_ref()
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let base_ancestor = if base_off == 0 && base_len == struct_arr.len() {
        struct_validity
    } else {
        slice_validity(&struct_validity, base_off, base_len)?
    };

    bctx.admitted_rows.clear();
    let base_aux = pre_admit_pass2_aux(bctx, base_len, true)?;
    let (scalar_arrow, _) = {
        let mut pctx = bctx.probe_ctx();
        probe_vortex_scalar_column(
            struct_arr.unmasked_field(scalar_scan_col),
            base_off,
            base_len,
            &base_ancestor,
            &mut pctx,
        )?
    };

    let surviving = bctx.admitted_rows.len();
    let rejected = base_len.saturating_sub(surviving);
    if let Some(d) = bctx.diag
        && rejected > 0
    {
        d.pass2_rejected_before_decode.add(rejected);
    }
    if surviving == 0 {
        return Ok(());
    }
    if let Some(d) = bctx.diag {
        d.pass2_decoded_composite_rows.add(surviving);
    }

    let ancestor_mask = match &base_ancestor {
        Validity::NonNullable | Validity::AllValid => None,
        _ => Some(
            base_ancestor
                .execute_mask(base_len, bctx.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?,
        ),
    };

    decode_and_aggregate_pass2_span(
        &struct_arr,
        base_off..base_off + base_len,
        base_aux,
        scalar_arrow.as_ref(),
        ancestor_mask.as_ref(),
        bctx,
    )
}

/// Consumes one Pass-2 scan batch: probes ONLY the scalar column first,
/// short-circuits zero-survivor spans without decoding any composite column,
/// and decodes ONLY surviving rows of composite columns via Vortex `take` on
/// mixed spans so rejected rows are NEVER decoded into Arrow composite strings.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn consume_pass2_scan_batch(
    batch: VortexScanBatch,
    bctx: &mut Pass2BatchCtx<'_>,
) -> DataFusionResult<()> {
    let (scalar_scan_col, _) = bctx.spec.group_scan_cols[bctx.spec.scalar_group_pos];
    match batch {
        VortexScanBatch::Arrow(rb) => consume_pass2_arrow_batch(&rb, scalar_scan_col, bctx),
        VortexScanBatch::Vortex(chunk) => {
            if chunk.is_empty() {
                return Ok(());
            }
            let mut outer_spans = Vec::new();
            peel_chunked_and_slice(&chunk, 0, chunk.len(), 0, &mut outer_spans);
            for (leaf, base_off, base_len, _) in outer_spans {
                if base_len == 0 {
                    continue;
                }
                consume_pass2_vortex_span(leaf, base_off, base_len, scalar_scan_col, bctx)?;
            }
            Ok(())
        }
    }
}
