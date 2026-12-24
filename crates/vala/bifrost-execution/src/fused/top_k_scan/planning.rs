/// Computes the exact total payload byte length for a variable-length sort-key
/// column across `winners`.
fn exact_sort_varlen_bytes(winners: &[HeapEntry], sort_pos: usize) -> usize {
    winners
        .iter()
        .map(|w| match &w.keys[sort_pos] {
            SortVal::Bytes(b) => b.len(),
            _ => 0,
        })
        .sum()
}

/// Computes the exact out-of-line payload bytes (`len > 12`) for `Utf8View` /
/// `BinaryView` builders across `winners`.
fn exact_sort_view_out_of_line_bytes(winners: &[HeapEntry], sort_pos: usize) -> usize {
    winners
        .iter()
        .map(|w| match &w.keys[sort_pos] {
            SortVal::Bytes(b) if b.len() > 12 => b.len(),
            _ => 0,
        })
        .sum()
}

/// Computes the exact fixed out-of-line block size (at least 16 KiB when
/// non-empty) used to pre-admit and configure Arrow byte-view builders.
pub(super) fn view_builder_ool_block_bytes(out_of_line_bytes: usize) -> usize {
    if out_of_line_bytes == 0 {
        0
    } else {
        out_of_line_bytes.next_power_of_two().max(16 * 1024)
    }
}

/// Estimates exact per-column Arrow output builder bytes for direct emission
/// from `winners` before allocating the builders (including repeated projected
/// columns, offsets, validity bitmaps, and view buffers).
fn estimate_direct_emit_bytes(
    winners: &[HeapEntry],
    direct_map: &[usize],
    output_schema: &SchemaRef,
) -> usize {
    let n = winners.len();
    let validity_bytes = n.div_ceil(8);
    let mut total = 0usize;
    for (col_idx, &sort_pos) in direct_map.iter().enumerate() {
        let dt = output_schema.field(col_idx).data_type();
        let col_bytes = match dt {
            DataType::Utf8 | DataType::Binary => {
                let data_bytes = exact_sort_varlen_bytes(winners, sort_pos);
                let offsets = n.saturating_add(1).saturating_mul(size_of::<i32>());
                data_bytes
                    .saturating_add(offsets)
                    .saturating_add(validity_bytes)
            }
            DataType::LargeUtf8 | DataType::LargeBinary => {
                let data_bytes = exact_sort_varlen_bytes(winners, sort_pos);
                let offsets = n.saturating_add(1).saturating_mul(size_of::<i64>());
                data_bytes
                    .saturating_add(offsets)
                    .saturating_add(validity_bytes)
            }
            DataType::Utf8View | DataType::BinaryView => {
                let ool = exact_sort_view_out_of_line_bytes(winners, sort_pos);
                let ool_block = view_builder_ool_block_bytes(ool);
                n.saturating_mul(16)
                    .saturating_add(ool_block)
                    .saturating_add(validity_bytes)
            }
            DataType::Boolean => validity_bytes.saturating_mul(2),
            other => {
                let width = other.primitive_width().unwrap_or(8);
                n.saturating_mul(width).saturating_add(validity_bytes)
            }
        };
        total = total.saturating_add(col_bytes);
    }
    total
}

/// Execution-scoped Phase 1 scan source + config carrying an optional pushed
/// [`DynamicFilterPhysicalExpr`] for live leading-key bound pruning.
struct Phase1ScanHandle {
    /// Phase 1 [`VortexSource`] (with optional dynamic leading-key bound filter).
    source: VortexSource,
    /// Phase 1 [`FileScanConfig`] referencing [`Self::source`].
    config: FileScanConfig,
    /// Pattern-match conjunct lifted out of [`Self::source`]; when present the
    /// scan projects its column after the narrow sort columns and every
    /// ingestion path skips rows it rejects.
    row_filter: Option<Phase1RowFilter>,
    /// Hash-only binding of the sort column ([`lazy_front_coded_col`]) that
    /// keeps its front-coded dictionaries unexpanded for lazy Top-K; released
    /// when Phase 1 drops this handle.
    lazy_sort_col: Option<crate::vortex_scan::HashOnlyColsGuard>,
}

/// Returns the stable column id (`PARQUET:field_id`, else the file-schema
/// index) of `spec`'s sort column when Phase 1 may read its front-coded
/// dictionaries lazily: a key-only single-key plan over a string column with
/// no partition columns, whose `pushed` conjuncts all convert to Vortex
/// filters and never read the sort column (which the scan then sees
/// unexpanded), and whose every file is proven to deliver raw Vortex chunks
/// ([`files_deliver_raw`]).
fn lazy_front_coded_col(spec: &TopKScanSpec, pushed: &[Arc<dyn PhysicalExpr>]) -> Option<u32> {
    if spec.direct_emit_map.is_none()
        || spec.sort_options.len() != 1
        || !spec.file_scan_config.table_partition_cols().is_empty()
    {
        return None;
    }
    let file_schema = spec.file_scan_config.file_schema();
    let idx = file_schema.index_of(&spec.leading_col_name).ok()?;
    let field = file_schema.field(idx);
    if !matches!(
        field.data_type(),
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
    ) {
        return None;
    }
    let converter = crate::vortex_scan::oracle_expression_converter();
    let raw = pushed.iter().all(|pred| {
        matches!(converter.try_convert(pred, file_schema), Ok(Some(_)))
            && datafusion::physical_expr::utils::collect_columns(pred)
                .iter()
                .all(|col| col.name() != field.name())
    });
    (raw && files_deliver_raw(spec)).then(|| {
        field
            .metadata()
            .get(crate::tables::fields::PARQUET_FIELD_ID)
            .and_then(|id| id.parse::<u32>().ok())
            .unwrap_or_else(|| u32::try_from(idx).unwrap_or(u32::MAX))
    })
}

/// Whether every file of `spec` is known, without IO, to reach the scan as raw
/// Vortex chunks: its validated storage schema holds every table column under
/// the same name with the table's type (or an offset string or binary type the
/// opener promotes losslessly to the table's view type) and no looser
/// nullability. Any other file is adapted (cast or NULL-filled) into Arrow
/// batches, which a lazily read column cannot take, so it keeps the expanded
/// path, as does a file this tenant has not opened yet.
fn files_deliver_raw(spec: &TopKScanSpec) -> bool {
    let table = spec.file_scan_config.file_schema();
    let session = spec.phase1_source.vortex_session();
    let delivers = |stored: &SchemaRef| {
        table.fields().iter().all(|want| {
            stored.field_with_name(want.name()).is_ok_and(|got| {
                let promoted = match (got.data_type(), want.data_type()) {
                    (DataType::Utf8 | DataType::LargeUtf8, DataType::Utf8View)
                    | (DataType::Binary | DataType::LargeBinary, DataType::BinaryView) => true,
                    (got, want) => got == want,
                };
                promoted && (want.is_nullable() || !got.is_nullable())
            })
        })
    };
    let mut files = spec
        .file_scan_config
        .file_groups
        .iter()
        .flat_map(datafusion::datasource::physical_plan::FileGroup::iter);
    files.all(|file| {
        crate::vortex_scan::cached_storage_schema(session, file).is_some_and(|s| delivers(&s))
    })
}

