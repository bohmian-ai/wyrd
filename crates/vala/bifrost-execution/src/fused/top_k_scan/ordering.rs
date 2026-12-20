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

/// Codes-held mark of a seeded [`PartCutTable`] entry: past any `n` an entry
/// holds, so a seeded entry is always full and takes no codes.
const CUT_LEN_SEEDED: u64 = 1 << 15;
/// Seed passed to [`PartCutTable::admit`] when the part's cut is not proven
/// before its rows: the entry starts open and fills from delivered codes.
const CUT_NO_SEED: u64 = u64::MAX;
/// Length-word field holding the codes an entry holds.
const CUT_LEN_MASK: u64 = 0xffff;
/// Shift of the length-word field counting consecutive new-least replacements.
const CUT_ROUND_SHIFT: u32 = 16;
/// Mask of the round field (saturates at its maximum).
const CUT_ROUND_MASK: u64 = 0xffff;
/// Shift of the length-word field counting calls left in the current rest.
const CUT_REST_SHIFT: u32 = 32;
/// Rest bound: a seeded entry's rest, renewed whenever it runs out.
const CUT_REST_MAX: u64 = u32::MAX as u64;
/// Fitted cost of a replacing update relative to a rejected row, per heap
/// depth `min(floor(log2(n)), 7)`, in 1/65536ths.
const CUT_REST_Q16: [u64; 8] = [12672, 12921, 13194, 16055, 24798, 38605, 46416, 58474];

/// Returns how many update calls the `round`-th consecutive new-least
/// replacement of an `n`-code entry rests: `q * (round + 1) / 2^17`, rounded
/// up, clamped to `1..=u32::MAX`.
const fn cut_rest_calls(n: u64, round: u64) -> u64 {
    let depth = if n <= 1 { 0 } else { 63 - n.leading_zeros() as usize };
    let q = CUT_REST_Q16[if depth < 7 { depth } else { 7 }];
    let calls = q.saturating_mul(round.saturating_add(1)).saturating_add((1 << 17) - 1) >> 17;
    if calls == 0 {
        1
    } else if calls > CUT_REST_MAX {
        CUT_REST_MAX
    } else {
        calls
    }
}

/// Restores max-heap order below `i` (every parent at least its children).
fn cut_sift_down(heap: &mut [u64], mut i: usize) {
    loop {
        let (l, r) = (2 * i + 1, 2 * i + 2);
        let mut top = i;
        if l < heap.len() && heap[l] > heap[top] {
            top = l;
        }
        if r < heap.len() && heap[r] > heap[top] {
            top = r;
        }
        if top == i {
            return;
        }
        heap.swap(i, top);
        i = top;
    }
}

/// Worker-local text-first part cutoff for a byte-ranked (strictly sorted)
/// dictionary's codes, normalized to ascending rank. Once a part (one
/// dictionary slice) has delivered `n = LIMIT + OFFSET` non-NULL rows to this
/// worker, any later row of that part ranked strictly past the part's `n`-th
/// best code can never be among the worker's `n`, so it is rejected before
/// any heap work. The claim is the worker's own: no other worker changes it.
///
/// [`Self::SLOTS`] direct-mapped entries of `4 + n` words
/// `[cut, owner, len, least, codes[n]]` are keyed by the part id, the slot a
/// dictionary slice's key hashes to; the owner tag is `part << 32 | 1`, so a
/// zeroed entry owns nothing. Each slot remembers the one slice it serves, so
/// identity tracking is fixed-size: a different slice hashing to an occupied
/// slot evicts it and resets the entry, and a stale or resting cut only admits
/// more rows: losing an entry costs work, never rows. A full entry is a max-heap whose
/// root is the cut. The length word packs the codes held (bits 0..16), the
/// run of consecutive new-least replacements (16..32), and the calls left in
/// the current rest (32..64), during which updates skip heap maintenance.
struct PartCutTable {
    /// Codes kept per part (`LIMIT + OFFSET`), `1..CUT_LEN_SEEDED`.
    n: usize,
    /// `SLOTS * (4 + n)` entry words.
    words: Vec<u64>,
    /// Dictionary slice each slot's entry serves, so a slice revisited across
    /// segments and spans finds its cut while it keeps the slot.
    keys: Box<[Option<crate::storage::file_cache::FlatDictKey>]>,
    /// Charge covering [`Self::words`] and [`Self::keys`] for the table's
    /// lifetime, grown before either allocates and released on drop.
    _charge: MemoryReservation,
}

