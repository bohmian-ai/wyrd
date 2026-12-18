//! Dictionary-code front counter feeding [`super::t1::T1`] without key decoding.
//!
//! [`FrontLight`] counts dictionary codes per `(part, dictionary)` window inside
//! a pre-allocated `[u64]` workspace before emitting weighted records with
//! minimum [`CodeRepresentative`]s into `T1`:
//! - Single-key windows select 4-way counting when the dictionary fits in the
//!   L1 share (`ncodes <= l1_share_bytes / 16` and sufficient rows per code)
//!   and convert via dense or sparse walks based on `touched * light_dense`.
//! - Multi-key windows admit `(product <= 1 << 20 && 2 * product <= rows)`
//!   and latch a permanent decline if converted density fails retention
//!   (`24 * touched > 10 * counted_rows`).
//! - Changing dictionary part or key dictionary identity flushes and clears
//!   all touched counters before binding the next part.

use std::ops::Range;
use std::sync::{Arc, OnceLock};

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::physical_expr_common::binary_view_map::prefetch_slice_element;
use tokio_util::sync::CancellationToken;
use vortex::encodings::fastlanes::TileValidity;

use super::key::{CodeRepresentative, KeyHash, write_str_image};
use super::t1::{BlockSink, MachineFacts, T1, T1Writer};
pub(crate) use super::t1_batch::CompactCountWriter;
use super::topk::{CANCEL_POLL_INTERVAL, check_cancel};
use super::{
    MINCODE_NONE, RecordDesc, SlotKind, open_record_keys, set_record_null_seen, set_record_valid,
};
use crate::oracle::vortex_scan::prepared_lanes::dict::PreparedDictBinding;

/// Minimum dictionary code workspace capacity (`1,024` codes = `8 KiB`).
pub(crate) const LIGHT_MIN_CODES: usize = 1_024;

/// Maximum admitted dictionary code count or multi-key product (`1 << 20`).
pub(crate) const LIGHT_MAX_CODES: usize = 1 << 20;

/// Multi-key group-estimate admission ceiling (`1 << 18`).
pub(crate) const LIGHT_KEYS_MAX_GROUPS: u64 = 1 << 18;

/// Default single-key claim and conversion dense threshold (`3` on reference).
pub(crate) const LIGHT_DENSE_DEFAULT: u64 = light_dense_on(&CostRatios::ONE);

/// Minimum rows-per-product factor for multi-key admission (`2`).
pub(crate) const LIGHT_ROWS_A_COUNT: u64 = 2;

/// Multi-key retention ceiling numerator (`24 * touched <= 10 * rows`).
pub(crate) const LIGHT_TOUCHED_TENTHS: u64 = 24;

/// Number of interleaved lanes used by 4-way single-key counting.
pub(crate) const LIGHT_WAYS: usize = 4;

/// Default minimum rows-per-code threshold for 4-way single-key counting (`4` on reference).
pub(crate) const LIGHT_WAY_ROWS_A_CODE_DEFAULT: u64 = light_way_rows_per_code_on(&CostRatios::ONE);

/// Reference L1 data-cache share (`64 KiB`).
pub(crate) const LIGHT_REF_L1_SHARE_BYTES: usize = 64 << 10;

/// Anchor micro-benchmark classes used to scale fitted [`FrontLight`] unit costs
/// from the reference machine to the executing host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CostAnchor {
    /// Sequential read of an L2-resident `u32` lane (`0.090` ns/row reference).
    Read = 0,
    /// Gather at sorted random positions of that lane (`0.548` ns/pos reference).
    Gather = 1,
    /// Hashed probe and increment into an L2-resident table (`0.944` ns/key reference).
    Update = 2,
}

impl CostAnchor {
    /// All cost anchors in array-index order.
    const ALL: [Self; 3] = [Self::Read, Self::Gather, Self::Update];

    /// Reference machine anchor time in nanoseconds per item.
    const fn reference_ns(self) -> f64 {
        match self {
            Self::Read => 0.090,
            Self::Gather => 0.548,
            Self::Update => 0.944,
        }
    }
}

/// Snapped `(host / reference)` anchor cost ratios scaling fitted unit prices.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CostRatios(pub(crate) [f64; 3]);

impl CostRatios {
    /// Unit ratios representing the reference machine (`1.0` for every anchor).
    pub(crate) const ONE: Self = Self([1.0; 3]);

    /// Returns the snapped ratio for `anchor`.
    #[inline]
    #[must_use]
    pub(crate) const fn of(self, anchor: CostAnchor) -> f64 {
        self.0[anchor as usize]
    }
}

/// Fitted unit cost anchored to one [`CostAnchor`].
#[derive(Clone, Copy, Debug)]
struct FittedCost {
    ns: f64,
    anchor: CostAnchor,
}

impl FittedCost {
    /// Scales this unit price by `ratios` for the target host.
    #[inline]
    const fn on(self, ratios: &CostRatios) -> f64 {
        self.ns * ratios.of(self.anchor)
    }
}

/// Fitted unit costs from the single-key dense/list and 4-way sweeps.
const LIGHT_WALK: FittedCost = FittedCost {
    ns: 1.50,
    anchor: CostAnchor::Read,
};
const LIGHT_LIST: FittedCost = FittedCost {
    ns: 3.46,
    anchor: CostAnchor::Gather,
};
const LIGHT_WAY_ROW: FittedCost = FittedCost {
    ns: 1.165,
    anchor: CostAnchor::Update,
};
const LIGHT_WAY_WALK: FittedCost = FittedCost {
    ns: 3.60,
    anchor: CostAnchor::Read,
};

/// Ratio deadband around `1.0` (`±10%`) snapping measurement jitter to `1.0`.
const RATIO_SNAP_BAND: f64 = 0.10;

/// Snaps a measured `(host / reference)` ratio to `1.0` within `±10%`, else to
/// the nearest eighth (`>= 0.125`), returning `1.0` for invalid inputs.
#[must_use]
pub(crate) fn snap_cost_ratio(raw: f64) -> f64 {
    if !raw.is_finite() || raw <= 0.0 || (raw - 1.0).abs() <= RATIO_SNAP_BAND {
        return 1.0;
    }
    ((raw * 8.0).round() / 8.0).max(0.125)
}

/// Integer break-even divisor `ceil(touched / whole)` (`1` when `touched <= whole`,
/// `u64::MAX` when `whole <= 0`).
#[must_use]
pub(crate) const fn break_even_div(touched: f64, whole: f64) -> u64 {
    if whole.is_nan() || whole <= 0.0 {
        return u64::MAX;
    }
    let q = touched / whole;
    if q.is_nan() || q <= 1.0 {
        return 1;
    }
    let bits = q.to_bits();
    let exp = ((bits >> 52) & 0x7ff) as u32;
    if exp >= 1023 + 64 {
        return u64::MAX;
    }
    if exp >= 1023 + 52 {
        let mant = (bits & ((1_u64 << 52) - 1)) | (1_u64 << 52);
        return mant << (exp - (1023 + 52));
    }
    let mut lo = 1_u64;
    let mut hi = 1_u64 << 52;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if (mid as f64) < q {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

/// Derives `light_dense` (`ceil(list_gather / walk_read)`) from host `ratios`
/// (`3` on reference).
#[inline]
#[must_use]
pub(crate) const fn light_dense_on(ratios: &CostRatios) -> u64 {
    break_even_div(LIGHT_LIST.on(ratios), LIGHT_WALK.on(ratios))
}

/// Derives `way_rows_per_code` (`ceil(way_walk_read / way_row_update)`) from
/// host `ratios` (`4` on reference).
#[inline]
#[must_use]
pub(crate) const fn light_way_rows_per_code_on(ratios: &CostRatios) -> u64 {
    break_even_div(LIGHT_WAY_WALK.on(ratios), LIGHT_WAY_ROW.on(ratios))
}

/// Returns the process-installed host [`CostRatios`], measuring `Read`, `Gather`,
/// and `Update` anchors once per process (or using `CostRatios::ONE` when
/// `WYRD_COST_PROFILE=reference` or in unoptimized debug builds).
#[must_use]
pub(crate) fn installed_cost_ratios() -> CostRatios {
    static RATIOS: OnceLock<CostRatios> = OnceLock::new();
    *RATIOS.get_or_init(|| {
        let mode = std::env::var("WYRD_COST_PROFILE").ok();
        let use_reference = match mode.as_deref().map(str::trim) {
            Some("reference") => true,
            Some("host") => false,
            _ => cfg!(debug_assertions),
        };
        if use_reference {
            CostRatios::ONE
        } else {
            measure_host_cost_ratios()
        }
    })
}

/// Measures host `Read`, `Gather`, and `Update` anchor costs over L2-resident
/// buffers (least of `5` takes after `1` warmup take) and snaps ratios relative
/// to [`CostAnchor::reference_ns`].
fn measure_host_cost_ratios() -> CostRatios {
    const LANE_ROWS: usize = 1 << 16;
    const PASSES: usize = 8;
    const UPDATE_SLOTS: usize = 1 << 16;
    const UPDATE_KEYS: usize = 1 << 18;
    const TAKES: usize = 5;

    let mut state = 0x5eed_0de7_u64;
    let mut next_rand = || {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        state = state.wrapping_mul(0x2545_f491_4f6c_dd1d);
        state
    };
    let lane: Vec<u32> = (0..LANE_ROWS)
        .map(|_| u32::try_from(next_rand() & u64::from(u32::MAX)).unwrap_or(0))
        .collect();
    let mut pos: Vec<u32> = (0..LANE_ROWS / 8)
        .map(|_| u32::try_from(next_rand() % (LANE_ROWS as u64)).unwrap_or(0))
        .collect();
    pos.sort_unstable();
    let keys: Vec<u32> = (0..UPDATE_KEYS)
        .map(|_| u32::try_from(next_rand() & u64::from(u32::MAX)).unwrap_or(0))
        .collect();
    let mut slots = vec![0_u32; UPDATE_SLOTS];

    let mut run_anchor = |anchor: CostAnchor| -> (u64, u64) {
        match anchor {
            CostAnchor::Read => (0..PASSES).fold((0_u64, 0_u64), |(n, acc), _| {
                let s = lane
                    .iter()
                    .fold(0_u64, |sum, &v| sum.wrapping_add(u64::from(v)));
                (n + LANE_ROWS as u64, acc ^ s)
            }),
            CostAnchor::Gather => (0..PASSES).fold((0_u64, 0_u64), |(n, acc), _| {
                let s = pos.iter().fold(0_u64, |sum, &p| {
                    sum.wrapping_add(u64::from(lane[p as usize]))
                });
                (n + pos.len() as u64, acc ^ s)
            }),
            CostAnchor::Update => {
                let mask = slots.len() - 1;
                for &k in &keys {
                    let h = (k as usize).wrapping_mul(0x9e37_79b9) & mask;
                    slots[h] = slots[h].wrapping_add(1);
                }
                (UPDATE_KEYS as u64, u64::from(slots[0]))
            }
        }
    };

    let mut snapped = [1.0_f64; 3];
    for anchor in CostAnchor::ALL {
        std::hint::black_box(run_anchor(anchor));
        let mut best_ns = f64::INFINITY;
        for _ in 0..TAKES {
            let t0 = std::time::Instant::now();
            let (items, sink) = run_anchor(anchor);
            let elapsed_ns = t0.elapsed().as_nanos();
            std::hint::black_box(sink);
            if items > 0 {
                best_ns = best_ns.min((elapsed_ns as f64) / (items as f64));
            }
        }
        snapped[anchor as usize] = snap_cost_ratio(best_ns / anchor.reference_ns());
    }
    CostRatios(snapped)
}

/// Conversion lookahead distance for table count/touched entries.
const LIGHT_PF: usize = 16;

/// Conversion lookahead distance for dictionary fingerprint reads (`2 * LIGHT_PF`).
const LIGHT_FP_PF: usize = 2 * LIGHT_PF;

/// Maximum number of dictionary keys supported in one [`FrontPlan`].
pub(crate) const MAX_LIGHT_KEYS: usize = 16;

/// Maximum stack record words supported without heap allocation.
const MAX_STACK_RECORD_WORDS: usize = 64;

/// Decision returned by [`FrontLight::consume`] for one incoming code window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FrontDecision {
    /// Window rows were counted in [`FrontLight`] (or emitted into `T1`).
    Consumed,
    /// Window was declined and must be routed through the shared row path once.
    Declined,
}

/// Aggregation route for one single-key dictionary claim, chosen afresh for
/// every claim by [`FrontPlan::single_claim_route`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SingleClaimRoute {
    /// [`FrontLight`] counts the claim in its storage.
    Front,
    /// Each run of equal codes is written straight into `T1` as one weighted
    /// record (see [`for_each_code_run`]): the claim is poorly amortized, its
    /// dictionary exceeds [`LIGHT_MAX_CODES`], or its counts do not fit.
    Direct,
}

