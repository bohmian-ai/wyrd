//! Batch and fixed-width helpers for [`T1`], separated to keep `t1.rs` compact.

use datafusion::error::Result as DataFusionResult;

use super::fold_record;
use super::key::{KeyHash, route_and_full};
use super::t1::{BlockSink, T1, T1PoolRef};
#[cfg(test)]
use tokio_util::sync::CancellationToken;

/// Copies `src.len()` 64-bit words into `dst` via direct register moves for
/// widths `1..=8`, avoiding dynamic `copy_words`/`memcpy` calls on hot paths.
#[inline]
pub(super) fn copy_t1_words(dst: &mut [u64], src: &[u64]) {
    match (dst, src) {
        ([], []) => {}
        ([d0], [s0]) => *d0 = *s0,
        ([d0, d1], [s0, s1]) => {
            *d0 = *s0;
            *d1 = *s1;
        }
        ([d0, d1, d2], [s0, s1, s2]) => {
            *d0 = *s0;
            *d1 = *s1;
            *d2 = *s2;
        }
        ([d0, d1, d2, d3], [s0, s1, s2, s3]) => {
            *d0 = *s0;
            *d1 = *s1;
            *d2 = *s2;
            *d3 = *s3;
        }
        ([d0, d1, d2, d3, d4], [s0, s1, s2, s3, s4]) => {
            *d0 = *s0;
            *d1 = *s1;
            *d2 = *s2;
            *d3 = *s3;
            *d4 = *s4;
        }
        ([d0, d1, d2, d3, d4, d5], [s0, s1, s2, s3, s4, s5]) => {
            *d0 = *s0;
            *d1 = *s1;
            *d2 = *s2;
            *d3 = *s3;
            *d4 = *s4;
            *d5 = *s5;
        }
        ([d0, d1, d2, d3, d4, d5, d6], [s0, s1, s2, s3, s4, s5, s6]) => {
            *d0 = *s0;
            *d1 = *s1;
            *d2 = *s2;
            *d3 = *s3;
            *d4 = *s4;
            *d5 = *s5;
            *d6 = *s6;
        }
        ([d0, d1, d2, d3, d4, d5, d6, d7], [s0, s1, s2, s3, s4, s5, s6, s7]) => {
            *d0 = *s0;
            *d1 = *s1;
            *d2 = *s2;
            *d3 = *s3;
            *d4 = *s4;
            *d5 = *s5;
            *d6 = *s6;
            *d7 = *s7;
        }
        (d, s) => d.copy_from_slice(s),
    }
}

/// Compares `a` and `b` key slices via direct register loads for `1..=6` words.
#[inline]
pub(super) fn eq_t1_words(a: &[u64], b: &[u64]) -> bool {
    match (a, b) {
        ([a0], [b0]) => *a0 == *b0,
        ([a0, a1], [b0, b1]) => *a0 == *b0 && *a1 == *b1,
        ([a0, a1, a2], [b0, b1, b2]) => *a0 == *b0 && *a1 == *b1 && *a2 == *b2,
        ([a0, a1, a2, a3], [b0, b1, b2, b3]) => {
            *a0 == *b0 && *a1 == *b1 && *a2 == *b2 && *a3 == *b3
        }
        ([a0, a1, a2, a3, a4], [b0, b1, b2, b3, b4]) => {
            *a0 == *b0 && *a1 == *b1 && *a2 == *b2 && *a3 == *b3 && *a4 == *b4
        }
        ([a0, a1, a2, a3, a4, a5], [b0, b1, b2, b3, b4, b5]) => {
            *a0 == *b0 && *a1 == *b1 && *a2 == *b2 && *a3 == *b3 && *a4 == *b4 && *a5 == *b5
        }
        _ => a == b,
    }
}

/// Computes the 2-word complete-image [`KeyHash`] for `(fp_lo, fp_hi)` inline.
#[inline]
pub(super) const fn hash_fp2(fp_lo: u64, fp_hi: u64) -> KeyHash {
    const PHI64: u64 = 0x9e37_79b9_7f4a_7c15;
    const IMAGE_FOLD_SHIFT: u32 = 29;
    let mut h = ((PHI64 ^ 2) ^ fp_lo).wrapping_mul(PHI64);
    h ^= h >> IMAGE_FOLD_SHIFT;
    h = (h ^ fp_hi).wrapping_mul(PHI64);
    h ^= h >> IMAGE_FOLD_SHIFT;
    KeyHash::from_bits(h.wrapping_mul(PHI64))
}