impl PartCutTable {
    /// Direct-mapped entry count.
    const SLOTS: usize = 1024;
    /// Words before an entry's codes: cut, owner, packed length, least.
    const HEAD_WORDS: usize = 4;

    /// Opens an empty table for `limit + offset` codes per part, charging its
    /// words and slot keys to `charge` before allocating them. Returns `None`,
    /// leaving the
    /// governed exact path without cutoffs, when the sum overflows, is zero,
    /// does not fit the codes field, or the pool refuses the charge.
    fn try_new(limit: usize, offset: usize, charge: MemoryReservation) -> Option<Self> {
        let n = limit.checked_add(offset).filter(|&n| n > 0)?;
        if u64::try_from(n).ok()? >= CUT_LEN_SEEDED {
            return None;
        }
        let words = Self::SLOTS.checked_mul(Self::HEAD_WORDS.checked_add(n)?)?;
        let key_bytes = Self::SLOTS * size_of::<Option<crate::storage::file_cache::FlatDictKey>>();
        charge.try_grow(words.checked_mul(size_of::<u64>())?.checked_add(key_bytes)?).ok()?;
        Some(Self {
            n,
            words: vec![0; words],
            keys: vec![None; Self::SLOTS].into_boxed_slice(),
            _charge: charge,
        })
    }

    /// Returns the part id of dictionary slice `key`: the slot it hashes to.
    /// When that slot served a different slice, it now serves `key` and its
    /// entry's owner word is cleared, so the evicted slice's cut never
    /// applies to `key`'s codes and the next admission reclaims the entry.
    ///
    /// # Panics
    ///
    /// Never: a slot index is below [`Self::SLOTS`], which fits `u32`.
    fn part_for(&mut self, key: crate::storage::file_cache::FlatDictKey) -> u32 {
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        let slot = usize::try_from(hasher.finish() % Self::SLOTS as u64).expect("below SLOTS");
        let part = u32::try_from(slot).expect("below SLOTS");
        if self.keys[slot] != Some(key) {
            self.keys[slot] = Some(key);
            let (_, range) = self.slot_bounds(part);
            self.words[range.start + 1] = 0;
        }
        part
    }

    /// Returns the owner tag and word range of `part`'s direct-mapped slot.
    fn slot_bounds(&self, part: u32) -> (u64, std::ops::Range<usize>) {
        let width = Self::HEAD_WORDS + self.n;
        let start = (part as usize & (Self::SLOTS - 1)) * width;
        ((u64::from(part) << 32) | 1, start..start + width)
    }

    /// Returns `part`'s current ascending cutoff rank when its slot carries
    /// `part`'s owner tag, or `u64::MAX` on owner mismatch.
    fn current_cut(&self, part: u32) -> u64 {
        let (tag, range) = self.slot_bounds(part);
        let entry = &self.words[range];
        if entry[1] == tag { entry[0] } else { u64::MAX }
    }

    /// Returns `false` when ascending `rank` of a row of `part` lies strictly
    /// past the part's cut under the matching owner tag (equal ranks pass, so
    /// ties and secondary keys are preserved); otherwise records the rank and
    /// returns `true`. A claim with `seed` other than [`CUT_NO_SEED`] takes it
    /// as the cut at once and holds no codes.
    fn admit(&mut self, part: u32, rank: u64, seed: u64) -> bool {
        let (tag, range) = self.slot_bounds(part);
        let entry = &mut self.words[range];
        if entry[1] == tag && rank > entry[0] {
            return false;
        }
        Self::update(entry, tag, rank, seed);
        true
    }

    /// Enters `code` into `entry` (`[cut, owner, len, least, codes..]`) for
    /// owner `tag`, reclaiming the entry for a different owner first.
    fn update(entry: &mut [u64], tag: u64, code: u64, seed: u64) {
        let (head, codes) = entry.split_at_mut(Self::HEAD_WORDS);
        let n = codes.len();
        if head[1] != tag {
            head[1] = tag;
            if seed != CUT_NO_SEED {
                head[0] = seed;
                head[2] = CUT_LEN_SEEDED | CUT_REST_MAX << CUT_REST_SHIFT;
                head[3] = 0;
                return;
            }
            head[0] = if n == 1 { code } else { u64::MAX };
            head[2] = 1;
            head[3] = code;
            codes[0] = code;
            return;
        }
        let word = head[2];
        let len = (word & CUT_LEN_MASK) as usize;
        if len < n {
            codes[len] = code;
            head[2] = word + 1;
            head[3] = head[3].min(code);
            if len + 1 == n {
                for i in (0..n / 2).rev() {
                    cut_sift_down(codes, i);
                }
                head[0] = codes[0];
            }
            return;
        }
        if word >> CUT_REST_SHIFT != 0 {
            head[2] = word - (1 << CUT_REST_SHIFT);
            return;
        }
        if code >= head[0] {
            return;
        }
        if word & CUT_LEN_SEEDED != 0 {
            head[2] = word | CUT_REST_MAX << CUT_REST_SHIFT;
            return;
        }
        codes[0] = code;
        cut_sift_down(codes, 0);
        head[0] = codes[0];
        head[2] = if code < head[3] {
            head[3] = code;
            let round = (word >> CUT_ROUND_SHIFT) & CUT_ROUND_MASK;
            (word & CUT_LEN_MASK)
                | (round + 1).min(CUT_ROUND_MASK) << CUT_ROUND_SHIFT
                | cut_rest_calls(n as u64, round) << CUT_REST_SHIFT
        } else {
            word & CUT_LEN_MASK
        };
    }

