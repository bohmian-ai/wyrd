//! Process-level mimalloc purge configuration and opportunistic collection.
//!
//! Server binaries invoke [`configure_mimalloc_purging`] once on the single OS
//! main thread before spawning worker threads, and
//! [`install_allocator_purge_hook`] when entering serve mode so
//! [`crate::app::server::BoundServer`] drives periodic non-forced arena
//! purging.

/// Mimalloc `mi_option_purge_delay` discriminant (`mi_option_e` in both v2 and
/// v3 `mimalloc.h`; `libmimalloc-sys` leaves advanced options as numeric
/// discriminants).
pub const MI_OPTION_PURGE_DELAY: libmimalloc_sys::mi_option_t = 15;

/// Mimalloc `mi_option_arena_purge_mult` discriminant (`mi_option_e` in both
/// v2 and v3 `mimalloc.h`).
pub const MI_OPTION_ARENA_PURGE_MULT: libmimalloc_sys::mi_option_t = 24;

/// Default delayed-purge interval (ms) applied when the operator did not set
/// `MIMALLOC_PURGE_DELAY`: short enough to return completed-query arena slices
/// promptly (`25 ms` instead of mimalloc v3's `1,000 ms` default) while keeping
/// hot intra-query allocations warm.
pub const DEFAULT_MIMALLOC_PURGE_DELAY_MS: i64 = 25;

/// Default arena purge multiplier applied when the operator did not set
/// `MIMALLOC_ARENA_PURGE_MULT`, keeping arena purges aligned with
/// [`DEFAULT_MIMALLOC_PURGE_DELAY_MS`].
pub const DEFAULT_MIMALLOC_ARENA_PURGE_MULT: i64 = 1;

/// Configures mimalloc's default purge delay (`25 ms`) and arena multiplier
/// (`1×`) when the operator did not override them via `MIMALLOC_*` environment
/// variables.
///
/// # Safety
///
/// Must be called once on the single OS main thread before any worker threads
/// exist because `mi_option_set_default` mutates shared non-atomic mimalloc
/// option state.
#[expect(unsafe_code, reason = "mimalloc option configuration is a C API")]
pub unsafe fn configure_mimalloc_purging() {
    // SAFETY: Guaranteed by caller's single-threaded startup precondition; both
    // discriminants are valid `mi_option_e` values in the linked
    // `libmimalloc-sys` C library.
    unsafe {
        libmimalloc_sys::mi_option_set_default(
            MI_OPTION_PURGE_DELAY,
            DEFAULT_MIMALLOC_PURGE_DELAY_MS,
        );
        libmimalloc_sys::mi_option_set_default(
            MI_OPTION_ARENA_PURGE_MULT,
            DEFAULT_MIMALLOC_ARENA_PURGE_MULT,
        );
    }
}

/// Opportunistic non-forced mimalloc collection (`mi_collect(false)`).
///
/// Invokes mimalloc's thread-safe non-forced collection path, which visits a
/// bounded subset of arenas per tick and requests OS decommit (`madvise`) on
/// expired slices without forcing immediate decommit of hot unexpired pages.
/// It does not guarantee a complete sweep or immediate RSS drop on a single
/// call; periodic ticks amortize cleanup across arenas.
pub fn collect_expired_allocator_memory() {
    // SAFETY: `mi_collect(false)` is a thread-safe mimalloc C API entry point.
    #[expect(unsafe_code, reason = "mimalloc collection is a C API")]
    unsafe {
        libmimalloc_sys::mi_collect(false);
    }
}

/// Installs [`collect_expired_allocator_memory`] as the server supervisor's
/// periodic allocator purge hook.
pub fn install_allocator_purge_hook() {
    crate::app::server::register_allocator_purge_hook(collect_expired_allocator_memory);
}

/// Reads mimalloc's active `(purge_delay_ms, arena_purge_mult)` option values.
#[must_use]
pub fn active_purge_options() -> (i64, i64) {
    // SAFETY: `mi_option_get` reads initialized option descriptors for valid
    // `mi_option_e` discriminants.
    #[expect(unsafe_code, reason = "mimalloc option inspection is a C API")]
    unsafe {
        (
            libmimalloc_sys::mi_option_get(MI_OPTION_PURGE_DELAY),
            libmimalloc_sys::mi_option_get(MI_OPTION_ARENA_PURGE_MULT),
        )
    }
}

/// Reads mimalloc's cumulative `purged` byte counter from `mi_stats_get_json`.
///
/// Note that mimalloc increments `purged` prior to attempting OS decommit, so
/// this counter verifies purge scheduling and dispatch rather than kernel
/// physical page reclamation on its own.
///
/// # Panics
///
/// Panics if `mi_stats_get_json` returns null or invalid JSON.
#[must_use]
pub fn mimalloc_purged_bytes() -> u64 {
    let mut buf = vec![0_u8; 64 * 1024];
    // SAFETY: `buf` is a live writable buffer of `buf.len()` bytes;
    // `mi_stats_get_json` writes a NUL-terminated UTF-8 JSON document into it
    // and returns `buf.as_mut_ptr()` (or null on failure).
    #[expect(unsafe_code, reason = "mimalloc stats JSON is a C API")]
    let ptr = unsafe { libmimalloc_sys::mi_stats_get_json(buf.len(), buf.as_mut_ptr().cast()) };
    assert!(!ptr.is_null(), "mi_stats_get_json returned null");
    let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let json: serde_json::Value =
        serde_json::from_slice(&buf[..nul]).expect("valid mimalloc stats JSON");
    json["purged"]
        .as_u64()
        .expect("mimalloc stats JSON includes integer `purged`")
}
