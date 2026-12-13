/// Executed integer/decimal stats column for zero-`Vec` per-zone indexing.
enum ExecutedIntCol {
    /// Executed primitive integer array + validity mask.
    Primitive(PrimitiveArray, Mask),
    /// Executed decimal array + validity mask.
    Decimal(DecimalArray, Mask),
}

impl ExecutedIntCol {
    /// Executes `arr` once into a typed integer/decimal column for direct
    /// indexed access across zones.
    fn execute(arr: &VortexArrayRef, exec: &mut ExecutionCtx) -> Option<Self> {
        let len = arr.len();
        let mask = arr.validity().ok()?.execute_mask(len, exec).ok()?;
        match arr.dtype() {
            DType::Primitive(
                PType::I8
                | PType::I16
                | PType::I32
                | PType::I64
                | PType::U8
                | PType::U16
                | PType::U32
                | PType::U64,
                _,
            ) => Some(Self::Primitive(
                arr.clone().execute::<PrimitiveArray>(exec).ok()?,
                mask,
            )),
            DType::Decimal(_, _) => Some(Self::Decimal(
                arr.clone().execute::<DecimalArray>(exec).ok()?,
                mask,
            )),
            _ => None,
        }
    }

    /// Reads zone `idx` as `Option<i128>` (`None` for SQL `NULL`).
    #[inline]
    fn get_i128(&self, idx: usize) -> Option<i128> {
        match self {
            Self::Primitive(p, mask) => {
                if !mask.value(idx) {
                    return None;
                }
                match p.ptype() {
                    PType::I8 => Some(i128::from(p.as_slice::<i8>()[idx])),
                    PType::I16 => Some(i128::from(p.as_slice::<i16>()[idx])),
                    PType::I32 => Some(i128::from(p.as_slice::<i32>()[idx])),
                    PType::I64 => Some(i128::from(p.as_slice::<i64>()[idx])),
                    PType::U8 => Some(i128::from(p.as_slice::<u8>()[idx])),
                    PType::U16 => Some(i128::from(p.as_slice::<u16>()[idx])),
                    PType::U32 => Some(i128::from(p.as_slice::<u32>()[idx])),
                    PType::U64 => Some(i128::from(p.as_slice::<u64>()[idx])),
                    _ => None,
                }
            }
            Self::Decimal(d, mask) => {
                if !mask.value(idx) {
                    return None;
                }
                match d.values_type() {
                    vortex::array::dtype::DecimalType::I8 => {
                        Some(i128::from(d.buffer::<i8>()[idx]))
                    }
                    vortex::array::dtype::DecimalType::I16 => {
                        Some(i128::from(d.buffer::<i16>()[idx]))
                    }
                    vortex::array::dtype::DecimalType::I32 => {
                        Some(i128::from(d.buffer::<i32>()[idx]))
                    }
                    vortex::array::dtype::DecimalType::I64 => {
                        Some(i128::from(d.buffer::<i64>()[idx]))
                    }
                    vortex::array::dtype::DecimalType::I128 => Some(d.buffer::<i128>()[idx]),
                    vortex::array::dtype::DecimalType::I256 => None,
                }
            }
        }
    }
}

/// Executed boolean flag column for zero-`Vec` per-zone indexing.
struct ExecutedBoolCol {
    /// Executed boolean array.
    arr: BoolArray,
    /// Validity mask for [`Self::arr`].
    mask: Mask,
}

impl ExecutedBoolCol {
    /// Executes `arr` once into a [`BoolArray`] + [`Mask`].
    fn execute(arr: &VortexArrayRef, exec: &mut ExecutionCtx) -> Option<Self> {
        let len = arr.len();
        let mask = arr.validity().ok()?.execute_mask(len, exec).ok()?;
        let arr = arr.clone().execute::<BoolArray>(exec).ok()?;
        Some(Self { arr, mask })
    }

