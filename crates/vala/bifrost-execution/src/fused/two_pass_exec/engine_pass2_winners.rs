// Engine Pass-2 winner resolution and Arrow output staging, included from
// `engine_pass2.rs`.

/// Resolves a packed string representative word for a winning record, checking
/// byte equality against the stored `[fp_lo, fp_hi]` 128-bit fingerprint, and
/// admits the owned copy's capacity into `res` before allocating it.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on a missing representative slot or
/// fingerprint mismatch, and [`DataFusionError::ResourcesExhausted`] when
/// `res` refuses the copy; a refused copy is never allocated.
fn resolve_winning_bytes_verified(
    layout: &EnginePass2Layout,
    worker_parts: &[Vec<TextPart>],
    rec: &[u64],
    res: &mut FusedReservation,
) -> DataFusionResult<Option<Vec<u8>>> {
    let Some(str_pos) = layout.str_col_pos else {
        return Ok(None);
    };
    if layout.key_is_null(rec, str_pos) {
        return Ok(None);
    }
    let rep_word = layout.record_min_code(rec).ok_or_else(|| {
        DataFusionError::Internal("engine pass2 missing MinCode representative slot".to_owned())
    })?;
    let info = &layout.cols_by_orig_pos[str_pos];
    let expected_fp = [rec[info.key_word], rec[info.key_word + 1]];
    let bytes = with_resolved_rep_bytes(worker_parts, rep_word, |bs| {
        if fp128_bytes(bs) != expected_fp {
            return Err(DataFusionError::Internal(
                "resolved string bytes mismatch stored 128-bit fingerprint".to_owned(),
            ));
        }
        res.try_grow(bs.len())?;
        let mut copy = Vec::new();
        copy.try_reserve_exact(bs.len()).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!("winner bytes alloc failed: {e}"))
        })?;
        res.try_grow(copy.capacity() - bs.len())?;
        copy.extend_from_slice(bs);
        Ok(copy)
    })?;
    Ok(Some(bytes))
}

/// Converts a single engine rider accumulator slot from folded record `rec`
/// into a [`RiderState`] compatible with [`emit_rider_column`].
fn decode_engine_rider_state(
    desc: &RecordDesc,
    slot_info: &EngineRiderSlot,
    rec: &[u64],
) -> DataFusionResult<RiderState> {
    let s_off = desc.slots[slot_info.slot_idx].offset;
    let valid = record_valid(desc, rec, slot_info.slot_idx);
    match &slot_info.kind {
        RiderKind::CountStar | RiderKind::Count { .. } => {
            let v = if valid {
                i64::from_ne_bytes((rec[s_off] & !MOVING_BIT).to_ne_bytes())
            } else {
                0
            };
            Ok(RiderState::Count(v))
        }
        RiderKind::Sum { output_type, .. } => match output_type {
            DataType::UInt64 => Ok(RiderState::SumU64 {
                sum: rec[s_off],
                has_value: valid,
            }),
            DataType::Float64 => Ok(RiderState::SumF64 {
                sum: f64::from_bits(rec[s_off]),
                has_value: valid,
            }),
            _ => Ok(RiderState::SumI64 {
                sum: i64::from_ne_bytes(rec[s_off].to_ne_bytes()),
                has_value: valid,
            }),
        },
        RiderKind::Avg { .. } => Ok(RiderState::Avg {
            sum: if valid {
                f64::from_bits(rec[s_off])
            } else {
                0.0
            },
            count: if valid { rec[s_off + 1] } else { 0 },
        }),
        RiderKind::Min { .. } => match slot_info.slot_kind {
            SlotKind::MinI64 => Ok(RiderState::MinI64 {
                value: i64::from_ne_bytes(rec[s_off].to_ne_bytes()),
                has_value: valid,
            }),
            SlotKind::MinU64 => Ok(RiderState::MinU64 {
                value: rec[s_off],
                has_value: valid,
            }),
            SlotKind::MinF64 => Ok(RiderState::MinF64 {
                value: f64::from_bits(rec[s_off]),
                has_value: valid,
            }),
            other => Err(DataFusionError::Internal(format!(
                "unexpected MIN slot kind {other:?}"
            ))),
        },
        RiderKind::Max { .. } => match slot_info.slot_kind {
            SlotKind::MaxI64 => Ok(RiderState::MaxI64 {
                value: i64::from_ne_bytes(rec[s_off].to_ne_bytes()),
                has_value: valid,
            }),
            SlotKind::MaxU64 => Ok(RiderState::MaxU64 {
                value: rec[s_off],
                has_value: valid,
            }),
            SlotKind::MaxF64 => Ok(RiderState::MaxF64 {
                value: f64::from_bits(rec[s_off]),
                has_value: valid,
            }),
            other => Err(DataFusionError::Internal(format!(
                "unexpected MAX slot kind {other:?}"
            ))),
        },
    }
}