/// Returns `source` without the [`DynamicFilterPhysicalExpr`] conjuncts the
/// `SortExec(fetch)` that [`VortexTopKScanExec`] replaces pushed into it.
/// Fusion removes that operator, so nothing ever tightens those filters and
/// they stay `true`; left in place, one on the sort column would be lifted
/// and judged against every dictionary entry, and would keep the sort
/// column's front-coded dictionaries from being read lazily. Phase 1 pushes
/// its own live bound instead. Keeps `source` unchanged when re-pushing the
/// remaining conjuncts is rejected.
fn without_orphaned_dynamic_filters(source: VortexSource) -> VortexSource {
    let is_dynamic = |expr: &Arc<dyn PhysicalExpr>| {
        (expr.as_ref() as &dyn Any).is::<DynamicFilterPhysicalExpr>()
    };
    let Some(pred) = source.predicate() else {
        return source;
    };
    let conjuncts = datafusion::physical_expr::utils::split_conjunction(pred);
    if !conjuncts.iter().any(|expr| is_dynamic(expr)) {
        return source;
    }
    let kept: Vec<_> = conjuncts
        .into_iter()
        .filter(|expr| !is_dynamic(expr))
        .map(Arc::clone)
        .collect();
    let base = source.clone().without_predicates();
    if kept.is_empty() {
        return base;
    }
    FileSource::try_pushdown_filters(&base, kept, &ConfigOptions::default())
        .ok()
        .and_then(|prop| prop.updated_node)
        .and_then(|node| node.downcast_ref::<VortexSource>().cloned())
        .unwrap_or(source)
}

/// Returns whether `expr` may be judged once per dictionary entry by
/// [`Phase1RowFilter`], whose dictionary path rejects every NULL-coded row
/// without evaluating it: `expr` must be deterministic, cannot fail on an
/// entry no row references, and is never `TRUE` for a NULL input. That holds
/// for a comparison, `IN` list, or pattern match of a bare column against
/// literals, and for `AND` / `OR` of such terms. `IS NULL`, `IS [NOT]
/// DISTINCT FROM`, casts, and function calls are refused and stay pushed down.
fn is_entry_judgeable(expr: &Arc<dyn PhysicalExpr>) -> bool {
    use datafusion::physical_expr::expressions::{InListExpr, LikeExpr};
    let is = |e: &Arc<dyn PhysicalExpr>, column: bool| {
        let any = e.as_ref() as &dyn Any;
        if column {
            any.is::<Column>()
        } else {
            any.is::<Literal>()
        }
    };
    let any = expr.as_ref() as &dyn Any;
    if let Some(like) = any.downcast_ref::<LikeExpr>() {
        return is(like.expr(), true) && is(like.pattern(), false);
    }
    if let Some(list) = any.downcast_ref::<InListExpr>() {
        return is(list.expr(), true) && list.list().iter().all(|e| is(e, false));
    }
    let Some(bin) = any.downcast_ref::<BinaryExpr>() else {
        return false;
    };
    let (l, r) = (bin.left(), bin.right());
    match bin.op() {
        Operator::And | Operator::Or => is_entry_judgeable(l) && is_entry_judgeable(r),
        Operator::Eq
        | Operator::NotEq
        | Operator::Lt
        | Operator::LtEq
        | Operator::Gt
        | Operator::GtEq => (is(l, true) && is(r, false)) || (is(l, false) && is(r, true)),
        _ => false,
    }
}

/// Rebinds a single-column string filter `predicate` onto column `0` of a
/// one-field schema built from `field` and verifies empty-batch evaluation.
fn rebind_single_col_filter(
    predicate: &Arc<dyn PhysicalExpr>,
    field: &arrow::datatypes::Field,
) -> Option<(Arc<dyn PhysicalExpr>, SchemaRef)> {
    use datafusion::common::tree_node::{Transformed, TreeNode as _};
    if !matches!(
        field.data_type(),
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
    ) {
        return None;
    }
    let schema: SchemaRef = Arc::new(arrow::datatypes::Schema::new(vec![field.clone()]));
    let expr = Arc::clone(predicate)
        .transform(|node| {
            Ok(match (node.as_ref() as &dyn Any).downcast_ref::<Column>() {
                Some(col) => Transformed::yes(Arc::new(Column::new(col.name(), 0)) as _),
                None => Transformed::no(node),
            })
        })
        .ok()?
        .data;
    expr.evaluate(&RecordBatch::new_empty(Arc::clone(&schema)))
        .ok()?;
    Some((expr, schema))
}

/// Lifts the first `LIKE` / `ILIKE` / `NOT LIKE` conjunct over a bare string
/// column with a literal pattern out of the Phase 1 scan predicate, so its
/// verdict is judged once per dictionary entry instead of once per scan split.
/// Without one, it lifts the first conjunct reading only the sort column that
/// [`is_entry_judgeable`] accepts when the rest of the predicate admits lazy
/// front-coded reads ([`lazy_front_coded_col`]). Either is judged per
/// dictionary entry ([`Phase1RowFilter::judge_dictionary`]): a literal string
/// test ([`LiteralMatch`]) on the native entry bytes, anything else by the
/// ordinary DataFusion evaluator.
///
/// Returns the Phase 1 source and config with every other conjunct still
/// pushed down and the filtered column projected after the narrow sort
/// columns, plus the [`Phase1RowFilter`]. A plan that late-gathers winners
/// keeps its trailing `row_index()` projection after the filtered column, so
/// Phase 1 judges each dictionary entry once, admits only selected rows with
/// their physical row indices, and Phase 2 gathers the wide payload for the
/// winners alone. Returns `None`, keeping the planned scan with the conjunct
/// pushed into Vortex, when no conjunct qualifies or rebuilding the scan is
/// rejected.
fn lift_phase1_row_filter(
    spec: &TopKScanSpec,
    worker_cancel: &CancellationToken,
    pool: &Arc<dyn MemoryPool>,
) -> Option<(VortexSource, FileScanConfig, Phase1RowFilter)> {
    use datafusion::physical_expr::expressions::LikeExpr;
    let original = (spec.file_scan_config.file_source().as_ref() as &dyn Any)
        .downcast_ref::<VortexSource>()?;
    let conjuncts = datafusion::physical_expr::utils::split_conjunction(original.predicate()?);
    let others = |skip: usize| -> Vec<Arc<dyn PhysicalExpr>> {
        let kept = conjuncts.iter().enumerate().filter(|&(pos, _)| pos != skip);
        kept.map(|(_, expr)| Arc::clone(*expr)).collect()
    };
    let direct_lift_pos = conjuncts.iter().position(|expr| {
        (expr.as_ref() as &dyn Any)
            .downcast_ref::<LikeExpr>()
            .is_some_and(|like| {
                (like.expr().as_ref() as &dyn Any).is::<Column>()
                    && (like.pattern().as_ref() as &dyn Any).is::<Literal>()
            })
            || LiteralMatch::classify(expr).is_some_and(|m| m.emptiness().is_some())
    });
    let lift_pos = direct_lift_pos.or_else(|| {
        conjuncts.iter().position(|expr| {
            let cols = datafusion::physical_expr::utils::collect_columns(expr);
            !cols.is_empty()
                && cols.iter().all(|col| col.name() == spec.leading_col_name)
                && is_entry_judgeable(expr)
        })
    })?;
    let mut columns = datafusion::physical_expr::utils::collect_columns(conjuncts[lift_pos]);
    let column = columns.drain().next()?;
    if direct_lift_pos.is_none() && lazy_front_coded_col(spec, &others(lift_pos)).is_none() {
        return None;
    }
    let scan_schema = spec.file_scan_config.projected_schema().ok()?;
    let scan_idx = scan_schema.index_of(column.name()).ok()?;
    let (expr, schema) =
        rebind_single_col_filter(conjuncts[lift_pos], scan_schema.field(scan_idx))?;

    let remaining = others(lift_pos);
    let mut base = original.clone().without_predicates();
    if !remaining.is_empty() {
        let prop =
            FileSource::try_pushdown_filters(&base, remaining, &ConfigOptions::default()).ok()?;
        base = prop.updated_node?.downcast_ref::<VortexSource>()?.clone();
    }
    let mut narrow = extract_narrow_sort_columns(&spec.sort_exprs, &scan_schema)?.narrow_scan_cols;
    let seg_col = narrow
        .iter()
        .position(|&c| c == scan_idx)
        .unwrap_or_else(|| {
            narrow.push(scan_idx);
            narrow.len() - 1
        });
    let (source, config) = build_phase1_projection_source(
        &base,
        &spec.file_scan_config,
        &scan_schema,
        &narrow,
        spec.direct_emit_map.is_none(),
    )?;
    crate::vortex_scan::bind_source_attempt_context(
        &source,
        Some(worker_cancel.clone()),
        Some(Arc::clone(pool)),
    );
    let verdicts = crate::vortex_scan::dict_eval::SharedDictEvalRegistry::new(pool)
        .with_cancellation(worker_cancel.clone());
    Some((
        source,
        config,
        Phase1RowFilter {
            expr,
            schema,
            seg_col,
            verdicts,
        },
    ))
}

