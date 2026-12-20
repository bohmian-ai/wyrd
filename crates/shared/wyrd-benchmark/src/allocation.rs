//! Lock-free process-wide requested-allocation window accounting.
//!
//! Compiled only with the `bench` feature. The binary's global allocator calls
//! the hook functions ([`allocated`], [`allocated_zeroed`], [`alloc_failed`],
//! [`reallocated`], [`realloc_failed`], [`deallocated`]) after each allocator
//! call completes. Until [`enable`] or [`open_window`] runs, every hook is a
//! single relaxed atomic load.
//!
//! Once enabled, continuous process-wide live bytes are tracked across window
//! boundaries so allocations that outlive a window or a request remain
//! balanced when freed later. Window lifecycle methods ([`open_window`],
//! [`close_window`], [`enable`], [`disable`], [`status`]) enforce a single
//! active window owner and run strictly outside allocator hooks.
//!
//! Closing a window clears the open bit and waits only for threads that had
//! already acquired an in-flight ticket on the closing slot, guaranteeing no
//! partially published sample is read and no new allocator call can stall the
//! close. All accounting is explicitly process-wide; concurrent worker and
//! background allocations are included.

use std::error::Error;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};

/// Where a benchmark server's metrics listener reads status (`GET`) and opens
/// a measurement window (`POST`).
pub const PATH: &str = "/benchmark/allocations";

/// Where a benchmark server's metrics listener closes the active measurement
/// window (`POST`) and returns its published [`AllocationWindowSnapshot`].
pub const CLOSE_PATH: &str = "/benchmark/allocations/close";

/// Environment variable enabling continuous live-byte tracking at startup (`"1"`).
pub const TRACKING_ENV: &str = "WYRD_BENCH_ALLOCATION_TRACKING";

/// Bit set in `AllocationCollector::gate` while continuous live tracking is
/// enabled.
const TRACKING_BIT: u64 = 1 << 0;

/// Bit set in `AllocationCollector::gate` while a window is open and accepting
/// samples into the active slot.
const WINDOW_OPEN_BIT: u64 = 1 << 1;

/// Bit selecting which of the two window counter slots (`0` or `1`) is active.
const SLOT_BIT: u64 = 1 << 2;

/// Bit set in `AllocationCollector::gate` while `open_window` drains
/// tracking-only hooks and captures the window's opening live state.
const TRANSITION_BIT: u64 = 1 << 3;

/// Number of bits reserved for each in-flight updater counter.
const IN_FLIGHT_BITS: u32 = 20;

/// Maximum concurrent in-flight updaters representable per counter field.
const IN_FLIGHT_MASK: u64 = (1_u64 << IN_FLIGHT_BITS) - 1;

/// Bit offset of slot 0's in-flight updater count in `gate`.
const SLOT0_SHIFT: u32 = 4;

/// Bit offset of slot 1's in-flight updater count in `gate`.
const SLOT1_SHIFT: u32 = 4 + IN_FLIGHT_BITS;

/// Bit offset of tracking-only hooks' in-flight updater count in `gate`.
const TRACKING_SHIFT: u32 = 4 + IN_FLIGHT_BITS * 2;

/// Single-ticket increment for tracking-only hooks' in-flight count.
const TRACKING_IN_FLIGHT_STEP: u64 = 1_u64 << TRACKING_SHIFT;

/// Process-wide collector wired to the server binary's global allocator.
static COLLECTOR: AllocationCollector = AllocationCollector::new();

/// Scope to which exact requested-allocation counts are attributed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AllocationAttribution {
    /// Includes all allocations made anywhere in the process (workers,
    /// request handlers, and background tasks).
    ProcessWide,
}

/// Errors returned by window lifecycle transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocationWindowError {
    /// [`AllocationCollector::open_window`] was called while a window was
    /// already active.
    AlreadyOpen,
    /// [`AllocationCollector::close_window`] was called with no active window.
    NoActiveWindow,
    /// [`AllocationCollector::disable`] was called while a window was active.
    WindowActive,
    /// The monotonic window epoch counter reached `u64::MAX`.
    EpochOverflow,
}

impl fmt::Display for AllocationWindowError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyOpen => formatter.write_str("an allocation window is already active"),
            Self::NoActiveWindow => formatter.write_str("no allocation window is active"),
            Self::WindowActive => {
                formatter.write_str("cannot disable tracking while an allocation window is active")
            }
            Self::EpochOverflow => formatter.write_str("allocation window epoch overflowed u64"),
        }
    }
}

impl Error for AllocationWindowError {}

/// Exact process-wide requested-allocation measurements for one closed window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllocationWindowSnapshot {
    /// Monotonically increasing window epoch (starts at `1`).
    pub epoch: u64,
    /// Attribution scope; always [`AllocationAttribution::ProcessWide`].
    pub attribution: AllocationAttribution,
    /// Successful `alloc` calls (excludes `alloc_zeroed`).
    pub alloc_calls: u64,
    /// Successful `alloc_zeroed` calls.
    pub alloc_zeroed_calls: u64,
    /// Successful `realloc` calls (growth, shrink, and same-size).
    pub realloc_calls: u64,
    /// `dealloc` calls.
    pub dealloc_calls: u64,
    /// Failed `alloc` or `alloc_zeroed` calls that returned null.
    pub failed_alloc_calls: u64,
    /// Failed `realloc` calls that returned null.
    pub failed_realloc_calls: u64,
    /// Requested bytes across successful `alloc`, `alloc_zeroed`, and
    /// `realloc` (`new_size`).
    pub requested_bytes: u64,
    /// Original sizes passed to `dealloc`.
    pub freed_bytes: u64,
    /// Positive live-byte contributions in this window (`alloc`,
    /// `alloc_zeroed`, and `realloc` growth).
    pub live_added_bytes: u64,
    /// Negative live-byte contributions in this window (`dealloc` and
    /// `realloc` shrink).
    pub live_removed_bytes: u64,
    /// Continuous process live bytes when this window opened.
    pub start_live_bytes: u64,
    /// Continuous process live bytes when this window closed.
    pub end_live_bytes: u64,
    /// Peak continuous process live bytes observed during this window.
    pub peak_live_bytes: u64,
    /// Free or shrink events that exceeded tracked continuous live bytes.
    pub underflow_calls: u64,
    /// Total bytes by which free or shrink events exceeded tracked continuous
    /// live bytes.
    pub underflow_bytes: u64,
    /// Whether any window counter or continuous live balance overflowed `u64`.
    pub overflow: bool,
    /// Whether continuous live-byte accounting is valid (no live-byte
    /// overflow or underflow occurred since tracking was enabled or during
    /// this window).
    pub live_bytes_valid: bool,
    /// Whether the observation is valid (`!overflow && live_bytes_valid`).
    pub valid: bool,
}

/// Validity state of the continuous process-wide live-byte balance since
/// tracking was enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveBalanceState {
    /// No live-byte overflow or underflow has occurred since enabling.
    Valid,
    /// At least one live-byte addition or size conversion overflowed `u64`.
    Overflow,
    /// At least one free or shrink exceeded tracked live bytes.
    Underflow,
    /// Both overflow and underflow have occurred since enabling.
    OverflowAndUnderflow,
}

impl LiveBalanceState {
    /// Combines sticky overflow and underflow flags into a single state.
    #[must_use]
    pub const fn from_flags(overflow: bool, underflow: bool) -> Self {
        match (overflow, underflow) {
            (false, false) => Self::Valid,
            (true, false) => Self::Overflow,
            (false, true) => Self::Underflow,
            (true, true) => Self::OverflowAndUnderflow,
        }
    }