/// Scoped bypass writer for compact 4-word (`key_words == 2`,
/// `route_words == 2`, no validity word) records `[fp_lo, fp_hi, count, rep]`,
/// amortizing bypass-mode, descriptor, partition-shift, and pool-reservation
/// overhead across one drain.
///
/// The writer is retained across a whole code walk: [`Self::append`] writes
/// each record straight into its partition's reserved pool slot (or the
/// sink's partition chunk once the pool has drained), counting each record in
/// `buffered` as it is published so the count is exact however the walk ends.
pub(crate) struct T1Bypass4Writer<'w, 'a> {
    pool: T1PoolRef<'w, 'a>,
    pbits: u32,
    /// `true` while the pool is drained after a flush, so records go straight
    /// to the sink's direct partition chunks (the [`T1::append_with_flush`]
    /// contract); cleared once the sink declines a direct append.
    sink_direct: bool,
}

impl T1PoolRef<'_, '_> {
    /// Appends `src` (`rw` words), flushing and retrying once if the pool fills.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if flushing fails or the pool remains full.
    #[cfg(test)]
    pub(super) fn append_with_flush(
        &mut self,
        rw: usize,
        part: u32,
        src: &[u64],
        sink: &mut impl BlockSink,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        if *self.flushes > 0 && *self.buffered == 0 && sink.try_append_direct(part, src)? {
            return Ok(());
        }
        if self.try_append(rw, part, src) {
            return Ok(());
        }
        self.flush_pool(rw, sink, cancel)?;
        if *self.buffered == 0 && sink.try_append_direct(part, src)? {
            return Ok(());
        }
        if self.try_append(rw, part, src) {
            return Ok(());
        }
        Err(datafusion::error::DataFusionError::ResourcesExhausted(
            "T1 block pool exhausted even after flush".to_owned(),
        ))
    }
}

impl T1Bypass4Writer<'_, '_> {
    /// Writes `[fp_lo, fp_hi, count, rep_word]` directly into its routed
    /// partition slot without staging or sorting: straight into the sink's
    /// partition chunk while the pool is drained, otherwise into the slot
    /// reserved through the packed partition head, published only after all
    /// four words are written.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] if the sink refuses a
    /// direct append, flushing fails, or the pool cannot accept the record
    /// after flushing.
    #[inline]
    pub(crate) fn append(
        &mut self,
        rec: [u64; 4],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        let part = hash_fp2(rec[0], rec[1]).partition(self.pbits);
        if self.sink_direct {
            if sink.try_append_direct(part, &rec)? {
                return Ok(());
            }
            self.sink_direct = false;
        }
        if self.try_write_slot(part, rec) {
            return Ok(());
        }
        self.flush_then_append(part, rec, sink)
    }

    /// Writes `rec` into `part`'s next reserved pool slot; `false` when full.
    #[inline]
    fn try_write_slot(&mut self, part: u32, rec: [u64; 4]) -> bool {
        let Some((head, off)) = self.pool.reserve_packed(part, 4) else {
            return false;
        };
        self.pool.pool_words[off..off + 4].copy_from_slice(&rec);
        self.pool.publish_slot(part, head);
        *self.pool.buffered += 1;
        true
    }

    /// Pool-exhaustion fallback for [`Self::append`]: flushes every pool chain to `sink`, then appends `rec` directly to the
    /// sink (switching to direct mode) or retries the drained pool once.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] if flushing fails or the
    /// drained pool still cannot accept `rec`.
    #[cold]
    #[inline(never)]
    fn flush_then_append(
        &mut self,
        part: u32,
        rec: [u64; 4],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        self.pool.flush_pool(4, sink, None)?;
        if sink.try_append_direct(part, &rec)? {
            self.sink_direct = true;
            return Ok(());
        }
        if self.try_write_slot(part, rec) {
            return Ok(());
        }
        Err(datafusion::error::DataFusionError::ResourcesExhausted(
            "T1 block pool exhausted even after flush".to_owned(),
        ))
    }
}

impl<'a> T1<'a> {
    /// Appends `record` in bypass mode, using direct sink append when supported
    /// and flushing/retrying once through `pool_words` otherwise.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if flushing fails or the pool remains unable
    /// to accept `record`.
    pub(super) fn append_with_flush(
        &mut self,
        part: u32,
        record: &[u64],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        if self.flushes > 0 && self.buffered == 0 && sink.try_append_direct(part, record)? {
            return Ok(());
        }
        if self.try_append_record(part, record) {
            return Ok(());
        }
        self.flush_pool(sink, None)?;
        if self.buffered == 0 && sink.try_append_direct(part, record)? {
            return Ok(());
        }
        if self.try_append_record(part, record) {
            return Ok(());
        }
        Err(datafusion::error::DataFusionError::ResourcesExhausted(
            "T1 block pool exhausted even after flush".to_owned(),
        ))
    }

    /// Returns `true` when `self` is in bypass mode with compact 4-word
    /// (`key_words == 2`, `route_words == 2`, no validity word) records.
    #[inline]
    #[must_use]
    pub(crate) const fn is_bypass_4w_eligible(&self) -> bool {
        self.is_bypass()
            && self.desc.words == 4
            && self.desc.key_words == 2
            && self.desc.route_words == 2
            && self.desc.validity.is_none()
    }

