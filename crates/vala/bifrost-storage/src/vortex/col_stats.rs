//! Per-column streaming cardinality (NDV) and heavy-hitter skew (`top_q16`)
//! sketches computed during Bifrost Vortex file writes and persisted in the
//! required [`KEY_COL_STATS_DIR`] (`wyrd.col_stats_dir.v2`) directory alongside
//! independently addressable `wyrd.ndv.v1` dense HLL-10 register segments.
//!
//! Each supported primitive, temporal, boolean, string, binary, or dictionary
//! top-level column maintains:
//! - a deterministic uniform Algorithm L reservoir of up to `32,768` sampled
//!   64-bit value hashes (`0` reserved as NULL sentinel, `<= 256 KiB` per
//!   column), sorted once on [`ColumnSketch::summary`] to compute exact sample
//!   distinct count `d_s` and exact sample maximum frequency `max_run`,
//! - `ndv: u64` (exact `d_s` when `total_rows <= 32,768`; `non_null_rows` when
//!   `d_s == s` with zero sample collisions; otherwise occupancy-extrapolated
//!   from `(d_s, s, non_null_rows)`),
//! - `top_q16: u16` (`(max_run << 16) / total_samples`, clamped to `0..=65535`),
//! - exact `non_null_rows: u64` and `total_rows: u64` counters maintained in
//!   `O(1)` per batch for multi-file merge.
//!
//! All columns in a table share one row-level Algorithm L reservoir schedule
//! computed once per batch, keeping sampling strictly uniform and independent
//! of batch boundaries.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[cfg(test)]
use arrow::array::{
    Array, ArrowPrimitiveType, BinaryArray, BinaryViewArray, BooleanArray, DictionaryArray,
    FixedSizeBinaryArray, LargeBinaryArray, LargeStringArray, PrimitiveArray, StringArray,
    StringViewArray,
};
#[cfg(test)]
use arrow::datatypes::{
    ArrowDictionaryKeyType, Date32Type, Date64Type, Decimal128Type, DurationMicrosecondType,
    DurationMillisecondType, DurationNanosecondType, DurationSecondType, Float32Type, Float64Type,
    Int8Type, Int16Type, Int32Type, Int64Type, Time32MillisecondType, Time32SecondType,
    Time64MicrosecondType, Time64NanosecondType, TimestampMicrosecondType,
    TimestampMillisecondType, TimestampNanosecondType, TimestampSecondType, UInt8Type, UInt16Type,
    UInt32Type, UInt64Type,
};
use arrow::datatypes::{DataType, Schema};
#[cfg(test)]
use arrow::record_batch::RecordBatch;
use num_traits::ToPrimitive;
use serde::{Deserialize, Serialize};
use twox_hash::XxHash3_128;
use vortex::buffer::ByteBuffer;

use super::VortexFormatError;
use super::hll::{
    ColumnStatsDirEntry, FieldHllIdentity, HLL_ALGO_DENSE, HLL_HASH_XXH64_V1, HLL_PRECISION,
    encode_stats_dir_v2, hll_type_tag,
};
#[cfg(test)]
use super::hll::{canonical_f32_bytes, canonical_f64_bytes};
use crate::tables::fields::PARQUET_FIELD_ID;

/// Maximum uniform reservoir sample size per file (`32,768` rows, `<= 256 KiB`
/// per column), matching PostgreSQL `ANALYZE` target sample scale.
const RESERVOIR_CAP: usize = 32_768;

/// [`RESERVOIR_CAP`] as `u64`.
const RESERVOIR_CAP_U64: u64 = RESERVOIR_CAP as u64;

/// Deterministic seed for the SplitMix64 PRNG driving Algorithm L reservoir
/// sampling.
const RESERVOIR_PRNG_SEED: u64 = 0x517C_C1B7_2722_0A95;

/// Deterministic 64-bit SplitMix64 step advancing `state` and returning a
/// mixed 64-bit output.
#[inline]
const fn next_prng_u64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Deterministic SplitMix64 mixer over an integer index (for tests/helpers).
#[cfg(test)]
#[inline]
const fn splitmix64(mut x: u64) -> u64 {
    next_prng_u64(&mut x)
}

/// Returns a uniform `f64` strictly inside `(0.0, 1.0)`.
#[inline]
fn uniform_open_01(state: &mut u64) -> f64 {
    let bits = next_prng_u64(state) >> 12;
    ((bits as f64) + 0.5) / ((1_u64 << 52) as f64)
}

/// Computes the next Algorithm L geometric skip distance given `w in (0, 1)`.
#[inline]
fn next_algorithm_l_skip(w: f64, rng: &mut u64) -> u64 {
    let u = uniform_open_01(rng);
    let denom = (-w.min(1.0 - 1e-12)).ln_1p();
    let ratio = (u.ln() / denom).max(0.0);
    ratio.floor().to_u64().unwrap_or(u64::MAX)
}

/// Converts a 128-bit digest into a non-zero 64-bit value hash (`0` is reserved
/// for the NULL sentinel in reservoir slots).
#[inline]
fn to_nonzero_hash64(hash128: u128) -> u64 {
    u64::try_from(hash128 >> 64).unwrap_or(0).max(1)
}

/// Hashes a canonical byte slice into a non-zero 64-bit digest.
#[inline]
pub(super) fn hash_canonical_bytes(bytes: &[u8]) -> u64 {
    to_nonzero_hash64(XxHash3_128::oneshot(bytes))
}

/// Hashes a canonical byte slice into a non-zero 64-bit digest.
#[inline]
fn hash_bytes_nonzero(bytes: &[u8]) -> u64 {
    hash_canonical_bytes(bytes)
}

/// Compact per-column cardinality and heavy-hitter skew summary persisted in
/// [`KEY_COL_STATS`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColumnSketchSummary {
    /// Top-level column name in the sealed logical schema.
    pub name: String,
    /// Approximate distinct count of non-null values in this column.
    pub ndv: u64,
    /// Heaviest single non-null value's share of total rows in `Q0.16`
    /// fixed-point (`0..=65535`, clamped at `65535`).
    pub top_q16: u16,
    /// Exact count of non-null rows observed for this column.
    pub non_null_rows: u64,
    /// Total rows observed across all written batches.
    pub total_rows: u64,
}

/// Result of merging [`ColumnSketchSummary`] entries for one column across
/// multiple Vortex files in a scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedColumnSketch {
    /// Combined summary carrying point-estimate `ndv`, weighted `top_q16`,
    /// summed `non_null_rows`, and summed `total_rows`.
    pub summary: ColumnSketchSummary,
    /// Conservative lower bound on distinct count (`max_i ndv_i`).
    pub ndv_lower: u64,
    /// Conservative upper bound on distinct count
    /// (`min(sum_i ndv_i, total_non_null_rows)`).
    pub ndv_upper: u64,
}

/// Deterministic Algorithm L uniform reservoir state shared across columns in
/// [`TableColumnSketches`] (and owned per-column for standalone calls).
#[derive(Debug, Clone)]
struct ReservoirState {
    /// Total rows seen so far (`0`-based row cursor).
    total_rows: u64,
    /// SplitMix64 PRNG state.
    rng_state: u64,
    /// Algorithm L exponential threshold `w`.
    w: f64,
    /// Next global row index selected for reservoir replacement (`>= RESERVOIR_CAP`).
    next_pick: u64,
}

impl ReservoirState {
    /// Creates an initial reservoir state starting at row `0`.
    const fn new() -> Self {
        Self {
            total_rows: 0,
            rng_state: RESERVOIR_PRNG_SEED,
            w: 1.0,
            next_pick: u64::MAX,
        }
    }

    /// Initializes Algorithm L `w` and `next_pick` immediately upon filling
    /// slot `RESERVOIR_CAP - 1`.
    fn init_algorithm_l(&mut self) {
        let u = uniform_open_01(&mut self.rng_state);
        self.w = (u.ln() / (RESERVOIR_CAP as f64))
            .exp()
            .clamp(f64::MIN_POSITIVE, 1.0 - 1e-12);
        let skip = next_algorithm_l_skip(self.w, &mut self.rng_state);
        self.next_pick = RESERVOIR_CAP_U64.saturating_add(skip);
    }

    /// Advances Algorithm L after selecting the current `next_pick` and returns
    /// the uniform target reservoir slot in `0..RESERVOIR_CAP`.
    fn advance_and_pick_slot(&mut self) -> usize {
        let slot = usize::try_from(next_prng_u64(&mut self.rng_state) & (RESERVOIR_CAP_U64 - 1))
            .unwrap_or(0);
        let u = uniform_open_01(&mut self.rng_state);
        self.w = (self.w * (u.ln() / (RESERVOIR_CAP as f64)).exp())
            .clamp(f64::MIN_POSITIVE, 1.0 - 1e-12);
        let skip = next_algorithm_l_skip(self.w, &mut self.rng_state);
        self.next_pick = self.next_pick.saturating_add(skip).saturating_add(1);
        slot
    }
}

/// Streaming per-column bounded uniform reservoir (`<= 32,768` non-zero `u64`
/// hashes, `0` = NULL sentinel) for MCV skew (`top_q16`) and fast single-file
/// point NDV estimation.
#[derive(Debug, Clone)]
pub struct ColumnSketch {
    /// Top-level column name.
    name: String,
    /// Uniform reservoir of sampled 64-bit hashes (`0` for NULL rows) for
    /// heavy-hitter skew (`top_q16`).
    sample_hashes: Vec<u64>,
    /// Exact count of non-null values observed across all rows.
    non_null_rows: u64,
    /// Total rows observed across all batches (nulls included).
    total_rows: u64,
}