    /// Whether the continuous live balance is free of overflow and underflow.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        matches!(self, Self::Valid)
    }

    /// Whether the continuous live balance overflowed `u64` since enabling.
    #[must_use]
    pub const fn has_overflow(self) -> bool {
        matches!(self, Self::Overflow | Self::OverflowAndUnderflow)
    }

    /// Whether the continuous live balance underflowed since enabling.
    #[must_use]
    pub const fn has_underflow(self) -> bool {
        matches!(self, Self::Underflow | Self::OverflowAndUnderflow)
    }
}

/// Read-only status of the process-wide allocation collector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllocationStatus {
    /// Attribution scope; always [`AllocationAttribution::ProcessWide`].
    pub attribution: AllocationAttribution,
    /// Whether continuous live-byte tracking is currently enabled.
    pub tracking_enabled: bool,
    /// Whether a measurement window is currently open.
    pub window_open: bool,
    /// Epoch of the active window, or `None` when idle.
    pub active_epoch: Option<u64>,
    /// Current continuous live bytes tracked since enabling.
    pub live_bytes: u64,
    /// Highest continuous live bytes tracked since enabling.
    pub peak_live_bytes: u64,
    /// Validity state of continuous live-byte accounting since enabling.
    pub live_balance: LiveBalanceState,
    /// Most recently closed window snapshot, if any.
    pub last_window: Option<AllocationWindowSnapshot>,
}

/// Per-window atomic counters for one half of the double buffer.
struct WindowSlot {
    /// Successful `alloc` calls.
    alloc_calls: AtomicU64,
    /// Successful `alloc_zeroed` calls.
    alloc_zeroed_calls: AtomicU64,
    /// Successful `realloc` calls.
    realloc_calls: AtomicU64,
    /// `dealloc` calls.
    dealloc_calls: AtomicU64,
    /// Failed `alloc` or `alloc_zeroed` calls.
    failed_alloc_calls: AtomicU64,
    /// Failed `realloc` calls.
    failed_realloc_calls: AtomicU64,
    /// Sum of requested bytes on successful `alloc`, `alloc_zeroed`, and
    /// `realloc` (`new_size`).
    requested_bytes: AtomicU64,
    /// Sum of original sizes passed to `dealloc`.
    freed_bytes: AtomicU64,
    /// Positive live-byte contributions in this window.
    live_added_bytes: AtomicU64,
    /// Negative live-byte contributions in this window.
    live_removed_bytes: AtomicU64,
    /// Peak continuous process live bytes observed during this window.
    peak_live_bytes: AtomicU64,
    /// Free or shrink events exceeding tracked continuous live bytes.
    underflow_calls: AtomicU64,
    /// Bytes exceeding tracked continuous live bytes.
    underflow_bytes: AtomicU64,
    /// Sticky overflow flag for this window.
    overflow: AtomicBool,
    /// Sticky live-byte underflow flag inherited at open or set in this window.
    live_underflow: AtomicBool,
}

impl WindowSlot {
    /// Zeroed preallocated slot.
    const fn new() -> Self {
        Self {
            alloc_calls: AtomicU64::new(0),
            alloc_zeroed_calls: AtomicU64::new(0),
            realloc_calls: AtomicU64::new(0),
            dealloc_calls: AtomicU64::new(0),
            failed_alloc_calls: AtomicU64::new(0),
            failed_realloc_calls: AtomicU64::new(0),
            requested_bytes: AtomicU64::new(0),
            freed_bytes: AtomicU64::new(0),
            live_added_bytes: AtomicU64::new(0),
            live_removed_bytes: AtomicU64::new(0),
            peak_live_bytes: AtomicU64::new(0),
            underflow_calls: AtomicU64::new(0),
            underflow_bytes: AtomicU64::new(0),
            overflow: AtomicBool::new(false),
            live_underflow: AtomicBool::new(false),
        }
    }

    /// Zeros every counter field before opening a window on this slot.
    ///
    /// Caller guarantees no allocator hook holds an in-flight ticket on this
    /// slot and `WINDOW_OPEN_BIT` is clear.
    fn reset_counters(&self) {
        self.alloc_calls.store(0, Ordering::Relaxed);
        self.alloc_zeroed_calls.store(0, Ordering::Relaxed);
        self.realloc_calls.store(0, Ordering::Relaxed);
        self.dealloc_calls.store(0, Ordering::Relaxed);
        self.failed_alloc_calls.store(0, Ordering::Relaxed);
        self.failed_realloc_calls.store(0, Ordering::Relaxed);
        self.requested_bytes.store(0, Ordering::Relaxed);
        self.freed_bytes.store(0, Ordering::Relaxed);
        self.live_added_bytes.store(0, Ordering::Relaxed);
        self.live_removed_bytes.store(0, Ordering::Relaxed);
        self.peak_live_bytes.store(0, Ordering::Relaxed);
        self.underflow_calls.store(0, Ordering::Relaxed);
        self.underflow_bytes.store(0, Ordering::Relaxed);
        self.overflow.store(false, Ordering::Relaxed);
        self.live_underflow.store(false, Ordering::Relaxed);
    }

    /// Seeds the slot's opening live state after tracking-only hooks drain.
    fn set_start_state(&self, start_live_bytes: u64, start_overflow: bool, start_underflow: bool) {
        self.peak_live_bytes
            .store(start_live_bytes, Ordering::Relaxed);
        self.overflow.store(start_overflow, Ordering::Relaxed);
        self.live_underflow
            .store(start_underflow, Ordering::Relaxed);
    }

    /// Reads a quiescent slot into a published snapshot.
    ///
    /// Derives `end_live_bytes` strictly from `start_live_bytes` and the
    /// live-byte deltas admitted to this window so post-close tracking-only
    /// updates cannot affect the published balance.
    fn snapshot(&self, epoch: u64, start_live_bytes: u64) -> AllocationWindowSnapshot {
        let live_added_bytes = self.live_added_bytes.load(Ordering::Relaxed);
        let live_removed_bytes = self.live_removed_bytes.load(Ordering::Relaxed);
        let underflow_calls = self.underflow_calls.load(Ordering::Relaxed);
        let underflow_bytes = self.underflow_bytes.load(Ordering::Relaxed);
        let mut overflow = self.overflow.load(Ordering::Acquire);
        let mut live_underflow = self.live_underflow.load(Ordering::Acquire) || underflow_calls > 0;
        let added_total = u128::from(start_live_bytes) + u128::from(live_added_bytes);
        let removed_total = u128::from(live_removed_bytes);
        let end_live_bytes = if let Some(net) = added_total.checked_sub(removed_total) {
            if let Ok(value) = u64::try_from(net) {
                value
            } else {
                overflow = true;
                u64::MAX
            }
        } else {
            live_underflow = true;
            0
        };
        let live_bytes_valid = !overflow && !live_underflow;
        AllocationWindowSnapshot {
            epoch,
            attribution: AllocationAttribution::ProcessWide,
            alloc_calls: self.alloc_calls.load(Ordering::Relaxed),
            alloc_zeroed_calls: self.alloc_zeroed_calls.load(Ordering::Relaxed),
            realloc_calls: self.realloc_calls.load(Ordering::Relaxed),
            dealloc_calls: self.dealloc_calls.load(Ordering::Relaxed),
            failed_alloc_calls: self.failed_alloc_calls.load(Ordering::Relaxed),
            failed_realloc_calls: self.failed_realloc_calls.load(Ordering::Relaxed),
            requested_bytes: self.requested_bytes.load(Ordering::Relaxed),
            freed_bytes: self.freed_bytes.load(Ordering::Relaxed),
            live_added_bytes,
            live_removed_bytes,
            start_live_bytes,
            end_live_bytes,
            peak_live_bytes: self.peak_live_bytes.load(Ordering::Relaxed),
            underflow_calls,
            underflow_bytes,
            overflow,
            live_bytes_valid,
            valid: !overflow && live_bytes_valid,
        }
    }
}

