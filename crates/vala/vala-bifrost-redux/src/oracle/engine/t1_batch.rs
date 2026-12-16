//! Batch and fixed-width helpers for [`T1`], separated to keep `t1.rs` compact.

use datafusion::error::Result as DataFusionResult;

use super::fold_record;
use super::key::{KeyHash, route_and_full};
use super::t1::{BlockSink, T1, T1PoolRef};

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

/// Scoped bypass writer for compact 4-word (`key_words == 2`,
/// `route_words == 2`, no validity word) records `[fp_lo, fp_hi, count, rep]`,
/// amortizing bypass-mode and descriptor validation across one drain.
pub(crate) struct T1Bypass4Writer<'w, 'a> {
    pool: T1PoolRef<'w, 'a>,
}

impl T1Bypass4Writer<'_, '_> {
    /// Appends `[fp_lo, fp_hi, count, rep_word]` directly into its routed
    /// partition slot, flushing and retrying once if the pool fills and
    /// publishing only after slot initialization completes.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] if flushing fails or the
    /// pool remains unable to accept a single record after flushing.
    #[inline]
    pub(crate) fn push(
        &mut self,
        fp_lo: u64,
        fp_hi: u64,
        count: u64,
        rep_word: u64,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        let part = KeyHash::of(&[fp_lo, fp_hi]).partition(u32::from(self.pool.geo.pbits));
        let write_slot = |dst: &mut [u64]| {
            if let [d0, d1, d2, d3] = dst {
                *d0 = fp_lo;
                *d1 = fp_hi;
                *d2 = count;
                *d3 = rep_word;
            }
            Ok(())
        };
        if self.pool.try_append_with(4, part, write_slot)? {
            return Ok(());
        }
        self.pool.flush_pool(4, sink, None)?;
        if self.pool.try_append_with(4, part, write_slot)? {
            return Ok(());
        }
        Err(datafusion::error::DataFusionError::ResourcesExhausted(
            "T1 block pool exhausted even after flush".to_owned(),
        ))
    }
}

impl<'a> T1<'a> {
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
            Ok(T1Bypass4Writer {
                pool: self.pool_ref(),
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