    /// Reads zone `idx` as `Option<bool>`.
    #[inline]
    fn get(&self, idx: usize) -> Option<bool> {
        if !self.mask.value(idx) {
            return None;
        }
        Some(self.arr.to_bit_buffer().value(idx))
    }
}

/// Executed `vortex.sum_i128` / `vortex.sum_v2` / `vortex.sum` stats column
/// supporting both partial struct `(sum, overflow, is_empty)` and direct
/// scalar encodings with zero per-zone `Vec` allocations.
enum ExecutedSumCol {
    /// Partial struct `(sum, overflow, is_empty)`.
    PartialStruct {
        /// Outer struct validity mask.
        mask: Mask,
        /// Field 0: integer/decimal sum.
        vals: ExecutedIntCol,
        /// Field 1: overflow flag.
        overflows: Option<ExecutedBoolCol>,
        /// Field 2: empty-zone flag.
        empties: Option<ExecutedBoolCol>,
    },
    /// Direct scalar integer/decimal column.
    Direct(ExecutedIntCol),
}

/// Outcome of reading one zone's sum stat.
enum ZoneSumVal {
    /// Exact integer sum for a non-empty zone.
    Value(i128),
    /// Zone had no non-null values (all-null).
    Empty,
    /// Zone overflowed or lacked exact sum metadata (caller must fall back).
    Unavailable,
}

impl ExecutedSumCol {
    /// Executes `arr` once into an [`ExecutedSumCol`].
    fn execute(arr: &VortexArrayRef, exec: &mut ExecutionCtx) -> Option<Self> {
        let len = arr.len();
        if matches!(arr.dtype(), DType::Struct(..)) {
            let st = arr.clone().execute::<StructArray>(exec).ok()?;
            let mask = st.validity().ok()?.execute_mask(len, exec).ok()?;
            let nfields = st.names().len();
            if nfields == 0 {
                return None;
            }
            let vals = ExecutedIntCol::execute(st.unmasked_field(0), exec)?;
            let overflows = (nfields > 1)
                .then(|| ExecutedBoolCol::execute(st.unmasked_field(1), exec))
                .flatten();
            let empties = (nfields > 2)
                .then(|| ExecutedBoolCol::execute(st.unmasked_field(2), exec))
                .flatten();
            Some(Self::PartialStruct {
                mask,
                vals,
                overflows,
                empties,
            })
        } else {
            Some(Self::Direct(ExecutedIntCol::execute(arr, exec)?))
        }
    }

    /// Reads zone `idx`'s sum stat given `zone_non_null` (exact non-null count).
    #[inline]
    fn get_zone(&self, idx: usize, zone_non_null: u64) -> ZoneSumVal {
        if zone_non_null == 0 {
            return ZoneSumVal::Empty;
        }
        match self {
            Self::PartialStruct {
                mask,
                vals,
                overflows,
                empties,
            } => {
                if !mask.value(idx) {
                    return ZoneSumVal::Unavailable;
                }
                if overflows.as_ref().and_then(|o| o.get(idx)).unwrap_or(false) {
                    return ZoneSumVal::Unavailable;
                }
                if empties.as_ref().and_then(|e| e.get(idx)).unwrap_or(false) {
                    return ZoneSumVal::Empty;
                }
                vals.get_i128(idx)
                    .map_or(ZoneSumVal::Unavailable, ZoneSumVal::Value)
            }
            Self::Direct(vals) => vals
                .get_i128(idx)
                .map_or(ZoneSumVal::Unavailable, ZoneSumVal::Value),
        }
    }
}

/// Finds a stats column index in `names` matching any of `prefixes` (exact or
/// prefix match).
fn find_stats_col(names: &vortex::array::dtype::FieldNames, prefixes: &[&str]) -> Option<usize> {
    names.iter().position(|n| {
        let s = n.as_ref();
        prefixes.iter().any(|p| s == *p || s.starts_with(p))
    })
}