/// Memory-governed per-worker partial-match staging state used while
/// [`SharedTopKBound`] is still unarmed (`!armed`).
struct CrossWorkerPartials {
    /// Per-worker fixed-width partial snapshots (`slots.len() == worker_slots`,
    /// each slot pre-sized to `heap_limit`).
    slots: Vec<Vec<SortVal>>,
    /// Pre-allocated selection scratch (`capacity >= worker_slots * heap_limit`)
    /// so cross-worker arming never allocates outside the query memory pool.
    combined: Vec<SortVal>,
    /// Query-pool reservation owning [`Self::slots`] and [`Self::combined`],
    /// released immediately once the bound is armed or dropped.
    _reservation: FusedReservation,
}

/// Monotonically tightening query-scoped Top-K leading-key bound shared across
/// all Phase 1 workers, optionally synchronized with a pushed
/// [`DynamicFilterPhysicalExpr`] so Vortex drops losing granules and rows
/// before decoding payload or filter columns.
struct SharedTopKBound {
    /// Leading sort column options (`descending`, `nulls_first`).
    primary_opts: SortOptions,
    /// Leading sort column Arrow [`DataType`] for exact [`ScalarValue`] conversion.
    primary_dt: DataType,
    /// Whether the leading sort column in the file schema is nullable.
    primary_nullable: bool,
    /// Target `skip + fetch` heap limit.
    heap_limit: usize,
    /// Whether `primary_dt` is a fixed-width scalar type eligible for governed
    /// cross-worker partial-match aggregation before any single worker hits `heap_limit`.
    track_cross_worker: bool,
    /// Lock-free flag set once [`Self::worst_primary`] has been armed with `K` matches.
    armed: AtomicBool,
    /// Optional leading sort column expression bound to the file schema +
    /// pushed [`DynamicFilterPhysicalExpr`] updated whenever the K-th bound tightens.
    dynamic_filter: Option<(Arc<dyn PhysicalExpr>, Arc<DynamicFilterPhysicalExpr>)>,
    /// Current tightest K-th winning leading-key bound (`None` until K matches found).
    worst_primary: Mutex<Option<SortVal>>,
    /// Governed per-worker fixed-width partial snapshots used only while `!armed`
    /// so `K` matches spread across concurrent workers immediately arm the global
    /// bound without allocating outside the query `MemoryPool`.
    worker_partials: Mutex<Option<CrossWorkerPartials>>,
}

impl SharedTopKBound {
    /// Returns the current tightest armed leading-key bound, if any.
    #[inline]
    fn current_worst(&self) -> Option<SortVal> {
        if !self.armed.load(AtomicOrdering::Acquire) {
            return None;
        }
        self.worst_primary.lock().ok().and_then(|g| g.clone())
    }

    /// Tightens [`Self::worst_primary`] monotonically with `candidate` under
    /// [`Self::primary_opts`] and updates any attached [`DynamicFilterPhysicalExpr`].
    fn tighten(&self, candidate: &SortVal) {
        if let Ok(mut guard) = self.worst_primary.lock() {
            let should_replace = match guard.as_ref() {
                None => true,
                Some(prev) => candidate.cmp_with(prev, self.primary_opts) == Ordering::Less,
            };
            if should_replace {
                *guard = Some(candidate.clone());
                self.armed.store(true, AtomicOrdering::Release);
                if let Some((col_expr, dyn_filter)) = &self.dynamic_filter
                    && let Some(expr) = build_dynamic_bound_expr(
                        col_expr,
                        candidate,
                        &self.primary_dt,
                        self.primary_opts,
                        self.primary_nullable,
                    )
                {
                    let _ = dyn_filter.update(expr);
                }
            }
        }
        if let Ok(mut partials) = self.worker_partials.lock() {
            *partials = None;
        }
    }

    /// Records a worker's fixed-width partial matches while the global bound is
    /// still unarmed (`!armed`), arming [`Self::worst_primary`] and the pushed
    /// [`DynamicFilterPhysicalExpr`] as soon as the combined count across all
    /// workers reaches [`Self::heap_limit`], then releasing the partial-tracking
    /// memory reservation immediately.
    fn report_worker_partial(&self, worker_slot: usize, heap: &BinaryHeap<HeapEntry>) {
        if !self.track_cross_worker || self.armed.load(AtomicOrdering::Acquire) || heap.is_empty() {
            return;
        }
        let kth_candidate = {
            let Ok(mut guard) = self.worker_partials.lock() else {
                return;
            };
            if self.armed.load(AtomicOrdering::Acquire) {
                *guard = None;
                return;
            }
            let Some(partials) = guard.as_mut() else {
                return;
            };
            if worker_slot >= partials.slots.len() {
                return;
            }
            let dst = &mut partials.slots[worker_slot];
            dst.clear();
            for entry in heap.iter().take(self.heap_limit) {
                dst.push(entry.keys[0].clone());
            }
            let total: usize = partials.slots.iter().map(Vec::len).sum();
            if total < self.heap_limit {
                return;
            }
            partials.combined.clear();
            for slot in &partials.slots {
                partials.combined.extend(slot.iter().cloned());
            }
            let opts = self.primary_opts;
            let kth_idx = self.heap_limit.saturating_sub(1);
            let (_, kth, _) = partials
                .combined
                .select_nth_unstable_by(kth_idx, |a, b| a.cmp_with(b, opts));
            let bound = kth.clone();
            // Drop staging buffers and release their MemoryPool reservation immediately.
            *guard = None;
            bound
        };
        self.tighten(&kth_candidate);
    }
}