/// Machine-adjusted cost thresholds governing [`FrontLight`] admission, dense
/// conversion, and 4-way single-key lane selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FrontCostFacts {
    /// Per-core L1 data-cache share in bytes (`64 KiB` on reference).
    pub(crate) l1_share_bytes: usize,
    /// Claim admission and dense-walk break-even threshold (`3` on reference).
    pub(crate) light_dense: u64,
    /// Minimum rows per code required for 4-way counting (`4` on reference).
    pub(crate) way_rows_per_code: u64,
}

impl Default for FrontCostFacts {
    fn default() -> Self {
        Self::reference()
    }
}

impl FrontCostFacts {
    /// Reference-machine thresholds (`64 KiB` L1 share, dense `3`, 4-way `4`
    /// rows/code, `4,096` max 4-way codes).
    #[inline]
    #[must_use]
    pub(crate) const fn reference() -> Self {
        Self {
            l1_share_bytes: LIGHT_REF_L1_SHARE_BYTES,
            light_dense: LIGHT_DENSE_DEFAULT,
            way_rows_per_code: LIGHT_WAY_ROWS_A_CODE_DEFAULT,
        }
    }

    /// Constructs machine-adjusted [`FrontCostFacts`] from explicit `l1d_bytes`,
    /// `smt` sibling count, and host [`CostRatios`].
    #[inline]
    #[must_use]
    pub(crate) const fn from_topology_and_ratios(
        l1d_bytes: usize,
        smt: u32,
        ratios: &CostRatios,
    ) -> Self {
        let smt_div = if smt == 0 { 1 } else { smt as usize };
        let share = l1d_bytes / smt_div;
        let l1_share = if share < 16 { 16 } else { share };
        Self {
            l1_share_bytes: l1_share,
            light_dense: light_dense_on(ratios),
            way_rows_per_code: light_way_rows_per_code_on(ratios),
        }
    }

    /// Detects per-core L1 data-cache share (`l1d / smt`) and host anchor
    /// cost ratios once per process, deriving `light_dense` and
    /// `way_rows_per_code` from the installed [`CostRatios`].
    #[must_use]
    pub(crate) fn detect_host() -> Self {
        let (l1d_bytes, smt) = host_l1d_and_smt();
        let ratios = installed_cost_ratios();
        Self::from_topology_and_ratios(l1d_bytes, smt, &ratios)
    }

    /// Maximum single-key dictionary codes eligible for 4-way counting
    /// (`l1_share_bytes / 16`).
    #[inline]
    #[must_use]
    pub(crate) const fn ways_max_codes(self) -> usize {
        self.l1_share_bytes / 16
    }

    /// Returns `true` when `claim_rows * light_dense >= ncodes`.
    #[inline]
    #[must_use]
    pub(crate) const fn claim_takes(self, claim_rows: u64, ncodes: usize) -> bool {
        claim_rows.saturating_mul(self.light_dense) >= ncodes as u64
    }

    /// Returns `true` when `touched * light_dense >= ncodes` on conversion.
    #[inline]
    #[must_use]
    pub(crate) const fn dense_on_flush(self, touched: usize, ncodes: usize) -> bool {
        (touched as u64).saturating_mul(self.light_dense) >= ncodes as u64
    }

    /// Returns `true` when a single-key claim qualifies for 4-way counting.
    #[inline]
    #[must_use]
    pub(crate) const fn ways_eligible(
        self,
        nkeys: usize,
        claim_rows: u64,
        ncodes: usize,
        groups_est: u64,
    ) -> bool {
        let max_codes = self.ways_max_codes();
        nkeys == 1
            && ncodes > 0
            && ncodes <= max_codes
            && groups_est <= max_codes as u64
            && claim_rows >= (ncodes as u64).saturating_mul(self.way_rows_per_code)
    }
}

/// Slot binding and nullability descriptor for one grouped dictionary key in
/// [`FrontPlan`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FrontKeyDesc {
    /// Optional [`SlotKind::MinCode`] slot tracking this key's minimum
    /// [`CodeRepresentative`].
    pub(crate) rep_slot: Option<usize>,
    /// Optional [`SlotKind::Count`] slot tracking non-null counts (`COUNT(col)`).
    pub(crate) nonnull_count_slot: Option<usize>,
    /// Whether this grouped key column can contain SQL `NULL`.
    pub(crate) nullable: bool,
}

/// Validated execution plan for [`FrontLight`].
#[derive(Clone, Debug)]
pub(crate) struct FrontPlan {
    /// Physical `T1` record descriptor matching emitted records.
    pub(crate) desc: RecordDesc,
    /// Primary [`SlotKind::Count`] slot index (must match `desc.sentinel`).
    pub(crate) count_slot: usize,
    /// Per-key representative/non-null-count/nullability bindings.
    pub(crate) keys: Vec<FrontKeyDesc>,
    /// Whether any key in `keys` is nullable.
    pub(crate) any_nullable: bool,
    /// Estimated total distinct output groups for admission gating.
    pub(crate) groups: u64,
    /// Machine-adjusted cost thresholds.
    pub(crate) cost: FrontCostFacts,
    /// Optional cooperative cancellation token polled on entry and conversion loops.
    pub(crate) cancel: Option<CancellationToken>,
}

/// Parses a sysfs cache size string (`"64K"`, `"2M"`, or plain bytes).
fn parse_sysfs_cache_size(raw: &str) -> Option<usize> {
    let split = raw
        .trim_end_matches(|c: char| c.is_ascii_alphabetic())
        .len();
    let (num, unit) = raw.split_at(split);
    let n: usize = num.parse().ok()?;
    match unit {
        "K" | "k" => n.checked_shl(10),
        "M" | "m" => n.checked_shl(20),
        "" => Some(n),
        _ => None,
    }
}

/// Counts CPU indices in a sysfs list such as `"0,2"` or `"0-1"`.
fn parse_cpu_list_count(raw: &str) -> Option<u32> {
    let mut total = 0_u32;
    for part in raw.split(',') {
        total = total.checked_add(match part.split_once('-') {
            Some((a, b)) => {
                let lo: u32 = a.trim().parse().ok()?;
                let hi: u32 = b.trim().parse().ok()?;
                hi.checked_sub(lo)?.checked_add(1)?
            }
            None => 1,
        })?;
    }
    (total > 0).then_some(total)
}

/// Reads host L1 data-cache size and SMT sibling count once from sysfs,
/// falling back to the reference `(64 KiB, 1)` when unavailable.
fn host_l1d_and_smt() -> (usize, u32) {
    static L1D_SMT: OnceLock<(usize, u32)> = OnceLock::new();
    *L1D_SMT.get_or_init(|| {
        let mut l1d = LIGHT_REF_L1_SHARE_BYTES;
        for idx in 0..8 {
            let dir = format!("/sys/devices/system/cpu/cpu0/cache/index{idx}");
            let Ok(level) = std::fs::read_to_string(format!("{dir}/level")) else {
                break;
            };
            if level.trim().parse::<u32>().ok() != Some(1) {
                continue;
            }
            let Ok(kind) = std::fs::read_to_string(format!("{dir}/type")) else {
                continue;
            };
            if kind.trim() != "Data" {
                continue;
            }
            if let Ok(size) = std::fs::read_to_string(format!("{dir}/size"))
                && let Some(bytes) = parse_sysfs_cache_size(size.trim())
                && bytes > 0
            {
                l1d = bytes;
                break;
            }
        }
        let smt =
            std::fs::read_to_string("/sys/devices/system/cpu/cpu0/topology/thread_siblings_list")
                .ok()
                .and_then(|s| parse_cpu_list_count(s.trim()))
                .unwrap_or(1);
        (l1d, smt)
    })
}

/// Detects host [`MachineFacts`] (`l2_share_bytes = max(l2 / smt, 64 KiB)`,
/// `partition_slice_bytes = floor_pow2(l2_share / 4)`) once per process.
#[must_use]
pub(crate) fn detect_host_machine_facts() -> MachineFacts {
    let (_, smt) = host_l1d_and_smt();
    let l2_total =
        usize::try_from(crate::oracle::hash_partition::host_l2_bytes()).unwrap_or(2 << 20);
    let smt_usize = usize::try_from(smt.max(1)).unwrap_or(1);
    let l2_share = (l2_total / smt_usize).max(64 << 10);
    let quarter = (l2_share / 4).max(1);
    let slice = 1_usize << quarter.ilog2();
    MachineFacts {
        l2_share_bytes: Some(l2_share),
        partition_slice_bytes: slice,
    }
}