/// Reads and executes one `Zoned` span's stats child (`slot(1)`) into a
/// [`StructArray`], pre-admitting estimated stats decode bytes on `file_res`
/// BEFORE decoding and honoring `cancel`.
///
/// Returns `Ok(None)` when stats are unavailable or `file_res` cannot admit the
/// decode footprint, allowing clean fallback to the ordinary scan path.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` fires.
async fn read_zoned_span_stats(
    span_layout: &LayoutRef,
    nzones: usize,
    opened: &vortex::file::VortexFile,
    session: &VortexSession,
    file_res: &mut FusedReservation,
    cancel: &CancellationToken,
) -> DataFusionResult<Option<(StructArray, usize)>> {
    if cancel.is_cancelled() {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let Ok(Some(stats_layout)) = span_layout.slot(1) else {
        return Ok(None);
    };
    let stats_cols = stats_layout
        .dtype()
        .as_struct_fields_opt()
        .map_or(8, |sf| sf.nfields().max(1));
    let stats_est_bytes = nzones
        .saturating_mul(stats_cols)
        .saturating_mul(64)
        .saturating_add(nzones.div_ceil(8).saturating_mul(stats_cols))
        .max(256);
    let prev_reserved = file_res.reserved();
    if file_res
        .sync_exact(prev_reserved.saturating_add(stats_est_bytes))
        .is_err()
    {
        return Ok(None);
    }
    let Ok(reader) = stats_layout.new_reader(
        Arc::from("scalar_zoned_stats"),
        opened.segment_source(),
        session,
        &LayoutReaderContext::default(),
    ) else {
        let _ = file_res.sync_exact(prev_reserved);
        return Ok(None);
    };
    let Ok(expr) = vortex::expr::root().bind(stats_layout.dtype()) else {
        let _ = file_res.sync_exact(prev_reserved);
        return Ok(None);
    };
    let Ok(eval_fut) = reader.projection_evaluation(
        &(0..nzones as u64),
        &expr,
        vortex::array::MaskFuture::ready(Mask::new_true(nzones)),
    ) else {
        let _ = file_res.sync_exact(prev_reserved);
        return Ok(None);
    };
    let stats_arr = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            let _ = file_res.sync_exact(prev_reserved);
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        res = eval_fut => if let Ok(a) = res {
            a
        } else {
            let _ = file_res.sync_exact(prev_reserved);
            return Ok(None);
        },
    };
    let mut exec = session.create_execution_ctx();
    let Ok(st) = stats_arr.execute::<StructArray>(&mut exec) else {
        let _ = file_res.sync_exact(prev_reserved);
        return Ok(None);
    };
    Ok(Some((st, prev_reserved)))
}

/// Per-column aggregated summary computed by walking a column's `Zoned` spans
/// slot-by-slot without allocating intermediate span vectors.
#[derive(Default)]
struct ZonedColSummary {
    /// Total non-null rows across all zones.
    non_null_count: u64,
    /// Running exact 128-bit integer sum across all zones (when requested).
    sum_i128: i128,
    /// Whether at least one non-null value was seen.
    has_non_null: bool,
    /// Minimum signed/unsigned/float/byte value accumulated across zones.
    min_i64: Option<i64>,
    /// Maximum signed value accumulated across zones.
    max_i64: Option<i64>,
    /// Minimum unsigned value accumulated across zones.
    min_u64: Option<u64>,
    /// Maximum unsigned value accumulated across zones.
    max_u64: Option<u64>,
    /// Minimum float value accumulated across zones.
    min_f64: Option<f64>,
    /// Maximum float value accumulated across zones.
    max_f64: Option<f64>,
    /// Minimum byte slice accumulated across zones.
    min_bytes: Option<Vec<u8>>,
    /// Maximum byte slice accumulated across zones.
    max_bytes: Option<Vec<u8>>,
}

