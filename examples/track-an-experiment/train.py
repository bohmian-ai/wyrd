"""Record one training Run of the churn-training Experiment."""

from wyrd.experiment import Metric, start_run

# Starting a Run declares the churn-training Experiment the first time.
with start_run("churn-training", run_name="baseline") as run:
    run.log_parameters({"learning_rate": 0.05, "max_depth": 3})
    for epoch, loss in enumerate([0.52, 0.41, 0.33], start=1):
        # Queued locally and delivered in the background.
        run.log_metric(Metric("loss", loss, step=epoch))
    run.log_text("loss fell from 0.52 to 0.33", path="notes/summary.txt")
# Leaving the block delivers what is queued and ends the Run.

print(f"{run.status}: Run {run.run_id}")