/// Polls an optional [`CancellationToken`] via [`check_cancel`].
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` has been cancelled.
#[inline]
fn check_cancel_opt(cancel: Option<&CancellationToken>) -> DataFusionResult<()> {
    match cancel {
        Some(token) => check_cancel(token),
        None => Ok(()),
    }
}

impl FrontPlan {
    /// Validates and builds a [`FrontPlan`] for 1..=16 dictionary key columns.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if `keys` is empty or exceeds `16`,
    /// `desc` exceeds [`MAX_STACK_RECORD_WORDS`] or uses `implicit_count`,
    /// `count_slot` does not name `desc`'s sentinel `Count` slot, key-word width
    /// disagrees with `2 * keys.len() + usize::from(any_nullable)`, or any key
    /// slot binding has an incompatible [`SlotKind`].
    pub(crate) fn try_new(
        desc: RecordDesc,
        count_slot: usize,
        keys: &[FrontKeyDesc],
        groups: u64,
        cost: FrontCostFacts,
    ) -> DataFusionResult<Self> {
        if keys.is_empty() || keys.len() > MAX_LIGHT_KEYS {
            return Err(DataFusionError::Plan(format!(
                "front light supports 1..={MAX_LIGHT_KEYS} keys, got {}",
                keys.len()
            )));
        }
        if desc.words > MAX_STACK_RECORD_WORDS {
            return Err(DataFusionError::Plan(format!(
                "front light record width {} exceeds stack limit {MAX_STACK_RECORD_WORDS}",
                desc.words
            )));
        }
        if desc.implicit_count {
            return Err(DataFusionError::Plan(
                "front light requires explicit count_slot rather than implicit_count".to_owned(),
            ));
        }
        let Some(sentinel_slot) = desc.slots.get(count_slot) else {
            return Err(DataFusionError::Plan(format!(
                "front light count_slot {count_slot} out of bounds"
            )));
        };
        if sentinel_slot.kind != SlotKind::Count || sentinel_slot.offset != desc.sentinel {
            return Err(DataFusionError::Plan(
                "front light count_slot must match sentinel Count slot".to_owned(),
            ));
        }
        let any_nullable = keys.iter().any(|k| k.nullable);
        let expected_kw = keys
            .len()
            .saturating_mul(2)
            .saturating_add(usize::from(any_nullable));
        if desc.key_words != expected_kw {
            return Err(DataFusionError::Plan(format!(
                "front light expected key_words={expected_kw}, got {}",
                desc.key_words
            )));
        }
        for (idx, k) in keys.iter().enumerate() {
            validate_key_slot(&desc, idx, k.rep_slot, SlotKind::MinCode, "rep_slot")?;
            validate_key_slot(
                &desc,
                idx,
                k.nonnull_count_slot,
                SlotKind::Count,
                "nonnull_count_slot",
            )?;
        }
        Ok(Self {
            desc,
            count_slot,
            keys: keys.to_vec(),
            any_nullable,
            groups,
            cost,
            cancel: None,
        })
    }

    /// Returns whether [`FrontLight`] latches decline at open for this plan: a
    /// multi-key plan whose group estimate exceeds [`LIGHT_KEYS_MAX_GROUPS`]
    /// bypasses every window and never touches counter storage, so callers
    /// size such bypass-only work with zero [`FrontLight`] words.
    #[inline]
    #[must_use]
    pub(crate) fn is_bypass_only(&self) -> bool {
        self.keys.len() > 1 && self.groups > LIGHT_KEYS_MAX_GROUPS
    }

    /// Returns whether every counted record this plan emits is exactly the
    /// compact `[fp_lo, fp_hi, count, rep]` layout: one non-nullable key, no
    /// validity word or non-null count, the count at word `2`, and the
    /// representative at word `3`. Such records need no opened template, so
    /// the counted flush writes them through [`CompactCountWriter`].
    #[must_use]
    pub(crate) fn is_compact_counted(&self) -> bool {
        let [key] = self.keys.as_slice() else {
            return false;
        };
        let offset =
            |slot: Option<usize>| slot.and_then(|i| self.desc.slots.get(i)).map(|s| s.offset);
        self.desc.words == 4
            && self.desc.key_words == 2
            && self.desc.validity.is_none()
            && key.nonnull_count_slot.is_none()
            && offset(Some(self.count_slot)) == Some(2)
            && offset(key.rep_slot) == Some(3)
    }

    /// Returns the [`FrontLight`] storage words a single-key claim of
    /// `claim_rows` rows over `ncodes` codes binds: `2 * ncodes` when it counts
    /// in 4 ways, else `ncodes` packed `u32` counts rounded to whole word pairs.
    #[inline]
    #[must_use]
    const fn single_front_words(&self, claim_rows: u64, ncodes: usize) -> usize {
        if self.cost.ways_eligible(1, claim_rows, ncodes, self.groups) {
            ncodes.saturating_mul(2)
        } else {
            ncodes.div_ceil(2).saturating_mul(2)
        }
    }

    /// Chooses how one single-key dictionary claim of `claim_rows` rows over a
    /// `dict_len`-code dictionary is aggregated, given `front_words` of
    /// [`FrontLight`] storage.
    ///
    /// The claim takes [`SingleClaimRoute::Front`] only when `dict_len` is in
    /// `1..=`[`LIGHT_MAX_CODES`], [`FrontCostFacts::claim_takes`] holds (its
    /// rows touch codes densely enough that counting then walking the counts
    /// beats a record per run), and its counts fit `front_words`. Every other
    /// claim takes [`SingleClaimRoute::Direct`]. Passing `front_words = 0`
    /// therefore always yields `Direct`.
    #[must_use]
    pub(crate) const fn single_claim_route(
        &self,
        front_words: usize,
        claim_rows: u64,
        dict_len: usize,
    ) -> SingleClaimRoute {
        match self.single_claim_words(claim_rows, dict_len) {
            Some(words) if words <= front_words => SingleClaimRoute::Front,
            _ => SingleClaimRoute::Direct,
        }
    }

    /// Returns the [`FrontLight`] storage words a single-key claim of
    /// `claim_rows` rows over a `dict_len`-code dictionary needs, or `None`
    /// when the claim is not eligible for [`SingleClaimRoute::Front`] at any
    /// storage size (an empty dictionary, one past [`LIGHT_MAX_CODES`], or
    /// rows too few to amortize the counts). Callers grow storage to this
    /// size before [`Self::single_claim_route`] decides.
    #[must_use]
    pub(crate) const fn single_claim_words(
        &self,
        claim_rows: u64,
        dict_len: usize,
    ) -> Option<usize> {
        if dict_len != 0
            && dict_len <= LIGHT_MAX_CODES
            && self.cost.claim_takes(claim_rows, dict_len)
        {
            Some(self.single_front_words(claim_rows, dict_len))
        } else {
            None
        }
    }

    /// Attaches an optional cooperative [`CancellationToken`] polled on entry
    /// and within every `<= 1,024` visited codes during accumulation/conversion.
    #[inline]
    #[must_use]
    pub(crate) fn with_cancel(mut self, cancel: Option<CancellationToken>) -> Self {
        self.cancel = cancel;
        self
    }

    /// Convenience constructor for a single string/binary dictionary key.
    ///
    /// # Errors
    ///
    /// Propagates validation errors from [`Self::try_new`].
    pub(crate) fn single_str(
        desc: RecordDesc,
        count_slot: usize,
        rep_slot: Option<usize>,
        nonnull_count_slot: Option<usize>,
        nullable: bool,
        groups: u64,
        cost: FrontCostFacts,
    ) -> DataFusionResult<Self> {
        Self::try_new(
            desc,
            count_slot,
            &[FrontKeyDesc {
                rep_slot,
                nonnull_count_slot,
                nullable,
            }],
            groups,
            cost,
        )
    }
}

/// Validates one optional slot reference on a [`FrontKeyDesc`].
///
/// # Errors
///
/// Returns [`DataFusionError::Plan`] if `slot_opt` is out of bounds or has a
/// [`SlotKind`] other than `expected`.
fn validate_key_slot(
    desc: &RecordDesc,
    key_idx: usize,
    slot_opt: Option<usize>,
    expected: SlotKind,
    label: &str,
) -> DataFusionResult<()> {
    let Some(slot_idx) = slot_opt else {
        return Ok(());
    };
    let Some(slot) = desc.slots.get(slot_idx) else {
        return Err(DataFusionError::Plan(format!(
            "front light key {key_idx} {label} {slot_idx} out of bounds"
        )));
    };
    if slot.kind != expected {
        return Err(DataFusionError::Plan(format!(
            "front light key {key_idx} {label} {slot_idx} must be {expected:?}, got {:?}",
            slot.kind
        )));
    }
    Ok(())
}

/// Retained 128-bit fingerprint lookup backing one dictionary part without heap
/// copying or decoding string bytes.
#[derive(Clone)]
pub(crate) enum CodeFingerprints {
    /// Shared slice of 128-bit `[lo, hi]` fingerprints indexed by code.
    #[cfg(test)]
    ArcSlice(Arc<[[u64; 2]]>),
    /// Prepared dictionary lane binding (covers flat, cached, and arrow dicts).
    Binding(Arc<PreparedDictBinding>),
}

impl CodeFingerprints {
    /// Returns the `[lo, hi]` 128-bit fingerprint for `code`.
    #[inline]
    fn get(&self, code: u32) -> Option<[u64; 2]> {
        match self {
            #[cfg(test)]
            Self::ArcSlice(fps) => fps.get(code as usize).copied(),
            Self::Binding(binding) => binding.fingerprint(code),
        }
    }

    /// Returns `true` when dictionary entry `code` is non-null.
    #[inline]
    pub(crate) fn is_dict_entry_valid(&self, code: u32) -> bool {
        match self {
            #[cfg(test)]
            Self::ArcSlice(_) => true,
            Self::Binding(binding) => binding.is_valid(code),
        }
    }

    /// Returns the contiguous `[lo, hi]` fingerprint slice indexed by code, when
    /// the backing computed one.
    #[inline]
    fn slice(&self) -> Option<&[[u64; 2]]> {
        match self {
            #[cfg(test)]
            Self::ArcSlice(fps) => Some(fps),
            Self::Binding(binding) => binding.fingerprints_slice(),
        }
    }

    /// Issues a non-faulting read prefetch for `code`'s fingerprint when backed
    /// by a contiguous fingerprint slice.
    #[inline]
    fn prefetch(&self, code: u32) {
        match self {
            #[cfg(test)]
            Self::ArcSlice(fps) => prefetch_slice_element(fps, code as usize),
            Self::Binding(binding) => {
                if let Some(fps) = binding.fingerprints_slice() {
                    prefetch_slice_element(fps, code as usize);
                }
            }
        }
    }
}

/// Retained dictionary-value validity matching [`CodeFingerprints`].
#[derive(Clone, Default)]
pub(crate) enum DictEntryValidity {
    /// All entries are non-null (or validity is checked via [`PreparedDictBinding`]).
    #[default]
    AllValid,
    /// The dictionary's own retained validity bitmap indexed by code, shared
    /// (not copied) with the values it describes.
    Bits(vortex::buffer::BitBuffer),
}

impl DictEntryValidity {
    /// Returns `true` when dictionary entry `code` is valid (`Some`); a code
    /// past the bitmap is invalid.
    #[inline]
    #[must_use]
    pub(crate) fn is_valid(&self, code: u32) -> bool {
        match self {
            Self::AllValid => true,
            Self::Bits(bits) => (code as usize) < bits.len() && bits.value(code as usize),
        }
    }
}

/// Per-key code tile and retained dictionary identity passed inside [`CodeWindow`].
pub(crate) struct CodeKeyWindow<'a> {
    /// Decoded dictionary code slice for this window.
    pub(crate) codes: &'a [u32],
    /// Row-level validity for `codes`.
    pub(crate) validity: TileValidity<'a>,
    /// Number of entries in the bound dictionary part (`0..dict_len`).
    pub(crate) dict_len: usize,
    /// Stable per-dictionary identity used to detect dictionary changes.
    pub(crate) dict_id: u64,
    /// Optional dictionary-entry validity (in addition to `Binding::is_valid`).
    pub(crate) dict_validity: DictEntryValidity,
    /// Retained 128-bit fingerprint lookup for this dictionary part.
    pub(crate) fingerprints: CodeFingerprints,
}

/// Incoming code-tile window for one grouped partition claim.
pub(crate) struct CodeWindow<'a> {
    /// Retained source ordinal recorded in [`CodeRepresentative`].
    pub(crate) part_id: u32,
    /// Total rows in the enclosing claim used for admission decisions.
    pub(crate) claim_rows: u64,
    /// Active row count in this window (`bounds.len()` or `selection.len()`).
    pub(crate) window_rows: u64,
    /// Slice bounds within each key's `codes` / `validity` when `selection` is `None`.
    pub(crate) bounds: Range<usize>,
    /// Optional filtered row indices within each key's `codes` / `validity`.
    pub(crate) selection: Option<&'a [u32]>,
    /// Per-key code windows in [`FrontPlan::keys`] order.
    pub(crate) keys: &'a [CodeKeyWindow<'a>],
}

/// Retained metadata for one bound dictionary key while accumulated in [`FrontLight`].
struct RetainedKeyDict {
    dict_len: usize,
    dict_id: u64,
    stride: usize,
    dict_validity: DictEntryValidity,
    fingerprints: CodeFingerprints,
}

/// Active `(part_id, dict_ids)` binding currently held in [`FrontLight::storage`].
struct BoundPart {
    part_id: u32,
    nkeys: usize,
    product: usize,
    cnt_words: usize,
    four_way: bool,
    touched_len: usize,
    null_count: u64,
    counted_rows: u64,
    keys: [Option<RetainedKeyDict>; MAX_LIGHT_KEYS],
}

impl BoundPart {
    /// Returns `true` when `window` targets the exact same `(part_id, dict_ids, dict_lens)`.
    fn matches(&self, window: &CodeWindow<'_>) -> bool {
        if self.part_id != window.part_id || self.nkeys != window.keys.len() {
            return false;
        }
        for (idx, kw) in window.keys.iter().enumerate() {
            let Some(bound_key) = self.keys[idx].as_ref() else {
                return false;
            };
            if bound_key.dict_id != kw.dict_id || bound_key.dict_len != kw.dict_len {
                return false;
            }
        }
        true
    }
}

/// Admitted [`FrontLight`] storage grown past the caller's slab: a
/// depot-checked-out buffer and the reservation charged to its capacity.
pub(crate) type GrownFrontStorage = (Vec<u64>, crate::oracle::memory::TrackedReservation);

/// Checks out `words` of scratch from `depot`, trimming an oversized warm slab
/// (the depot may return up to twice the request) to exactly `words` and
/// releasing the trimmed bytes, so a warm depot admits the same worker and
/// Front geometry as a cold one and a parked slab never takes a peer's share.
///
/// The shrink returns the slab's tail in place, so it needs no extra memory and
/// keeps the faulted head pages that make warm reuse worthwhile.
///
/// # Errors
///
/// Propagates the depot's checkout errors, including pool refusal of a miss.
pub(crate) fn checkout_bounded_scratch(
    depot: &super::block_store::SlabDepot,
    words: usize,
    label: &str,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DataFusionResult<GrownFrontStorage> {
    let (mut buf, mut res) = depot.checkout_scratch(words, label, pool)?;
    if buf.capacity() > words {
        buf.truncate(words);
        buf.shrink_to(words);
        res.sync_exact(buf.capacity().saturating_mul(size_of::<u64>()))?;
    }
    Ok((buf, res))
}

/// Counter storage behind one [`FrontLight`]: the caller's slab until a claim
/// needs more words, then an admitted grown buffer.
enum FrontStorage<'a> {
    /// Caller-owned slab handed to [`FrontLight::try_open`].
    Borrowed(&'a mut [u64]),
    /// Buffer checked out by [`FrontLight::try_grow`] and owned until
    /// [`FrontLight::finish`] returns it.
    Grown(GrownFrontStorage),
}

impl FrontStorage<'_> {
    /// Returns the active counter words.
    fn words(&mut self) -> &mut [u64] {
        match self {
            Self::Borrowed(words) => words,
            Self::Grown((buf, _)) => buf,
        }
    }

    /// Returns the active counter word count.
    fn len(&self) -> usize {
        match self {
            Self::Borrowed(words) => words.len(),
            Self::Grown((buf, _)) => buf.len(),
        }
    }
}

/// High-speed dictionary-code front counter writing counted groups directly
/// into [`T1`] on part change or finish.
pub(crate) struct FrontLight<'a> {
    /// Count and code-list words: the caller's borrowed slice until a claim
    /// grows them into a pool-charged depot slab returned by `finish`.
    storage: FrontStorage<'a>,
    /// Admission, growth, and conversion thresholds shared by every claim.
    plan: FrontPlan,
    /// Leading `u64` words of `storage` guaranteed to contain all `0`s.
    clean_cnt_words: usize,
    /// Permanently latched when multi-key estimate or retention fails.
    declined: bool,
    /// Currently bound dictionary part waiting to flush on change or `finish`.
    bound: Option<BoundPart>,
}

impl<'a> FrontLight<'a> {
    /// Opens a [`FrontLight`] over caller-owned `storage` for `plan`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `plan` can admit
    /// windows and `storage.len()` is smaller than [`LIGHT_MIN_CODES`] `u64`
    /// words (`8 KiB`). A [`FrontPlan::is_bypass_only`] plan opens declined
    /// over any `storage`, including an empty slice, because it never writes it.
    pub(crate) fn try_open(storage: &'a mut [u64], plan: FrontPlan) -> DataFusionResult<Self> {
        let declined = plan.is_bypass_only();
        if !declined && storage.len() < LIGHT_MIN_CODES {
            return Err(DataFusionError::ResourcesExhausted(format!(
                "front light storage words {} below minimum {LIGHT_MIN_CODES}",
                storage.len()
            )));
        }
        Ok(Self {
            storage: FrontStorage::Borrowed(storage),
            plan,
            clean_cnt_words: 0,
            declined,
            bound: None,
        })
    }

    /// Returns whether multi-key decline has been latched for this operator.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn is_declined(&self) -> bool {
        self.declined
    }

    /// Latches the decline flag so every later [`Self::consume`] returns
    /// [`FrontDecision::Declined`] and [`Self::try_grow`] keeps storage
    /// unchanged, letting tests reach a caller's decline-replay path with
    /// storage that already admits the claim.
    #[cfg(test)]
    pub(crate) fn decline_new_parts(&mut self) {
        self.declined = true;
    }

    /// Returns the bound part's counted-row total, letting tests drive it to
    /// the `u32` rollover without counting `u32::MAX` rows.
    #[cfg(test)]
    pub(crate) fn bound_counted_rows_mut(&mut self) -> Option<&mut u64> {
        self.bound.as_mut().map(|b| &mut b.counted_rows)
    }

    /// Consumes one code window, either accumulating it in `storage` (returning
    /// [`FrontDecision::Consumed`]) or flushing any prior part and declining
    /// (`FrontDecision::Declined`) without emitting the incoming rows.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if key count/bounds mismatch `plan`, an
    /// out-of-range dictionary code is encountered, or flushing into `producer`
    /// fails.
    pub(crate) fn consume(
        &mut self,
        window: CodeWindow<'_>,
        producer: &mut T1<'_>,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<FrontDecision> {
        check_cancel_opt(self.plan.cancel.as_ref())?;
        self.validate_window(&window)?;
        if let Some(bound) = self.bound.as_ref() {
            if bound.matches(&window)
                && u32::try_from(bound.counted_rows.saturating_add(window.window_rows)).is_ok()
            {
                return self.accumulate_bound(&window, producer, sink);
            }
            self.flush_bound(producer, sink)?;
        }

        if self.declined || window.window_rows == 0 {
            return Ok(FrontDecision::Declined);
        }
        if !self.admit_new_part(&window) {
            return Ok(FrontDecision::Declined);
        }
        self.bind_part(&window)?;
        self.accumulate_bound(&window, producer, sink)
    }

    /// Returns the counter words currently available to a claim.
    #[inline]
    #[must_use]
    pub(crate) fn storage_words(&self) -> usize {
        self.storage.len()
    }

    /// Grows counter storage to hold at least `words` before a claim binds.
    ///
    /// Returns `Ok(true)` when storage already holds `words` or grew to the
    /// next power of two at or above `words` (at most [`LIGHT_MAX_CODES`]
    /// words unless `words` itself is larger). Growth flushes any bound part
    /// into `producer`, then checks out a dirty buffer from `depot`, which
    /// charges `pool` before allocating; a refused charge returns `Ok(false)`
    /// with nothing charged, leaving the current storage in place so the
    /// caller routes the claim direct. A previously grown buffer returns to
    /// `depot`. A declined (bypass-only) operator never grows.
    ///
    /// # Errors
    ///
    /// Propagates flush errors from `producer` and non-refusal checkout
    /// errors from `depot`.
    pub(crate) fn try_grow(
        &mut self,
        words: usize,
        (producer, sink): (&mut T1<'_>, &mut impl BlockSink),
        depot: &super::block_store::SlabDepot,
        (label, pool): (
            &str,
            &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
        ),
    ) -> DataFusionResult<bool> {
        if words <= self.storage.len() {
            return Ok(true);
        }
        if self.declined {
            return Ok(false);
        }
        self.flush_bound(producer, sink)?;
        let target = words.next_power_of_two().min(LIGHT_MAX_CODES).max(words);
        let grown = match checkout_bounded_scratch(depot, target, label, pool) {
            Ok(grown) => grown,
            Err(DataFusionError::ResourcesExhausted(_)) => return Ok(false),
            Err(e) => return Err(e),
        };
        if let FrontStorage::Grown((buf, res)) =
            std::mem::replace(&mut self.storage, FrontStorage::Grown(grown))
        {
            depot.checkin(buf, res);
        }
        self.clean_cnt_words = 0;
        Ok(true)
    }

    /// Flushes any retained counts into `producer` and consumes `self`,
    /// returning storage grown by [`Self::try_grow`] so the caller can check
    /// it back into its depot.
    ///
    /// # Errors
    ///
    /// Propagates any flush or sink error from `producer`.
    pub(crate) fn finish(
        mut self,
        producer: &mut T1<'_>,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<Option<GrownFrontStorage>> {
        check_cancel_opt(self.plan.cancel.as_ref())?;
        self.flush_bound(producer, sink)?;
        Ok(match self.storage {
            FrontStorage::Borrowed(_) => None,
            FrontStorage::Grown(grown) => Some(grown),
        })
    }

    /// Validates `window` shapes and ranges against `self.plan`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if `window.keys.len()` mismatches
    /// `self.plan` or any key slice/mask is shorter than `window.bounds.end`.
    fn validate_window(&self, window: &CodeWindow<'_>) -> DataFusionResult<()> {
        if window.keys.len() != self.plan.keys.len() {
            return Err(DataFusionError::Plan(format!(
                "front light expected {} keys, got {}",
                self.plan.keys.len(),
                window.keys.len()
            )));
        }
        for (idx, kw) in window.keys.iter().enumerate() {
            if window.bounds.end > kw.codes.len() {
                return Err(DataFusionError::Plan(format!(
                    "front light key {idx} bounds {:?} exceed codes len {}",
                    window.bounds,
                    kw.codes.len()
                )));
            }
            if let TileValidity::Mask(mask) = kw.validity
                && window.bounds.end > mask.len()
            {
                return Err(DataFusionError::Plan(format!(
                    "front light key {idx} mask len {} below bounds end {}",
                    mask.len(),
                    window.bounds.end
                )));
            }
        }
        Ok(())
    }

    /// Evaluates single-key and multi-key admission thresholds for `window`.
    fn admit_new_part(&self, window: &CodeWindow<'_>) -> bool {
        let nkeys = window.keys.len();
        let Some((product, _strides)) = compute_product_and_strides(window.keys) else {
            return false;
        };
        if product == 0 || product > LIGHT_MAX_CODES {
            return false;
        }
        if nkeys == 1 {
            let ncodes = window.keys[0].dict_len;
            return self.plan.cost.claim_takes(window.claim_rows, ncodes)
                && self.plan.single_front_words(window.claim_rows, ncodes) <= self.storage.len();
        }
        if (product as u64).saturating_mul(LIGHT_ROWS_A_COUNT) > window.claim_rows {
            return false;
        }
        let words_needed = product.div_ceil(2).saturating_mul(2);
        words_needed <= self.storage.len()
    }

    /// Binds `window`'s dictionary part and zeroes any uncleaned prefix words.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if key product computation overflows
    /// after admission.
    fn bind_part(&mut self, window: &CodeWindow<'_>) -> DataFusionResult<()> {
        let nkeys = window.keys.len();
        let Some((product, strides)) = compute_product_and_strides(window.keys) else {
            return Err(DataFusionError::Internal(
                "product overflow after admission check".to_owned(),
            ));
        };
        let four_way = nkeys == 1
            && self
                .plan
                .cost
                .ways_eligible(1, window.claim_rows, product, self.plan.groups);
        let cnt_words = if four_way {
            product.saturating_mul(2)
        } else {
            product.div_ceil(2)
        };
        if cnt_words > self.clean_cnt_words {
            self.storage.words()[self.clean_cnt_words..cnt_words].fill(0);
        }
        self.clean_cnt_words = if four_way {
            self.clean_cnt_words.max(cnt_words)
        } else {
            // `touched` begins at `cnt_words` and will dirty words >= `cnt_words`.
            cnt_words
        };
        let mut keys: [Option<RetainedKeyDict>; MAX_LIGHT_KEYS] = Default::default();
        for (idx, kw) in window.keys.iter().enumerate() {
            keys[idx] = Some(RetainedKeyDict {
                dict_len: kw.dict_len,
                dict_id: kw.dict_id,
                stride: strides[idx],
                dict_validity: kw.dict_validity.clone(),
                fingerprints: kw.fingerprints.clone(),
            });
        }
        self.bound = Some(BoundPart {
            part_id: window.part_id,
            nkeys,
            product,
            cnt_words,
            four_way,
            touched_len: 0,
            null_count: 0,
            counted_rows: 0,
            keys,
        });
        Ok(())
    }

    /// Accumulates `window` rows into the already-bound part.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, out-of-range code, or
    /// `producer` push failure.
    fn accumulate_bound(
        &mut self,
        window: &CodeWindow<'_>,
        producer: &mut T1<'_>,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<FrontDecision> {
        let cancel = self.plan.cancel.as_ref();
        check_cancel_opt(cancel)?;
        let Some(bound) = self.bound.as_mut() else {
            return Ok(FrontDecision::Declined);
        };
        if bound.nkeys == 1 {
            if bound.four_way {
                accumulate_single_four_way(self.storage.words(), bound, window, cancel)?;
            } else {
                accumulate_single_one_way(self.storage.words(), bound, window, cancel)?;
            }
            return Ok(FrontDecision::Consumed);
        }
        accumulate_multi_key(
            self.storage.words(),
            &self.plan,
            bound,
            window,
            producer,
            sink,
        )?;
        Ok(FrontDecision::Consumed)
    }

    /// Flushes the currently bound part into `producer`, clearing every touched
    /// `cnt` word so `storage[0..clean_cnt_words]` remains zeroed.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, unexpected `NULL` in a
    /// non-nullable key, or `producer` push failure.
    fn flush_bound(
        &mut self,
        producer: &mut T1<'_>,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        check_cancel_opt(self.plan.cancel.as_ref())?;
        let Some(bound) = self.bound.take() else {
            return Ok(());
        };
        if bound.nkeys == 1 {
            flush_single_key(self.storage.words(), &self.plan, &bound, producer, sink)?;
        } else {
            let retain_ok =
                flush_multi_key(self.storage.words(), &self.plan, &bound, producer, sink)?;
            if !retain_ok {
                self.declined = true;
            }
        }
        Ok(())
    }
}

/// Computes `product = ∏ dict_len` and row-major strides for `keys`.
fn compute_product_and_strides(
    keys: &[CodeKeyWindow<'_>],
) -> Option<(usize, [usize; MAX_LIGHT_KEYS])> {
    let mut strides = [0_usize; MAX_LIGHT_KEYS];
    let mut product = 1_usize;
    for (idx, kw) in keys.iter().enumerate().rev() {
        strides[idx] = product;
        product = product.checked_mul(kw.dict_len)?;
    }
    Some((product, strides))
}

/// Returns `true` if row `row` in `kw` is valid at both row and dictionary levels.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `kw.codes[row]` exceeds
/// `bound_key.dict_len`.
#[inline]
fn row_key_code(
    kw: &CodeKeyWindow<'_>,
    bound_key: &RetainedKeyDict,
    row: usize,
) -> DataFusionResult<Option<u32>> {
    let row_valid = match kw.validity {
        TileValidity::AllValid => true,
        TileValidity::AllNull => false,
        TileValidity::Mask(mask) => mask[row],
    };
    if !row_valid {
        return Ok(None);
    }
    let code = kw.codes[row];
    if (code as usize) >= bound_key.dict_len {
        return Err(DataFusionError::Execution(format!(
            "dictionary code {code} exceeds dict_len {}",
            bound_key.dict_len
        )));
    }
    if !bound_key.fingerprints.is_dict_entry_valid(code) || !bound_key.dict_validity.is_valid(code)
    {
        return Ok(None);
    }
    Ok(Some(code))
}

/// Accumulates a 1-key window into the 4-way interleaved `cnt` workspace.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or out-of-bounds
/// dictionary code.
fn accumulate_single_four_way(
    storage: &mut [u64],
    bound: &mut BoundPart,
    window: &CodeWindow<'_>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let kw = &window.keys[0];
    if bound.keys[0].is_none() {
        return Ok(());
    }
    // Dictionary-entry validity is not checked per row: a code whose entry is
    // null is counted like any other and re-routed to the `NULL` group once
    // per touched code by `SingleCodeIdentity::resolve` at flush.
    if window.selection.is_none() && matches!(kw.validity, TileValidity::AllValid) {
        return accumulate_four_way_fast(
            storage,
            bound,
            &kw.codes[window.bounds.clone()],
            window.bounds.start,
            cancel,
        );
    }
    accumulate_four_way_checked(storage, bound, kw, window, cancel)
}

/// Fast 4-way lane accumulation for row-valid contiguous slices without
/// selection: every in-range code is counted in lane `row & 3`, including
/// codes of null dictionary entries, which the flush folds into the `NULL`
/// group.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or out-of-bounds
/// dictionary code.
fn accumulate_four_way_fast(
    storage: &mut [u64],
    bound: &mut BoundPart,
    codes: &[u32],
    base_row: usize,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    check_cancel_opt(cancel)?;
    let dict_len = bound.product;
    let o0 = (base_row & 3) * dict_len;
    let o1 = ((base_row + 1) & 3) * dict_len;
    let o2 = ((base_row + 2) & 3) * dict_len;
    let o3 = ((base_row + 3) & 3) * dict_len;
    let chunk_poll = CANCEL_POLL_INTERVAL / LIGHT_WAYS;
    let (chunks, tail) = codes.as_chunks::<LIGHT_WAYS>();
    for (chunk_idx, &[c0, c1, c2, c3]) in chunks.iter().enumerate() {
        if chunk_idx & (chunk_poll - 1) == 0 && chunk_idx > 0 {
            check_cancel_opt(cancel)?;
        }
        let (i0, i1, i2, i3) = (c0 as usize, c1 as usize, c2 as usize, c3 as usize);
        if i0 >= dict_len || i1 >= dict_len || i2 >= dict_len || i3 >= dict_len {
            return Err(DataFusionError::Execution(format!(
                "dictionary code out of bounds for dict_len {dict_len}"
            )));
        }
        inc_u32(storage, 0, o0 + i0);
        inc_u32(storage, 0, o1 + i1);
        inc_u32(storage, 0, o2 + i2);
        inc_u32(storage, 0, o3 + i3);
    }
    let tail_base = base_row + chunks.len() * LIGHT_WAYS;
    for (idx, &c) in tail.iter().enumerate() {
        if idx & (CANCEL_POLL_INTERVAL - 1) == 0 && idx > 0 {
            check_cancel_opt(cancel)?;
        }
        let ci = c as usize;
        if ci >= dict_len {
            return Err(DataFusionError::Execution(format!(
                "dictionary code {c} exceeds dict_len {dict_len}"
            )));
        }
        inc_u32(storage, 0, ((tail_base + idx) & 3) * dict_len + ci);
    }
    bound.counted_rows = bound.counted_rows.saturating_add(codes.len() as u64);
    Ok(())
}

/// Checked 4-way lane accumulation handling row/dictionary nulls and selections.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or out-of-bounds
/// dictionary code.
fn accumulate_four_way_checked(
    storage: &mut [u64],
    bound: &mut BoundPart,
    kw: &CodeKeyWindow<'_>,
    window: &CodeWindow<'_>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    check_cancel_opt(cancel)?;
    let Some(bound_key) = bound.keys[0].as_ref() else {
        return Ok(());
    };
    let stride = bound.product;
    let mut valid_rows = 0_u64;
    let mut nulls = 0_u64;
    if let Some(sel) = window.selection {
        for (idx, &raw) in sel.iter().enumerate() {
            if idx & (CANCEL_POLL_INTERVAL - 1) == 0 && idx > 0 {
                check_cancel_opt(cancel)?;
            }
            let row = raw as usize;
            match row_key_code(kw, bound_key, row)? {
                Some(code) => {
                    inc_u32(storage, 0, (row & 3) * stride + (code as usize));
                    valid_rows += 1;
                }
                None => nulls += 1,
            }
        }
    } else {
        for (idx, row) in window.bounds.clone().enumerate() {
            if idx & (CANCEL_POLL_INTERVAL - 1) == 0 && idx > 0 {
                check_cancel_opt(cancel)?;
            }
            match row_key_code(kw, bound_key, row)? {
                Some(code) => {
                    inc_u32(storage, 0, (row & 3) * stride + (code as usize));
                    valid_rows += 1;
                }
                None => nulls += 1,
            }
        }
    }
    bound.null_count = bound.null_count.saturating_add(nulls);
    bound.counted_rows = bound.counted_rows.saturating_add(valid_rows);
    Ok(())
}

/// Accumulates a 1-key window into ordinary `(cnt, touched)` workspace.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or out-of-bounds
/// dictionary code.
fn accumulate_single_one_way(
    storage: &mut [u64],
    bound: &mut BoundPart,
    window: &CodeWindow<'_>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    check_cancel_opt(cancel)?;
    let kw = &window.keys[0];
    let Some(bound_key) = bound.keys[0].as_ref() else {
        return Ok(());
    };
    let touched_base = bound.cnt_words;
    let mut touched_len = bound.touched_len;
    let mut valid_rows = 0_u64;
    let mut nulls = 0_u64;
    if let Some(sel) = window.selection {
        for (idx, &raw) in sel.iter().enumerate() {
            if idx & (CANCEL_POLL_INTERVAL - 1) == 0 && idx > 0 {
                check_cancel_opt(cancel)?;
            }
            let row = raw as usize;
            match row_key_code(kw, bound_key, row)? {
                Some(code) => {
                    bump_touched_code(storage, touched_base, &mut touched_len, code);
                    valid_rows += 1;
                }
                None => nulls += 1,
            }
        }
    } else {
        for (idx, row) in window.bounds.clone().enumerate() {
            if idx & (CANCEL_POLL_INTERVAL - 1) == 0 && idx > 0 {
                check_cancel_opt(cancel)?;
            }
            match row_key_code(kw, bound_key, row)? {
                Some(code) => {
                    bump_touched_code(storage, touched_base, &mut touched_len, code);
                    valid_rows += 1;
                }
                None => nulls += 1,
            }
        }
    }
    bound.touched_len = touched_len;
    bound.null_count = bound.null_count.saturating_add(nulls);
    bound.counted_rows = bound.counted_rows.saturating_add(valid_rows);
    Ok(())
}

/// Target producer sink pair shared by internal flush and fallback emitters.
///
/// `producer` is one [`T1Writer`] held across the whole walk, the same
/// held-to-bypass writer Direct drains use: while `T1` probes it pushes exactly
/// as [`T1::push_cancellable`], and once `T1` enters bypass every later record
/// is appended straight into its partition slot instead of re-entering the
/// generic push per code. Cancellation is polled by its general pushes and
/// cold-path flushes, on top of the walk's own interval checks.
struct EmitTarget<'a, 't, S: BlockSink> {
    plan: &'a FrontPlan,
    producer: T1Writer<'a, 't>,
    sink: &'a mut S,
    rec: &'a mut [u64; MAX_STACK_RECORD_WORDS],
}

/// Accumulates a multi-key window into the flattened product array, pushing any
/// row containing at least one `NULL` key directly into `producer`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, out-of-bounds code, unexpected
/// `NULL`, or `producer` push failure.
fn accumulate_multi_key(
    storage: &mut [u64],
    plan: &FrontPlan,
    bound: &mut BoundPart,
    window: &CodeWindow<'_>,
    producer: &mut T1<'_>,
    sink: &mut impl BlockSink,
) -> DataFusionResult<()> {
    check_cancel_opt(plan.cancel.as_ref())?;
    let mut rec = [0_u64; MAX_STACK_RECORD_WORDS];
    let mut target = EmitTarget {
        plan,
        producer: producer.writer(plan.cancel.as_ref()),
        sink,
        rec: &mut rec,
    };
    if let Some(sel) = window.selection {
        for (idx, &raw) in sel.iter().enumerate() {
            if idx & (CANCEL_POLL_INTERVAL - 1) == 0 && idx > 0 {
                check_cancel_opt(plan.cancel.as_ref())?;
            }
            accumulate_multi_row(storage, bound, window, raw as usize, &mut target)?;
        }
    } else {
        for (idx, row) in window.bounds.clone().enumerate() {
            if idx & (CANCEL_POLL_INTERVAL - 1) == 0 && idx > 0 {
                check_cancel_opt(plan.cancel.as_ref())?;
            }
            accumulate_multi_row(storage, bound, window, row, &mut target)?;
        }
    }
    Ok(())
}

/// Processes one multi-key row: counts non-null tuples in `storage` and pushes
/// rows with any `NULL` key directly into `producer`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on missing bound key, out-of-bounds code, index
/// overflow, unexpected `NULL`, or `producer` push failure.
fn accumulate_multi_row<S: BlockSink>(
    storage: &mut [u64],
    bound: &mut BoundPart,
    window: &CodeWindow<'_>,
    row: usize,
    target: &mut EmitTarget<'_, '_, S>,
) -> DataFusionResult<()> {
    let mut flat_idx = 0_usize;
    let mut codes = [0_u32; MAX_LIGHT_KEYS];
    let mut is_null = [false; MAX_LIGHT_KEYS];
    let mut any_null = false;
    for k in 0..bound.nkeys {
        let Some(bound_key) = bound.keys[k].as_ref() else {
            return Err(DataFusionError::Internal("missing bound key".to_owned()));
        };
        if let Some(code) = row_key_code(&window.keys[k], bound_key, row)? {
            codes[k] = code;
            flat_idx += (code as usize) * bound_key.stride;
        } else {
            is_null[k] = true;
            any_null = true;
        }
    }
    if !any_null {
        let idx_u32 = u32::try_from(flat_idx).map_err(|_| {
            DataFusionError::Internal("multi-key tuple index exceeds u32".to_owned())
        })?;
        bump_touched_code(storage, bound.cnt_words, &mut bound.touched_len, idx_u32);
        bound.counted_rows = bound.counted_rows.saturating_add(1);
        return Ok(());
    }
    if !target.plan.any_nullable {
        return Err(DataFusionError::Execution(
            "unexpected NULL in non-nullable multi-key FrontLight window".to_owned(),
        ));
    }
    emit_multi_null_row(bound, &codes, &is_null, target)
}

/// Emits one multi-key row containing at least one `NULL` key directly to `T1`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on missing bound key/fingerprint or `T1` push failure.
fn emit_multi_null_row<S: BlockSink>(
    bound: &BoundPart,
    codes: &[u32; MAX_LIGHT_KEYS],
    is_null: &[bool; MAX_LIGHT_KEYS],
    target: &mut EmitTarget<'_, '_, S>,
) -> DataFusionResult<()> {
    let plan = target.plan;
    let mut key_words = [0_u64; MAX_LIGHT_KEYS * 2 + 1];
    let mut null_bits = 0_u64;
    for k in 0..bound.nkeys {
        if is_null[k] {
            null_bits |= 1_u64 << k;
            continue;
        }
        let Some(bound_key) = bound.keys[k].as_ref() else {
            return Err(DataFusionError::Internal("missing bound key".to_owned()));
        };
        let fp = bound_key.fingerprints.get(codes[k]).ok_or_else(|| {
            DataFusionError::Execution(format!("missing fingerprint for dict code {}", codes[k]))
        })?;
        key_words[2 * k] = fp[0];
        key_words[2 * k + 1] = fp[1];
    }
    if plan.any_nullable {
        key_words[2 * bound.nkeys] = null_bits;
    }
    let rec_slice = &mut target.rec[..plan.desc.words];
    open_record_keys(&plan.desc, rec_slice, &key_words[..plan.desc.key_words]);
    write_count_slot(&plan.desc, rec_slice, plan.count_slot, 1);
    for k in 0..bound.nkeys {
        let kd = plan.keys[k];
        if is_null[k] {
            write_min_code_null(&plan.desc, rec_slice, kd.rep_slot);
            if let Some(nn_slot) = kd.nonnull_count_slot {
                write_count_slot(&plan.desc, rec_slice, nn_slot, 0);
            }
            set_record_null_seen(&plan.desc, rec_slice);
        } else {
            let rep = CodeRepresentative::new(bound.part_id, codes[k]);
            write_min_code_valid(&plan.desc, rec_slice, kd.rep_slot, rep);
            if let Some(nn_slot) = kd.nonnull_count_slot {
                write_count_slot(&plan.desc, rec_slice, nn_slot, 1);
            }
        }
    }
    target.producer.push(rec_slice, target.sink)
}

/// Flushes a 1-key bound part (4-way, dense, or sparse) plus any `null_count`.
///
/// A [`FrontPlan::is_compact_counted`] plan writes each counted code as one
/// `[fp_lo, fp_hi, count, rep]` record through a [`CompactCountWriter`], so no
/// temporary record is assembled and, once `T1` enters bypass, records land
/// in their partition slot as four constant stores. Every other plan opens a
/// full record per code through [`EmitTarget`].
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, unexpected `NULL`, missing
/// fingerprint, or `T1` push failure.
fn flush_single_key(
    storage: &mut [u64],
    plan: &FrontPlan,
    bound: &BoundPart,
    producer: &mut T1<'_>,
    sink: &mut impl BlockSink,
) -> DataFusionResult<()> {
    let Some(bound_key) = bound.keys[0].as_ref() else {
        return Ok(());
    };
    let (cancel, part_id) = (plan.cancel.as_ref(), bound.part_id);
    let identity = SingleCodeIdentity::new(bound_key);
    let mut null_count = bound.null_count;
    if plan.is_compact_counted() {
        let mut target = CompactCountTarget {
            writer: CompactCountWriter::open(producer),
            identity: &identity,
            sink: &mut *sink,
            cancel,
            part_id,
            null_count,
        };
        walk_single_counts(storage, plan, bound, &identity, &mut target)?;
        null_count = target.null_count;
    } else {
        let mut rec = [0_u64; MAX_STACK_RECORD_WORDS];
        let mut target = SingleEmitTarget {
            emit: EmitTarget {
                plan,
                producer: producer.writer(cancel),
                sink: &mut *sink,
                rec: &mut rec,
            },
            identity: &identity,
            part_id,
            null_count,
        };
        walk_single_counts(storage, plan, bound, &identity, &mut target)?;
        null_count = target.null_count;
    }
    if null_count == 0 {
        return Ok(());
    }
    if !plan.keys[0].nullable {
        return Err(DataFusionError::Execution(
            "unexpected NULL in non-nullable single-key FrontLight window".to_owned(),
        ));
    }
    let mut rec = [0_u64; MAX_STACK_RECORD_WORDS];
    let mut target = EmitTarget {
        plan,
        producer: producer.writer(cancel),
        sink,
        rec: &mut rec,
    };
    emit_single_null_record(null_count, &mut target)
}

/// Visits every counted code of a 1-key bound part as `emit.emit(code,
/// count)`, zeroing each visited counter, on the 4-way, dense, or sparse walk
/// the part and its touched density select; each walk shows `emit` the code
/// [`LIGHT_PF`] positions ahead through [`SingleCountTarget::ahead`].
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or code overflow, and
/// propagates the first `emit` error.
fn walk_single_counts(
    storage: &mut [u64],
    plan: &FrontPlan,
    bound: &BoundPart,
    identity: &SingleCodeIdentity<'_>,
    emit: &mut impl SingleCountTarget,
) -> DataFusionResult<()> {
    let cancel = plan.cancel.as_ref();
    if bound.four_way {
        flush_single_four_way(storage, identity, cancel, emit)
    } else if plan.cost.dense_on_flush(bound.touched_len, bound.product) {
        flush_single_dense(storage, identity, cancel, emit)
    } else {
        flush_single_sparse(storage, bound, identity, cancel, emit)
    }
}

/// Consumer of a single-key count walk.
trait SingleCountTarget {
    /// Prepares for `code`, which the walk visits [`LIGHT_PF`] positions
    /// later.
    fn ahead(&self, code: usize);

    /// Consumes `code`'s nonzero `count`.
    ///
    /// # Errors
    ///
    /// Returns the target's write error.
    fn emit(&mut self, code: u32, count: u64) -> DataFusionResult<()>;
}

/// Full-record single-key flush target: opens each valid code's record
/// through `emit`, folds null codes into `null_count`, and while `T1` is held
/// prefetches the home slot of the complete key image of each code
/// [`LIGHT_PF`] positions ahead.
struct SingleEmitTarget<'a, 't, 'i, S: BlockSink> {
    /// Record writer, scratch record, and plan.
    emit: EmitTarget<'a, 't, S>,
    /// Code identity resolver of the flushed part.
    identity: &'i SingleCodeIdentity<'i>,
    /// Part whose codes form each record's representative.
    part_id: u32,
    /// Rows of null codes, emitted as one `NULL` group after the walk.
    null_count: u64,
}

