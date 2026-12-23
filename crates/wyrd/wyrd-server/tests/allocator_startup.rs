//! Single-threaded process startup test for mimalloc purge configuration and
//! opportunistic collection (`harness = false`, zero `libtest` worker threads).

use std::process::Command;
use std::time::Duration;

use mimalloc::MiMalloc;
use wyrd_server::app::allocator::{
    active_purge_options, collect_expired_allocator_memory, configure_mimalloc_purging,
    install_allocator_purge_hook, mimalloc_purged_bytes,
};

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

const CHILD_MODE_ENV: &str = "WYRD_ALLOCATOR_STARTUP_CHILD_MODE";

/// Strips every case-insensitive `MIMALLOC_*` variable from `cmd` so host
/// allocator settings (including legacy `MIMALLOC_RESET_DELAY` or lowercase
/// `mimalloc_purge_delay`) cannot contaminate child scenarios, without
/// decoding unrelated environment values (which may contain non-Unicode bytes).
fn strip_all_mimalloc_env(cmd: &mut Command) {
    for (k, _) in std::env::vars_os() {
        if k.as_encoded_bytes()
            .get(..9)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"MIMALLOC_"))
        {
            cmd.env_remove(k);
        }
    }
}

/// Runs one isolated single-threaded child scenario before any worker thread
/// exists in the process.
fn run_child(mode: &str) {
    // SAFETY: Runs once on the OS main thread with zero background threads
    // started yet (`harness = false`).
    #[expect(
        unsafe_code,
        reason = "mimalloc option defaults require single-threaded main() startup"
    )]
    unsafe {
        configure_mimalloc_purging();
    }
    install_allocator_purge_hook();
    assert!(
        wyrd_server::app::server::has_registered_allocator_purge_hook(),
        "install_allocator_purge_hook must register the purge callback"
    );
    let (purge_delay, arena_mult) = active_purge_options();
    match mode {
        "defaults" => {
            assert_eq!(purge_delay, 25);
            assert_eq!(arena_mult, 1);

            // Allocate and drop 16 × 2 MiB arena-backed buffers on a worker
            // thread, wait past the 25 ms purge delay (far below mimalloc v3's
            // 1,000 ms default), and verify opportunistic non-forced collection
            // dispatches arena purging.
            std::thread::spawn(|| {
                let mut bufs: Vec<Vec<u8>> = (0..16).map(|_| vec![0xA5_u8; 2 << 20]).collect();
                for buf in &mut bufs {
                    std::hint::black_box(buf.as_mut_slice());
                }
                drop(bufs);
            })
            .join()
            .expect("worker thread joins");

            let purged_before = mimalloc_purged_bytes();
            std::thread::sleep(Duration::from_millis(60));
            for _ in 0..4 {
                collect_expired_allocator_memory();
            }
            let purged_after = mimalloc_purged_bytes();
            assert!(
                purged_after.saturating_sub(purged_before) >= (16 << 20),
                "expired collect must dispatch arena purging (before={purged_before}, after={purged_after})"
            );
        }
        "overrides" => {
            assert_eq!(
                purge_delay, 0,
                "MIMALLOC_PURGE_DELAY=0 override must not be clobbered"
            );
            assert_eq!(
                arena_mult, 2,
                "MIMALLOC_ARENA_PURGE_MULT=2 override must not be clobbered"
            );
        }
        "legacy_and_lowercase" => {
            assert_eq!(
                purge_delay, 7,
                "MIMALLOC_RESET_DELAY=7 legacy alias must not be clobbered"
            );
            assert_eq!(
                arena_mult, 3,
                "lowercase mimalloc_arena_purge_mult=3 must not be clobbered"
            );
        }
        other => panic!("unexpected child mode: {other}"),
    }
}

