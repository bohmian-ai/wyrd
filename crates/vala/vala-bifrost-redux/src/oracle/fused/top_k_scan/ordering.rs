/// Supported owned sort-key value for `<= skip + fetch` Top-K heap entries and
/// exact granule bound comparisons.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SortVal {
    /// SQL `NULL`.
    Null,
    /// Signed 64-bit integer (covers `Int8`/`16`/`32`/`64`, `Date32`/`64`, `Timestamp`).
    I64(i64),
    /// Unsigned 64-bit integer (covers `UInt8`/`16`/`32`/`64`).
    U64(u64),
    /// IEEE-754 float64 using `total_cmp` (covers `Float32`/`Float64`).
    F64(f64),
    /// Boolean (`false < true`).
    Bool(bool),
    /// Owned UTF-8 / binary bytes.
    Bytes(Vec<u8>),
}

impl SortVal {
    /// Converts a [`StatScalar`] from [`PreparedFileIndex`] into a [`SortVal`]
    /// matching `dt`, returning `None` if the representation is incompatible.
    #[must_use]
    pub(crate) fn from_stat_scalar(scalar: &StatScalar, dt: &DataType) -> Option<Self> {
        match (scalar, dt) {
            (
                StatScalar::I64(v),
                DataType::Int8
                | DataType::Int16
                | DataType::Int32
                | DataType::Int64
                | DataType::Date32
                | DataType::Date64
                | DataType::Timestamp(_, _),
            ) => Some(Self::I64(*v)),
            (
                StatScalar::U64(v),
                DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64,
            ) => Some(Self::U64(*v)),
            (
                StatScalar::I64(v),
                DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64,
            ) if *v >= 0 => Some(Self::U64((*v).cast_unsigned())),
            (StatScalar::F64(v), DataType::Float32 | DataType::Float64) => Some(Self::F64(*v)),
            (StatScalar::Bool(v), DataType::Boolean) => Some(Self::Bool(*v)),
            (
                StatScalar::Bytes(b),
                DataType::Utf8
                | DataType::LargeUtf8
                | DataType::Utf8View
                | DataType::Binary
                | DataType::LargeBinary
                | DataType::BinaryView,
            ) => Some(Self::Bytes(b.clone())),
            _ => None,
        }
    }

    /// Estimates heap bytes owned by this sort value.
    #[inline]
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Bytes(v) => v.capacity(),
            _ => 0,
        }
    }

    /// Compares `self` and `other` under SQL `SortOptions` (`descending`, `nulls_first`).
    #[inline]
    #[must_use]
    pub(crate) fn cmp_with(&self, other: &Self, opts: SortOptions) -> Ordering {
        match (self, other) {
            (Self::Null, Self::Null) => Ordering::Equal,
            (Self::Null, _) => {
                if opts.nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (_, Self::Null) => {
                if opts.nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (a, b) => {
                let raw = match (a, b) {
                    (Self::I64(x), Self::I64(y)) => x.cmp(y),
                    (Self::U64(x), Self::U64(y)) => x.cmp(y),
                    (Self::F64(x), Self::F64(y)) => x.total_cmp(y),
                    (Self::Bool(x), Self::Bool(y)) => x.cmp(y),
                    (Self::Bytes(x), Self::Bytes(y)) => x.cmp(y),
                    _ => Ordering::Equal,
                };
                if opts.descending { raw.reverse() } else { raw }
            }
        }
    }
}

/// Returns `true` when `dt` is supported by [`SortVal`] comparison and direct emission.
#[must_use]
pub(crate) fn is_supported_sort_type(dt: &DataType) -> bool {
    matches!(
        dt,
        DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Float32
            | DataType::Float64
            | DataType::Boolean
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _)
            | DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    )
}

/// One resolved sort column stamped on an individual Option-A immutable Vortex part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PartSortColumn {
    /// Stable Iceberg field ID matching `PreparedColumnStats::col_id`.
    pub(crate) field_id: u32,
    /// `true` for `DESC`, `false` for `ASC`.
    pub(crate) descending: bool,
    /// `true` for `NULLS FIRST`, `false` for `NULLS LAST`.
    pub(crate) nulls_first: bool,
}

