//! Diagnostic CLI example that runs a full byte-for-byte physical Vortex
//! warehouse census (`bifrost_storage::vortex::census`) against a local
//! ClickBench `storage_dir` (and optional `.wyrd` state directory).

use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use bifrost_storage::vortex::bifrost_process_session;
use bifrost_storage::vortex::census::{census_warehouse, discover_live_vortex_paths};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("usage: vortex_census <storage_dir> [wyrd_dir] [--json <out.json>]");
        return ExitCode::from(2);
    }
    let input_dir = PathBuf::from(&args[0]);
    // If given a `--keep-state` ClickBench root (containing `storage/` +
    // `state.json`), inspect its `storage/` subdirectory (and `.wyrd/` if
    // present) so `postgres.dump` and `state.json` are excluded, matching the
    // benchmark's exact `total_disk_bytes` root.
    let (storage_dir, auto_wyrd) =
        if input_dir.join("storage").is_dir() && input_dir.join("state.json").is_file() {
            let wyrd = input_dir.join(".wyrd");
            (input_dir.join("storage"), wyrd.is_dir().then_some(wyrd))
        } else {
            (input_dir, None)
        };
    let mut wyrd_dir: Option<PathBuf> = auto_wyrd;
    let mut json_out: Option<PathBuf> = None;
    let mut idx = 1_usize;
    while idx < args.len() {
        if args[idx] == "--json" {
            if let Some(p) = args.get(idx + 1) {
                json_out = Some(PathBuf::from(p));
                idx += 2;
                continue;
            }
            eprintln!("--json requires an output path");
            return ExitCode::from(2);
        }
        wyrd_dir = Some(PathBuf::from(&args[idx]));
        idx += 1;
    }

    let live = match discover_live_vortex_paths(&storage_dir) {
        Ok(live) => live,
        Err(err) => {
            eprintln!("discover_live_vortex_paths failed: {err}");
            return ExitCode::from(1);
        }
    };
    let session = bifrost_process_session();
    let census = match census_warehouse(&storage_dir, wyrd_dir.as_deref(), &live, &session) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("census_warehouse failed: {err}");
            return ExitCode::from(1);
        }
    };
    println!("{}", census.format_summary());
    if let Some(path) = json_out {
        match serde_json::to_string_pretty(&census)
            .map_err(|e| e.to_string())
            .and_then(|s| fs::write(&path, s).map_err(|e| e.to_string()))
        {
            Ok(()) => eprintln!("wrote JSON census to {}", path.display()),
            Err(err) => {
                eprintln!("failed writing JSON census: {err}");
                return ExitCode::from(1);
            }
        }
    }
    ExitCode::SUCCESS
}
