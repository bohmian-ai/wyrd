//! Owner result header and Top-K selection/sorting with bounded-interval
//! cancellation polling.

use std::cmp::Ordering;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::task::{Context, Wake, Waker};

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use super::region::OWNER_HDR_BYTES;
use super::{MOVING_BIT, RecordDesc};

/// Maximum records or comparisons between cancellation polls (`1,024`).
pub(crate) const CANCEL_POLL_INTERVAL: usize = 1024;

/// Bitmask (`65,535`) for rare fallback token synchronization when a tokio
/// watcher is active.
const SYNC_FALLBACK_MASK: usize = 0xFFFF;

/// Aborts the background [`CancellationToken`] watcher task when the last
/// [`CancelFlag`] clone drops, and holds the shared atomic cancellation state.
struct CancelWatcherState {
    flag: AtomicBool,
    abort: tokio::task::AbortHandle,
}

impl Drop for CancelWatcherState {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

/// Lock-free cooperative cancellation flag backed by an `AtomicBool` mirrored
/// from a [`CancellationToken`] via a lightweight Tokio watcher task when a
/// runtime is active.
///
/// Performs zero heap allocations when no Tokio runtime is active (e.g.
/// synchronous unit tests) and checks `AtomicBool` with `Ordering::Relaxed` in
/// hot loops under a Tokio runtime to avoid `CancellationToken` mutex
/// contention across worker threads.
#[derive(Clone)]
pub(crate) struct CancelFlag {
    token: CancellationToken,
    watcher: Option<Arc<CancelWatcherState>>,
}

impl CancelFlag {
    /// Creates a [`CancelFlag`] synchronized with `token`.
    #[must_use]
    pub(crate) fn new(token: CancellationToken) -> Self {
        let watcher = if token.is_cancelled() {
            None
        } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let state = Arc::new_cyclic(|weak: &std::sync::Weak<CancelWatcherState>| {
                let weak_flag = weak.clone();
                let t = token.clone();
                let abort = handle
                    .spawn(async move {
                        t.cancelled().await;
                        if let Some(s) = weak_flag.upgrade() {
                            s.flag.store(true, AtomicOrdering::Release);
                        }
                    })
                    .abort_handle();
                CancelWatcherState {
                    flag: AtomicBool::new(false),
                    abort,
                }
            });
            Some(state)
        } else {
            None
        };
        Self { token, watcher }
    }

    /// Borrows the underlying [`CancellationToken`] for boundaries and legacy APIs.
    #[inline]
    #[must_use]
    pub(crate) const fn token(&self) -> &CancellationToken {
        &self.token
    }

