//! Cross-worker code-domain folding for [`FrontLight`]: a finished
//! single-key part parks its counts ([`FrontLight::park`]) so a peer bound to
//! the same immutable dictionary folds them by code ([`FrontLight::absorb`])
//! and each touched code reaches `T1` once instead of once per worker.

use std::sync::Arc;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;

use tokio_util::sync::CancellationToken;

use super::{
    BlockSink, BoundPart, CANCEL_POLL_INTERVAL, FrontLight, MAX_LIGHT_KEYS, RetainedKeyDict,
    SingleCodeIdentity, SingleCountTarget, SingleCounts, T1, check_cancel_opt, flush_single_key,
    walk_single_counts,
};
use crate::oracle::memory::TrackedReservation;

/// Code-domain counts of one single-key part moved off a [`FrontLight`] by
/// [`FrontLight::park`], so a peer over the same immutable dictionary folds
/// them by code ([`FrontLight::absorb`]) and each touched code reaches `T1`
/// once instead of once per worker.
pub(crate) struct ParkedCodes {
    /// Dictionary whose codes key `counts`.
    key: RetainedKeyDict,
    /// Part retaining that dictionary, the representative of emitted codes.
    part_id: u32,
    /// Row-level `NULL`s counted beside the codes.
    null_count: u64,
    /// Rows counted in `counts`, at most `u32::MAX`.
    rows: u64,
    /// `[code, count]` per counted code, dictionary-`NULL` entries included.
    counts: Vec<[u32; 2]>,
    /// Pool charge for the exact capacity of `counts`.
    _res: TrackedReservation,
}

impl ParkedCodes {
    /// Returns the representative part these counts emit on.
    #[must_use]
    pub(crate) const fn part_id(&self) -> u32 {
        self.part_id
    }

    /// Returns the counted rows and the `[code, count]` pairs.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn counts(&self) -> (u64, &[[u32; 2]]) {
        (self.rows, &self.counts)
    }
}

