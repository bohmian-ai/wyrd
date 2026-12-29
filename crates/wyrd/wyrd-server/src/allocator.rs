//! Process allocator accounting and binary allocator binding.
//!
//! [`ServerAllocator`] wraps any [`GlobalAlloc`] with static dispatch to
//! enforce Monty worker memory budgets and optional `bench` allocation hooks
//! without referencing `mimalloc` from the server library. Executables invoke
//! [`server_allocator!`] to declare their `#[global_allocator]` and native
//! process memory probes.

use std::alloc::{GlobalAlloc, Layout};

use wyrd_server_verification::hosted::worker;

/// Live process memory probes bound to the executable's allocator.
///
/// Both probes read live process statistics on demand. The server and its
/// workers sample [`Self::committed_bytes`] for pressure reporting, and
/// Oracle samples [`Self::peak_rss_bytes`] for opt-in query diagnostics.
#[derive(Debug, Clone, Copy)]
pub struct ProcessMemory {
    /// Bytes the executable's allocator has committed for this process.
    pub committed_bytes: fn() -> u64,
    /// Portable OS peak resident set size (high-water mark) in bytes.
    pub peak_rss_bytes: fn() -> u64,
}

/// Process-wide allocator wrapper that accounts for Monty worker budgets and
/// optional `bench` allocation hooks using static dispatch to `A`.
///
/// Counting starts when a worker activates its budget, after the runtime's few
/// pre-`main` allocations, so a free of one of those saturates at zero rather
/// than wrapping. Keeping this wrapper generic over `A` lets the library share
/// accounting without linking `mimalloc` into library consumers.
pub struct ServerAllocator<A>(A);

impl<A> ServerAllocator<A> {
    /// Wrap `inner` with worker-budget accounting and optional `bench` hooks.
    #[must_use]
    pub const fn new(inner: A) -> Self {
        Self(inner)
    }
}

/// Accounting callbacks executed by [`ServerAllocator`].
///
/// Keeping them in one constant struct lets unit tests exercise the exact
/// allocation, resize, failure-rollback, and sampler ordering paths without
/// forcing the underlying allocator to fail.
struct AllocOps {
    /// Tentatively charges `size` bytes to the Monty worker budget.
    charge: fn(usize),
    /// Refunds `size` bytes to the Monty worker budget.
    refund: fn(usize),
    /// Handles a null return from the underlying allocator.
    refused: fn(usize),
    /// Records a successful `alloc(size)` when `bench` is enabled.
    #[cfg(feature = "bench")]
    exact_alloc: fn(usize),
    /// Records a successful `alloc_zeroed(size)` when `bench` is enabled.
    #[cfg(feature = "bench")]
    exact_alloc_zeroed: fn(usize),
    /// Records a failed `alloc` or `alloc_zeroed` when `bench` is enabled.
    #[cfg(feature = "bench")]
    exact_alloc_failed: fn(),
    /// Records a successful `realloc(old_size, new_size)` when `bench` is enabled.
    #[cfg(feature = "bench")]
    exact_realloc: fn(usize, usize),
    /// Records a failed `realloc` when `bench` is enabled.
    #[cfg(feature = "bench")]
    exact_realloc_failed: fn(),
    /// Records a `dealloc(size)` when `bench` is enabled.
    #[cfg(feature = "bench")]
    exact_dealloc: fn(usize),
    /// Reports a live allocation to the heap sampler when `bench` is enabled.
    #[cfg(feature = "bench")]
    heap_alloc: fn(*mut u8, usize),
    /// Reports a freed allocation to the heap sampler when `bench` is enabled.
    #[cfg(feature = "bench")]
    heap_free: fn(*mut u8),
}

