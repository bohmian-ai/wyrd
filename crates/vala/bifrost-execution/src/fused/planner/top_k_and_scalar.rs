/// Returns `true` when at least one unsliced file without a pre-existing
/// access plan carries ZoneWalk-eligible or exact multi-granule
/// `PreparedFileIndex` bounds for `leading_field_id`.
fn has_evidence_prunable_file(
    coalesced_files: &[(usize, datafusion::datasource::listing::PartitionedFile)],
    leading_field_id: u32,
    leading_dt: &DataType,
    leading_sort: &PhysicalSortExpr,
) -> bool {
    coalesced_files.iter().any(|(_, file)| {
        file.range.is_none()
            && file
                .extensions
                .get::<vortex_datafusion::VortexAccessPlan>()
                .is_none()
            && file
                .extensions
                .get::<super::top_k_scan::PartSortEvidence>()
                .is_some_and(|ev| {
                    let leading = ev.prepared_index.as_ref().and_then(|idx| {
                        let col = idx.columns.iter().find(|c| c.col_id == leading_field_id)?;
                        Some((idx, col))
                    });
                    // Execution acquires the leading column's granules and
                    // evaluates the walk again, so exact file facts stand in
                    // for granules nobody has demanded yet. A cold plan then
                    // has the shape a warm one would.
                    let undemanded = leading
                        .is_some_and(|(_, col)| !col.granules.is_resident() && col.file_stats.exact);
                    let has_multi_granules = leading.is_some_and(|(idx, col)| {
                        if undemanded {
                            idx.row_count > u64::from(idx.granule_rows)
                        } else {
                            col.granules.len() > 1
                        }
                    });
                    if has_multi_granules
                        && leading.is_some_and(|(_, col)| col.granules.iter().all(|g| g.exact))
                    {
                        return true;
                    }
                    (coalesced_files.len() > 1 || has_multi_granules)
                        && match super::top_k_scan::evaluate_part_zone_walk(
                            ev,
                            leading_field_id,
                            leading_dt,
                            leading_sort.options,
                        ) {
                            super::top_k_scan::ZoneWalkEligibility::Eligible { .. } => true,
                            super::top_k_scan::ZoneWalkEligibility::Declined(reason) => {
                                undemanded
                                    && reason
                                        == super::top_k_scan::ZoneWalkDeclineReason::EmptyGranules
                            }
                        }
                })
    })
}

/// Returns `true` when multiple unsliced files carry exact per-file leading-key
/// bounds (`min_value` for ASC, `max_value` for DESC, plus exact null count
/// when `NULLS FIRST` on a nullable column) so the scan is bound-prunable.
fn has_exact_bounded_multi_file_stats(
    coalesced_files: &[(usize, datafusion::datasource::listing::PartitionedFile)],
    file_col_idx: usize,
    leading_field: &arrow::datatypes::Field,
    leading_sort: &PhysicalSortExpr,
) -> bool {
    let exact_bounded_files = coalesced_files
        .iter()
        .filter(|(_, file)| {
            file.range.is_none()
                && file
                    .extensions
                    .get::<vortex_datafusion::VortexAccessPlan>()
                    .is_none()
                && file.statistics.as_ref().is_some_and(|stats| {
                    stats
                        .column_statistics
                        .get(file_col_idx)
                        .is_some_and(|col_stat| {
                            let bound_exact = if leading_sort.options.descending {
                                matches!(
                                    col_stat.max_value,
                                    datafusion::common::stats::Precision::Exact(_)
                                )
                            } else {
                                matches!(
                                    col_stat.min_value,
                                    datafusion::common::stats::Precision::Exact(_)
                                )
                            };
                            let null_ok = !leading_sort.options.nulls_first
                                || !leading_field.is_nullable()
                                || matches!(
                                    col_stat.null_count,
                                    datafusion::common::stats::Precision::Exact(_)
                                );
                            bound_exact && null_ok
                        })
                })
        })
        .count();
    exact_bounded_files > 1
}