/// Resolved winning row indices into [`EngineCandidateBuf`] paired with their
/// optional materialized string bytes, with both entry metadata and retained
/// string allocations governed by [`FusedReservation`].
struct ResolvedWinners {
    cands: EngineCandidateBuf,
    entries: Vec<(usize, Option<Vec<u8>>)>,
    /// Charge for `entries` and its string copies; held until the winners drop.
    _res: FusedReservation,
}

/// Allocates and populates `(cand_idx, Option<bytes>)` across `range`, charging
/// vector capacity and each resolved string copy under `res` before
/// allocating it.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] when `res` refuses the
/// entry vector or a string copy, and propagates resolution errors.
fn collect_winner_entries(
    layout: &EnginePass2Layout,
    worker_parts: &[Vec<TextPart>],
    cands: &EngineCandidateBuf,
    range: std::ops::Range<usize>,
    res: &mut FusedReservation,
) -> DataFusionResult<Vec<(usize, Option<Vec<u8>>)>> {
    let count = range.len();
    let entry_bytes = size_of::<(usize, Option<Vec<u8>>)>();
    res.try_grow(count.saturating_mul(entry_bytes))?;
    let mut entries = Vec::new();
    entries.try_reserve_exact(count).map_err(|e| {
        DataFusionError::ResourcesExhausted(format!("winner entries alloc failed: {e}"))
    })?;
    res.try_grow((entries.capacity() - count).saturating_mul(entry_bytes))?;
    for i in range {
        let bytes = resolve_winning_bytes_verified(layout, worker_parts, cands.row(i), res)?;
        entries.push((i, bytes));
    }
    Ok(entries)
}