impl<S: BlockSink> SingleCountTarget for SingleEmitTarget<'_, '_, '_, S> {
    /// Prefetches `code`'s `T1` home through [`T1Writer::prefetch_home`],
    /// which builds the key image only while `T1` is held.
    #[inline]
    fn ahead(&self, code: usize) {
        let (plan, identity) = (self.emit.plan, self.identity);
        self.emit.producer.prefetch_home(|| {
            let mut image = [0_u64; 3];
            write_str_image(identity.fp(code)?, false, plan.keys[0].nullable, &mut image).ok()?;
            image.get(..plan.desc.key_words).map(KeyHash::of)
        });
    }

    /// Writes `code`'s full record, or folds `count` into `null_count` for a
    /// null dictionary entry.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on a missing fingerprint or as
    /// [`emit_single_valid_record`] does.
    #[inline]
    fn emit(&mut self, code: u32, count: u64) -> DataFusionResult<()> {
        let Some(fp) = self.identity.resolve(code)? else {
            self.null_count += count;
            return Ok(());
        };
        emit_single_valid_record(self.part_id, code, fp, count, &mut self.emit)
    }
}

/// Compact counted single-key flush target: writes each valid code as
/// `[fp_lo, fp_hi, count, rep]` through `writer`, folds null codes into
/// `null_count`, and while `T1` is held prefetches the home slot of each
/// code [`LIGHT_PF`] positions ahead, from the fingerprint the walk
/// prefetched [`LIGHT_FP_PF`] positions ahead.
struct CompactCountTarget<'w, 'a, 'i, S> {
    /// Held-to-bypass record writer.
    writer: CompactCountWriter<'w, 'a>,
    /// Code identity resolver of the flushed part.
    identity: &'i SingleCodeIdentity<'i>,
    /// Sink receiving flushed `T1` blocks.
    sink: &'i mut S,
    /// Token polled by held pushes and bypass pool flushes.
    cancel: Option<&'i CancellationToken>,
    /// Part whose codes form each record's representative.
    part_id: u32,
    /// Rows of null codes, emitted as one `NULL` group after the walk.
    null_count: u64,
}

