// Record one training Run of the churn-training Experiment.
import { Metric, WyrdClient } from "wyrd-ai";

const experiments = WyrdClient.connect().experiments;
// Starting a Run declares the churn-training Experiment the first time.
const run = await experiments.withRun({ experiment: "churn-training", runName: "baseline" }, async (run) => {
  run.logParameters({ learning_rate: 0.05, max_depth: 3 });
  for (const [epoch, loss] of [0.52, 0.41, 0.33].entries()) {
    // Queued locally and delivered in the background.
    run.logMetric(new Metric("loss", loss, { step: epoch + 1 }));
  }
  await run.logText("loss fell from 0.52 to 0.33", { path: "notes/summary.txt" });
  return run;
});
// withRun delivered what was queued and ended the Run.

console.log(`${run.status}: Run ${run.runId}`);
