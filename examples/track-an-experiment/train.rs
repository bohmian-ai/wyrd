//! Record one training Run of the churn-training Experiment.

use wyrd_ai::experiments::{Metric, Parameter, RunStatus, StartRun};
use wyrd_ai::{Experiments, WyrdError};

/// Records two parameters, three loss samples and a note, then ends the Run.
///
/// # Errors
///
/// Returns the [`WyrdError`] of an invalid value or a refused request.
#[tokio::main]
async fn main() -> Result<(), WyrdError> {
    let experiments = Experiments::connect().await?;
    // Starting a Run declares the churn-training Experiment the first time.
    let start = StartRun::builder("churn-training")
        .run_name("baseline")
        .build()?;
    let run = experiments.start_run(start).await?;
    run.log_parameters(&[
        Parameter::new("learning_rate", 0.05)?,
        Parameter::new("max_depth", 3)?,
    ])?;
    for (epoch, loss) in (1..).zip([0.52, 0.41, 0.33]) {
        // Queued locally and delivered in the background.
        run.log_metrics(&[Metric::new("loss", loss)?.with_step(epoch)?])?;
    }
    run.log_text("loss fell from 0.52 to 0.33", "notes/summary.txt")
        .await?;
    // Delivers what is queued and ends the Run.
    let summary = run.end(RunStatus::Finished).await?;

    println!("{}: Run {}", summary.status.as_str(), summary.run_id);
    Ok(())
}
