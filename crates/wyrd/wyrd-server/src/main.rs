//! Wyrd control-plane server executable.

wyrd_server::server_allocator!(memory);

/// Run the Wyrd server binary or a Monty worker subprocess.
fn main() -> std::process::ExitCode {
    wyrd_server::command::run(memory::PROBES, None)
}

#[cfg(test)]
mod tests {
    use super::memory;

    /// The pressure sampler reads the allocator's live commitment, which
    /// always covers a touched block the process still holds.
    ///
    /// # Panics
    /// Panics when the reading is below the held 64 MiB block.
    #[test]
    fn committed_bytes_follow_touched_allocations() {
        const BLOCK: usize = 64 << 20;
        let block = std::hint::black_box(vec![1_u8; BLOCK]);
        let committed = (memory::PROBES.committed_bytes)();
        assert!(
            committed >= BLOCK as u64,
            "a held, touched {BLOCK}-byte block is committed: {committed}"
        );
        drop(block);
    }

    /// The Oracle RSS probe reads a non-zero OS peak resident set size from
    /// the executable's native mimalloc statistics.
    ///
    /// # Panics
    /// Panics when `peak_rss_bytes` reports zero after touching heap memory.
    #[test]
    fn peak_rss_bytes_reports_resident_memory() {
        const BLOCK: usize = 4 << 20;
        let block = std::hint::black_box(vec![1_u8; BLOCK]);
        let peak_rss = (memory::PROBES.peak_rss_bytes)();
        assert!(
            peak_rss >= BLOCK as u64,
            "peak RSS must cover the held {BLOCK}-byte block: {peak_rss}"
        );
        drop(block);
    }

    /// Process entry enables continuous tracking before serving only for exact
    /// `TRACKING_ENV=1` (never missing/`""`/`"0"`/`"true"` even with snapshot
    /// enabled), keeping pre-window frees valid (`underflow_calls == 0`).
    ///
    /// # Panics
    /// Panics when tracking activation, window opening/closing, live-byte
    /// accounting, or balance invariants fail.
    #[cfg(feature = "bench")]
    #[test]
    fn startup_allocation_tracking_activates_before_first_window() {
        use wyrd_benchmark::allocation as alloc;

        let sn = "WYRD_METRICS_BENCHMARK_SNAPSHOT";
        for val in [None, Some(""), Some("0"), Some("true"), Some("1")] {
            let mut ran = false;
            temp_env::with_vars([(alloc::TRACKING_ENV, val), (sn, Some("1"))], || {
                let _ =
                    wyrd_server::command::run_process_entry(memory::PROBES.committed_bytes, || {
                        ran = true;
                        let pre = std::hint::black_box(vec![1_u8; 64 << 10]);
                        let s = alloc::status();
                        assert!(!s.window_open && s.tracking_enabled == (val == Some("1")));
                        if val == Some("1") {
                            assert!(s.live_bytes >= 64 << 10 && s.live_balance.is_valid());
                            alloc::open_window().expect("open");
                            drop(pre);
                            let w = alloc::close_window().expect("close");
                            assert!(w.start_live_bytes >= 64 << 10 && w.underflow_calls == 0);
                            assert!(w.live_bytes_valid && w.valid);
                            alloc::disable().expect("disable");
                        }
                        std::process::ExitCode::SUCCESS
                    });
            });
            assert!(ran);
        }
    }
}