/// Converts a non-null [`SortVal`] to an exact Arrow [`ScalarValue`] matching
/// `dt`, returning `None` for floating-point types (to preserve exact IEEE
/// `total_cmp` NaN ordering) or unsupported conversions.
fn sort_val_to_scalar(val: &SortVal, dt: &DataType) -> Option<ScalarValue> {
    match (val, dt) {
        (SortVal::I64(v), DataType::Int8) => Some(ScalarValue::Int8(Some(i8::try_from(*v).ok()?))),
        (SortVal::I64(v), DataType::Int16) => {
            Some(ScalarValue::Int16(Some(i16::try_from(*v).ok()?)))
        }
        (SortVal::I64(v), DataType::Int32) => {
            Some(ScalarValue::Int32(Some(i32::try_from(*v).ok()?)))
        }
        (SortVal::I64(v), DataType::Int64) => Some(ScalarValue::Int64(Some(*v))),
        (SortVal::I64(v), DataType::Date32) => {
            Some(ScalarValue::Date32(Some(i32::try_from(*v).ok()?)))
        }
        (SortVal::I64(v), DataType::Date64) => Some(ScalarValue::Date64(Some(*v))),
        (SortVal::I64(v), DataType::Timestamp(TimeUnit::Second, tz)) => {
            Some(ScalarValue::TimestampSecond(Some(*v), tz.clone()))
        }
        (SortVal::I64(v), DataType::Timestamp(TimeUnit::Millisecond, tz)) => {
            Some(ScalarValue::TimestampMillisecond(Some(*v), tz.clone()))
        }
        (SortVal::I64(v), DataType::Timestamp(TimeUnit::Microsecond, tz)) => {
            Some(ScalarValue::TimestampMicrosecond(Some(*v), tz.clone()))
        }
        (SortVal::I64(v), DataType::Timestamp(TimeUnit::Nanosecond, tz)) => {
            Some(ScalarValue::TimestampNanosecond(Some(*v), tz.clone()))
        }
        (SortVal::U64(v), DataType::UInt8) => {
            Some(ScalarValue::UInt8(Some(u8::try_from(*v).ok()?)))
        }
        (SortVal::U64(v), DataType::UInt16) => {
            Some(ScalarValue::UInt16(Some(u16::try_from(*v).ok()?)))
        }
        (SortVal::U64(v), DataType::UInt32) => {
            Some(ScalarValue::UInt32(Some(u32::try_from(*v).ok()?)))
        }
        (SortVal::U64(v), DataType::UInt64) => Some(ScalarValue::UInt64(Some(*v))),
        (SortVal::Bool(b), DataType::Boolean) => Some(ScalarValue::Boolean(Some(*b))),
        (SortVal::Bytes(b), DataType::Utf8) => {
            Some(ScalarValue::Utf8(Some(String::from_utf8(b.clone()).ok()?)))
        }
        (SortVal::Bytes(b), DataType::LargeUtf8) => Some(ScalarValue::LargeUtf8(Some(
            String::from_utf8(b.clone()).ok()?,
        ))),
        (SortVal::Bytes(b), DataType::Utf8View) => Some(ScalarValue::Utf8View(Some(
            String::from_utf8(b.clone()).ok()?,
        ))),
        (SortVal::Bytes(b), DataType::Binary) => Some(ScalarValue::Binary(Some(b.clone()))),
        (SortVal::Bytes(b), DataType::LargeBinary) => {
            Some(ScalarValue::LargeBinary(Some(b.clone())))
        }
        (SortVal::Bytes(b), DataType::BinaryView) => Some(ScalarValue::BinaryView(Some(b.clone()))),
        _ => None,
    }
}

/// Builds a non-strict leading-key bound expression (`<=` for ASC, `>=` for
/// DESC, plus `OR col IS NULL` when `NULLS FIRST` on a nullable column) so
/// equal boundary keys (`Ordering::Equal`) and NULL ordering are always
/// preserved exactly.
fn build_dynamic_bound_expr(
    col_expr: &Arc<dyn PhysicalExpr>,
    worst: &SortVal,
    dt: &DataType,
    opts: SortOptions,
    nullable: bool,
) -> Option<Arc<dyn PhysicalExpr>> {
    if matches!(worst, SortVal::Null) {
        return opts
            .nulls_first
            .then(|| Arc::new(IsNullExpr::new(Arc::clone(col_expr))) as Arc<dyn PhysicalExpr>);
    }
    let scalar = sort_val_to_scalar(worst, dt)?;
    let op = if opts.descending {
        Operator::GtEq
    } else {
        Operator::LtEq
    };
    let cmp: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
        Arc::clone(col_expr),
        op,
        Arc::new(Literal::new(scalar)),
    ));
    if opts.nulls_first && nullable {
        Some(Arc::new(BinaryExpr::new(
            cmp,
            Operator::Or,
            Arc::new(IsNullExpr::new(Arc::clone(col_expr))),
        )))
    } else {
        Some(cmp)
    }
}

/// Attempts to pre-admit optional cross-worker partial bound buffers for
/// fixed-width leading sort keys; gracefully declines under tight memory budgets.
fn try_admit_cross_worker_partials(
    primary_dt: &DataType,
    worker_slots: usize,
    heap_limit: usize,
    pool: &Arc<dyn MemoryPool>,
) -> (bool, Option<CrossWorkerPartials>) {
    let fixed_width_primary = !matches!(
        primary_dt,
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    );
    if !fixed_width_primary || worker_slots == 0 || heap_limit == 0 {
        return (false, None);
    }
    let total_entries = worker_slots.saturating_mul(heap_limit);
    let est_bytes = worker_slots
        .saturating_mul(size_of::<Vec<SortVal>>())
        .saturating_add(
            total_entries
                .saturating_mul(size_of::<SortVal>())
                .saturating_mul(2),
        );
    let mut reservation = FusedReservation::new("VortexTopKScanExec[shared_bound_partials]", pool);
    if reservation.sync_exact(est_bytes).is_err() {
        return (false, None);
    }
    let slots: Vec<Vec<SortVal>> = (0..worker_slots)
        .map(|_| Vec::with_capacity(heap_limit))
        .collect();
    let combined = Vec::with_capacity(total_entries);
    let actual_bytes = slots
        .capacity()
        .saturating_mul(size_of::<Vec<SortVal>>())
        .saturating_add(
            slots
                .iter()
                .map(|s| s.capacity().saturating_mul(size_of::<SortVal>()))
                .sum::<usize>(),
        )
        .saturating_add(combined.capacity().saturating_mul(size_of::<SortVal>()));
    let _ = reservation.sync_exact(actual_bytes);
    (
        true,
        Some(CrossWorkerPartials {
            slots,
            combined,
            _reservation: reservation,
        }),
    )
}

