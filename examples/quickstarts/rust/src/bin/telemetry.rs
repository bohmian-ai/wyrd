//! Send one span to Wyrd through the standard `tracing` macros.

use wyrd_ai::otel::start_telemetry;
use wyrd_ai::state::{ConfigureOptions, WyrdState};
use wyrd_ai::verify::Service;

/// Declares `hello-wyrd`, exports one `hello` span as that Service, and drains
/// telemetry before exiting.
///
/// # Errors
///
/// Returns a refused declaration, a tracing pipeline that is already
/// installed, or an export that failed to drain.
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 1. Start telemetry and send a span
    let state = WyrdState::declare(&Service::new("hello-wyrd", None)).await?;
    state.configure(ConfigureOptions::default())?;
    let telemetry = start_telemetry(&state)?;

    tracing::info_span!("hello").in_scope(|| println!("Hello, Wyrd!"));

    let flushed = telemetry.shutdown();
    state.shutdown().await?;
    flushed?;
    Ok(())
}