impl<S: BlockSink> SingleCountTarget for CompactCountTarget<'_, '_, '_, S> {
    /// Prefetches `code`'s `T1` home through
    /// [`CompactCountWriter::prefetch_home`], which loads the fingerprint
    /// only while `T1` is held.
    #[inline]
    fn ahead(&self, code: usize) {
        self.writer.prefetch_home(|| self.identity.fp(code));
    }

    /// Writes `code`'s record, or folds `count` into `null_count` for a null
    /// dictionary entry.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on a missing fingerprint or as
    /// [`CompactCountWriter::push`] does.
    #[inline]
    fn emit(&mut self, code: u32, count: u64) -> DataFusionResult<()> {
        let Some(fp) = self.identity.resolve(code)? else {
            self.null_count += count;
            return Ok(());
        };
        let rep = CodeRepresentative::new(self.part_id, code).word();
        self.writer
            .push([fp[0], fp[1], count, rep], self.sink, self.cancel)
    }
}

/// Single-key code identity resolver hoisted once per flush: borrows the
/// bound part's contiguous fingerprint slice so each touched code resolves its
/// complete 128-bit identity by direct indexing instead of re-dispatching
/// through the dictionary backing per code.
struct SingleCodeIdentity<'b> {
    /// Bound key whose entry validity and `dict_len` the walk honors.
    key: &'b RetainedKeyDict,
    /// Fingerprints indexed by code; `None` when the backing computed none.
    fps: Option<&'b [[u64; 2]]>,
}