/// Requirements for one column during an unfiltered `Zoned` summary walk.
struct ZonedColReqs {
    /// Column needs exact `sum_i128` / `sum`.
    need_sum: bool,
    /// Column needs exact `min`.
    need_min: bool,
    /// Column needs exact `max`.
    need_max: bool,
    /// Logical Arrow [`DataType`] of this column.
    data_type: DataType,
}

/// Walks `layout` slot-by-slot (zero `Vec<ZonedLayoutSpan>` allocation) and
/// accumulates exact `Zoned` statistics for one column into `summary`.
///
/// Returns `Ok(true)` when `layout` has complete contiguous `Zoned` coverage
/// with exact stats for every requirement in `reqs`; `Ok(false)` on any
/// missing, truncated, or overflowed zone so the caller falls back cleanly.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` fires.
/// Per-column state threaded through [`crate::vortex::evidence::visit_zoned_spans_async`]
/// by [`walk_unfiltered_col_zoned`].
struct UnfilteredZonedWalkCtx<'a> {
    /// Opened Vortex file backing the column's `Zoned` stats segments.
    opened: &'a vortex::file::VortexFile,
    /// Vortex session for executing decoded stats arrays.
    session: &'a VortexSession,
    /// Required stats for this column's aggregates.
    reqs: &'a ZonedColReqs,
    /// Running exact summary updated across all contiguous spans.
    summary: &'a mut ZonedColSummary,
    /// Per-file memory reservation governing stats decode scratch.
    file_res: &'a mut FusedReservation,
    /// Cooperative query cancellation token.
    cancel: &'a CancellationToken,
}