/// Returns `true` when an ordered Top-K is a key-only order over one bare
/// string/binary column: exactly one sort key, a plain scan column, and every
/// output column is that key.
///
/// This is the structural proof [`VortexTopKScanExec`] needs to emit rows
/// straight from Phase 1 and rank each dictionary-encoded segment by entry
/// with exact row multiplicities (output rows of equal keys are
/// indistinguishable). Segments that are not dictionary-encoded keep row
/// ranking, so the proof never depends on the files' physical encoding.
fn is_key_only_string_top_k(
    raw_out_indices: &[usize],
    raw_lex_ordering: &LexOrdering,
    raw_schema: &SchemaRef,
) -> bool {
    let [key] = raw_lex_ordering.as_ref() else {
        return false;
    };
    let Some(col) = (key.expr.as_ref() as &dyn Any).downcast_ref::<Column>() else {
        return false;
    };
    let string_key = raw_schema.fields().get(col.index()).is_some_and(|f| {
        matches!(
            f.data_type(),
            DataType::Utf8
                | DataType::LargeUtf8
                | DataType::Utf8View
                | DataType::Binary
                | DataType::LargeBinary
                | DataType::BinaryView
        )
    });
    string_key && !raw_out_indices.is_empty() && raw_out_indices.iter().all(|&i| i == col.index())
}

/// Returns `true` when a narrow ordered Top-K scan with a numeric/temporal
/// leading sort key has proven exact sort-key bounds making the scan
/// bound-prunable in [`VortexTopKScanExec`] (either via Option-A ZoneWalk /
/// exact multi-granule `PreparedFileIndex` bounds on at least one unsliced
/// file, or exact per-file min/max statistics across multiple unsliced files).
fn has_narrow_numeric_top_k_advantage(
    file_scan_config: &FileScanConfig,
    raw_schema: &SchemaRef,
    leading_sort: &PhysicalSortExpr,
) -> bool {
    let Some(leading_col) = (leading_sort.expr.as_ref() as &dyn Any).downcast_ref::<Column>()
    else {
        return false;
    };
    let Some(leading_field) = raw_schema.fields().get(leading_col.index()) else {
        return false;
    };
    let leading_dt = leading_field.data_type();
    if !is_numeric_orderable_top_k_key(leading_dt) {
        return false;
    }

    let coalesced_files =
        super::top_k_scan::coalesce_full_file_ranges(&file_scan_config.file_groups);

    if let Some(leading_field_id) = leading_field
        .metadata()
        .get("PARQUET:field_id")
        .and_then(|raw| raw.parse::<u32>().ok())
        && has_evidence_prunable_file(&coalesced_files, leading_field_id, leading_dt, leading_sort)
    {
        return true;
    }

    let Ok(file_col_idx) = file_scan_config
        .file_schema()
        .index_of(leading_field.name())
    else {
        return false;
    };
    has_exact_bounded_multi_file_stats(&coalesced_files, file_col_idx, leading_field, leading_sort)
}

// ---------------------------------------------------------------------------
// Journey 3.6b: Unordered grouped LIMIT K completion
// ---------------------------------------------------------------------------

/// Peels a limit/coalesce/projection wrapper above an unordered grouped
/// `AggregateExec`, returning `(effective_limit, outer_agg, proj_map)`.
fn peel_unordered_limit_root(
    node: &Arc<dyn ExecutionPlan>,
) -> Option<(usize, &AggregateExec, Option<Vec<usize>>)> {
    let (limit, mut cur) = if let Some(glim) = node.downcast_ref::<GlobalLimitExec>() {
        if glim.skip() != 0 {
            return None;
        }
        (glim.fetch()?, glim.input())
    } else if let Some(llim) = node.downcast_ref::<LocalLimitExec>() {
        (llim.fetch(), llim.input())
    } else if let Some(coalesce) = node.downcast_ref::<CoalescePartitionsExec>() {
        (coalesce.fetch()?, coalesce.input())
    } else {
        let agg = node.downcast_ref::<AggregateExec>()?;
        (agg.fetch()?, node)
    };

    let mut proj_map: Option<Vec<usize>> = None;
    let mut effective_limit = limit;
    loop {
        if let Some(c) = cur.downcast_ref::<CoalescePartitionsExec>() {
            if let Some(f) = c.fetch() {
                effective_limit = effective_limit.min(f);
            }
            cur = c.input();
        } else if let Some(l) = cur.downcast_ref::<LocalLimitExec>() {
            effective_limit = effective_limit.min(l.fetch());
            cur = l.input();
        } else if let Some(p) = cur.downcast_ref::<ProjectionExec>() {
            let map = extract_simple_column_projection(p)?;
            proj_map = match proj_map {
                Some(outer) => compose_col_maps(&outer, Some(&map)),
                None => Some(map),
            };
            cur = p.input();
        } else {
            break;
        }
    }

    let outer_agg = cur.downcast_ref::<AggregateExec>()?;
    if let Some(agg_fetch) = outer_agg.fetch() {
        effective_limit = effective_limit.min(agg_fetch);
    }
    Some((effective_limit, outer_agg, proj_map))
}