impl<'b> SingleCodeIdentity<'b> {
    /// Hoists `key`'s fingerprint slice for one flush.
    fn new(key: &'b RetainedKeyDict) -> Self {
        Self {
            key,
            fps: key.fingerprints.slice(),
        }
    }

    /// Returns `code`'s 128-bit fingerprint, or `None` when its dictionary
    /// entry is null so the caller folds its count into the `NULL` group.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when a valid `code` has no
    /// fingerprint.
    #[inline]
    fn resolve(&self, code: u32) -> DataFusionResult<Option<[u64; 2]>> {
        if !self.key.fingerprints.is_dict_entry_valid(code)
            || !self.key.dict_validity.is_valid(code)
        {
            return Ok(None);
        }
        match self.fps.and_then(|fps| fps.get(code as usize)) {
            Some(&fp) => Ok(Some(fp)),
            None => Err(DataFusionError::Execution(format!(
                "missing fingerprint for dict code {code}"
            ))),
        }
    }

    /// Returns `code`'s fingerprint from the hoisted slice without checking
    /// entry validity, for lookahead only.
    #[inline]
    fn fp(&self, code: usize) -> Option<[u64; 2]> {
        self.fps.and_then(|fps| fps.get(code)).copied()
    }

    /// Prefetches `code`'s fingerprint from the hoisted slice.
    #[inline]
    fn prefetch(&self, code: usize) {
        if let Some(fps) = self.fps {
            prefetch_slice_element(fps, code);
        }
    }
}