    /// Checks cancellation cheaply inside hot loops, falling back to
    /// `token.is_cancelled()` only when no async watcher is attached or once
    /// every `65,536` steps (`step > 0 && (step & 0xFFFF) == 0`).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when cancelled.
    #[inline]
    pub(crate) fn check_hot(&self, step: usize) -> DataFusionResult<()> {
        let cancelled = match &self.watcher {
            Some(w) => {
                w.flag.load(AtomicOrdering::Relaxed)
                    || (step > 0 && (step & SYNC_FALLBACK_MASK) == 0 && self.token.is_cancelled())
            }
            None => self.token.is_cancelled(),
        };
        if cancelled {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        Ok(())
    }

    /// Checks both the atomic flag and source [`CancellationToken`] at outer
    /// partition/phase boundaries.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when cancelled.
    #[inline]
    pub(crate) fn check_boundary(&self) -> DataFusionResult<()> {
        let flagged = self
            .watcher
            .as_ref()
            .is_some_and(|w| w.flag.load(AtomicOrdering::Relaxed));
        if flagged || self.token.is_cancelled() {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        Ok(())
    }
}

/// Polls `cancel` and returns DataFusion's standard cancellation error.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when `cancel` is triggered.
#[inline]
pub(crate) fn check_cancel(cancel: &CancellationToken) -> DataFusionResult<()> {
    if cancel.is_cancelled() {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    Ok(())
}

/// Shared wake target backing [`T1CancelRegistration`], publishing confirmed
/// source cancellation with release ordering and ignoring spurious wakes.
struct T1CancelSignal {
    /// Worker-local atomic cancellation bit written with `Release` and polled
    /// with `Acquire`.
    cancelled: AtomicBool,
    /// Shared query cancellation source verified before setting `cancelled`.
    source: CancellationToken,
}

impl Wake for T1CancelSignal {
    /// Publishes cancellation if `self.source` is cancelled.
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    /// Publishes cancellation with release ordering only after confirming
    /// `self.source.is_cancelled()`, ignoring spurious wakes.
    fn wake_by_ref(self: &Arc<Self>) {
        if self.source.is_cancelled() {
            self.cancelled.store(true, AtomicOrdering::Release);
        }
    }
}

/// Worker-lifetime synchronous cancellation publication adapter exposing only
/// `&AtomicBool` to `T1` rollover and pool flush paths without spawning tasks
/// or locking the shared [`CancellationToken`] during execution.
pub(crate) struct T1CancelRegistration {
    /// Shared wake target holding the worker-local atomic cancellation bit.
    signal: Arc<T1CancelSignal>,
    /// Registered cancellation future kept alive until worker teardown so
    /// dropping it unregisters the waiter from `source`.
    _registration: Pin<Box<WaitForCancellationFutureOwned>>,
}

impl T1CancelRegistration {
    /// Registers once against `source` and polls the cancellation future once
    /// synchronously so an already-cancelled token publishes immediately and
    /// any later `source.cancel()` publishes synchronously via `Wake`.
    #[must_use]
    pub(crate) fn new(source: CancellationToken) -> Self {
        let signal = Arc::new(T1CancelSignal {
            cancelled: AtomicBool::new(false),
            source: source.clone(),
        });
        let mut registration = Box::pin(source.cancelled_owned());
        let waker = Waker::from(Arc::clone(&signal));
        let mut cx = Context::from_waker(&waker);
        if registration.as_mut().poll(&mut cx).is_ready() {
            signal.cancelled.store(true, AtomicOrdering::Release);
        }
        Self {
            signal,
            _registration: registration,
        }
    }

    /// Borrows the worker-local atomic flag observed with acquire ordering by
    /// `T1` cold rollover and flush checkpoints.
    #[inline]
    #[must_use]
    pub(crate) fn flag(&self) -> &AtomicBool {
        &self.signal.cancelled
    }
}

/// Persistent bounded-interval cancellation poller spanning repeated short
/// scans so consecutive worst-record searches cannot reset the `1,024`-op
/// budget.
pub(crate) struct CancelPoll<'a> {
    token: &'a CancellationToken,
    flag: Option<&'a CancelFlag>,
    ops: usize,
    #[cfg(test)]
    trip_after_polls: Option<usize>,
    #[cfg(test)]
    polls: usize,
}

impl<'a> CancelPoll<'a> {
    /// Creates a new [`CancelPoll`] backed by `token`.
    #[inline]
    #[must_use]
    pub(crate) const fn new(token: &'a CancellationToken) -> Self {
        Self::with_ops(token, 0)
    }

    /// Creates a [`CancelPoll`] resuming from a persistent `ops` counter so
    /// repeated short worst-record scans cannot reset the `1,024`-op budget.
    #[inline]
    #[must_use]
    pub(crate) const fn with_ops(token: &'a CancellationToken, ops: usize) -> Self {
        Self {
            token,
            flag: None,
            ops,
            #[cfg(test)]
            trip_after_polls: None,
            #[cfg(test)]
            polls: 0,
        }
    }

    /// Creates a [`CancelPoll`] backed by a lock-free [`CancelFlag`] and
    /// resuming from `ops`.
    #[inline]
    #[must_use]
    pub(crate) const fn with_flag(flag: &'a CancelFlag, ops: usize) -> Self {
        Self {
            token: flag.token(),
            flag: Some(flag),
            ops,
            #[cfg(test)]
            trip_after_polls: None,
            #[cfg(test)]
            polls: 0,
        }
    }

    /// Returns the updated operation count to persist across scans.
    #[inline]
    #[must_use]
    pub(crate) const fn ops(&self) -> usize {
        self.ops
    }

    /// Configures deterministic test cancellation on the `n`-th poll (`1`-based).
    #[cfg(test)]
    pub(crate) fn set_trip_after_polls(&mut self, n: Option<usize>) {
        self.trip_after_polls = n;
    }

    /// Returns total cancellation polls executed through this poller.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn polls(&self) -> usize {
        self.polls
    }

    /// Immediately polls cancellation and increments the test poll counter.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `self.token` is cancelled or
    /// trips on this poll.
    #[inline]
    pub(crate) fn poll_now(&mut self) -> DataFusionResult<()> {
        #[cfg(test)]
        {
            self.polls += 1;
            if let Some(target) = self.trip_after_polls
                && self.polls >= target
            {
                self.token.cancel();
                return check_cancel(self.token);
            }
        }
        match self.flag {
            Some(flag) => flag.check_hot(self.ops),
            None => check_cancel(self.token),
        }
    }

    /// Charges `n` operations of bulk work (one pool block's records or one
    /// table-slot chunk) and polls immediately. A flag-backed poller also
    /// checks the source token whenever the persisted count crosses a
    /// `65,536`-op boundary, so consecutive short walks sharing one poller
    /// observe a cancel the watcher has not mirrored yet.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if cancelled.
    #[inline]
    pub(crate) fn charge(&mut self, n: usize) -> DataFusionResult<()> {
        let before = self.ops;
        self.ops = before.saturating_add(n);
        if let Some(flag) = self.flag
            && (before | SYNC_FALLBACK_MASK) != (self.ops | SYNC_FALLBACK_MASK)
        {
            flag.check_boundary()?;
        }
        self.poll_now()
    }

    /// Records one comparison/visit and polls cancellation at least once every
    /// [`CANCEL_POLL_INTERVAL`] operations across calls.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if cancelled.
    #[inline]
    pub(crate) fn step(&mut self) -> DataFusionResult<()> {
        if self.ops.is_multiple_of(CANCEL_POLL_INTERVAL) {
            self.poll_now()?;
        }
        self.ops += 1;
        Ok(())
    }
}

/// Packs two `u32` words into one `u64` word.
#[inline]
#[must_use]
pub(crate) const fn pack_u32_pair(lo: u32, hi: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

/// Unpacks two `u32` words from one `u64` word.
#[inline]
#[must_use]
pub(crate) const fn unpack_u32_pair(w: u64) -> (u32, u32) {
    let bs = w.to_le_bytes();
    (
        u32::from_le_bytes([bs[0], bs[1], bs[2], bs[3]]),
        u32::from_le_bytes([bs[4], bs[5], bs[6], bs[7]]),
    )
}

/// Lightweight owner header state persisted into `result[0..9]`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OwnerHeader {
    /// Current number of kept records or runs in the result slice.
    pub(crate) len: u32,
    /// Target Top-K limit (`0` for unordered/ordered runs).
    pub(crate) n: u32,
    /// Byte offset of the working hash table inside the owner region.
    pub(crate) table_off: u32,
    /// Heap root index (`0` when heapified) or active run count.
    pub(crate) worst: u32,
    /// Byte offset of the Round-2 region (`0` for one-round owners).
    pub(crate) round2_off: u32,
    /// Pending Round-1 slot or dense accumulator index across Round-2 flushes.
    pub(crate) resume: u32,
    /// Total run record payload bytes written into `RUN_OFF..`.
    pub(crate) total_bytes: u64,
    /// Total distinct groups reduced into the owner result.
    pub(crate) groups: u64,
    /// Total Round-1 records folded into Round-2 or dense reduction.
    pub(crate) records: u64,
    /// Count threshold of the current worst retained Top-K record (`0` if `< n`).
    pub(crate) thr: u64,
    /// Minimum observed key-0 datum word (`i64::MAX` when empty).
    pub(crate) key_lo: i64,
    /// Maximum observed key-0 datum word (`i64::MIN` when empty).
    pub(crate) key_hi: i64,
}

impl OwnerHeader {
    /// Persists header fields into the leading 9 words of `result`.
    ///
    /// # Panics
    ///
    /// Panics if `result.len() < 9`.
    pub(crate) fn write_to(&self, result: &mut [u64]) {
        result[0] = pack_u32_pair(self.len, self.n);
        result[1] = pack_u32_pair(self.table_off, self.worst);
        result[2] = pack_u32_pair(self.round2_off, self.resume);
        result[3] = self.total_bytes;
        result[4] = self.groups;
        result[5] = self.records;
        result[6] = self.thr;
        result[7] = u64::from_ne_bytes(self.key_lo.to_ne_bytes());
        result[8] = u64::from_ne_bytes(self.key_hi.to_ne_bytes());
    }
}

/// Inline component capacity in [`KeyTieCmp`] before using a shared slice.
const INLINE_KEY_COMPONENTS: usize = 16;

/// Prepared scalar or fingerprint key-component ordering applied when breaking
/// ties in Top-K.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum KeyWordOrder {
    /// Compare one `u64` key word as signed two's-complement `i64` ascending.
    #[default]
    SignedI64,
    /// Compare one `u64` key word as unsigned `u64` (or raw 64-bit) ascending.
    UnsignedU64,
    /// Compare one `u64` key word as IEEE-754 `f64::total_cmp` ascending.
    Float64,
    /// Compare a 2-word `[lo, hi]` 128-bit fingerprint lexicographically as
    /// `(u64, u64)` ascending.
    Fingerprint128,
}