/// Builds and validates the output column map for [`FusedUnorderedLimitExec`].
fn map_unordered_limit_output_cols(
    proj_map: Option<Vec<usize>>,
    group_len: usize,
    out_schema: &SchemaRef,
) -> Option<Vec<TwoPassOutputCol>> {
    let agg_indices: Vec<usize> = match proj_map {
        Some(m) => m,
        None => (0..=group_len).collect(),
    };
    if agg_indices.len() != out_schema.fields().len() {
        return None;
    }
    let mut output_col_map = Vec::with_capacity(agg_indices.len());
    for (out_idx, &agg_idx) in agg_indices.iter().enumerate() {
        match agg_idx.cmp(&group_len) {
            std::cmp::Ordering::Equal => {
                if *out_schema.field(out_idx).data_type() != DataType::Int64 {
                    return None;
                }
                output_col_map.push(TwoPassOutputCol::CountStar);
            }
            std::cmp::Ordering::Less => {
                output_col_map.push(TwoPassOutputCol::GroupCol(agg_idx));
            }
            std::cmp::Ordering::Greater => return None,
        }
    }
    Some(output_col_map)
}

/// Attempts to fuse an unordered grouped `LIMIT K` subtree
/// (`GlobalLimitExec(skip=0, fetch=Some(K))`, `LocalLimitExec(K)`,
/// `CoalescePartitionsExec(fetch=Some(K))`, or `AggregateExec(fetch=Some(K))`)
/// over a Vortex leaf into [`FusedUnorderedLimitExec`].
fn try_fuse_unordered_grouped_limit(
    node: &Arc<dyn ExecutionPlan>,
) -> Option<Arc<dyn ExecutionPlan>> {
    let out_schema = node.schema();
    let (effective_limit, outer_agg, proj_map) = peel_unordered_limit_root(node)?;

    let bottom_agg = match outer_agg.mode() {
        AggregateMode::Final | AggregateMode::FinalPartitioned => {
            let child = peel_exchange(outer_agg.input());
            let partial = child.downcast_ref::<AggregateExec>()?;
            if *partial.mode() != AggregateMode::Partial {
                return None;
            }
            partial
        }
        AggregateMode::Single | AggregateMode::SinglePartitioned => outer_agg,
        AggregateMode::Partial | AggregateMode::PartialReduce => return None,
    };

    let group_len = bottom_agg.group_expr().expr().len();
    if group_len == 0
        || bottom_agg.group_expr().groups().len() > 1
        || bottom_agg.filter_expr().iter().any(Option::is_some)
        || bottom_agg.aggr_expr().len() != 1
        || bottom_agg.aggr_expr()[0].is_distinct()
        || !bottom_agg.aggr_expr()[0].order_bys().is_empty()
        || !is_count_star_aggr(&bottom_agg.aggr_expr()[0])
    {
        return None;
    }

    let leaf = match_vortex_leaf(bottom_agg.input())?;

    let mut group_scan_cols = Vec::with_capacity(group_len);
    for (g_expr, _) in bottom_agg.group_expr().expr() {
        let composed = compose_expr_onto_raw(g_expr, &leaf)?;
        let col = (composed.as_ref() as &dyn Any).downcast_ref::<Column>()?;
        let dt = leaf.raw_schema.field(col.index()).data_type().clone();
        if !is_supported_two_pass_key_type(&dt) {
            return None;
        }
        group_scan_cols.push((col.index(), dt));
    }

    let output_col_map = map_unordered_limit_output_cols(proj_map, group_len, &out_schema)?;

    let has_filter = leaf.vortex_source.predicate().is_some();
    Some(Arc::new(FusedUnorderedLimitExec::from_spec(
        FusedUnorderedLimitSpec {
            file_scan_config: leaf.file_scan_config,
            vortex_source: leaf.vortex_source,
            raw_schema: leaf.raw_schema,
            group_scan_cols,
            limit: effective_limit,
            output_col_map,
            output_schema: out_schema,
            has_filter,
        },
    )))
}

