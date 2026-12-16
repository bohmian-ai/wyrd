//! The two server test binaries share the same system allocator adapter.
//! Each supplies its own allocation-free, thread-local charge observation.

/// Forward every allocation to System while observing its requested size.
pub(crate) struct CountingAllocator;

// SAFETY: every method forwards its arguments unchanged to `System` and
// returns what `System` returned; the observers must never allocate or panic.
#[expect(
    unsafe_code,
    reason = "a global allocator is unsafe; the counting it adds is safe"
)]
unsafe impl std::alloc::GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        Self::charge(layout.size());
        // SAFETY: `layout` comes from the caller and is forwarded unchanged.
        unsafe { std::alloc::System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        // SAFETY: `ptr` came from `System` with this same `layout`.
        unsafe { std::alloc::System.dealloc(ptr, layout) };
    }

    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        Self::charge(layout.size());
        // SAFETY: `layout` comes from the caller and is forwarded unchanged.
        unsafe { std::alloc::System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
        Self::charge(new_size);
        // SAFETY: the caller's `ptr`, `layout` and `new_size` are forwarded unchanged.
        unsafe { std::alloc::System.realloc(ptr, layout, new_size) }
    }
}
