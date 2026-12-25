//! Verify a support reply against the Verifier `support-reply.yaml` attaches.

use wyrd_ai::{serde_json::json, state::WyrdState};

/// Declares `support-reply.yaml` from the working directory, verifies one
/// reply, and prints the verdict and the retained execution ID.
///
/// # Errors
///
/// Returns the refusal of the declaration or the verification.
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 1. Run the Verifier
    let state = WyrdState::declare("support-reply.yaml").await?;
    let result = state
        .run()
        .observe()
        .verify("no-refund-promise", json!("You have a guaranteed refund."))
        .await?;
    println!("{} {}", result.outcome.verdict, result.execution_id);
    Ok(())
}