/// Production accounting callbacks for [`ServerAllocator`].
const PROD_OPS: AllocOps = AllocOps {
    charge: worker::charge,
    refund: worker::refund,
    refused: worker::refused,
    #[cfg(feature = "bench")]
    exact_alloc: wyrd_benchmark::allocation::allocated,
    #[cfg(feature = "bench")]
    exact_alloc_zeroed: wyrd_benchmark::allocation::allocated_zeroed,
    #[cfg(feature = "bench")]
    exact_alloc_failed: wyrd_benchmark::allocation::alloc_failed,
    #[cfg(feature = "bench")]
    exact_realloc: wyrd_benchmark::allocation::reallocated,
    #[cfg(feature = "bench")]
    exact_realloc_failed: wyrd_benchmark::allocation::realloc_failed,
    #[cfg(feature = "bench")]
    exact_dealloc: wyrd_benchmark::allocation::deallocated,
    #[cfg(feature = "bench")]
    heap_alloc: wyrd_benchmark::heap::allocated,
    #[cfg(feature = "bench")]
    heap_free: wyrd_benchmark::heap::freed,
};

/// Executes `allocate` with worker-budget charge/rollback and benchmark hooks.
#[inline]
fn run_alloc(
    layout: Layout,
    zeroed: bool,
    ops: &AllocOps,
    allocate: impl FnOnce(Layout) -> *mut u8,
) -> *mut u8 {
    let size = layout.size();
    (ops.charge)(size);
    let ptr = allocate(layout);
    if ptr.is_null() {
        (ops.refund)(size);
        (ops.refused)(size);
        #[cfg(feature = "bench")]
        (ops.exact_alloc_failed)();
    } else {
        #[cfg(feature = "bench")]
        if zeroed {
            (ops.exact_alloc_zeroed)(size);
        } else {
            (ops.exact_alloc)(size);
        }
        #[cfg(feature = "bench")]
        (ops.heap_alloc)(ptr, size);
    }
    #[cfg(not(feature = "bench"))]
    let _ = zeroed;
    ptr
}

/// Executes `resize` while preserving old live accounting, sampler ownership,
/// and worker budget on failure.
#[inline]
fn run_realloc(
    ptr: *mut u8,
    layout: Layout,
    new_size: usize,
    ops: &AllocOps,
    resize: impl FnOnce(*mut u8, Layout, usize) -> *mut u8,
) -> *mut u8 {
    let old_size = layout.size();
    let growth = new_size.checked_sub(old_size).filter(|&delta| delta > 0);
    if let Some(delta) = growth {
        (ops.charge)(delta);
    }
    let new_ptr = resize(ptr, layout, new_size);
    if new_ptr.is_null() {
        if let Some(delta) = growth {
            (ops.refund)(delta);
        }
        (ops.refused)(new_size);
        #[cfg(feature = "bench")]
        (ops.exact_realloc_failed)();
        return new_ptr;
    }
    if new_size < old_size {
        (ops.refund)(old_size - new_size);
    }
    #[cfg(feature = "bench")]
    {
        (ops.exact_realloc)(old_size, new_size);
        (ops.heap_free)(ptr);
        (ops.heap_alloc)(new_ptr, new_size);
    }
    new_ptr
}

/// Runs worker-budget refund and benchmark hooks before freeing `ptr`.
#[inline]
fn run_dealloc(ptr: *mut u8, layout: Layout, ops: &AllocOps) {
    (ops.refund)(layout.size());
    #[cfg(feature = "bench")]
    {
        (ops.exact_dealloc)(layout.size());
        (ops.heap_free)(ptr);
    }
    #[cfg(not(feature = "bench"))]
    let _ = ptr;
}