impl KeyWordOrder {
    /// Returns the number of `u64` image words consumed by one key component
    /// of this ordering kind.
    #[inline]
    #[must_use]
    pub(crate) const fn word_count(self) -> usize {
        match self {
            Self::SignedI64 | Self::UnsignedU64 | Self::Float64 => 1,
            Self::Fingerprint128 => 2,
        }
    }
}

/// Prepared comparison descriptor for one logical key component inside a
/// single or composite Top-K key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) struct KeyComponent {
    /// Ordering applied to this component's image words (`1` or `2` words).
    pub(crate) order: KeyWordOrder,
    /// Optional bit position inside the key's trailing null-flags bitmap
    /// (`flags_word + bit / 64`, bit `bit % 64`), ordering `NULL` last.
    pub(crate) null_bit: Option<u16>,
}

/// Inline-or-shared storage for [`KeyComponent`] descriptors inside [`KeyTieCmp`].
#[derive(Clone, Debug, PartialEq, Eq)]
enum KeyComponents {
    /// Stack-resident component list (`0..=16` logical components).
    Inline {
        items: [KeyComponent; INLINE_KEY_COMPONENTS],
        len: u8,
    },
    /// Shared slice for wide composite keys exceeding 16 components.
    Heap(Arc<[KeyComponent]>),
}