/// Builds the execution-scoped [`Phase1ScanHandle`] and [`SharedTopKBound`],
/// pushing a [`DynamicFilterPhysicalExpr`] on the leading sort column into a
/// local clone of `spec.phase1_source` so subsequent waves and granules prune
/// losing rows before decoding payload or filter columns while leaving
/// `spec.phase1_source` immutable and cache-safe.
fn build_phase1_scan_and_shared_bound(
    spec: &TopKScanSpec,
    worker_slots: usize,
    worker_cancel: &CancellationToken,
    pool: &Arc<dyn MemoryPool>,
) -> (Arc<Phase1ScanHandle>, Arc<SharedTopKBound>) {
    let primary_dt = spec.narrow_types[spec.sort_narrow_indices[0]].clone();
    let primary_opts = spec.sort_options[0];
    let file_schema = spec.phase1_config.file_schema();
    let (file_col_idx, primary_nullable) = file_schema
        .index_of(&spec.leading_col_name)
        .ok()
        .map_or((None, true), |idx| {
            (Some(idx), file_schema.field(idx).is_nullable())
        });

    let (mut phase1_source, mut phase1_config, row_filter) =
        match lift_phase1_row_filter(spec, worker_cancel, pool) {
            Some((source, config, filter)) => (source, config, Some(filter)),
            None => (spec.phase1_source.clone(), spec.phase1_config.clone(), None),
        };
    // Every eligible plan reads the sort column lazily, filtered or not: a
    // lifted filter on that column judges its unexpanded dictionaries entry
    // by entry, and one on another column never touches them.
    let pushed = phase1_source.predicate().map_or_else(Vec::new, |pred| {
        datafusion::physical_expr::utils::split_conjunction(pred)
            .into_iter()
            .map(Arc::clone)
            .collect()
    });
    let lazy_sort_col = lazy_front_coded_col(spec, &pushed)
        .map(|col| crate::vortex_scan::scoped_bind_hash_only_cols(&phase1_source, [col]));
    let mut dynamic_filter = None;

    // A lazily read sort column cannot be filtered by Vortex: its dictionary
    // values reach the scan still front-coded.
    let supports_dynamic_bound =
        !matches!(primary_dt, DataType::Float32 | DataType::Float64) && lazy_sort_col.is_none();
    if supports_dynamic_bound && let Some(col_idx) = file_col_idx {
        let col_expr: Arc<dyn PhysicalExpr> =
            Arc::new(Column::new(&spec.leading_col_name, col_idx));
        let dyn_expr = Arc::new(DynamicFilterPhysicalExpr::new(
            vec![Arc::clone(&col_expr)],
            Arc::new(Literal::new(ScalarValue::Boolean(Some(true)))),
        ));
        if let Ok(prop) = FileSource::try_pushdown_filters(
            &phase1_source,
            vec![Arc::clone(&dyn_expr) as Arc<dyn PhysicalExpr>],
            &ConfigOptions::default(),
        ) && let Some(updated_node) = prop.updated_node
            && let Some(updated_vs) = updated_node.downcast_ref::<VortexSource>()
        {
            let bound_vs = Arc::new(updated_vs.clone());
            crate::vortex_scan::bind_source_attempt_context(
                &bound_vs,
                Some(worker_cancel.clone()),
                Some(Arc::clone(pool)),
            );
            phase1_source = (*bound_vs).clone();
            phase1_config.file_source = bound_vs as Arc<dyn FileSource>;
            dynamic_filter = Some((col_expr, dyn_expr));
        }
    }

    let heap_limit = spec.heap_limit();
    let (track_cross_worker, partials) =
        try_admit_cross_worker_partials(&primary_dt, worker_slots, heap_limit, pool);

    let bound = Arc::new(SharedTopKBound {
        primary_opts,
        primary_dt,
        primary_nullable,
        heap_limit,
        track_cross_worker,
        armed: AtomicBool::new(false),
        dynamic_filter,
        worst_primary: Mutex::new(None),
        worker_partials: Mutex::new(partials),
    });
    let scan = Arc::new(Phase1ScanHandle {
        source: phase1_source,
        config: phase1_config,
        row_filter,
        lazy_sort_col,
    });
    (scan, bound)
}

/// Checks whether a morsel carrying per-granule [`GranuleStats`] or per-part
/// [`PartSortEvidence`] can be pruned against the tightest active worst
/// primary key without opening the file/granule.
fn can_prune_morsel_by_bounds(
    morsel: &TopKMorsel,
    spec: &TopKScanSpec,
    heap: &BinaryHeap<HeapEntry>,
    shared_bound: &SharedTopKBound,
) -> bool {
    let primary_dt = &spec.narrow_types[spec.sort_narrow_indices[0]];
    let primary_opts = spec.sort_options[0];
    let local_worst = (heap.len() >= spec.heap_limit())
        .then(|| heap.peek().map(|w| w.keys[0].clone()))
        .flatten();
    let shared_worst = shared_bound.current_worst();
    let worst_primary = match (local_worst, shared_worst) {
        (Some(l), Some(s)) => {
            if l.cmp_with(&s, primary_opts) == Ordering::Less {
                l
            } else {
                s
            }
        }
        (Some(l), None) => l,
        (None, Some(s)) => s,
        (None, None) => return false,
    };

    if let Some(granule) = &morsel.granule_stats {
        return can_prune_granule(granule, primary_dt, &worst_primary, primary_opts);
    }
    let Some(leading_field_id) = spec.leading_field_id else {
        return false;
    };
    let Some(evidence) = morsel.file.extensions.get::<PartSortEvidence>() else {
        return false;
    };
    let Some(index) = &evidence.prepared_index else {
        return false;
    };
    let Some(col_stats) = index
        .columns
        .iter()
        .find(|col| col.col_id == leading_field_id)
    else {
        return false;
    };
    can_prune_granule(
        &col_stats.file_stats,
        primary_dt,
        &worst_primary,
        primary_opts,
    )
}

/// One touched physical file's Phase 2 late-materialization request, holding
/// winning `(row_idx, rank_pos)` pairs sorted strictly ascending by `row_idx`.
struct Phase2FileTask {
    /// Compact index into [`Phase2FileHandles`] (`0..num_files`) identifying
    /// the winning physical Vortex file.
    win_idx: usize,
    /// Winning `(row_idx, rank_pos)` pairs in strictly ascending `row_idx` order.
    row_ranks: Vec<(u64, usize)>,
}

/// Estimates the heap bytes retained by one opened [`vortex::file::VortexFile`]
/// (its footer, layout tree, and segment map via [`CachedVortexMetadata::memory_size`])
/// plus the per-file [`vortex::layout::scan::v2::ScanCache`] segment-range index.
fn retained_vortex_file_bytes(vxf: &vortex::file::VortexFile) -> usize {
    let meta = CachedVortexMetadata::new(vxf);
    let footer_bytes = FileMetadata::memory_size(&meta);
    let seg_ranges_bytes = vxf
        .footer()
        .segment_map()
        .len()
        .saturating_mul(size_of::<(u64, u64)>());
    size_of::<vortex::file::VortexFile>()
        .saturating_add(footer_bytes)
        .saturating_add(seg_ranges_bytes)
}

/// Retained per-winning-file handles carried from Phase 1 into Phase 2 and
/// bound to a shared [`FusedReservation`].
///
/// Field declaration order is significant: `winning_files`, `opened_files`,
/// and `opened_file_flags` MUST be declared before `_reservation` so every
/// retained handle is dropped BEFORE the memory reservation releases — even
/// when the outer execution future is dropped while spawned Phase-2 worker
/// tasks are still unwinding.
struct Phase2FileHandles {
    /// Winning physical Vortex files indexed by compact winning-file slot (`0..num_files`).
    winning_files: Vec<PartitionedFile>,
    /// Opened [`vortex::file::VortexFile`] handles retained from Phase 1
    /// scheduling, indexed by compact slot.
    opened_files: Vec<Option<Arc<vortex::file::VortexFile>>>,
    /// Per-winning-file atomic flags tracking whether each physical file has
    /// already been opened during this query execution.
    opened_file_flags: Vec<AtomicBool>,
    /// Shared memory reservation covering all retained handles above until the
    /// last owner (coordinator or spawned worker) drops.
    _reservation: Arc<FusedReservation>,
}

/// Type alias for one Phase 2 file's gathered non-empty batches paired with
/// its ascending `(row_idx, rank_pos)` locators.
type Phase2GatheredFile = (Vec<RecordBatch>, Vec<(u64, usize)>);