    /// Opens a [`T1Bypass4Writer`] once if eligible, or returns `Err(self)` so
    /// callers validate eligibility once per drain without re-checking.
    #[inline]
    pub(crate) fn open_bypass_4w_or_general(
        &mut self,
    ) -> Result<T1Bypass4Writer<'_, 'a>, &mut Self> {
        if self.is_bypass_4w_eligible() {
            let pbits = u32::from(self.geo.pbits);
            let sink_direct = self.flushes > 0 && self.buffered == 0;
            Ok(T1Bypass4Writer {
                pool: self.pool_ref(),
                pbits,
                sink_direct,
            })
        } else {
            Err(self)
        }
    }
    /// Pushes a fixed 3-word (`key_words == 2`) record directly into `T1`.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] on descriptor mismatch,
    /// `sink` failure, or unrecoverable pool exhaustion.
    pub(crate) fn push_fixed_3(
        &mut self,
        record: [u64; 3],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        if self.desc.words() != 3 || self.desc.key_words != 2 {
            return self.push(&record, sink);
        }
        if self.is_bypass() {
            let part = self.route_part(&record[..2]);
            return self.append_with_flush(part, &record, sink);
        }
        let (route_hash, full_hash) = route_and_full(&record[..2], self.desc.route_words);
        let part = route_hash.partition(u32::from(self.geo.pbits));
        let mask = self.geo.cap - 1;
        let home = full_hash.home(self.geo.cap.trailing_zeros(), 0);
        for slot in [home, (home + 1) & mask] {
            let off = slot * 3;
            if self.table_words[off + 2] == 0 {
                self.table_words[off] = record[0];
                self.table_words[off + 1] = record[1];
                self.table_words[off + 2] = record[2];
                self.set_part_of_slot(slot, part);
                self.note_open(slot);
                self.len += 1;
                self.inserts += 1;
                return Ok(());
            }
            if self.table_words[off] == record[0] && self.table_words[off + 1] == record[1] {
                return if self.desc.slots.is_empty() {
                    Ok(())
                } else {
                    fold_record(self.desc, &mut self.table_words[off..off + 3], &record)
                };
            }
        }
        self.push_with_hashes(&record, route_hash, full_hash, sink)
    }

    /// Pushes a batch of non-null `[arg, 0, 1]` 3-word distinct pair records
    /// into `T1` (`key_words == 2`, `desc.words() == 3`), amortized across hot
    /// table parameters and falling back to [`Self::push`] for any mismatch.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] on descriptor mismatch,
    /// `sink` failure, or unrecoverable pool exhaustion.
    pub(crate) fn push_fixed_3_batch(
        &mut self,
        args: &[u64],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        if self.desc.words() != 3 || self.desc.key_words != 2 {
            for &arg in args {
                self.push(&[arg, 0, 1], sink)?;
            }
            return Ok(());
        }
        let no_slots = self.desc.slots.is_empty();
        for &arg in args {
            let rec = [arg, 0, 1];
            if self.is_bypass() {
                self.push_fixed_3(rec, sink)?;
                continue;
            }
            let (route_hash, full_hash) = route_and_full(&rec[..2], self.desc.route_words);
            let cap = self.geo.cap;
            let mask = cap - 1;
            let home = full_hash.home(cap.trailing_zeros(), 0);
            let next = (home + 1) & mask;
            let off0 = home * 3;
            let off1 = next * 3;
            if self.table_words[off0 + 2] == 0 {
                let part = route_hash.partition(u32::from(self.geo.pbits));
                self.table_words[off0] = arg;
                self.table_words[off0 + 1] = 0;
                self.table_words[off0 + 2] = 1;
                self.set_part_of_slot(home, part);
                self.note_open(home);
                self.len += 1;
                self.inserts += 1;
                continue;
            }
            if self.table_words[off0] == arg && self.table_words[off0 + 1] == 0 {
                if !no_slots {
                    fold_record(self.desc, &mut self.table_words[off0..off0 + 3], &rec)?;
                }
                continue;
            }
            if self.table_words[off1 + 2] == 0 {
                let part = route_hash.partition(u32::from(self.geo.pbits));
                self.table_words[off1] = arg;
                self.table_words[off1 + 1] = 0;
                self.table_words[off1 + 2] = 1;
                self.set_part_of_slot(next, part);
                self.note_open(next);
                self.len += 1;
                self.inserts += 1;
                continue;
            }
            if self.table_words[off1] == arg && self.table_words[off1 + 1] == 0 {
                if !no_slots {
                    fold_record(self.desc, &mut self.table_words[off1..off1 + 3], &rec)?;
                }
                continue;
            }
            self.push_with_hashes(&rec, route_hash, full_hash, sink)?;
        }
        Ok(())
    }
}