/// Extracts a [`LengthMetric`] when `expr` evaluates `character_length` /
/// `char_length` / `length` (on UTF-8) or `octet_length` / `byte_length` (on
/// UTF-8 or binary) directly over `source_scan_col`, peeling any lossless
/// numeric casts DataFusion inserts around the length result for `AVG`/`SUM`
/// and any lossless string/binary representation casts on `source_scan_col`.
fn extract_same_col_length_metric(
    expr: &Arc<dyn PhysicalExpr>,
    leaf: &MatchedLeaf,
    source_scan_col: usize,
) -> Option<LengthMetric> {
    let mut cur = compose_expr_onto_raw(expr, leaf)?;
    // Peel lossless widening/numeric casts inserted by DataFusion around
    // `character_length`/`octet_length` (e.g. `Int32 -> Float64` for `AVG`,
    // `Int32 -> Int64` for `SUM`). Never peel narrowing integer casts.
    while let Some(cast) = (cur.as_ref() as &dyn Any).downcast_ref::<CastExpr>() {
        let inner = cast.expr();
        let inner_dt = inner.data_type(&leaf.raw_schema).ok()?;
        let lossless = matches!(
            (&inner_dt, cast.cast_type()),
            (
                DataType::Int32,
                DataType::Int32 | DataType::Int64 | DataType::UInt64 | DataType::Float64,
            ) | (
                DataType::Int64,
                DataType::Int64 | DataType::UInt64 | DataType::Float64,
            ) | (
                DataType::UInt32,
                DataType::UInt32 | DataType::Int64 | DataType::UInt64 | DataType::Float64,
            ) | (DataType::UInt64, DataType::UInt64 | DataType::Float64)
        );
        if !lossless {
            break;
        }
        cur = Arc::clone(inner);
    }

    let sfn = (cur.as_ref() as &dyn Any).downcast_ref::<ScalarFunctionExpr>()?;
    if sfn.args().len() != 1 {
        return None;
    }

    // Peel optional guaranteed-lossless string/binary representation casts on
    // the length argument (never peeling narrowing casts such as
    // `LargeUtf8 -> Utf8`, `LargeBinary -> Binary`, `Utf8View -> Utf8`, or
    // `BinaryView -> Binary`, which can overflow 32-bit offsets).
    let mut arg = Arc::clone(&sfn.args()[0]);
    while let Some(cast) = (arg.as_ref() as &dyn Any).downcast_ref::<CastExpr>() {
        let inner = cast.expr();
        let inner_dt = inner.data_type(&leaf.raw_schema).ok()?;
        let lossless_str_or_bin = matches!(
            (&inner_dt, cast.cast_type()),
            (
                DataType::Utf8,
                DataType::Utf8 | DataType::Utf8View | DataType::LargeUtf8,
            ) | (DataType::Utf8View, DataType::Utf8View | DataType::LargeUtf8,)
                | (DataType::LargeUtf8, DataType::LargeUtf8)
                | (
                    DataType::Binary,
                    DataType::Binary | DataType::BinaryView | DataType::LargeBinary,
                )
                | (
                    DataType::BinaryView,
                    DataType::BinaryView | DataType::LargeBinary,
                )
                | (DataType::LargeBinary, DataType::LargeBinary)
        );
        if !lossless_str_or_bin {
            break;
        }
        arg = Arc::clone(inner);
    }

    let col = (arg.as_ref() as &dyn Any).downcast_ref::<Column>()?;
    if col.index() != source_scan_col {
        return None;
    }
    let src_dt = leaf.raw_schema.field(source_scan_col).data_type();
    // Verify concrete built-in DataFusion scalar UDF identity (never matching
    // by function name alone) so custom UDFs named `character_length` or
    // `octet_length` are declined.
    let udf_any = sfn.fun().inner().as_ref() as &dyn Any;
    if udf_any.is::<datafusion::functions::string::octet_length::OctetLengthFunc>()
        && is_str_or_bin_type(src_dt)
    {
        Some(LengthMetric::ByteLength)
    } else if udf_any.is::<datafusion::functions::unicode::character_length::CharacterLengthFunc>()
        && matches!(
            src_dt,
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
        )
    {
        Some(LengthMetric::CharLength)
    } else {
        None
    }
}

