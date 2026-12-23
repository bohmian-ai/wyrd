//! Thread-local allocation counting for test binaries.
//!
//! Test binaries that measure per-thread heap allocations or observe exact
//! allocation sizes install [`CountingAllocator`] as their `#[global_allocator]`
//! rather than duplicating an `unsafe impl GlobalAlloc`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    /// Bytes this thread has requested from [`CountingAllocator`].
    static ALLOCATED: Cell<usize> = const { Cell::new(0) };
}

/// Global allocator forwarding every request to [`System`] while recording
/// per-thread requested bytes and optionally invoking an allocation-free
/// observer callback.
pub struct CountingAllocator {
    /// Optional per-allocation callback; must never allocate, lock, or panic.
    observer: Option<fn(usize)>,
}

impl CountingAllocator {
    /// Constructs a counting allocator that records per-thread requested bytes.
    #[must_use]
    pub const fn new() -> Self {
        Self { observer: None }
    }

    /// Constructs a counting allocator that also notifies `observer` with every
    /// requested allocation size before forwarding to [`System`].
    ///
    /// `observer` executes inside `GlobalAlloc` hooks and must never allocate,
    /// acquire locks that can re-enter allocation, log, or panic.
    #[must_use]
    pub const fn with_observer(observer: fn(usize)) -> Self {
        Self {
            observer: Some(observer),
        }
    }

    /// Runs `work` and returns its result alongside the bytes this thread
    /// requested meanwhile (growth included, frees not subtracted).
    pub fn measure<T>(work: impl FnOnce() -> T) -> (T, usize) {
        let before = ALLOCATED.get();
        let result = work();
        (result, ALLOCATED.get() - before)
    }

    /// Adds `bytes` to this thread's count and notifies any installed observer;
    /// a no-op for the thread-local counter once thread-local storage is gone.
    fn charge(&self, bytes: usize) {
        let _ = ALLOCATED.try_with(|count| count.set(count.get() + bytes));
        if let Some(observer) = self.observer {
            observer(bytes);
        }
    }
}

impl Default for CountingAllocator {
    fn default() -> Self {
        Self::new()
    }
}

// SAFETY: every method forwards its arguments unchanged to `System` and
// returns what `System` returned; `charge` and any installed observer never
// allocate or panic.
#[expect(
    unsafe_code,
    reason = "a global allocator is unsafe; the counting it adds is safe"
)]
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        self.charge(layout.size());
        // SAFETY: `layout` comes from the caller and is forwarded unchanged.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `System` with this same `layout`.
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        self.charge(layout.size());
        // SAFETY: `layout` comes from the caller and is forwarded unchanged.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        self.charge(new_size);
        // SAFETY: the caller's `ptr`, `layout` and `new_size` are forwarded unchanged.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}