/// Result of fetching one winning physical file's selected rows in Phase 2.
struct Phase2FetchedFile {
    /// Non-empty Arrow batches yielded by the coalesced `Selection::IncludeByIndex` scan.
    batches: Vec<RecordBatch>,
    /// Strictly ascending `(row_idx, rank_pos)` locators returned for rank mapping.
    row_ranks: Vec<(u64, usize)>,
    /// Total Arrow array memory bytes across `batches`.
    batch_bytes: usize,
    /// Backing `Vec<RecordBatch>` capacity bytes charged until `batches` is drained.
    batches_vec_bytes: usize,
}

/// Type alias for one Phase 2 worker's gathered per-file results paired with
/// their retained byte count and [`FusedReservation`].
type Phase2WorkerOutput = (Vec<Phase2GatheredFile>, usize, FusedReservation);

/// Production drain batch boundary (`8,192` rows) shared with
/// [`crate::aggregate_exec::output::OUTPUT_BATCH_ROWS`].
pub(crate) const TOP_K_DRAIN_BATCH_ROWS: usize = crate::aggregate_exec::output::OUTPUT_BATCH_ROWS;

/// Drains `sorted` in production [`TOP_K_DRAIN_BATCH_ROWS`] (`8,192`-row)
/// slices without allocating, invoking fallible `on_batch` for each slice and
/// returning the number of batches emitted.
///
/// # Errors
///
/// Propagates the first [`DataFusionError`] returned by `on_batch`.
pub(crate) fn try_drain_sorted_in_batches<T>(
    sorted: &[T],
    mut on_batch: impl FnMut(&[T]) -> DataFusionResult<()>,
) -> DataFusionResult<usize> {
    let mut batches = 0usize;
    for chunk in sorted.chunks(TOP_K_DRAIN_BATCH_ROWS) {
        on_batch(chunk)?;
        batches = batches.saturating_add(1);
    }
    Ok(batches)
}