/// Control-plane state guarded outside allocator hooks.
struct Lifecycle {
    /// Whether a measurement window is currently open.
    window_open: bool,
    /// Epoch of the active window when `window_open` is true.
    active_epoch: u64,
    /// Slot index (`0` or `1`) of the active window.
    active_slot: usize,
    /// Continuous live bytes captured when the active window opened.
    start_live_bytes: u64,
    /// Last assigned window epoch.
    next_epoch: u64,
    /// Slot index (`0` or `1`) to assign to the next window.
    next_slot: usize,
    /// Most recently published snapshot from [`AllocationCollector::close_window`].
    last_snapshot: Option<AllocationWindowSnapshot>,
}

impl Lifecycle {
    /// Initial idle lifecycle state.
    const fn new() -> Self {
        Self {
            window_open: false,
            active_epoch: 0,
            active_slot: 0,
            start_live_bytes: 0,
            next_epoch: 0,
            next_slot: 0,
            last_snapshot: None,
        }
    }
}

/// Lock-free, preallocated collector for process-wide requested allocations.
///
/// Allocator hooks never touch [`Self::lifecycle`], allocate, log, read a
/// clock, block on a mutex, publish to a channel, or unwind.
pub struct AllocationCollector {
    /// Packed tracking, window-open, active-slot, and per-slot in-flight counts.
    gate: AtomicU64,
    /// Continuous process live bytes tracked since enabling.
    live_bytes: AtomicU64,
    /// Highest continuous process live bytes tracked since enabling.
    global_peak_live_bytes: AtomicU64,
    /// Sticky overflow flag for continuous live bytes.
    global_live_overflow: AtomicBool,
    /// Sticky underflow flag for continuous live bytes.
    global_live_underflow: AtomicBool,
    /// Double-buffered window counter slots.
    slots: [WindowSlot; 2],
    /// Lifecycle state touched strictly outside allocator hooks.
    lifecycle: Mutex<Lifecycle>,
}

/// Outcome of entering an allocator hook.
enum HookEntry<'a> {
    /// Continuous tracking is disabled; perform no accounting.
    Disabled,
    /// Continuous tracking is enabled with no open window; holds a
    /// tracking-only in-flight ticket.
    TrackingOnly {
        /// Collector that owns the ticket.
        collector: &'a AllocationCollector,
    },
    /// Window is open; holds an in-flight ticket on `slot_idx`.
    Window {
        /// Collector that owns the ticket.
        collector: &'a AllocationCollector,
        /// Active slot index (`0` or `1`).
        slot_idx: usize,
    },
}

impl HookEntry<'_> {
    /// Reference to the active window slot, if any.
    fn slot(&self) -> Option<&WindowSlot> {
        match self {
            Self::Window {
                collector,
                slot_idx,
            } => Some(&collector.slots[*slot_idx]),
            Self::Disabled | Self::TrackingOnly { .. } => None,
        }
    }
}

impl Drop for HookEntry<'_> {
    /// Releases the in-flight ticket held by this hook invocation.
    fn drop(&mut self) {
        match *self {
            Self::Disabled => {}
            Self::TrackingOnly { collector } => {
                collector
                    .gate
                    .fetch_sub(TRACKING_IN_FLIGHT_STEP, Ordering::Release);
            }
            Self::Window {
                collector,
                slot_idx,
            } => {
                collector
                    .gate
                    .fetch_sub(in_flight_step(slot_idx), Ordering::Release);
            }
        }
    }
}