/// Shared handle to a [`PreparedFileIndex`] retained by [`PartSortEvidence`].
///
/// Production scan plans always retain [`Self::Charged`], sharing the cache's
/// `Arc<ChargedEntry<PreparedFileIndex>>` by reference with zero deep copies
/// of column or granule statistics and keeping the entry's
/// `OracleMetadataResources` charge alive across cache eviction until the final
/// scan borrower drops.
#[derive(Debug, Clone)]
pub(crate) enum SharedPreparedFileIndex {
    /// Pool-charged cache entry whose reservation survives cache eviction while
    /// any scan plan or morsel retains a handle.
    Charged(Arc<ChargedEntry<PreparedFileIndex>>),
    /// Standalone uncharged index constructed directly by unit tests without a
    /// backing [`crate::storage::file_cache::ImmutableFileCache`].
    #[cfg(any(test, feature = "test-support"))]
    Uncharged(Arc<PreparedFileIndex>),
}

impl SharedPreparedFileIndex {
    /// Wraps a pool-charged [`ChargedEntry<PreparedFileIndex>`] handle by
    /// reference without cloning its contents.
    #[must_use]
    pub(crate) const fn from_charged(entry: Arc<ChargedEntry<PreparedFileIndex>>) -> Self {
        Self::Charged(entry)
    }

    /// Wraps a standalone uncharged [`PreparedFileIndex`] for unit tests.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub(crate) fn from_uncharged(index: PreparedFileIndex) -> Self {
        Self::Uncharged(Arc::new(index))
    }

    /// Returns a shared reference to the underlying [`PreparedFileIndex`].
    #[inline]
    #[must_use]
    pub(crate) fn as_index(&self) -> &PreparedFileIndex {
        match self {
            Self::Charged(entry) => entry.value(),
            #[cfg(any(test, feature = "test-support"))]
            Self::Uncharged(index) => index.as_ref(),
        }
    }
}

impl AsRef<PreparedFileIndex> for SharedPreparedFileIndex {
    /// Returns a shared reference to the underlying [`PreparedFileIndex`].
    #[inline]
    fn as_ref(&self) -> &PreparedFileIndex {
        self.as_index()
    }
}

impl std::ops::Deref for SharedPreparedFileIndex {
    /// Dereferences directly to the shared [`PreparedFileIndex`].
    type Target = PreparedFileIndex;

    /// Returns a shared reference to the underlying [`PreparedFileIndex`].
    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_index()
    }
}

/// Per-part sort metadata and prepared granule index attached to a single
/// physical Vortex file (Option A: sibling parts may overlap in leading-key
/// range and may carry different sort orders).
#[derive(Debug, Clone)]
pub(crate) struct PartSortEvidence {
    /// Ordered sort columns stamped on this specific part (`empty` means unsorted).
    pub(crate) sort_columns: Vec<PartSortColumn>,
    /// Shared prepared file and per-granule statistics index for this part, if available.
    pub(crate) prepared_index: Option<SharedPreparedFileIndex>,
}

impl PartSortEvidence {
    /// Builds [`PartSortEvidence`] from an Iceberg [`iceberg::spec::SortOrder`]
    /// and optional shared [`PreparedFileIndex`].
    ///
    /// Only identity-transformed sort fields with positive Iceberg field IDs
    /// are retained; non-identity transforms stop the prefix so derived
    /// bucket/truncate orders are never mistaken for raw column sort orders.
    #[must_use]
    pub(crate) fn from_iceberg_sort_order(
        order: &iceberg::spec::SortOrder,
        prepared_index: Option<SharedPreparedFileIndex>,
    ) -> Self {
        let mut sort_columns = Vec::with_capacity(order.fields.len());
        for field in &order.fields {
            if field.transform != iceberg::spec::Transform::Identity {
                break;
            }
            let Ok(field_id) = u32::try_from(field.source_id) else {
                break;
            };
            sort_columns.push(PartSortColumn {
                field_id,
                descending: matches!(field.direction, iceberg::spec::SortDirection::Descending),
                nulls_first: matches!(field.null_order, iceberg::spec::NullOrder::First),
            });
        }
        Self {
            sort_columns,
            prepared_index,
        }
    }
}

