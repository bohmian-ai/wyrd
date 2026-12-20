//! Admission and code-ordered draining of the CountWalk worker's [`LocalCodeCounter`].
//!
//! Counter admission is separate from derived-entry admission: a dictionary within
//! [`PERCODE_CODE_DOMAIN`] always gets a dense indexed counter, and a larger one up to
//! [`COUNTWALK_DENSE_MAX_CODES`] gets one whenever the pool keeps half its limit free,
//! so every tile sharing the dictionary accumulates into one drain instead
//! of sparse maps flushed every [`COUNTWALK_SPARSE_FLUSH_CODES`] live codes. A dense
//! counter is a bare per-code count array with no touched list: its drain walks the code
//! domain sequentially, so adjacent codes sharing a derived image fold into one run.

use std::sync::Arc;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;

use super::{COUNTWALK_SPARSE_FLUSH_CODES, DictIdentity, FusedReservation, LocalCodeCounter, hash_map_cap_bytes, try_grow_within_half_pool};
use crate::engine::countwalk::PERCODE_CODE_DOMAIN;

/// Largest dictionary (`2,097,152` codes, `16 MiB` of counts) that may be admitted a
/// dense counter past [`PERCODE_CODE_DOMAIN`].
pub(super) const COUNTWALK_DENSE_MAX_CODES: usize = 2 << 20;

/// Cursor state for streaming live `(code, count)` entries out of
/// [`LocalCodeCounter`] in bounded [`COUNTWALK_SPARSE_FLUSH_CODES`] chunks.
pub(super) enum LocalCodeDrainKind {
    /// Sequential walk of `dense_counts[idx..limit]`.
    DenseSeq {
        /// Next code to inspect.
        idx: usize,
        /// Exclusive end of the walked code range.
        limit: usize,
    },
    /// Single-chunk drain of the sparse map in map order: the worker flushes before a
    /// tile could push it past [`COUNTWALK_SPARSE_FLUSH_CODES`] live codes, so the
    /// whole map drains into the prebounded `out` buffer.
    SparseMap,
}

/// Pre-admits and reserves the reusable [`COUNTWALK_SPARSE_FLUSH_CODES`] live-code
/// buffer through `derived_res` before allocating, preserving `miss_buf_bytes`.
///
/// # Errors
/// Returns [`DataFusionError::ResourcesExhausted`] when `derived_res` or the allocator refuses.
pub(super) fn ensure_live_scratch_reserved(
    live_scratch: &mut Vec<(u32, u64)>,
    counter: &LocalCodeCounter,
    miss_buf_bytes: usize,
    derived_res: &mut FusedReservation,
) -> DataFusionResult<()> {
    if live_scratch.capacity() >= COUNTWALK_SPARSE_FLUSH_CODES {
        return Ok(());
    }
    let counter_bytes = counter.counter_backing_bytes().saturating_add(miss_buf_bytes);
    let cap_bytes = COUNTWALK_SPARSE_FLUSH_CODES.saturating_mul(size_of::<(u32, u64)>());
    derived_res.try_grow_to(counter_bytes.saturating_add(cap_bytes))?;
    live_scratch.clear();
    live_scratch
        .try_reserve_exact(COUNTWALK_SPARSE_FLUSH_CODES)
        .map_err(|e| DataFusionError::ResourcesExhausted(format!("live code scratch alloc failed: {e}")))?;
    let actual = counter_bytes.saturating_add(live_scratch.capacity().saturating_mul(size_of::<(u32, u64)>()));
    derived_res.sync_exact(actual)
}

impl LocalCodeCounter {
    /// Returns the currently reserved counter backing bytes (`dense_counts` and `sparse_counts`).
    pub(super) fn counter_backing_bytes(&self) -> usize {
        self.dense_counts
            .capacity()
            .saturating_mul(size_of::<u64>())
            .saturating_add(hash_map_cap_bytes(&self.sparse_counts))
    }

    /// Prepares the counter for `(id_key, dict_len)` when the active dictionary changes,
    /// charging `dense_counts` and `sparse_counts` while preserving any
    /// existing `live_bytes` reservation. A dictionary past [`PERCODE_CODE_DOMAIN`] and
    /// within [`COUNTWALK_DENSE_MAX_CODES`] is offered an optional dense counter under
    /// `pool`'s half-limit bound, whatever its row count; refusal keeps sparse.
    ///
    /// # Errors
    /// Returns [`DataFusionError::ResourcesExhausted`] when the mandatory dense or the
    /// minimum sparse counter cannot be admitted.
    pub(super) fn reset_for_dict_with_live(
        &mut self,
        (id_key, dict_len): (DictIdentity, usize),
        live_bytes: usize,
        pool: &Arc<dyn MemoryPool>,
        derived_res: &mut FusedReservation,
    ) -> DataFusionResult<()> {
        (self.id_key, self.dict_len) = (id_key, dict_len);
        self.is_dense = dict_len <= PERCODE_CODE_DOMAIN;
        if self.is_dense {
            return self.reserve_dense(dict_len, live_bytes, derived_res);
        }
        if dict_len <= COUNTWALK_DENSE_MAX_CODES
            && self.try_reserve_large_dense(dict_len, live_bytes, pool, derived_res)
        {
            self.is_dense = true;
            return Ok(());
        }
        if self.sparse_counts.capacity() == 0 {
            self.reserve_sparse_codes(COUNTWALK_SPARSE_FLUSH_CODES, live_bytes, derived_res)?;
        }
        Ok(())
    }

    /// Returns the peak bytes [`Self::reserve_dense`] holds while growing
    /// `dense_counts` to cover `dict_len`, beside the current sparse map and
    /// `live_bytes`: a reallocation briefly keeps its old and new buffers alive,
    /// so the peak is their overlap, not the final representation.
    fn dense_peak_bytes(&self, dict_len: usize, live_bytes: usize) -> usize {
        let old = self.dense_counts.capacity().saturating_mul(size_of::<u64>());
        let new = if self.dense_counts.capacity() >= dict_len { 0 } else { dict_len.saturating_mul(size_of::<u64>()) };
        old.saturating_add(new).saturating_add(hash_map_cap_bytes(&self.sparse_counts)).saturating_add(live_bytes)
    }

    /// Grows `dense_counts` to cover `dict_len`, admitting the peak first.
    ///
    /// # Errors
    /// Returns [`DataFusionError::ResourcesExhausted`] when `derived_res` or the allocator refuses.
    fn reserve_dense(&mut self, dict_len: usize, live_bytes: usize, derived_res: &mut FusedReservation) -> DataFusionResult<()> {
        if self.dense_counts.len() >= dict_len {
            return Ok(());
        }
        derived_res.try_grow_to(self.dense_peak_bytes(dict_len, live_bytes))?;
        if self.dense_counts.len() < dict_len {
            self.dense_counts
                .try_reserve_exact(dict_len - self.dense_counts.len())
                .map_err(|e| DataFusionError::ResourcesExhausted(format!("dense code counter alloc failed: {e}")))?;
            self.dense_counts.resize(dict_len, 0);
        }
        derived_res.sync_exact(self.counter_backing_bytes().saturating_add(live_bytes))
    }

    /// Admits an optional dense counter for `dict_len > PERCODE_CODE_DOMAIN` only while
    /// half of `pool`'s finite limit stays free; `false` (charge restored to the retained
    /// buffers) on refusal, so the caller keeps the sparse counter.
    fn try_reserve_large_dense(&mut self, dict_len: usize, live_bytes: usize, pool: &Arc<dyn MemoryPool>, res: &mut FusedReservation) -> bool {
        if self.dense_counts.len() >= dict_len {
            return true;
        }
        if try_grow_within_half_pool(res, pool, self.dense_peak_bytes(dict_len, live_bytes))
            && self.reserve_dense(dict_len, live_bytes, res).is_ok()
        {
            return true;
        }
        let _ = res.sync_exact(self.counter_backing_bytes().saturating_add(live_bytes));
        false
    }

    /// Reserves `sparse_counts` for `target_codes` live entries under `derived_res`,
    /// admitting the rehash peak (the retained table plus its replacement, each
    /// sized with hashbrown's 16 trailing control bytes) before allocating.
    ///
    /// # Errors
    /// Returns [`DataFusionError::ResourcesExhausted`] when `derived_res` or the allocator refuses.
    fn reserve_sparse_codes(&mut self, target_codes: usize, live_bytes: usize, derived_res: &mut FusedReservation) -> DataFusionResult<()> {
        let peak = self.counter_backing_bytes().saturating_add(
            crate::resources::hashmap_bytes::hashmap_backing_bytes::<u32, u64>(target_codes.max(self.sparse_counts.capacity())),
        );
        derived_res.try_grow_to(peak.saturating_add(live_bytes))?;
        self.sparse_counts
            .try_reserve(target_codes.saturating_sub(self.sparse_counts.len()))
            .map_err(|e| DataFusionError::ResourcesExhausted(format!("sparse code counter alloc failed: {e}")))?;
        derived_res.sync_exact(self.counter_backing_bytes().saturating_add(live_bytes))
    }

