//! The process the engine benchmark measures: the production
//! [`VerificationEngine`](vala_verify::VerificationEngine) and nothing around
//! it. No HTTP, SDK, PostgreSQL or Scribe runs here; [`host`] supplies the
//! bounded in-memory resources and recording, and [`window`] runs the
//! executions.
//!
//! The capacity driver starts it and speaks one JSON line each way: a
//! configuration answered by this process's identity, then one `run` per
//! window answered by what it executed, or one `heap` answered by the capture
//! it saved. Closing its input ends it.

mod host;
mod window;

use std::io::{BufRead, Write};

use serde::Deserialize;
use serde_json::{Value, json};
use wyrd_benchmark::heap;

use window::Executions;

/// What ended this process or refused a window.
type Error = Box<dyn std::error::Error + Send + Sync>;

/// Samples this process's allocations once a run asks for a heap profile.
#[global_allocator]
static GLOBAL: heap::SampledSystem = heap::SampledSystem;

/// Worker threads every window runs on, whatever its concurrency, so one
/// task and many share one runtime.
const WORKER_THREADS: usize = 16;

/// The first line this process reads.
#[derive(Deserialize)]
struct Configuration {
    /// What to profile.
    profile: Profile,
}

/// The profiles this process records itself.
#[derive(Deserialize)]
struct Profile {
    /// Whether to sample allocations.
    heap: bool,
}

/// Every later line this process reads.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Command {
    /// Run one window.
    Run {
        /// Tasks, each running one execution at a time.
        clients: usize,
        /// The window's length.
        seconds: f64,
    },
    /// Save a heap profile.
    Heap {
        /// The capture's path without its extension.
        stem: String,
    },
}

/// Answer the driver's commands until it closes this process's input.
///
/// # Errors
/// Returns a malformed command, an invalid window, or a failed read, write or
/// capture.
fn main() -> Result<(), Error> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(WORKER_THREADS)
        .enable_time()
        .build()?;
    let mut lines = std::io::stdin().lock().lines();
    let first = lines.next().ok_or("no configuration arrived")??;
    let configuration: Configuration = serde_json::from_str(&first)?;
    if configuration.profile.heap {
        heap::start();
    }
    let executions = Executions::new()?;
    answer(&json!({ "ready": {
        "process": env!("CARGO_BIN_NAME"),
        "pid": std::process::id(),
        "version": env!("CARGO_PKG_VERSION"),
        "worker_threads": WORKER_THREADS,
    } }))?;
    for line in lines {
        match serde_json::from_str(&line?)? {
            Command::Run { clients, seconds } => {
                let window = runtime.block_on(executions.run(clients, seconds))?;
                answer(&json!({ "done": window }))?;
            }
            Command::Heap { stem } => {
                let path = format!("{stem}.pb.gz");
                std::fs::write(&path, heap::profile())?;
                answer(&json!({ "heap": { "paths": [path] } }))?;
            }
        }
    }
    Ok(())
}

/// Write `value` as one line the driver reads at once.
///
/// # Errors
/// Returns a closed output.
fn answer(value: &Value) -> std::io::Result<()> {
    let mut output = std::io::stdout().lock();
    writeln!(output, "{value}")?;
    output.flush()
}