/// Runs a child scenario under an explicitly sanitized environment.
fn spawn_child(exe: &std::path::Path, mode: &str, extra_env: &[(&str, &std::ffi::OsStr)]) {
    let mut cmd = Command::new(exe);
    strip_all_mimalloc_env(&mut cmd);
    cmd.env(CHILD_MODE_ENV, mode);
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn allocator_startup child");
    assert!(
        out.status.success(),
        "allocator_startup child `{mode}` failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

/// Strips every case-insensitive `WYRD_*` variable from `cmd` so host server
/// configuration cannot contaminate production binary startup tests.
fn strip_all_wyrd_env(cmd: &mut Command) {
    for (k, _) in std::env::vars_os() {
        if k.as_encoded_bytes()
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"WYRD_"))
        {
            cmd.env_remove(k);
        }
    }
}

/// Runs the real `wyrd-server` binary in a sanitized subprocess and asserts
/// its startup log reports the expected active mimalloc purge options and
/// installed purge hook before external dependencies connect.
fn verify_wyrd_server_binary_startup(
    extra_env: &[(&str, &std::ffi::OsStr)],
    expected_delay_ms: i64,
    expected_arena_mult: i64,
) {
    let dir = tempfile::tempdir().expect("tempdir for server config");
    let cfg_path = dir.path().join("server.toml");
    std::fs::write(&cfg_path, "").expect("write empty server.toml");

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wyrd-server"));
    strip_all_mimalloc_env(&mut cmd);
    strip_all_wyrd_env(&mut cmd);
    cmd.env("WYRD_CONFIG_PATH", &cfg_path)
        .env("WYRD_DATABASE_URL", "postgres://127.0.0.1:1/wyrd")
        .env("WYRD_LOG", "wyrd_server=info");
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn wyrd-server binary");
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let expected_delay = format!("allocator.purge_delay_ms={expected_delay_ms}");
    let expected_mult = format!("allocator.arena_purge_mult={expected_arena_mult}");
    let matched_line = combined.lines().any(|line| {
        line.contains("wyrd-server starting")
            && line.split_whitespace().any(|tok| tok == expected_delay)
            && line.split_whitespace().any(|tok| tok == expected_mult)
            && line
                .split_whitespace()
                .any(|tok| tok == "allocator.purge_hook_installed=true")
    });
    assert!(
        matched_line,
        "real wyrd-server binary startup log missing exact allocator fields ({expected_delay}, {expected_mult}, hook=true) on the startup line:\n{combined}"
    );
}

fn main() {
    use std::ffi::OsStr;

    if let Ok(mode) = std::env::var(CHILD_MODE_ENV) {
        if mode == "parent_with_non_utf8" {
            // Re-run `strip_all_mimalloc_env` inside a process whose environment
            // contains an unrelated non-Unicode value to prove it never panics.
            let exe = std::env::current_exe().expect("current test executable");
            spawn_child(&exe, "defaults", &[]);
            return;
        }
        run_child(&mode);
        return;
    }
    let exe = std::env::current_exe().expect("current test executable");
    spawn_child(&exe, "defaults", &[]);
    spawn_child(
        &exe,
        "overrides",
        &[
            ("MIMALLOC_PURGE_DELAY", OsStr::new("0")),
            ("MIMALLOC_ARENA_PURGE_MULT", OsStr::new("2")),
        ],
    );
    spawn_child(
        &exe,
        "legacy_and_lowercase",
        &[
            ("MIMALLOC_RESET_DELAY", OsStr::new("7")),
            ("mimalloc_arena_purge_mult", OsStr::new("3")),
        ],
    );
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        spawn_child(
            &exe,
            "parent_with_non_utf8",
            &[("WYRD_NON_UTF8_TEST", OsStr::from_bytes(b"bad\xffval"))],
        );
    }

    // Exercise the actual `wyrd-server` production binary startup in sanitized
    // subprocesses to verify `fn main()` configures mimalloc purging and
    // `server_main()` installs the purge hook end-to-end.
    verify_wyrd_server_binary_startup(&[], 25, 1);
    verify_wyrd_server_binary_startup(
        &[
            ("MIMALLOC_PURGE_DELAY", OsStr::new("0")),
            ("MIMALLOC_ARENA_PURGE_MULT", OsStr::new("2")),
        ],
        0,
        2,
    );
}