impl ColumnSketch {
    /// Creates an empty sketch for top-level column `name`.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            sample_hashes: Vec::new(),
            non_null_rows: 0,
            total_rows: 0,
        }
    }

    /// Records exact `total_rows` and `non_null_rows` for one batch before
    /// applying the shared reservoir schedule.
    pub(crate) fn record_batch_counts(&mut self, total_rows: u64, non_null_rows: u64) {
        self.total_rows = self.total_rows.saturating_add(total_rows);
        self.non_null_rows = self.non_null_rows.saturating_add(non_null_rows);
    }

    /// Appends one sample hash (`0` = NULL) during initial reservoir fill.
    #[inline]
    fn push_sample(&mut self, hash: u64) {
        self.sample_hashes.push(hash);
    }

    /// Applies one reservoir operation (`None` = append, `Some(slot)` = replace).
    #[inline]
    fn apply_sample(&mut self, slot: Option<usize>, hash: u64) {
        match slot {
            None => self.sample_hashes.push(hash),
            Some(idx) => {
                if let Some(entry) = self.sample_hashes.get_mut(idx) {
                    *entry = hash;
                }
            }
        }
    }

    /// Computes `(ndv, top_q16)` in one `sort_unstable` pass over non-null
    /// reservoir samples.
    fn compute_distribution(&self) -> (u64, u16) {
        if self.non_null_rows == 0 || self.sample_hashes.is_empty() {
            return (0, 0);
        }
        let total_samples = u64::try_from(self.sample_hashes.len()).unwrap_or(u64::MAX);
        let mut non_null: Vec<u64> = self
            .sample_hashes
            .iter()
            .copied()
            .filter(|&h| h != 0)
            .collect();
        let s = u64::try_from(non_null.len()).unwrap_or(u64::MAX);
        if s == 0 {
            return (1, 0);
        }
        non_null.sort_unstable();
        let mut d_s = 1_u64;
        let mut f1 = 0_u64;
        let mut ordered_pairs = 0_u64;
        let mut max_run = 1_u64;
        let mut cur_run = 1_u64;
        let mut prev = non_null[0];
        for &h in &non_null[1..] {
            if h == prev {
                cur_run += 1;
            } else {
                if cur_run == 1 {
                    f1 += 1;
                } else {
                    ordered_pairs =
                        ordered_pairs.saturating_add(cur_run.saturating_mul(cur_run - 1));
                }
                max_run = max_run.max(cur_run);
                d_s += 1;
                cur_run = 1;
                prev = h;
            }
        }
        if cur_run == 1 {
            f1 += 1;
        } else {
            ordered_pairs = ordered_pairs.saturating_add(cur_run.saturating_mul(cur_run - 1));
        }
        max_run = max_run.max(cur_run);

        let scaled = (u128::from(max_run) << 16) / u128::from(total_samples);
        let top_q16 = u16::try_from(scaled.min(u128::from(u16::MAX))).unwrap_or(u16::MAX);
        // Exact distinct count when every row fit in the reservoir; otherwise
        // extrapolate from the uniform reservoir spectrum.
        let ndv = if self.total_rows <= RESERVOIR_CAP_U64 || s >= self.non_null_rows {
            d_s.clamp(1, self.non_null_rows)
        } else if d_s == s {
            self.non_null_rows
        } else {
            let spectrum = SampleSpectrum {
                distinct: d_s,
                singletons: f1,
                ordered_pairs,
                max_run,
                sampled_non_null: s,
            };
            extrapolate_sampled_ndv(spectrum, self.non_null_rows).clamp(1, self.non_null_rows)
        };
        (ndv, top_q16)
    }

    /// Computes `top_q16`, the heaviest single non-null value's share of total
    /// sampled rows in `0..=65535` fixed-point `Q0.16`.
    #[must_use]
    pub fn top_q16(&self) -> u16 {
        self.compute_distribution().1
    }

    /// Materializes the serializable [`ColumnSketchSummary`] for this column.
    #[must_use]
    pub fn summary(&self) -> ColumnSketchSummary {
        let (ndv, top_q16) = self.compute_distribution();
        ColumnSketchSummary {
            name: self.name.clone(),
            ndv,
            top_q16,
            non_null_rows: self.non_null_rows,
            total_rows: self.total_rows,
        }
    }
}

/// One scheduled row-level reservoir operation inside a batch.
#[derive(Debug, Clone, Copy)]
struct SampleOp {
    /// Zero-based index of the sampled row within the current `RecordBatch`.
    row: usize,
    /// `None` to append during initial reservoir fill, or `Some(slot)` to
    /// overwrite `sample_hashes[slot]`.
    slot: Option<usize>,
}

/// Sample frequency summary extracted in one linear pass over sorted
/// non-null reservoir hashes.
#[derive(Debug, Clone, Copy)]
struct SampleSpectrum {
    /// Distinct hashes observed in the reservoir sample (`d_s`).
    distinct: u64,
    /// Number of distinct hashes appearing exactly once (`f1`).
    singletons: u64,
    /// Sum of `count * (count - 1)` across distinct hashes in the sample.
    ordered_pairs: u64,
    /// Maximum occurrence count among distinct hashes in the sample.
    max_run: u64,
    /// Total non-null rows in the reservoir sample (`s`).
    sampled_non_null: u64,
}

/// Solves finite-population Chao-Lee (`1992`) NDV estimation over `(d_s, f1,
/// ordered_pairs)` for a uniform sample of size `s` from `n` non-null rows.
fn chao_lee_finite_population(d_s: f64, f1: f64, ordered_pairs: f64, s: f64, n: f64) -> f64 {
    if d_s <= 0.0 || s <= 1.0 || n <= s {
        return d_s.max(0.0);
    }
    if d_s >= s {
        return n;
    }
    let c_hat = 1.0 - (1.0 - s / n) * (f1 / s);
    if c_hat <= 1e-9 {
        return n;
    }
    let d0 = d_s / c_hat;
    let p_coll = ((n - 1.0) / n) * (ordered_pairs / (s * (s - 1.0))) + (1.0 / n);
    let k = f1 / c_hat;
    let step_cap = if p_coll > 0.0 { 0.8 / p_coll } else { k };
    let slope = k.min(step_cap);
    let mut est = d0;
    for _ in 0..5 {
        let gamma2 = (est * p_coll - 1.0).max(0.0);
        est = (d0 + slope * gamma2).min(n);
    }
    est.clamp(d_s, n)
}

/// Extrapolates distinct count from `spectrum` up to the full `non_null_rows`
/// population, isolating any macroscopic heavy hitter (`>= 1%` of sample and
/// `>= 16` hits) before applying finite-population Chao-Lee estimation to the
/// tail.
fn extrapolate_sampled_ndv(spectrum: SampleSpectrum, non_null_rows: u64) -> u64 {
    let s_u64 = spectrum.sampled_non_null;
    let is_macro_heavy = spectrum.max_run >= 16
        && s_u64 > spectrum.max_run
        && spectrum.max_run.saturating_mul(100) >= s_u64
        && spectrum.distinct > 1;
    let est = if is_macro_heavy {
        let heavy_frac = (spectrum.max_run as f64 / s_u64 as f64).clamp(0.0, 1.0);
        let d_tail = spectrum.distinct.saturating_sub(1);
        let s_tail = s_u64.saturating_sub(spectrum.max_run);
        let n_tail = (non_null_rows as f64) * (1.0 - heavy_frac);
        let heavy_pairs = spectrum.max_run.saturating_mul(spectrum.max_run - 1);
        let pairs_tail = spectrum.ordered_pairs.saturating_sub(heavy_pairs);
        if d_tail >= s_tail && n_tail >= s_tail as f64 {
            1.0 + n_tail
        } else if s_tail >= 2 && n_tail > s_tail as f64 {
            1.0 + chao_lee_finite_population(
                d_tail as f64,
                spectrum.singletons as f64,
                pairs_tail as f64,
                s_tail as f64,
                n_tail,
            )
        } else {
            chao_lee_finite_population(
                spectrum.distinct as f64,
                spectrum.singletons as f64,
                spectrum.ordered_pairs as f64,
                s_u64 as f64,
                non_null_rows as f64,
            )
        }
    } else {
        chao_lee_finite_population(
            spectrum.distinct as f64,
            spectrum.singletons as f64,
            spectrum.ordered_pairs as f64,
            s_u64 as f64,
            non_null_rows as f64,
        )
    };
    est.round()
        .to_u64()
        .unwrap_or(non_null_rows)
        .clamp(spectrum.distinct, non_null_rows)
}

/// Test-only Arrow `RecordBatch` reference accumulator mirroring the exact
/// Algorithm L uniform reservoir schedule used by [`ColumnSketchFeeder`],
/// retained solely for bit-identity unit tests.
#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct TableColumnSketches {
    /// `(schema_column_index, sketch)` pairs in logical schema order.
    columns: Vec<(usize, ColumnSketch)>,
    /// Shared row-level Algorithm L uniform reservoir state.
    reservoir: ReservoirState,
    /// Reused per-batch reservoir operation list when crossing [`RESERVOIR_CAP`].
    sample_ops: Vec<SampleOp>,
}

#[cfg(test)]
impl TableColumnSketches {
    /// Initializes streaming sketches for every supported primitive, boolean,
    /// temporal, string, or binary column in `schema`.
    #[must_use]
    pub(crate) fn new(schema: &Schema) -> Self {
        let columns = schema
            .fields()
            .iter()
            .enumerate()
            .filter(|(_, field)| is_sketchable_data_type(field.data_type()))
            .map(|(idx, field)| (idx, ColumnSketch::new(field.name().as_str())))
            .collect();
        Self {
            columns,
            reservoir: ReservoirState::new(),
            sample_ops: Vec::new(),
        }
    }