    /// Returns the entry words `[cut, owner, len, least, codes..]` of `part`'s
    /// slot.
    #[cfg(test)]
    fn entry(&self, part: u32) -> &[u64] {
        let (_, range) = self.slot_bounds(part);
        &self.words[range]
    }
}

/// Lifecycle of a worker's [`PartCutTable`]: opened on the first eligible
/// segment, and bypassed for the rest of the worker once it cannot open.
enum PartCuts {
    /// No eligible segment has asked for the table yet.
    Unopened,
    /// The worker's open table.
    Open(PartCutTable),
    /// The plan's width is unsupported or the pool refused the table.
    Bypassed,
}

impl PartCuts {
    /// Returns the worker's table, opening it for `limit + offset` codes per
    /// part under `charge` on first use; `None` once bypassed.
    fn get_or_open(
        &mut self,
        limit: usize,
        offset: usize,
        charge: impl FnOnce() -> MemoryReservation,
    ) -> Option<&mut PartCutTable> {
        if matches!(self, Self::Unopened) {
            *self = PartCutTable::try_new(limit, offset, charge()).map_or(Self::Bypassed, Self::Open);
        }
        match self {
            Self::Open(table) => Some(table),
            Self::Unopened | Self::Bypassed => None,
        }
    }
}

/// Rows of a dictionary slice a [`SpanProbeDictResolver::cut_seed`] may
/// assume delivered.
#[derive(Clone, Copy)]
enum SeedRows<'a> {
    /// A lifted filter or delete may drop any row: no seed.
    Filtered,
    /// Every row is delivered.
    All,
    /// Rows whose code's verdict byte in the lane is nonzero are delivered.
    Eligible(&'a [u8]),
}

/// Process-wide test counter of eligibility lanes walked to seed a part cut;
/// [`SpanProbeDictResolver::cut_seed`] walks each fully referenced slice's
/// lane at most once per scan batch, however many segments read it.
#[cfg(test)]
static ELIGIBLE_SEED_WALKS: AtomicUsize = AtomicUsize::new(0);

/// Process-wide test counter of verdict-lane lookups executed inside
/// [`Phase1SegmentIngestor::ingest_deferred_front_coded`].
#[cfg(test)]
static DEFERRED_LANE_ACCESSES: AtomicUsize = AtomicUsize::new(0);

/// Admits ascending rank `r` against `cut` (if open) and `best` (capped at
/// `limit`), tightening `local_cut` after admission and whenever `best` is full.
fn admit_deferred_rank(
    cut: Option<&mut (u32, &mut PartCutTable)>,
    seed: u64,
    best: &mut BinaryHeap<u32>,
    limit: usize,
    r: u32,
    local_cut: &mut u64,
) {
    if let Some((part, table)) = cut {
        if !table.admit(*part, u64::from(r), seed) {
            return;
        }
        *local_cut = (*local_cut).min(table.current_cut(*part));
    }
    if best.len() < limit {
        best.push(r);
    } else if let Some(mut worst) = best.peek_mut() && r < *worst {
        *worst = r;
    } else {
        return;
    }
    if best.len() == limit && let Some(&worst) = best.peek() {
        *local_cut = (*local_cut).min(u64::from(worst));
    }
}

/// A scan batch's fully referenced slice
/// ([`SpanProbeDictResolver::record_full_domain`]) and, once
/// [`SpanProbeDictResolver::cut_seed`] has walked its eligibility lane, its
/// `n`-th best eligible code (`None` when fewer than `n` are eligible).
type FullDomainSlice = (crate::storage::file_cache::FlatDictKey, Option<Option<usize>>);