// SAFETY: every method forwards its arguments unchanged to `self.0` and
// returns what `self.0` returned (or diverges). No pointer is fabricated,
// aliased, or freed here, so this upholds exactly the invariants `A` upholds.
#[expect(
    unsafe_code,
    reason = "a global allocator is unsafe; the counting it adds is safe"
)]
unsafe impl<A: GlobalAlloc> GlobalAlloc for ServerAllocator<A> {
    /// Charge `layout` to a worker's budget, then allocate it from `self.0`.
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: `layout` comes from the caller and is forwarded unchanged.
        run_alloc(layout, false, &PROD_OPS, |layout| unsafe {
            self.0.alloc(layout)
        })
    }

    /// Refund `layout` to a worker's budget, then free it through `self.0`.
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        run_dealloc(ptr, layout, &PROD_OPS);
        // SAFETY: `ptr` came from our `alloc`/`realloc` with this same `layout`.
        unsafe { self.0.dealloc(ptr, layout) };
    }

    /// Charge `layout`, then take `self.0`'s pre-zeroed allocation.
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: `layout` comes from the caller and is forwarded unchanged.
        run_alloc(layout, true, &PROD_OPS, |layout| unsafe {
            self.0.alloc_zeroed(layout)
        })
    }

    /// Charge growth before resizing, refund shrink only after success, and
    /// preserve old sampler/budget/live state if `self.0.realloc` fails.
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: `ptr`/`layout` describe a live block from this allocator, and
        // `new_size` is the caller's — all forwarded unchanged.
        run_realloc(
            ptr,
            layout,
            new_size,
            &PROD_OPS,
            |ptr, layout, size| unsafe { self.0.realloc(ptr, layout, size) },
        )
    }
}

/// Declare a server executable's global `mimalloc` allocator and process
/// memory probes inside a private module `$mod_name`.
///
/// The invoking binary crate must depend on `mimalloc` and `libmimalloc-sys`
/// (with the `extended` feature). Expanding this macro only in executables
/// keeps `#[global_allocator]` and native `mimalloc` initialization out of
/// library consumers.
#[macro_export]
macro_rules! server_allocator {
    ($mod_name:ident) => {
        mod $mod_name {
            /// Process-wide allocator for the server binary and its Monty workers.
            #[global_allocator]
            static GLOBAL: $crate::allocator::ServerAllocator<::mimalloc::MiMalloc> =
                $crate::allocator::ServerAllocator::new(::mimalloc::MiMalloc);

            /// Portable process memory snapshot from `mi_process_info`:
            /// `(current_rss_bytes, peak_rss_bytes, committed_bytes)`.
            fn mi_process_memory_info() -> (u64, u64, u64) {
                let mut fields = [0_usize; 8];
                let [
                    elapsed,
                    user,
                    system,
                    rss,
                    peak_rss,
                    commit,
                    peak_commit,
                    faults,
                ] = &mut fields;
                // SAFETY: every argument points at a distinct live `usize`, which is all
                // `mi_process_info` writes through.
                #[expect(unsafe_code, reason = "mimalloc's statistics are a C API")]
                unsafe {
                    ::libmimalloc_sys::mi_process_info(
                        elapsed,
                        user,
                        system,
                        rss,
                        peak_rss,
                        commit,
                        peak_commit,
                        faults,
                    );
                }
                (
                    u64::try_from(fields[3]).unwrap_or(u64::MAX),
                    u64::try_from(fields[4]).unwrap_or(u64::MAX),
                    u64::try_from(fields[5]).unwrap_or(u64::MAX),
                )
            }

            /// Bytes mimalloc has committed for this process.
            pub(super) fn committed_bytes() -> u64 {
                mi_process_memory_info().2
            }

            /// Portable OS peak resident set size (high-water mark) for Oracle
            /// query diagnostics.
            pub(super) fn peak_rss_bytes() -> u64 {
                mi_process_memory_info().1
            }

            /// Process memory probes bound to this binary's mimalloc instance.
            pub(super) const PROBES: $crate::allocator::ProcessMemory =
                $crate::allocator::ProcessMemory {
                    committed_bytes,
                    peak_rss_bytes,
                };
        }
    };
}

#[cfg(test)]
mod tests {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{AllocOps, ServerAllocator, run_alloc, run_dealloc, run_realloc};