/// Processes one `Zoned` leaf span for [`walk_unfiltered_col_zoned`].
fn visit_unfiltered_zoned_span<'a>(
    ctx: &'a mut UnfilteredZonedWalkCtx<'_>,
    span: crate::vortex::evidence::ZonedSpan<'a>,
) -> futures_util::future::BoxFuture<'a, DataFusionResult<bool>> {
    Box::pin(async move {
        let cancel = ctx.cancel;
        let opened = ctx.opened;
        let session = ctx.session;
        let reqs = ctx.reqs;
        let summary = &mut *ctx.summary;
        let file_res = &mut *ctx.file_res;
        let layout = span.layout;
        let zone_len = span.zone_len;
        let nzones = span.nzones;
        let span_rows = span.row_count;

        if cancel.is_cancelled() {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let Some((stats, mut prev_reserved)) =
            read_zoned_span_stats(layout, nzones, opened, session, file_res, cancel).await?
        else {
            return Ok(false);
        };
        let mut exec = session.create_execution_ctx();
        let names = stats.names();
        let col_nullable = layout.dtype().is_nullable();

        let null_col = if col_nullable {
            let Some(idx) = find_stats_col(names, &["null_count", "vortex.null_count"]) else {
                return Ok(false);
            };
            let Some(c) = ExecutedIntCol::execute(stats.unmasked_field(idx), &mut exec) else {
                return Ok(false);
            };
            Some(c)
        } else {
            None
        };

        let sum_col = if reqs.need_sum {
            let idx = find_stats_col(names, &["vortex.sum_i128"])
                .or_else(|| find_stats_col(names, &["vortex.sum_v2"]))
                .or_else(|| find_stats_col(names, &["sum", "vortex.sum"]));
            let Some(idx) = idx else {
                return Ok(false);
            };
            let Some(c) = ExecutedSumCol::execute(stats.unmasked_field(idx), &mut exec) else {
                return Ok(false);
            };
            Some(c)
        } else {
            None
        };

        let is_float = matches!(reqs.data_type, DataType::Float32 | DataType::Float64);
        let is_bytes = matches!(
            reqs.data_type,
            DataType::Utf8
                | DataType::LargeUtf8
                | DataType::Utf8View
                | DataType::Binary
                | DataType::LargeBinary
                | DataType::BinaryView
        );
        let is_unsigned = matches!(
            reqs.data_type,
            DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64
        );

        let nan_col = if is_float && (reqs.need_min || reqs.need_max) {
            let Some(idx) = find_stats_col(names, &["nan_count", "vortex.nan_count"]) else {
                return Ok(false);
            };
            let Some(c) = ExecutedIntCol::execute(stats.unmasked_field(idx), &mut exec) else {
                return Ok(false);
            };
            Some(c)
        } else {
            None
        };

        let min_trunc_col = if reqs.need_min {
            find_stats_col(names, &["min_is_truncated"])
                .and_then(|i| ExecutedBoolCol::execute(stats.unmasked_field(i), &mut exec))
        } else {
            None
        };
        let max_trunc_col = if reqs.need_max {
            find_stats_col(names, &["max_is_truncated"])
                .and_then(|i| ExecutedBoolCol::execute(stats.unmasked_field(i), &mut exec))
        } else {
            None
        };

        let min_int_col = if reqs.need_min && !is_float && !is_bytes {
            let Some(idx) = find_stats_col(names, &["min", "vortex.min", "vortex.bounded_min"])
            else {
                return Ok(false);
            };
            let Some(c) = ExecutedIntCol::execute(stats.unmasked_field(idx), &mut exec) else {
                return Ok(false);
            };
            Some(c)
        } else {
            None
        };
        let max_int_col = if reqs.need_max && !is_float && !is_bytes {
            let Some(idx) = find_stats_col(names, &["max", "vortex.max", "vortex.bounded_max"])
            else {
                return Ok(false);
            };
            let Some(c) = ExecutedIntCol::execute(stats.unmasked_field(idx), &mut exec) else {
                return Ok(false);
            };
            Some(c)
        } else {
            None
        };

        let min_float_col = if reqs.need_min && is_float {
            let Some(idx) = find_stats_col(names, &["min", "vortex.min"]) else {
                return Ok(false);
            };
            let arr = stats.unmasked_field(idx);
            if !matches!(arr.dtype(), DType::Primitive(PType::F32 | PType::F64, _)) {
                return Ok(false);
            }
            let Ok(mask) = arr
                .validity()
                .and_then(|v| v.execute_mask(arr.len(), &mut exec))
            else {
                return Ok(false);
            };
            let Ok(prim) = arr.clone().execute::<PrimitiveArray>(&mut exec) else {
                return Ok(false);
            };
            Some((prim, mask))
        } else {
            None
        };
        let max_float_col = if reqs.need_max && is_float {
            let Some(idx) = find_stats_col(names, &["max", "vortex.max"]) else {
                return Ok(false);
            };
            let arr = stats.unmasked_field(idx);
            if !matches!(arr.dtype(), DType::Primitive(PType::F32 | PType::F64, _)) {
                return Ok(false);
            }
            let Ok(mask) = arr
                .validity()
                .and_then(|v| v.execute_mask(arr.len(), &mut exec))
            else {
                return Ok(false);
            };
            let Ok(prim) = arr.clone().execute::<PrimitiveArray>(&mut exec) else {
                return Ok(false);
            };
            Some((prim, mask))
        } else {
            None
        };

        let min_bytes_col = if reqs.need_min && is_bytes {
            let Some(idx) = find_stats_col(names, &["min", "vortex.min"]) else {
                return Ok(false);
            };
            let arr = stats.unmasked_field(idx);
            if !matches!(arr.dtype(), DType::Utf8(_) | DType::Binary(_)) {
                return Ok(false);
            }
            let Ok(mask) = arr
                .validity()
                .and_then(|v| v.execute_mask(arr.len(), &mut exec))
            else {
                return Ok(false);
            };
            let Ok(vbv) = arr.clone().execute::<VarBinViewArray>(&mut exec) else {
                return Ok(false);
            };
            Some((vbv, mask))
        } else {
            None
        };
        let max_bytes_col = if reqs.need_max && is_bytes {
            let Some(idx) = find_stats_col(names, &["max", "vortex.max"]) else {
                return Ok(false);
            };
            let arr = stats.unmasked_field(idx);
            if !matches!(arr.dtype(), DType::Utf8(_) | DType::Binary(_)) {
                return Ok(false);
            }
            let Ok(mask) = arr
                .validity()
                .and_then(|v| v.execute_mask(arr.len(), &mut exec))
            else {
                return Ok(false);
            };
            let Ok(vbv) = arr.clone().execute::<VarBinViewArray>(&mut exec) else {
                return Ok(false);
            };
            Some((vbv, mask))
        } else {
            None
        };

        for z in 0..nzones {
            let z_start = (z as u64).saturating_mul(zone_len as u64);
            let z_end = z_start.saturating_add(zone_len as u64).min(span_rows);
            let z_rows = z_end.saturating_sub(z_start);
            if z_rows == 0 {
                continue;
            }
            let nc = if let Some(ref c) = null_col {
                let Some(v) = c.get_i128(z).and_then(|x| u64::try_from(x).ok()) else {
                    return Ok(false);
                };
                v
            } else {
                0
            };
            let Some(z_non_null) = z_rows.checked_sub(nc) else {
                return Ok(false);
            };
            summary.non_null_count = summary.non_null_count.saturating_add(z_non_null);
            if z_non_null == 0 {
                continue;
            }
            summary.has_non_null = true;

            if let Some(ref sc) = sum_col {
                match sc.get_zone(z, z_non_null) {
                    ZoneSumVal::Value(v) => {
                        let Some(next) = summary.sum_i128.checked_add(v) else {
                            return Ok(false);
                        };
                        summary.sum_i128 = next;
                    }
                    ZoneSumVal::Empty => {}
                    ZoneSumVal::Unavailable => return Ok(false),
                }
            }

            if let Some(ref nc_col) = nan_col {
                let Some(nans) = nc_col.get_i128(z) else {
                    return Ok(false);
                };
                if nans != 0 {
                    return Ok(false);
                }
            }

            if reqs.need_min
                && min_trunc_col
                    .as_ref()
                    .and_then(|c| c.get(z))
                    .unwrap_or(false)
            {
                return Ok(false);
            }
            if reqs.need_max
                && max_trunc_col
                    .as_ref()
                    .and_then(|c| c.get(z))
                    .unwrap_or(false)
            {
                return Ok(false);
            }

            if let Some(ref mc) = min_int_col {
                let Some(v) = mc.get_i128(z) else {
                    return Ok(false);
                };
                if is_unsigned {
                    let Ok(u) = u64::try_from(v) else {
                        return Ok(false);
                    };
                    summary.min_u64 = Some(summary.min_u64.map_or(u, |cur| cur.min(u)));
                } else {
                    let Ok(i) = i64::try_from(v) else {
                        return Ok(false);
                    };
                    summary.min_i64 = Some(summary.min_i64.map_or(i, |cur| cur.min(i)));
                }
            }
            if let Some(ref mc) = max_int_col {
                let Some(v) = mc.get_i128(z) else {
                    return Ok(false);
                };
                if is_unsigned {
                    let Ok(u) = u64::try_from(v) else {
                        return Ok(false);
                    };
                    summary.max_u64 = Some(summary.max_u64.map_or(u, |cur| cur.max(u)));
                } else {
                    let Ok(i) = i64::try_from(v) else {
                        return Ok(false);
                    };
                    summary.max_i64 = Some(summary.max_i64.map_or(i, |cur| cur.max(i)));
                }
            }
            if let Some((ref prim, ref mask)) = min_float_col {
                if !mask.value(z) {
                    return Ok(false);
                }
                let v = match prim.ptype() {
                    PType::F32 => f64::from(prim.as_slice::<f32>()[z]),
                    PType::F64 => prim.as_slice::<f64>()[z],
                    _ => return Ok(false),
                };
                summary.min_f64 = Some(
                    summary
                        .min_f64
                        .map_or(v, |cur| if v.total_cmp(&cur).is_lt() { v } else { cur }),
                );
            }
            if let Some((ref prim, ref mask)) = max_float_col {
                if !mask.value(z) {
                    return Ok(false);
                }
                let v = match prim.ptype() {
                    PType::F32 => f64::from(prim.as_slice::<f32>()[z]),
                    PType::F64 => prim.as_slice::<f64>()[z],
                    _ => return Ok(false),
                };
                summary.max_f64 = Some(
                    summary
                        .max_f64
                        .map_or(v, |cur| if v.total_cmp(&cur).is_gt() { v } else { cur }),
                );
            }
            if let Some((ref vbv, ref mask)) = min_bytes_col {
                if !mask.value(z) {
                    return Ok(false);
                }
                let b = vbv.bytes_at(z);
                let update = summary
                    .min_bytes
                    .as_deref()
                    .is_none_or(|cur| b.as_slice() < cur);
                if update {
                    let old_cap = summary.min_bytes.as_ref().map_or(0, Vec::capacity);
                    if file_res
                        .sync_exact(file_res.reserved().saturating_add(b.len()))
                        .is_err()
                    {
                        return Ok(false);
                    }
                    let owned = b.to_vec();
                    let new_cap = owned.capacity();
                    summary.min_bytes = Some(owned);
                    prev_reserved = prev_reserved
                        .saturating_sub(old_cap)
                        .saturating_add(new_cap);
                    let _ = file_res.sync_exact(file_res.reserved().saturating_sub(old_cap));
                }
            }
            if let Some((ref vbv, ref mask)) = max_bytes_col {
                if !mask.value(z) {
                    return Ok(false);
                }
                let b = vbv.bytes_at(z);
                let update = summary
                    .max_bytes
                    .as_deref()
                    .is_none_or(|cur| b.as_slice() > cur);
                if update {
                    let old_cap = summary.max_bytes.as_ref().map_or(0, Vec::capacity);
                    if file_res
                        .sync_exact(file_res.reserved().saturating_add(b.len()))
                        .is_err()
                    {
                        return Ok(false);
                    }
                    let owned = b.to_vec();
                    let new_cap = owned.capacity();
                    summary.max_bytes = Some(owned);
                    prev_reserved = prev_reserved
                        .saturating_sub(old_cap)
                        .saturating_add(new_cap);
                    let _ = file_res.sync_exact(file_res.reserved().saturating_sub(old_cap));
                }
            }
        }
        drop(null_col);
        drop(sum_col);
        drop(nan_col);
        drop(min_trunc_col);
        drop(max_trunc_col);
        drop(min_int_col);
        drop(max_int_col);
        drop(min_float_col);
        drop(max_float_col);
        drop(min_bytes_col);
        drop(max_bytes_col);
        drop(stats);
        let _ = file_res.sync_exact(prev_reserved);
        Ok(true)
    })
}

/// Walks every `Zoned` leaf span beneath `layout` via the canonical
/// [`crate::vortex::evidence::visit_zoned_spans_async`] walker and accumulates
/// exact unfiltered statistics into `summary`.
///
/// Returns `Ok(true)` when `layout` has complete contiguous `Zoned` coverage
/// with exact stats for every requirement in `reqs`; `Ok(false)` on any
/// missing, truncated, or overflowed zone so the caller falls back cleanly.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` fires.
async fn walk_unfiltered_col_zoned(
    layout: &LayoutRef,
    opened: &vortex::file::VortexFile,
    session: &VortexSession,
    reqs: &ZonedColReqs,
    summary: &mut ZonedColSummary,
    file_res: &mut FusedReservation,
    cancel: &CancellationToken,
) -> DataFusionResult<bool> {
    if cancel.is_cancelled() {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let mut ctx = UnfilteredZonedWalkCtx {
        opened,
        session,
        reqs,
        summary,
        file_res,
        cancel,
    };
    crate::vortex::evidence::visit_zoned_spans_async(layout, &mut ctx, &visit_unfiltered_zoned_span)
        .await
}