    /// Populates `self.sample_ops` for a batch that starts or runs past
    /// [`RESERVOIR_CAP`] using Algorithm L, completely independent of batch
    /// boundaries.
    fn build_sample_ops(&mut self, batch_rows: usize) {
        self.sample_ops.clear();
        let batch_start = self.reservoir.total_rows;
        let batch_u64 = u64::try_from(batch_rows).unwrap_or(u64::MAX);
        let batch_end = batch_start.saturating_add(batch_u64);
        if batch_start < RESERVOIR_CAP_U64 {
            let fill_end = RESERVOIR_CAP_U64.min(batch_end);
            let fill_len = usize::try_from(fill_end - batch_start).unwrap_or(batch_rows);
            for row in 0..fill_len {
                self.sample_ops.push(SampleOp { row, slot: None });
            }
            if fill_end == RESERVOIR_CAP_U64 {
                self.reservoir.init_algorithm_l();
            }
        }
        while self.reservoir.next_pick < batch_end {
            let pick = self.reservoir.next_pick;
            let slot = self.reservoir.advance_and_pick_slot();
            if pick >= batch_start
                && let Ok(row) = usize::try_from(pick - batch_start)
                && row < batch_rows
            {
                self.sample_ops.push(SampleOp {
                    row,
                    slot: Some(slot),
                });
            }
        }
        self.reservoir.total_rows = batch_end;
    }

    /// Folds one Arrow [`RecordBatch`] into every tracked column sketch for
    /// standalone test reference parity.
    pub(crate) fn observe_batch(&mut self, batch: &RecordBatch) {
        let batch_rows = batch.num_rows();
        if batch_rows == 0 {
            return;
        }
        let rows_u64 = u64::try_from(batch_rows).unwrap_or(u64::MAX);
        let use_all = self.reservoir.total_rows.saturating_add(rows_u64) <= RESERVOIR_CAP_U64;
        if use_all {
            self.reservoir.total_rows = self.reservoir.total_rows.saturating_add(rows_u64);
            if self.reservoir.total_rows == RESERVOIR_CAP_U64 {
                self.reservoir.init_algorithm_l();
            }
        } else {
            self.build_sample_ops(batch_rows);
        }
        let plan = if use_all {
            SamplePlan::All
        } else {
            SamplePlan::Ops(&self.sample_ops)
        };
        for (col_idx, sketch) in &mut self.columns {
            let Some(array) = batch.columns().get(*col_idx) else {
                continue;
            };
            let nulls_u64 = u64::try_from(array.logical_null_count()).unwrap_or(rows_u64);
            let non_null_u64 = rows_u64.saturating_sub(nulls_u64);
            sketch.record_batch_counts(rows_u64, non_null_u64);
            observe_array_with_plan(sketch, array.as_ref(), plan);
        }
    }

    /// Produces the per-column [`ColumnSketchSummary`] vector in schema order.
    #[must_use]
    pub(crate) fn summaries(&self) -> Vec<ColumnSketchSummary> {
        self.columns
            .iter()
            .map(|(_, sketch)| sketch.summary())
            .collect()
    }
}

/// Shared collector receiving finalized per-column [`ColumnSketchSummary`]
/// values from parallel column layout streams (`WyrdAutoBloomStrategy` /
/// `WyrdNdvStrategy`) before `DeferredColStatsStrategy` writes `WCD2`.
pub(crate) type SharedColStatsCollector = Arc<Mutex<HashMap<String, ColumnSketchSummary>>>;

/// Returns the verified per-column [`FieldHllIdentity`] map for every
/// sketchable top-level column in `schema`.
#[must_use]
pub(crate) fn sketchable_ndv_identities(schema: &Schema) -> HashMap<String, FieldHllIdentity> {
    let mut out = HashMap::new();
    for field in schema.fields() {
        if !is_sketchable_data_type(field.data_type()) {
            continue;
        }
        let field_id = field
            .metadata()
            .get(PARQUET_FIELD_ID)
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(0);
        out.insert(
            field.name().clone(),
            FieldHllIdentity {
                algo: HLL_ALGO_DENSE,
                precision: HLL_PRECISION,
                hash_id: HLL_HASH_XXH64_V1,
                type_tag: hll_type_tag(field.data_type()),
                field_id,
            },
        );
    }
    out
}

/// Encodes `WCD2` (`KEY_COL_STATS_DIR`) in logical schema order from per-column
/// summaries collected during the single parallel Vortex encode pass.
///
/// # Errors
///
/// Returns [`VortexFormatError::Seal`] if encoding fails.
pub(crate) fn encode_collected_stats_dir(
    schema: &Schema,
    collected: &HashMap<String, ColumnSketchSummary>,
) -> Result<ByteBuffer, VortexFormatError> {
    let mut dir_entries = Vec::new();
    for field in schema.fields() {
        if !is_sketchable_data_type(field.data_type()) {
            continue;
        }
        let summary = collected
            .get(field.name())
            .cloned()
            .unwrap_or_else(|| ColumnSketch::new(field.name().as_str()).summary());
        let field_id = field
            .metadata()
            .get(PARQUET_FIELD_ID)
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(0);
        let identity = FieldHllIdentity {
            algo: HLL_ALGO_DENSE,
            precision: HLL_PRECISION,
            hash_id: HLL_HASH_XXH64_V1,
            type_tag: hll_type_tag(field.data_type()),
            field_id,
        };
        dir_entries.push(ColumnStatsDirEntry { summary, identity });
    }
    encode_stats_dir_v2(&dir_entries)
}

#[path = "col_stats_feeder.rs"]
mod feeder;
pub(crate) use feeder::{ColumnSketchFeeder, SampleSlot, hash_sketch_bytes};

/// Returns whether `dt` is a scalar or dictionary-encoded column supported by
/// [`ColumnSketch`].
fn is_sketchable_scalar_type(dt: &DataType) -> bool {
    matches!(
        dt,
        DataType::Boolean
            | DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Float32
            | DataType::Float64
            | DataType::Date32
            | DataType::Date64
            | DataType::Time32(_)
            | DataType::Time64(_)
            | DataType::Timestamp(_, _)
            | DataType::Duration(_)
            | DataType::Decimal128(_, _)
            | DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
            | DataType::FixedSizeBinary(_)
    )
}

/// Returns whether `dt` is a primitive, boolean, temporal, decimal, string,
/// binary, or integer-keyed dictionary column supported by [`ColumnSketch`].
fn is_sketchable_data_type(dt: &DataType) -> bool {
    match dt {
        DataType::Dictionary(key, val) => {
            matches!(
                key.as_ref(),
                DataType::Int8
                    | DataType::Int16
                    | DataType::Int32
                    | DataType::Int64
                    | DataType::UInt8
                    | DataType::UInt16
                    | DataType::UInt32
                    | DataType::UInt64
            ) && is_sketchable_scalar_type(val)
        }
        other => is_sketchable_scalar_type(other),
    }
}

/// Sampling plan for observing an Arrow column array in a batch.
#[cfg(test)]
#[derive(Clone, Copy)]
enum SamplePlan<'a> {
    /// Observe every row by appending to the reservoir.
    All,
    /// Apply precomputed Algorithm L reservoir operations.
    Ops(&'a [SampleOp]),
}

/// Canonical little-endian byte encoding for integer, date, time, timestamp,
/// duration, and decimal primitives.
#[cfg(test)]
trait CanonicalBytes {
    /// Returns the non-zero 64-bit digest of `self`'s canonical bytes.
    fn hash_value(self) -> u64;
}

#[cfg(test)]
macro_rules! impl_canonical_bytes {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl CanonicalBytes for $ty {
                fn hash_value(self) -> u64 {
                    hash_bytes_nonzero(&self.to_le_bytes())
                }
            }
        )+
    };
}

#[cfg(test)]
impl_canonical_bytes!(i8, i16, i32, i64, u8, u16, u32, u64, i128);

/// Canonicalizes `f32` (`-0.0` -> `+0.0`, all NaNs -> canonical NaN bits).
#[cfg(test)]
fn canonical_f32_bits(value: f32) -> [u8; 4] {
    canonical_f32_bytes(value)
}

/// Canonicalizes `f64` (`-0.0` -> `+0.0`, all NaNs -> canonical NaN bits).
#[cfg(test)]
fn canonical_f64_bits(value: f64) -> [u8; 8] {
    canonical_f64_bytes(value)
}

/// Applies the bounded Algorithm L reservoir plan to `array`, touching only
/// sampled rows once the reservoir is full (`SamplePlan::Ops`) so per-batch
/// write-thread overhead stays O(sample_ops) instead of O(rows * columns).
#[cfg(test)]
fn observe_with_plan(
    sketch: &mut ColumnSketch,
    array: &dyn Array,
    plan: SamplePlan<'_>,
    hash_at: impl Fn(usize) -> u64,
) {
    let has_nulls = array.null_count() > 0;
    let len = array.len();
    match plan {
        SamplePlan::All => {
            if !has_nulls {
                for idx in 0..len {
                    sketch.push_sample(hash_at(idx));
                }
                return;
            }
            for idx in 0..len {
                let h = if array.is_valid(idx) { hash_at(idx) } else { 0 };
                sketch.push_sample(h);
            }
        }
        SamplePlan::Ops(ops) => {
            if !has_nulls {
                for op in ops {
                    sketch.apply_sample(op.slot, hash_at(op.row));
                }
                return;
            }
            for op in ops {
                let h = if array.is_valid(op.row) {
                    hash_at(op.row)
                } else {
                    0
                };
                sketch.apply_sample(op.slot, h);
            }
        }
    }
}