    /// Total bytes charged by [`TEST_OPS`] during allocator rollback unit tests.
    static CHARGED: AtomicUsize = AtomicUsize::new(0);
    /// Total bytes refunded by [`TEST_OPS`] during allocator rollback unit tests.
    static REFUNDED: AtomicUsize = AtomicUsize::new(0);
    /// Total bytes refused by [`TEST_OPS`] during allocator rollback unit tests.
    static REFUSED: AtomicUsize = AtomicUsize::new(0);
    /// Total bytes recorded by `exact_alloc` in bench-feature allocator tests.
    #[cfg(feature = "bench")]
    static EXACT_ALLOC: AtomicUsize = AtomicUsize::new(0);
    /// Total bytes recorded by `exact_alloc_zeroed` in bench-feature allocator tests.
    #[cfg(feature = "bench")]
    static EXACT_ZEROED: AtomicUsize = AtomicUsize::new(0);
    /// Failed `alloc` / `alloc_zeroed` count recorded in bench-feature allocator tests.
    #[cfg(feature = "bench")]
    static EXACT_ALLOC_FAILED: AtomicUsize = AtomicUsize::new(0);
    /// New byte totals recorded by `exact_realloc` in bench-feature allocator tests.
    #[cfg(feature = "bench")]
    static EXACT_REALLOC_NEW: AtomicUsize = AtomicUsize::new(0);
    /// Failed `realloc` count recorded in bench-feature allocator tests.
    #[cfg(feature = "bench")]
    static EXACT_REALLOC_FAILED: AtomicUsize = AtomicUsize::new(0);
    /// Total bytes recorded by `exact_dealloc` in bench-feature allocator tests.
    #[cfg(feature = "bench")]
    static EXACT_DEALLOC: AtomicUsize = AtomicUsize::new(0);
    /// Total bytes recorded by `heap_alloc` in bench-feature allocator tests.
    #[cfg(feature = "bench")]
    static HEAP_ALLOC: AtomicUsize = AtomicUsize::new(0);
    /// Free call count recorded by `heap_free` in bench-feature allocator tests.
    #[cfg(feature = "bench")]
    static HEAP_FREE: AtomicUsize = AtomicUsize::new(0);

    /// Deterministic in-memory [`AllocOps`] fixture that records charge,
    /// refund, refusal, and optional bench-tracking invocations into module
    /// atomics so allocator accounting tests stay independent of process state.
    const TEST_OPS: AllocOps = AllocOps {
        charge: |size| {
            CHARGED.fetch_add(size, Ordering::Relaxed);
        },
        refund: |size| {
            REFUNDED.fetch_add(size, Ordering::Relaxed);
        },
        refused: |size| {
            REFUSED.fetch_add(size, Ordering::Relaxed);
        },
        #[cfg(feature = "bench")]
        exact_alloc: |size| {
            EXACT_ALLOC.fetch_add(size, Ordering::Relaxed);
        },
        #[cfg(feature = "bench")]
        exact_alloc_zeroed: |size| {
            EXACT_ZEROED.fetch_add(size, Ordering::Relaxed);
        },
        #[cfg(feature = "bench")]
        exact_alloc_failed: || {
            EXACT_ALLOC_FAILED.fetch_add(1, Ordering::Relaxed);
        },
        #[cfg(feature = "bench")]
        exact_realloc: |_old, new| {
            EXACT_REALLOC_NEW.fetch_add(new, Ordering::Relaxed);
        },
        #[cfg(feature = "bench")]
        exact_realloc_failed: || {
            EXACT_REALLOC_FAILED.fetch_add(1, Ordering::Relaxed);
        },
        #[cfg(feature = "bench")]
        exact_dealloc: |size| {
            EXACT_DEALLOC.fetch_add(size, Ordering::Relaxed);
        },
        #[cfg(feature = "bench")]
        heap_alloc: |_ptr, size| {
            HEAP_ALLOC.fetch_add(size, Ordering::Relaxed);
        },
        #[cfg(feature = "bench")]
        heap_free: |_ptr| {
            HEAP_FREE.fetch_add(1, Ordering::Relaxed);
        },
    };

