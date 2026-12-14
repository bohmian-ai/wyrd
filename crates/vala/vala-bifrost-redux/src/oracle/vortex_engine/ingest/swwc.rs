//! Software write-combining (SWWC) staging buffers for ingest radix scatter.
//!
//! Uses stack-resident staging when `num_partitions <= SWWC_MAX_BUCKETS` (`64`)
//! and pre-admitted reusable heap staging when `num_partitions > SWWC_MAX_BUCKETS`
//! (up to `2,048` partitions).

use crate::oracle::hash_partition::PartitionPlan;

use super::super::german_str::StrStore;
use super::super::key_layout::GroupKey;
use super::super::partitions::SWWC_MAX_BUCKETS;
use super::worker::WorkerKeyState;

/// Burst width for ingest SWWC staging (`<= 64` partitions uses stack staging;
/// `> 64` partitions uses pre-admitted reusable heap staging).
pub(crate) const INGEST_SWWC_BURST: usize = 4;

/// Reusable heap-backed SWWC staging buffers retained by [`WorkerKeyState`]
/// only when `partition_plan.num_partitions() > SWWC_MAX_BUCKETS`, avoiding
/// per-segment heap allocations at high partition fanout (`128..=2,048`).
pub(super) struct SwwcHeapScratch<K: GroupKey> {
    /// Per-partition staged keys (`num_partitions × INGEST_SWWC_BURST`).
    pub(super) buf: Vec<[K; INGEST_SWWC_BURST]>,
    /// Per-partition staged RLE run lengths (`num_partitions × INGEST_SWWC_BURST`).
    pub(super) rle_lens: Vec<[u16; INGEST_SWWC_BURST]>,
    /// Number of staged entries per partition (`0..INGEST_SWWC_BURST`).
    pub(super) lens: Vec<u8>,
}

impl<K: GroupKey> SwwcHeapScratch<K> {
    /// Computes the exact heap byte footprint for `num_partitions` staging slots.
    #[inline]
    pub(super) const fn required_bytes(num_partitions: usize, with_rle: bool) -> usize {
        let key_bytes = num_partitions.saturating_mul(size_of::<[K; INGEST_SWWC_BURST]>());
        let rle_bytes = if with_rle {
            num_partitions.saturating_mul(size_of::<[u16; INGEST_SWWC_BURST]>())
        } else {
            0
        };
        key_bytes
            .saturating_add(rle_bytes)
            .saturating_add(num_partitions)
    }

    /// Allocates zero-initialized heap staging buffers for `num_partitions`.
    pub(super) fn new(num_partitions: usize, with_rle: bool) -> Self {
        Self {
            buf: vec![[K::ZERO; INGEST_SWWC_BURST]; num_partitions],
            rle_lens: if with_rle {
                vec![[0; INGEST_SWWC_BURST]; num_partitions]
            } else {
                Vec::new()
            },
            lens: vec![0; num_partitions],
        }
    }

    /// Returns heap bytes currently retained by these staging vectors.
    #[inline]
    pub(super) fn allocated_bytes(&self) -> usize {
        self.buf
            .capacity()
            .saturating_mul(size_of::<[K; INGEST_SWWC_BURST]>())
            .saturating_add(
                self.rle_lens
                    .capacity()
                    .saturating_mul(size_of::<[u16; INGEST_SWWC_BURST]>()),
            )
            .saturating_add(self.lens.capacity())
    }
}