impl Default for AllocationCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl AllocationCollector {
    /// Creates a disabled, zeroed collector with all state preallocated inline.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            gate: AtomicU64::new(0),
            live_bytes: AtomicU64::new(0),
            global_peak_live_bytes: AtomicU64::new(0),
            global_live_overflow: AtomicBool::new(false),
            global_live_underflow: AtomicBool::new(false),
            slots: [WindowSlot::new(), WindowSlot::new()],
            lifecycle: Mutex::new(Lifecycle::new()),
        }
    }

    /// Resets live-byte accounting counters when starting a fresh tracking epoch.
    fn reset_live_accounting(&self) {
        self.live_bytes.store(0, Ordering::Relaxed);
        self.global_peak_live_bytes.store(0, Ordering::Relaxed);
        self.global_live_overflow.store(false, Ordering::Release);
        self.global_live_underflow.store(false, Ordering::Release);
    }

    /// Enables continuous process-wide live-byte tracking. Calling while
    /// already enabled is a no-op that preserves the current live balance.
    pub fn enable(&self) {
        let _lifecycle = self.lock_lifecycle();
        if self.gate.load(Ordering::Acquire) & TRACKING_BIT != 0 {
            return;
        }
        self.reset_live_accounting();
        self.gate.fetch_or(TRACKING_BIT, Ordering::Release);
    }

    /// Disables continuous live-byte tracking when no window is open and waits
    /// for any in-flight tracking-only hooks to drain.
    ///
    /// # Errors
    ///
    /// Returns [`AllocationWindowError::WindowActive`] if a window is still
    /// open.
    pub fn disable(&self) -> Result<(), AllocationWindowError> {
        let lifecycle = self.lock_lifecycle();
        if lifecycle.window_open {
            return Err(AllocationWindowError::WindowActive);
        }
        let mut gate = self.gate.fetch_and(!TRACKING_BIT, Ordering::AcqRel);
        while tracking_in_flight_count(gate) != 0 {
            std::hint::spin_loop();
            gate = self.gate.load(Ordering::Acquire);
        }
        Ok(())
    }

    /// Opens a new process-wide measurement window, enabling continuous live
    /// tracking if it is not already enabled.
    ///
    /// When tracking is already enabled, drains in-flight tracking-only hooks
    /// under `TRANSITION_BIT` before capturing the opening live state so
    /// concurrent tracking-only updates cannot straddle the window boundary.
    ///
    /// Returns the window's monotonic epoch number.
    ///
    /// # Errors
    ///
    /// Returns [`AllocationWindowError::AlreadyOpen`] when another window is
    /// active, or [`AllocationWindowError::EpochOverflow`] if the epoch counter
    /// is exhausted.
    pub fn open_window(&self) -> Result<u64, AllocationWindowError> {
        let mut lifecycle = self.lock_lifecycle();
        if lifecycle.window_open {
            return Err(AllocationWindowError::AlreadyOpen);
        }
        let epoch = lifecycle
            .next_epoch
            .checked_add(1)
            .ok_or(AllocationWindowError::EpochOverflow)?;
        let slot_idx = lifecycle.next_slot;
        self.slots[slot_idx].reset_counters();

        let (start_live_bytes, start_overflow, start_underflow) =
            if self.gate.load(Ordering::Acquire) & TRACKING_BIT == 0 {
                self.reset_live_accounting();
                (0, false, false)
            } else {
                let mut gate = self.gate.fetch_or(TRANSITION_BIT, Ordering::AcqRel);
                while tracking_in_flight_count(gate) != 0 {
                    std::hint::spin_loop();
                    gate = self.gate.load(Ordering::Acquire);
                }
                (
                    self.live_bytes.load(Ordering::Acquire),
                    self.global_live_overflow.load(Ordering::Acquire),
                    self.global_live_underflow.load(Ordering::Acquire),
                )
            };

        self.slots[slot_idx].set_start_state(start_live_bytes, start_overflow, start_underflow);
        self.activate_slot(slot_idx);
        lifecycle.window_open = true;
        lifecycle.active_epoch = epoch;
        lifecycle.active_slot = slot_idx;
        lifecycle.start_live_bytes = start_live_bytes;
        lifecycle.next_epoch = epoch;
        lifecycle.next_slot = 1 - slot_idx;
        Ok(epoch)
    }

    /// Closes the active measurement window, waits for all in-flight updaters
    /// on the closing slot to drain, and publishes its snapshot.
    ///
    /// Continuous live-byte tracking remains enabled across window boundaries.
    /// The snapshot's closing live balance is derived strictly from the
    /// opening balance and updates admitted to this window.
    ///
    /// # Errors
    ///
    /// Returns [`AllocationWindowError::NoActiveWindow`] when no window is
    /// open.
    pub fn close_window(&self) -> Result<AllocationWindowSnapshot, AllocationWindowError> {
        let mut lifecycle = self.lock_lifecycle();
        if !lifecycle.window_open {
            return Err(AllocationWindowError::NoActiveWindow);
        }
        let slot_idx = lifecycle.active_slot;
        let epoch = lifecycle.active_epoch;
        let start_live_bytes = lifecycle.start_live_bytes;

        // Atomically close the window and pause new post-close tracking-only
        // hooks via `TRANSITION_BIT` until all in-flight updaters on `slot_idx`
        // have finished updating `slot.peak_live_bytes`, preventing post-close
        // allocations from contaminating the closing window's peak.
        let mut gate = self
            .gate
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                Some((cur & !WINDOW_OPEN_BIT) | TRANSITION_BIT)
            })
            .unwrap_or_else(|cur| cur);
        while in_flight_count(gate, slot_idx) != 0 {
            std::hint::spin_loop();
            gate = self.gate.load(Ordering::Acquire);
        }

        let snapshot = self.slots[slot_idx].snapshot(epoch, start_live_bytes);
        self.gate.fetch_and(!TRANSITION_BIT, Ordering::Release);
        lifecycle.window_open = false;
        lifecycle.last_snapshot = Some(snapshot);
        Ok(snapshot)
    }

    /// Returns the collector's current read-only status and last published
    /// window snapshot without modifying any active window.
    #[must_use]
    pub fn status(&self) -> AllocationStatus {
        let lifecycle = self.lock_lifecycle();
        let tracking_enabled = self.gate.load(Ordering::Acquire) & TRACKING_BIT != 0;
        AllocationStatus {
            attribution: AllocationAttribution::ProcessWide,
            tracking_enabled,
            window_open: lifecycle.window_open,
            active_epoch: lifecycle.window_open.then_some(lifecycle.active_epoch),
            live_bytes: self.live_bytes.load(Ordering::Acquire),
            peak_live_bytes: self.global_peak_live_bytes.load(Ordering::Acquire),
            live_balance: LiveBalanceState::from_flags(
                self.global_live_overflow.load(Ordering::Acquire),
                self.global_live_underflow.load(Ordering::Acquire),
            ),
            last_window: lifecycle.last_snapshot,
        }
    }

    /// Records a successful `alloc(size)`.
    #[inline]
    pub fn record_alloc(&self, size: usize) {
        self.record_alloc_u64(size_to_u64(size), false);
    }

    /// Records a successful `alloc_zeroed(size)`.
    #[inline]
    pub fn record_alloc_zeroed(&self, size: usize) {
        self.record_alloc_u64(size_to_u64(size), true);
    }

    /// Records a failed `alloc` or `alloc_zeroed` call that returned null.
    #[inline]
    pub fn record_alloc_failed(&self) {
        let entry = self.enter();
        if let Some(slot) = entry.slot() {
            checked_add_atomic(&slot.failed_alloc_calls, 1, &slot.overflow);
        }
    }

    /// Records a successful `realloc(old_size, new_size)`.
    #[inline]
    pub fn record_realloc(&self, old_size: usize, new_size: usize) {
        self.record_realloc_u64(size_to_u64(old_size), size_to_u64(new_size));
    }

    /// Records a failed `realloc` call that returned null, leaving live bytes
    /// unchanged.
    #[inline]
    pub fn record_realloc_failed(&self) {
        let entry = self.enter();
        if let Some(slot) = entry.slot() {
            checked_add_atomic(&slot.failed_realloc_calls, 1, &slot.overflow);
        }
    }

    /// Records a `dealloc(size)` regardless of freeing thread.
    #[inline]
    pub fn record_dealloc(&self, size: usize) {
        self.record_dealloc_u64(size_to_u64(size));
    }

    /// Records a successful `alloc` or `alloc_zeroed` with an explicit `u64`
    /// byte count (`None` indicates size conversion overflow).
    #[inline]
    fn record_alloc_u64(&self, size: Option<u64>, zeroed: bool) {
        let entry = self.enter();
        if matches!(entry, HookEntry::Disabled) {
            return;
        }
        let Some(bytes) = size else {
            self.mark_overflow(entry.slot());
            return;
        };
        let slot = entry.slot();
        if let Some(slot) = slot {
            let calls = if zeroed {
                &slot.alloc_zeroed_calls
            } else {
                &slot.alloc_calls
            };
            checked_add_atomic(calls, 1, &slot.overflow);
            checked_add_atomic(&slot.requested_bytes, bytes, &slot.overflow);
            checked_add_atomic(&slot.live_added_bytes, bytes, &slot.overflow);
        }
        self.add_live(bytes, slot);
    }

    /// Records a successful `realloc` with explicit `u64` byte counts.
    #[inline]
    fn record_realloc_u64(&self, old_size: Option<u64>, new_size: Option<u64>) {
        let entry = self.enter();
        if matches!(entry, HookEntry::Disabled) {
            return;
        }
        let (Some(old_bytes), Some(new_bytes)) = (old_size, new_size) else {
            self.mark_overflow(entry.slot());
            return;
        };
        let slot = entry.slot();
        if let Some(slot) = slot {
            checked_add_atomic(&slot.realloc_calls, 1, &slot.overflow);
            checked_add_atomic(&slot.requested_bytes, new_bytes, &slot.overflow);
        }
        if let Some(growth) = new_bytes.checked_sub(old_bytes) {
            if let Some(slot) = slot {
                checked_add_atomic(&slot.live_added_bytes, growth, &slot.overflow);
            }
            self.add_live(growth, slot);
        } else {
            let shrink = old_bytes - new_bytes;
            if let Some(slot) = slot {
                checked_add_atomic(&slot.live_removed_bytes, shrink, &slot.overflow);
            }
            self.sub_live(shrink, slot);
        }
    }

    /// Records a `dealloc` with an explicit `u64` byte count.
    #[inline]
    fn record_dealloc_u64(&self, size: Option<u64>) {
        let entry = self.enter();
        if matches!(entry, HookEntry::Disabled) {
            return;
        }
        let Some(bytes) = size else {
            self.mark_overflow(entry.slot());
            return;
        };
        let slot = entry.slot();
        if let Some(slot) = slot {
            checked_add_atomic(&slot.dealloc_calls, 1, &slot.overflow);
            checked_add_atomic(&slot.freed_bytes, bytes, &slot.overflow);
            checked_add_atomic(&slot.live_removed_bytes, bytes, &slot.overflow);
        }
        self.sub_live(bytes, slot);
    }

    /// Acquires an in-flight ticket for tracking-only mode or the active
    /// window slot.
    #[inline]
    fn enter(&self) -> HookEntry<'_> {
        let mut gate = self.gate.load(Ordering::Relaxed);
        if gate & TRACKING_BIT == 0 {
            return HookEntry::Disabled;
        }
        loop {
            if gate & TRACKING_BIT == 0 {
                return HookEntry::Disabled;
            }
            if gate & TRANSITION_BIT != 0 {
                std::hint::spin_loop();
                gate = self.gate.load(Ordering::Acquire);
                continue;
            }
            if gate & WINDOW_OPEN_BIT == 0 {
                if tracking_in_flight_count(gate) == IN_FLIGHT_MASK {
                    self.global_live_overflow.store(true, Ordering::Release);
                    return HookEntry::Disabled;
                }
                let next = gate + TRACKING_IN_FLIGHT_STEP;
                match self.gate.compare_exchange_weak(
                    gate,
                    next,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => return HookEntry::TrackingOnly { collector: self },
                    Err(observed) => gate = observed,
                }
                continue;
            }
            let slot_idx = usize::from(gate & SLOT_BIT != 0);
            if in_flight_count(gate, slot_idx) == IN_FLIGHT_MASK {
                self.mark_overflow(Some(&self.slots[slot_idx]));
                return HookEntry::Disabled;
            }
            let next = gate + in_flight_step(slot_idx);
            match self
                .gate
                .compare_exchange_weak(gate, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    return HookEntry::Window {
                        collector: self,
                        slot_idx,
                    };
                }
                Err(observed) => gate = observed,
            }
        }
    }

    /// Adds `delta` to continuous `live_bytes` and updates peak balances,
    /// marking overflow on `u64` exhaustion.
    #[inline]
    fn add_live(&self, delta: u64, slot: Option<&WindowSlot>) {
        if delta == 0 {
            return;
        }
        let mut current = self.live_bytes.load(Ordering::Relaxed);
        loop {
            let Some(next) = current.checked_add(delta) else {
                self.live_bytes.store(u64::MAX, Ordering::Relaxed);
                self.global_peak_live_bytes
                    .store(u64::MAX, Ordering::Relaxed);
                self.mark_overflow(slot);
                if let Some(slot) = slot {
                    slot.peak_live_bytes.store(u64::MAX, Ordering::Relaxed);
                }
                return;
            };
            match self.live_bytes.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    self.global_peak_live_bytes
                        .fetch_max(next, Ordering::Relaxed);
                    if let Some(slot) = slot {
                        slot.peak_live_bytes.fetch_max(next, Ordering::Relaxed);
                    }
                    return;
                }
                Err(observed) => current = observed,
            }
        }
    }

    /// Subtracts `delta` from continuous `live_bytes`, saturating at `0` and
    /// recording any underflow from pre-enable frees.
    #[inline]
    fn sub_live(&self, delta: u64, slot: Option<&WindowSlot>) {
        if delta == 0 {
            return;
        }
        let mut current = self.live_bytes.load(Ordering::Relaxed);
        loop {
            let (next, underflow) = match current.checked_sub(delta) {
                Some(next) => (next, 0),
                None => (0, delta - current),
            };
            match self.live_bytes.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    if underflow > 0 {
                        self.global_live_underflow.store(true, Ordering::Release);
                        if let Some(slot) = slot {
                            slot.live_underflow.store(true, Ordering::Release);
                            checked_add_atomic(&slot.underflow_calls, 1, &slot.overflow);
                            checked_add_atomic(&slot.underflow_bytes, underflow, &slot.overflow);
                        }
                    }
                    return;
                }
                Err(observed) => current = observed,
            }
        }
    }

    /// Sets sticky overflow flags on the global live balance and active slot.
    #[inline]
    fn mark_overflow(&self, slot: Option<&WindowSlot>) {
        self.global_live_overflow.store(true, Ordering::Release);
        if let Some(slot) = slot {
            slot.overflow.store(true, Ordering::Release);
        }
    }

    /// Atomically selects `slot_idx`, clears `TRANSITION_BIT`, and enables
    /// both tracking and window open.
    fn activate_slot(&self, slot_idx: usize) {
        let mut current = self.gate.load(Ordering::Acquire);
        loop {
            let mut next =
                (current & !(SLOT_BIT | TRANSITION_BIT)) | TRACKING_BIT | WINDOW_OPEN_BIT;
            if slot_idx == 1 {
                next |= SLOT_BIT;
            }
            match self.gate.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(observed) => current = observed,
            }
        }
    }

    /// Locks lifecycle state, recovering from poison since lifecycle updates
    /// never leave hooks inconsistent.
    fn lock_lifecycle(&self) -> MutexGuard<'_, Lifecycle> {
        self.lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Converts a requested byte size to `u64`, returning `None` on overflow.