    /// Initializes a bounded streaming drain cursor over live entries. A dense counter
    /// walks its code domain sequentially, in ascending code order across all chunks, so
    /// adjacent codes sharing a derived image fold into one run; a sparse map drains in
    /// map order.
    pub(super) fn begin_drain(&self) -> LocalCodeDrainKind {
        if self.is_dense {
            LocalCodeDrainKind::DenseSeq { idx: 0, limit: self.dict_len.min(self.dense_counts.len()) }
        } else {
            LocalCodeDrainKind::SparseMap
        }
    }

    /// Fills `out` with up to [`COUNTWALK_SPARSE_FLUSH_CODES`] live `(code, count)`
    /// pairs and clears their counter slots, returning `Ok(false)` when exhausted. A
    /// dense chunk is in ascending code order, each pair above every pair a previous
    /// chunk of the same cursor returned, and the walk stops at the last live code. A
    /// sparse map drains in one chunk, in map order: the CountWalk worker flushes
    /// before a tile could push it past [`COUNTWALK_SPARSE_FLUSH_CODES`].
    ///
    /// `cursor` must come from [`Self::begin_drain`] on this counter, with no
    /// counting or backing change (dictionary reset, promotion, growth) between
    /// chunks: its indices address the `dense_counts` buffer that existed when it
    /// began.
    ///
    /// # Errors
    /// Returns [`DataFusionError::Internal`] when a dense index exceeds `u32`.
    ///
    /// # Panics
    /// Panics if a dense cursor indexes past `dense_counts` because the backing
    /// changed after [`Self::begin_drain`].
    pub(super) fn next_live_chunk(&mut self, cursor: &mut LocalCodeDrainKind, out: &mut Vec<(u32, u64)>) -> DataFusionResult<bool> {
        out.clear();
        match cursor {
            LocalCodeDrainKind::DenseSeq { idx, limit } => {
                while *idx < *limit && self.dense_live > 0 {
                    let code = *idx;
                    *idx += 1;
                    let cnt = std::mem::take(&mut self.dense_counts[code]);
                    if cnt == 0 {
                        continue;
                    }
                    self.dense_live -= 1;
                    let code_u32 = u32::try_from(code).map_err(|_| DataFusionError::Internal("code index exceeds u32".to_owned()))?;
                    out.push((code_u32, cnt));
                    if out.len() == COUNTWALK_SPARSE_FLUSH_CODES {
                        return Ok(true);
                    }
                }
                Ok(!out.is_empty())
            }
            LocalCodeDrainKind::SparseMap => {
                out.extend(self.sparse_counts.drain().filter(|&(_, cnt)| cnt > 0));
                Ok(!out.is_empty())
            }
        }
    }

    /// Drains all accumulated `(code, count)` pairs into `out` in drain order (see
    /// [`Self::next_live_chunk`]) and resets counts while retaining allocated backing
    /// buffers.
    #[cfg(test)]
    pub(super) fn drain_into(&mut self, out: &mut Vec<(u32, u64)>) {
        out.clear();
        let mut cursor = self.begin_drain();
        let mut chunk = Vec::new();
        while self.next_live_chunk(&mut cursor, &mut chunk).unwrap_or(false) {
            out.extend_from_slice(&chunk);
        }
    }
}