/// Visits 4-way single-key counts across `0..dict_len` as `emit(code, total)`
/// and zeroes all 4 lanes.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or code overflow, and
/// propagates the first `emit` error.
fn flush_single_four_way(
    storage: &mut [u64],
    identity: &SingleCodeIdentity<'_>,
    cancel: Option<&CancellationToken>,
    emit: &mut impl SingleCountTarget,
) -> DataFusionResult<()> {
    check_cancel_opt(cancel)?;
    let dict_len = identity.key.dict_len;
    let s1 = dict_len;
    let s2 = dict_len * 2;
    let s3 = dict_len * 3;
    for code in 0..dict_len {
        if code & (CANCEL_POLL_INTERVAL - 1) == 0 && code > 0 {
            check_cancel_opt(cancel)?;
        }
        let pf_cnt = code + LIGHT_PF;
        if pf_cnt < dict_len {
            prefetch_slice_element(storage, pf_cnt >> 1);
            prefetch_slice_element(storage, usize::midpoint(s1, pf_cnt));
            prefetch_slice_element(storage, usize::midpoint(s2, pf_cnt));
            prefetch_slice_element(storage, usize::midpoint(s3, pf_cnt));
            emit.ahead(pf_cnt);
        }
        identity.prefetch(code + LIGHT_FP_PF);
        let c0 = T1::read_u32(storage, 0, code);
        let c1 = T1::read_u32(storage, 0, s1 + code);
        let c2 = T1::read_u32(storage, 0, s2 + code);
        let c3 = T1::read_u32(storage, 0, s3 + code);
        let total = u64::from(c0) + u64::from(c1) + u64::from(c2) + u64::from(c3);
        if total == 0 {
            continue;
        }
        T1::write_u32(storage, 0, code, 0);
        T1::write_u32(storage, 0, s1 + code, 0);
        T1::write_u32(storage, 0, s2 + code, 0);
        T1::write_u32(storage, 0, s3 + code, 0);
        let code_u32 = u32::try_from(code)
            .map_err(|_| DataFusionError::Internal("code index exceeds u32".to_owned()))?;
        emit.emit(code_u32, total)?;
    }
    Ok(())
}

/// Visits dense 1-way single-key counts across `0..dict_len` as
/// `emit(code, count)` and zeroes each slot.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or code overflow, and
/// propagates the first `emit` error.
fn flush_single_dense(
    storage: &mut [u64],
    identity: &SingleCodeIdentity<'_>,
    cancel: Option<&CancellationToken>,
    emit: &mut impl SingleCountTarget,
) -> DataFusionResult<()> {
    check_cancel_opt(cancel)?;
    let dict_len = identity.key.dict_len;
    for code in 0..dict_len {
        if code & (CANCEL_POLL_INTERVAL - 1) == 0 && code > 0 {
            check_cancel_opt(cancel)?;
        }
        let pf_cnt = code + LIGHT_PF;
        if pf_cnt < dict_len {
            prefetch_slice_element(storage, pf_cnt / 2);
            emit.ahead(pf_cnt);
        }
        identity.prefetch(code + LIGHT_FP_PF);
        let cnt = T1::read_u32(storage, 0, code);
        if cnt == 0 {
            continue;
        }
        T1::write_u32(storage, 0, code, 0);
        let code_u32 = u32::try_from(code)
            .map_err(|_| DataFusionError::Internal("code index exceeds u32".to_owned()))?;
        emit.emit(code_u32, u64::from(cnt))?;
    }
    Ok(())
}

/// Visits sparse 1-way single-key counts across `touched[0..touched_len]` as
/// `emit(code, count)` and zeroes each visited slot.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation and propagates the first
/// `emit` error.
fn flush_single_sparse(
    storage: &mut [u64],
    bound: &BoundPart,
    identity: &SingleCodeIdentity<'_>,
    cancel: Option<&CancellationToken>,
    emit: &mut impl SingleCountTarget,
) -> DataFusionResult<()> {
    check_cancel_opt(cancel)?;
    let touched_base = bound.cnt_words;
    let touched_len = bound.touched_len;
    for i in 0..touched_len {
        if i & (CANCEL_POLL_INTERVAL - 1) == 0 && i > 0 {
            check_cancel_opt(cancel)?;
        }
        if i + LIGHT_PF < touched_len {
            let pf_code = T1::read_u32(storage, touched_base, i + LIGHT_PF) as usize;
            prefetch_slice_element(storage, pf_code / 2);
            emit.ahead(pf_code);
        }
        if i + LIGHT_FP_PF < touched_len {
            let pf_code = T1::read_u32(storage, touched_base, i + LIGHT_FP_PF);
            identity.prefetch(pf_code as usize);
        }
        let code_u32 = T1::read_u32(storage, touched_base, i);
        let code = code_u32 as usize;
        let cnt = T1::read_u32(storage, 0, code);
        if cnt == 0 {
            continue;
        }
        T1::write_u32(storage, 0, code, 0);
        emit.emit(code_u32, u64::from(cnt))?;
    }
    Ok(())
}

/// Prefetches each key's fingerprint slot for tuple `flat_idx` (`LIGHT_FP_PF` ahead).
#[inline]
fn prefetch_multi_key_fps(bound: &BoundPart, flat_idx: usize) {
    let mut rem = flat_idx;
    for k in 0..bound.nkeys {
        let Some(bound_key) = bound.keys[k].as_ref() else {
            return;
        };
        let code = rem / bound_key.stride;
        rem %= bound_key.stride;
        if let Ok(code_u32) = u32::try_from(code) {
            bound_key.fingerprints.prefetch(code_u32);
        }
    }
}

/// Flushes multi-key tuples via dense product walk or sparse touched walk,
/// zeroing all visited `cnt` slots and returning `true` when retention holds.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, missing fingerprint, or `T1`
/// push failure.
fn flush_multi_key(
    storage: &mut [u64],
    plan: &FrontPlan,
    bound: &BoundPart,
    producer: &mut T1<'_>,
    sink: &mut impl BlockSink,
) -> DataFusionResult<bool> {
    check_cancel_opt(plan.cancel.as_ref())?;
    let mut rec = [0_u64; MAX_STACK_RECORD_WORDS];
    let mut target = EmitTarget {
        plan,
        producer: producer.writer(plan.cancel.as_ref()),
        sink,
        rec: &mut rec,
    };
    if plan.cost.dense_on_flush(bound.touched_len, bound.product) {
        flush_multi_key_dense(storage, bound, &mut target)?;
    } else {
        flush_multi_key_sparse(storage, bound, &mut target)?;
    }
    Ok(
        LIGHT_TOUCHED_TENTHS.saturating_mul(bound.touched_len as u64)
            <= bound.counted_rows.saturating_mul(10),
    )
}

/// Flushes dense multi-key counts across `0..bound.product` with count, fp, and home lookahead.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, missing bound key/fingerprint,
/// or `T1` push failure.
fn flush_multi_key_dense<S: BlockSink>(
    storage: &mut [u64],
    bound: &BoundPart,
    target: &mut EmitTarget<'_, '_, S>,
) -> DataFusionResult<()> {
    let mut key_words = [0_u64; MAX_LIGHT_KEYS * 2 + 1];
    let product = bound.product;
    for flat_idx in 0..product {
        if flat_idx & (CANCEL_POLL_INTERVAL - 1) == 0 && flat_idx > 0 {
            check_cancel_opt(target.plan.cancel.as_ref())?;
        }
        if flat_idx + LIGHT_PF < product {
            let pf_idx = flat_idx + LIGHT_PF;
            prefetch_slice_element(storage, pf_idx / 2);
            prefetch_multi_home(bound, pf_idx, target);
        }
        if flat_idx + LIGHT_FP_PF < product {
            prefetch_multi_key_fps(bound, flat_idx + LIGHT_FP_PF);
        }
        let cnt = T1::read_u32(storage, 0, flat_idx);
        if cnt == 0 {
            continue;
        }
        T1::write_u32(storage, 0, flat_idx, 0);
        emit_multi_valid_tuple(bound, flat_idx, u64::from(cnt), &mut key_words, target)?;
    }
    Ok(())
}