#[inline]
fn size_to_u64(size: usize) -> Option<u64> {
    u64::try_from(size).ok()
}

/// Returns the bit offset for `slot_idx`'s in-flight updater count in `gate`.
#[inline]
const fn slot_in_flight_shift(slot_idx: usize) -> u32 {
    if slot_idx == 0 {
        SLOT0_SHIFT
    } else {
        SLOT1_SHIFT
    }
}

/// Extracts `slot_idx`'s in-flight updater count from `gate`.
#[inline]
const fn in_flight_count(gate: u64, slot_idx: usize) -> u64 {
    (gate >> slot_in_flight_shift(slot_idx)) & IN_FLIGHT_MASK
}

/// Extracts tracking-only hooks' in-flight updater count from `gate`.
#[inline]
const fn tracking_in_flight_count(gate: u64) -> u64 {
    (gate >> TRACKING_SHIFT) & IN_FLIGHT_MASK
}

/// Returns the single-ticket increment for `slot_idx`'s in-flight field.
#[inline]
const fn in_flight_step(slot_idx: usize) -> u64 {
    1_u64 << slot_in_flight_shift(slot_idx)
}

/// Atomically adds `delta` to `target`, setting `overflow` and saturating at
/// `u64::MAX` on overflow.
#[inline]
fn checked_add_atomic(target: &AtomicU64, delta: u64, overflow: &AtomicBool) {
    if delta == 0 {
        return;
    }
    let mut current = target.load(Ordering::Relaxed);
    loop {
        let Some(next) = current.checked_add(delta) else {
            overflow.store(true, Ordering::Release);
            target.store(u64::MAX, Ordering::Relaxed);
            return;
        };
        match target.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return,
            Err(observed) => current = observed,
        }
    }
}

/// Enables continuous live-byte tracking on the process collector.
pub fn enable() {
    COLLECTOR.enable();
}

/// Disables continuous live-byte tracking on the process collector.
///
/// # Errors
///
/// Returns [`AllocationWindowError::WindowActive`] when a window is still open.
pub fn disable() -> Result<(), AllocationWindowError> {
    COLLECTOR.disable()
}

/// Opens a new process-wide requested-allocation window.
///
/// # Errors
///
/// Returns [`AllocationWindowError::AlreadyOpen`] when a window is already
/// active, or [`AllocationWindowError::EpochOverflow`] if the epoch counter is
/// exhausted.
pub fn open_window() -> Result<u64, AllocationWindowError> {
    COLLECTOR.open_window()
}

/// Closes the active process-wide requested-allocation window and returns its
/// snapshot.
///
/// # Errors
///
/// Returns [`AllocationWindowError::NoActiveWindow`] when no window is open.
pub fn close_window() -> Result<AllocationWindowSnapshot, AllocationWindowError> {
    COLLECTOR.close_window()
}

/// Returns the process collector's current read-only status.
#[must_use]
pub fn status() -> AllocationStatus {
    COLLECTOR.status()
}

/// Reports a successful `alloc(size)` to the process collector.
#[inline]
pub fn allocated(size: usize) {
    COLLECTOR.record_alloc(size);
}

/// Reports a successful `alloc_zeroed(size)` to the process collector.
#[inline]
pub fn allocated_zeroed(size: usize) {
    COLLECTOR.record_alloc_zeroed(size);
}