/// Converts one DataFusion [`AggregateFunctionExpr`] into a
/// [`DictGroupAggKind`] referencing `source_scan_col` (or `COUNT(*)`).
fn match_dict_group_aggr(
    aggr: &Arc<datafusion::physical_expr::aggregate::AggregateFunctionExpr>,
    leaf: &MatchedLeaf,
    source_scan_col: usize,
) -> Option<DictGroupAggKind> {
    let builtin = identify_builtin_scalar_aggr(aggr)?;
    let args = aggr.expressions();
    match builtin {
        BuiltinScalarAggr::Count => {
            if is_count_star_aggr(aggr) {
                return Some(DictGroupAggKind::CountStar);
            }
            if args.len() == 1 {
                let composed = compose_expr_onto_raw(&args[0], leaf)?;
                let col = (composed.as_ref() as &dyn Any).downcast_ref::<Column>()?;
                if col.index() == source_scan_col {
                    return Some(DictGroupAggKind::CountSameCol);
                }
            }
            None
        }
        BuiltinScalarAggr::Avg => {
            if args.len() != 1 || *aggr.field().data_type() != DataType::Float64 {
                return None;
            }
            let metric = extract_same_col_length_metric(&args[0], leaf, source_scan_col)?;
            Some(DictGroupAggKind::AvgLengthSameCol { metric })
        }
        BuiltinScalarAggr::Sum => {
            if args.len() != 1 {
                return None;
            }
            let output_type = aggr.field().data_type().clone();
            if !matches!(
                output_type,
                DataType::Int64 | DataType::UInt64 | DataType::Float64
            ) {
                return None;
            }
            let metric = extract_same_col_length_metric(&args[0], leaf, source_scan_col)?;
            Some(DictGroupAggKind::SumLengthSameCol {
                metric,
                output_type,
            })
        }
        BuiltinScalarAggr::Min | BuiltinScalarAggr::Max => {
            if args.len() != 1 {
                return None;
            }
            let composed = compose_expr_onto_raw(&args[0], leaf)?;
            if let Some(col) = (composed.as_ref() as &dyn Any).downcast_ref::<Column>()
                && col.index() == source_scan_col
            {
                let dt = leaf.raw_schema.field(source_scan_col).data_type().clone();
                if !is_str_or_bin_type(&dt) {
                    return None;
                }
                return Some(if matches!(builtin, BuiltinScalarAggr::Min) {
                    DictGroupAggKind::MinSameCol { data_type: dt }
                } else {
                    DictGroupAggKind::MaxSameCol { data_type: dt }
                });
            }
            let output_type = aggr.field().data_type().clone();
            if !matches!(
                output_type,
                DataType::Int32
                    | DataType::Int64
                    | DataType::UInt32
                    | DataType::UInt64
                    | DataType::Float64
            ) {
                return None;
            }
            let metric = extract_same_col_length_metric(&args[0], leaf, source_scan_col)?;
            Some(if matches!(builtin, BuiltinScalarAggr::Min) {
                DictGroupAggKind::MinLengthSameCol {
                    metric,
                    output_type,
                }
            } else {
                DictGroupAggKind::MaxLengthSameCol {
                    metric,
                    output_type,
                }
            })
        }
    }
}

/// Resolves `expr` (after optional lossless widening cast unwrap) to a direct
/// raw scan column index in `needed_scan_cols` and its [`FieldRef`].
fn resolve_direct_scan_col(
    expr: &Arc<dyn PhysicalExpr>,
    leaf: &MatchedLeaf,
    unwrap_for_output: Option<&DataType>,
    needed_scan_cols: &mut Vec<usize>,
) -> Option<(usize, FieldRef)> {
    let composed = compose_expr_onto_raw(expr, leaf)?;
    let target = match unwrap_for_output {
        Some(out_dt) => unwrap_lossless_numeric_expr(&composed, &leaf.raw_schema, out_dt),
        None => composed,
    };
    let col = (target.as_ref() as &dyn Any).downcast_ref::<Column>()?;
    let scan_idx = col.index();
    let field = Arc::new(leaf.raw_schema.field(scan_idx).clone());
    let pos = intern_col(needed_scan_cols, scan_idx);
    Some((pos, field))
}

/// Built-in DataFusion aggregate implementation identity matched by concrete
/// `AggregateUDFImpl` type (never by string name alone) so custom UDAFs that
/// merely share `count`/`sum`/`avg`/`min`/`max` are rejected.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BuiltinScalarAggr {
    /// Built-in `COUNT(*)` or `COUNT(col)`.
    Count,
    /// Built-in `SUM(col)`.
    Sum,
    /// Built-in `AVG(col)`.
    Avg,
    /// Built-in `MIN(col)`.
    Min,
    /// Built-in `MAX(col)`.
    Max,
}