impl Default for KeyComponents {
    /// Returns an empty inline component list.
    fn default() -> Self {
        Self::Inline {
            items: [KeyComponent::default(); INLINE_KEY_COMPONENTS],
            len: 0,
        }
    }
}

impl KeyComponents {
    /// Borrows the configured key component slice.
    #[inline]
    fn as_slice(&self) -> &[KeyComponent] {
        match self {
            Self::Inline { items, len } => &items[..usize::from(*len)],
            Self::Heap(slice) => slice,
        }
    }
}

/// Prepared key-tie comparison semantics carried through Top-K admission,
/// heap replacement, and final sorting independently of distinct reduction.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(crate) struct KeyTieCmp {
    /// Uniform ordering applied across key components when `components` is
    /// empty.
    default_order: KeyWordOrder,
    /// Optional word offset of the nullable key-flags bitmap (`NULLS LAST`).
    flags_word: Option<usize>,
    /// Per-component ordering and nullable-bit metadata for mixed or explicit
    /// composite keys.
    components: KeyComponents,
}

impl KeyTieCmp {
    /// Builds a uniform [`KeyTieCmp`] applying `default_order` across every
    /// logical key component and optional `flags_word` (bit `i` for key `i`).
    #[inline]
    #[must_use]
    pub(crate) const fn uniform(default_order: KeyWordOrder, flags_word: Option<usize>) -> Self {
        Self {
            default_order,
            flags_word,
            components: KeyComponents::Inline {
                items: [KeyComponent {
                    order: KeyWordOrder::SignedI64,
                    null_bit: None,
                }; INLINE_KEY_COMPONENTS],
                len: 0,
            },
        }
    }

    /// Builds a mixed composite [`KeyTieCmp`] from explicit per-component
    /// ordering and nullable-bit metadata.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if `components` is empty or any
    /// component specifies `null_bit: Some(_)` while `flags_word` is `None`.
    pub(crate) fn try_composite(
        components: &[KeyComponent],
        flags_word: Option<usize>,
    ) -> DataFusionResult<Self> {
        if components.is_empty() {
            return Err(DataFusionError::Plan(
                "composite key comparison requires at least one component".to_owned(),
            ));
        }
        if flags_word.is_none() && components.iter().any(|c| c.null_bit.is_some()) {
            return Err(DataFusionError::Plan(
                "nullable key component requires flags_word".to_owned(),
            ));
        }
        let storage = if components.len() <= INLINE_KEY_COMPONENTS {
            let mut items = [KeyComponent::default(); INLINE_KEY_COMPONENTS];
            items[..components.len()].copy_from_slice(components);
            KeyComponents::Inline {
                items,
                len: u8::try_from(components.len()).unwrap_or(0),
            }
        } else {
            KeyComponents::Heap(Arc::from(components))
        };
        Ok(Self {
            default_order: components[0].order,
            flags_word,
            components: storage,
        })
    }

