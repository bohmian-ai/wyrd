//! Single-key code-domain folding for [`FrontLight`]: the per-window row
//! visit that counts a single key's codes ([`count_single_rows`]) and the
//! direct compact counted flush target ([`CompactCountTarget`]).

use datafusion::error::{DataFusionError, Result as DataFusionResult};

use tokio_util::sync::CancellationToken;
use vortex::encodings::fastlanes::TileValidity;

use super::{
    BlockSink, CodeRepresentative, CodeWindow, CompactCountWriter, SingleCodeIdentity,
    SingleCountTarget, poll_cancel_at,
};
use crate::storage::dictionary::key::KeyHash;

/// Visits every row of `window`'s single key with its selection and row
/// validity dispatched once per window, not per row: each row-valid row
/// calls `count(row, code)` once `code` is checked below `dict_len`, and each
/// row-level `NULL` is tallied. Dictionary-entry validity is left to the
/// flush, which folds a null entry's count into the `NULL` group once per
/// code. Returns `(counted, nulls)` rows.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or a code at or
/// past `dict_len`.
///
/// # Panics
///
/// Panics if a selected row or `window.bounds` lies outside the key's codes
/// or row mask.
pub(super) fn count_single_rows<C: Copy + Into<u32>>(
    window: &CodeWindow<'_, C>,
    dict_len: usize,
    cancel: Option<&CancellationToken>,
    mut count: impl FnMut(usize, u32),
) -> DataFusionResult<(u64, u64)> {
    let kw = &window.keys[0];
    let checked = |c: C| {
        let code: u32 = c.into();
        if code as usize >= dict_len {
            return Err(DataFusionError::Execution(format!(
                "dictionary code {code} exceeds dict_len {dict_len}"
            )));
        }
        Ok(code)
    };
    let rows = window.selection.map_or(window.bounds.len(), <[u32]>::len) as u64;
    let mut nulls = 0_u64;
    let codes = &kw.codes[window.bounds.clone()];
    match (window.selection, kw.validity) {
        (_, TileValidity::AllNull) => nulls = rows,
        (Some(sel), TileValidity::AllValid) => {
            for (idx, &raw) in sel.iter().enumerate() {
                poll_cancel_at(idx, cancel)?;
                count(raw as usize, checked(kw.codes[raw as usize])?);
            }
        }
        (Some(sel), TileValidity::Mask(mask)) => {
            for (idx, &raw) in sel.iter().enumerate() {
                poll_cancel_at(idx, cancel)?;
                let row = raw as usize;
                if mask[row] {
                    count(row, checked(kw.codes[row])?);
                } else {
                    nulls += 1;
                }
            }
        }
        (None, TileValidity::AllValid) => {
            for (idx, (row, &c)) in window.bounds.clone().zip(codes).enumerate() {
                poll_cancel_at(idx, cancel)?;
                count(row, checked(c)?);
            }
        }
        (None, TileValidity::Mask(mask)) => {
            let rows = window
                .bounds
                .clone()
                .zip(codes.iter().zip(&mask[window.bounds.clone()]));
            for (idx, (row, (&c, &valid))) in rows.enumerate() {
                poll_cancel_at(idx, cancel)?;
                if valid {
                    count(row, checked(c)?);
                } else {
                    nulls += 1;
                }
            }
        }
    }
    Ok((rows - nulls, nulls))
}

/// Direct compact counted single-key flush target: emits each valid code as
/// `[fp_lo, fp_hi, count, rep]` straight through [`CompactCountWriter::push`]
/// with zero intermediate staging. Null dictionary entries fold into
/// `null_count`.
pub(super) struct CompactCountTarget<'w, 'a, 'i, S> {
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
    pub(super) null_count: u64,
}

impl<'w, 'a, 'i, S: BlockSink> CompactCountTarget<'w, 'a, 'i, S> {
    /// Opens a direct compact target over `writer` for `(part_id, null_count)`.
    pub(super) const fn new(
        writer: CompactCountWriter<'w, 'a>,
        identity: &'i SingleCodeIdentity<'i>,
        sink: &'i mut S,
        cancel: Option<&'i CancellationToken>,
        (part_id, null_count): (u32, u64),
    ) -> Self {
        Self {
            writer,
            identity,
            sink,
            cancel,
            part_id,
            null_count,
        }
    }
}

