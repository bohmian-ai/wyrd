# UI rebuild references

[Final handoff](../notes.md#rebuild-handoff) · [Cleanup audit](audit.md) · [Browse screens](index.html)

For each rebuild task, cite the applicable spec, the decision in the
[styling notes](../notes.md#styling-review--2026-12-17) and the exact screenshot
or interaction below. The notes record the approved layouts and behavior. Use the [final design](../notes.md#rebuild-handoff) and its linked read contracts with the [console specification](../../spec.md). Fixtures and demo
controls are design aids. Their presence does not authorize new features.

Open the [approved gallery](index.html) for light, dark, narrow and scenario renders. Keep the
design tree together because the studies use relative imports. Shared sources
include the [brand guide](brand/art-bible.html), [tokens](brand/tokens.css),
[base styles](console.css), [console](console.js), [icons](icons.js),
[shell](shells/study.js) and [Card frame](card-detail/detail.js).
The [approved styling guide](review.md) covers the palette and typography.

## Visibility

Platform operators manage deployment settings and workspace quotas. Workspace
admins own credentials in [Secrets](secrets/index.html) and payload policy in
[Gateway Capture](gateway-capture/index.html). Platform access grants neither
customer evidence nor Gateway captures. Deployment key maintenance has no
browser surface. See the [approved boundary](platform-config/review.md#approved-security-revision).

## Binding update

The [inline activation decision](../notes.md#binding-configuration--design-decision)
supersedes Trigger navigation and versioned Trigger references in earlier
studies. Show the activation under its owning binding and omit standalone
Trigger pages. Replace standalone Operator Cards with reusable destinations
selected on bindings. A binding can override the destination’s default
message. Edits affect new dispatches. Retries retain the original target
and template, subject to current authorization and destination and connection
checks. See [design notes](../notes.md#binding-configuration--design-decision).

Exclude Audit, Trigger and Operator from Card navigation and counts. The [Audit Card decision](../notes.md#styling-review--2026-12-17)
leaves permission auditing unchanged.

[Multi-step PR walkthrough](review-workflow/index.html) · findings-first summary approved ·
[screen index, source and scope](review-workflow/review.md) ·
[graph](review-workflow/sweeps.png) · [context](review-workflow/context.png) ·
[recorded value](review-workflow/recorded.png) · [judgment](review-workflow/judgment.png)

[Usage, deletion, platform quota and SaaS upgrades · delivery plan](usage/delivery-plan.md) · [pricing scenarios](usage/pricing-cases.csv)

## Selected designs

[Getting started](quickstarts/index.html) · [Verification](quickstarts/verify.png) · [YAML](quickstarts/yaml.png) · [Bifrost](quickstarts/table.png) · [OpenTelemetry](quickstarts/telemetry.png) · [Example acceptance](quickstarts/review.md#acceptance-for-the-ui-refactor)

[Invitation acceptance · C](invitation/index.html) · [Light](invitation/c.png) · [Dark](invitation/dark.png) · [Manual code](invitation/manual.png) · [Existing identity](invitation/existing.png) · [Unusable invitation](invitation/bad.png)

[Recovery email · C](account/index.html?recovery) · [Link and code states](account/review.md#recovery-email--c-approved)

[Password recovery · C](password-reset/index.html) · [Request](password-reset/c.png) · [Enter code](password-reset/requested.png) · [Without email](password-reset/admin.png) · [Dark](password-reset/dark.png) · [Existing code](password-reset/code.png) · [Invalid code](password-reset/invalid.png) · [Password rejected](password-reset/weak.png) · [Rate limited](password-reset/wait.png) · [Complete](password-reset/done.png) · [Disabled](password-reset/disabled.png)

[Workspace sign-in · C](workspace-login/index.html) · [Light](workspace-login/c.png) · [Dark](workspace-login/dark.png) · [SSO only](workspace-login/sso.png) · [Password only](workspace-login/password.png) · [Rejected](workspace-login/error.png)

[Workspace entry · C](workspace-entry/index.html) · [Light](workspace-entry/c.png) · [Dark](workspace-entry/dark.png) · [Direct only](workspace-entry/direct.png) · [Discovery](workspace-entry/find.png) · [Verified selection](workspace-entry/choose.png)

[Operational traces · Inline samples](platform-performance/index.html?page=3) · [Waterfall](platform-performance/trace.png) · [Decision](platform-performance/review.md#operational-traces--a-approved)

[Performance subsystems · Trends first](platform-performance/review.md#subsystems--a-approved) · [Memory](platform-performance/memory.png) · [Verification](platform-performance/verification.png) · [Bifrost](platform-performance/bifrost.png) · [Gateway](platform-performance/gateway.png)

[Platform Performance overview · Replicas first](platform-performance/index.html) · [Decision](platform-performance/review.md) · [Selected replica](platform-performance/replica.png)

[Platform providers C](platform-config/c.png) · [Mail](platform-config/mailC.png) · [Approved security boundary](platform-config/review.md#approved-security-revision) · [Source](platform-config/review.md)

[Platform workspaces C](platform-directory/c.png) · [Admins C](platform-directory/adminsC.png) · [Source](platform-directory/review.md)

[Platform authentication C](platform-auth/index.html) · [Confirmation](platform-auth/c.png) · [States and handoff](platform-auth/review.md)

[Platform overview C](platform-overview/c.png) · [Edit settings](platform-overview/challenge.png) · [Source](platform-overview/review.md)

[Notifications C](notifications/c.png) · [Delivery history](notifications/history.png) · [Test delivery](notifications/test.png) · [Source](notifications/review.md)

[Workspace deletion C](deletion/c.png) · [Recovery](deletion/pending.png) · [States and source](deletion/review.md)

[Subscription lifecycle C](lifecycle/c.png) · [Cancellation](lifecycle/cancel.png) · [States and source](lifecycle/review.md)

[Billing management C](billing/c.png) · [Paid](billing/active.png) · [States and source](billing/review.md)

[Workspace subscription C](lifecycle/c.png) · [States and source](subscription/review.md) · [Approved anniversary timing](usage/anniversary-billing.md) governs the illustrative dates.

[Workspace quota overrides C](quota/c.png) · [Tighter workspace budget](quota/blocked.png) · [States and source](quota/review.md)

[Storage management C](storage/c.png) · [Confirmation](storage/confirm.png) · [States and source](storage/review.md)

| Interactive HTML | Selected views | Local source and rationale |
| --- | --- | --- |
| [Application shell](shells/index.html) | [c-light](shells/c-light.png) | [study.css](shells/study.css) · [study.js](shells/study.js) |
| [Stacked filters](filters/index.html) | [b-long](filters/b-long.png) | [filters.css](filters/filters.css) · [filters.js](filters/filters.js) |
| [Verify charts](charts/index.html) | [b-light](tables/b-light.png) | [charts.css](charts/charts.css) · [charts.js](charts/charts.js) · [review.md](charts/review.md) |
| [Verify results](tables/index.html) | [b-light](tables/b-light.png) | [review.md](tables/review.md) · [tables.css](tables/tables.css) · [tables.js](tables/tables.js) |
| [Execution detail](executions/index.html) | [b-light](executions/b-light.png) | [execution.css](executions/execution.css) · [execution.js](executions/execution.js) · [review.md](executions/review.md) |
| [Multi-step execution](review-workflow/index.html#sweeps) | [Graph first](review-workflow/sweeps.png) · [Context](review-workflow/context.png) · [Recorded fallback](review-workflow/fallback.png) | [Review](review-workflow/review.md) · [Styles](review-workflow/workflow.css) · [Interaction](review-workflow/workflow.js) |
| [Trace detail and docking](traces/index.html) | [a-standard](traces/a-standard.png) · [a-mixed](traces/a-mixed.png) · [c-mixed](traces/c-mixed.png) | [review.md](traces/review.md) · [trace.css](traces/trace.css) · [trace.js](traces/trace.js) |
| [Observe explorer](explorer/index.html) | [b-traces](explorer/b-traces.png) · [b-genai](explorer/ai.png) | [explorer.css](explorer/explorer.css) · [explorer.js](explorer/explorer.js) · [review.md](explorer/review.md) |
| [Logs and docking](logs/index.html) | [b-light](logs/b-light.png) · [c-light](logs/c-light.png) | [logs.css](logs/logs.css) · [logs.js](logs/logs.js) · [review.md](logs/review.md) |
| [Observe Metrics](metrics/index.html) | [c-http](metrics/c-http.png) · [c-genai](metrics/ai.png) | [metrics.css](metrics/metrics.css) · [metrics.js](metrics/metrics.js) · [review.md](metrics/review.md) |
| [Observe overview](overview/index.html) | [c-light](overview/c-light.png) | [overview.css](overview/overview.css) · [overview.js](overview/overview.js) · [review.md](overview/review.md) |
| [Browser RUM](browser/index.html) | [c-light](browser/c-light.png) | [browser.css](browser/browser.css) · [browser.js](browser/browser.js) · [review.md](browser/review.md) |
| [Dashboard discovery](dashboards/index.html) | [c-light](dashboards/c-light.png) | [dashboards.css](dashboards/dashboards.css) · [dashboards.js](dashboards/dashboards.js) · [review.md](dashboards/review.md) |
| [Dashboard workspace and editor](workspace/index.html) | [c-light](workspace/c-light.png) · [b-light](workspace/b-light.png) | [review.md](workspace/review.md) · [workspace.css](workspace/workspace.css) · [workspace.js](workspace/workspace.js) |
| [SQL Workbench](workbench/index.html) | [c-light](workbench/c-light.png) | [review.md](workbench/review.md) · [workbench.css](workbench/workbench.css) · [workbench.js](workbench/workbench.js) |
| [Saved queries and charts](saved/index.html) | [c-light](saved/c-light.png) | [review.md](saved/review.md) · [saved.css](saved/saved.css) · [saved.js](saved/saved.js) |
| [Bifrost Tables](schema/index.html) | [c-light](schema/c-light.png) | [fields.js](schema/fields.js) · [review.md](schema/review.md) · [schema.css](schema/schema.css) · [schema.js](schema/schema.js) |
| [Card navigation](registry/index.html) | [c-light](registry/c-light.png) | [registry.css](registry/registry.css) · [registry.js](registry/registry.js) · [review.md](registry/review.md) |
| [Shared Card frame](card-detail/review.md) | [Approved Prompt body](prompts/c-light.png) | [detail.css](card-detail/detail.css) · [detail.js](card-detail/detail.js) · [review.md](card-detail/review.md) |
| [Portable and native Prompts](prompts/index.html) | [c-light](prompts/c-light.png) · [native](prompts/native.png) | [prompts.css](prompts/prompts.css) · [prompts.js](prompts/prompts.js) · [review.md](prompts/review.md) |
| [Agent](agents/index.html) | [c-light](agents/c-light.png) · [Many bindings](binding-detail/c.png) | [agents.css](agents/agents.css) · [agents.js](agents/agents.js) · [bindings.css](agents/bindings.css) · [Bindings](binding-detail/index.html) · [Interaction](binding-detail/study.js) · [review.md](agents/review.md) |
| [Binding detail](binding-detail/index.html) | [C, structured expansion](binding-detail/c.png) | [styles](binding-detail/study.css) · [interaction](binding-detail/study.js) · supersedes the Agent study’s expanded row |
| [Service](services/index.html) | [c-light](services/c-light.png) | [review.md](services/review.md) · [services.css](services/services.css) · [services.js](services/services.js) |
| [Model](models/index.html) | [c-light](models/c-light.png) | [models.css](models/models.css) · [models.js](models/models.js) · [review.md](models/review.md) |
| [Data](data/index.html) | [c-light](data/c-light.png) | [data.css](data/data.css) · [data.js](data/data.js) · [review.md](data/review.md) |
| [Experiment](experiments/index.html) | [c-light](experiments/c-light.png) | [experiments.css](experiments/experiments.css) · [experiments.js](experiments/experiments.js) · [review.md](experiments/review.md) |
| [Run overview](runs/index.html) | [c-finished](runs/c-finished.png) | [review.md](runs/review.md) · [runs.css](runs/runs.css) · [runs.js](runs/runs.js) |
| [Run Metrics](run-metrics/index.html) | [c-light](run-metrics/c-light.png) | [metrics.css](run-metrics/metrics.css) · [metrics.js](run-metrics/metrics.js) · [review.md](run-metrics/review.md) |
| [Run comparison](run-comparison/index.html) | [c-light](run-comparison/c-light.png) | [compare.css](run-comparison/compare.css) · [compare.js](run-comparison/compare.js) · [review.md](run-comparison/review.md) |
| [Run Lineage](run-lineage/index.html) | [c-light](run-lineage/c-light.png) | [lineage.css](run-lineage/lineage.css) · [lineage.js](run-lineage/lineage.js) · [review.md](run-lineage/review.md) |
| [Run Hardware](run-hardware/index.html) | [c-light](run-hardware/c-light.png) · [aligned](run-hardware/aligned.png) · [cores](run-hardware/cores.png) | [hardware.css](run-hardware/hardware.css) · [hardware.js](run-hardware/hardware.js) · [review.md](run-hardware/review.md) |
| [Run Artifacts](run-artifacts/index.html) | [c-light](run-artifacts/c-light.png) · [image](run-artifacts/c-image.png) · [JSON](run-artifacts/c-json.png) | [artifacts.css](run-artifacts/artifacts.css) · [artifacts.js](run-artifacts/artifacts.js) · [review.md](run-artifacts/review.md) |
| [Run Parameters](run-parameters/index.html) | [c-light](run-parameters/c-light.png) · [collapsed](run-parameters/collapsed.png) · [search](run-parameters/c-search.png) | [parameters.css](run-parameters/parameters.css) · [parameters.js](run-parameters/parameters.js) · [review.md](run-parameters/review.md) |
| [Run Plots](run-plots/index.html) | [c-light](run-plots/c-light.png) · [Expanded](run-plots/expanded-light.png) | [plots.css](run-plots/plots.css) · [plots.js](run-plots/plots.js) · [review.md](run-plots/review.md) |
| [Artifact Card](artifacts/index.html) | [c-light](artifacts/c-light.png) · [Details](artifacts/details.png) · [External](artifacts/c-external.png) | [cards.css](artifacts/cards.css) · [cards.js](artifacts/cards.js) · [files.js](artifacts/files.js) · [review.md](artifacts/review.md) |
| [Mcp Card](mcp/index.html) | [c-light](mcp/c-light.png) · [Minimal](mcp/c-minimal.png) · [24 scopes](mcp/c-many.png) | [mcp.css](mcp/mcp.css) · [mcp.js](mcp/mcp.js) · [review.md](mcp/review.md) |
| [Verifier Card](verifiers/index.html) | [c-light](verifiers/c-light.png) · [Narrow](verifiers/narrow.png) · [Five steps](verifiers/c-review.png) | [verifier.css](verifiers/verifier.css) · [verifier.js](verifiers/verifier.js) · [examples.js](verifiers/examples.js) · [review.md](verifiers/review.md) |
| [Repository Card](repositories/index.html) | [C, hybrid](repositories/c.png) · [Earlier version](repositories/earlier.png) · [Dark](repositories/dark.png) | [review](repositories/review.md) · [styles](repositories/repository.css) · [interaction](repositories/repository.js) |
| [Multiple Verifiers on one PR](review-navigation/index.html) | [C, navigator](review-navigation/c.png) · [B when hidden](review-navigation/narrow.png) · [Advisory](review-navigation/advisory.png) | [study and sources](review-navigation/review.md) |
| [Finding navigation](findings/index.html) | [C, hybrid](findings/c.png) · [High only](findings/high.png) · [Narrow](findings/narrow.png) | [study and sources](findings/review.md) |
| [Pull requests list](pull-list/index.html) | [C](pull-list/c.png) · [Dark](pull-list/dark.png) · [Narrow](pull-list/narrow.png) | [study.css](pull-list/study.css) · [study.js](pull-list/study.js) · [review.md](pull-list/review.md) |
| [Review · Repositories](repository-list/index.html) | [C](repository-list/c.png) · [Dark](repository-list/dark.png) · [Narrow](repository-list/narrow.png) | [study and sources](repository-list/review.md) |
| [Repository detail from Review](review-repository/index.html) | [C](review-repository/c.png) · [Expanded](review-repository/expanded.png) · [Earlier version](review-repository/earlier.png) | [study and source](review-repository/review.md) |
| [Repository onboarding](repository-onboarding/index.html) | [C](repository-onboarding/c.png) · [Dark](repository-onboarding/dark.png) · [Narrow](repository-onboarding/narrow.png) | [study and source](repository-onboarding/review.md) |
| [GitHub integration](github-integration/index.html) | [C](github-integration/c.png) · [Access lost](github-integration/lost.png) · [Disconnect](github-integration/confirm.png) | [study and source](github-integration/review.md) |
| [Gateway Overview](gateway-overview/index.html) | [C](gateway-overview/c.png) · [Inspect](gateway-overview/inspect.png) · [Partial data](gateway-overview/partial.png) | [study and source](gateway-overview/review.md) |
| [Gateway Deployments](gateway-deployments/index.html) | [C](gateway-deployments/c.png) · [No selection](gateway-deployments/none.png) · [Revoked](gateway-deployments/revoked.png) | [study and source](gateway-deployments/review.md) |
| [Gateway Controls](gateway-controls/index.html) | [C](gateway-controls/c.png) · [Fallback](gateway-controls/fallback.png) · [Capture](gateway-controls/capture.png) | [study and source](gateway-controls/review.md) |
| [Gateway budget editor](budget-editor/index.html) | [C](budget-editor/c.png) · [Model](budget-editor/model.png) · [Report only](budget-editor/report.png) | [study and source](budget-editor/review.md) |
| [Gateway Capture](gateway-capture/index.html) | [C](gateway-capture/c.png) · [Metadata only](gateway-capture/metadata.png) · [Both](gateway-capture/both.png) | [study and source](gateway-capture/review.md) |
| [Gateway Pricing](gateway-pricing/index.html) | [C](gateway-pricing/c.png) · [Editor](gateway-pricing/edit.png) · [Unpriced](gateway-pricing/unknown.png) | [study and source](gateway-pricing/review.md) |
| [Home](home/index.html) | [C](home/c.png) · [Partial failure](home/partial.png) · [Saved empty](home/empty.png) | [study and source](home/review.md) |
| [Settings navigation](settings-navigation/index.html) | [C](settings-navigation/c.png) | [study and source](settings-navigation/review.md) |
| [Workspace Overview](workspace-overview/index.html) | [C](workspace-overview/c.png) · [Restricted](workspace-overview/restricted.png) · [No issues](workspace-overview/quiet.png) | [study and source](workspace-overview/review.md) |
| [Account](account/index.html) | [C](account/c.png) · [Create key](account/create.png) · [Switch](account/switch.png) | [study and source](account/review.md) |
| [People](people/index.html) | [C](people/c.png) · [Invitations](people/pending.png) · [Inspector](people/narrow.png) | [study and source](people/review.md) |
| [Data expiration](expiration/index.html) | [C](expiration/c.png) · [Default](expiration/default.png) | [study and source](expiration/review.md) |
| [Usage](usage/index.html) | [C](usage/c.png) · [Overview](usage/overview.png) | [study](usage/review.md) · [Accounting review](usage/accounting-review.md) |
| [Integrations](integrations/index.html) | [C](integrations/c.png) · [Connection](integrations/start.png) | [study and source](integrations/review.md) |
| [Secrets](secrets/index.html) | [C](secrets/c.png) · [Revoke](secrets/revoke.png) | [study and source](secrets/review.md) |
| [Sign-in](sign-in/index.html) | [C](sign-in/c.png) · [Enforcement](sign-in/confirm.png) | [study and source](sign-in/review.md) |
| [Service accounts](service-accounts/index.html) | [C](service-accounts/c.png) · [Initial role](service-accounts/create.png) | [study and source](service-accounts/review.md) |
| [Roles](roles/index.html) | [C](roles/c.png) · [Assignment preview](roles/grant.html) · [Notifications](roles/notifications.png) | [study and source](roles/review.md) |