/// Reports a failed `alloc` or `alloc_zeroed` to the process collector.
#[inline]
pub fn alloc_failed() {
    COLLECTOR.record_alloc_failed();
}

/// Reports a successful `realloc(old_size, new_size)` to the process collector.
#[inline]
pub fn reallocated(old_size: usize, new_size: usize) {
    COLLECTOR.record_realloc(old_size, new_size);
}

/// Reports a failed `realloc` to the process collector.
#[inline]
pub fn realloc_failed() {
    COLLECTOR.record_realloc_failed();
}

/// Reports a `dealloc(size)` to the process collector.
#[inline]
pub fn deallocated(size: usize) {
    COLLECTOR.record_dealloc(size);
}

#[cfg(test)]
mod tests {
    use std::hint::black_box;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::Instant;

    use super::{
        AllocationAttribution, AllocationCollector, AllocationWindowError,
        AllocationWindowSnapshot, HookEntry, TRANSITION_BIT, WINDOW_OPEN_BIT,
    };

    /// Disabled collection performs no accounting and leaves live bytes zero.
    #[test]
    fn disabled_collection_records_nothing() {
        let collector = AllocationCollector::new();
        collector.record_alloc(128);
        collector.record_alloc_zeroed(256);
        collector.record_alloc_failed();
        collector.record_realloc(128, 512);
        collector.record_realloc_failed();
        collector.record_dealloc(512);

        let status = collector.status();
        assert!(!status.tracking_enabled);
        assert!(!status.window_open);
        assert_eq!(status.live_bytes, 0);
        assert_eq!(status.peak_live_bytes, 0);
        assert!(!status.live_balance.has_overflow());
        assert!(!status.live_balance.has_underflow());
        assert!(status.live_balance.is_valid());
        assert_eq!(status.last_window, None);
    }

    /// Covers successful alloc, zeroed alloc, failed alloc, realloc growth,
    /// realloc shrink, same-size realloc, failed realloc, and dealloc.
    #[test]
    fn tracks_alloc_zeroed_resize_and_failures() {
        let collector = AllocationCollector::new();
        assert_eq!(collector.open_window().expect("window opens"), 1);

        collector.record_alloc(100);
        collector.record_alloc_zeroed(200);
        collector.record_alloc_failed();
        collector.record_realloc(100, 350); // +250 live
        collector.record_realloc(350, 150); // -200 live
        collector.record_realloc(150, 150); // +0 live
        collector.record_realloc_failed();
        collector.record_dealloc(150);
        collector.record_dealloc(200);

        let snap = collector.close_window().expect("window closes");
        assert_eq!(snap.epoch, 1);
        assert_eq!(snap.attribution, AllocationAttribution::ProcessWide);
        assert_eq!(snap.alloc_calls, 1);
        assert_eq!(snap.alloc_zeroed_calls, 1);
        assert_eq!(snap.realloc_calls, 3);
        assert_eq!(snap.dealloc_calls, 2);
        assert_eq!(snap.failed_alloc_calls, 1);
        assert_eq!(snap.failed_realloc_calls, 1);
        assert_eq!(snap.requested_bytes, 100 + 200 + 350 + 150 + 150);
        assert_eq!(snap.freed_bytes, 150 + 200);
        assert_eq!(snap.live_added_bytes, 100 + 200 + 250);
        assert_eq!(snap.live_removed_bytes, 200 + 150 + 200);
        assert_eq!(snap.start_live_bytes, 0);
        assert_eq!(snap.end_live_bytes, 0);
        assert_eq!(snap.peak_live_bytes, 550);
        assert_eq!(snap.underflow_calls, 0);
        assert_eq!(snap.underflow_bytes, 0);
        assert!(!snap.overflow);
        assert!(snap.live_bytes_valid);
        assert!(snap.valid);
    }

    /// Allocations made on one thread and freed on another refund the exact
    /// original live size independently of the freeing thread.
    #[test]
    fn cross_thread_free_refunds_exact_live_bytes() {
        let collector = Arc::new(AllocationCollector::new());
        collector.open_window().expect("window opens");

        let producer = Arc::clone(&collector);
        thread::spawn(move || {
            producer.record_alloc(4096);
            producer.record_alloc_zeroed(1024);
        })
        .join()
        .expect("producer joins");

        let consumer = Arc::clone(&collector);
        thread::spawn(move || {
            consumer.record_dealloc(4096);
            consumer.record_dealloc(1024);
        })
        .join()
        .expect("consumer joins");

        let snap = collector.close_window().expect("window closes");
        assert_eq!(snap.alloc_calls, 1);
        assert_eq!(snap.alloc_zeroed_calls, 1);
        assert_eq!(snap.dealloc_calls, 2);
        assert_eq!(snap.requested_bytes, 5120);
        assert_eq!(snap.freed_bytes, 5120);
        assert_eq!(snap.start_live_bytes, 0);
        assert_eq!(snap.end_live_bytes, 0);
        assert_eq!(snap.peak_live_bytes, 5120);
        assert!(snap.live_bytes_valid);
        assert!(snap.valid);
    }

    /// Allocations crossing both window start and end boundaries stay balanced
    /// across repeated start/stop cycles while tracking stays enabled.
    #[test]
    fn allocations_crossing_window_boundaries_and_repeated_windows() {
        let collector = AllocationCollector::new();
        collector.enable();
        // Crosses into window 1.
        collector.record_alloc(500);
        assert!(collector.status().tracking_enabled && collector.status().live_bytes == 500);

        // Window 1: sees 500 start live, frees 500, allocates 800 that survives.
        assert_eq!(collector.open_window().expect("window 1 opens"), 1);
        collector.record_dealloc(500);
        collector.record_alloc(800);
        let w1 = collector.close_window().expect("window 1 closes");
        assert_eq!(w1.start_live_bytes, 500);
        assert_eq!(w1.end_live_bytes, 800);
        assert_eq!(w1.peak_live_bytes, 800);
        assert!(w1.underflow_calls == 0 && w1.live_bytes_valid && w1.valid);

        // Inter-window allocation while tracking stays continuously enabled.
        collector.record_alloc(200);

        // Window 2: sees 1000 start live, frees both survivors.
        assert_eq!(collector.open_window().expect("window 2 opens"), 2);
        collector.record_dealloc(800);
        collector.record_dealloc(200);
        let w2 = collector.close_window().expect("window 2 closes");
        assert_eq!(w2.start_live_bytes, 1000);
        assert_eq!(w2.end_live_bytes, 0);
        assert_eq!(w2.peak_live_bytes, 1000);
        assert_eq!(w2.requested_bytes, 0);
        assert_eq!(w2.freed_bytes, 1000);
        assert_eq!(w2.underflow_calls, 0);
        assert!(w2.valid);

        // Window 3: exercises slot reuse after slot 0 -> 1 -> 0 wrap.
        assert_eq!(collector.open_window().expect("window 3 opens"), 3);
        collector.record_alloc(64);
        let w3 = collector.close_window().expect("window 3 closes");
        assert_eq!(w3.epoch, 3);
        assert_eq!(w3.alloc_calls, 1);
        assert_eq!(w3.requested_bytes, 64);
        assert_eq!(w3.start_live_bytes, 0);
        assert_eq!(w3.end_live_bytes, 64);
        assert_eq!(collector.status().last_window, Some(w3));

        // Free of a pre-enable block after disabling and re-enabling reports
        // underflow and invalidates live-byte accounting.
        collector.disable().expect("disable succeeds when idle");
        collector.enable();
        collector.open_window().expect("window 4 opens");
        collector.record_dealloc(300);
        let w4 = collector.close_window().expect("window 4 closes");
        assert_eq!(w4.end_live_bytes, 0);
        assert_eq!(w4.underflow_calls, 1);
        assert_eq!(w4.underflow_bytes, 300);
        assert!(!w4.overflow);
        assert!(!w4.live_bytes_valid);
        assert!(!w4.valid);
    }