/// Emits Phase 1 `winners` directly into `<=` [`TOP_K_DRAIN_BATCH_ROWS`]-row
/// Arrow [`RecordBatch`]es through [`try_drain_sorted_in_batches`], pre-admitting
/// per-chunk builder estimates against `pool` before allocating and retaining
/// exact output bytes in [`RetainedBatches`].
///
/// # Errors
///
/// Returns [`DataFusionError`] if reserving output memory or constructing any
/// direct-emitted [`RecordBatch`] fails.
fn emit_direct_winners_in_batches(
    winners: &[HeapEntry],
    direct_map: &[usize],
    output_schema: &SchemaRef,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<RetainedBatches> {
    let mut emit_res = FusedReservation::new("VortexTopKScanExec[direct_emit]", pool);
    let mut total_est_bytes = 0usize;
    let batch_count = try_drain_sorted_in_batches(winners, |chunk| {
        total_est_bytes = total_est_bytes.saturating_add(estimate_direct_emit_bytes(
            chunk,
            direct_map,
            output_schema,
        ));
        Ok(())
    })?;
    let vec_bytes = batch_count.saturating_mul(size_of::<RecordBatch>());
    emit_res.sync_exact(total_est_bytes.saturating_add(vec_bytes))?;
    let mut batches = Vec::with_capacity(batch_count);
    let mut actual_bytes = 0usize;
    let _ = try_drain_sorted_in_batches(winners, |chunk| {
        let batch = emit_direct_from_winners(chunk, direct_map, output_schema)?;
        actual_bytes = actual_bytes.saturating_add(batch.get_array_memory_size());
        batches.push(batch);
        Ok(())
    })?;
    emit_res.sync_exact(actual_bytes)?;
    Ok(RetainedBatches::from_parts(batches, vec![emit_res]))
}

/// Interleaves Phase 2 `fetched_batches` according to `interleave_idx` in
/// `<=` [`TOP_K_DRAIN_BATCH_ROWS`]-row output chunks through
/// [`try_drain_sorted_in_batches`], pre-admitting peak memory alongside
/// `fetched_batches`, releasing Phase 2 input buffers, and returning
/// [`RetainedBatches`] charged to exact output bytes.
///
/// # Errors
///
/// Returns [`DataFusionError`] if memory admission, Arrow batch interleaving,
/// or column remapping fails.
fn interleave_phase2_in_batches(
    fetched_batches: Vec<RecordBatch>,
    worker_reservations: Vec<FusedReservation>,
    interleave_idx: Vec<(usize, usize)>,
    phase2_col_remap: Option<&[usize]>,
    output_schema: &SchemaRef,
    retained_bytes: usize,
    mut phase2_res: FusedReservation,
) -> DataFusionResult<RetainedBatches> {
    let total_fetched_bytes: usize = fetched_batches
        .iter()
        .map(RecordBatch::get_array_memory_size)
        .sum();
    let batch_refs_bytes = fetched_batches
        .len()
        .saturating_mul(size_of::<&RecordBatch>());
    let out_batch_count = interleave_idx.len().div_ceil(TOP_K_DRAIN_BATCH_ROWS);
    let out_vec_bytes = out_batch_count.saturating_mul(size_of::<RecordBatch>());
    let peak_base = retained_bytes
        .saturating_add(batch_refs_bytes)
        .saturating_add(out_vec_bytes);
    phase2_res.sync_exact(peak_base.saturating_add(total_fetched_bytes))?;
    let batch_refs: Vec<&RecordBatch> = fetched_batches.iter().collect();
    let mut out_batches = Vec::with_capacity(out_batch_count);
    let mut total_out_bytes = 0usize;
    let _ = try_drain_sorted_in_batches(&interleave_idx, |chunk| {
        let interleaved = interleave_record_batch(&batch_refs, chunk)?;
        let batch = if let Some(remap) = phase2_col_remap {
            let cols: Vec<ArrayRef> = remap
                .iter()
                .map(|&idx| Arc::clone(interleaved.column(idx)))
                .collect();
            RecordBatch::try_new(Arc::clone(output_schema), cols)
                .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?
        } else {
            interleaved
        };
        total_out_bytes = total_out_bytes.saturating_add(batch.get_array_memory_size());
        if total_out_bytes > total_fetched_bytes {
            phase2_res.sync_exact(peak_base.saturating_add(total_out_bytes))?;
        }
        out_batches.push(batch);
        Ok(())
    })?;
    drop(fetched_batches);
    drop(worker_reservations);
    drop(interleave_idx);
    phase2_res.sync_exact(total_out_bytes)?;
    Ok(RetainedBatches::from_parts(out_batches, vec![phase2_res]))
}

/// Transfers bounded entries from one worker run iterator `(worker_entries,
/// worker_backing_bytes, worker_heap_bytes, worker_res)` into `(global_heap,
/// global_bytes, global_res)` without double-charging `MemoryPool`, returning
/// the exact number of worker entries drained.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `global_res` or
/// `worker_res` fails to resize.
pub(crate) fn merge_worker_iter_into_global_heap<T: Ord, I: IntoIterator<Item = T>>(
    worker_run: (I, usize, usize, FusedReservation),
    heap_limit: usize,
    global: (&mut BinaryHeap<T>, &mut usize, &mut FusedReservation),
    entry_bytes_fn: impl Fn(&T) -> usize,
    is_better_than_worst: impl Fn(&T, &T) -> bool,
) -> DataFusionResult<usize> {
    let (worker_entries, worker_vec_backing, mut worker_heap_bytes, mut worker_res) = worker_run;
    let (global_heap, global_bytes, global_res) = global;
    let mut drained = 0usize;
    for entry in worker_entries {
        drained = drained.saturating_add(1);
        let entry_bytes = entry_bytes_fn(&entry);
        worker_heap_bytes = worker_heap_bytes.saturating_sub(entry_bytes);
        worker_res.sync_exact(worker_vec_backing.saturating_add(worker_heap_bytes))?;
        if global_heap.len() < heap_limit {
            let next_bytes = global_bytes.saturating_add(entry_bytes);
            let next_total = next_bytes.saturating_add(
                global_heap
                    .capacity()
                    .saturating_mul(std::mem::size_of::<T>()),
            );
            global_res.sync_exact(next_total)?;
            *global_bytes = next_bytes;
            global_heap.push(entry);
        } else if let Some(worst) = global_heap.peek()
            && is_better_than_worst(&entry, worst)
        {
            let next_bytes = global_bytes
                .saturating_sub(entry_bytes_fn(worst))
                .saturating_add(entry_bytes);
            let next_total = next_bytes.saturating_add(
                global_heap
                    .capacity()
                    .saturating_mul(std::mem::size_of::<T>()),
            );
            global_res.sync_exact(next_total)?;
            let _ = global_heap.pop().expect("non-empty heap");
            *global_bytes = next_bytes;
            global_heap.push(entry);
        }
    }
    drop(worker_res);
    let global_total = global_bytes.saturating_add(
        global_heap
            .capacity()
            .saturating_mul(std::mem::size_of::<T>()),
    );
    global_res.sync_exact(global_total)?;
    Ok(drained)
}

/// Transfers bounded entries from one worker run `(worker_entries, worker_heap_bytes,
/// worker_res)` into `(global_heap, global_bytes, global_res)` without
/// double-charging `MemoryPool`, returning the exact number of worker entries
/// drained.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `global_res` or
/// `worker_res` fails to resize.
pub(crate) fn merge_worker_run_into_global_heap<T: Ord>(
    worker_run: (Vec<T>, usize, FusedReservation),
    heap_limit: usize,
    global: (&mut BinaryHeap<T>, &mut usize, &mut FusedReservation),
    entry_bytes_fn: impl Fn(&T) -> usize,
    is_better_than_worst: impl Fn(&T, &T) -> bool,
) -> DataFusionResult<usize> {
    let (worker_entries, worker_heap_bytes, worker_res) = worker_run;
    let worker_vec_backing = worker_entries
        .capacity()
        .saturating_mul(std::mem::size_of::<T>());
    merge_worker_iter_into_global_heap(
        (
            worker_entries,
            worker_vec_backing,
            worker_heap_bytes,
            worker_res,
        ),
        heap_limit,
        global,
        entry_bytes_fn,
        is_better_than_worst,
    )
}

/// Transfers bounded Phase 1 candidate entries from one worker's reservation
/// into `global_heap` without double-charging `MemoryPool`, tightening
/// `shared_bound` (and any pushed dynamic bound filter) once `global_heap`
/// reaches `heap_limit`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `global_res` or
/// `worker_res` fails to resize.
fn merge_worker_entries_into_global_heap(
    worker_run: (Vec<HeapEntry>, usize, FusedReservation),
    heap_limit: usize,
    global: (
        &mut BinaryHeap<HeapEntry>,
        &mut usize,
        &mut FusedReservation,
    ),
    shared_bound: &SharedTopKBound,
) -> DataFusionResult<()> {
    let global_heap = &mut *global.0;
    let global_bytes = &mut *global.1;
    let global_res = &mut *global.2;
    let _ = merge_worker_run_into_global_heap(
        worker_run,
        heap_limit,
        (global_heap, global_bytes, global_res),
        HeapEntry::heap_bytes,
        |entry, worst| entry.cmp_order(worst) == Ordering::Less,
    )?;
    if global_heap.len() >= heap_limit
        && let Some(worst) = global_heap.peek()
    {
        shared_bound.tighten(&worst.keys[0]);
    }
    Ok(())
}

/// Estimates the SwissTable (`hashbrown`) backing allocation in bytes for a
/// [`HashMap`] sized to hold `len` entries without reallocation:
/// `max(8, ceil(len * 8 / 7).next_power_of_two()) * (size_of::<(K, V)>() + 1) + 16`.
#[inline]
const fn swiss_table_backing_bytes<K, V>(len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let min_slots = len.saturating_mul(8).div_ceil(7);
    let pow2 = match min_slots.checked_next_power_of_two() {
        Some(v) => v,
        None => usize::MAX,
    };
    let buckets = if pow2 < 8 { 8 } else { pow2 };
    buckets
        .saturating_mul(size_of::<(K, V)>().saturating_add(1))
        .saturating_add(16)
}

/// Counts physical input files in `file_scan_config` and computes the initial
/// pre-admission byte footprint for `unique_files`, `file_caches`,
/// `raw_morsels`, and the `path_to_idx` SwissTable + location strings.
/// Estimates the owned heap bytes (excluding the inline `size_of::<PartitionedFile>()`
/// already accounted for by its enclosing `Vec` slot) retained by one
/// [`PartitionedFile`] clone: `ObjectMeta` strings (`location`, `e_tag`,
/// `version`), `partition_values` scalars, optional `ordering`, and the
/// `extensions` map backing table.
pub(super) fn partitioned_file_owned_bytes(file: &PartitionedFile) -> usize {
    const EXT_ENTRY_BYTES: usize =
        size_of::<(std::any::TypeId, Arc<dyn Any + Send + Sync>)>().saturating_add(1);

    let path_bytes = file.object_meta.location.as_ref().len();
    let e_tag_bytes = file.object_meta.e_tag.as_ref().map_or(0, String::len);
    let version_bytes = file.object_meta.version.as_ref().map_or(0, String::len);
    let partition_bytes: usize = file
        .partition_values
        .iter()
        .map(datafusion::common::ScalarValue::size)
        .fold(0_usize, usize::saturating_add);
    let ordering_bytes = file
        .ordering
        .as_ref()
        .map_or(0, |o| o.len().saturating_mul(size_of::<PhysicalSortExpr>()));
    let ext_entries = file.extensions.len().saturating_add(1);
    let ext_buckets = ext_entries
        .checked_next_power_of_two()
        .unwrap_or(ext_entries)
        .max(4);
    let ext_map_bytes = ext_buckets.saturating_mul(EXT_ENTRY_BYTES);
    let access_plan_bytes = file
        .extensions
        .get::<VortexAccessPlan>()
        .and_then(VortexAccessPlan::row_ranges)
        .map_or(0, |ranges| {
            ranges
                .len()
                .saturating_mul(size_of::<std::ops::Range<u64>>())
        });

    path_bytes
        .saturating_add(e_tag_bytes)
        .saturating_add(version_bytes)
        .saturating_add(partition_bytes)
        .saturating_add(ordering_bytes)
        .saturating_add(ext_map_bytes)
        .saturating_add(access_plan_bytes)
}

/// Estimates heap bytes owned by one [`StatScalar`].
#[inline]
const fn stat_scalar_heap_bytes(scalar: &StatScalar) -> usize {
    match scalar {
        StatScalar::Bytes(v) => v.capacity(),
        _ => 0,
    }
}

/// Estimates heap bytes owned by one [`GranuleStats`]'s variable-length bounds.
#[inline]
fn granule_stats_heap_bytes(stats: &GranuleStats) -> usize {
    stats
        .min
        .as_ref()
        .map_or(0, stat_scalar_heap_bytes)
        .saturating_add(stats.max.as_ref().map_or(0, stat_scalar_heap_bytes))
}

/// Sums the owned heap bytes of all [`PartitionedFile`] clones and optional
/// [`GranuleStats`] variable-length bounds inside `morsels`.
fn morsels_owned_bytes(morsels: &[TopKMorsel]) -> usize {
    morsels
        .iter()
        .map(|m| {
            partitioned_file_owned_bytes(&m.file)
                .saturating_add(m.granule_stats.as_ref().map_or(0, granule_stats_heap_bytes))
        })
        .fold(0_usize, usize::saturating_add)
}

/// Counts raw file entries across `file_scan_config.file_groups` and estimates
/// the initial scheduling-table bytes (`TopKMorsel`, deduplicated
/// `PartitionedFile`, `ScanCache`, retained `VortexFile` slot, atomic open
/// flags, owned path/extension bytes, and path-dedup `HashMap` backing) so
/// Phase 1 pre-admits them on `sched_res` before allocation.
fn estimate_raw_schedule_bytes(file_scan_config: &FileScanConfig) -> (usize, usize) {
    let mut total_raw_files = 0usize;
    let mut total_loc_bytes = 0usize;
    let mut total_file_owned_bytes = 0usize;
    for group in &file_scan_config.file_groups {
        for file in group.iter() {
            total_raw_files = total_raw_files.saturating_add(1);
            total_loc_bytes =
                total_loc_bytes.saturating_add(file.object_meta.location.as_ref().len());
            total_file_owned_bytes =
                total_file_owned_bytes.saturating_add(partitioned_file_owned_bytes(file));
        }
    }
    let raw_sched_bytes = total_raw_files
        .saturating_mul(
            size_of::<TopKMorsel>()
                .saturating_add(size_of::<PartitionedFile>())
                .saturating_add(size_of::<vortex::layout::scan::v2::ScanCache>())
                .saturating_add(size_of::<Option<Arc<vortex::file::VortexFile>>>())
                .saturating_add(size_of::<AtomicBool>()),
        )
        .saturating_add(total_file_owned_bytes.saturating_mul(2))
        .saturating_add(swiss_table_backing_bytes::<String, u32>(total_raw_files))
        .saturating_add(total_loc_bytes);
    (total_raw_files, raw_sched_bytes)
}

/// Counts the expected number of leaf fields beneath `dtype` by recursing
/// through nested `DType::Struct` children.
fn expected_dtype_leaf_count(dtype: &vortex::dtype::DType) -> usize {
    match dtype {
        vortex::dtype::DType::Struct(fields, _) => fields
            .fields()
            .map(|child| expected_dtype_leaf_count(&child))
            .fold(0_usize, usize::saturating_add),
        _ => 1,
    }
}

/// Extracts a proven decoded-byte upper bound for `varlen_col_names` from a
/// Vortex [`Footer`]: each top-level Variant column's exact
/// `wyrd.variant.v1` layout total, which file statistics never hold, and
/// every other column's exact `UncompressedSizeInBytes` leaf statistics.
///
/// Returns `Some(0)` when `varlen_col_names` is empty, `Some(bytes)` only
/// when every projected column is covered by an exact bound, or `None` if any
/// projected column or leaf is missing or inexact so callers fail closed
/// before Phase-2 materialization.
fn footer_varlen_uncompressed_bytes(
    footer: &vortex::file::Footer,
    varlen_col_names: &[String],
) -> Option<usize> {
    let mut total = 0_u64;
    for col_name in varlen_col_names {
        total = total.saturating_add(footer_column_uncompressed_bytes(footer, col_name)?);
    }
    Some(usize::try_from(total).unwrap_or(usize::MAX))
}

/// Exact uncompressed bytes of top-level column `col_name`: a Variant's
/// layout total, or else the sum of its leaves' exact
/// `UncompressedSizeInBytes` statistics, required for **every** leaf beneath
/// it (Struct descendants included).
///
/// Returns `None` when the column has no such bound: a leaf without
/// statistics or with an inexact one, or fewer exact leaves than its dtype
/// holds.
fn footer_column_uncompressed_bytes(footer: &vortex::file::Footer, col_name: &str) -> Option<u64> {
    if let Some(bytes) = crate::vortex::evidence::variant_column_bytes(footer, col_name) {
        return Some(bytes);
    }
    let statistics = footer.statistics()?;
    let requested = vortex::array::stats::Stat::UncompressedSizeInBytes.aggregate_fn()?;
    let paths = statistics.paths();
    let expected_leaves = footer
        .dtype()
        .as_struct_fields_opt()
        .and_then(|sf| sf.field(col_name))
        .map_or(1, |dtype| expected_dtype_leaf_count(&dtype));

    let mut total = 0_u64;
    let mut exact_leaves = 0_usize;
    for (idx, path) in paths.iter().enumerate() {
        let is_leaf = !paths.iter().any(|other| {
            other.parts().len() > path.parts().len() && other.parts().starts_with(path.parts())
        });
        if !is_leaf || path.parts().first().and_then(|p| p.as_name()) != Some(col_name) {
            continue;
        }
        let (aggregates, _) = statistics.get(idx);
        let vortex::array::stats::Precision::Exact(size) = aggregates.get(&requested) else {
            return None;
        };
        total = total.saturating_add(size.as_primitive_opt()?.typed_value::<u64>()?);
        exact_leaves = exact_leaves.saturating_add(1);
    }
    // Fail closed whenever any projected variable-length or nested column
    // (including Struct descendants) lacks complete
    // `Precision::Exact(UncompressedSizeInBytes)` across every leaf.
    (exact_leaves > 0 && exact_leaves >= expected_leaves).then_some(total)
}

/// Expands split morsels from `scheduler` while pre-admitting both `Vec`
/// growth and each cloned [`PartitionedFile`]'s owned heap bytes against
/// `sched_res` BEFORE `pop_pilot()` allocates the clone.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if admitting the next
/// morsel exceeds the query memory pool, or [`DataFusionError::Execution`] if
/// a split morsel references an unknown physical file path.
fn expand_split_morsels(
    scheduler: &MorselScheduler,
    path_to_idx: &std::collections::HashMap<String, u32>,
    live_base_bytes: usize,
    max_morsel_owned_bytes: usize,
    sched_res: &mut FusedReservation,
) -> DataFusionResult<(Vec<TopKMorsel>, usize)> {
    let mut split_morsels: Vec<TopKMorsel> = Vec::new();
    let mut split_owned_bytes = 0_usize;
    loop {
        let next_cap = if split_morsels.len() == split_morsels.capacity() {
            split_morsels.capacity().saturating_mul(2).max(16)
        } else {
            split_morsels.capacity()
        };
        sched_res.sync_exact(
            live_base_bytes
                .saturating_add(next_cap.saturating_mul(size_of::<TopKMorsel>()))
                .saturating_add(split_owned_bytes)
                .saturating_add(max_morsel_owned_bytes),
        )?;
        let Some(m) = scheduler.pop_pilot() else {
            break;
        };
        let loc = m.file.object_meta.location.to_string();
        let file_idx = *path_to_idx.get(&loc).ok_or_else(|| {
            DataFusionError::Execution(format!(
                "missing physical file index for split morsel {loc}"
            ))
        })?;
        split_owned_bytes = split_owned_bytes.saturating_add(partitioned_file_owned_bytes(&m.file));
        split_morsels.push(TopKMorsel {
            group_idx: m.group_idx,
            file: m.file,
            file_idx,
            granule_stats: None,
            ordered_prunable: false,
            granule_count: 1,
        });
    }
    Ok((split_morsels, split_owned_bytes))
}