impl<S: BlockSink> SingleCountTarget for CompactCountTarget<'_, '_, '_, S> {
    /// Prefetches the held-table home slot of `code` when `T1` still probes,
    /// skipping both the key hash and home prefetch in bypass; fingerprint
    /// prefetch at `i + 32` is issued by the count walk.
    #[inline]
    fn ahead(&self, code: usize) {
        self.writer.prefetch_home(|| {
            let [fp0, fp1] = self.identity.fp(code)?;
            Some(KeyHash::of(&[fp0, fp1]))
        });
    }

    /// Emits `code`'s `[fp_lo, fp_hi, count, rep]` record directly via
    /// [`CompactCountWriter::push`], or folds `count` into `null_count` for a
    /// null dictionary entry.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on a missing fingerprint or as
    /// [`CompactCountWriter::push`] does; a refused record is not written.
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use datafusion::error::{DataFusionError, Result as DataFusionResult};
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    use super::{BlockSink, CodeRepresentative, CompactCountTarget};
    use crate::engine::block_store::BlockStore;
    use crate::engine::front_light::{
        CodeFingerprints, CodeKeyWindow, CodeWindow, CompactCountWriter, DictEntryValidity,
        FrontCostFacts, FrontDecision, FrontLight, FrontPlan, RetainedKeyDict, SingleCodeIdentity,
        walk_single_counts,
    };
    use crate::engine::owner::PartitionInput as _;
    use crate::engine::t1::{MachineFacts, T1, T1Plan};
    use crate::engine::{RecordDesc, SlotKind};
    use crate::resources::memory::TrackedReservation;

    /// Test-only wrapper forwarding `ahead` and `emit` to [`CompactCountTarget`]
    /// while verifying `writer.ops()` advances immediately on every accepted
    /// emission.
    struct ObservingCompactTarget<'w, 'a, 'i, S> {
        inner: CompactCountTarget<'w, 'a, 'i, S>,
        emitted: usize,
    }

    impl<S: BlockSink> super::super::SingleCountTarget for ObservingCompactTarget<'_, '_, '_, S> {
        fn ahead(&self, code: usize) {
            self.inner.ahead(code);
        }

        fn emit(&mut self, code: u32, count: u64) -> DataFusionResult<()> {
            self.inner.emit(code, count)?;
            self.emitted += 1;
            assert_eq!(
                self.inner.writer.ops(),
                self.emitted,
                "writer must advance immediately on every accepted emission, code={code}"
            );
            Ok(())
        }
    }

    /// Direct compact conversion emits exactly one writer push per valid
    /// occupied code (zero staging), prefetches held-table homes at `i + 16`
    /// while probing, stops prefetching on mid-walk bypass transition, and
    /// skips home prefetch completely when `T1` starts in bypass; every
    /// code's exact count and representative reach `T1`.
    ///
    /// # Panics
    ///
    /// Panics if the writer operation count, bypass transition, prefetch
    /// count, or stored records differ from the expectation.
    ///
    /// # Errors
    ///
    /// Propagates a setup, consume, walk, or visit failure.
    #[test]
    fn compact_flush_emits_directly_held_and_bypass() -> Result<(), DataFusionError> {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let desc =
            RecordDesc::try_new(2, 2, &[SlotKind::Count, SlotKind::MinCode], Some(0), false)?;
        let cost = FrontCostFacts::reference();
        let plan = FrontPlan::single_str(desc.clone(), 0, Some(1), None, false, 512, cost)?;
        let held_plan = T1Plan {
            machine: MachineFacts::reference(),
            pinned_partition_bits: Some(3),
            groups: 512,
            ..T1Plan::default()
        };
        let bypass_plan = crate::engine::t1::tests::bypass_plan_8_parts();
        for (n, t1_plan, want_bypass, already_bypass) in [
            (20_u32, held_plan, false, false),
            (20_000, held_plan, true, false),
            (20, bypass_plan, true, true),
        ] {
            let fps: Arc<[[u64; 2]]> = (0..u64::from(n))
                .map(|c| [c.wrapping_mul(0x9e37_79b9_7f4a_7c15), c])
                .collect();
            let codes: Vec<u32> = (0..n).collect();
            let kw = CodeKeyWindow {
                codes: &codes,
                validity: vortex::encodings::fastlanes::TileValidity::AllValid,
                dict_len: n as usize,
                dict_id: 1,
                dict_validity: DictEntryValidity::AllValid,
                fingerprints: CodeFingerprints::ArcSlice(Arc::clone(&fps)),
            };
            let win = CodeWindow {
                part_id: 0,
                claim_rows: u64::from(n),
                window_rows: u64::from(n),
                bounds: 0..n as usize,
                selection: None,
                keys: std::slice::from_ref(&kw),
            };
            let mut t1_buf = vec![0_u64; 4_096];
            let mut t1 = T1::try_open(&mut t1_buf, &desc, t1_plan)?;
            let mut store = BlockStore::new(8, 4, TrackedReservation::new("fold_direct", &pool))?;
            let words = plan
                .single_claim_words(u64::from(n), u64::from(n), n as usize)
                .ok_or_else(|| DataFusionError::Internal("claim words".to_owned()))?;
            let mut storage = vec![0_u64; words];
            let mut fl = FrontLight::try_open(&mut storage, plan.clone())?;
            assert_eq!(
                fl.consume(win, &mut t1, &mut store)?,
                FrontDecision::Consumed
            );
            let bound = fl
                .bound
                .as_ref()
                .ok_or_else(|| DataFusionError::Internal("expected bound part".to_owned()))?;
            let key: &RetainedKeyDict = bound.keys[0]
                .as_ref()
                .ok_or_else(|| DataFusionError::Internal("expected bound key".to_owned()))?;
            let identity = SingleCodeIdentity::new(key);
            let writer = CompactCountWriter::open(&mut t1);
            let mut target = ObservingCompactTarget {
                inner: CompactCountTarget::new(writer, &identity, &mut store, None, (0, 0)),
                emitted: 0,
            };
            walk_single_counts(fl.storage.words(), bound, &plan, &identity, &mut target)?;
            assert_eq!(target.inner.writer.ops(), n as usize, "n={n}");
            assert_eq!(target.inner.writer.is_bypass(), want_bypass, "n={n}");
            drop(target);
            let prefetches = t1.prefetch_home_calls();
            if already_bypass {
                assert_eq!(prefetches, 0, "bypass must skip home prefetch");
            } else if want_bypass {
                assert!(
                    prefetches > 0 && prefetches < (n as usize) - 16,
                    "expected mid-walk bypass to stop prefetches, got {prefetches} for n={n}"
                );
            } else {
                assert_eq!(prefetches, (n as usize) - 16, "held prefetch count n={n}");
            }
            t1.finish(&mut store)?;
            let mut total = 0;
            for part in 0..8 {
                store.visit_partition(part, &mut |words| {
                    total += words.as_chunks::<4>().0.iter().map(|r| r[2]).sum::<u64>();
                    Ok(std::ops::ControlFlow::Continue(()))
                })?;
            }
            assert_eq!(total, u64::from(n), "n={n}");
        }
        Ok(())
    }

    /// Sink forwarding blocks to `store`, refusing the `fail_at`-th block
    /// while `armed`.
    struct FlakyStore {
        /// Store receiving every accepted block.
        store: BlockStore,
        /// Blocks accepted so far.
        blocks: usize,
        /// `0`-based index of the block refused while `armed`.
        fail_at: usize,
        /// Whether the refusal at `fail_at` is active.
        armed: bool,
    }

    impl BlockSink for FlakyStore {
        /// Forwards the block to [`Self::store`] unless the armed refusal
        /// matches the next block index.
        ///
        /// # Errors
        ///
        /// Returns [`DataFusionError::ResourcesExhausted`] for the
        /// `fail_at`-th block while `armed`, or as the store does.
        fn flush_block(
            &mut self,
            part: u32,
            records: &[u64],
            count: usize,
        ) -> DataFusionResult<()> {
            if self.armed && self.blocks == self.fail_at {
                return Err(DataFusionError::ResourcesExhausted("refused".to_owned()));
            }
            self.blocks += 1;
            self.store.flush_block(part, records, count)
        }
    }

    /// A sink refusal partway through a direct conversion keeps `self.bound`
    /// and every unaccepted counter intact while zeroing only accepted codes;
    /// retrying `flush_bound` once healed delivers every code exactly once
    /// with its exact count and representative.
    ///
    /// # Panics
    ///
    /// Panics if the refusal does not land mid-run, the binding is lost, or
    /// any code is missing, duplicated, or carries a wrong count or
    /// representative.
    ///
    /// # Errors
    ///
    /// Propagates a setup, healed flush, or visit failure.
    #[test]
    fn compact_flush_refused_mid_run_retries_exactly_once() -> Result<(), DataFusionError> {
        let n = 20_000_u32;
        let rec = |c: u32| {
            let rep = CodeRepresentative::new(2, c).word();
            let c = u64::from(c);
            [c.wrapping_mul(0x9e37_79b9_7f4a_7c15), c, c % 7 + 1, rep]
        };
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let desc =
            RecordDesc::try_new(2, 2, &[SlotKind::Count, SlotKind::MinCode], Some(0), false)?;
        let cost = FrontCostFacts::reference();
        let plan = FrontPlan::single_str(desc.clone(), 0, Some(1), None, false, 512, cost)?;
        let fps: Arc<[[u64; 2]]> = (0..n).map(|c| [rec(c)[0], rec(c)[1]]).collect();
        let mut codes = Vec::new();
        for c in 0..n {
            let count = usize::try_from(rec(c)[2])
                .map_err(|_| DataFusionError::Internal("count fits usize".to_owned()))?;
            codes.extend(std::iter::repeat_n(c, count));
        }
        let kw = CodeKeyWindow {
            codes: &codes,
            validity: vortex::encodings::fastlanes::TileValidity::AllValid,
            dict_len: n as usize,
            dict_id: 1,
            dict_validity: DictEntryValidity::AllValid,
            fingerprints: CodeFingerprints::ArcSlice(Arc::clone(&fps)),
        };
        let win = CodeWindow {
            part_id: 2,
            claim_rows: codes.len() as u64,
            window_rows: codes.len() as u64,
            bounds: 0..codes.len(),
            selection: None,
            keys: std::slice::from_ref(&kw),
        };
        let t1_plan = T1Plan {
            machine: MachineFacts::reference(),
            pinned_partition_bits: Some(3),
            groups: 512,
            ..T1Plan::default()
        };
        let mut t1_buf = vec![0_u64; 4_096];
        let mut t1 = T1::try_open(&mut t1_buf, &desc, t1_plan)?;
        let store = BlockStore::new(8, 4, TrackedReservation::new("fold_retry", &pool))?;
        let mut sink = FlakyStore {
            store,
            blocks: 0,
            fail_at: 3,
            armed: true,
        };
        let words = plan
            .single_claim_words(codes.len() as u64, codes.len() as u64, n as usize)
            .ok_or_else(|| DataFusionError::Internal("claim words".to_owned()))?;
        let mut storage = vec![0_u64; words];
        let mut fl = FrontLight::try_open(&mut storage, plan)?;
        assert_eq!(
            fl.consume(win, &mut t1, &mut sink)?,
            FrontDecision::Consumed
        );
        let err = fl.flush_bound(&mut t1, &mut sink);
        assert!(matches!(err, Err(DataFusionError::ResourcesExhausted(_))));
        assert!(fl.bound.is_some(), "refusal must retain bound part");
        let zeroed = (0..n as usize)
            .filter(|&c| T1::read_u32(fl.storage.words(), 0, c) == 0)
            .count();
        assert!(
            zeroed > 0 && zeroed < n as usize,
            "expected partial progress before refusal, zeroed={zeroed}"
        );
        sink.armed = false;
        fl.flush_bound(&mut t1, &mut sink)?;
        assert!(fl.bound.is_none(), "healed flush clears bound part");
        fl.finish(&mut t1, &mut sink)?;
        t1.finish(&mut sink)?;
        let mut got = Vec::new();
        for part in 0..8 {
            sink.store.visit_partition(part, &mut |words| {
                got.extend_from_slice(words.as_chunks::<4>().0);
                Ok(std::ops::ControlFlow::Continue(()))
            })?;
        }
        got.sort_unstable_by_key(|r| r[1]);
        assert_eq!(got, (0..n).map(rec).collect::<Vec<_>>());
        Ok(())
    }

    /// Retrying a nullable single-key conversion after a sink refusal mid-walk
    /// (after a null dictionary entry was folded) and after a refusal on the
    /// final `NULL` group emission delivers every valid code and the single
    /// `NULL` group exactly once with no lost or duplicated counts.
    ///
    /// # Errors
    ///
    /// Propagates unexpected setup, flush, or visit failures.
    ///
    /// # Panics
    ///
    /// Panics if any valid count, null count, or representative differs.
    #[test]
    fn nullable_conversion_retry_preserves_null_count_and_bound() -> Result<(), DataFusionError> {
        use vortex::buffer::BitBuffer;
        let n = 1_024_u32;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let desc = RecordDesc::try_new(3, 2, &[SlotKind::Count, SlotKind::MinCode], Some(0), true)?;
        let cost = FrontCostFacts::reference();
        let plan = FrontPlan::single_str(desc.clone(), 0, Some(1), None, true, 512, cost)?;
        let fps: Arc<[[u64; 2]]> = (0..u64::from(n))
            .map(|c| [c.wrapping_mul(0x9e37_79b9_7f4a_7c15), c + 1])
            .collect();
        // Entries 0..4 are dictionary NULLs; row 0 is also a row-level NULL.
        let dict_bits = BitBuffer::from_iter((0..n).map(|c| c >= 4));
        let codes: Vec<u32> = (0..n).collect();
        let row_mask: Vec<bool> = (0..n).map(|c| c != 5).collect();
        let kw = CodeKeyWindow {
            codes: &codes,
            validity: vortex::encodings::fastlanes::TileValidity::Mask(&row_mask),
            dict_len: n as usize,
            dict_id: 9,
            dict_validity: DictEntryValidity::Bits(dict_bits),
            fingerprints: CodeFingerprints::ArcSlice(Arc::clone(&fps)),
        };
        let win = CodeWindow {
            part_id: 7,
            claim_rows: u64::from(n),
            window_rows: u64::from(n),
            bounds: 0..n as usize,
            selection: None,
            keys: std::slice::from_ref(&kw),
        };
        let words = FrontPlan::workspace_geometry(n as usize, false)
            .ok_or_else(|| DataFusionError::Internal("geo".to_owned()))?
            .3;
        let mut storage = vec![0_u64; words];
        let mut t1_buf = vec![0_u64; 2_048];
        let t1_plan = T1Plan {
            machine: MachineFacts::reference(),
            pinned_partition_bits: Some(3),
            groups: 16,
            ..T1Plan::default()
        };
        let mut t1 = T1::try_open(&mut t1_buf, &desc, t1_plan)?;
        let store = BlockStore::new(8, desc.words, TrackedReservation::new("null_retry", &pool))?;
        let mut sink = FlakyStore {
            store,
            blocks: 0,
            fail_at: 2,
            armed: true,
        };
        let mut fl = FrontLight::try_open(&mut storage, plan)?;
        assert_eq!(
            fl.consume(win, &mut t1, &mut sink)?,
            FrontDecision::Consumed
        );
        // First refusal lands mid-walk after dict NULL entries 0..4 were folded.
        let err = fl.flush_bound(&mut t1, &mut sink);
        assert!(matches!(err, Err(DataFusionError::ResourcesExhausted(_))));
        assert!(fl.bound.is_some());
        assert_eq!(
            fl.bound.as_ref().map(|b| b.null_count),
            Some(5),
            "1 row NULL + 4 folded dict NULLs must persist across retry"
        );
        sink.armed = false;
        fl.flush_bound(&mut t1, &mut sink)?;
        assert!(fl.bound.is_none());
        fl.finish(&mut t1, &mut sink)?;
        t1.finish(&mut sink)?;
        let mut valid_rows = 0_u64;
        let mut null_rows = 0_u64;
        let mut seen_valid = 0_usize;
        let count_off = desc.slots[0].offset;
        let rec_words = desc.words;
        for part in 0..8 {
            sink.store.visit_partition(part, &mut |words| {
                for r in words.chunks_exact(rec_words) {
                    if r[2] == 1 {
                        null_rows += r[count_off];
                    } else {
                        valid_rows += r[count_off];
                        seen_valid += 1;
                    }
                }
                Ok(std::ops::ControlFlow::Continue(()))
            })?;
        }
        assert_eq!(
            (null_rows, valid_rows, seen_valid),
            (5, u64::from(n) - 5, n as usize - 5)
        );
        Ok(())
    }

    /// Retrying a nullable single-key conversion after a sink refusal on the
    /// terminal `NULL` group emission (after all valid codes were accepted and
    /// zeroed) keeps `bound.null_count` intact and delivers the single `NULL`
    /// group and every valid code exactly once without re-emitting valid rows.
    ///
    /// # Errors
    ///
    /// Propagates unexpected setup, flush, or visit failures.
    ///
    /// # Panics
    ///
    /// Panics if valid counters are non-zero after mid-walk completion, null
    /// count is lost, or final counts/representatives differ.
    #[test]
    fn nullable_terminal_null_retry_emits_each_group_once() -> Result<(), DataFusionError> {
        use vortex::buffer::BitBuffer;
        let n = 1_024_u32;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let desc = RecordDesc::try_new(3, 2, &[SlotKind::Count, SlotKind::MinCode], Some(0), true)?;
        let cost = FrontCostFacts::reference();
        let plan = FrontPlan::single_str(desc.clone(), 0, Some(1), None, true, 512, cost)?;
        let fps: Arc<[[u64; 2]]> = (0..u64::from(n))
            .map(|c| [c.wrapping_mul(0x9e37_79b9_7f4a_7c15), c + 1])
            .collect();
        let dict_bits = BitBuffer::from_iter((0..n).map(|c| c >= 4));
        let codes: Vec<u32> = (0..n).collect();
        let row_mask: Vec<bool> = (0..n).map(|c| c != 5).collect();
        let kw = CodeKeyWindow {
            codes: &codes,
            validity: vortex::encodings::fastlanes::TileValidity::Mask(&row_mask),
            dict_len: n as usize,
            dict_id: 10,
            dict_validity: DictEntryValidity::Bits(dict_bits),
            fingerprints: CodeFingerprints::ArcSlice(Arc::clone(&fps)),
        };
        let win = CodeWindow {
            part_id: 7,
            claim_rows: u64::from(n),
            window_rows: u64::from(n),
            bounds: 0..n as usize,
            selection: None,
            keys: std::slice::from_ref(&kw),
        };
        let words = FrontPlan::workspace_geometry(n as usize, false)
            .ok_or_else(|| DataFusionError::Internal("geo".to_owned()))?
            .3;
        let mut storage = vec![0_u64; words];
        let mut t1_buf = vec![0_u64; 1_024];
        let t1_plan = T1Plan {
            machine: MachineFacts::reference(),
            pinned_partition_bits: Some(3),
            groups: 16,
            ..T1Plan::default()
        };
        let (mut probe_fl, probe_t1, mut probe_sink) = {
            let mut probe_fl = FrontLight::try_open(&mut storage, plan.clone())?;
            let mut probe_t1 = T1::try_open(&mut t1_buf, &desc, t1_plan)?;
            let probe_store = BlockStore::new(8, desc.words, TrackedReservation::new("p", &pool))?;
            let mut probe_sink = FlakyStore {
                store: probe_store,
                blocks: 0,
                fail_at: usize::MAX,
                armed: false,
            };
            assert_eq!(
                probe_fl.consume(win, &mut probe_t1, &mut probe_sink)?,
                FrontDecision::Consumed
            );
            let bound = probe_fl
                .bound
                .as_mut()
                .ok_or_else(|| DataFusionError::Internal("bound".to_owned()))?;
            let id = SingleCodeIdentity::new(
                bound.keys[0]
                    .as_ref()
                    .ok_or_else(|| DataFusionError::Internal("key".to_owned()))?,
            );
            let mut rec = [0_u64; 64];
            let mut target = super::super::SingleEmitTarget {
                emit: super::super::EmitTarget {
                    plan: &plan,
                    producer: probe_t1.writer(None),
                    sink: &mut probe_sink,
                    rec: &mut rec,
                },
                identity: &id,
                part_id: bound.part_id,
                null_count: bound.null_count,
            };
            walk_single_counts(probe_fl.storage.words(), bound, &plan, &id, &mut target)?;
            bound.null_count = target.null_count;
            (probe_fl, probe_t1, probe_sink)
        };
        let bound = probe_fl
            .bound
            .as_ref()
            .ok_or_else(|| DataFusionError::Internal("bound".to_owned()))?;
        assert_eq!(bound.null_count, 5);
        assert!(
            (0..n as usize).all(|c| T1::read_u32(probe_fl.storage.words(), 0, c) == 0),
            "all valid codes must already be zeroed"
        );
        retry_terminal_null_flush(
            &mut probe_fl,
            probe_t1,
            &mut probe_sink,
            &desc,
            &fps,
            n,
            &pool,
        )?;
        Ok(())
    }

    /// Fills a bypass `T1` pool to refusal, asserts terminal `NULL` emission
    /// keeps `bound.null_count` intact across refusal, retries after healing,
    /// and verifies every healed valid record and the single `[0, 0, 1]`
    /// terminal `NULL` record with count `5` and `MINCODE_NONE`.
    ///
    /// # Errors
    ///
    /// Propagates unexpected `T1` or `BlockStore` failures.
    ///
    /// # Panics
    ///
    /// Panics if the bypass pool does not fill or healed records diverge.
    fn retry_terminal_null_flush(
        fl: &mut FrontLight<'_>,
        probe_t1: T1<'_>,
        probe_sink: &mut FlakyStore,
        desc: &RecordDesc,
        fps: &[[u64; 2]],
        n: u32,
        pool: &Arc<dyn MemoryPool>,
    ) -> Result<(), DataFusionError> {
        let mut bypass_buf = vec![0_u64; 1_024];
        let mut bypass_t1 = T1::try_open(
            &mut bypass_buf,
            desc,
            crate::engine::t1::tests::bypass_plan_8_parts(),
        )?;
        let mut null_store = FlakyStore {
            store: BlockStore::new(8, desc.words, TrackedReservation::new("nr", pool))?,
            blocks: 0,
            fail_at: 0,
            armed: true,
        };
        let mut filler = [0_u64; 64];
        let mut filled = false;
        // Match [0, 0, 1]'s 2-word route prefix so the terminal NULL record hits the full block.
        filler[0] = 0;
        filler[1] = 0;
        filler[2] = 0;
        filler[desc.slots[0].offset] = 1;
        for _ in 0..10_000 {
            if bypass_t1
                .push_cancellable(&filler[..desc.words], &mut null_store, None)
                .is_err()
            {
                filled = true;
                break;
            }
        }
        assert!(
            filled,
            "bypass pool must fill to force terminal NULL refusal"
        );
        let err = fl.flush_bound(&mut bypass_t1, &mut null_store);
        assert!(matches!(err, Err(DataFusionError::ResourcesExhausted(_))));
        assert!(fl.bound.is_some());
        assert_eq!(fl.bound.as_ref().map(|b| b.null_count), Some(5));
        null_store.armed = false;
        fl.flush_bound(&mut bypass_t1, &mut null_store)?;
        assert!(fl.bound.is_none());
        bypass_t1.finish(&mut null_store)?;
        probe_t1.finish(probe_sink)?;
        let (count_off, rep_off, rec_words) =
            (desc.slots[0].offset, desc.slots[1].offset, desc.words);
        let mut got_valid = std::collections::BTreeMap::new();
        let mut null_records = Vec::new();
        for part in 0..8 {
            probe_sink.store.visit_partition(part, &mut |words| {
                for r in words.chunks_exact(rec_words) {
                    assert_eq!(r[2], 0, "valid walk must emit no NULL record");
                    assert!(
                        got_valid
                            .insert([r[0], r[1]], (r[count_off], r[rep_off]))
                            .is_none()
                    );
                }
                Ok(std::ops::ControlFlow::Continue(()))
            })?;
            null_store.store.visit_partition(part, &mut |words| {
                for r in words.chunks_exact(rec_words) {
                    if r[2] == 1 {
                        null_records.push(([r[0], r[1], r[2]], r[count_off], r[rep_off]));
                    }
                }
                Ok(std::ops::ControlFlow::Continue(()))
            })?;
        }
        assert_eq!(
            null_records,
            vec![([0, 0, 1], 5, crate::engine::MINCODE_NONE)],
            "healed terminal NULL must emit exactly one [0, 0, 1] record with count=5 and MINCODE_NONE"
        );
        assert_eq!(got_valid.len(), (n as usize) - 5);
        for c in 4..n {
            if c == 5 {
                assert!(!got_valid.contains_key(&fps[c as usize]));
            } else {
                assert_eq!(
                    got_valid.get(&fps[c as usize]),
                    Some(&(1, CodeRepresentative::new(7, c).word())),
                    "healed valid code {c}"
                );
            }
        }
        Ok(())
    }

    /// Verifies exact single-key overrun geometry and zero-allocation compact
    /// conversion (with allocation positive control and zero redundant
    /// fingerprint decodes) for `ncodes` with repeated final code.
    ///
    /// # Panics
    ///
    /// Panics if allocation positive control fails, conversion allocates,
    /// redundant fingerprint decoding fires, or final counts/representatives
    /// differ.
    fn assert_overrun_cardinality(ncodes: usize, pool: &Arc<dyn MemoryPool>, t1_buf: &mut [u64]) {
        use crate::engine::front_light::tests::{
            make_fps, open_bypass_t1_and_store, valid_kw, whole_window,
        };
        use crate::fused::test_support::count_thread_allocations;

        let desc = RecordDesc::try_new(2, 2, &[SlotKind::Count, SlotKind::MinCode], Some(0), false)
            .expect("compact desc");
        let plan = FrontPlan::single_str(
            desc.clone(),
            0,
            Some(1),
            None,
            false,
            512,
            FrontCostFacts::reference(),
        )
        .expect("compact plan");
        assert!(plan.is_compact_counted());
        let last = u32::try_from(ncodes - 1).expect("u32");
        let codes: Vec<u32> = (0..=last).chain([last, last, last]).collect();
        let fw = plan
            .cost
            .ways_eligible(1, codes.len() as u64, ncodes, plan.groups);
        let words = FrontPlan::workspace_geometry(ncodes, fw).expect("geo").3;
        let (mut t1, mut store) = open_bypass_t1_and_store(t1_buf, &desc, pool);
        let mut storage = vec![0_u64; words];
        let fps = make_fps(ncodes, 101 + ncodes as u64);
        let kw = valid_kw(&codes, ncodes, 1, &fps);
        let win = whole_window(3, codes.len() as u64, &kw);
        let ((), allocs) = {
            let mut fl = FrontLight::try_open(&mut storage, plan.clone()).expect("open");
            count_thread_allocations(|| {
                assert_eq!(
                    fl.consume(win, &mut t1, &mut store).expect("c"),
                    FrontDecision::Consumed
                );
                if !fw {
                    assert_eq!(fl.bound.as_ref().expect("bound").touched_len, ncodes);
                }
                fl.finish(&mut t1, &mut store).expect("finish");
            })
        };
        assert_eq!(allocs, 0, "compact ncodes={ncodes}");
        t1.finish(&mut store).expect("t1 finish");
        let mut folded = std::collections::BTreeMap::new();
        for part in 0..8 {
            store
                .visit_partition(part, &mut |words| {
                    for &[fp0, fp1, count, rep] in words.as_chunks::<4>().0 {
                        assert!(folded.insert([fp0, fp1], (count, rep)).is_none());
                    }
                    Ok(std::ops::ControlFlow::Continue(()))
                })
                .expect("visit compact");
        }
        assert_eq!(folded.len(), ncodes, "ncodes={ncodes}");
        for c in 0..=last {
            let want = if c == last { 4 } else { 1 };
            assert_eq!(
                folded.get(&fps[c as usize]),
                Some(&(want, CodeRepresentative::new(3, c).word()))
            );
        }
    }

    /// Verifies zero redundant fingerprint decoding and a working allocation
    /// positive control on compact conversion using the production
    /// front-coded fingerprint binding.
    ///
    /// # Panics
    ///
    /// Panics if positive control fails to allocate, conversion allocates, or
    /// any dictionary entry string is decoded during conversion.
    fn assert_compact_zero_fp_decode_and_pos_control(
        pool: &Arc<dyn MemoryPool>,
        t1_buf: &mut [u64],
    ) {
        use crate::engine::front_light::tests::{
            build_prod_fp_binding_and_entry, open_bypass_t1_and_store,
        };
        use crate::fused::test_support::count_thread_allocations;

        let (binding, entry, _fc_pool, _fc_cache) = build_prod_fp_binding_and_entry();
        let desc = RecordDesc::try_new(2, 2, &[SlotKind::Count, SlotKind::MinCode], Some(0), false)
            .expect("compact desc");
        let plan = FrontPlan::single_str(
            desc.clone(),
            0,
            Some(1),
            None,
            false,
            512,
            FrontCostFacts::reference(),
        )
        .expect("compact plan");
        let codes: Vec<u32> = (0..256_u32).map(|i| i % 32).collect();
        for inject_alloc in [true, false] {
            entry.reset_resolve_block_calls();
            let (mut t1, mut store) = open_bypass_t1_and_store(t1_buf, &desc, pool);
            let mut storage = vec![0_u64; 4_097];
            let kw = CodeKeyWindow {
                codes: &codes,
                validity: vortex::encodings::fastlanes::TileValidity::AllValid,
                dict_len: 64,
                dict_id: 1,
                dict_validity: DictEntryValidity::AllValid,
                fingerprints: CodeFingerprints::Binding(Arc::clone(&binding)),
            };
            let win = CodeWindow {
                part_id: 0,
                claim_rows: 256,
                window_rows: 256,
                bounds: 0..256,
                selection: None,
                keys: std::slice::from_ref(&kw),
            };
            let mut fl = FrontLight::try_open(&mut storage, plan.clone()).expect("open");
            let ((), allocs) = count_thread_allocations(|| {
                if inject_alloc {
                    std::hint::black_box(Box::new([1_u64, 2, 3, 4]));
                }
                assert_eq!(
                    fl.consume(win, &mut t1, &mut store).expect("consume"),
                    FrontDecision::Consumed
                );
                fl.finish(&mut t1, &mut store).expect("finish");
            });
            if inject_alloc {
                assert!(allocs > 0, "allocation positive control failed");
            } else {
                assert_eq!(allocs, 0, "compact conversion must not allocate");
            }
            assert_eq!(
                entry.resolve_block_calls(),
                0,
                "compact conversion must not decode or recompute fingerprints"
            );
            t1.finish(&mut store).expect("t1 finish");
            assert_eq!(store.total_records(), 32);
        }
    }

    /// Verifies `1_048_576`-code overrun safety (including the repeated final
    /// code's exact count of `3` and representative) and claim-local
    /// part-change conversion before binding the next part.
    ///
    /// # Panics
    ///
    /// Panics if touched count, record count, repeated final code's exact
    /// count/representative, or part-change conversion differ.
    fn assert_max_overrun_and_part_change(
        desc: &RecordDesc,
        plan: &FrontPlan,
        pool: &Arc<dyn MemoryPool>,
        t1_buf: &mut [u64],
    ) {
        use crate::engine::front_light::LIGHT_MAX_CODES;
        use crate::engine::front_light::tests::{
            make_fps, open_bypass_t1_and_store, valid_kw, whole_window,
        };

        let n_max = LIGHT_MAX_CODES;
        let mut storage = vec![0_u64; FrontPlan::workspace_geometry(n_max, false).expect("g").3];
        let fps = make_fps(n_max, 909);
        let last_max = u32::try_from(n_max - 1).expect("u32");
        let mut fl = FrontLight::try_open(&mut storage, plan.clone()).expect("open max");
        let (mut t1, mut store) = open_bypass_t1_and_store(t1_buf, desc, pool);
        let full_codes: Vec<u32> = (0..=last_max).collect();
        let repeat_last = [last_max, last_max];
        let (kw1, kw2) = (
            valid_kw(&full_codes, n_max, 7, &fps),
            valid_kw(&repeat_last, n_max, 7, &fps),
        );
        assert_eq!(
            fl.consume(whole_window(0, n_max as u64, &kw1), &mut t1, &mut store)
                .expect("f"),
            FrontDecision::Consumed
        );
        assert_eq!(
            fl.consume(whole_window(0, n_max as u64, &kw2), &mut t1, &mut store)
                .expect("o"),
            FrontDecision::Consumed
        );
        assert_eq!(fl.bound.as_ref().expect("bound").touched_len, n_max);
        let small_fps = make_fps(16, 44);
        let kw_p1 = valid_kw(&[2, 5, 2], 16, 8, &small_fps);
        assert_eq!(
            fl.consume(whole_window(1, 16, &kw_p1), &mut t1, &mut store)
                .expect("p1"),
            FrontDecision::Consumed
        );
        assert_eq!(fl.bound.as_ref().expect("p1").part_id, 1);
        fl.finish(&mut t1, &mut store).expect("fl finish");
        t1.finish(&mut store).expect("t1 finish");
        assert_eq!(store.total_records(), n_max + 2);
        let target_fp = fps[last_max as usize];
        let want_rep = CodeRepresentative::new(0, last_max).word();
        let (mut last_count, mut last_rep) = (0_u64, None);
        let (count_off, rep_off) = (desc.slots[0].offset, desc.slots[1].offset);
        for part in 0..8 {
            store
                .visit_partition(part, &mut |words| {
                    for r in words.chunks_exact(desc.words) {
                        if r[0] == target_fp[0] && r[1] == target_fp[1] && r[2] == 0 {
                            last_count += r[count_off];
                            last_rep = Some(r[rep_off]);
                        }
                    }
                    Ok(std::ops::ControlFlow::Continue(()))
                })
                .expect("visit");
        }
        assert_eq!(
            (last_count, last_rep),
            (3, Some(want_rep)),
            "max-domain repeated final code must emit count=3 and exact rep"
        );
    }

    /// Verifies compact retry preservation, 4-way capacity lane stride, 4-way
    /// mid-conversion refusal retry with exact records, and streaming
    /// `100_000_000` rows through 4-way `FrontLight` conversion.
    ///
    /// # Panics
    ///
    /// Panics if retry loses or duplicates counts, lane stride differs from
    /// rounded capacity, or exact final counts and representatives differ.
    fn assert_retry_and_four_way_stride(
        desc: &RecordDesc,
        plan: &FrontPlan,
        pool: &Arc<dyn MemoryPool>,
        t1_buf: &mut [u64],
    ) {
        use crate::engine::front_light::tests::{
            make_fps, open_bypass_t1_and_store, valid_kw, whole_window,
        };

        // 4-way mid-conversion refusal retry across compact layout.
        let cd = RecordDesc::try_new(2, 2, &[SlotKind::Count, SlotKind::MinCode], Some(0), false)
            .expect("cd");
        let cp = FrontPlan::single_str(
            cd.clone(),
            0,
            Some(1),
            None,
            false,
            1_024,
            FrontCostFacts::reference(),
        )
        .expect("cp");
        let n4 = 256_u32;
        let mut fl4_buf = vec![0_u64; FrontPlan::workspace_geometry(1_024, true).expect("4w").3];
        let mut rbuf = vec![0_u64; 1_024];
        let (f4_fps, chunk) = (
            make_fps(n4 as usize, 77),
            (0..1_024_u32).map(|i| i % n4).collect::<Vec<_>>(),
        );
        let kw4 = valid_kw(&chunk, n4 as usize, 12, &f4_fps);
        let (mut fl4, (mut rt1, rstore)) = (
            FrontLight::try_open(&mut fl4_buf, cp).expect("4w"),
            open_bypass_t1_and_store(&mut rbuf, &cd, pool),
        );
        let mut flaky = FlakyStore {
            store: rstore,
            blocks: 0,
            fail_at: 0,
            armed: true,
        };
        for _ in 0..4 {
            assert_eq!(
                fl4.consume(whole_window(5, 4_096, &kw4), &mut rt1, &mut flaky)
                    .expect("4w"),
                FrontDecision::Consumed
            );
        }
        let b4 = fl4.bound.as_ref().expect("b");
        assert_eq!((b4.capacity, b4.four_way), (1_024, true));
        for lane in 0..4_usize {
            for c in 0..n4 as usize {
                let want = if c % 4 == lane { 16 } else { 0 };
                assert_eq!(
                    T1::read_u32(fl4.storage.words(), 0, lane * 1_024 + c),
                    want,
                    "lane={lane} code={c}"
                );
            }
        }
        // First block flush fails mid-walk inside 4-way conversion; retry emits exact 256 records.
        assert!(matches!(
            fl4.flush_bound(&mut rt1, &mut flaky),
            Err(DataFusionError::ResourcesExhausted(_))
        ));
        assert!(fl4.bound.is_some(), "4-way refusal must retain bound part");
        let zeroed_4w = (0..n4 as usize)
            .filter(|&c| (0..4).all(|l| T1::read_u32(fl4.storage.words(), 0, l * 1_024 + c) == 0))
            .count();
        assert!(
            zeroed_4w > 0 && zeroed_4w < n4 as usize,
            "expected partial 4-way progress before refusal, got {zeroed_4w}"
        );
        flaky.armed = false;
        fl4.flush_bound(&mut rt1, &mut flaky).expect("4w retry");
        assert!(fl4.bound.is_none());
        fl4.finish(&mut rt1, &mut flaky).expect("4w fin");
        rt1.finish(&mut flaky).expect("4w t1 fin");
        assert_eq!(flaky.store.total_records(), n4 as usize);
        let mut got4 = std::collections::BTreeMap::new();
        for part in 0..8 {
            flaky
                .store
                .visit_partition(part, &mut |words| {
                    for &[fp0, fp1, count, rep] in words.as_chunks::<4>().0 {
                        assert!(got4.insert([fp0, fp1], (count, rep)).is_none());
                    }
                    Ok(std::ops::ControlFlow::Continue(()))
                })
                .expect("visit 4w");
        }
        for c in 0..n4 {
            let fp = f4_fps[c as usize];
            assert_eq!(
                got4.get(&fp),
                Some(&(16, CodeRepresentative::new(5, c).word()))
            );
        }
        assert_100m_four_way_stream(desc, plan, pool, t1_buf);
    }

    /// Streams `100_000_000` logical rows through 4-way `FrontLight`
    /// conversion and verifies exact per-code totals and representatives.
    ///
    /// # Panics
    ///
    /// Panics if any window is declined or final counts/representatives differ.
    fn assert_100m_four_way_stream(
        desc: &RecordDesc,
        plan: &FrontPlan,
        pool: &Arc<dyn MemoryPool>,
        t1_buf: &mut [u64],
    ) {
        use crate::engine::front_light::tests::{
            fold_single_partition, make_fps, open_bypass_t1_and_store, valid_kw, whole_window,
        };

        let mut s_buf = vec![0_u64; FrontPlan::workspace_geometry(1_024, true).expect("4w").3];
        let (mut fls, (mut ts, mut ss)) = (
            FrontLight::try_open(&mut s_buf, plan.clone()).expect("open 100m"),
            open_bypass_t1_and_store(t1_buf, desc, pool),
        );
        let fps16 = make_fps(16, 88);
        let tile1k: Vec<u32> = (0..1_024_u32).map(|i| i % 16).collect();
        let kw16 = valid_kw(&tile1k, 16, 13, &fps16);
        let full_windows = 100_000_000_usize / 1_024;
        let rem = 100_000_000_usize % 1_024;
        let full_win = whole_window(6, 100_000_000, &kw16);
        for _ in 0..full_windows {
            assert_eq!(
                fls.consume(
                    CodeWindow {
                        part_id: full_win.part_id,
                        claim_rows: full_win.claim_rows,
                        window_rows: full_win.window_rows,
                        bounds: full_win.bounds.clone(),
                        selection: None,
                        keys: full_win.keys,
                    },
                    &mut ts,
                    &mut ss,
                )
                .expect("100m win"),
                FrontDecision::Consumed
            );
        }
        let kw_rem = valid_kw(&tile1k[..rem], 16, 13, &fps16);
        assert_eq!(
            fls.consume(whole_window(6, 100_000_000, &kw_rem), &mut ts, &mut ss)
                .expect("100m rem"),
            FrontDecision::Consumed
        );
        fls.finish(&mut ts, &mut ss).expect("100m fin");
        ts.finish(&mut ss).expect("100m t1 fin");
        let out100m = fold_single_partition(desc, &ss, pool);
        assert_eq!(out100m.values().map(|x| x.0).sum::<u64>(), 100_000_000);
        for c in 0..16_u32 {
            assert_eq!(
                out100m.get(&[fps16[c as usize][0], fps16[c as usize][1], 0]),
                Some(&(6_250_000, CodeRepresentative::new(6, c)))
            );
        }
    }

    /// Covers claim-local conversion geometry across cardinalities `1`, `1023`,
    /// `1024`, `1025`, and `1_048_576`, full-table repeat-final-code overrun
    /// (verifying exact count `3`), zero conversion allocations and zero
    /// redundant fingerprint decoding on compact conversion, part-change
    /// conversion, representative retention, 4-way capacity stride, 4-way
    /// mid-conversion refusal retry, and streaming `100_000_000` rows.
    ///
    /// # Panics
    ///
    /// Panics if geometry, overrun safety, allocation count, fingerprint
    /// reuse, lane stride, retry state, or exact counts and representatives
    /// differ.
    #[test]
    fn front_light_claim_conversion_100m() {
        use crate::engine::front_light::LIGHT_MAX_CODES;
        use crate::engine::front_light::tests::single_str_layout;

        for (ncodes, fw, want) in [
            (1, false, (1_024, 512, 513, 1_025)),
            (1_023, false, (1_024, 512, 513, 1_025)),
            (1_024, false, (1_024, 512, 513, 1_025)),
            (1_024, true, (1_024, 2_048, 513, 2_561)),
            (1_025, false, (2_048, 1_024, 1_025, 2_049)),
            (65_536, false, (65_536, 32_768, 32_769, 65_537)),
            (
                LIGHT_MAX_CODES,
                false,
                (LIGHT_MAX_CODES, 524_288, 524_289, 1_048_577),
            ),
        ] {
            assert_eq!(
                FrontPlan::workspace_geometry(ncodes, fw),
                Some(want),
                "{ncodes},{fw}"
            );
        }
        let (desc, plan) = single_str_layout();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 << 20));
        let mut t1_buf = vec![0_u64; 16_384];
        for ncodes in [1_usize, 1_023, 1_024, 1_025] {
            assert_overrun_cardinality(ncodes, &pool, &mut t1_buf);
        }
        assert_compact_zero_fp_decode_and_pos_control(&pool, &mut t1_buf);
        assert_max_overrun_and_part_change(&desc, &plan, &pool, &mut t1_buf);
        assert_retry_and_four_way_stride(&desc, &plan, &pool, &mut t1_buf);
    }
}