/// Process-wide test counter of candidate-first primitive-order segments.
#[cfg(test)]
static CANDIDATE_FIRST_SEGMENTS: AtomicUsize = AtomicUsize::new(0);
/// Process-wide test counter of direct dictionary checks in candidate-first mode.
#[cfg(test)]
static CANDIDATE_FIRST_CHECKS: AtomicUsize = AtomicUsize::new(0);
/// Process-wide test counter of proven full-domain dictionaries counted.
#[cfg(test)]
static FULL_DOMAIN_COUNTED_DOMAINS: AtomicUsize = AtomicUsize::new(0);
/// Process-wide test counter of row-code visits during full-domain counting.
#[cfg(test)]
static FULL_DOMAIN_COUNT_VISITS: AtomicUsize = AtomicUsize::new(0);
/// Process-wide test counter of proven full-domain dictionaries skipped without counting.
#[cfg(test)]
static FULL_DOMAIN_SKIPPED_DOMAINS: AtomicUsize = AtomicUsize::new(0);

/// One constituent code segment of a proven full-domain dictionary.
type DomainCodeSeg = (crate::vortex_engine::vector::DictCodes, Mask, usize, usize);

/// Non-empty batch segments grouped by proven full-domain dictionary identity.
struct DomainGroup<'a> {
    /// Whole-dictionary identity and slice handle.
    dict: crate::vortex_scan::DeferredFrontCoded,
    /// Values handle for lane resolution and byte accounting.
    values: &'a VortexArrayRef,
    /// First segment carrying this domain (passed to `resolve_lane`).
    first_seg: &'a DecodedSegment,
    /// Constituent code segments covering every delivered row of this domain.
    segments: Vec<DomainCodeSeg>,
}

impl SpanProbeDictResolver {
    /// Returns `true` when `key` was proven fully referenced in the current
    /// scan batch by [`Self::record_full_domain`].
    fn has_full_domain(&self, key: &crate::storage::file_cache::FlatDictKey) -> bool {
        self.full_domain.iter().any(|(slice, _)| slice == key)
    }

    /// Seed rank for the [`PartCutTable`] cut of dictionary slice `key`
    /// (`len` is `(dict_len, n)` with `n = LIMIT + OFFSET`): the rank of its
    /// `n`-th best code `rows` delivers, inverted when `descending`, when every
    /// better delivered code is known to stand for a delivered row. That holds
    /// only when the scan recorded the slice as fully referenced
    /// ([`Self::record_full_domain`]) and either every row is delivered and
    /// the slice holds more than `n` codes, or at least `n` codes pass the
    /// eligibility lane; otherwise [`CUT_NO_SEED`].
    ///
    /// The full-domain proof is checked first, so an unproven slice costs no
    /// lane work. A proven slice's lane is walked once per scan batch and
    /// memoized on its [`FullDomainSlice`], since a worker's resolver serves
    /// one query whose lifted filter yields one lane per slice; the walk is
    /// bounded by the batch rows that proved every entry referenced, and
    /// every further segment of the slice seeds in `O(1)`.
    fn cut_seed(
        &mut self,
        key: &crate::storage::file_cache::FlatDictKey,
        (dict_len, n): (usize, usize),
        descending: bool,
        rows: SeedRows<'_>,
    ) -> u64 {
        if matches!(rows, SeedRows::Filtered) {
            return CUT_NO_SEED;
        }
        let Some((_, memo)) = self.full_domain.iter_mut().find(|(slice, _)| slice == key) else {
            return CUT_NO_SEED;
        };
        let nth = match rows {
            SeedRows::Filtered => None,
            SeedRows::All if dict_len <= n => None,
            SeedRows::All if descending => dict_len.checked_sub(n),
            SeedRows::All => n.checked_sub(1),
            SeedRows::Eligible(lane) => *memo.get_or_insert_with(|| {
                #[cfg(test)]
                ELIGIBLE_SEED_WALKS.fetch_add(1, AtomicOrdering::Relaxed);
                let mut eligible = lane.iter().enumerate().filter(|&(_, &v)| v != 0).map(|(c, _)| c);
                let k = n.checked_sub(1);
                k.and_then(|k| if descending { eligible.nth_back(k) } else { eligible.nth(k) })
            }),
        };
        match nth.and_then(|nth| u32::try_from(nth).ok()) {
            Some(nth) => {
                #[cfg(test)]
                SEEDED_CUT_SEGMENTS.fetch_add(1, AtomicOrdering::Relaxed);
                u64::from(if descending { u32::MAX - nth } else { nth })
            }
            None => CUT_NO_SEED,
        }
    }
}