/// Observes a primitive Arrow array whose native type implements [`CanonicalBytes`],
/// skipping redundant `XxHash3_128` work on consecutive identical values while
/// preserving bit-identical reservoir digests.
#[cfg(test)]
fn observe_primitive<T>(sketch: &mut ColumnSketch, array: &dyn Array, plan: SamplePlan<'_>)
where
    T: ArrowPrimitiveType,
    T::Native: CanonicalBytes + PartialEq,
{
    let Some(typed) = array.as_any().downcast_ref::<PrimitiveArray<T>>() else {
        return;
    };
    let values = typed.values();
    let has_nulls = array.null_count() > 0;
    let mut prev: Option<(T::Native, u64)> = None;
    let mut hash_at = |idx: usize| -> u64 {
        let v = values[idx];
        if let Some((pv, ph)) = prev
            && pv == v
        {
            return ph;
        }
        let h = v.hash_value();
        prev = Some((v, h));
        h
    };
    match plan {
        SamplePlan::All => {
            for idx in 0..array.len() {
                let h = if !has_nulls || array.is_valid(idx) {
                    hash_at(idx)
                } else {
                    0
                };
                sketch.push_sample(h);
            }
        }
        SamplePlan::Ops(ops) => {
            for op in ops {
                let h = if !has_nulls || array.is_valid(op.row) {
                    hash_at(op.row)
                } else {
                    0
                };
                sketch.apply_sample(op.slot, h);
            }
        }
    }
}

/// Observes an `f32` Arrow array.
#[cfg(test)]
fn observe_f32(sketch: &mut ColumnSketch, array: &dyn Array, plan: SamplePlan<'_>) {
    let Some(typed) = array.as_any().downcast_ref::<PrimitiveArray<Float32Type>>() else {
        return;
    };
    let values = typed.values();
    observe_with_plan(sketch, array, plan, |idx| {
        hash_bytes_nonzero(&canonical_f32_bits(values[idx]))
    });
}

/// Observes an `f64` Arrow array.
#[cfg(test)]
fn observe_f64(sketch: &mut ColumnSketch, array: &dyn Array, plan: SamplePlan<'_>) {
    let Some(typed) = array.as_any().downcast_ref::<PrimitiveArray<Float64Type>>() else {
        return;
    };
    let values = typed.values();
    observe_with_plan(sketch, array, plan, |idx| {
        hash_bytes_nonzero(&canonical_f64_bits(values[idx]))
    });
}

/// Observes a boolean Arrow array.
#[cfg(test)]
fn observe_boolean(sketch: &mut ColumnSketch, array: &dyn Array, plan: SamplePlan<'_>) {
    let Some(typed) = array.as_any().downcast_ref::<BooleanArray>() else {
        return;
    };
    let false_hash = hash_bytes_nonzero(&[0_u8]);
    let true_hash = hash_bytes_nonzero(&[1_u8]);
    observe_with_plan(sketch, array, plan, |idx| {
        if typed.value(idx) {
            true_hash
        } else {
            false_hash
        }
    });
}

/// Fast 7-bit set index for stack-resident 2-way exact-match byte hash caching
/// in [`observe_byte_accessor`].
#[cfg(test)]
#[inline]
fn byte_cache_set_index(bytes: &[u8]) -> usize {
    let len = bytes.len();
    let mut h = (len as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    if len >= 8 {
        let head = u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]);
        let tail = u64::from_le_bytes([
            bytes[len - 8],
            bytes[len - 7],
            bytes[len - 6],
            bytes[len - 5],
            bytes[len - 4],
            bytes[len - 3],
            bytes[len - 2],
            bytes[len - 1],
        ]);
        h ^= head.rotate_left(17) ^ tail;
    } else {
        for &b in bytes {
            h = h.rotate_left(7) ^ u64::from(b);
        }
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= h >> 27;
    usize::try_from(h & 127).unwrap_or(0)
}

/// Two-way set-associative slot for stack-resident exact-match byte hash caching.
#[cfg(test)]
type ByteHashCacheSet<'a> = [Option<(&'a [u8], u64)>; 2];

