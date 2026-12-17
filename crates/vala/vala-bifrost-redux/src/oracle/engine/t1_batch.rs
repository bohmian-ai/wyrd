//! Batch and fixed-width helpers for [`T1`], separated to keep `t1.rs` compact.

use datafusion::error::Result as DataFusionResult;

use super::fold_record;
use super::key::{KeyHash, route_and_full};
use super::t1::{BlockSink, T1, T1_HDR_BYTES, T1PoolRef};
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

/// Maximum number of 4-word bypass records staged per stack batch before
/// amortizing pool reservation and metadata updates via [`T1PoolRef`].
const BYPASS4_BATCH_CAP: usize = 32;

/// Reusable stack-resident staging buffer for [`T1Bypass4Writer`], keeping the
/// drain target enum compact while batching 4-word pool reservations.
pub(crate) struct T1Bypass4Batch {
    buf: [(u32, [u64; 4]); BYPASS4_BATCH_CAP],
    len: usize,
}

impl T1Bypass4Batch {
    /// Creates an empty stack-resident staging buffer for 4-word bypass writes.
    #[inline]
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self {
            buf: [(0, [0; 4]); BYPASS4_BATCH_CAP],
            len: 0,
        }
    }
}

/// Scoped bypass writer for compact 4-word (`key_words == 2`,
/// `route_words == 2`, no validity word) records `[fp_lo, fp_hi, count, rep]`,
/// amortizing bypass-mode, descriptor, partition-shift, and pool-reservation
/// overhead across one drain.
pub(crate) struct T1Bypass4Writer<'w, 'a> {
    pool: T1PoolRef<'w, 'a>,
    pbits: u32,
}

impl T1PoolRef<'_, '_> {
    /// Appends `(part, [u64; 4])` records into `pool_words`, coalescing
    /// same-partition runs and updating `buffered` once; returns written count.
    #[inline]
    pub(super) fn try_append_4w_batch(&mut self, batch: &[(u32, [u64; 4])]) -> usize {
        let (hdr, brecs, mut idx) = (T1_HDR_BYTES / 8, self.geo.block_recs, 0);
        while idx < batch.len() {
            let part = batch[idx].0;
            let Some((b, u, base)) = self.reserve_slot(part) else {
                break;
            };
            let (u_us, room, mut run) = (u as usize, brecs - (u as usize), 0);
            while run < room && idx + run < batch.len() && batch[idx + run].0 == part {
                let off = base + (u_us + run) * 4;
                self.pool_words[off..off + 4].copy_from_slice(&batch[idx + run].1);
                run += 1;
            }
            self.meta_words[hdr + (part as usize)] =
                T1::pack_head(b, u + u32::try_from(run).unwrap_or(u32::MAX));
            idx += run;
        }
        *self.buffered += idx as u64;
        idx
    }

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
    /// Flushes full pool blocks to `sink` and retries writing `entry` once.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] if flushing fails or the
    /// pool remains unable to accept `entry` after flushing.
    #[cfg(test)]
    #[cold]
    #[inline(never)]
    fn flush_and_retry(
        &mut self,
        entry: (u32, [u64; 4]),
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        self.pool.flush_pool(4, sink, None)?;
        if self.pool.try_append_4w_batch(&[entry]) == 1 {
            return Ok(());
        }
        Err(datafusion::error::DataFusionError::ResourcesExhausted(
            "T1 block pool exhausted even after flush".to_owned(),
        ))
    }

    /// Stages `(fp_lo, fp_hi, count, rep_word)` in `batch` and flushes to
    /// `pool` whenever [`BYPASS4_BATCH_CAP`] entries accumulate.
    ///
    /// Callers using [`Self::stage`] must call [`Self::flush`] before dropping
    /// the writer so trailing staged records are published.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] if flushing a full batch
    /// fails or the pool remains unable to accept records after flushing.
    #[inline]
    pub(crate) fn stage(
        &mut self,
        batch: &mut T1Bypass4Batch,
        (fp_lo, fp_hi, count, rep_word): (u64, u64, u64, u64),
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        let part = hash_fp2(fp_lo, fp_hi).partition(self.pbits);
        batch.buf[batch.len] = (part, [fp_lo, fp_hi, count, rep_word]);
        batch.len += 1;
        if batch.len == BYPASS4_BATCH_CAP {
            return self.flush(batch, sink);
        }
        Ok(())
    }

    /// Flushes all staged 4-word bypass records from `batch` into `T1`'s block
    /// pool, grouping partition runs and flushing full pool blocks to `sink`
    /// while publishing only initialized records.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] if flushing fails or the
    /// pool remains unable to accept a record after flushing.
    #[inline(never)]
    pub(crate) fn flush(
        &mut self,
        batch: &mut T1Bypass4Batch,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        let n = batch.len;
        if n == 0 {
            return Ok(());
        }
        batch.len = 0;
        if n > 1 {
            batch.buf[..n].sort_unstable_by_key(|entry| entry.0);
        }
        if *self.pool.flushes > 0
            && *self.pool.buffered == 0
            && sink.try_append_direct_4w_batch(&batch.buf[..n])?
        {
            *self.pool.flushes += 1;
            return Ok(());
        }
        let mut off = 0_usize;
        let mut flushed_empty = false;
        while off < n {
            let wrote = self.pool.try_append_4w_batch(&batch.buf[off..n]);
            off += wrote;
            if off < n {
                if wrote == 0 && flushed_empty {
                    return Err(datafusion::error::DataFusionError::ResourcesExhausted(
                        "T1 block pool exhausted even after flush".to_owned(),
                    ));
                }
                self.pool.flush_pool(4, sink, None)?;
                flushed_empty = wrote == 0;
                if *self.pool.buffered == 0
                    && sink.try_append_direct_4w_batch(&batch.buf[off..n])?
                {
                    *self.pool.flushes += 1;
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Appends `[fp_lo, fp_hi, count, rep_word]` immediately into its routed
    /// partition slot, flushing and retrying once if the pool fills and
    /// publishing only after slot initialization completes.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] if flushing fails or the
    /// pool remains unable to accept a single record after flushing.
    #[cfg(test)]
    #[inline]
    pub(crate) fn push(
        &mut self,
        fp_lo: u64,
        fp_hi: u64,
        count: u64,
        rep_word: u64,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        let part = hash_fp2(fp_lo, fp_hi).partition(self.pbits);
        let entry = (part, [fp_lo, fp_hi, count, rep_word]);
        if self.pool.try_append_4w_batch(&[entry]) == 1 {
            return Ok(());
        }
        self.flush_and_retry(entry, sink)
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
            Ok(T1Bypass4Writer {
                pool: self.pool_ref(),
                pbits,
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