/// Storage backing for [`IngestSwwcStage`]: stack-allocated for `<= 64`
/// partitions, heap-backed for `> 64` partitions (up to `2,048`).
enum SwwcKeyStorage<K: GroupKey> {
    /// Stack-resident staging (`<= SWWC_MAX_BUCKETS` partitions).
    Stack {
        /// Per-partition staged keys.
        buf: [[K; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
        /// Staged entry counts per partition.
        lens: [u8; SWWC_MAX_BUCKETS],
    },
    /// Heap-resident staging (`> SWWC_MAX_BUCKETS` partitions).
    Heap(SwwcHeapScratch<K>),
}

/// Software write-combining (SWWC) staging buffer for non-RLE key scatter
/// (such as inline-payload `u128` scatter), flushing `INGEST_SWWC_BURST`-key
/// bursts into [`WorkerKeyState`].
pub(crate) struct IngestSwwcStage<K: GroupKey> {
    /// Runtime partition plan governing routing mask and partition count.
    plan: PartitionPlan,
    /// Stack (`<= 64`) or heap (`> 64`) staging storage.
    storage: SwwcKeyStorage<K>,
}

impl<K: GroupKey> IngestSwwcStage<K> {
    /// Creates an empty [`IngestSwwcStage`] sized for `plan`.
    #[inline]
    pub(crate) fn new(plan: PartitionPlan) -> Self {
        let storage = if plan.num_partitions() <= SWWC_MAX_BUCKETS {
            SwwcKeyStorage::Stack {
                buf: [[K::ZERO; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
                lens: [0; SWWC_MAX_BUCKETS],
            }
        } else {
            SwwcKeyStorage::Heap(SwwcHeapScratch::new(plan.num_partitions(), false))
        };
        Self { plan, storage }
    }

    /// Creates an [`IngestSwwcStage`] reusing `state`'s pre-admitted heap
    /// staging when `plan.num_partitions() > SWWC_MAX_BUCKETS`.
    ///
    /// Returns `None` if heap scratch admission fails (the refusal is recorded
    /// in `state.oom_err` before any heap allocation occurs).
    #[inline]
    pub(super) fn from_state(state: &mut WorkerKeyState<K>) -> Option<Self> {
        let plan = state.partition_plan();
        if plan.num_partitions() <= SWWC_MAX_BUCKETS {
            Some(Self::new(plan))
        } else {
            let scratch = state.take_or_alloc_swwc_heap(false)?;
            Some(Self {
                plan,
                storage: SwwcKeyStorage::Heap(scratch),
            })
        }
    }

    /// Stages one key routed by `hash` into its partition slot, flushing a
    /// full [`INGEST_SWWC_BURST`]-key burst to `state` when the slot fills.
    #[inline]
    pub(crate) fn push(&mut self, key: K, hash: u64, state: &mut WorkerKeyState<K>) {
        let p = self.plan.partition_for_hash(hash);
        let (buf_slot, len_slot) = match &mut self.storage {
            SwwcKeyStorage::Stack { buf, lens } => (&mut buf[p], &mut lens[p]),
            SwwcKeyStorage::Heap(h) => (&mut h.buf[p], &mut h.lens[p]),
        };
        let cur = usize::from(*len_slot);
        buf_slot[cur] = key;
        if cur + 1 == INGEST_SWWC_BURST {
            state.push_scatter_keys_burst(p, buf_slot);
            *len_slot = 0;
        } else {
            *len_slot = u8::try_from(cur + 1).expect("burst fits in u8");
        }
    }

    /// Flushes all partial-burst remainders into `state`, pre-admitting
    /// rollover bytes in one batch and returning any heap staging buffer back
    /// to `state` for zero-allocation reuse.
    #[inline]
    pub(crate) fn flush(self, state: &mut WorkerKeyState<K>) {
        let num_parts = self.plan.num_partitions();
        match self.storage {
            SwwcKeyStorage::Stack { buf, lens } => {
                state.preadmit_swwc_flush(
                    lens.iter()
                        .copied()
                        .enumerate()
                        .take(num_parts)
                        .map(|(p, cnt)| (p, usize::from(cnt))),
                    false,
                );
                for (p, &cnt) in lens.iter().enumerate().take(num_parts) {
                    let n = usize::from(cnt);
                    if n > 0 {
                        state.push_scatter_keys_burst(p, &buf[p][..n]);
                    }
                }
                state.release_scatter_credit();
            }
            SwwcKeyStorage::Heap(mut h) => {
                state.preadmit_swwc_flush(
                    h.lens
                        .iter()
                        .copied()
                        .enumerate()
                        .take(num_parts)
                        .map(|(p, cnt)| (p, usize::from(cnt))),
                    false,
                );
                for (p, cnt) in h.lens.iter_mut().enumerate().take(num_parts) {
                    let n = usize::from(*cnt);
                    if n > 0 {
                        state.push_scatter_keys_burst(p, &h.buf[p][..n]);
                        *cnt = 0;
                    }
                }
                state.release_scatter_credit();
                state.return_swwc_heap(h);
            }
        }
    }
}

/// SWWC staging buffer for pre-collapsed `(key, run_len)` RLE runs, flushing
/// [`INGEST_SWWC_BURST`]-entry bursts directly into
/// [`WorkerKeyState::push_scatter_rle_burst`] with zero per-bucket equality
/// checks.
///
/// Uses stack-resident staging when `plan.num_partitions() <= SWWC_MAX_BUCKETS`
/// and pre-admitted reusable heap staging when `num_partitions > SWWC_MAX_BUCKETS`.
pub(crate) struct IngestSwwcRunStage<K: GroupKey> {
    /// Runtime partition plan governing routing mask and partition count.
    plan: PartitionPlan,
    /// Stack-resident staged keys (`<= SWWC_MAX_BUCKETS` partitions).
    stack_buf: [[K; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
    /// Stack-resident staged RLE run lengths (`<= SWWC_MAX_BUCKETS` partitions).
    stack_rle: [[u16; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
    /// Stack-resident staged entry counts (`<= SWWC_MAX_BUCKETS` partitions).
    stack_lens: [u8; SWWC_MAX_BUCKETS],
    /// Heap-resident staging used only when `num_partitions > SWWC_MAX_BUCKETS`.
    heap: Option<SwwcHeapScratch<K>>,
}

impl<K: GroupKey> IngestSwwcRunStage<K> {
    /// Creates an empty [`IngestSwwcRunStage`] sized for `plan`.
    #[cfg(test)]
    #[inline]
    pub(crate) fn new(plan: PartitionPlan) -> Self {
        let heap = (plan.num_partitions() > SWWC_MAX_BUCKETS)
            .then(|| SwwcHeapScratch::new(plan.num_partitions(), true));
        Self {
            plan,
            stack_buf: [[K::ZERO; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
            stack_rle: [[0; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
            stack_lens: [0; SWWC_MAX_BUCKETS],
            heap,
        }
    }

    /// Creates an [`IngestSwwcRunStage`] reusing `state`'s pre-admitted heap
    /// staging when `plan.num_partitions() > SWWC_MAX_BUCKETS`.
    ///
    /// Returns `None` if heap scratch admission fails (the refusal is recorded
    /// in `state.oom_err` before any heap allocation occurs).
    #[inline]
    pub(crate) fn from_state(state: &mut WorkerKeyState<K>) -> Option<Self> {
        let plan = state.partition_plan();
        let heap = if plan.num_partitions() > SWWC_MAX_BUCKETS {
            Some(state.take_or_alloc_swwc_heap(true)?)
        } else {
            None
        };
        Some(Self {
            plan,
            stack_buf: [[K::ZERO; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
            stack_rle: [[0; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
            stack_lens: [0; SWWC_MAX_BUCKETS],
            heap,
        })
    }

    /// Stages one pre-collapsed `(key, run_len)` run routed by `hash`, flushing
    /// a full [`INGEST_SWWC_BURST`]-entry burst to `state` when the slot fills.
    #[inline]
    pub(crate) fn push_run(
        &mut self,
        key: K,
        hash: u64,
        run_len: u16,
        state: &mut WorkerKeyState<K>,
    ) {
        let p = self.plan.partition_for_hash(hash);
        let (buf_slot, rle_slot, len_slot) = match &mut self.heap {
            Some(h) => (&mut h.buf[p], &mut h.rle_lens[p], &mut h.lens[p]),
            None => (
                &mut self.stack_buf[p],
                &mut self.stack_rle[p],
                &mut self.stack_lens[p],
            ),
        };
        let cur = usize::from(*len_slot);
        buf_slot[cur] = key;
        rle_slot[cur] = run_len;
        if cur + 1 == INGEST_SWWC_BURST {
            state.push_scatter_rle_burst(p, buf_slot, rle_slot);
            *len_slot = 0;
        } else {
            *len_slot = u8::try_from(cur + 1).expect("burst fits in u8");
        }
    }

    /// Flushes all partial-burst remainders into `state`, pre-admitting
    /// rollover bytes in one batch and returning any heap staging buffer back
    /// to `state` for zero-allocation reuse.
    #[inline]
    pub(crate) fn flush(self, state: &mut WorkerKeyState<K>) {
        let num_parts = self.plan.num_partitions();
        if let Some(mut h) = self.heap {
            state.preadmit_swwc_flush(
                h.lens
                    .iter()
                    .copied()
                    .enumerate()
                    .take(num_parts)
                    .map(|(p, cnt)| (p, usize::from(cnt))),
                true,
            );
            for (p, cnt) in h.lens.iter_mut().enumerate().take(num_parts) {
                let n = usize::from(*cnt);
                if n > 0 {
                    state.push_scatter_rle_burst(p, &h.buf[p][..n], &h.rle_lens[p][..n]);
                    *cnt = 0;
                }
            }
            state.release_scatter_credit();
            state.return_swwc_heap(h);
        } else {
            state.preadmit_swwc_flush(
                self.stack_lens
                    .iter()
                    .copied()
                    .enumerate()
                    .take(num_parts)
                    .map(|(p, cnt)| (p, usize::from(cnt))),
                true,
            );
            for (p, &cnt) in self.stack_lens.iter().enumerate().take(num_parts) {
                let n = usize::from(cnt);
                if n > 0 {
                    state.push_scatter_rle_burst(
                        p,
                        &self.stack_buf[p][..n],
                        &self.stack_rle[p][..n],
                    );
                }
            }
            state.release_scatter_credit();
        }
    }
}

/// SWWC staging buffer with L1 consecutive-key RLE collapsing for count-only
/// (`cols.is_empty()`) ingest scatter.
///
/// Uses stack-resident staging when `plan.num_partitions() <= SWWC_MAX_BUCKETS`
/// and pre-admitted reusable heap staging when `num_partitions > SWWC_MAX_BUCKETS`.
pub(crate) struct IngestRleSwwcStage<K: GroupKey> {
    /// Runtime partition plan governing routing mask and partition count.
    plan: PartitionPlan,
    /// Stack-resident staged keys (`<= SWWC_MAX_BUCKETS` partitions).
    stack_buf: [[K; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
    /// Stack-resident staged RLE run lengths (`<= SWWC_MAX_BUCKETS` partitions).
    stack_rle: [[u16; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
    /// Stack-resident staged entry counts (`<= SWWC_MAX_BUCKETS` partitions).
    stack_lens: [u8; SWWC_MAX_BUCKETS],
    /// Heap-resident staging used only when `num_partitions > SWWC_MAX_BUCKETS`.
    heap: Option<SwwcHeapScratch<K>>,
}

impl<K: GroupKey> IngestRleSwwcStage<K> {
    /// Creates an empty [`IngestRleSwwcStage`] sized for `plan`.
    #[cfg(test)]
    #[inline]
    pub(crate) fn new(plan: PartitionPlan) -> Self {
        let heap = (plan.num_partitions() > SWWC_MAX_BUCKETS)
            .then(|| SwwcHeapScratch::new(plan.num_partitions(), true));
        Self {
            plan,
            stack_buf: [[K::ZERO; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
            stack_rle: [[0; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
            stack_lens: [0; SWWC_MAX_BUCKETS],
            heap,
        }
    }

    /// Creates an [`IngestRleSwwcStage`] reusing `state`'s pre-admitted heap
    /// staging when `plan.num_partitions() > SWWC_MAX_BUCKETS`.
    ///
    /// Returns `None` if heap scratch admission fails (the refusal is recorded
    /// in `state.oom_err` before any heap allocation occurs).
    #[inline]
    pub(super) fn from_state(state: &mut WorkerKeyState<K>) -> Option<Self> {
        let plan = state.partition_plan();
        let heap = if plan.num_partitions() > SWWC_MAX_BUCKETS {
            Some(state.take_or_alloc_swwc_heap(true)?)
        } else {
            None
        };
        Some(Self {
            plan,
            stack_buf: [[K::ZERO; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
            stack_rle: [[0; INGEST_SWWC_BURST]; SWWC_MAX_BUCKETS],
            stack_lens: [0; SWWC_MAX_BUCKETS],
            heap,
        })
    }

    /// Stages one count-only row routed by `hash`, collapsing consecutive
    /// identical keys in L1 and flushing [`INGEST_SWWC_BURST`]-entry bursts
    /// into `state`.
    #[inline]
    pub(crate) fn push(
        &mut self,
        key: K,
        hash: u64,
        store: &StrStore<'_>,
        state: &mut WorkerKeyState<K>,
    ) {
        let p = self.plan.partition_for_hash(hash);
        let (buf_slot, rle_slot, len_slot) = match &mut self.heap {
            Some(h) => (&mut h.buf[p], &mut h.rle_lens[p], &mut h.lens[p]),
            None => (
                &mut self.stack_buf[p],
                &mut self.stack_rle[p],
                &mut self.stack_lens[p],
            ),
        };
        let cur = usize::from(*len_slot);
        if cur > 0 && rle_slot[cur - 1] < u16::MAX {
            match buf_slot[cur - 1].try_eq_key(key, store, &mut state.cmp_scratch) {
                Ok(true) => {
                    rle_slot[cur - 1] += 1;
                    return;
                }
                Ok(false) => {}
                Err(err) => {
                    state.record_err(err);
                    return;
                }
            }
        }
        buf_slot[cur] = key;
        rle_slot[cur] = 1;
        if cur + 1 == INGEST_SWWC_BURST {
            state.push_scatter_rle_burst(p, buf_slot, rle_slot);
            *len_slot = 0;
        } else {
            *len_slot = u8::try_from(cur + 1).expect("burst fits in u8");
        }
    }

    /// Flushes all partial-burst remainders into `state`, pre-admitting
    /// rollover bytes in one batch and returning any heap staging buffer back
    /// to `state` for zero-allocation reuse.
    #[inline]
    pub(crate) fn flush(self, state: &mut WorkerKeyState<K>) {
        let num_parts = self.plan.num_partitions();
        if let Some(mut h) = self.heap {
            state.preadmit_swwc_flush(
                h.lens
                    .iter()
                    .copied()
                    .enumerate()
                    .take(num_parts)
                    .map(|(p, cnt)| (p, usize::from(cnt))),
                true,
            );
            for (p, cnt) in h.lens.iter_mut().enumerate().take(num_parts) {
                let n = usize::from(*cnt);
                if n > 0 {
                    state.push_scatter_rle_burst(p, &h.buf[p][..n], &h.rle_lens[p][..n]);
                    *cnt = 0;
                }
            }
            state.release_scatter_credit();
            state.return_swwc_heap(h);
        } else {
            state.preadmit_swwc_flush(
                self.stack_lens
                    .iter()
                    .copied()
                    .enumerate()
                    .take(num_parts)
                    .map(|(p, cnt)| (p, usize::from(cnt))),
                true,
            );
            for (p, &cnt) in self.stack_lens.iter().enumerate().take(num_parts) {
                let n = usize::from(cnt);
                if n > 0 {
                    state.push_scatter_rle_burst(
                        p,
                        &self.stack_buf[p][..n],
                        &self.stack_rle[p][..n],
                    );
                }
            }
            state.release_scatter_credit();
        }
    }
}
