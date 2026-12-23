# Registry and Card detail design direction

[Review the navigation mocks](review.md). This is a design review against public product documentation and Wyrd's checked-in contracts. The [selected designs](../references.md#selected-designs) govern each detail surface. The comparisons below explain the choices.

## What to borrow

| Product | Useful interaction | Wyrd application |
|---|---|---|
| Comet | [Project panels](https://www.comet.com/docs/v2/guides/experiment-management/analyze-experiments/) compare training trials. [Model Registry](https://www.comet.com/docs/v2/guides/model-registry/using-model-registry/) separates model versions and their context. [Artifact lineage](https://www.comet.com/docs/v2/guides/artifacts/artifacts-lineage/) connects data to the work that used it. [Opik](https://www.comet.com/docs/opik/development/prompt-library/overview) treats prompts as versioned definitions. | Start from the recorded Run selection. Keep the version visible while inspecting an interface, input data or Prompt. Follow recorded references. |
| MLflow | [Tracking](https://mlflow.org/docs/latest/ml/tracking/) groups Runs for comparison. Its [Model Registry](https://mlflow.org/docs/latest/ml/model-registry/workflow/) ties a version to its origin. [Prompt Registry](https://mlflow.org/docs/latest/genai/prompt-registry/create-and-edit-prompts/) compares templates. | Keep group, trial and exact Card identities distinct. Put a comparison action where the user selects the second version. Only Prompt currently has field-level version comparison in Wyrd. |
| Weights & Biases | [Registry](https://docs.coreweave.com/products/registry) groups versioned model and dataset artifacts. [Lineage](https://docs.coreweave.com/products/registry/lineage) explains use. The [Run Comparer](https://github.com/wandb/docs/blob/main/models/app/features/panels/run-comparer.mdx) helps isolate configuration differences. | Keep version and name adjacent. Use existing Relationships and Run comparison. Wyrd's inventory already has a kind and version structure. Adding collections, stars or aliases would change the product contract. |
| Langfuse | [Prompt versions](https://langfuse.com/docs/prompt-management/features/prompt-version-control) expose changes. [Experiment comparison](https://langfuse.com/docs/evaluation/experiments/compare-experiments) leads from aggregate results to comparable cases. [Agent graphs](https://langfuse.com/docs/observability/features/agent-graphs) derive from traces. | Compare exact Prompts and let users move from Run summaries to recorded outputs. Keep observed execution graphs in Trace. The Agent Card describes the declared configuration. |

## Decisions by surface

### 1. Registry navigation

Use C. Keep the [platform navigation rules](../../../spec.md#registry) for Services, Cards, Experiments and Verify → Verifiers. Render each kind once in the expanded hybrid sidebar. The collapsed picker and the sidebar set the same filter. Preserve the other filters and clear the cursor on a kind change.

[Card listing](../../../../../../architecture/wyrd-design.md#card-listing) returns readable versions in ascending registration order by default. The [host](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/cards.ts#L103) requests 50 at a time. The [kind and status lists](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/schemas.ts) supply 13 kinds and five filterable statuses. Use only the returned page length for “shown.” The separate Home inventory includes prereleases in its counts and orders recent registrations differently. Those counts would misrepresent a filtered Registry list.

### 2. Experiments

**Start with Runs for the selected Experiment version.** Put search, Run status, selection and Compare above the table. Keep metric columns aligned. A row opens one Run. Checkboxes select two or three for comparison, including selections carried across pages. Show differing and shared values and recorded histories by step or elapsed time. A higher metric alone has no implied quality direction.

Use the [approved Experiment journey](../../../../../inactive/verification-agent-evidence-context/spec.md#review-results-in-the-ui), [recording model](../../../../../../architecture/wyrd-design.md#experiment) and [current limits and statuses](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/lib/experiment-host.ts#L17). Run states are running, finished, failed and killed. Keep the [seven Run tabs](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/experiments/RunView.tsx#L25). They are Overview, Metrics, Parameters, Artifacts, Plots, Hardware and Lineage. The [older deferred inspection](../../../../../inactive/wyrd-ui-refresh/design/closeout-001-sql/cards/experiment.md) predates this workspace. PostgreSQL supplies registry identity. Bifrost supplies tracking history and object metadata. Authorized readers serve selected file bytes.

### 3. Prompt

**Read the exact authored definition first.** Put provider and model by the version. Render portable roles and content in order or preserve the native protocol body. Group derived variables, media variables and response format with the definition. Show exact referencing Agents under Used by. In Versions, compare only after the user chooses a counterpart. Keep Files and YAML. Omit deployment labels, playground controls and performance tiles.

[Prompt contract](../../../../../../architecture/wyrd-design.md#prompt) · [Prompt read and comparison rules](../../../../../inactive/wyrd-ui-refresh/design/closeout-001-sql/cards/prompt.md) · [Current version comparison](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/tenant-cards-detail.tsx#L174)

### 4. Model

**Answer “What can I send this model, and what does it return?”** Lead with interface and task, then align declared inputs and outputs. Show artifact references and recorded file information. Use exact relationships for provenance. Retain exact-subject Observe and Verify links where supported. Omit registry promotion stages, fabricated training lineage, automatic telemetry and inline drift charts.

[Model spec](../../../../../../crates/wyrd-spec/src/card/model.rs#L23) · [Model overview](../../../../../inactive/wyrd-ui-refresh/design/closeout-001-sql/cards/model.md)

### 5. Data

**Lead with the declared schema.** Make column names and types easy to compare. Identify declared targets, then show splits, stats and SQL only when present. Use the existing Files and Relationships paths. A baseline can be referenced by a Verifier judging something else. Follow that Verifier to results. Avoid a dataset preview, inferred quality score or automatic drift query.

[Data spec](../../../../../../crates/wyrd-spec/src/card/data.rs#L21) · [Data baseline distinction](../../../../../inactive/wyrd-ui-refresh/design/closeout-001-sql/cards/data.md#data-is-a-baseline-not-automatically-the-judged-subject)

### 6. Agent

**Lead with the exact Prompt and declared execution route.** Keep linked Prompt content readable, followed by declared tool names and sources, Run configuration and verification bindings from the exact declaration. Use the shared version chooser, relationships, Files and YAML. An actual tool invocation, token count, cost or runtime graph requires recorded evidence. Keep these outside the Agent overview.

[Agent spec](../../../../../../crates/wyrd-spec/src/card/agent.rs#L351) · [Current Agent read contract](../../../../../inactive/wyrd-ui-refresh/design/closeout-001-sql/cards/agent.md)

### 7. Service

**Show what this version deploys.** Group component aliases with their exact references and declared verification bindings. Follow with deployment and telemetry correlation configuration. Keep Charts separate and label Service family scope across versions. Keep Versions, Files and YAML. A declared binding is not a pass or failure.

[MLflow's trace dashboard](https://www.mlflow.org/docs/latest/genai/tracing/observe-with-traces/dashboard/) and [Langfuse metrics](https://langfuse.com/docs/metrics/overview) are useful references for investigating usage and latency. Neither establishes a direct equivalent to Wyrd's [Service declaration](../../../../../../crates/wyrd-spec/src/card/service.rs#L16). Follow the [current Service and Model/Data rules](../../../../../inactive/wyrd-ui-refresh/spec.md#L140). They supersede older overview telemetry proposals. Keep Service Overview free of automatic signal queries.

## Scope guardrails

The [current Card host](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/tenant-cards-detail.tsx#L129) determines the kind-specific tabs. Reuse exact version selection, existing permissions, authorized files and paged server-derived relationships. Keep the inventory and full Card destinations free of a peek pane. These studies establish no additional operations, permissions, entity types or telemetry reads.