/// Direction in which a sorted part's granules are visited during ZoneWalk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WalkDirection {
    /// Part sort order matches query order; walk granules `0..len`.
    Forward,
    /// Part sort order is the exact inverse of query order; walk granules `(0..len).rev()`.
    Reverse,
}

/// Reason a part declines ZoneWalk and falls back to an ordinary unpruned scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ZoneWalkDeclineReason {
    /// The part carries no stamped sort order metadata.
    MissingSortMetadata,
    /// The part's leading sort column does not match the query's leading sort key.
    SortKeyMismatch,
    /// The part's null order is neither identical to nor the exact inverse of the query's.
    NullOrderMismatch,
    /// No [`PreparedFileIndex`] or column stats exist for the leading sort key.
    MissingPreparedIndex,
    /// File or granule statistics have `exact == false`.
    InexactStatistics,
    /// The prepared column carries no per-granule bounds.
    EmptyGranules,
    /// The leading sort key's Arrow type is unsupported by [`SortVal`].
    UnsupportedSortType,
}

/// Result of evaluating Option-A ZoneWalk eligibility for one physical part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ZoneWalkEligibility {
    /// Part is eligible for monotone per-granule ZoneWalk in `direction`.
    Eligible {
        /// Granule traversal direction aligned with the query's leading sort order.
        direction: WalkDirection,
    },
    /// Part must decline ZoneWalk and scan normally.
    Declined(ZoneWalkDeclineReason),
}

/// Evaluates whether a single immutable part's stamped sort order and
/// [`PreparedFileIndex`] legally support Option-A per-granule ZoneWalk for
/// `leading_field_id` under `leading_opts`.
///
/// Never assumes global disjointness across sibling parts; each part is
/// validated strictly from its own metadata and exact granule statistics.
#[must_use]
pub(crate) fn evaluate_part_zone_walk(
    evidence: &PartSortEvidence,
    leading_field_id: u32,
    leading_dt: &DataType,
    leading_opts: SortOptions,
) -> ZoneWalkEligibility {
    if !is_supported_sort_type(leading_dt) {
        return ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::UnsupportedSortType);
    }
    let Some(leading) = evidence.sort_columns.first() else {
        return ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::MissingSortMetadata);
    };
    if leading.field_id != leading_field_id {
        return ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::SortKeyMismatch);
    }
    let direction = if leading.descending == leading_opts.descending
        && leading.nulls_first == leading_opts.nulls_first
    {
        WalkDirection::Forward
    } else if leading.descending != leading_opts.descending
        && leading.nulls_first != leading_opts.nulls_first
    {
        WalkDirection::Reverse
    } else {
        return ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::NullOrderMismatch);
    };
    let Some(index) = &evidence.prepared_index else {
        return ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::MissingPreparedIndex);
    };
    let Some(col_stats) = index
        .columns
        .iter()
        .find(|col| col.col_id == leading_field_id)
    else {
        return ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::MissingPreparedIndex);
    };
    if col_stats.granules.is_empty() {
        return ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::EmptyGranules);
    }
    if !col_stats.file_stats.exact || col_stats.granules.iter().any(|g| !g.exact) {
        return ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::InexactStatistics);
    }
    ZoneWalkEligibility::Eligible { direction }
}