/// Breaks remaining boundary ties lexically when the secondary scalar key is a
/// [`EngineGroupKind::Bytes`] column, resolving strings for candidates as needed.
fn resolve_final_winners_slice(
    layout: &EnginePass2Layout,
    secondary_order: SecondaryScalarOrder,
    retention: usize,
    offset: usize,
    worker_parts: &[Vec<TextPart>],
    mut all_candidates: EngineCandidateBuf,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<ResolvedWinners> {
    let mut res = FusedReservation::new("FusedTwoPassTopK::resolved_winners", pool);
    let need_byte_ties =
        layout.scalar_is_bytes && !matches!(secondary_order, SecondaryScalarOrder::Unspecified);
    all_candidates.prune(layout, secondary_order, retention, need_byte_ties)?;
    if offset >= all_candidates.len() {
        return Ok(ResolvedWinners {
            cands: all_candidates,
            entries: Vec::new(),
            _res: res,
        });
    }
    if !need_byte_ties {
        let slice_end = all_candidates.len().min(retention);
        let entries = collect_winner_entries(
            layout,
            worker_parts,
            &all_candidates,
            offset..slice_end,
            &mut res,
        )?;
        return Ok(ResolvedWinners {
            cands: all_candidates,
            entries,
            _res: res,
        });
    }

    let (desc, nulls_first) = match secondary_order {
        SecondaryScalarOrder::Asc { nulls_first } => (false, nulls_first),
        SecondaryScalarOrder::Desc { nulls_first } => (true, nulls_first),
        SecondaryScalarOrder::Unspecified => unreachable!(),
    };
    let mut with_bytes = collect_winner_entries(
        layout,
        worker_parts,
        &all_candidates,
        0..all_candidates.len(),
        &mut res,
    )?;
    with_bytes.sort_unstable_by(|(ia, ba), (ib, bb)| {
        let c_ord = layout
            .record_count(all_candidates.row(*ib))
            .cmp(&layout.record_count(all_candidates.row(*ia)));
        if c_ord != Ordering::Equal {
            return c_ord;
        }
        match (ba.as_deref(), bb.as_deref()) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => {
                if nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (Some(_), None) => {
                if nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (Some(sa), Some(sb)) => {
                if desc {
                    sa.cmp(sb).reverse()
                } else {
                    sa.cmp(sb)
                }
            }
        }
    });
    let keep_n = with_bytes.len().min(retention).saturating_sub(offset);
    let mut entries = Vec::new();
    res.try_grow(keep_n.saturating_mul(size_of::<(usize, Option<Vec<u8>>)>()))?;
    entries.try_reserve_exact(keep_n).map_err(|e| {
        DataFusionError::ResourcesExhausted(format!("winner slice alloc failed: {e}"))
    })?;
    entries.extend(with_bytes.into_iter().skip(offset).take(keep_n));
    let kept_str: usize = entries
        .iter()
        .filter_map(|(_, b)| b.as_ref().map(Vec::capacity))
        .sum();
    let kept_vec = entries
        .capacity()
        .saturating_mul(size_of::<(usize, Option<Vec<u8>>)>());
    res.sync_exact(kept_vec.saturating_add(kept_str))?;
    Ok(ResolvedWinners {
        cands: all_candidates,
        entries,
        _res: res,
    })
}

/// Converts resolved [`ResolvedWinners`] rows into a single [`WinningRows`]
/// container and emits the final Arrow [`RecordBatch`] under
/// `output_reservation`.
///
/// The [`WinningRows`] staging (key columns, counts, riders, string arena),
/// the emit index vector, and the estimated Arrow output are each admitted
/// before allocation while the resolved winners stay charged, so the
/// combined footprint of every simultaneously live owner is governed.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] when the pool refuses any
/// of those footprints (nothing stays charged on refusal), and propagates
/// key decoding or Arrow construction errors.
fn build_engine_winning_output(
    spec: &FusedTwoPassTopKSpec,
    layout: &EnginePass2Layout,
    winners: ResolvedWinners,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<(RecordBatch, Option<FusedReservation>)> {
    if winners.entries.is_empty() {
        return Ok((
            RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
            None,
        ));
    }
    let n = winners.entries.len();
    let families = spec
        .group_scan_cols
        .iter()
        .map(|(_, dt)| ScalarKeyFamily::from_data_type(dt))
        .collect::<DataFusionResult<Vec<_>>>()?;
    let total_oob_bytes: usize = winners
        .entries
        .iter()
        .filter_map(|(_, b)| b.as_ref().map(Vec::len).filter(|&len| len > INLINE_STR_MAX))
        .sum();
    let num_riders = layout.rider_slots.len();
    let col_bytes: usize = families
        .iter()
        .map(|&fam| n.saturating_mul(CompactKeyCol::with_capacity(fam, 0).elem_bytes()))
        .sum();
    let row_bytes = size_of::<u64>() + num_riders * size_of::<RiderState>();
    let dir_bytes = families.len() * size_of::<CompactKeyCol>();
    let mut staging = FusedReservation::new("FusedTwoPassTopK::engine_winners", pool);
    staging.sync(col_bytes + dir_bytes + n.saturating_mul(row_bytes) + total_oob_bytes)?;
    let mut cols: Vec<CompactKeyCol> = families
        .into_iter()
        .map(|fam| CompactKeyCol::with_capacity(fam, n))
        .collect();
    let mut arena = StringArena::with_capacity(total_oob_bytes);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut counts = Vec::with_capacity(n);
    let mut riders = Vec::with_capacity(n.saturating_mul(num_riders));

    for &(idx, ref resolved_bytes) in &winners.entries {
        let rec = winners.cands.row(idx);
        counts.push(layout.record_count(rec));
        for (orig_pos, info) in layout.cols_by_orig_pos.iter().enumerate() {
            let is_null = layout.key_is_null(rec, orig_pos);
            match (&mut cols[orig_pos], info.kind) {
                (CompactKeyCol::Int64(v), EngineGroupKind::SignedI64) => {
                    v.push(
                        (!is_null).then(|| i64::from_ne_bytes(rec[info.key_word].to_ne_bytes())),
                    );
                }
                (CompactKeyCol::UInt64(v), EngineGroupKind::UnsignedU64) => {
                    v.push((!is_null).then_some(rec[info.key_word]));
                }
                (CompactKeyCol::Bool(v), EngineGroupKind::Boolean) => {
                    v.push((!is_null).then_some(rec[info.key_word] != 0));
                }
                (CompactKeyCol::Bytes(v), EngineGroupKind::Bytes) => {
                    if is_null {
                        v.push(None);
                    } else {
                        let bs = resolved_bytes.as_deref().ok_or_else(|| {
                            DataFusionError::Internal(
                                "missing resolved bytes for non-null Bytes key".to_owned(),
                            )
                        })?;
                        let hk = HashedStringKey::from_bytes(bs, &mut arena, &hasher);
                        v.push(Some(CompactBytesKey::Arena(hk)));
                    }
                }
                _ => {
                    return Err(DataFusionError::Internal(
                        "mismatched CompactKeyCol and EngineGroupKind".to_owned(),
                    ));
                }
            }
        }
        for r_slot in &layout.rider_slots {
            riders.push(decode_engine_rider_state(&layout.record_desc, r_slot, rec)?);
        }
    }

    let mut winning_rows = WinningRows {
        cols,
        counts,
        riders,
        num_riders,
        arena,
        dicts: DictRegistry::default(),
        reservation: staging,
    };
    let staged = winning_rows.allocated_bytes();
    winning_rows.reservation.sync_exact(staged)?;
    let mut output_reservation = FusedReservation::new("FusedTwoPassTopK::output", pool);
    output_reservation.sync_exact(n.saturating_mul(size_of::<usize>()))?;
    let slice_indices: Vec<usize> = (0..n).collect();
    output_reservation.try_grow(winning_rows.estimate_emit_bytes(spec, &slice_indices))?;
    let batch = emit_winning_rows_batch(spec, &winning_rows, &slice_indices)?;
    drop(slice_indices);
    output_reservation.shrink_up_to(n.saturating_mul(size_of::<usize>()));
    drop((winning_rows, winners));
    Ok((batch, Some(output_reservation)))
}