/// Counter admission, drain-order, and worker-level CountWalk tests over Q28-shaped
/// `GROUP BY host(referer)` inputs, each checked against an exact in-test reference.
#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use arrow::array::{Array as _, Float64Array, Int64Array, RecordBatch, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use datafusion::logical_expr::ColumnarValue;
    use datafusion::physical_expr::PhysicalExpr;
    use tokio_util::sync::CancellationToken;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::encodings::fastlanes::TileValidity;

    use super::super::{
        AggregateOutputMode, CountWalkMergeShared, CountWalkScanShared, CountWalkWorkerState, DictGroupAggKind,
        DictGroupSubstrateMetrics, DictHavingCountFloor, EngineCountWalkLayout, FusedDictGroupSpec, SharedFileScanPool,
        run_countwalk_merge_worker,
    };
    use super::{COUNTWALK_DENSE_MAX_CODES, COUNTWALK_SPARSE_FLUSH_CODES, FusedReservation, LocalCodeCounter, PERCODE_CODE_DOMAIN};
    use crate::storage::dictionary::derive::DerivedLengthMetric;
    use crate::fused::dictionary::countwalk::LengthMetric;
    use crate::vortex_scan::derived_dict::one_build_bytes;
    use crate::storage::dictionary::cache::derived_dict_tests::{hold_build, is_published, refused};
    use crate::vortex_scan::prepared_lanes::TILE_ROWS;
    use crate::storage::dictionary::cache::{CachedFrontCodedFingerprintsEntry, DerivedDictSpec, FrontCodedFingerprintsStore};
    use crate::vortex_scan::{VortexAttemptContext, varbinview_from_front_coded_fingerprints_emptiness_for_test};
    use crate::resources::{OracleMetadataResources, OracleResources};

    /// Reference group row: `(avg length, count, MIN(source))`.
    type GroupRow = (Option<f64>, i64, Option<String>);

    /// Builds Q28-shaped worker inputs: `GROUP BY host(referer)` with `AVG(length)` under
    /// `metric`, `COUNT(*)`, unsorted `MIN(referer)`, and an optional `HAVING` floor.
    ///
    /// # Panics
    /// Panics when the fixed in-memory URL or the CountWalk layout fails to build.
    fn q28_shared(pool: &Arc<dyn MemoryPool>, metric: LengthMetric, floor: Option<u64>) -> Arc<CountWalkScanShared> {
        let referer: Arc<dyn PhysicalExpr> = Arc::new(datafusion::physical_expr::expressions::Column::new("referer", 0));
        countwalk_shared(pool, (metric, floor), Some(referer), true)
    }

    /// Builds worker inputs grouping `referer` by `key_expr` (the column itself when
    /// `None`), natively host-prefixed when `native_host`, with the Q28 aggregates.
    ///
    /// # Panics
    /// Panics when the fixed in-memory URL or the CountWalk layout fails to build.
    fn countwalk_shared(
        pool: &Arc<dyn MemoryPool>,
        (metric, floor): (LengthMetric, Option<u64>),
        key_expr: Option<Arc<dyn PhysicalExpr>>,
        native_host: bool,
    ) -> Arc<CountWalkScanShared> {
        use datafusion_datasource::file_scan_config::FileScanConfigBuilder;
        let source_field = Arc::new(Field::new("referer", DataType::Utf8, true));
        let table = Arc::new(Schema::new(vec![Arc::clone(&source_field)]));
        let out = [("k", DataType::Utf8), ("l", DataType::Float64), ("c", DataType::Int64), ("mn", DataType::Utf8)];
        let output_schema = Arc::new(Schema::new(out.map(|(n, t)| Field::new(n, t, true)).to_vec()));
        let session = vortex::session::VortexSession::empty();
        let source = Arc::new(vortex_datafusion::VortexSource::new(datafusion_datasource::TableSchema::from(table), session));
        let url = datafusion::execution::object_store::ObjectStoreUrl::parse("memory://cw/").expect("url");
        let spec = Arc::new(FusedDictGroupSpec {
            file_scan_config: FileScanConfigBuilder::new(url, Arc::clone(&source) as Arc<_>).build(),
            vortex_source: source, source_scan_col: 0, source_field,
            key_expr, key_output_type: DataType::Utf8,
            aggs: vec![
                DictGroupAggKind::AvgLengthSameCol { metric },
                DictGroupAggKind::CountStar,
                DictGroupAggKind::MinSameCol { data_type: DataType::Utf8 },
            ],
            output_schema, output_mode: AggregateOutputMode::Single, has_filter: false,
        });
        let having = floor.map(|min_count| DictHavingCountFloor { count_agg_idx: 1, min_count });
        let mut lay = EngineCountWalkLayout::try_new(&spec, having, CancellationToken::new()).expect("lay");
        if native_host {
            lay.native_prefix_pattern = Some(crate::storage::dictionary::derive::PrefixDelimPattern { strip_www: true });
        }
        let cw_words = crate::engine::countwalk::countwalk_storage_words(lay.desc.words).expect("cw");
        let count = datafusion::physical_plan::metrics::Count::new;
        Arc::new(CountWalkScanShared {
            scheduler: Arc::new(crate::vortex_engine::morsel::MorselScheduler::new(&spec.file_scan_config, 1)),
            scan_pool: Arc::new(SharedFileScanPool::empty()), parallel_row_range: false, spec, layout: Arc::new(lay),
            object_store: Arc::new(object_store::memory::InMemory::new()), cancel: None, work_diag: None,
            substrate: DictGroupSubstrateMetrics { files_opened: count(), scans_built: count(), segments_scanned: count(), bytes_read: count(), input_rows: count() },
            pool: Arc::clone(pool), next_part_id: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            worker_count: 1, t1_words: 4_096, cw_words, worker_barrier: None, active_workers: None,
        })
    }

    /// Finishes `w` and merges its records into `key -> (avg, count, min)` rows, also
    /// returning the source-NULL row count the worker keeps outside its stores.
    ///
    /// # Panics
    /// Panics when finishing, merging, or downcasting the merged output columns fails,
    /// or when the merge emits any group key twice.
    fn merge_rows(w: CountWalkWorkerState<'_>, shared: &CountWalkScanShared, pool: &Arc<dyn MemoryPool>) -> (BTreeMap<Option<String>, GroupRow>, u64) {
        let (mut t1, cw, mut store, local_parts, nulls) = (w.t1, w.cw, w.store, w.local_parts, w.null_group.count_star);
        cw.finish(&mut t1, &mut store).expect("cw finish");
        t1.finish(&mut store).expect("t1 finish");
        let mut parts_by_id: Vec<_> = (0..local_parts.iter().map(|(id, _)| *id as usize + 1).max().unwrap_or(0)).map(|_| None).collect();
        for (id, src) in local_parts {
            parts_by_id[id as usize] = Some(src);
        }
        let merge = Arc::new(CountWalkMergeShared {
            stores: vec![store], parts_by_id, layout: Arc::clone(&shared.layout), spec: Arc::clone(&shared.spec),
            top_k: None, global_floor: None, next_part: std::sync::atomic::AtomicUsize::new(0), cancel: CancellationToken::new(),
            cancel_flag: crate::engine::topk::CancelFlag::new(CancellationToken::new()), pool: Arc::clone(pool), work_diag: None,
        });
        let out = run_countwalk_merge_worker(0, Arc::clone(&merge)).expect("merge");
        let mut rows = BTreeMap::new();
        for b in &out.batches {
            let text = |i: usize| arrow::compute::cast(b.column(i), &DataType::Utf8).expect("utf8");
            let (k, mn) = (text(0), text(3));
            let (k, mn) = (k.as_any().downcast_ref::<StringArray>().expect("k"), mn.as_any().downcast_ref::<StringArray>().expect("mn"));
            let l = b.column(1).as_any().downcast_ref::<Float64Array>().expect("l");
            let c = b.column(2).as_any().downcast_ref::<Int64Array>().expect("c");
            for i in 0..b.num_rows() {
                let opt = |a: &StringArray| a.is_valid(i).then(|| a.value(i).to_owned());
                let key = opt(k);
                let prior = rows.insert(key.clone(), (l.is_valid(i).then(|| l.value(i)), c.value(i), opt(mn)));
                assert!(prior.is_none(), "group {key:?} emitted twice");
            }
        }
        (rows, nulls)
    }

    /// Unsorted Referer-like dictionary of `n` entries tagged `salt`: URLs over 61 hosts
    /// (some `www.`), plus empty, non-URL (regexp non-match), multibyte UTF-8, and NULL entries.
    fn referer_dict(n: usize, salt: &str) -> Vec<Option<String>> {
        (0..n)
            .map(|i| match i % 50 {
                7 => None,
                11 => Some(String::new()),
                13 => Some(format!("plain-{salt}{}", i % 5)),
                17 => Some(format!("https://ü{}.ex/é{i}", i % 3)),
                r => {
                    let (scheme, www) = (if r % 2 == 0 { "https" } else { "http" }, if r % 3 == 0 { "www." } else { "" });
                    Some(format!("{scheme}://{www}h{salt}{}.ex/p/{}", (i * 31) % 61, n - i))
                }
            })
            .collect()
    }

    /// Group key of the Q28 regexp `^https?://(?:www\.)?([^/]+)/.*$` with `\1`; non-matches keep the value.
    fn host_key(s: &str) -> &str {
        let Some(rest) = s.strip_prefix("https://").or_else(|| s.strip_prefix("http://")) else {
            return s;
        };
        let rest = rest.strip_prefix("www.").unwrap_or(rest);
        rest.find('/').filter(|&i| i > 0).map_or(s, |i| &rest[..i])
    }

    /// Exact host-keyed reference over `(dict, codes)` spans; see [`reference_by`].
    ///
    /// # Panics
    /// Panics when a code indexes past its dictionary or a group count exceeds `i64`.
    fn reference(spans: &[(&[Option<String>], &[u32])], floor: u64) -> (BTreeMap<Option<String>, GroupRow>, u64) {
        reference_by(spans, floor, host_key)
    }

    /// Exact reference over `(dict, codes)` spans grouped by `key`: non-NULL groups with
    /// byte-length `AVG` at or above `floor`, and the source-NULL row count.
    ///
    /// # Panics
    /// Panics when a code indexes past its dictionary or a group count exceeds `i64`.
    fn reference_by(
        spans: &[(&[Option<String>], &[u32])],
        floor: u64,
        key: fn(&str) -> &str,
    ) -> (BTreeMap<Option<String>, GroupRow>, u64) {
        let mut acc: BTreeMap<Option<String>, (u64, u64, Option<String>)> = BTreeMap::new();
        for &(dict, codes) in spans {
            for &code in codes {
                let v = dict[code as usize].as_deref();
                let slot = acc.entry(v.map(|s| key(s).to_owned())).or_insert((0, 0, None));
                slot.0 += v.map_or(0, |s| s.len() as u64);
                slot.1 += 1;
                if let Some(s) = v.filter(|s| slot.2.as_deref().is_none_or(|m| *s < m)) {
                    slot.2 = Some(s.to_owned());
                }
            }
        }
        let nulls = acc.remove(&None).map_or(0, |r| r.1);
        let rows = acc
            .into_iter()
            .filter(|(_, (_, c, _))| *c >= floor)
            .map(|(k, (sum, c, mn))| (k, (Some(sum as f64 / c as f64), i64::try_from(c).expect("i64"), mn)))
            .collect();
        (rows, nulls)
    }

    /// Asserts `got` equals `want` exactly on keys, counts, and `MIN`, and on `AVG` to `1e-9`.
    ///
    /// # Panics
    /// Panics when any NULL count, key, count, `MIN`, or `AVG` differs.
    fn assert_rows(got: &(BTreeMap<Option<String>, GroupRow>, u64), want: &(BTreeMap<Option<String>, GroupRow>, u64)) {
        let ((got, got_nulls), (want, want_nulls)) = (got, want);
        assert_eq!(got_nulls, want_nulls, "source NULL rows");
        assert_eq!(got.keys().collect::<Vec<_>>(), want.keys().collect::<Vec<_>>());
        for (k, (avg, c, mn)) in want {
            let (g_avg, g_c, g_mn) = &got[k];
            assert_eq!((g_c, g_mn), (c, mn), "group {k:?}");
            let close = match (avg, g_avg) { (Some(a), Some(b)) => (a - b).abs() < 1e-9, (a, b) => a.is_none() && b.is_none() };
            assert!(close, "avg of {k:?}: {g_avg:?} vs {avg:?}");
        }
    }

    /// Rows cycling every code of an `n`-code dictionary in a scattered order.
    ///
    /// # Panics
    /// Panics when `n` is zero or a code exceeds `u32`.
    fn scattered_codes(n: usize, rows: usize) -> Vec<u32> {
        (0..rows).map(|r| u32::try_from(r.wrapping_mul(7_919) % n).expect("u32")).collect()
    }

    /// Feeds `codes` over `dict` as one dictionary span into `w`.
    ///
    /// # Panics
    /// Panics when the worker errors on or declines the span.
    fn consume(w: &mut CountWalkWorkerState<'_>, dict: &vortex::array::ArrayRef, codes: &[u32]) {
        let codes = PrimitiveArray::from_iter(codes.iter().copied()).into_array();
        assert!(w.try_consume_dict_span(dict, codes, &[Validity::AllValid]).expect("span"));
    }

    /// Builds a Vortex dictionary values array from `vals`.
    fn dict_array(vals: &[Option<String>]) -> vortex::array::ArrayRef {
        VarBinViewArray::from_iter_nullable_str(vals.iter().map(Option::as_deref)).into_array()
    }

    /// Governed derived-table semantics of a byte-length [`q28_shared`] worker draining
    /// a front-coded dictionary.
    const Q28_DERIVED: DerivedDictSpec = DerivedDictSpec {
        prefix_strip_www: Some(true),
        check_tail_newline: true,
        predicate: None,
        length: DerivedLengthMetric::ByteLength,
    };

    /// Returns `vals` as entry bytes (`None` is NULL).
    fn entry_bytes(vals: &[Option<String>]) -> Vec<Option<&[u8]>> {
        vals.iter().map(|v| v.as_deref().map(str::as_bytes)).collect()
    }

    /// Returns a strictly byte-sorted non-null Referer-like dictionary of `n`
    /// unique entries tagged `salt` (empty, `http://`/`https://` with `www.`,
    /// plain non-URL, and multibyte UTF-8).
    fn sorted_referer_dict(n: usize, salt: &str) -> Vec<Option<String>> {
        let mut out: Vec<String> = (0..n)
            .map(|i| match i {
                0 => String::new(),
                i if i % 50 == 13 => format!("plain-{salt}-{i:06}"),
                i if i % 50 == 17 => format!("https://ü{}.ex/é{i:06}", i % 3),
                i => {
                    let (scheme, www) = (if i % 2 == 0 { "https" } else { "http" }, if i % 3 == 0 { "www." } else { "" });
                    format!("{scheme}://{www}h{:02}.{salt}.ex/p{i:06}", i % 61)
                }
            })
            .collect();
        out.sort_unstable();
        out.into_iter().map(Some).collect()
    }

    /// Admits a proven strictly byte-sorted non-null front-coded dictionary
    /// over `vals` into `store`, keeping `is_strictly_byte_sorted() == true`
    /// so `Q28` with `MIN` exercises governed derived tables directly.
    ///
    /// # Errors
    ///
    /// Returns [`refused`] when `store` refuses the dictionary, or the
    /// wrapping error.
    fn sorted_front_coded_dict(
        vals: &[Option<&[u8]>],
        store: &FrontCodedFingerprintsStore,
        resources: &OracleMetadataResources,
    ) -> datafusion::common::Result<(Arc<CachedFrontCodedFingerprintsEntry>, vortex::array::ArrayRef)> {
        use crate::storage::dictionary::cache::derived_dict_tests::front_code;
        use crate::storage::dictionary::cache::ChargedByteLengths;
        use crate::storage::file_cache::{DictFingerprintTable, FlatDictKey, ObjectIdentity};
        let raw = VarBinViewArray::from_iter_bin(front_code(vals)).into_array();
        let table = DictFingerprintTable { fingerprints: vec![[0, 0]; vals.len()].into_boxed_slice(), validity: None };
        let lengths: Arc<[u32]> = vals.iter().map(|v| u32::try_from(v.map_or(0, <[u8]>::len)).expect("u32")).collect();
        let empty_code = vals.iter().position(|v| *v == Some(&[])).and_then(|i| u32::try_from(i).ok());
        let built = CachedFrontCodedFingerprintsEntry::built(table, ChargedByteLengths::uncharged(lengths), raw, (empty_code, None), true, None, None);
        let key = FlatDictKey { tenant_id: wyrd_spec::DataTenantId::new_v7(), object: ObjectIdentity::from_path("tenant/derived.vortex", None), col_id: 0, dict_slice_id: 0 };
        let resident = store.insert_governed(key, &built, resources, store.admission_epoch()).ok_or_else(refused)?;
        let entry = Arc::new(CachedFrontCodedFingerprintsEntry::from_resident(resident, None));
        let dtype = vortex::array::dtype::DType::Utf8(vortex::array::dtype::Nullability::NonNullable);
        let array = varbinview_from_front_coded_fingerprints_emptiness_for_test(&entry, dtype, &VortexAttemptContext::new())
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        Ok((entry, array))
    }

    /// Dictionaries at, just past, and well past the mandatory dense domain all count
    /// densely when the pool admits them, before any row is seen; past
    /// [`COUNTWALK_DENSE_MAX_CODES`] counting is never dense. Every shape counts exactly.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or an assertion does not hold.
    #[test]
    fn dense_counter_admission_covers_domain_boundaries_and_large_dictionaries() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let mut res = FusedReservation::new("lcc", &pool);
        let cases = [
            (PERCODE_CODE_DOMAIN - 1, true),
            (PERCODE_CODE_DOMAIN, true),
            (PERCODE_CODE_DOMAIN + 1, true),
            (COUNTWALK_DENSE_MAX_CODES, true),
            (COUNTWALK_DENSE_MAX_CODES + 1, false),
        ];
        for (dict_len, dense) in cases {
            let mut c = LocalCodeCounter::new();
            c.reset_for_dict_with_live((super::DictIdentity::backing(0, dict_len, 0), dict_len), 0, &pool, &mut res).expect("reset");
            assert_eq!(c.is_dense, dense, "{dict_len}");
            assert_eq!(res.reserved(), c.counter_backing_bytes(), "{dict_len} charge");
            let last = u32::try_from(dict_len - 1).expect("u32");
            assert_eq!(c.record_tile(dict_len, &[last, 0, last], TileValidity::AllValid).expect("tile"), (0, 3));
            assert!(matches!(c.record_tile(dict_len, &[last + 1], TileValidity::AllValid), Err(DataFusionError::Execution(_))));
            let mut out = Vec::new();
            c.drain_into(&mut out);
            out.sort_unstable();
            assert_eq!(out, vec![(0, 1), (last, 2)], "{dict_len}");
            drop(c);
            res.sync_exact(0).expect("release");
        }
        assert_eq!(pool.reserved(), 0);
    }

    /// The optional dense counter is refused when it alone exceeds half the pool, or when
    /// other reservations already hold half; refusal keeps an exact sparse counter that,
    /// fed production-sized tiles and drained at the flush threshold like the worker, stays
    /// within its own charged buffers, and a mandatory in-domain dense counter is unaffected.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or an assertion does not hold.
    #[test]
    fn large_dense_counter_refusal_keeps_exact_sparse_counting() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
        let mut res = FusedReservation::new("lcc", &pool);
        let big = 300_000;
        for hog_bytes in [0, 2 << 20] {
            let mut hog = FusedReservation::new("hog", &pool);
            hog.sync_exact(hog_bytes).expect("hog");
            let mut c = LocalCodeCounter::new();
            c.reset_for_dict_with_live((super::DictIdentity::backing(0, big, 0), big), 0, &pool, &mut res).expect("sparse fallback");
            assert!(!c.is_dense, "hog={hog_bytes}");
            assert_eq!(res.reserved(), c.counter_backing_bytes());
            let codes: Vec<u32> = (0..40_000_u32).map(|i| i * 5).collect();
            let (mut out, mut all) = (Vec::new(), Vec::new());
            for tile in codes.chunks(TILE_ROWS) {
                c.record_tile(big, tile, TileValidity::AllValid).expect("tile");
                assert_eq!(res.reserved(), c.counter_backing_bytes(), "hog={hog_bytes}: sparse growth stays charged");
                if c.live_len() >= COUNTWALK_SPARSE_FLUSH_CODES {
                    c.drain_into(&mut out);
                    all.append(&mut out);
                }
            }
            c.drain_into(&mut out);
            all.append(&mut out);
            all.sort_unstable();
            assert_eq!(all, codes.iter().map(|&k| (k, 1)).collect::<Vec<_>>());
            let small = 1_000;
            c.reset_for_dict_with_live((super::DictIdentity::backing(0, small, 0), small), 0, &pool, &mut res).expect("mandatory");
            assert!(c.is_dense);
            drop((c, hog));
            res.sync_exact(0).expect("release");
        }
        assert_eq!(pool.reserved(), 0);
    }

    /// A dense drain walks the code domain in ascending order across all bounded chunks,
    /// with no touched list, for both a sparsely and a densely occupied large domain.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or an assertion does not hold.
    #[test]
    fn dense_drain_is_globally_code_ordered_across_chunks() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let mut res = FusedReservation::new("lcc", &pool);
        for (dict_len, live) in [(1_000_000_usize, 40_000_usize), (PERCODE_CODE_DOMAIN + 1, 50_000)] {
            let mut c = LocalCodeCounter::new();
            c.reset_for_dict_with_live((super::DictIdentity::backing(0, dict_len, 0), dict_len), 0, &pool, &mut res).expect("reset");
            let codes: Vec<u32> = (0..live).rev().map(|i| u32::try_from(i * (dict_len / live)).expect("u32")).collect();
            for tile in codes.chunks(1_024) {
                c.record_tile(dict_len, tile, TileValidity::AllValid).expect("tile");
            }
            assert_eq!(c.live_len(), live);
            let (mut cursor, mut chunk, mut all, mut chunks) = (c.begin_drain(), Vec::new(), Vec::new(), 0);
            while c.next_live_chunk(&mut cursor, &mut chunk).expect("chunk") {
                assert!(chunk.len() <= COUNTWALK_SPARSE_FLUSH_CODES);
                all.extend_from_slice(&chunk);
                chunks += 1;
            }
            assert_eq!(chunks, live.div_ceil(COUNTWALK_SPARSE_FLUSH_CODES), "{dict_len}");
            assert!(all.windows(2).all(|w| w[0].0 < w[1].0), "{dict_len} not code ordered");
            assert_eq!(all.len(), live);
            assert!(c.is_empty());
            drop(c);
            res.sync_exact(0).expect("release");
        }
        assert_eq!(pool.reserved(), 0);
    }

    /// A sparse CountWalk worker (its dense counter refused by a half-reserved pool)
    /// holding 16,383 live codes flushes them before a 1,024-row tile (half repeats,
    /// recorded in descending order) could push its map past 16,384 codes: the map keeps
    /// its charged capacity, the tail drains with exact counts, and the flushed head plus
    /// the drained tail count every row exactly once.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or an assertion does not hold.
    #[test]
    fn boundary_crossing_tile_flushes_sparse_counter_before_insertion() {
        let n = PERCODE_CODE_DOMAIN + 1;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
        let mut hog = FusedReservation::new("hog", &pool);
        hog.sync_exact(128 << 20).expect("hog");
        let shared = q28_shared(&pool, LengthMetric::ByteLength, None);
        let vals = referer_dict(n, "a");
        let head: Vec<u32> = (0..COUNTWALK_SPARSE_FLUSH_CODES - 1).rev().map(|i| u32::try_from(i * 7).expect("u32")).collect();
        let fresh = |j: usize| if j.is_multiple_of(2) { j * 7 } else { (COUNTWALK_SPARSE_FLUSH_CODES + j) * 7 };
        let tail: Vec<u32> = (0..TILE_ROWS).rev().map(|j| u32::try_from(fresh(j)).expect("u32")).collect();
        let (mut t1_buf, mut cw_buf) = (vec![0_u64; shared.t1_words], vec![0_u64; shared.cw_words]);
        let mut w = super::super::tests::open_cw_test_worker(&shared, &mut t1_buf, &mut cw_buf, &pool);
        let dict = dict_array(&vals);
        consume(&mut w, &dict, &head);
        assert!(!w.code_counter.is_dense && w.code_counter.live_len() == head.len());
        let (cap, backing) = (w.code_counter.sparse_counts.capacity(), w.code_counter.counter_backing_bytes());
        consume(&mut w, &dict, &tail);
        assert_eq!(w.code_counter.live_len(), tail.len(), "the head flushed before the tile");
        assert_eq!(w.code_counter.sparse_counts.capacity(), cap, "the map never grows");
        assert_eq!(w.code_counter.counter_backing_bytes(), backing);
        assert!(backing <= w.derived_res.reserved(), "the counter stays within its charge");
        let mut drained = Vec::new();
        w.code_counter.drain_into(&mut drained);
        drained.sort_unstable();
        let mut want: Vec<(u32, u64)> = tail.iter().map(|&k| (k, 1)).collect();
        want.sort_unstable();
        assert_eq!(drained, want, "exact tail counts");
        w.flush_active_borrowed().expect("flush borrowed");
        let got = merge_rows(w, &shared, &pool);
        assert_rows(&got, &reference(&[(&vals, &head)], 0));
        drop((shared, hog));
        assert_eq!(pool.reserved(), 0);
    }

    /// Past-domain dictionaries, sparsely or densely occupied, count every span in one
    /// dense pass (no mid-span flush), prepare no derived entries on that single drain,
    /// and merge to exact unsorted `MIN`, UTF-8, empty, non-match, and NULL groups.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or an assertion does not hold.
    #[test]
    fn large_dictionary_counts_in_one_pass_with_exact_results() {
        for (n, rows) in [(PERCODE_CODE_DOMAIN + 1, 2 * (PERCODE_CODE_DOMAIN + 1)), (200_000, 60_000)] {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
            let shared = q28_shared(&pool, LengthMetric::ByteLength, None);
            let (vals, codes) = (referer_dict(n, "a"), scattered_codes(n, rows));
            let dict = dict_array(&vals);
            let (mut t1_buf, mut cw_buf) = (vec![0_u64; shared.t1_words], vec![0_u64; shared.cw_words]);
            let mut w = super::super::tests::open_cw_test_worker(&shared, &mut t1_buf, &mut cw_buf, &pool);
            consume(&mut w, &dict, &codes);
            assert!(w.code_counter.is_dense, "{n}");
            assert_eq!(w.code_counter.live_len(), rows.min(n), "{n}: no mid-span flush");
            assert_eq!(w.store.total_records(), 0);
            w.flush_pending_counter().expect("flush");
            w.flush_active_borrowed().expect("flush borrowed");
            assert_eq!(w.derived_caches.budget.res.reserved(), 0, "{n}: single drain prepares nothing");
            let got = merge_rows(w, &shared, &pool);
            assert_rows(&got, &reference(&[(&vals, &codes)], 0));
            drop(shared);
            assert_eq!(pool.reserved(), 0, "{n}");
        }
    }

    /// A dictionary revisited after another dictionary with identical codes admits its
    /// derived entries densely on the second drain, hits them on the third, and every
    /// group of both dictionaries stays exact.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or an assertion does not hold.
    #[test]
    fn repeated_and_distinct_dictionaries_with_identical_codes_stay_exact() {
        let n = PERCODE_CODE_DOMAIN + 1;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
        let shared = q28_shared(&pool, LengthMetric::ByteLength, None);
        let (vals_a, vals_b, codes) = (referer_dict(n, "a"), referer_dict(n, "b"), scattered_codes(n, n));
        let (dict_a, dict_b) = (dict_array(&vals_a), dict_array(&vals_b));
        let (mut t1_buf, mut cw_buf) = (vec![0_u64; shared.t1_words], vec![0_u64; shared.cw_words]);
        let mut w = super::super::tests::open_cw_test_worker(&shared, &mut t1_buf, &mut cw_buf, &pool);
        consume(&mut w, &dict_a, &codes);
        consume(&mut w, &dict_b, &codes);
        assert_eq!(w.derived_caches.budget.res.reserved(), 0, "first drains prepare nothing");
        consume(&mut w, &dict_a, &codes);
        consume(&mut w, &dict_b, &codes[..10]);
        let dense_bytes = n * size_of::<super::super::DerivedCodeCacheEntry>();
        assert!(w.derived_caches.budget.res.reserved() >= dense_bytes, "revisit admits dense entries directly");
        consume(&mut w, &dict_a, &codes);
        w.flush_pending_counter().expect("flush");
        w.flush_active_borrowed().expect("flush borrowed");
        let got = merge_rows(w, &shared, &pool);
        let (a, b) = ((&vals_a[..], &codes[..]), (&vals_b[..], &codes[..]));
        assert_rows(&got, &reference(&[a, b, a, (&vals_b, &codes[..10]), a], 0));
        drop(shared);
        assert_eq!(pool.reserved(), 0);
    }

    /// Refused dense counter admission (the pool already half reserved) falls back to
    /// sparse flushes with identical exact results and releases every reservation.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or an assertion does not hold.
    #[test]
    fn refused_dense_admission_preserves_exact_results_and_releases_reservations() {
        let n = 200_000;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let mut hog = FusedReservation::new("hog", &pool);
        hog.sync_exact(32 << 20).expect("hog");
        let shared = q28_shared(&pool, LengthMetric::ByteLength, None);
        let (vals, codes) = (referer_dict(n, "a"), scattered_codes(n, n));
        let dict = dict_array(&vals);
        let (mut t1_buf, mut cw_buf) = (vec![0_u64; shared.t1_words], vec![0_u64; shared.cw_words]);
        let mut w = super::super::tests::open_cw_test_worker(&shared, &mut t1_buf, &mut cw_buf, &pool);
        consume(&mut w, &dict, &codes);
        assert!(!w.code_counter.is_dense, "half-reserved pool refuses the optional counter");
        w.flush_pending_counter().expect("flush");
        w.flush_active_borrowed().expect("flush borrowed");
        let got = merge_rows(w, &shared, &pool);
        assert_rows(&got, &reference(&[(&vals, &codes)], 0));
        drop((shared, hog));
        assert_eq!(pool.reserved(), 0);
    }

    /// Parted `HAVING COUNT(*) >= floor` over a dense-counted large dictionary keeps a
    /// group whose count equals the floor and drops it once the floor exceeds it by one.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or an assertion does not hold.
    #[test]
    fn having_floor_boundaries_over_large_dense_dictionary() {
        let n = PERCODE_CODE_DOMAIN + 1;
        let (vals, codes) = (referer_dict(n, "a"), scattered_codes(n, n + 1_000));
        let all = reference(&[(&vals, &codes)], 0);
        let edge = all.0.values().map(|r| u64::try_from(r.1).expect("u64")).max().expect("groups");
        for floor in [edge - 1, edge, edge + 1] {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
            let shared = q28_shared(&pool, LengthMetric::ByteLength, Some(floor));
            let (mut t1_buf, mut cw_buf) = (vec![0_u64; shared.t1_words], vec![0_u64; shared.cw_words]);
            let mut w = super::super::tests::open_cw_test_worker(&shared, &mut t1_buf, &mut cw_buf, &pool);
            consume(&mut w, &dict_array(&vals), &codes);
            assert!(w.code_counter.is_dense);
            w.flush_pending_counter().expect("flush");
            w.flush_active_borrowed().expect("flush borrowed");
            let got = merge_rows(w, &shared, &pool);
            let want = reference(&[(&vals, &codes)], floor);
            assert_eq!(want.0.is_empty(), floor > edge, "floor {floor}");
            assert_rows(&got, &want);
            drop(shared);
            assert_eq!(pool.reserved(), 0, "floor {floor}");
        }
    }

    /// `char_length` over an invalid UTF-8 entry of a dense-counted large dictionary fails
    /// the drain with an execution error, and clearing the worker releases its counter.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or an assertion does not hold.
    #[test]
    fn char_length_invalid_utf8_fails_large_dense_drain_cleanly() {
        let n = PERCODE_CODE_DOMAIN + 1;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
        let shared = q28_shared(&pool, LengthMetric::CharLength, None);
        let mut raw: Vec<Vec<u8>> = (0..n).map(|i| format!("https://h{}.ex/{i}", i % 7).into_bytes()).collect();
        raw[n - 1] = b"https://bad.ex/\xff".to_vec();
        let dict = VarBinViewArray::from_iter_bin(raw.iter().map(Vec::as_slice)).into_array();
        let (mut t1_buf, mut cw_buf) = (vec![0_u64; shared.t1_words], vec![0_u64; shared.cw_words]);
        let mut w = super::super::tests::open_cw_test_worker(&shared, &mut t1_buf, &mut cw_buf, &pool);
        consume(&mut w, &dict, &scattered_codes(n, n));
        assert!(w.code_counter.is_dense);
        let err = w.flush_pending_counter().expect_err("invalid UTF-8");
        assert!(matches!(err.find_root(), DataFusionError::Execution(m) if m.contains("UTF-8")), "{err}");
        w.clear_segment_derived_state();
        assert_eq!(w.derived_res.reserved(), 0);
        drop(w);
        drop(shared);
        assert_eq!(pool.reserved(), 0);
    }

    /// A dictionary past [`COUNTWALK_DENSE_MAX_CODES`] counts sparsely, so a tile that would
    /// push 16,383 live codes past the 16,384-code sparse bound drains them first; that first
    /// drain has no prior drain to show reuse, so it prepares sparse entries, never dense ones.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or an assertion does not hold.
    #[test]
    fn first_sparse_drain_never_admits_dense_entries_directly() {
        let n = COUNTWALK_DENSE_MAX_CODES + 1;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
        let shared = q28_shared(&pool, LengthMetric::ByteLength, None);
        let vals = referer_dict(n, "a");
        let codes: Vec<u32> = (0..=COUNTWALK_SPARSE_FLUSH_CODES).map(|i| u32::try_from(i * 7).expect("u32")).collect();
        let (mut t1_buf, mut cw_buf) = (vec![0_u64; shared.t1_words], vec![0_u64; shared.cw_words]);
        let mut w = super::super::tests::open_cw_test_worker(&shared, &mut t1_buf, &mut cw_buf, &pool);
        let (dict, (head, tail)) = (dict_array(&vals), codes.split_at(COUNTWALK_SPARSE_FLUSH_CODES - 1));
        consume(&mut w, &dict, head);
        assert!(!w.code_counter.is_dense && w.code_counter.live_len() == head.len(), "past the dense ceiling");
        consume(&mut w, &dict, tail);
        assert_eq!(w.code_counter.live_len(), tail.len(), "the overshooting tile drains the head first");
        let reserved = w.derived_caches.budget.res.reserved();
        assert!(reserved > 0 && reserved < n * size_of::<super::super::DerivedCodeCacheEntry>(), "sparse, not dense: {reserved}");
        w.flush_pending_counter().expect("flush");
        w.flush_active_borrowed().expect("flush borrowed");
        let got = merge_rows(w, &shared, &pool);
        assert_rows(&got, &reference(&[(&vals, &codes)], 0));
        drop(shared);
        assert_eq!(pool.reserved(), 0);
    }

    /// A past-domain dictionary delivered in short 8,192-row spans counts densely from its
    /// first span: dense admission depends on the pool alone, never on observed rows, and
    /// every row counts exactly.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or an assertion does not hold.
    #[test]
    fn short_spans_of_past_domain_dictionary_count_densely_from_first_span() {
        let n = PERCODE_CODE_DOMAIN + 1;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
        let shared = q28_shared(&pool, LengthMetric::ByteLength, None);
        let vals = referer_dict(n, "a");
        let codes = scattered_codes(n, 8 * 8_192);
        let (mut t1_buf, mut cw_buf) = (vec![0_u64; shared.t1_words], vec![0_u64; shared.cw_words]);
        let mut w = super::super::tests::open_cw_test_worker(&shared, &mut t1_buf, &mut cw_buf, &pool);
        let dict = dict_array(&vals);
        let mut spans = codes.chunks(8_192);
        consume(&mut w, &dict, spans.next().expect("first span"));
        assert!(w.code_counter.is_dense, "one short span is admitted a dense counter");
        spans.for_each(|span| consume(&mut w, &dict, span));
        assert!(w.code_counter.is_dense);
        w.flush_pending_counter().expect("flush");
        w.flush_active_borrowed().expect("flush borrowed");
        let got = merge_rows(w, &shared, &pool);
        assert_rows(&got, &reference(&[(&vals, &codes)], 0));
        drop(shared);
        assert_eq!(pool.reserved(), 0);
    }

    /// A dense-counted dictionary whose drain is entirely source-NULL emits no bucket yet
    /// still completes a drain, so its revisit prepares entries, with exact NULL counts.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or an assertion does not hold.
    #[test]
    fn null_only_drain_counts_toward_revisit_preparation() {
        let n = 1_000;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
        let shared = q28_shared(&pool, LengthMetric::ByteLength, None);
        let (vals_a, vals_b, codes_b) = (referer_dict(n, "a"), referer_dict(n, "b"), scattered_codes(n, n));
        let nulls: Vec<u32> = (0..20).map(|i| i * 50 + 7).collect();
        assert!(nulls.iter().all(|&c| vals_a[c as usize].is_none()), "precondition: NULL entries only");
        let (dict_a, dict_b) = (dict_array(&vals_a), dict_array(&vals_b));
        let (mut t1_buf, mut cw_buf) = (vec![0_u64; shared.t1_words], vec![0_u64; shared.cw_words]);
        let mut w = super::super::tests::open_cw_test_worker(&shared, &mut t1_buf, &mut cw_buf, &pool);
        consume(&mut w, &dict_a, &nulls);
        consume(&mut w, &dict_b, &codes_b);
        consume(&mut w, &dict_a, &nulls);
        assert_eq!(w.derived_caches.budget.res.reserved(), 0, "first drains prepare nothing");
        consume(&mut w, &dict_b, &codes_b[..10]);
        assert!(w.derived_caches.budget.res.reserved() > 0, "the NULL-only drain completed, so the revisit prepares");
        w.flush_pending_counter().expect("flush");
        w.flush_active_borrowed().expect("flush borrowed");
        let got = merge_rows(w, &shared, &pool);
        let (a, b) = ((&vals_a[..], &nulls[..]), (&vals_b[..], &codes_b[..]));
        assert_rows(&got, &reference(&[a, b, a, (&vals_b, &codes_b[..10])], 0));
        drop(shared);
        assert_eq!(pool.reserved(), 0);
    }

    /// A sorted 524,288-code dictionary's dense entries alone fill the derived-cache ceiling,
    /// leaving no canonical-class headroom, so its repeat drain keeps unfrozen sparse
    /// preparation with bound classes instead of freezing an unfilled dense array.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or an assertion does not hold.
    #[test]
    fn ceiling_sized_sorted_dictionary_keeps_class_headroom_on_repeat_drain() {
        let n = 524_288;
        assert_eq!(n * size_of::<super::super::DerivedCodeCacheEntry>(), 16 << 20, "precondition: dense fills the ceiling");
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
        let shared = q28_shared(&pool, LengthMetric::ByteLength, None);
        let vals_a: Vec<Option<String>> = (0..n).map(|i| Some(format!("https://h{:02}.ex/p{i:06}", i / 8_192))).collect();
        let (vals_b, codes, codes_b) = (referer_dict(1_000, "b"), scattered_codes(n, n), scattered_codes(1_000, 1_000));
        let (dict_a, dict_b) = (dict_array(&vals_a), dict_array(&vals_b));
        let (mut t1_buf, mut cw_buf) = (vec![0_u64; shared.t1_words], vec![0_u64; shared.cw_words]);
        let mut w = super::super::tests::open_cw_test_worker(&shared, &mut t1_buf, &mut cw_buf, &pool);
        consume(&mut w, &dict_a, &codes);
        // The test dictionary is a sorted `VarBinView`; mark it as a sorted `Flat` resolution would.
        w.seen_dicts.values_mut().for_each(|e| e.is_sorted = true);
        consume(&mut w, &dict_b, &codes_b);
        consume(&mut w, &dict_a, &codes);
        consume(&mut w, &dict_b, &codes_b[..1]);
        let table = &w.derived_caches.active.as_ref().expect("dictionary a drained twice").1;
        assert!(!table.frozen && table.dense.is_empty(), "no unfilled frozen dense array");
        assert!(!table.sparse.is_empty() && !table.classes.is_empty(), "sparse entries and classes prepared");
        w.flush_pending_counter().expect("flush");
        w.flush_active_borrowed().expect("flush borrowed");
        let got = merge_rows(w, &shared, &pool);
        let (a, b) = ((&vals_a[..], &codes[..]), (&vals_b[..], &codes_b[..]));
        assert_rows(&got, &reference(&[a, b, a, (&vals_b, &codes_b[..1])], 0));
        drop(shared);
        assert_eq!(pool.reserved(), 0);
    }

    /// A high-reuse claim (64-row runs over 2,048 codes) on a 1,048,577-code dictionary,
    /// one past the front ceiling, never binds `FrontLight` and streams direct (one record
    /// per run) however large the pool, settling exact counts, reps, and partitions.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or an assertion does not hold.
    #[test]
    fn front_light_past_ceiling_high_reuse_claim_streams_direct() {
        let dict_len = crate::engine::front_light::LIGHT_MAX_CODES + 1;
        let dict: Vec<String> = (0..dict_len).map(|i| format!("u{i}")).collect();
        let codes: Vec<u32> = (0..u32::try_from(dict_len).expect("u32")).map(|i| i / 64 % 2_048 * 2).collect();
        let plan = crate::engine::t1::T1Plan::default();
        let (groups, records) = super::super::tests::fl_claims_fold(96 << 20, &[dict], &[(0, codes)], plan, |w| {
            assert!(w.front.bound_counted_rows_mut().is_none(), "past the ceiling never binds FrontLight");
        });
        assert_eq!(groups, 2_048);
        assert!(records > groups, "direct writes one record per 64-row run");
    }

    /// A high-reuse claim (three passes over 15,020 codes) on a dictionary within the
    /// front ceiling but past the worker's initial `FrontLight` storage grows the front
    /// and binds `FrontLight` when the pool admits the growth, and streams direct when
    /// a small pool refuses it; either way each fingerprint settles its exact count,
    /// rep, and partition and the pool settles to zero.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or an assertion does not hold.
    #[test]
    fn front_light_high_reuse_claim_past_front_storage_grows_or_streams_direct() {
        let dict_len = PERCODE_CODE_DOMAIN + 4_096;
        let dict: Vec<String> = (0..dict_len).map(|i| format!("url-{i}")).collect();
        let codes: Vec<u32> = (0..3).flat_map(|_| 0..15_020_u32).collect();
        assert!(codes.len() * 3 >= dict_len, "claim clears the reuse floor");
        let plan = crate::engine::t1::T1Plan::default();
        for (pool_mib, grows) in [(4_usize, false), (64, true)] {
            let (groups, _) = super::super::tests::fl_claims_fold(pool_mib << 20, std::slice::from_ref(&dict), &[(0, codes.clone())], plan, |w| {
                assert_eq!(w.front.bound_counted_rows_mut().is_some(), grows, "{pool_mib} MiB");
            });
            assert_eq!(groups, 15_020);
        }
    }

    /// Regrowing a retained 1 Mi-code dense counter for a 2 Mi-code dictionary briefly
    /// holds both count arrays (24 MiB), so a 40 MiB pool's 20 MiB optional bound refuses
    /// it even though the final 16 MiB representation alone fits; the counter stays
    /// sparse, charged exactly, and counts exactly.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or an assertion does not hold.
    #[test]
    fn dense_regrowth_admits_replacement_peak_not_final_size() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(40 << 20));
        let mut res = FusedReservation::new("lcc", &pool);
        let mut c = LocalCodeCounter::new();
        let (small, big) = (1 << 20, COUNTWALK_DENSE_MAX_CODES);
        c.reset_for_dict_with_live((super::DictIdentity::backing(0, 1, 0), small), 0, &pool, &mut res).expect("1 Mi");
        assert!(c.is_dense);
        assert_eq!(c.dense_peak_bytes(big, 0), 24 << 20);
        c.reset_for_dict_with_live((super::DictIdentity::backing(0, 2, 0), big), 0, &pool, &mut res).expect("2 Mi");
        assert!(!c.is_dense, "the replacement peak exceeds half the pool");
        assert_eq!(res.reserved(), c.counter_backing_bytes());
        let last = u32::try_from(big - 1).expect("u32");
        assert_eq!(c.record_tile(big, &[last, 7, last], TileValidity::AllValid).expect("tile"), (0, 3));
        let mut out = Vec::new();
        c.drain_into(&mut out);
        out.sort_unstable();
        assert_eq!(out, vec![(7, 1), (last, 2)]);
        drop(c);
        res.sync_exact(0).expect("release");
        assert_eq!(pool.reserved(), 0);
    }

    /// The first flush-sized sparse table (16,384 codes: 32,768 `(u32, u64)` buckets plus
    /// 32,768 + 16 control bytes) is admitted at exactly 557,072 bytes and refused one byte
    /// short without allocating or leaving a charge.
    ///
    /// # Panics
    ///
    /// Panics if an admission outcome or charge differs.
    #[test]
    fn sparse_counter_admission_counts_hashbrown_control_bytes() {
        assert_eq!(COUNTWALK_SPARSE_FLUSH_CODES, 16_384);
        for (limit, admitted) in [(557_072, true), (557_071, false)] {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
            let mut res = FusedReservation::new("lcc", &pool);
            let mut c = LocalCodeCounter::new();
            let dict_len = PERCODE_CODE_DOMAIN + 1;
            let got = c.reset_for_dict_with_live((super::DictIdentity::backing(0, 1, 0), dict_len), 0, &pool, &mut res);
            assert_eq!(got.is_ok(), admitted, "limit {limit}");
            let charged = if admitted { limit } else { 0 };
            assert_eq!((res.reserved(), c.counter_backing_bytes()), (charged, charged), "limit {limit}");
        }
    }

    /// A promoted dense mapping whose 57,344 canonical classes fill their table declines
    /// the class whose rehash (old plus doubled table beside the dense array) exceeds the
    /// 16 MiB cache ceiling, yet stays unfrozen, so later dense entry writes still land.
    ///
    /// # Panics
    ///
    /// Panics if the mapping freezes or a dense write is lost.
    #[test]
    fn promoted_mapping_declines_class_growth_without_freezing() {
        use super::super::{DerivedCodeCacheEntry, DerivedDictCodeCache, Fp128Key, PreparedDictCodes};
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
        let mut cache = DerivedDictCodeCache::new(&pool);
        let dict_len = 415_000;
        let mut codes = PreparedDictCodes { dict_len, dense: vec![DerivedCodeCacheEntry::EMPTY; dict_len], ..PreparedDictCodes::default() };
        codes.classes.reserve(57_344);
        for i in 0..57_344_u32 {
            codes.classes.insert(Fp128Key([u64::from(i).wrapping_mul(0x9E37_79B9_7F4A_7C15), 1]), i);
        }
        assert_eq!(codes.classes.capacity(), codes.classes.len(), "class table is full");
        cache.budget.table_bytes = codes.backing_bytes();
        cache.budget.sync();
        let mut inactive = std::collections::HashMap::default();
        codes.insert_class([u64::MAX, 2], 9, &mut cache.budget, &mut inactive);
        assert!(!codes.frozen, "a declined class never freezes a promoted mapping");
        assert_eq!(codes.classes.len(), 57_344, "the over-ceiling class is declined");
        let entry = DerivedCodeCacheEntry { rep_code: 3, predicate_pass: DerivedCodeCacheEntry::STATE_VALID, ..DerivedCodeCacheEntry::EMPTY };
        codes.insert(3, entry, &mut cache.budget, &mut inactive);
        assert_eq!(codes.get(3).map(|e| e.rep_code), Some(3));
        assert_eq!(cache.budget.res.reserved(), codes.backing_bytes());
    }

    /// Host-prefix key expression counting every input row it evaluates.
    #[derive(Debug)]
    struct CountingHostExpr(Arc<AtomicUsize>);

    impl PartialEq for CountingHostExpr {
        fn eq(&self, other: &Self) -> bool {
            Arc::ptr_eq(&self.0, &other.0)
        }
    }

    impl Eq for CountingHostExpr {}

    impl std::hash::Hash for CountingHostExpr {
        fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
            std::ptr::hash(Arc::as_ptr(&self.0), state);
        }
    }

    impl std::fmt::Display for CountingHostExpr {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("counting_host(referer)")
        }
    }

    impl PhysicalExpr for CountingHostExpr {
        fn data_type(&self, _: &Schema) -> datafusion::common::Result<DataType> {
            Ok(DataType::Utf8)
        }

        fn nullable(&self, _: &Schema) -> datafusion::common::Result<bool> {
            Ok(true)
        }

        /// Maps column 0 through [`host_key`] after counting its rows.
        ///
        /// # Errors
        /// Returns the Arrow cast error when column 0 is not string-castable.
        fn evaluate(&self, batch: &RecordBatch) -> datafusion::common::Result<ColumnarValue> {
            self.0.fetch_add(batch.num_rows(), Ordering::Relaxed);
            let col = arrow::compute::cast(batch.column(0), &DataType::Utf8)?;
            let strings = col.as_any().downcast_ref::<StringArray>().ok_or_else(|| DataFusionError::Internal("utf8".to_owned()))?;
            let hosts: StringArray = strings.iter().map(|v| v.map(host_key)).collect();
            Ok(ColumnarValue::Array(Arc::new(hosts)))
        }

        fn children(&self) -> Vec<&Arc<dyn PhysicalExpr>> {
            Vec::new()
        }

        fn with_new_children(self: Arc<Self>, _: Vec<Arc<dyn PhysicalExpr>>) -> datafusion::common::Result<Arc<dyn PhysicalExpr>> {
            Ok(self)
        }

        fn fmt_sql(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            std::fmt::Display::fmt(self, f)
        }
    }

    /// An expression-derived Q28 key is evaluated once per live code at drain, never per
    /// row and never for dictionary entries no row references: three 1,500-row spans over
    /// 50 of a 200-entry dictionary's codes (NULL, empty, non-URL, and UTF-8 entries
    /// included) evaluate exactly 50 values past planning and merge to exact groups.
    ///
    /// # Errors
    ///
    /// Propagates a failed counter or borrowed-bucket flush.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or an assertion does not hold.
    #[test]
    fn derived_key_expression_evaluates_once_per_live_code() -> datafusion::common::Result<()> {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
        let evaluated = Arc::new(AtomicUsize::new(0));
        let expr: Arc<dyn PhysicalExpr> = Arc::new(CountingHostExpr(Arc::clone(&evaluated)));
        let shared = countwalk_shared(&pool, (LengthMetric::ByteLength, None), Some(expr), false);
        assert!(shared.layout.native_prefix_pattern.is_none(), "Arrow expression path");
        let planned = evaluated.load(Ordering::Relaxed);
        let vals = referer_dict(200, "a");
        let codes: Vec<u32> = (0..1_500_u32).map(|r| (r * 7 % 50) * 4 + 3).collect();
        let live = codes.iter().collect::<BTreeSet<_>>().len();
        assert_eq!(live, 50);
        let dict = dict_array(&vals);
        let (mut t1_buf, mut cw_buf) = (vec![0_u64; shared.t1_words], vec![0_u64; shared.cw_words]);
        let mut w = super::super::tests::open_cw_test_worker(&shared, &mut t1_buf, &mut cw_buf, &pool);
        for _ in 0..3 {
            consume(&mut w, &dict, &codes);
        }
        assert_eq!(evaluated.load(Ordering::Relaxed), planned, "counting evaluates nothing");
        assert_eq!(w.code_counter.live_len(), live);
        w.flush_pending_counter()?;
        assert_eq!(evaluated.load(Ordering::Relaxed) - planned, live, "one evaluation per live code");
        w.flush_active_borrowed()?;
        let got = merge_rows(w, &shared, &pool);
        let span = (&vals[..], &codes[..]);
        assert_rows(&got, &reference(&[span, span, span], 0));
        drop(shared);
        assert_eq!(pool.reserved(), 0);
        Ok(())
    }

    /// A Q27-shaped `GROUP BY referer` (no derived key, byte-length `AVG`) consumes each
    /// prepared dictionary span straight into CountWalk from fingerprints and byte
    /// lengths: no row reaches the local code counter, no dictionary string is resolved
    /// into the arena, and the merged groups stay exact.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or an assertion does not hold.
    #[test]
    fn q27_prepared_lane_counts_without_string_reconstruction() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
        let shared = countwalk_shared(&pool, (LengthMetric::ByteLength, None), None, false);
        let (vals, codes) = (referer_dict(300, "a"), scattered_codes(300, 5_000));
        let dict = dict_array(&vals);
        let (mut t1_buf, mut cw_buf) = (vec![0_u64; shared.t1_words], vec![0_u64; shared.cw_words]);
        let mut w = super::super::tests::open_cw_test_worker(&shared, &mut t1_buf, &mut cw_buf, &pool);
        consume(&mut w, &dict, &codes[..2_500]);
        consume(&mut w, &dict, &codes[2_500..]);
        assert!(w.code_counter.is_empty(), "the local code counter is bypassed");
        assert_eq!(w.chunk_scratch.arena_backing_bytes(), 0, "no string resolved");
        let got = merge_rows(w, &shared, &pool);
        assert_rows(&got, &reference_by(&[(&vals, &codes)], 0, |s| s));
        drop(shared);
        assert_eq!(pool.reserved(), 0);
    }

    /// A drain over a resident front-coded dictionary whose governed table another flight
    /// is building completes without waiting and builds nothing; the next query's dense
    /// drain publishes the table, and a fresh sparse query drains while it stays resident
    /// without charging the store again. Every query's groups are exact.
    ///
    /// # Errors
    ///
    /// Propagates fixture setup, drain, and borrowed-bucket flush failures.
    ///
    /// # Panics
    ///
    /// Panics if an assertion does not hold.
    #[test]
    fn governed_table_falls_back_during_a_build_then_serves_dense_and_sparse_queries() -> datafusion::common::Result<()> {
        let n = PERCODE_CODE_DOMAIN + 1;
        let (store, resources) = (FrontCodedFingerprintsStore::new(), OracleResources::for_test().metadata());
        let (vals, codes) = (sorted_referer_dict(n, "a"), scattered_codes(n, n));
        let (fp_entry, dict) = sorted_front_coded_dict(&entry_bytes(&vals), &store, &resources)?;
        let mut building = Some(hold_build(&fp_entry, Q28_DERIVED).ok_or_else(refused)?);
        let mut published = None;
        for (phase, sparse) in [("during a build", false), ("dense build", false), ("sparse reuse", true)] {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
            let mut hog = FusedReservation::new("hog", &pool);
            hog.sync_exact(if sparse { 128 << 20 } else { 0 })?;
            let shared = q28_shared(&pool, LengthMetric::ByteLength, None);
            let (mut t1_buf, mut cw_buf) = (vec![0_u64; shared.t1_words], vec![0_u64; shared.cw_words]);
            let mut w = super::super::tests::open_cw_test_worker(&shared, &mut t1_buf, &mut cw_buf, &pool);
            consume(&mut w, &dict, &codes);
            assert_eq!(w.code_counter.is_dense, !sparse, "{phase}");
            w.flush_pending_counter()?;
            w.flush_active_borrowed()?;
            assert_rows(&merge_rows(w, &shared, &pool), &reference(&[(&vals, &codes)], 0));
            if let Some(flight) = building.take() {
                assert!(!is_published(&fp_entry, Q28_DERIVED), "{phase}: nothing built beside the flight");
                drop(flight);
            } else {
                assert!(is_published(&fp_entry, Q28_DERIVED), "{phase}: the table is published");
                let published = *published.get_or_insert(store.resident_bytes());
                assert_eq!(store.resident_bytes(), published, "{phase}: no second build");
            }
            drop((shared, hog));
            assert_eq!(pool.reserved(), 0, "{phase}");
        }
        Ok(())
    }

    /// With store room for one derived-table build, a worker switching between two
    /// resident dictionaries releases the first table when its drain ends, so the second
    /// drain's build evicts it and publishes its own; both dictionaries' groups are exact.
    ///
    /// # Errors
    ///
    /// Propagates fixture setup, drain, and borrowed-bucket flush failures.
    ///
    /// # Panics
    ///
    /// Panics if an assertion does not hold.
    #[test]
    fn switching_dictionaries_evicts_the_released_governed_table() -> datafusion::common::Result<()> {
        let n = 2_000;
        let resources = OracleResources::for_test().metadata();
        let (vals_a, vals_b, codes) = (sorted_referer_dict(n, "a"), sorted_referer_dict(n, "b"), scattered_codes(n, 5_000));
        let probe = FrontCodedFingerprintsStore::new();
        let _probed = (sorted_front_coded_dict(&entry_bytes(&vals_a), &probe, &resources)?, sorted_front_coded_dict(&entry_bytes(&vals_b), &probe, &resources)?);
        let store = FrontCodedFingerprintsStore::with_limit(probe.resident_bytes() + one_build_bytes(n, 64, 256) + 4_096);
        let (_fp_a, dict_a) = sorted_front_coded_dict(&entry_bytes(&vals_a), &store, &resources)?;
        let (fp_b, dict_b) = sorted_front_coded_dict(&entry_bytes(&vals_b), &store, &resources)?;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
        let shared = q28_shared(&pool, LengthMetric::ByteLength, None);
        let (mut t1_buf, mut cw_buf) = (vec![0_u64; shared.t1_words], vec![0_u64; shared.cw_words]);
        let mut w = super::super::tests::open_cw_test_worker(&shared, &mut t1_buf, &mut cw_buf, &pool);
        consume(&mut w, &dict_a, &codes);
        consume(&mut w, &dict_b, &codes);
        w.flush_pending_counter()?;
        assert!(is_published(&fp_b, Q28_DERIVED), "the second drain published its table");
        w.flush_active_borrowed()?;
        let (a, b) = ((&vals_a[..], &codes[..]), (&vals_b[..], &codes[..]));
        assert_rows(&merge_rows(w, &shared, &pool), &reference(&[a, b], 0));
        drop(shared);
        assert_eq!(pool.reserved(), 0);
        Ok(())
    }

    /// A governed table marks an entry whose `char_length` faults (invalid UTF-8) instead
    /// of failing its build: a drain that never references the entry publishes the table,
    /// and the first drain that does raises the original error.
    ///
    /// # Errors
    ///
    /// Propagates fixture setup and clean drain failures.
    ///
    /// # Panics
    ///
    /// Panics if an assertion does not hold.
    #[test]
    fn governed_table_faults_only_when_a_live_row_references_the_entry() -> datafusion::common::Result<()> {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
        let shared = q28_shared(&pool, LengthMetric::CharLength, None);
        let (store, resources) = (FrontCodedFingerprintsStore::new(), OracleResources::for_test().metadata());
        let vals = sorted_referer_dict(64, "a");
        let mut bytes = entry_bytes(&vals);
        bytes[63] = Some(b"\xff://bad/");
        let (fp_entry, dict) = sorted_front_coded_dict(&bytes, &store, &resources)?;
        let clean: Vec<u32> = (0..640).map(|r| r % 64).filter(|&c| c != 63).collect();
        let (mut t1_buf, mut cw_buf) = (vec![0_u64; shared.t1_words], vec![0_u64; shared.cw_words]);
        let mut w = super::super::tests::open_cw_test_worker(&shared, &mut t1_buf, &mut cw_buf, &pool);
        consume(&mut w, &dict, &clean);
        w.flush_pending_counter()?;
        let char_length = DerivedDictSpec { length: DerivedLengthMetric::CharLength, ..Q28_DERIVED };
        assert!(is_published(&fp_entry, char_length), "the faulting entry did not fail the build");
        consume(&mut w, &dict, &[4, 63]);
        let err = w.flush_pending_counter().expect_err("invalid UTF-8");
        assert!(err.to_string().contains("invalid UTF-8 for char_length"), "{err}");
        w.clear_segment_derived_state();
        drop(w);
        drop(shared);
        assert_eq!(pool.reserved(), 0);
        Ok(())
    }
}