/// Computes the best (smallest under `opts`) possible leading-key [`SortVal`]
/// that any row inside `granule` could hold, or `None` if exact bounds cannot
/// be proved.
///
/// Accounts for `exact`, `null_count`, `non_null`, `NULLS FIRST`/`NULLS LAST`,
/// and IEEE-754 `NaN` ordering in both `ASC` (`-NaN < -inf`) and `DESC`
/// (`+NaN > +inf`) modes under `total_cmp`.
#[must_use]
pub(crate) fn granule_best_possible_value(
    granule: &GranuleStats,
    dt: &DataType,
    opts: SortOptions,
) -> Option<SortVal> {
    if !granule.exact {
        return None;
    }
    if matches!(dt, DataType::Float32 | DataType::Float64) && granule.nan_count != Some(0) {
        return None;
    }
    let may_have_nulls = match granule.null_count {
        Some(0) => false,
        Some(_) | None => true,
    };
    if may_have_nulls && opts.nulls_first {
        return Some(SortVal::Null);
    }
    if granule.non_null == Some(0) {
        return Some(SortVal::Null);
    }
    let raw_bound = if opts.descending {
        granule.max.as_ref()?
    } else {
        granule.min.as_ref()?
    };
    SortVal::from_stat_scalar(raw_bound, dt)
}

/// Returns `true` ONLY when `granule`'s exact leading-key bounds strictly
/// exclude every row that could beat or tie `worst_primary` under `opts`.
///
/// Requires `best_possible.cmp_with(worst_primary, opts) == Ordering::Greater`
/// so equal leading keys with better secondary sort keys (or tie-breakers) are
/// NEVER pruned.
#[must_use]
pub(crate) fn can_prune_granule(
    granule: &GranuleStats,
    dt: &DataType,
    worst_primary: &SortVal,
    opts: SortOptions,
) -> bool {
    let Some(best_possible) = granule_best_possible_value(granule, dt, opts) else {
        return false;
    };
    best_possible.cmp_with(worst_primary, opts) == Ordering::Greater
}

/// One scheduled granule in an Option-A multi-part ZoneWalk plan.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PlannedGranule {
    /// Index of the owning part in the caller's parts slice.
    pub(crate) part_idx: usize,
    /// Index of the granule within the part's [`PreparedColumnStats::granules`],
    /// or `0` for an unindexed/declined whole-part scan.
    pub(crate) granule_idx: usize,
    /// Half-open row range `[start, end)` within the part, when indexed.
    pub(crate) row_range: Option<(u64, u64)>,
    /// Exact best possible leading-key value in this granule, or `None` when
    /// the part declined ZoneWalk and must be scanned unconditionally.
    pub(crate) best_possible: Option<SortVal>,
    /// `true` when this granule came from an eligible sorted part.
    pub(crate) eligible_sorted: bool,
}

/// Test-only record capturing the exact per-part [`ZoneWalkEligibility`]
/// decisions selected by [`plan_option_a_granule_order`] during production
/// scheduler execution.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ZoneWalkPlanDecision {
    /// Leading Iceberg field ID evaluated by the scheduler.
    pub(crate) leading_field_id: u32,
    /// Query leading sort options evaluated by the scheduler.
    pub(crate) leading_opts: SortOptions,
    /// Per-part eligibility decisions in input part order.
    pub(crate) decisions: Vec<ZoneWalkEligibility>,
}

/// Process-wide test observer storing recent [`ZoneWalkPlanDecision`] entries
/// emitted by [`plan_option_a_granule_order`].
#[cfg(test)]
static ZONE_WALK_PLAN_DECISIONS: std::sync::LazyLock<std::sync::Mutex<Vec<ZoneWalkPlanDecision>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(Vec::new()));

/// Records one production scheduler [`plan_option_a_granule_order`] decision
/// batch for test assertions.
#[cfg(test)]
fn record_zone_walk_plan_decision(
    leading_field_id: u32,
    leading_opts: SortOptions,
    decisions: Vec<ZoneWalkEligibility>,
) {
    let mut guard = ZONE_WALK_PLAN_DECISIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.len() >= 256 {
        guard.clear();
    }
    guard.push(ZoneWalkPlanDecision {
        leading_field_id,
        leading_opts,
        decisions,
    });
}