    /// Single active window owner refuses duplicate open, premature close, and
    /// disabling while a window is open.
    #[test]
    fn enforces_single_active_window_owner() {
        let collector = AllocationCollector::new();
        assert_eq!(
            collector.close_window(),
            Err(AllocationWindowError::NoActiveWindow)
        );
        assert_eq!(collector.open_window(), Ok(1));
        assert_eq!(
            collector.open_window(),
            Err(AllocationWindowError::AlreadyOpen)
        );
        assert_eq!(
            collector.disable(),
            Err(AllocationWindowError::WindowActive)
        );
        assert!(collector.close_window().is_ok());
        assert_eq!(
            collector.close_window(),
            Err(AllocationWindowError::NoActiveWindow)
        );
        assert_eq!(collector.disable(), Ok(()));
    }

    /// Overflow in live bytes, requested bytes, or call counters marks the
    /// window observation invalid instead of wrapping.
    #[test]
    fn overflow_marks_observation_invalid() {
        let collector = AllocationCollector::new();
        collector.open_window().expect("window opens");
        collector.record_alloc_u64(Some(u64::MAX - 10), false);
        collector.record_alloc_u64(Some(64), false);
        let snap = collector.close_window().expect("window closes");
        assert!(snap.overflow);
        assert!(!snap.valid);
        assert_eq!(snap.requested_bytes, u64::MAX);
        assert_eq!(snap.end_live_bytes, u64::MAX);
        assert_eq!(snap.peak_live_bytes, u64::MAX);

        // Counter overflow (via size conversion failure) also invalidates.
        let counter_collector = AllocationCollector::new();
        counter_collector.open_window().expect("window opens");
        counter_collector.record_alloc_u64(None, false);
        let snap = counter_collector.close_window().expect("window closes");
        assert!(snap.overflow);
        assert!(!snap.valid);

        // Call-count overflow directly on the slot marks overflow.
        let call_collector = AllocationCollector::new();
        call_collector.open_window().expect("window opens");
        call_collector.slots[0]
            .alloc_calls
            .store(u64::MAX, Ordering::Relaxed);
        call_collector.record_alloc(16);
        let snap = call_collector.close_window().expect("window closes");
        assert!(snap.overflow);
        assert!(!snap.live_bytes_valid);
        assert!(!snap.valid);
        assert_eq!(snap.alloc_calls, u64::MAX);
    }

    /// Pre-enable frees that underflow live bytes invalidate live accounting
    /// (both in-window and tracking-only before open) while preserving exact
    /// requested-allocation counters and keeping `overflow` false.
    #[test]
    fn underflow_invalidates_live_accounting_and_preserves_request_counters() {
        let collector = AllocationCollector::new();
        collector.open_window().expect("window 1 opens");
        collector.record_alloc(100);
        collector.record_dealloc(300);
        let w1 = collector.close_window().expect("window 1 closes");
        assert_eq!(w1.alloc_calls, 1);
        assert_eq!(w1.dealloc_calls, 1);
        assert_eq!(w1.requested_bytes, 100);
        assert_eq!(w1.freed_bytes, 300);
        assert_eq!(w1.underflow_calls, 1);
        assert_eq!(w1.underflow_bytes, 200);
        assert!(!w1.overflow);
        assert!(!w1.live_bytes_valid);
        assert!(!w1.valid);
        assert!(collector.status().live_balance.has_underflow());

        // Subsequent window stays invalid because live balance was corrupted.
        collector.open_window().expect("window 2 opens");
        collector.record_alloc(64);
        let w2 = collector.close_window().expect("window 2 closes");
        assert_eq!(w2.alloc_calls, 1);
        assert_eq!(w2.requested_bytes, 64);
        assert_eq!(w2.underflow_calls, 0);
        assert!(!w2.overflow);
        assert!(!w2.live_bytes_valid);
        assert!(!w2.valid);

        // Resetting via disable/enable clears the sticky underflow flag.
        collector.disable().expect("disable succeeds");
        collector.enable();
        assert!(!collector.status().live_balance.has_underflow());

        // Tracking-only underflow before opening a window also invalidates it.
        collector.record_dealloc(512);
        assert!(collector.status().live_balance.has_underflow());
        collector.open_window().expect("window 3 opens");
        collector.record_alloc(128);
        let w3 = collector.close_window().expect("window 3 closes");
        assert_eq!(w3.alloc_calls, 1);
        assert_eq!(w3.requested_bytes, 128);
        assert_eq!(w3.underflow_calls, 0);
        assert!(!w3.overflow);
        assert!(!w3.live_bytes_valid);
        assert!(!w3.valid);
    }

    /// Post-close tracking-only allocations executing after `WINDOW_OPEN_BIT`
    /// clears cannot alter the closing window's derived balance, peak, or
    /// validity, while remaining reflected in global live bytes and the next
    /// window.
    #[test]
    fn close_window_ignores_post_close_tracking_only_updates() {
        let collector = Arc::new(AllocationCollector::new());
        collector.open_window().expect("window 1 opens");
        collector.record_alloc(1024);

        let held_ticket = collector.enter();
        assert!(matches!(held_ticket, HookEntry::Window { slot_idx: 0, .. }));

        let closer_collector = Arc::clone(&collector);
        let closer = thread::spawn(move || closer_collector.close_window());

        while collector.gate.load(Ordering::Acquire) & WINDOW_OPEN_BIT != 0 {
            std::hint::spin_loop();
        }

        // Post-close tracking-only updates on another thread wait on
        // `TRANSITION_BIT` while the closing slot ticket drains so they cannot
        // contaminate `w1`'s live bytes or peak, then apply cleanly afterward.
        let post_close_collector = Arc::clone(&collector);
        let post_close = thread::spawn(move || {
            post_close_collector.record_alloc(4096);
            post_close_collector.record_alloc(8192);
        });
        thread::yield_now();

        drop(held_ticket);
        let w1 = closer
            .join()
            .expect("closer joins")
            .expect("window 1 closes");
        post_close.join().expect("post-close thread joins");
        assert_eq!(collector.live_bytes.load(Ordering::Acquire), 13_312);
        assert_eq!(w1.start_live_bytes, 0);
        assert_eq!(w1.live_added_bytes, 1024);
        assert_eq!(w1.live_removed_bytes, 0);
        assert_eq!(w1.end_live_bytes, 1024);
        assert_eq!(w1.peak_live_bytes, 1024);
        assert_eq!(w1.underflow_calls, 0);
        assert!(!w1.overflow);
        assert!(w1.live_bytes_valid);
        assert!(w1.valid);

        let status = collector.status();
        assert_eq!(status.live_bytes, 13_312);
        assert!(!status.live_balance.has_underflow());

        collector.open_window().expect("window 2 opens");
        let w2 = collector.close_window().expect("window 2 closes");
        assert_eq!(w2.start_live_bytes, 13_312);
        assert_eq!(w2.end_live_bytes, 13_312);
        assert!(w2.live_bytes_valid);
        assert!(w2.valid);
    }