impl FrontLight<'_> {
    /// Returns the bound part's id, which a scan worker maps to the
    /// dictionary it parks or absorbs for.
    #[must_use]
    pub(crate) fn bound_part_id(&self) -> Option<u32> {
        self.bound.as_ref().map(|b| b.part_id)
    }

    /// Moves the bound single-key part's counts into [`ParkedCodes`] charged
    /// on `pool`, zeroing its counters as a flush does. Returns `None`,
    /// leaving any part bound, when no single-key part is bound or `pool`
    /// refuses the counts.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation or a non-refusal
    /// reservation error.
    pub(crate) fn park(
        &mut self,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Option<ParkedCodes>> {
        let Some(mut bound) = self.bound.take_if(|b| b.nkeys == 1) else {
            return Ok(None);
        };
        let mut res = TrackedReservation::new("FrontLight[parked]", pool);
        let mut counts = Vec::new();
        let most =
            usize::try_from(bound.counted_rows).map_or(bound.product, |r| r.min(bound.product));
        match res.reserve_list(&mut counts, most) {
            Ok(()) => {}
            Err(DataFusionError::ResourcesExhausted(_)) => {
                self.bound = Some(bound);
                return Ok(None);
            }
            Err(e) => return Err(e),
        }
        let key = bound.keys[0].take().ok_or_else(|| {
            DataFusionError::Internal("single-key part without a bound key".to_owned())
        })?;
        let mut source = SingleCounts::Bound(self.storage.words(), &bound);
        walk_single_counts(
            &mut source,
            &self.plan,
            &SingleCodeIdentity::new(&key),
            &mut counts,
        )?;
        counts.shrink_to_fit();
        res.sync_exact(counts.capacity().saturating_mul(size_of::<[u32; 2]>()))?;
        Ok(Some(ParkedCodes {
            key,
            part_id: bound.part_id,
            null_count: bound.null_count,
            rows: bound.counted_rows,
            counts,
            _res: res,
        }))
    }

    /// Folds `parked` into the bound single-key part by code, so each code
    /// emits once on that part's representative. The caller vouches that
    /// both count the same immutable dictionary; `dict_id` and `dict_len`
    /// are rechecked. When they differ, nothing is bound, or the combined
    /// rows would overflow a `u32` counter, `parked` emits on its own part
    /// instead, as [`Self::emit_parked`] does.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, a missing fingerprint, or
    /// `producer` push failure.
    pub(crate) fn absorb(
        &mut self,
        parked: ParkedCodes,
        producer: &mut T1<'_>,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        let cancel = self.plan.cancel.as_ref();
        check_cancel_opt(cancel)?;
        let Some(bound) = self.bound.as_mut().filter(|b| {
            b.keys[0].as_ref().is_some_and(|k| {
                b.nkeys == 1 && k.dict_id == parked.key.dict_id && k.dict_len == parked.key.dict_len
            }) && u32::try_from(b.counted_rows.saturating_add(parked.rows)).is_ok()
        }) else {
            return self.emit_parked(parked, producer, sink);
        };
        let pairs = (parked.counts.as_slice(), parked.null_count, parked.rows);
        add_parked_counts(self.storage.words(), bound, pairs, cancel)
    }

    /// Rebinds `parked`, which [`Self::park`] moved off this `FrontLight`, as
    /// its bound one-way single-key part on the same representative, so a
    /// peer's part over that dictionary can still fold in by code
    /// ([`Self::absorb`]) before anything emits.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] when a part is still bound or
    /// storage cannot hold the dictionary's one-way counters and code list
    /// (so `parked` came from elsewhere), and [`DataFusionError`] on
    /// cancellation.
    pub(crate) fn unpark(&mut self, parked: ParkedCodes) -> DataFusionResult<()> {
        let product = parked.key.dict_len;
        let cnt_words = product.div_ceil(2);
        if self.bound.is_some() || cnt_words.saturating_mul(2) > self.storage.len() {
            return Err(DataFusionError::Internal(
                "unpark needs the unbound FrontLight that parked the part".to_owned(),
            ));
        }
        if cnt_words > self.clean_cnt_words {
            self.storage.words()[self.clean_cnt_words..cnt_words].fill(0);
        }
        // The one-way code list begins at `cnt_words` and dirties words past it.
        self.clean_cnt_words = cnt_words;
        let ParkedCodes {
            key,
            part_id,
            null_count,
            rows,
            counts,
            ..
        } = parked;
        let mut keys: [Option<RetainedKeyDict>; MAX_LIGHT_KEYS] = Default::default();
        keys[0] = Some(key);
        let bound = self.bound.insert(BoundPart {
            part_id,
            nkeys: 1,
            product,
            cnt_words,
            four_way: false,
            touched_len: 0,
            null_count: 0,
            counted_rows: 0,
            keys,
        });
        let cancel = self.plan.cancel.as_ref();
        add_parked_counts(
            self.storage.words(),
            bound,
            (&counts, null_count, rows),
            cancel,
        )
    }

    /// Emits `parked` into `producer` on its own part, one record per code.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, unexpected `NULL`, a
    /// missing fingerprint, or `producer` push failure.
    pub(crate) fn emit_parked(
        &self,
        parked: ParkedCodes,
        producer: &mut T1<'_>,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        let part = (&parked.key, parked.part_id, parked.null_count);
        flush_single_key(
            &self.plan,
            SingleCounts::Parked(&parked.counts),
            part,
            producer,
            sink,
        )
    }
}

/// Adds parked `(pairs, null_count, rows)` into `bound`'s counters in
/// `storage` by code, appending first-touched codes to a one-way part's code
/// list. The caller keeps `bound`'s rows within `u32`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation.
fn add_parked_counts(
    storage: &mut [u64],
    bound: &mut BoundPart,
    (pairs, null_count, rows): (&[[u32; 2]], u64, u64),
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    for (i, &[code, count]) in pairs.iter().enumerate() {
        if i & (CANCEL_POLL_INTERVAL - 1) == 0 && i > 0 {
            check_cancel_opt(cancel)?;
        }
        // Lane 0 of a 4-way part and the 1-way counter share index `code`.
        let cur = T1::read_u32(storage, 0, code as usize);
        if cur == 0 && !bound.four_way {
            T1::write_u32(storage, bound.cnt_words, bound.touched_len, code);
            bound.touched_len += 1;
        }
        T1::write_u32(storage, 0, code as usize, cur + count);
    }
    bound.null_count = bound.null_count.saturating_add(null_count);
    bound.counted_rows = bound.counted_rows.saturating_add(rows);
    Ok(())
}

/// Parking target: records each counted code, dictionary-`NULL` entries
/// included, for [`FrontLight::absorb`] or [`FrontLight::emit_parked`].
impl SingleCountTarget for Vec<[u32; 2]> {
    /// Parking reads no `T1` home, so there is nothing to prefetch.
    fn ahead(&self, _code: usize) {}

    /// Appends `[code, count]`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] when `count` exceeds `u32`,
    /// which the bound part's `u32` row cap rules out.
    fn emit(&mut self, code: u32, count: u64) -> DataFusionResult<()> {
        let count = u32::try_from(count)
            .map_err(|_| DataFusionError::Internal("parked code count exceeds u32".to_owned()))?;
        self.push([code, count]);
        Ok(())
    }
}
