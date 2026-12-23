# A Python experiment Run

Status: revised Python recording handoff; not implemented or executed end to end.
The current [public interface](experiment-public-interface.md) and
[storage/query design](experiment-storage.md) own the proposed contract.

The user chooses the named Experiment, `churn-training`. One start opens one Run, `depth-3-seed-42`. A later start with run_name `depth-6-seed-42` records another trial in the same Experiment. Model/Data versions and parameters are recorded context, not automatic Experiment-grouping rules. Explicit resume retains an unfinished Run's identity. Finishing the managed scope ends its Run and drains queued records.

Naming recommendation used here: `start_run` / `resume_run` in `wyrd.experiment`. This clarifies the Experiment-versus-Run distinction. The tracking module/helpers are proposed interfaces, not implemented SDK functionality. DataCard/PandasInterface and ModelCard/SklearnInterface/metadata patterns follow current repository examples/tests. Assume a configured Wyrd client and local training/evaluation Parquet files with the named columns.

```python
import matplotlib.pyplot as plt
import pandas as pd
from sklearn.ensemble import GradientBoostingClassifier
from sklearn.metrics import RocCurveDisplay, log_loss, roc_auc_score
from wyrd.cards import VersionBump
from wyrd.data import DataCard, FieldSpec, PandasInterface
from wyrd.model import ModelCard, ModelCardMetadata, ModelSignature, SklearnInterface
from wyrd.experiment import Metric, Parameter, start_run  # Proposed tracking API.

features = ["tenure_days", "orders_90d", "avg_basket"]
train = pd.read_parquet("data/churn-train.parquet")
evaluation = pd.read_parquet("data/churn-evaluation.parquet")
x_train = train[features].astype("float64")
x_evaluation = evaluation[features].astype("float64")
y_train = train["churned"].astype("int64")
y_evaluation = evaluation["churned"].astype("int64")

training_card = DataCard(
    PandasInterface(data=train), name="churn-training-data", version="1.0.0"
)
evaluation_card = DataCard(
    PandasInterface(data=evaluation), name="churn-evaluation-data", version="1.0.0"
)

with start_run(
    experiment="churn-training",
    run_name="depth-3-seed-42",
    record_hardware=True,
) as run:
    run.log_parameters([
        Parameter("max_depth", 3),
        Parameter("learning_rate", 0.05),
        Parameter("seed", 42),
    ])
    run.log_data(training_card, role="input", context="training")
    run.log_data(evaluation_card, role="input", context="evaluation")

    model = GradientBoostingClassifier(
        max_depth=3, learning_rate=0.05, n_estimators=1,
        warm_start=True, random_state=42,
    )
    for step in range(1, 51):
        model.set_params(n_estimators=step)
        model.fit(x_train, y_train)
        probabilities = model.predict_proba(x_evaluation)[:, 1]
        run.log_metrics([
            Metric("val_auc", roc_auc_score(y_evaluation, probabilities), step=step),
            Metric("val_loss", log_loss(y_evaluation, probabilities), step=step),
        ])

    model_card = ModelCard(
        SklearnInterface(model=model),
        name="churn-classifier",
        metadata=ModelCardMetadata(
            task_type="binary_classification",
            signature=ModelSignature(
                [FieldSpec(name, "float64") for name in features],
                [FieldSpec("prediction", "int64")],
            ),
        ),
    )
    model_ref = run.log_model(model_card, version_bump=VersionBump.Patch)
    run.log_table(
        pd.DataFrame({"actual": y_evaluation, "probability": probabilities}),
        name="predictions",
    )
    figure, axis = plt.subplots()
    RocCurveDisplay.from_predictions(y_evaluation, probabilities, ax=axis)
    run.log_plot(figure, path="plots/roc.png")
    plt.close(figure)

print(run.run_id, model_ref)
```

log_table automatically registers an Experiment-name/output-scoped destination
from dataframe types when missing. All Experiment versions and Runs reuse that
table, while exact Experiment UID/name/version and managed Run columns retain
separation. Repeated calls append rows; existing batch identities handle delivery
retries. No per-call snapshot/publication ID or Data Card is created. These
semantics are locked in the interface design. It does not create a JSON Artifact.
This is design,
not an implemented Python helper; Run-output completeness integration is still
being designed.

The metric series are val_auc and val_loss within this Run; no metric carries a
Model/Data selector. The exact training/evaluation Data and output Model remain
Run associations.

The Data/Model interface classes still own serialization/loading. Tracking helpers reuse Card declaration or link supplied exact references, then record the input/output relationship. Each step's metrics become visible while the Run is active; hardware sampling and final draining are automatic. Passing different actual data should declare its correct new Data version or use an existing exact reference, not overwrite `1.0.0`.

This example was syntax-checked only. It cannot be executed end to end until tracking helpers exist; no claimed training/registration result or generated Model version is evidence from execution.