/// Drains and returns all recorded [`ZoneWalkPlanDecision`] entries matching
/// `leading_field_id` since the prior drain.
#[cfg(test)]
#[must_use]
pub(crate) fn take_zone_walk_plan_decisions(leading_field_id: u32) -> Vec<ZoneWalkPlanDecision> {
    let mut guard = ZONE_WALK_PLAN_DECISIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut matched = Vec::new();
    let mut remaining = Vec::new();
    for entry in guard.drain(..) {
        if entry.leading_field_id == leading_field_id {
            matched.push(entry);
        } else {
            remaining.push(entry);
        }
    }
    *guard = remaining;
    matched
}

/// Plans Option-A cross-part granule visit order using each part's own
/// [`PartSortEvidence`].
///
/// Eligible sorted parts contribute their per-granule entries ordered by
/// `best_possible` under `leading_opts` across ALL parts (handling overlapping
/// leading-key ranges cleanly). Parts that decline ZoneWalk are retained as
/// unconditional whole-part entries (`eligible_sorted == false`) ahead of the
/// ordered prunable suffix so an early-stop ordered walk never skips a
/// declined part.
#[must_use]
pub(crate) fn plan_option_a_granule_order(
    parts: &[PartSortEvidence],
    leading_field_id: u32,
    leading_dt: &DataType,
    leading_opts: SortOptions,
) -> Vec<PlannedGranule> {
    let mut eligible_granules = Vec::new();
    let mut declined_parts = Vec::new();
    #[cfg(test)]
    let mut observed_decisions = Vec::with_capacity(parts.len());

    for (part_idx, part) in parts.iter().enumerate() {
        let eligibility = evaluate_part_zone_walk(part, leading_field_id, leading_dt, leading_opts);
        #[cfg(test)]
        observed_decisions.push(eligibility);
        match eligibility {
            ZoneWalkEligibility::Eligible { direction } => {
                let Some(index) = &part.prepared_index else {
                    declined_parts.push(PlannedGranule {
                        part_idx,
                        granule_idx: 0,
                        row_range: None,
                        best_possible: None,
                        eligible_sorted: false,
                    });
                    continue;
                };
                let Some(col_stats) = index
                    .columns
                    .iter()
                    .find(|col| col.col_id == leading_field_id)
                else {
                    declined_parts.push(PlannedGranule {
                        part_idx,
                        granule_idx: 0,
                        row_range: None,
                        best_possible: None,
                        eligible_sorted: false,
                    });
                    continue;
                };
                let indices: Vec<usize> = match direction {
                    WalkDirection::Forward => (0..col_stats.granules.len()).collect(),
                    WalkDirection::Reverse => (0..col_stats.granules.len()).rev().collect(),
                };
                for g_idx in indices {
                    let granule = &col_stats.granules[g_idx];
                    eligible_granules.push(PlannedGranule {
                        part_idx,
                        granule_idx: g_idx,
                        row_range: Some(granule.row_range),
                        best_possible: granule_best_possible_value(
                            granule,
                            leading_dt,
                            leading_opts,
                        ),
                        eligible_sorted: true,
                    });
                }
            }
            ZoneWalkEligibility::Declined(_) => {
                declined_parts.push(PlannedGranule {
                    part_idx,
                    granule_idx: 0,
                    row_range: None,
                    best_possible: None,
                    eligible_sorted: false,
                });
            }
        }
    }
    #[cfg(test)]
    record_zone_walk_plan_decision(leading_field_id, leading_opts, observed_decisions);

    eligible_granules.sort_by(|a, b| match (&a.best_possible, &b.best_possible) {
        (Some(va), Some(vb)) => va
            .cmp_with(vb, leading_opts)
            .then_with(|| (a.part_idx, a.granule_idx).cmp(&(b.part_idx, b.granule_idx))),
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (None, None) => (a.part_idx, a.granule_idx).cmp(&(b.part_idx, b.granule_idx)),
    });

    if declined_parts.is_empty() {
        eligible_granules
    } else {
        declined_parts.extend(eligible_granules);
        declined_parts
    }
}