    /// A post-close tracking-only underflow does not invalidate the closing
    /// window, and propagates to status and subsequent windows.
    #[test]
    fn close_window_ignores_post_close_tracking_only_underflow() {
        let collector = Arc::new(AllocationCollector::new());
        collector.open_window().expect("window 1 opens");
        collector.record_alloc(100);

        let held_ticket = collector.enter();
        assert!(matches!(held_ticket, HookEntry::Window { slot_idx: 0, .. }));

        let closer_collector = Arc::clone(&collector);
        let closer = thread::spawn(move || closer_collector.close_window());

        while collector.gate.load(Ordering::Acquire) & WINDOW_OPEN_BIT != 0 {
            std::hint::spin_loop();
        }

        // A concurrent post-close deallocation (and a post-close allocation)
        // must wait for `TRANSITION_BIT` while `held_ticket` drains, so
        // neither can contaminate `w1`'s peak or underflow state.
        let post_close_collector = Arc::clone(&collector);
        let post_close = thread::spawn(move || {
            post_close_collector.record_alloc(10_000);
            post_close_collector.record_dealloc(20_000);
        });
        thread::yield_now();

        drop(held_ticket);
        let w1 = closer
            .join()
            .expect("closer joins")
            .expect("window 1 closes");
        post_close.join().expect("post-close thread joins");
        assert!(collector.global_live_underflow.load(Ordering::Acquire));
        assert_eq!(w1.start_live_bytes, 0);
        assert_eq!(w1.end_live_bytes, 100);
        assert_eq!(w1.peak_live_bytes, 100);
        assert_eq!(w1.underflow_calls, 0);
        assert!(!w1.overflow);
        assert!(w1.live_bytes_valid);
        assert!(w1.valid);

        assert!(collector.status().live_balance.has_underflow());
        collector.open_window().expect("window 2 opens");
        let w2 = collector.close_window().expect("window 2 closes");
        assert!(!w2.overflow);
        assert!(!w2.live_bytes_valid);
        assert!(!w2.valid);
    }

    /// In-flight tracking-only updates started before `open_window` are
    /// drained under `TRANSITION_BIT` so they are captured in
    /// `start_live_bytes` and cannot straddle the opening boundary.
    #[test]
    fn open_window_drains_in_flight_tracking_only_updates() {
        let collector = Arc::new(AllocationCollector::new());
        collector.enable();
        collector.record_alloc(500);

        let held_tracking = collector.enter();
        assert!(matches!(held_tracking, HookEntry::TrackingOnly { .. }));

        let opener_collector = Arc::clone(&collector);
        let opener = thread::spawn(move || opener_collector.open_window());

        while collector.gate.load(Ordering::Acquire) & TRANSITION_BIT == 0 {
            std::hint::spin_loop();
        }

        collector.add_live(200, None);
        drop(held_tracking);

        let epoch = opener
            .join()
            .expect("opener joins")
            .expect("window 1 opens");
        assert_eq!(epoch, 1);

        collector.record_alloc(100);
        let w1 = collector.close_window().expect("window 1 closes");
        assert_eq!(w1.start_live_bytes, 700);
        assert_eq!(w1.live_added_bytes, 100);
        assert_eq!(w1.live_removed_bytes, 0);
        assert_eq!(w1.end_live_bytes, 800);
        assert_eq!(w1.peak_live_bytes, 800);
        assert!(w1.live_bytes_valid);
        assert!(w1.valid);
    }

    /// Measures disabled vs enabled hook overhead deterministically and checks
    /// the disabled fast path stays strictly cheaper than enabled accounting.
    #[test]
    fn disabled_hook_overhead_is_lower_than_enabled() {
        const ITERATIONS: usize = 200_000;

        let collector = AllocationCollector::new();
        let disabled_start = Instant::now();
        for i in 0..ITERATIONS {
            let size = black_box(64 + (i & 63));
            collector.record_alloc(size);
            collector.record_dealloc(size);
        }
        let disabled_elapsed = disabled_start.elapsed();
        assert_eq!(collector.status().live_bytes, 0);

        collector.open_window().expect("window opens");
        let enabled_start = Instant::now();
        for i in 0..ITERATIONS {
            let size = black_box(64 + (i & 63));
            collector.record_alloc(size);
            collector.record_dealloc(size);
        }
        let enabled_elapsed = enabled_start.elapsed();
        let snap = collector.close_window().expect("window closes");

        assert_eq!(snap.alloc_calls, ITERATIONS as u64);
        assert_eq!(snap.dealloc_calls, ITERATIONS as u64);
        assert!(snap.valid);
        assert!(
            disabled_elapsed < enabled_elapsed,
            "expected disabled hook ({disabled_elapsed:?}) to be faster than enabled ({enabled_elapsed:?})"
        );
    }

    /// Concurrent allocations and frees racing against repeated window closes
    /// publish internally consistent snapshots with zero lost or partial writes.
    #[test]
    fn concurrent_close_excludes_partial_updates_and_conserves_totals() {
        const WORKERS: usize = 4;
        const OPS_PER_WINDOW: usize = 4_000;
        const WINDOWS: usize = 8;

        let collector = Arc::new(AllocationCollector::new());
        collector.enable();
        let stop = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(Barrier::new(WORKERS + 1));
        let total_allocs = Arc::new(AtomicU64::new(0));
        let total_frees = Arc::new(AtomicU64::new(0));
        let total_requested = Arc::new(AtomicU64::new(0));

        let mut snapshots: Vec<AllocationWindowSnapshot> = Vec::with_capacity(WINDOWS);
        collector.open_window().expect("initial window opens");

        thread::scope(|scope| {
            for worker in 0..WORKERS {
                let collector = Arc::clone(&collector);
                let stop = Arc::clone(&stop);
                let barrier = Arc::clone(&barrier);
                let total_allocs = Arc::clone(&total_allocs);
                let total_frees = Arc::clone(&total_frees);
                let total_requested = Arc::clone(&total_requested);
                scope.spawn(move || {
                    let size = (worker + 1) * 32;
                    barrier.wait();
                    while !stop.load(Ordering::Relaxed) {
                        collector.record_alloc(size);
                        total_allocs.fetch_add(1, Ordering::Relaxed);
                        total_requested.fetch_add(size as u64, Ordering::Relaxed);
                        collector.record_dealloc(size);
                        total_frees.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }

            barrier.wait();
            for window in 0..WINDOWS {
                for _ in 0..OPS_PER_WINDOW {
                    std::hint::spin_loop();
                }
                let snap = collector.close_window().expect("window closes cleanly");
                assert!(snap.valid, "window {} overflowed", snap.epoch);
                assert_eq!(snap.alloc_zeroed_calls, 0);
                assert_eq!(snap.realloc_calls, 0);
                assert_eq!(snap.failed_alloc_calls, 0);
                assert_eq!(snap.failed_realloc_calls, 0);
                assert_eq!(snap.live_added_bytes, snap.requested_bytes);
                assert_eq!(snap.live_removed_bytes, snap.freed_bytes);
                assert_eq!(snap.underflow_calls, 0);
                snapshots.push(snap);
                if window + 1 < WINDOWS {
                    collector.open_window().expect("next window opens");
                }
            }
            stop.store(true, Ordering::Release);
        });

        // After all workers stop, continuous live bytes must return to zero.
        let status = collector.status();
        assert_eq!(status.live_bytes, 0);
        assert_eq!(snapshots.len(), WINDOWS);
        assert_eq!(
            total_allocs.load(Ordering::Relaxed),
            total_frees.load(Ordering::Relaxed)
        );
        // Window totals never exceed process totals produced during the run.
        let summed_allocs: u64 = snapshots.iter().map(|s| s.alloc_calls).sum();
        let summed_requested: u64 = snapshots.iter().map(|s| s.requested_bytes).sum();
        assert!(summed_allocs <= total_allocs.load(Ordering::Relaxed));
        assert!(summed_requested <= total_requested.load(Ordering::Relaxed));
        // Epochs are strictly consecutive.
        for (idx, snap) in snapshots.iter().enumerate() {
            assert_eq!(snap.epoch, (idx + 1) as u64);
        }
    }
}
