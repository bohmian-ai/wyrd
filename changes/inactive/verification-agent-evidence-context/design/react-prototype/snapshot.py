"""Export the local churn-forecast sweep for the standalone design review."""

import base64
import json
import tempfile
from pathlib import Path

from wyrd.bifrost import Bifrost
from wyrd.cards import CardRef, Cards
from wyrd.experiment import get_metric_history, get_run, list_artifacts, search_runs


def ref(card: CardRef) -> dict[str, str]:
    return {
        "name": card.name,
        "kind": str(card.kind).split(".")[-1],
        "version": card.version,
        "uid": str(card.uid),
    }


def main() -> None:
    cards = Cards()
    bifrost = Bifrost()
    runs = []
    summaries = search_runs({"experiment": "churn-forecast"}).items
    if len(summaries) != 3:
        raise ValueError("Expected the three Runs of the local churn-forecast sweep")
    for summary in summaries:
        run = get_run(summary.run_id)
        artifacts = {item.path: item for item in list_artifacts(run.run_id).items}
        plot = artifacts["plots/learning_curve.png"]
        with tempfile.TemporaryDirectory() as folder:
            bundle = cards.pull(plot.card_ref, Path(folder) / "plot")
            png = bundle.destination / "cards/root/artifacts/learning_curve.png"
            image = base64.b64encode(png.read_bytes()).decode("ascii")
        predictions = (
            bifrost.sql(
                "SELECT customer_id, churned, churn_probability, predicted "
                f"FROM {artifacts['predictions'].table_name} WHERE run_id = $1 ORDER BY customer_id",
                [run.run_id],
            )
            .to_arrow()
            .to_pylist()
        )
        measurements = (
            bifrost.sql(
                "SELECT name, value, observed_at FROM bifrost.experiments.hardware "
                "WHERE run_id = $1 ORDER BY observed_at, run_sequence, record_ordinal",
                [run.run_id],
            )
            .to_arrow()
            .to_pylist()
        )
        hardware = {}
        for sample in measurements:
            hardware.setdefault(sample["name"], []).append(
                {
                    "timestamp": sample["observed_at"].isoformat(),
                    "value": sample["value"],
                }
            )
        history = {}
        for metric in run.metrics:
            page = get_metric_history(run.run_id, metric.name, order="step", limit=200)
            if page.next_cursor:
                raise ValueError(
                    "The review sweep expects at most 200 steps per metric"
                )
            history[metric.name] = [
                {"step": p.step, "value": p.value, "timestamp": p.timestamp.isoformat()}
                for p in page.items
            ]
        runs.append(
            {
                "id": run.run_id,
                "name": run.run_name,
                "status": run.status,
                "startedAt": run.started_at.isoformat(),
                "endedAt": run.ended_at.isoformat(),
                "source": run.source.uri,
                "parameters": {k: v.value for k, v in run.parameters.items()},
                "metrics": {m.name: m.value for m in run.metrics},
                "history": history,
                "hardware": hardware,
                "cards": [ref(c.card) for c in run.cards],
                "plot": "data:image/png;base64," + image,
                "predictions": predictions,
            }
        )
        print(
            run.run_name, len(history["val_auc"]), len(predictions), len(measurements)
        )
    data = {"tenant": "dev", "experiment": ref(run.experiment_ref), "runs": runs}
    Path(__file__).with_name("data.json").write_text(json.dumps(data, allow_nan=False))


if __name__ == "__main__":
    main()