    /// Returns the uniform fallback component order.
    #[inline]
    #[must_use]
    pub(crate) const fn default_order(&self) -> KeyWordOrder {
        self.default_order
    }

    /// Returns the starting word offset of the trailing null-flags bitmap.
    #[inline]
    #[must_use]
    pub(crate) const fn flags_word(&self) -> Option<usize> {
        self.flags_word
    }

    /// Returns the explicit per-component comparison descriptors, if set.
    #[inline]
    #[must_use]
    pub(crate) fn components(&self) -> &[KeyComponent] {
        self.components.as_slice()
    }
}

/// Prepared descriptor and tie-breaking configuration for count-ordered Top-K.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CountTopConfig<'a> {
    /// Physical record or accumulator descriptor.
    pub(crate) desc: &'a RecordDesc,
    /// Slot index of the primary descending `Count` slot.
    pub(crate) count_slot: usize,
    /// Borrowed prepared key tie-break ordering semantics.
    pub(crate) key_cmp: &'a KeyTieCmp,
}

/// Offers one record to the count-ordered Top-K worst-root heap in `result`
/// using `cfg.count_slot` descending and `cfg.key_cmp` ascending on ties.
///
/// Heapifies once when the kept count reaches `k`, then sifts accepted
/// replacements down in place in `O(log k)` comparisons while polling `poll`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `poll` triggers cancellation during
/// heap comparison or maintenance.
pub(crate) fn offer_count_topk(
    result: &mut [u64],
    header: &mut OwnerHeader,
    k: usize,
    cfg: CountTopConfig<'_>,
    rec: &[u64],
    poll: &mut CancelPoll<'_>,
) -> DataFusionResult<()> {
    if k == 0 {
        return Ok(());
    }
    let rw = cfg.desc.words();
    let base = OWNER_HDR_BYTES / 8;
    let len = header.len as usize;

    if len < k {
        let dst = base + len * rw;
        result[dst..dst + rw].copy_from_slice(rec);
        header.len += 1;
        if header.len as usize == k {
            heapify_worst_count(result, base, k, cfg, poll)?;
            header.worst = 0;
            header.thr = worst_count_word(result, base, cfg);
        }
        return Ok(());
    }

    let worst_slice = &result[base..base + rw];
    poll.step()?;
    if count_key_cmp(cfg, rec, worst_slice) == Ordering::Greater {
        result[base..base + rw].copy_from_slice(rec);
        sift_down_worst_count(result, base, k, cfg, 0, poll)?;
        header.worst = 0;
        header.thr = worst_count_word(result, base, cfg);
    }
    Ok(())
}

/// Reads the raw non-moving count word at heap root `result[base..]`.
#[inline]
fn worst_count_word(result: &[u64], base: usize, cfg: CountTopConfig<'_>) -> u64 {
    result[base + cfg.desc.slots[cfg.count_slot].offset] & !MOVING_BIT
}

/// Compares one component image starting at `word_idx` in `a` and `b`
/// according to `order`.
#[inline]
fn compare_component_words(order: KeyWordOrder, a: &[u64], b: &[u64], word_idx: usize) -> Ordering {
    match order {
        KeyWordOrder::SignedI64 => i64::from_ne_bytes(a[word_idx].to_ne_bytes())
            .cmp(&i64::from_ne_bytes(b[word_idx].to_ne_bytes())),
        KeyWordOrder::UnsignedU64 => a[word_idx].cmp(&b[word_idx]),
        KeyWordOrder::Float64 => {
            f64::from_bits(a[word_idx]).total_cmp(&f64::from_bits(b[word_idx]))
        }
        KeyWordOrder::Fingerprint128 => {
            (a[word_idx], a[word_idx + 1]).cmp(&(b[word_idx], b[word_idx + 1]))
        }
    }
}

/// Returns whether component `bit` is marked `NULL` in `rec[flags_word..]`.
#[inline]
fn key_bit_is_null(rec: &[u64], flags_word: usize, bit: usize) -> bool {
    ((rec[flags_word + bit / 64] >> (bit % 64)) & 1) != 0
}

