//! Author a Verifier and the Service it checks in Rust, then verify a reply.

use wyrd_ai::verify::{Check, ComparisonOperator, Requirement, Service, Verifier};
use wyrd_ai::{serde_json::json, state::WyrdState};

/// Declares `reply-demo` with its `refund-check` Verifier, verifies one reply,
/// and prints the verdict and the retained execution ID.
///
/// # Errors
///
/// Returns the refusal of the declaration or the verification.
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 1. Create a Verifier
    let rule = Verifier::new("refund-check", None)
        .inputs([("answer", json!({ "type": "string" }))])
        .requirements([Requirement::new(
            "no-promise",
            "Never guarantee a refund.",
            Check::assert(
                "inputs.answer",
                ComparisonOperator::NotContains,
                "guaranteed refund",
            ),
        )]);
    let service = Service::new("reply-demo", None).verified_by([rule]);

    // 2. Run the Verifier
    let state = WyrdState::declare(&service).await?;
    let result = state
        .run()
        .observe()
        .verify("refund-check", json!("You have a guaranteed refund."))
        .await?;
    println!("{} {}", result.outcome.verdict, result.execution_id);
    Ok(())
}