/// Identifies the concrete built-in DataFusion aggregate implementation for
/// `aggr`, returning `None` for custom or unsupported UDAFs even when they
/// share a built-in function name.
fn identify_builtin_scalar_aggr(
    aggr: &Arc<datafusion::physical_expr::aggregate::AggregateFunctionExpr>,
) -> Option<BuiltinScalarAggr> {
    let any = aggr.fun().inner().as_ref() as &dyn Any;
    if any.is::<datafusion::functions_aggregate::count::Count>() {
        Some(BuiltinScalarAggr::Count)
    } else if any.is::<datafusion::functions_aggregate::sum::Sum>() {
        Some(BuiltinScalarAggr::Sum)
    } else if any.is::<datafusion::functions_aggregate::average::Avg>() {
        Some(BuiltinScalarAggr::Avg)
    } else if any.is::<datafusion::functions_aggregate::min_max::Min>() {
        Some(BuiltinScalarAggr::Min)
    } else if any.is::<datafusion::functions_aggregate::min_max::Max>() {
        Some(BuiltinScalarAggr::Max)
    } else {
        None
    }
}

/// Converts a built-in `MIN`/`MAX` aggregate argument into its [`ScalarAggKind`].
fn match_scalar_minmax_aggr(
    builtin: BuiltinScalarAggr,
    args: &[Arc<dyn PhysicalExpr>],
    leaf: &MatchedLeaf,
    needed_scan_cols: &mut Vec<usize>,
) -> Option<ScalarAggKind> {
    if args.len() != 1 {
        return None;
    }
    let (col_idx, field) = resolve_direct_scan_col(&args[0], leaf, None, needed_scan_cols)?;
    let dt = field.data_type().clone();
    if is_str_or_bin_type(&dt) {
        Some(if builtin == BuiltinScalarAggr::Min {
            ScalarAggKind::MinBytes {
                col_idx,
                data_type: dt,
            }
        } else {
            ScalarAggKind::MaxBytes {
                col_idx,
                data_type: dt,
            }
        })
    } else if is_minmax_numeric_type(&dt) {
        Some(if builtin == BuiltinScalarAggr::Min {
            ScalarAggKind::Min {
                col_idx,
                data_type: dt,
                input_nullable: field.is_nullable(),
            }
        } else {
            ScalarAggKind::Max {
                col_idx,
                data_type: dt,
                input_nullable: field.is_nullable(),
            }
        })
    } else {
        None
    }
}

/// Converts one DataFusion [`AggregateFunctionExpr`] into a [`ScalarAggKind`].
fn match_scalar_aggr(
    aggr: &Arc<datafusion::physical_expr::aggregate::AggregateFunctionExpr>,
    leaf: &MatchedLeaf,
    needed_scan_cols: &mut Vec<usize>,
) -> Option<ScalarAggKind> {
    let builtin = identify_builtin_scalar_aggr(aggr)?;
    let args = aggr.expressions();

    match builtin {
        BuiltinScalarAggr::Count => {
            if is_count_star_aggr(aggr) {
                return Some(ScalarAggKind::CountStar);
            }
            if args.len() == 1 {
                let (col_idx, field) =
                    resolve_direct_scan_col(&args[0], leaf, None, needed_scan_cols)?;
                return Some(ScalarAggKind::Count {
                    col_idx,
                    input_type: field.data_type().clone(),
                });
            }
            None
        }
        BuiltinScalarAggr::Sum => {
            if args.len() != 1 {
                return None;
            }
            let output_type = aggr.field().data_type().clone();
            if !matches!(
                output_type,
                DataType::Int64 | DataType::UInt64 | DataType::Float64
            ) {
                return None;
            }
            let (col_idx, field) =
                resolve_direct_scan_col(&args[0], leaf, Some(&output_type), needed_scan_cols)?;
            let input_type = field.data_type().clone();
            is_numeric_agg_input(&input_type).then_some(ScalarAggKind::Sum {
                col_idx,
                input_type,
                output_type,
                input_nullable: field.is_nullable(),
            })
        }
        BuiltinScalarAggr::Avg => {
            if args.len() != 1 || *aggr.field().data_type() != DataType::Float64 {
                return None;
            }
            let (col_idx, field) = resolve_direct_scan_col(
                &args[0],
                leaf,
                Some(&DataType::Float64),
                needed_scan_cols,
            )?;
            let input_type = field.data_type().clone();
            is_numeric_agg_input(&input_type).then_some(ScalarAggKind::Avg {
                col_idx,
                input_type,
                input_nullable: field.is_nullable(),
            })
        }
        BuiltinScalarAggr::Min | BuiltinScalarAggr::Max => {
            match_scalar_minmax_aggr(builtin, &args, leaf, needed_scan_cols)
        }
    }
}