/// Compares two key images in ascending tie-break order (`Ordering::Less` means
/// `a` precedes `b` and wins ties), ordering `NULL` last and skipping the
/// image comparison whenever both keys are `NULL`.
#[inline]
pub(crate) fn compare_keys(cmp: &KeyTieCmp, key_words: usize, a: &[u64], b: &[u64]) -> Ordering {
    let limit = cmp.flags_word.map_or(key_words, |fw| fw.min(key_words));
    let comps = cmp.components();
    if !comps.is_empty() {
        let mut word_idx = 0_usize;
        for comp in comps {
            let w = comp.order.word_count();
            if word_idx + w > limit {
                break;
            }
            if let (Some(fw), Some(bit)) = (cmp.flags_word, comp.null_bit) {
                let bit_idx = usize::from(bit);
                let na = key_bit_is_null(a, fw, bit_idx);
                let nb = key_bit_is_null(b, fw, bit_idx);
                if na != nb {
                    return na.cmp(&nb);
                }
                if na {
                    word_idx += w;
                    continue;
                }
            }
            let ord = compare_component_words(comp.order, a, b, word_idx);
            if ord != Ordering::Equal {
                return ord;
            }
            word_idx += w;
        }
        return Ordering::Equal;
    }

    let w = cmp.default_order.word_count();
    let mut word_idx = 0_usize;
    let mut key_idx = 0_usize;
    while word_idx + w <= limit {
        if let Some(fw) = cmp.flags_word {
            let na = key_bit_is_null(a, fw, key_idx);
            let nb = key_bit_is_null(b, fw, key_idx);
            if na != nb {
                return na.cmp(&nb);
            }
            if na {
                word_idx += w;
                key_idx += 1;
                continue;
            }
        }
        let ord = compare_component_words(cmp.default_order, a, b, word_idx);
        if ord != Ordering::Equal {
            return ord;
        }
        word_idx += w;
        key_idx += 1;
    }
    Ordering::Equal
}

/// Compares two records by `(count_slot ascending, keys descending)` so
/// `Ordering::Greater` means `a` is strictly *better* than `b` for Top-K.
#[inline]
fn count_key_cmp(cfg: CountTopConfig<'_>, a: &[u64], b: &[u64]) -> Ordering {
    let off = cfg.desc.slots[cfg.count_slot].offset;
    let ca = i64::from_ne_bytes((a[off] & !MOVING_BIT).to_ne_bytes());
    let cb = i64::from_ne_bytes((b[off] & !MOVING_BIT).to_ne_bytes());
    ca.cmp(&cb)
        .then_with(|| compare_keys(cfg.key_cmp, cfg.desc.key_words, b, a))
}

/// Restores the worst-root heap invariant downward from `start` over `0..len`
/// while polling cancellation on each comparison.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `poll` triggers cancellation.
fn sift_down_worst_count(
    result: &mut [u64],
    base: usize,
    len: usize,
    cfg: CountTopConfig<'_>,
    start: usize,
    poll: &mut CancelPoll<'_>,
) -> DataFusionResult<()> {
    let rw = cfg.desc.words();
    let mut i = start;
    loop {
        let l = 2 * i + 1;
        let r = 2 * i + 2;
        let mut m = i;
        if l < len {
            poll.step()?;
            let left = &result[base + l * rw..base + (l + 1) * rw];
            let cur = &result[base + m * rw..base + (m + 1) * rw];
            if count_key_cmp(cfg, left, cur) == Ordering::Less {
                m = l;
            }
        }
        if r < len {
            poll.step()?;
            let right = &result[base + r * rw..base + (r + 1) * rw];
            let cur = &result[base + m * rw..base + (m + 1) * rw];
            if count_key_cmp(cfg, right, cur) == Ordering::Less {
                m = r;
            }
        }
        if m == i {
            return Ok(());
        }
        swap_slices(result, base + i * rw, base + m * rw, rw);
        i = m;
    }
}

/// Builds a worst-root heap in place over `result[base..base + len * rw]`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `poll` triggers cancellation.
fn heapify_worst_count(
    result: &mut [u64],
    base: usize,
    len: usize,
    cfg: CountTopConfig<'_>,
    poll: &mut CancelPoll<'_>,
) -> DataFusionResult<()> {
    for i in (0..len / 2).rev() {
        sift_down_worst_count(result, base, len, cfg, i, poll)?;
    }
    Ok(())
}