/// Observes a variable-width or fixed-width byte-slice Arrow array using a
/// zero-heap stack-resident 2-way exact-match hash cache (`128 × 2` entries)
/// plus consecutive-duplicate skipping while preserving bit-identical
/// `XxHash3_128` reservoir digests.
#[cfg(test)]
fn observe_byte_accessor<'a>(
    sketch: &mut ColumnSketch,
    array: &'a dyn Array,
    plan: SamplePlan<'_>,
    value_at: impl Fn(usize) -> &'a [u8],
) {
    let has_nulls = array.null_count() > 0;
    let mut cache: [ByteHashCacheSet<'a>; 128] = [[None; 2]; 128];
    let mut next_way = [0_u8; 128];
    let mut prev: Option<(&'a [u8], u64)> = None;
    let mut hash_at = |idx: usize| -> u64 {
        let bytes = value_at(idx);
        if let Some((pb, ph)) = prev
            && pb == bytes
        {
            return ph;
        }
        let set = byte_cache_set_index(bytes);
        let ways = &mut cache[set];
        if let Some((cb, ch)) = ways[0]
            && cb == bytes
        {
            prev = Some((bytes, ch));
            return ch;
        }
        if let Some((cb, ch)) = ways[1]
            && cb == bytes
        {
            prev = Some((bytes, ch));
            return ch;
        }
        let h = hash_bytes_nonzero(bytes);
        let way = usize::from(next_way[set] & 1);
        next_way[set] = next_way[set].wrapping_add(1);
        ways[way] = Some((bytes, h));
        prev = Some((bytes, h));
        h
    };
    match plan {
        SamplePlan::All => {
            for idx in 0..array.len() {
                let h = if !has_nulls || array.is_valid(idx) {
                    hash_at(idx)
                } else {
                    0
                };
                sketch.push_sample(h);
            }
        }
        SamplePlan::Ops(ops) => {
            for op in ops {
                let h = if !has_nulls || array.is_valid(op.row) {
                    hash_at(op.row)
                } else {
                    0
                };
                sketch.apply_sample(op.slot, h);
            }
        }
    }
}

/// Observes any string, binary, or fixed-size-binary Arrow array.
#[cfg(test)]
fn observe_bytes_array(sketch: &mut ColumnSketch, array: &dyn Array, plan: SamplePlan<'_>) {
    match array.data_type() {
        DataType::Utf8 => {
            if let Some(a) = array.as_any().downcast_ref::<StringArray>() {
                observe_byte_accessor(sketch, array, plan, |i| a.value(i).as_bytes());
            }
        }
        DataType::LargeUtf8 => {
            if let Some(a) = array.as_any().downcast_ref::<LargeStringArray>() {
                observe_byte_accessor(sketch, array, plan, |i| a.value(i).as_bytes());
            }
        }
        DataType::Utf8View => {
            if let Some(a) = array.as_any().downcast_ref::<StringViewArray>() {
                observe_byte_accessor(sketch, array, plan, |i| a.value(i).as_bytes());
            }
        }
        DataType::Binary => {
            if let Some(a) = array.as_any().downcast_ref::<BinaryArray>() {
                observe_byte_accessor(sketch, array, plan, |i| a.value(i));
            }
        }
        DataType::LargeBinary => {
            if let Some(a) = array.as_any().downcast_ref::<LargeBinaryArray>() {
                observe_byte_accessor(sketch, array, plan, |i| a.value(i));
            }
        }
        DataType::BinaryView => {
            if let Some(a) = array.as_any().downcast_ref::<BinaryViewArray>() {
                observe_byte_accessor(sketch, array, plan, |i| a.value(i));
            }
        }
        DataType::FixedSizeBinary(_) => {
            if let Some(a) = array.as_any().downcast_ref::<FixedSizeBinaryArray>() {
                observe_byte_accessor(sketch, array, plan, |i| a.value(i));
            }
        }
        _ => {}
    }
}

/// Hashes one primitive element at `idx`, returning `0` if invalid.
#[cfg(test)]
fn hash_primitive_at<T>(values: &dyn Array, idx: usize) -> u64
where
    T: ArrowPrimitiveType,
    T::Native: CanonicalBytes,
{
    let Some(typed) = values.as_any().downcast_ref::<PrimitiveArray<T>>() else {
        return 0;
    };
    if typed.is_valid(idx) {
        typed.value(idx).hash_value()
    } else {
        0
    }
}

/// Hashes one temporal/duration element at `idx`, returning `0` if invalid.
#[cfg(test)]
fn hash_temporal_at(values: &dyn Array, idx: usize) -> u64 {
    use arrow::datatypes::TimeUnit;
    match values.data_type() {
        DataType::Date32 => hash_primitive_at::<Date32Type>(values, idx),
        DataType::Date64 => hash_primitive_at::<Date64Type>(values, idx),
        DataType::Time32(TimeUnit::Second) => hash_primitive_at::<Time32SecondType>(values, idx),
        DataType::Time32(TimeUnit::Millisecond) => {
            hash_primitive_at::<Time32MillisecondType>(values, idx)
        }
        DataType::Time64(TimeUnit::Microsecond) => {
            hash_primitive_at::<Time64MicrosecondType>(values, idx)
        }
        DataType::Time64(TimeUnit::Nanosecond) => {
            hash_primitive_at::<Time64NanosecondType>(values, idx)
        }
        DataType::Timestamp(TimeUnit::Second, _) => {
            hash_primitive_at::<TimestampSecondType>(values, idx)
        }
        DataType::Timestamp(TimeUnit::Millisecond, _) => {
            hash_primitive_at::<TimestampMillisecondType>(values, idx)
        }
        DataType::Timestamp(TimeUnit::Microsecond, _) => {
            hash_primitive_at::<TimestampMicrosecondType>(values, idx)
        }
        DataType::Timestamp(TimeUnit::Nanosecond, _) => {
            hash_primitive_at::<TimestampNanosecondType>(values, idx)
        }
        DataType::Duration(TimeUnit::Second) => {
            hash_primitive_at::<DurationSecondType>(values, idx)
        }
        DataType::Duration(TimeUnit::Millisecond) => {
            hash_primitive_at::<DurationMillisecondType>(values, idx)
        }
        DataType::Duration(TimeUnit::Microsecond) => {
            hash_primitive_at::<DurationMicrosecondType>(values, idx)
        }
        DataType::Duration(TimeUnit::Nanosecond) => {
            hash_primitive_at::<DurationNanosecondType>(values, idx)
        }
        _ => 0,
    }
}

/// Hashes one string/binary element at `idx`, returning `0` if invalid.
#[cfg(test)]
fn hash_bytes_at(values: &dyn Array, idx: usize) -> u64 {
    if values.is_null(idx) {
        return 0;
    }
    let slice: Option<&[u8]> = match values.data_type() {
        DataType::Utf8 => values
            .as_any()
            .downcast_ref::<StringArray>()
            .map(|a| a.value(idx).as_bytes()),
        DataType::LargeUtf8 => values
            .as_any()
            .downcast_ref::<LargeStringArray>()
            .map(|a| a.value(idx).as_bytes()),
        DataType::Utf8View => values
            .as_any()
            .downcast_ref::<StringViewArray>()
            .map(|a| a.value(idx).as_bytes()),
        DataType::Binary => values
            .as_any()
            .downcast_ref::<BinaryArray>()
            .map(|a| a.value(idx)),
        DataType::LargeBinary => values
            .as_any()
            .downcast_ref::<LargeBinaryArray>()
            .map(|a| a.value(idx)),
        DataType::BinaryView => values
            .as_any()
            .downcast_ref::<BinaryViewArray>()
            .map(|a| a.value(idx)),
        DataType::FixedSizeBinary(_) => values
            .as_any()
            .downcast_ref::<FixedSizeBinaryArray>()
            .map(|a| a.value(idx)),
        _ => None,
    };
    slice.map_or(0, hash_bytes_nonzero)
}

/// Hashes one scalar dictionary value slot at `idx` on demand (`0` = NULL),
/// avoiding scanning the full dictionary values array under reservoir sampling.
#[cfg(test)]
fn hash_scalar_at(values: &dyn Array, idx: usize) -> u64 {
    if idx >= values.len() || values.is_null(idx) {
        return 0;
    }
    match values.data_type() {
        DataType::Boolean => values
            .as_any()
            .downcast_ref::<BooleanArray>()
            .map_or(0, |a| hash_bytes_nonzero(&[u8::from(a.value(idx))])),
        DataType::Int8 => hash_primitive_at::<Int8Type>(values, idx),
        DataType::Int16 => hash_primitive_at::<Int16Type>(values, idx),
        DataType::Int32 => hash_primitive_at::<Int32Type>(values, idx),
        DataType::Int64 => hash_primitive_at::<Int64Type>(values, idx),
        DataType::UInt8 => hash_primitive_at::<UInt8Type>(values, idx),
        DataType::UInt16 => hash_primitive_at::<UInt16Type>(values, idx),
        DataType::UInt32 => hash_primitive_at::<UInt32Type>(values, idx),
        DataType::UInt64 => hash_primitive_at::<UInt64Type>(values, idx),
        DataType::Decimal128(_, _) => hash_primitive_at::<Decimal128Type>(values, idx),
        DataType::Float32 => values
            .as_any()
            .downcast_ref::<PrimitiveArray<Float32Type>>()
            .map_or(0, |a| hash_bytes_nonzero(&canonical_f32_bits(a.value(idx)))),
        DataType::Float64 => values
            .as_any()
            .downcast_ref::<PrimitiveArray<Float64Type>>()
            .map_or(0, |a| hash_bytes_nonzero(&canonical_f64_bits(a.value(idx)))),
        DataType::Date32
        | DataType::Date64
        | DataType::Time32(_)
        | DataType::Time64(_)
        | DataType::Timestamp(_, _)
        | DataType::Duration(_) => hash_temporal_at(values, idx),
        _ => hash_bytes_at(values, idx),
    }
}

/// Maximum dictionary size cached in a heap `Vec<u64>` during reservoir
/// observation; larger dictionaries use a zero-heap 256-slot stack cache.
#[cfg(test)]
const MAX_DICT_HEAP_CACHE: usize = 4_096;

/// Observes a typed Arrow [`DictionaryArray<K>`], reusing each referenced
/// dictionary value's hash across the bounded `32,768`-row reservoir without
/// rehashing repeated codes or unboundedly allocating on sparse dictionaries.
#[cfg(test)]
fn observe_dict_typed<K: ArrowDictionaryKeyType>(
    sketch: &mut ColumnSketch,
    array: &dyn Array,
    plan: SamplePlan<'_>,
) where
    K::Native: ToPrimitive,
{
    let Some(dict) = array.as_any().downcast_ref::<DictionaryArray<K>>() else {
        return;
    };
    let keys = dict.keys();
    let has_nulls = keys.null_count() > 0;
    let raw_keys = keys.values();
    let values = dict.values();
    let dict_len = values.len();

    let mut heap_cache = if dict_len <= MAX_DICT_HEAP_CACHE {
        Some(vec![u64::MAX; dict_len])
    } else {
        None
    };
    let mut stack_cache: [(u32, u64); 256] = [(u32::MAX, 0); 256];
    let mut resolve_code = |key_idx: usize| -> u64 {
        if let Some(ref mut cached) = heap_cache {
            let Some(slot) = cached.get_mut(key_idx) else {
                return 0;
            };
            if *slot == u64::MAX {
                *slot = hash_scalar_at(values.as_ref(), key_idx);
            }
            return *slot;
        }
        if key_idx >= dict_len {
            return 0;
        }
        let code_u32 = u32::try_from(key_idx).unwrap_or(u32::MAX);
        let slot = (key_idx.wrapping_mul(0x9E37_79B9) >> 24) & 255;
        if code_u32 != u32::MAX && stack_cache[slot].0 == code_u32 {
            return stack_cache[slot].1;
        }
        let h = hash_scalar_at(values.as_ref(), key_idx);
        if code_u32 != u32::MAX {
            stack_cache[slot] = (code_u32, h);
        }
        h
    };

    match plan {
        SamplePlan::All => {
            for idx in 0..raw_keys.len() {
                let h = if has_nulls && !keys.is_valid(idx) {
                    0
                } else if let Some(key_idx) = raw_keys[idx].to_usize() {
                    resolve_code(key_idx)
                } else {
                    0
                };
                sketch.push_sample(h);
            }
        }
        SamplePlan::Ops(ops) => {
            for op in ops {
                let idx = op.row;
                let h = if has_nulls && !keys.is_valid(idx) {
                    0
                } else if let Some(key_idx) = raw_keys[idx].to_usize() {
                    resolve_code(key_idx)
                } else {
                    0
                };
                sketch.apply_sample(op.slot, h);
            }
        }
    }
}

/// Dispatches an Arrow dictionary array across key integer widths.
#[cfg(test)]
fn observe_dictionary(sketch: &mut ColumnSketch, array: &dyn Array, plan: SamplePlan<'_>) {
    let DataType::Dictionary(key_dt, _) = array.data_type() else {
        return;
    };
    match key_dt.as_ref() {
        DataType::Int8 => observe_dict_typed::<Int8Type>(sketch, array, plan),
        DataType::Int16 => observe_dict_typed::<Int16Type>(sketch, array, plan),
        DataType::Int32 => observe_dict_typed::<Int32Type>(sketch, array, plan),
        DataType::Int64 => observe_dict_typed::<Int64Type>(sketch, array, plan),
        DataType::UInt8 => observe_dict_typed::<UInt8Type>(sketch, array, plan),
        DataType::UInt16 => observe_dict_typed::<UInt16Type>(sketch, array, plan),
        DataType::UInt32 => observe_dict_typed::<UInt32Type>(sketch, array, plan),
        DataType::UInt64 => observe_dict_typed::<UInt64Type>(sketch, array, plan),
        _ => {}
    }
}

/// Observes one Arrow column array under `plan` without modifying
/// `sketch.non_null_rows`.
#[cfg(test)]
fn observe_array_with_plan(sketch: &mut ColumnSketch, array: &dyn Array, plan: SamplePlan<'_>) {
    match array.data_type() {
        DataType::Boolean => observe_boolean(sketch, array, plan),
        DataType::Int8 => observe_primitive::<Int8Type>(sketch, array, plan),
        DataType::Int16 => observe_primitive::<Int16Type>(sketch, array, plan),
        DataType::Int32 => observe_primitive::<Int32Type>(sketch, array, plan),
        DataType::Int64 => observe_primitive::<Int64Type>(sketch, array, plan),
        DataType::UInt8 => observe_primitive::<UInt8Type>(sketch, array, plan),
        DataType::UInt16 => observe_primitive::<UInt16Type>(sketch, array, plan),
        DataType::UInt32 => observe_primitive::<UInt32Type>(sketch, array, plan),
        DataType::UInt64 => observe_primitive::<UInt64Type>(sketch, array, plan),
        DataType::Float32 => observe_f32(sketch, array, plan),
        DataType::Float64 => observe_f64(sketch, array, plan),
        DataType::Date32 => observe_primitive::<Date32Type>(sketch, array, plan),
        DataType::Date64 => observe_primitive::<Date64Type>(sketch, array, plan),
        DataType::Time32(arrow::datatypes::TimeUnit::Second) => {
            observe_primitive::<Time32SecondType>(sketch, array, plan);
        }
        DataType::Time32(arrow::datatypes::TimeUnit::Millisecond) => {
            observe_primitive::<Time32MillisecondType>(sketch, array, plan);
        }
        DataType::Time64(arrow::datatypes::TimeUnit::Microsecond) => {
            observe_primitive::<Time64MicrosecondType>(sketch, array, plan);
        }
        DataType::Time64(arrow::datatypes::TimeUnit::Nanosecond) => {
            observe_primitive::<Time64NanosecondType>(sketch, array, plan);
        }
        DataType::Timestamp(arrow::datatypes::TimeUnit::Second, _) => {
            observe_primitive::<TimestampSecondType>(sketch, array, plan);
        }
        DataType::Timestamp(arrow::datatypes::TimeUnit::Millisecond, _) => {
            observe_primitive::<TimestampMillisecondType>(sketch, array, plan);
        }
        DataType::Timestamp(arrow::datatypes::TimeUnit::Microsecond, _) => {
            observe_primitive::<TimestampMicrosecondType>(sketch, array, plan);
        }
        DataType::Timestamp(arrow::datatypes::TimeUnit::Nanosecond, _) => {
            observe_primitive::<TimestampNanosecondType>(sketch, array, plan);
        }
        DataType::Duration(arrow::datatypes::TimeUnit::Second) => {
            observe_primitive::<DurationSecondType>(sketch, array, plan);
        }
        DataType::Duration(arrow::datatypes::TimeUnit::Millisecond) => {
            observe_primitive::<DurationMillisecondType>(sketch, array, plan);
        }
        DataType::Duration(arrow::datatypes::TimeUnit::Microsecond) => {
            observe_primitive::<DurationMicrosecondType>(sketch, array, plan);
        }
        DataType::Duration(arrow::datatypes::TimeUnit::Nanosecond) => {
            observe_primitive::<DurationNanosecondType>(sketch, array, plan);
        }
        DataType::Decimal128(_, _) => observe_primitive::<Decimal128Type>(sketch, array, plan),
        DataType::Utf8
        | DataType::LargeUtf8
        | DataType::Utf8View
        | DataType::Binary
        | DataType::LargeBinary
        | DataType::BinaryView
        | DataType::FixedSizeBinary(_) => observe_bytes_array(sketch, array, plan),
        DataType::Dictionary(_, _) => observe_dictionary(sketch, array, plan),
        _ => {}
    }
}

/// Merges per-file [`ColumnSketchSummary`] entries for a single column across
/// multiple Vortex files in a table scan.
///
/// Computes:
/// - `ndv_lower = max_i ndv_i` and `ndv_upper = min(sum_i ndv_i, total_non_null_rows)`,
/// - `ndv` interpolated between `ndv_lower` and `ndv_upper` by overall
///   uniqueness ratio `min(1.0, sum_i ndv_i / total_non_null_rows)`, so
///   low-cardinality dimensions stay near `max_i ndv_i` while high-cardinality
///   partitioned keys scale toward `sum_i ndv_i`, and
/// - `top_q16` as the row-weighted average of the per-file guaranteed
///   lower-bound `top_q16` values across files.
///
/// Returns `None` when `sketches` is empty.
#[must_use]
pub fn merge_column_sketches(sketches: &[ColumnSketchSummary]) -> Option<MergedColumnSketch> {
    let first = sketches.first()?;
    let mut total_rows = 0_u64;
    let mut non_null_rows = 0_u64;
    let mut ndv_lower = 0_u64;
    let mut ndv_sum = 0_u64;
    let mut weighted_top = 0_u128;

    for col in sketches {
        total_rows = total_rows.saturating_add(col.total_rows);
        non_null_rows = non_null_rows.saturating_add(col.non_null_rows);
        ndv_lower = ndv_lower.max(col.ndv);
        ndv_sum = ndv_sum.saturating_add(col.ndv);
        weighted_top = weighted_top
            .saturating_add(u128::from(col.top_q16).saturating_mul(u128::from(col.total_rows)));
    }

    let ndv_lower = ndv_lower.min(non_null_rows);
    let ndv_upper = ndv_sum.min(non_null_rows);
    let ndv = if non_null_rows == 0 {
        0
    } else if sketches.len() == 1 || ndv_lower >= ndv_upper {
        ndv_lower
    } else {
        let uniqueness = (ndv_sum as f64 / non_null_rows as f64).clamp(0.0, 1.0);
        let span = (ndv_upper - ndv_lower) as f64;
        let est = ndv_lower as f64 + uniqueness * span;
        est.round()
            .to_u64()
            .unwrap_or(ndv_upper)
            .clamp(ndv_lower, ndv_upper)
    };

    let top_q16 = if total_rows == 0 || non_null_rows == 0 {
        0
    } else {
        let avg = weighted_top / u128::from(total_rows);
        u16::try_from(avg.min(u128::from(u16::MAX))).unwrap_or(u16::MAX)
    };

    Some(MergedColumnSketch {
        summary: ColumnSketchSummary {
            name: first.name.clone(),
            ndv,
            top_q16,
            non_null_rows,
            total_rows,
        },
        ndv_lower,
        ndv_upper,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{ArrayRef, Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;

    use super::super::hll::{
        ColumnStatsDirEntry, FieldHllIdentity, HLL_ALGO_DENSE, HLL_HASH_XXH64_V1, HLL_PRECISION,
        decode_stats_dir_v2, encode_stats_dir_v2,
    };
    use super::{ColumnSketchSummary, TableColumnSketches, merge_column_sketches};

    fn dir_entry(summary: ColumnSketchSummary) -> ColumnStatsDirEntry {
        ColumnStatsDirEntry {
            summary,
            identity: FieldHllIdentity {
                algo: HLL_ALGO_DENSE,
                precision: HLL_PRECISION,
                hash_id: HLL_HASH_XXH64_V1,
                type_tag: 5,
                field_id: 1,
            },
        }
    }

    #[test]
    fn binary_codec_round_trips_and_rejects_corruption() {
        let entries = vec![
            dir_entry(ColumnSketchSummary {
                name: "id".to_owned(),
                ndv: 50_000,
                top_q16: 1,
                non_null_rows: 50_000,
                total_rows: 50_000,
            }),
            dir_entry(ColumnSketchSummary {
                name: "phrase".to_owned(),
                ndv: 3_001,
                top_q16: 55_705,
                non_null_rows: 19_000,
                total_rows: 20_000,
            }),
        ];
        let encoded = encode_stats_dir_v2(&entries).expect("encode");
        let decoded = decode_stats_dir_v2(encoded.as_slice()).expect("decode");
        assert_eq!(decoded, entries);
        assert!(decode_stats_dir_v2(b"").is_none());
        assert!(decode_stats_dir_v2(b"BAD1\x00\x00\x00\x00").is_none());
        let mut truncated = encoded.as_slice().to_vec();
        truncated.pop();
        assert!(decode_stats_dir_v2(&truncated).is_none());
        let mut trailing = encoded.as_slice().to_vec();
        trailing.push(0);
        assert!(decode_stats_dir_v2(&trailing).is_none());
    }

    #[test]
    fn multi_file_merge_preserves_skew_and_bounds_ndv() {
        let f1 = ColumnSketchSummary {
            name: "region".to_owned(),
            ndv: 50,
            top_q16: 55_705,
            non_null_rows: 100_000,
            total_rows: 100_000,
        };
        let f2 = ColumnSketchSummary {
            name: "region".to_owned(),
            ndv: 50,
            top_q16: 13_107, // 20%
            non_null_rows: 100_000,
            total_rows: 100_000,
        };
        let merged = merge_column_sketches(&[f1, f2]).expect("merged");
        assert_eq!(merged.ndv_lower, 50);
        assert_eq!(merged.ndv_upper, 100);
        assert_eq!(merged.summary.non_null_rows, 200_000);
        assert_eq!(merged.summary.total_rows, 200_000);
        assert_eq!(merged.summary.ndv, 50);
        assert_eq!(merged.summary.top_q16, 34_406);
    }

    #[test]
    fn table_sketches_observe_nulls_and_skip_non_primitive_columns() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, true),
            Field::new("tag", DataType::Utf8, true),
            Field::new(
                "nested",
                DataType::Struct(vec![Field::new("x", DataType::Int64, false)].into()),
                true,
            ),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![Some(1), None, Some(2), Some(1)])) as ArrayRef,
                Arc::new(StringArray::from(vec![Some(""), Some(""), None, Some("a")])) as ArrayRef,
                Arc::new(arrow::array::StructArray::new(
                    vec![Field::new("x", DataType::Int64, false)].into(),
                    vec![Arc::new(Int64Array::from(vec![1, 2, 3, 4])) as ArrayRef],
                    None,
                )) as ArrayRef,
            ],
        )
        .expect("batch");
        let mut sketches = TableColumnSketches::new(&schema);
        sketches.observe_batch(&batch);
        let summaries = sketches.summaries();
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].name, "id");
        assert_eq!(summaries[0].non_null_rows, 3);
        assert_eq!(summaries[0].total_rows, 4);
        assert_eq!(summaries[0].ndv, 2);
        assert_eq!(summaries[1].name, "tag");
        assert_eq!(summaries[1].non_null_rows, 3);
        assert_eq!(summaries[1].top_q16, 32_768);
    }

    #[test]
    fn dictionary_arrays_of_strings_floats_and_timestamps_sketch_accurately() {
        use arrow::array::{DictionaryArray, Float64Array, TimestampMicrosecondArray};
        use arrow::datatypes::TimeUnit;

        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "d_str",
                DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
                true,
            ),
            Field::new(
                "d_f64",
                DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Float64)),
                true,
            ),
            Field::new(
                "d_ts",
                DataType::Dictionary(
                    Box::new(DataType::Int8),
                    Box::new(DataType::Timestamp(TimeUnit::Microsecond, None)),
                ),
                true,
            ),
        ]));
        let d_str: DictionaryArray<arrow::datatypes::Int32Type> = DictionaryArray::new(
            arrow::array::Int32Array::from(vec![Some(0), Some(0), Some(1), None]),
            Arc::new(StringArray::from(vec!["", "rare"])),
        );
        let d_f64: DictionaryArray<arrow::datatypes::UInt16Type> = DictionaryArray::new(
            arrow::array::UInt16Array::from(vec![Some(0), Some(1), Some(2), Some(0)]),
            Arc::new(Float64Array::from(vec![0.0_f64, -0.0_f64, 3.5_f64])),
        );
        let d_ts: DictionaryArray<arrow::datatypes::Int8Type> = DictionaryArray::new(
            arrow::array::Int8Array::from(vec![Some(0), Some(0), Some(0), Some(1)]),
            Arc::new(TimestampMicrosecondArray::from(vec![100_i64, 200_i64])),
        );
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(d_str), Arc::new(d_f64), Arc::new(d_ts)],
        )
        .expect("batch");
        let mut sketches = TableColumnSketches::new(&schema);
        sketches.observe_batch(&batch);
        let out = sketches.summaries();
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].non_null_rows, 3);
        assert_eq!(out[0].ndv, 2);
        assert_eq!(out[0].top_q16, 32_768);
        assert_eq!(out[1].ndv, 2); // +0.0 and -0.0 canonicalize together
        assert_eq!(out[2].ndv, 2);
        assert_eq!(out[2].top_q16, 49_152);
    }

    #[test]
    fn all_null_and_empty_batches_and_invalid_wire_payloads() {
        let schema = Arc::new(Schema::new(vec![Field::new("x", DataType::Int64, true)]));
        let empty = RecordBatch::new_empty(Arc::clone(&schema));
        let all_null = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![None, None, None])) as ArrayRef],
        )
        .expect("null batch");
        let mut sketches = TableColumnSketches::new(&schema);
        sketches.observe_batch(&empty);
        assert_eq!(sketches.summaries()[0].total_rows, 0);
        assert_eq!(sketches.summaries()[0].ndv, 0);
        sketches.observe_batch(&all_null);
        assert_eq!(sketches.summaries()[0].total_rows, 3);
        assert_eq!(sketches.summaries()[0].non_null_rows, 0);
        assert_eq!(sketches.summaries()[0].ndv, 0);
        assert_eq!(sketches.summaries()[0].top_q16, 0);

        let bad_cases = [
            vec![ColumnSketchSummary {
                name: "x".into(),
                ndv: 0,
                top_q16: 0,
                non_null_rows: 5,
                total_rows: 4,
            }],
            vec![ColumnSketchSummary {
                name: "x".into(),
                ndv: 5,
                top_q16: 0,
                non_null_rows: 4,
                total_rows: 4,
            }],
            vec![ColumnSketchSummary {
                name: "x".into(),
                ndv: 0,
                top_q16: 1,
                non_null_rows: 0,
                total_rows: 4,
            }],
            vec![
                ColumnSketchSummary {
                    name: "dup".into(),
                    ndv: 1,
                    top_q16: 1,
                    non_null_rows: 1,
                    total_rows: 1,
                },
                ColumnSketchSummary {
                    name: "dup".into(),
                    ndv: 1,
                    top_q16: 1,
                    non_null_rows: 1,
                    total_rows: 1,
                },
            ],
        ];
        for case in bad_cases {
            let entries: Vec<ColumnStatsDirEntry> = case.into_iter().map(dir_entry).collect();
            let encoded = encode_stats_dir_v2(&entries).expect("encode");
            assert!(decode_stats_dir_v2(encoded.as_slice()).is_none());
        }
    }

    #[test]
    fn mixed_empty_file_preserves_ndv_while_mismatched_field_id_excludes() {
        use datafusion::common::stats::Precision as DfPrecision;
        use wyrd_spec::DataTenantId;

        let tenant = DataTenantId::new_v7();
        let field_with_id = |name: &str, dt: DataType, id: i32| {
            Field::new(name, dt, false).with_metadata(std::collections::HashMap::from([(
                crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
                id.to_string(),
            )]))
        };
        let schema1 = Arc::new(Schema::new(vec![field_with_id("id", DataType::Int64, 1)]));
        let schema2 = Arc::new(Schema::new(vec![field_with_id("id", DataType::Int64, 2)]));
        let non_empty = RecordBatch::try_new(
            Arc::clone(&schema1),
            vec![Arc::new(Int64Array::from_iter_values(0..100)) as ArrayRef],
        )
        .expect("batch");
        let empty = RecordBatch::new_empty(Arc::clone(&schema1));
        let f_main =
            crate::vortex::tests::open(crate::vortex::tests::write_sealed(&non_empty, &[], tenant));
        let f_empty =
            crate::vortex::tests::open(crate::vortex::tests::write_sealed(&empty, &[], tenant));
        let f_other_id =
            crate::vortex::tests::open(crate::vortex::tests::write_sealed(&non_empty, &[], tenant));
        let stats = crate::vortex::evidence::exact_vortex_statistics_from_files(
            &schema1,
            &[(&f_main, &schema1), (&f_empty, &schema1)],
        )
        .expect("stats");
        assert!(matches!(
            stats.column_statistics[0].distinct_count,
            DfPrecision::Inexact(n) if (95..=105).contains(&n)
        ));

        let batch2 = RecordBatch::try_new(
            Arc::clone(&schema2),
            vec![Arc::new(Int64Array::from_iter_values(0..50)) as ArrayRef],
        )
        .expect("batch2");
        let f_diff_id =
            crate::vortex::tests::open(crate::vortex::tests::write_sealed(&batch2, &[], tenant));
        let merged =
            crate::vortex::evidence::merged_column_distribution_stats(&[&f_other_id, &f_diff_id])
                .expect("merged map");
        assert!(!merged.contains_key("id"));
    }

    #[test]
    fn mismatched_total_rows_segment_is_rejected_and_failed_write_does_not_taint_stats() {
        use wyrd_spec::DataTenantId;

        let tenant = DataTenantId::new_v7();
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false).with_metadata(
                std::collections::HashMap::from([(
                    crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
                    "1".to_owned(),
                )]),
            ),
        ]));
        let good = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![1, 2])) as ArrayRef],
        )
        .expect("good");
        let bad_schema = Arc::new(Schema::new(vec![Field::new(
            "id",
            DataType::Interval(arrow::datatypes::IntervalUnit::YearMonth),
            false,
        )]));
        let bad = RecordBatch::try_new(
            bad_schema,
            vec![Arc::new(arrow::array::IntervalYearMonthArray::from(vec![1])) as ArrayRef],
        )
        .expect("bad");
        let mut writer = crate::vortex::BifrostVortexWriter::try_new(
            Vec::new(),
            &schema,
            crate::vortex::tests::FIXTURE_OBJECT,
            &[],
        )
        .expect("writer");
        writer.write(&good).expect("good writes");
        assert!(writer.write(&bad).is_err());
        let file = crate::vortex::tests::open(writer.finish(tenant, None).expect("finish").2);
        let summaries =
            crate::vortex::evidence::read_column_distribution_stats(&file).expect("valid stats");
        assert_eq!(summaries[0].total_rows, 2);

        let wrong_rows = encode_stats_dir_v2(&[dir_entry(ColumnSketchSummary {
            name: "id".to_owned(),
            ndv: 2,
            top_q16: 32_768,
            non_null_rows: 2,
            total_rows: 99,
        })])
        .expect("encode");
        let tampered_segs = crate::vortex::VortexSeal::new(
            &schema,
            crate::vortex::tests::FIXTURE_OBJECT.to_owned(),
            tenant,
            None,
            crate::vortex::VortexCompressionPreset::default(),
            wrong_rows,
        )
        .segments()
        .expect("segments");
        let tampered = crate::vortex::tests::open(crate::vortex::tests::write_with_segments(
            &good,
            tampered_segs,
        ));
        assert!(crate::vortex::evidence::read_column_distribution_stats(&tampered).is_none());
        assert!(crate::vortex::evidence::try_read_column_stats_dir(&tampered).is_err());
        assert!(crate::vortex::VortexSeal::read(&tampered, tenant).is_err());
    }

    #[test]
    fn reservoir_sampling_caps_samples_and_preserves_unique_ndv_and_skew() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("phrase", DataType::Utf8, false),
            Field::new("mid_ndv", DataType::Int64, false),
        ]));
        let mut sketches = TableColumnSketches::new(&schema);
        let chunk = 50_000_usize;
        for b in 0..5_usize {
            let base = b * chunk;
            let ids: ArrayRef = Arc::new(Int64Array::from_iter_values(
                (base..(base + chunk)).map(|i| i64::try_from(i).expect("i64")),
            ));
            let phrases: ArrayRef = Arc::new(StringArray::from_iter_values((0..chunk).map(|i| {
                if (i % 20) < 17 {
                    String::new()
                } else {
                    format!("p-{}", base + i)
                }
            })));
            let mid_ndv: ArrayRef = Arc::new(Int64Array::from_iter_values(
                (base..(base + chunk)).map(|g| i64::try_from(g % 100_000).expect("i64")),
            ));
            let batch =
                RecordBatch::try_new(Arc::clone(&schema), vec![ids, phrases, mid_ndv]).expect("rb");
            sketches.observe_batch(&batch);
        }

        assert_eq!(sketches.columns[0].1.sample_hashes.len(), 32_768);
        let out = sketches.summaries();
        assert_eq!(out[0].total_rows, 250_000);
        assert_eq!(out[0].non_null_rows, 250_000);
        assert_eq!(out[0].ndv, 250_000); // 100% unique WatchID-like -> exact, zero collapse
        assert!(out[0].top_q16 <= 16, "uniform top_q16={}", out[0].top_q16);
        assert!(
            (53_000..=58_000).contains(&out[1].top_q16),
            "85% skew top_q16={}",
            out[1].top_q16
        );
        assert!(
            (90_000..=110_000).contains(&out[2].ndv),
            "100k-distinct ndv={}",
            out[2].ndv
        );
    }

    #[test]
    fn reservoir_sampling_is_batch_boundary_independent_and_handles_dict_nulls() {
        use arrow::array::DictionaryArray;

        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new(
                "d",
                DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
                true,
            ),
        ]));
        let build_batch = |start: usize, len: usize| {
            let ids: ArrayRef = Arc::new(Int64Array::from_iter_values(
                (start..(start + len)).map(|i| i64::try_from(i).expect("i64")),
            ));
            let keys = arrow::array::Int32Array::from_iter_values(
                (start..(start + len)).map(|i| i32::from(!i.is_multiple_of(4))),
            );
            let vals = Arc::new(StringArray::from(vec![None, Some("ok")]));
            let d = Arc::new(DictionaryArray::new(keys, vals)) as ArrayRef;
            RecordBatch::try_new(Arc::clone(&schema), vec![ids, d]).expect("batch")
        };

        let mut single = TableColumnSketches::new(&schema);
        single.observe_batch(&build_batch(0, 80_000));

        let mut split = TableColumnSketches::new(&schema);
        split.observe_batch(&build_batch(0, 32_768));
        split.observe_batch(&build_batch(32_768, 17));
        split.observe_batch(&build_batch(32_785, 80_000 - 32_785));

        assert_eq!(single.summaries(), split.summaries());
        assert_eq!(single.summaries()[1].non_null_rows, 60_000);
        assert_eq!(single.summaries()[1].ndv, 1);
    }

    #[test]
    fn large_dictionary_under_reservoir_sampling_uses_on_demand_hashing() {
        use arrow::array::DictionaryArray;

        let schema = Arc::new(Schema::new(vec![Field::new(
            "d_big",
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
            false,
        )]));
        let vals: ArrayRef = Arc::new(StringArray::from_iter_values(
            (0..80_000).map(|i| format!("v-{i}")),
        ));
        let key_at = |i: u64| i32::try_from(super::splitmix64(i) % 80_000).expect("i32");
        let keys_a = arrow::array::Int32Array::from_iter_values((0..40_000_u64).map(key_at));
        let keys_b = arrow::array::Int32Array::from_iter_values((40_000..200_000_u64).map(key_at));
        let mut sketches = TableColumnSketches::new(&schema);
        sketches.observe_batch(
            &RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(DictionaryArray::new(keys_a, Arc::clone(&vals)))],
            )
            .expect("rb1"),
        );
        sketches.observe_batch(
            &RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(DictionaryArray::new(keys_b, vals))],
            )
            .expect("rb2"),
        );
        assert_eq!(sketches.columns[0].1.sample_hashes.len(), 32_768);
        let s = &sketches.summaries()[0];
        assert_eq!(s.total_rows, 200_000);
        assert_eq!(s.non_null_rows, 200_000);
        assert!(s.ndv >= 70_000 && s.ndv <= 90_000, "ndv={}", s.ndv);
    }

    /// Repeated nullable batches count every row, only the non-null ones as
    /// values, and the one repeated value as half of all rows.
    ///
    /// # Panics
    /// Panics when a count or the sampled skew differs.
    #[test]
    fn repeated_nullable_batches_count_total_and_non_null_rows() {
        let schema = Arc::new(Schema::new(vec![Field::new("n", DataType::Int64, true)]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![Some(1), None]))],
        )
        .expect("batch");
        let mut sketches = TableColumnSketches::new(&schema);
        sketches.observe_batch(&batch);
        sketches.observe_batch(&batch);
        let s = &sketches.summaries()[0];
        assert_eq!(s.total_rows, 4);
        assert_eq!(s.non_null_rows, 2);
        assert_eq!(s.ndv, 1);
        assert_eq!(s.top_q16, 32_768);
    }

    fn build_cached_equivalence_batch(
        schema: &Arc<Schema>,
        urls: &[String],
        big_dict_vals: &Arc<dyn arrow::array::Array>,
        offset: usize,
        len: usize,
    ) -> RecordBatch {
        use arrow::array::DictionaryArray;

        let ids: Vec<Option<i64>> = (0..len)
            .map(|i| {
                let g = offset + i;
                if g.is_multiple_of(19) {
                    None
                } else if g.is_multiple_of(3) {
                    Some(42)
                } else {
                    Some(i64::try_from((g / 4) % 500).expect("i64"))
                }
            })
            .collect();
        let str_vals: Vec<Option<&str>> = (0..len)
            .map(|i| {
                let g = offset + i;
                if g.is_multiple_of(23) {
                    None
                } else if g.is_multiple_of(4) {
                    Some(urls[0].as_str())
                } else {
                    Some(urls[(g * 13 + 5) % urls.len()].as_str())
                }
            })
            .collect();
        let dict_keys: Vec<Option<i32>> = (0..len)
            .map(|i| {
                let g = offset + i;
                if g.is_multiple_of(29) {
                    None
                } else {
                    Some(i32::try_from(((g * 7) % 12) * 600).expect("i32"))
                }
            })
            .collect();
        let dict = DictionaryArray::new(
            arrow::array::Int32Array::from(dict_keys),
            Arc::clone(big_dict_vals),
        );
        RecordBatch::try_new(
            Arc::clone(schema),
            vec![
                Arc::new(Int64Array::from(ids)),
                Arc::new(StringArray::from(str_vals)),
                Arc::new(dict),
            ],
        )
        .expect("batch")
    }

    /// P1.2a witness: fused column observation with primitive duplicate-skipping,
    /// stack-resident 2-way byte hash caching, and bounded sparse dictionary
    /// caching produces bit-identical `ndv`, `top_q16`, `non_null_rows`, and
    /// `total_rows` to naive row-by-row `XxHash3_128` reservoir hashing.
    #[test]
    fn cached_fused_sketches_match_uncached_reference_for_ndv_and_top_q16() {
        use super::{ColumnSketch, hash_bytes_nonzero};
        use arrow::array::{Array, DictionaryArray};
        use arrow::datatypes::Int32Type;

        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, true),
            Field::new("url", DataType::Utf8, true),
            Field::new(
                "sparse_dict",
                DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
                true,
            ),
        ]));
        let urls: Vec<String> = (0..64)
            .map(|i| format!("https://example.invalid/hits/page-{i:03}/index.html"))
            .collect();
        let big_dict_vals: Arc<dyn Array> = Arc::new(StringArray::from_iter_values(
            (0..8_192).map(|i| format!("dict-entry-{i:05}")),
        ));

        let batches = [
            build_cached_equivalence_batch(&schema, &urls, &big_dict_vals, 0, 20_000),
            build_cached_equivalence_batch(&schema, &urls, &big_dict_vals, 20_000, 25_000),
        ];
        let mut multi = TableColumnSketches::new(&schema);
        for rb in &batches {
            multi.observe_batch(rb);
        }
        assert_eq!(multi.summaries()[0].total_rows, 45_000);
        assert_eq!(multi.columns[0].1.sample_hashes.len(), super::RESERVOIR_CAP);

        let single = build_cached_equivalence_batch(&schema, &urls, &big_dict_vals, 0, 20_000);
        let mut actual = TableColumnSketches::new(&schema);
        actual.observe_batch(&single);

        let id_arr = single
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("id");
        let url_arr = single
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("url");
        let dict_arr = single
            .column(2)
            .as_any()
            .downcast_ref::<DictionaryArray<Int32Type>>()
            .expect("dict");
        let dict_str = dict_arr
            .values()
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("dict str");

        let mut ref_id = ColumnSketch::new("id".to_owned());
        let mut ref_url = ColumnSketch::new("url".to_owned());
        let mut ref_dict = ColumnSketch::new("sparse_dict".to_owned());
        ref_id.record_batch_counts(20_000, 20_000 - id_arr.logical_null_count() as u64);
        ref_url.record_batch_counts(20_000, 20_000 - url_arr.logical_null_count() as u64);
        ref_dict.record_batch_counts(20_000, 20_000 - dict_arr.logical_null_count() as u64);
        for idx in 0..20_000 {
            ref_id.push_sample(if id_arr.is_valid(idx) {
                hash_bytes_nonzero(&id_arr.value(idx).to_le_bytes())
            } else {
                0
            });
            ref_url.push_sample(if url_arr.is_valid(idx) {
                hash_bytes_nonzero(url_arr.value(idx).as_bytes())
            } else {
                0
            });
            ref_dict.push_sample(if dict_arr.keys().is_valid(idx) {
                let k = usize::try_from(dict_arr.keys().value(idx)).expect("usize");
                hash_bytes_nonzero(dict_str.value(k).as_bytes())
            } else {
                0
            });
        }
        assert_eq!(
            actual.summaries(),
            vec![ref_id.summary(), ref_url.summary(), ref_dict.summary()],
            "cached/deduped observation must produce bit-identical ndv and top_q16"
        );
    }
}