    /// Reset all [`TEST_OPS`] counters to zero before an allocator accounting
    /// scenario so assertions observe only that scenario's operations.
    fn reset_test_counters() {
        CHARGED.store(0, Ordering::Relaxed);
        REFUNDED.store(0, Ordering::Relaxed);
        REFUSED.store(0, Ordering::Relaxed);
        #[cfg(feature = "bench")]
        {
            EXACT_ALLOC.store(0, Ordering::Relaxed);
            EXACT_ZEROED.store(0, Ordering::Relaxed);
            EXACT_ALLOC_FAILED.store(0, Ordering::Relaxed);
            EXACT_REALLOC_NEW.store(0, Ordering::Relaxed);
            EXACT_REALLOC_FAILED.store(0, Ordering::Relaxed);
            EXACT_DEALLOC.store(0, Ordering::Relaxed);
            HEAP_ALLOC.store(0, Ordering::Relaxed);
            HEAP_FREE.store(0, Ordering::Relaxed);
        }
    }

    /// Failed `alloc`, failed `alloc_zeroed`, and failed `realloc` (growth
    /// and shrink) preserve the old live allocation, budget charge, and heap
    /// sampler entry; successful `realloc` updates them only after resize.
    ///
    /// # Panics
    /// Panics when any budget, exact-allocation, or sampler invariant drifts.
    #[test]
    fn server_allocator_preserves_state_on_failures_and_updates_on_success() {
        /// Serializes allocator accounting tests sharing [`TEST_OPS`] counters.
        static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = TEST_LOCK.lock().expect("test lock");
        let layout = Layout::from_size_align(128, 8).expect("layout");
        let fake_old = std::ptr::dangling_mut::<u8>();
        let fake_new = std::ptr::dangling_mut::<u8>().wrapping_add(8);

        // Failed alloc rolls back budget charge and skips success hooks.
        reset_test_counters();
        assert!(run_alloc(layout, false, &TEST_OPS, |_| std::ptr::null_mut()).is_null());
        assert_eq!(CHARGED.load(Ordering::Relaxed), 128);
        assert_eq!(REFUNDED.load(Ordering::Relaxed), 128);
        assert_eq!(REFUSED.load(Ordering::Relaxed), 128);
        #[cfg(feature = "bench")]
        {
            assert_eq!(EXACT_ALLOC.load(Ordering::Relaxed), 0);
            assert_eq!(EXACT_ALLOC_FAILED.load(Ordering::Relaxed), 1);
            assert_eq!(HEAP_ALLOC.load(Ordering::Relaxed), 0);
        }

        // Failed alloc_zeroed rolls back budget charge and skips zeroed hook.
        reset_test_counters();
        assert!(run_alloc(layout, true, &TEST_OPS, |_| std::ptr::null_mut()).is_null());
        assert_eq!(CHARGED.load(Ordering::Relaxed), 128);
        assert_eq!(REFUNDED.load(Ordering::Relaxed), 128);
        assert_eq!(REFUSED.load(Ordering::Relaxed), 128);
        #[cfg(feature = "bench")]
        {
            assert_eq!(EXACT_ZEROED.load(Ordering::Relaxed), 0);
            assert_eq!(EXACT_ALLOC_FAILED.load(Ordering::Relaxed), 1);
            assert_eq!(HEAP_ALLOC.load(Ordering::Relaxed), 0);
        }

        // Failed realloc growth rolls back tentative growth charge and never frees old sample.
        reset_test_counters();
        assert!(
            run_realloc(fake_old, layout, 256, &TEST_OPS, |_, _, _| {
                std::ptr::null_mut()
            })
            .is_null()
        );
        assert_eq!(CHARGED.load(Ordering::Relaxed), 128);
        assert_eq!(REFUNDED.load(Ordering::Relaxed), 128);
        assert_eq!(REFUSED.load(Ordering::Relaxed), 256);
        #[cfg(feature = "bench")]
        {
            assert_eq!(HEAP_FREE.load(Ordering::Relaxed), 0);
            assert_eq!(HEAP_ALLOC.load(Ordering::Relaxed), 0);
            assert_eq!(EXACT_REALLOC_NEW.load(Ordering::Relaxed), 0);
            assert_eq!(EXACT_REALLOC_FAILED.load(Ordering::Relaxed), 1);
        }

        // Failed realloc shrink never refunds shrink or removes old sample.
        reset_test_counters();
        assert!(
            run_realloc(fake_old, layout, 64, &TEST_OPS, |_, _, _| {
                std::ptr::null_mut()
            })
            .is_null()
        );
        assert_eq!(CHARGED.load(Ordering::Relaxed), 0);
        assert_eq!(REFUNDED.load(Ordering::Relaxed), 0);
        assert_eq!(REFUSED.load(Ordering::Relaxed), 64);
        #[cfg(feature = "bench")]
        {
            assert_eq!(HEAP_FREE.load(Ordering::Relaxed), 0);
            assert_eq!(HEAP_ALLOC.load(Ordering::Relaxed), 0);
            assert_eq!(EXACT_REALLOC_FAILED.load(Ordering::Relaxed), 1);
        }

        // Successful realloc growth charges delta and rotates sampler entry.
        reset_test_counters();
        assert_eq!(
            run_realloc(fake_old, layout, 256, &TEST_OPS, |_, _, _| fake_new),
            fake_new
        );
        assert_eq!(CHARGED.load(Ordering::Relaxed), 128);
        assert_eq!(REFUNDED.load(Ordering::Relaxed), 0);
        assert_eq!(REFUSED.load(Ordering::Relaxed), 0);
        #[cfg(feature = "bench")]
        {
            assert_eq!(HEAP_FREE.load(Ordering::Relaxed), 1);
            assert_eq!(HEAP_ALLOC.load(Ordering::Relaxed), 256);
            assert_eq!(EXACT_REALLOC_NEW.load(Ordering::Relaxed), 256);
            assert_eq!(EXACT_REALLOC_FAILED.load(Ordering::Relaxed), 0);
        }

        // Successful realloc shrink refunds delta after resize succeeds.
        reset_test_counters();
        assert_eq!(
            run_realloc(fake_old, layout, 64, &TEST_OPS, |_, _, _| fake_new),
            fake_new
        );
        assert_eq!(CHARGED.load(Ordering::Relaxed), 0);
        assert_eq!(REFUNDED.load(Ordering::Relaxed), 64);
        #[cfg(feature = "bench")]
        {
            assert_eq!(HEAP_FREE.load(Ordering::Relaxed), 1);
            assert_eq!(HEAP_ALLOC.load(Ordering::Relaxed), 64);
            assert_eq!(EXACT_REALLOC_NEW.load(Ordering::Relaxed), 64);
        }

        // Dealloc refunds exact original size.
        reset_test_counters();
        run_dealloc(fake_old, layout, &TEST_OPS);
        assert_eq!(REFUNDED.load(Ordering::Relaxed), 128);
        #[cfg(feature = "bench")]
        {
            assert_eq!(EXACT_DEALLOC.load(Ordering::Relaxed), 128);
            assert_eq!(HEAP_FREE.load(Ordering::Relaxed), 1);
        }
    }

    /// `ServerAllocator` forwards `alloc`, `alloc_zeroed`, `realloc`, and
    /// `dealloc` cleanly to its wrapped allocator via static dispatch.
    ///
    /// # Panics
    /// Panics if the wrapped system allocator returns null or does not zero
    /// `alloc_zeroed` memory.
    #[test]
    fn server_allocator_forwards_to_inner_allocator() {
        let alloc = ServerAllocator::new(System);
        let layout = Layout::from_size_align(64, 8).expect("layout");
        #[expect(unsafe_code, reason = "exercises GlobalAlloc forwarding on System")]
        unsafe {
            let ptr = alloc.alloc_zeroed(layout);
            assert!(!ptr.is_null(), "alloc_zeroed returned null");
            assert_eq!(std::slice::from_raw_parts(ptr, 64), &[0_u8; 64]);
            let grown = alloc.realloc(ptr, layout, 128);
            assert!(!grown.is_null(), "realloc returned null");
            alloc.dealloc(
                grown,
                Layout::from_size_align(128, 8).expect("grown layout"),
            );
        }
    }
}