/// Flushes sparse multi-key counts across `touched[..bound.touched_len]` with lookahead.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, missing bound key/fingerprint,
/// or `T1` push failure.
fn flush_multi_key_sparse<S: BlockSink>(
    storage: &mut [u64],
    bound: &BoundPart,
    target: &mut EmitTarget<'_, '_, S>,
) -> DataFusionResult<()> {
    let touched_base = bound.cnt_words;
    let touched_len = bound.touched_len;
    let mut key_words = [0_u64; MAX_LIGHT_KEYS * 2 + 1];
    for i in 0..touched_len {
        if i & (CANCEL_POLL_INTERVAL - 1) == 0 && i > 0 {
            check_cancel_opt(target.plan.cancel.as_ref())?;
        }
        if i + LIGHT_PF < touched_len {
            let pf_idx = T1::read_u32(storage, touched_base, i + LIGHT_PF) as usize;
            prefetch_slice_element(storage, pf_idx / 2);
            prefetch_multi_home(bound, pf_idx, target);
        }
        if i + LIGHT_FP_PF < touched_len {
            let pf_idx = T1::read_u32(storage, touched_base, i + LIGHT_FP_PF) as usize;
            prefetch_multi_key_fps(bound, pf_idx);
        }
        let flat_idx = T1::read_u32(storage, touched_base, i) as usize;
        let cnt = T1::read_u32(storage, 0, flat_idx);
        if cnt == 0 {
            continue;
        }
        T1::write_u32(storage, 0, flat_idx, 0);
        emit_multi_valid_tuple(bound, flat_idx, u64::from(cnt), &mut key_words, target)?;
    }
    Ok(())
}

/// Unpacks tuple `flat_idx` into per-key codes and writes its key image (each
/// key's fingerprint pair, then a zero validity word) into `key_words`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on a missing bound key or fingerprint, or a `u32` overflow.
fn multi_key_image(
    bound: &BoundPart,
    flat_idx: usize,
    key_words: &mut [u64; MAX_LIGHT_KEYS * 2 + 1],
) -> DataFusionResult<[u32; MAX_LIGHT_KEYS]> {
    let mut rem = flat_idx;
    let mut codes = [0_u32; MAX_LIGHT_KEYS];
    for k in 0..bound.nkeys {
        let Some(bound_key) = bound.keys[k].as_ref() else {
            return Err(DataFusionError::Internal("missing bound key".to_owned()));
        };
        let code = rem / bound_key.stride;
        rem %= bound_key.stride;
        let code_u32 = u32::try_from(code)
            .map_err(|_| DataFusionError::Internal("multi-key code exceeds u32".to_owned()))?;
        codes[k] = code_u32;
        let fp = bound_key.fingerprints.get(code_u32).ok_or_else(|| {
            DataFusionError::Execution(format!("missing fingerprint for dict code {code_u32}"))
        })?;
        key_words[2 * k] = fp[0];
        key_words[2 * k + 1] = fp[1];
    }
    key_words[2 * bound.nkeys] = 0;
    Ok(codes)
}

/// Prefetches tuple `idx`'s `T1` home via [`T1Writer::prefetch_home`], which
/// builds the key image only while `T1` is held: a bypassed walk does no key work.
#[inline]
fn prefetch_multi_home(bound: &BoundPart, idx: usize, target: &EmitTarget<'_, '_, impl BlockSink>) {
    target.producer.prefetch_home(|| {
        let mut image = [0_u64; MAX_LIGHT_KEYS * 2 + 1];
        multi_key_image(bound, idx, &mut image).ok()?;
        image.get(..target.plan.desc.key_words).map(KeyHash::of)
    });
}

/// Emits one non-null multi-key tuple unpacked from `flat_idx`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on missing bound key/fingerprint, code overflow,
/// or `T1` push failure.
fn emit_multi_valid_tuple<S: BlockSink>(
    bound: &BoundPart,
    flat_idx: usize,
    count: u64,
    key_words: &mut [u64; MAX_LIGHT_KEYS * 2 + 1],
    target: &mut EmitTarget<'_, '_, S>,
) -> DataFusionResult<()> {
    let plan = target.plan;
    let codes = multi_key_image(bound, flat_idx, key_words)?;
    let rec_slice = &mut target.rec[..plan.desc.words];
    open_record_keys(&plan.desc, rec_slice, &key_words[..plan.desc.key_words]);
    write_count_slot(&plan.desc, rec_slice, plan.count_slot, count);
    for (k, kd) in plan.keys.iter().enumerate() {
        let rep = CodeRepresentative::new(bound.part_id, codes[k]);
        write_min_code_valid(&plan.desc, rec_slice, kd.rep_slot, rep);
        if let Some(nn_slot) = kd.nonnull_count_slot {
            write_count_slot(&plan.desc, rec_slice, nn_slot, count);
        }
    }
    target.producer.push(rec_slice, target.sink)
}

/// Emits one non-null single-key record for `code` with resolved fingerprint
/// `fp` into `producer`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on key encoding failure or `T1` push failure.
fn emit_single_valid_record<S: BlockSink>(
    part_id: u32,
    code: u32,
    fp: [u64; 2],
    count: u64,
    target: &mut EmitTarget<'_, '_, S>,
) -> DataFusionResult<()> {
    let plan = target.plan;
    let mut key_words = [0_u64; 3];
    let kd = plan.keys[0];
    write_str_image(fp, false, kd.nullable, &mut key_words)?;
    let rec_slice = &mut target.rec[..plan.desc.words];
    open_record_keys(&plan.desc, rec_slice, &key_words[..plan.desc.key_words]);
    write_count_slot(&plan.desc, rec_slice, plan.count_slot, count);
    if let Some(nn_slot) = kd.nonnull_count_slot {
        write_count_slot(&plan.desc, rec_slice, nn_slot, count);
    }
    write_min_code_valid(
        &plan.desc,
        rec_slice,
        kd.rep_slot,
        CodeRepresentative::new(part_id, code),
    );
    target.producer.push(rec_slice, target.sink)
}

/// Emits the aggregated single-key `NULL` group record (`[0, 0, 1]`) with
/// [`MINCODE_NONE`] representative.
///
/// # Errors
///
/// Returns [`DataFusionError`] on key encoding failure or `T1` push failure.
fn emit_single_null_record<S: BlockSink>(
    null_count: u64,
    target: &mut EmitTarget<'_, '_, S>,
) -> DataFusionResult<()> {
    let plan = target.plan;
    let mut key_words = [0_u64; 3];
    let kd = plan.keys[0];
    write_str_image([0, 0], true, kd.nullable, &mut key_words)?;
    let rec_slice = &mut target.rec[..plan.desc.words];
    open_record_keys(&plan.desc, rec_slice, &key_words[..plan.desc.key_words]);
    write_count_slot(&plan.desc, rec_slice, plan.count_slot, null_count);
    if let Some(nn_slot) = kd.nonnull_count_slot {
        write_count_slot(&plan.desc, rec_slice, nn_slot, 0);
    }
    write_min_code_null(&plan.desc, rec_slice, kd.rep_slot);
    set_record_null_seen(&plan.desc, rec_slice);
    target.producer.push(rec_slice, target.sink)
}

/// Visits each maximal run of equal row-valid codes in `codes` as
/// `(code, rows)`, collapsing adjacent repeats in registers so a
/// [`SingleClaimRoute::Direct`] claim writes one weighted record per run
/// instead of one per row, while prefetching the `fps` entry of the code
/// [`LIGHT_FP_PF`] rows ahead. Row-invalid entries (`validity`, plus any codes
/// past a shorter mask) are counted, not visited, and do not split the run
/// around them. Codes are passed through unchecked; `f` owns range and
/// dictionary-entry validity checks.
///
/// Returns the number of row-invalid entries.
///
/// # Errors
///
/// Propagates the first error returned by `f`; runs before it were visited
/// exactly once and later runs not at all.
pub(crate) fn for_each_code_run(
    codes: &[u32],
    validity: TileValidity<'_>,
    fps: &[[u64; 2]],
    mut f: impl FnMut(u32, u64) -> DataFusionResult<()>,
) -> DataFusionResult<usize> {
    let (mut run, mut nulls) = ((0_u32, 0_u64), 0_usize);
    let mut step = |code: u32| -> DataFusionResult<()> {
        if run.1 > 0 && run.0 != code {
            f(run.0, run.1)?;
            run.1 = 0;
        }
        run = (code, run.1 + 1);
        Ok(())
    };
    let ahead = |row: usize| {
        if let Some(&code) = codes.get(row + LIGHT_FP_PF) {
            prefetch_slice_element(fps, code as usize);
        }
    };
    match validity {
        TileValidity::AllNull => return Ok(codes.len()),
        TileValidity::AllValid => {
            for (row, &code) in codes.iter().enumerate() {
                ahead(row);
                step(code)?;
            }
        }
        TileValidity::Mask(mask) => {
            let len = codes.len().min(mask.len());
            nulls = codes.len() - len;
            for (row, (&code, &valid)) in codes[..len].iter().zip(&mask[..len]).enumerate() {
                ahead(row);
                if valid {
                    step(code)?;
                } else {
                    nulls += 1;
                }
            }
        }
    }
    if run.1 > 0 {
        f(run.0, run.1)?;
    }
    Ok(nulls)
}

/// Increments a packed `u32` counter at `idx` inside `storage[base_word..]`.
#[inline]
fn inc_u32(storage: &mut [u64], base_word: usize, idx: usize) {
    let cur = T1::read_u32(storage, base_word, idx);
    T1::write_u32(storage, base_word, idx, cur.wrapping_add(1));
}

/// Increments `cnt[code]` and appends `code` to `touched` when transitioning `0 -> 1`.
#[inline]
fn bump_touched_code(storage: &mut [u64], touched_base: usize, touched_len: &mut usize, code: u32) {
    let idx = code as usize;
    let cur = T1::read_u32(storage, 0, idx);
    if cur == 0 {
        T1::write_u32(storage, touched_base, *touched_len, code);
        *touched_len += 1;
    }
    T1::write_u32(storage, 0, idx, cur.wrapping_add(1));
}

/// Writes a `Count` slot word and marks its validity bit when present.
#[inline]
fn write_count_slot(desc: &RecordDesc, rec: &mut [u64], slot_idx: usize, val: u64) {
    rec[desc.slots[slot_idx].offset] = val;
    set_record_valid(desc, rec, slot_idx);
}

/// Writes a valid [`CodeRepresentative`] into an optional `MinCode` slot.
#[inline]
fn write_min_code_valid(
    desc: &RecordDesc,
    rec: &mut [u64],
    slot_opt: Option<usize>,
    rep: CodeRepresentative,
) {
    if let Some(slot_idx) = slot_opt {
        rec[desc.slots[slot_idx].offset] = rep.word();
        set_record_valid(desc, rec, slot_idx);
    }
}

/// Writes [`MINCODE_NONE`] into an optional `MinCode` slot without marking it valid.
#[inline]
fn write_min_code_null(desc: &RecordDesc, rec: &mut [u64], slot_opt: Option<usize>) {
    if let Some(slot_idx) = slot_opt {
        rec[desc.slots[slot_idx].offset] = MINCODE_NONE;
    }
}

#[cfg(test)]
#[path = "front_light_tests.rs"]
mod tests;