/// Sorts retained count Top-K records in descending best-first order via
/// worst-root heapsort while polling cancellation at least every
/// [`CANCEL_POLL_INTERVAL`] comparisons.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `poll` triggers cancellation during
/// sorting.
pub(crate) fn sort_count_topk(
    result: &mut [u64],
    len: usize,
    cfg: CountTopConfig<'_>,
    poll: &mut CancelPoll<'_>,
) -> DataFusionResult<()> {
    if len <= 1 {
        return Ok(());
    }
    let rw = cfg.desc.words();
    let base = OWNER_HDR_BYTES / 8;
    heapify_worst_count(result, base, len, cfg, poll)?;
    for end in (1..len).rev() {
        swap_slices(result, base, base + end * rw, rw);
        sift_down_worst_count(result, base, end, cfg, 0, poll)?;
    }
    Ok(())
}

/// Prepared descriptor and comparison configuration for key-ordered Top-K.
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct KeyTopConfig<'a> {
    /// Physical record descriptor.
    pub(crate) desc: &'a RecordDesc,
    /// Borrowed prepared key ordering semantics.
    pub(crate) key_cmp: &'a KeyTieCmp,
}

/// Offers one record to the key-ordered Top-K array using `cfg.key_cmp`
/// ascending while polling cancellation every [`CANCEL_POLL_INTERVAL`]
/// operations across calls.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `poll` triggers cancellation during
/// worst-key selection.
#[cfg(test)]
pub(crate) fn offer_key_topk(
    result: &mut [u64],
    header: &mut OwnerHeader,
    k: usize,
    cfg: KeyTopConfig<'_>,
    rec: &[u64],
    poll: &mut CancelPoll<'_>,
) -> DataFusionResult<()> {
    if k == 0 {
        return Ok(());
    }
    let rw = cfg.desc.words();
    let kw = cfg.desc.key_words;
    let base = OWNER_HDR_BYTES / 8;
    let len = header.len as usize;
    if len < k {
        let dst = base + len * rw;
        result[dst..dst + rw].copy_from_slice(rec);
        header.len += 1;
        return Ok(());
    }
    let mut max_idx = 0;
    for i in 1..len {
        poll.step()?;
        let cur = &result[base + i * rw..base + (i + 1) * rw];
        let max_rec = &result[base + max_idx * rw..base + (max_idx + 1) * rw];
        if compare_keys(cfg.key_cmp, kw, cur, max_rec) == Ordering::Greater {
            max_idx = i;
        }
    }
    poll.step()?;
    let max_rec = &result[base + max_idx * rw..base + (max_idx + 1) * rw];
    if compare_keys(cfg.key_cmp, kw, rec, max_rec) == Ordering::Less {
        let dst = base + max_idx * rw;
        result[dst..dst + rw].copy_from_slice(rec);
    }
    Ok(())
}

/// Sorts retained key Top-K records in ascending `cfg.key_cmp` order while
/// polling cancellation at least every [`CANCEL_POLL_INTERVAL`] comparisons.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `poll` triggers cancellation during
/// sorting.
#[cfg(test)]
pub(crate) fn sort_key_topk(
    result: &mut [u64],
    len: usize,
    cfg: KeyTopConfig<'_>,
    poll: &mut CancelPoll<'_>,
) -> DataFusionResult<()> {
    let rw = cfg.desc.words();
    let kw = cfg.desc.key_words;
    let base = OWNER_HDR_BYTES / 8;
    for i in 0..len {
        let mut best = i;
        for j in (i + 1)..len {
            poll.step()?;
            let rj = &result[base + j * rw..base + (j + 1) * rw];
            let rb = &result[base + best * rw..base + (best + 1) * rw];
            if compare_keys(cfg.key_cmp, kw, rj, rb) == Ordering::Less {
                best = j;
            }
        }
        if best != i {
            swap_slices(result, base + i * rw, base + best * rw, rw);
        }
    }
    Ok(())
}

/// Swaps two disjoint `len`-word record slices at `a_off` and `b_off` in `buf`.
///
/// # Panics
///
/// Panics if `a_off + len > buf.len()` or `b_off + len > buf.len()`.
#[inline]
fn swap_slices(buf: &mut [u64], a_off: usize, b_off: usize, len: usize) {
    for k in 0..len {
        buf.swap(a_off + k, b_off + k);
    }
}
