# Wyrd platform console

Status: finalized

## Remaining delivery

The maintainer chose dependency-based delivery after 004 and one integrated
console for acceptance. The [21-task design](remaining-tasks.md) replaces
005–011 as the basis for planning. The approved product design, work
through 004, evidence, study coverage and single release stay intact.
Keep one packet. Integrating a working capability on `main` neither enables
hosted services on an unconfigured installation nor authorizes release.

**Draft notification tests.** The maintainer requires workspace-scoped
`destinations:write` and `destinations:invoke` plus `connections:use` on
the selected connection for an unsaved target. A changed target is a draft
even when the editor started from a saved destination. For the unchanged
saved target, invoke on that destination suffices. Verify each missing
grant stops the send before provider contact.

The maintainer approved this design. [Revision 7](../spec.md#approval-boundary)
is approved for [planning](../tasks/README.md). Retain the earlier tasks as
references for coverage and evidence.

## Rebuild handoff

Revision 6 records the [previous order](delivery-sequence.md#execution-target-after-approval).
Review each working slice before extending it. Keep incompatible encoding
changes together and reuse accepted evidence across slices.

The maintainer approved the design across [all ten review groups](new_style/remaining-reviews.md).
Use the [approved gallery](new_style/index.html) and
[reference index](new_style/references.md) for the replacement UI.

### Problem and outcome

The existing application distributes product SQL, session handling and remote state across
browser code, SSR loaders and Node. A developer should be able to enter a
workspace, run a verification, follow its exact evidence to a trace and return
to the same filters without exposing another workspace’s results. A workspace
admin can manage grants, credentials, storage and charges. A platform admin
can operate the deployment without access to customer evidence or secrets.

### Connected flow and acceptance evidence

1. **Enter.** Rust serves the React build and resolves one selected workspace
   session while the route module loads. TanStack Router owns validated URLs.
   TanStack Query owns in-memory remote results. Never wait for another session
   lookup before each panel. Cancel reads, discard the client and clear Recent
   on detected identity changes. Verify tenant mismatch, Back, logout, late
   responses, cross-tab changes and restored pages. The [identity decision](ui-architecture.md#agreed-identity-lifecycle-following-openobserve)
   excludes a session generation and continuous permission probing.
2. **Start using Wyrd.** The [three guides](new_style/quickstarts/review.md)
   must run against the shipped interfaces. Exercise YAML and native Verifiers,
   Bifrost table creation, write and read, and OTEL setup and emission.
   Preserve working API, CLI, SDK and MCP journeys across the route cutover.
3. **Investigate.** Commit filters and time bounds to the URL. Rust validates
   requests and grants, applies the bounded predicate and returns typed
   independent results. Bifrost retains evidence. PostgreSQL holds control
   metadata. Prove exact result and span selection, partial failure, pruning,
   cancellation and the [per-interaction ceilings](backend-reads.md#counting-rules).
   Show findings independently of execution completion and the recorded verdict.
4. **Manage.** Exercise role assignment independently of role definition,
   credential ceilings, binding activation, delivery retries and notification
   tests. Prove that workspace permissions bound every read and mutation,
   including direct requests. Reject platform access to customer content.
   Retain platform-specific fresh proof for sensitive changes.
5. **Account.** Reconcile accepted logical bytes and confirmed object lifetimes
   before estimating charges. Keep UTC calendar reporting distinct from the
   paid anniversary cycle. Verify deletion, delayed capacity refresh, quota
   overrides, no commercial actions on ordinary OSS, and the [billing matrix](new_style/usage/delivery-plan.md#acceptance-matrix)
   in integration and local simulation. The [anniversary decisions](new_style/usage/anniversary-billing.md)
   govern all hosted charges. Sample prices and tax amounts are fixtures.

### Specification boundary

Follow the [governing authorities](ui-architecture.md#authority-reconciliation)
and [console specification](../spec.md).
Preserve tenant isolation, refusal, cancellation, accessibility
and trace behavior. Replace assertions tied to SSR request counts, browser SQL,
API key browser entry, retired Card kinds and the external App bundle at the
corresponding owner. No new endpoint or billing result has been measured here.

The specification must name affected
persistent records, migration boundaries and read budgets before planning.
Module names, private component boundaries and equivalent implementation
details remain with implementers. Live prices, tax configuration and backup
expiry commitments are launch inputs. The actual Stripe integration is external.

## Styling review · 2026-12-17

Use the [UI rebuild reference index](new_style/references.md) to find the
selected screenshots, runnable studies and source files for each surface.

Use the [console palette and typography](new_style/review.md) and the
[approved shell](new_style/shells/index.html), the slim 56px plum product rail with a 208px
resizable, collapsible sidebar, 48px header and 24px status bar.

The maintainer agreed to keep expandable fields and counts in the sidebar,
with service, environment, time, WHERE, Run and Live in the toolbar. Removable
filter chips stay visible when the sidebar collapses. The [toolbar study](new_style/filters/index.html)
uses the approved shell.
The maintainer selected
[B, the stacked toolbar](new_style/filters/b-long.png), for Verify and Observe.
Place the WHERE editor below the scope controls and actions. Start at one
line, grow automatically to four visible lines, then scroll internally.
Allow manual expansion beyond four lines. Keep the chart visible while editing.
The mock uses local sample data and a plain text editor for layout review.

[chart study](new_style/charts/review.md) · The maintainer selected [B, Failure detail](new_style/tables/b-light.png),
for Verify. Show total executions above failed executions on a shared time
axis with independently labeled count scales. A single selected verdict
uses one count series. Both charts reuse the same verdict buckets. Keep
the ranked Verifier result independent.

[Verify table study](new_style/tables/review.md) · The maintainer selected
[B, Verdict first](new_style/tables/b-light.png), for Verify. Use 36px rows
and lead with verdict, Verifier and Card, showing both exact versions.
Keep newest-first ordering and show execution status separately.

[execution detail study](new_style/executions/review.md) · The maintainer
selected [B, Judgment first](new_style/executions/b-light.png). Completed
failures open the first failed requirement in declared order. Explicit
selections take priority. Keep the timeline visible and Graph one click away.

[trace study](new_style/traces/review.md) · The maintainer selected A as the default with C available through the docking
control. Keep 26px rows and a resizable inspector on the right or below.
Preserve span selection across both positions and all three trace views.

[Observe explorer study](new_style/explorer/review.md) · The maintainer
selected B, with all three charts aligned on one time axis. A span result
opens Trace detail with the exact span selected. Use the same operation
symbols, service colors, error indicators and separate input and output
token counts throughout. Reuse the Trace inspector, initially on the right,
and remember the user’s choice of right or bottom. Back restores the
search, tab, order, page and scroll position.

[Logs study](new_style/logs/review.md) · The maintainer selected B + C. Open the inspector on the right by default
and share the resizable bottom dock and orientation preference with Trace
detail. Keep 36px rows and optional wrapping. Following a recorded span
link opens that span in the waterfall. Back restores the selected log.

[Metrics study](new_style/metrics/review.md) · The maintainer selected C. Keep a searchable metric list in the existing
Observe sidebar, one selected chart and a Recorded points tab. The metric
title opens the picker when the sidebar is collapsed.

[Observe overview study](new_style/overview/review.md) · The maintainer selected C.
Place aligned request, error rate and latency charts above service entry
metrics and recent failed trace roots. Preserve the time window when
filtering by service. Open a failure at its recorded root in Trace detail.

[Browser RUM study](new_style/browser/review.md) · The maintainer selected
C. Open Performance by default, honor explicit links and retain application
and ingestion window across tabs. Reuse the right and bottom inspector
positions for session timelines and error occurrences.

[dashboard discovery study](new_style/dashboards/review.md) · The maintainer selected C. Preserve 36px rows,
last-saved order and a service selector when the sidebar is collapsed.
Searching titles across pages would extend the list contract.

[dashboard workspace study](new_style/workspace/review.md) · The maintainer selected C + B. Keep the grid visible with a
right inspector for routine edits. Move settings below when needed to
preserve the editable grid width. Expand to the dedicated editor for SQL
and larger previews, retaining the selection and dashboard draft.

[SQL Workbench study](new_style/workbench/review.md) · The maintainer selected [C, Adaptive](new_style/workbench/c-light.png).
Fit the editor to the query within the available height. Keep results
below it at full width. Allow dragging the divider, double-clicking to
restore automatic sizing and expanding either pane independently.
At 1440 × 900 the sample shows all ten columns and twelve complete rows.

[saved queries and charts study](new_style/saved/review.md) · The maintainer
selected [C, Hybrid](new_style/saved/c-light.png). Keep recently opened
queries and charts in the Bifrost sidebar. Order the Saved library by
last save, with Service family filters and separate Queries and Charts
tabs using the existing single-kind list filter. Open the definition
without running SQL and keep the current draft available. Cross-page
title search requires the same list extension as dashboard discovery.

[Bifrost Tables study](new_style/schema/review.md) · The maintainer selected [C, Hybrid](new_style/schema/c-light.png).
Filter the current table's columns beside SQL
and open Tables for namespace browsing and comparison. Preserve the draft,
selection and column filter. Browsing metadata does not execute SQL.

[Registry study](new_style/registry/review.md) · The maintainer selected [C, Hybrid](new_style/registry/c-light.png).
Keep Services and Experiments as kind shortcuts. When the sidebar is
collapsed, expose the searchable kind picker in the toolbar. Preserve
one row per exact version and registration order. The [Card design review](new_style/registry/direction.md) maps
Comet, MLflow, Weights & Biases and Langfuse patterns to current Wyrd
contracts for navigation, Experiments, Prompt, Model, Data, Agent and
Service. Each approved kind-specific study below owns its content.

[shared Card detail study](new_style/card-detail/review.md) · The maintainer selected [C, Hybrid](new_style/prompts/c-light.png)
for the shared frame. The Prompt study demonstrates it with an approved body.
The 48px identity row and 40px tab area retain
the exact version, status, UID and registration date at desktop widths.
Keep kind-specific tabs and actions. Narrow screens retain identity facts
in Metadata. No right pane is introduced.

[Prompt study](new_style/prompts/review.md) · The maintainer selected C + B. Use [C, Message sequence](new_style/prompts/c-light.png)
for portable Prompts and [B, Source](new_style/prompts/native.png) for
native provider bodies and YAML. Preserve authored roles and native
structure, use compiled variable metadata and compare only explicitly
chosen versions on the Versions tab.

[Agent study](new_style/agents/review.md) · The maintainer selected [C, Hybrid](new_style/agents/c-light.png).
The maintainer approved the [Verifier layout](new_style/binding-detail/index.html).
Count only the Agent version’s own declared bindings. Omit the Verification
node for zero, show the exact Verifier name and version for one, and show
one node with the count for multiple bindings. Open a table in declaration
order with name/version search, an activation filter and expandable activation
and notification details. Connections show declared configuration
only. The Prompt section uses the approved message sequence. Tool selection
and binding activation have no implied permissions or runtime results.

[Service study](new_style/services/review.md) · The maintainer selected [C, Hybrid](new_style/services/c-light.png).
Selecting a kind filters the inventory. Two aliases referencing the same
exact Card keep separate binding lists. Service-wide bindings have their
own scope. The graph shows declared membership only.

[Model study](new_style/models/review.md) · The maintainer selected
[C, Hybrid](new_style/models/c-light.png). Keep the compact signature diagram
above side-by-side schemas on desktop. Searching or scrolling inputs keeps
outputs visible. Stack the tables at narrow widths.
The examples cover 32 classification inputs and dynamic tensor
dimensions for generation. The diagram summarizes the declared signature.
Sample input describes the format only.

[Data study](new_style/data/review.md) · The maintainer selected
[C, Hybrid](new_style/data/c-light.png). Keep compact statistics and split
information above the searchable schema. Highlight declared targets and
preserve column positions when filtering by name, type or target. Show split proportions only for a known partition. For SQL-backed
Data, show named queries and the declared default without executing them.

[Experiment overview study](new_style/experiments/review.md) · The maintainer selected
[C, Hybrid](new_style/experiments/c-light.png). Keep the comparison bar hidden
until selection. Show removable names for all selected Runs, including
Runs on other pages. Compare takes two or three Runs from one exact Experiment
version. Text search covers the current page. Status and sort precede paging.

[Run overview study](new_style/runs/review.md) · The maintainer selected
[C, Hybrid](new_style/runs/c-finished.png). Keep the latest value and step
with each compact history chart. Show parameters,
linked Cards and recorded source together. Preserve partial results and avoid
inferring a cause from failed status or progress from the latest step.

Limit Run Overview to four metric histories with a link to all metrics.
[Metrics study](new_style/run-metrics/review.md) · The maintainer selected
[C, Hybrid](new_style/run-metrics/c-light.png). Keep the searchable metric list
beside one selected history with step and elapsed time controls, a preview of
the latest loaded points and a table view.
Keep latest values and steps distinct from the loaded history range. The scale
example uses 48 metrics and 150 files, including 36 stored plot images.
Plots open their corresponding file in Artifacts.

[Run comparison study](new_style/run-comparison/review.md) · The maintainer selected
[C, Hybrid](new_style/run-comparison/c-light.png). Keep Run identities visible
while scrolling and place compact charts above the value tables. Latest
values use the first selected Run as the reference. Omit deltas for missing
measurements. Keep recorded endpoints on both step and elapsed time axes.
The differences toggle applies to parameters.

[Run Lineage study](new_style/run-lineage/review.md) · The maintainer selected
[C, Hybrid](new_style/run-lineage/c-light.png). Keep the compact graph above
Model judgments and source provenance. Show Experiment membership and exact Card associations
without implying data flow. Scope judgments to exact Model UIDs and the
selected interval. Keep Run status and source provenance separate.

[Run Hardware study](new_style/run-hardware/review.md) · The maintainer selected
[C, Aligned charts](new_style/run-hardware/c-light.png). Share one elapsed-time
cursor across CPU, memory, network and disk. Expand CPU for individual cores.
Show gaps for missing samples and skip the read when recording is disabled.

[Run Artifacts study](new_style/run-artifacts/review.md) · The maintainer selected
[C, Hybrid](new_style/run-artifacts/c-light.png). Keep Bifrost table references
visible above searchable file folders. Preview only the selected output in
an expandable viewer. Show at most 50 rows for the selected Run and distinguish
an empty table from restricted access. Plots open their original file.

[Run Parameters study](new_style/run-parameters/review.md) · The maintainer selected
[C, Hybrid](new_style/run-parameters/c-light.png). Keep scalar values aligned,
summarize JSON until expanded and reveal nested search matches inline.
Preserve literal keys, exact integers and read-only values. Filter keys and
values locally using the loaded Run detail.

[Run Plots study](new_style/run-plots/review.md) · The maintainer selected
[C, Gallery](new_style/run-plots/c-light.png). Keep image and filename links
to the corresponding file in Artifacts. A separate control opens the
[expanded preview](new_style/run-plots/expanded-light.png). Arrow keys move
within the loaded page. Escape returns to the same gallery position.
Keep lazy loading and up to 24 stored images per page.

[Artifact Card study](new_style/artifacts/review.md) · The maintainer selected
[C, Hybrid](new_style/artifacts/c-light.png). Keep a compact declaration
summary above the file explorer. Distinguish declared integrity and size
from each stored file’s digest and size. Clear selection on version change.
For an [external-only version](new_style/artifacts/c-external.png), show
the URI and declared fields without stored-file actions.

[Mcp Card study](new_style/mcp/review.md) · The maintainer selected [C, Connection summary](new_style/mcp/c-light.png).
Show the registered endpoint and transport above required scopes and declared
details. Filter long scope lists locally and stack the sections on narrow
screens. Keep tool selection on the Agent. Card status describes registration
and makes no claim about live connectivity or granted access.

[Verifier Card study](new_style/verifiers/review.md) · The maintainer selected
[C, Hybrid](new_style/verifiers/c-light.png). Keep a compact dependency
graph above expandable requirements. Use sections on narrow screens.
Distinguish step requirements from whole-Verifier requirements and show
the decision rule. Keep recorded outcomes in Execution detail.

**Repository Card · approved.** The maintainer selected
[C, hybrid](new_style/repositories/c.png) in the [study](new_style/repositories/review.md).
Show the policy and a bounded preview of review executions. Keep selection
distinct from Card lifecycle. History identifies the policy used for each
execution, even when the reader opens another version. Use the repository-filtered execution page budget in the [specification](../spec.md).

**Review · Repositories · approved.** The maintainer selected
[C, hybrid](new_style/repository-list/c.png) in the [directory study](new_style/repository-list/review.md).
Show readiness beside the repository, explain exceptions and keep GitHub
access, selected version and binding counts distinct. Review activity stays
on the pull request and repository detail surfaces.

**Repository detail from Review · approved.** The maintainer selected
[C, Review context](new_style/review-repository/c.png) in the [study](new_style/review-repository/review.md). Reuse the Repository Card components, lead with recent executions
in Review and preserve the filtered directory return path. Keep the recorded
policy on each execution independent of the version being inspected.

**Repository onboarding · approved.** The maintainer selected
[C, contextual setup](new_style/repository-onboarding/c.png) in the [study](new_style/repository-onboarding/review.md).
Use numbered steps and an example checkout. Highlight the Verifier path
relative to wyrd.toml. The developer supplies the Verifier and declares locally.

**Grant preview · approved.** Before saving an assignment, show the
operations this role grants at the chosen scope and explain each excluded
operation. Block submission when none apply. Use the already loaded role
and permission catalog, with no preview request. Preserve the Rust
[binding compiler](../../../../crates/wyrd-spec/src/auth/access.rs#L381)
for scope compatibility and final validation, subject to the approved
separation of Card and execution reads. Label the preview as this grant’s
contribution. Other grants and credential ceilings still affect access.

**Permission catalog · approved.** Define the typed catalog in `wyrd-spec`.
Expose it through `GET /v1/access/permissions` in `wyrd-server`. Include
resource and action identifiers, labels, descriptions, compatible scope
types and custom-role eligibility. Reuse the Rust validation rules, including
Card-kind restrictions. Replace hardcoded editor choices with this catalog.
TanStack Query caches the result under the existing identity lifecycle.
One HTTP read on a cold cache, none on a fresh hit, zero catalog SQL
or Bifrost statements. Rust validates every grant. The catalog describes
possible operations, not the viewer’s grants. See [Datadog permissions](https://docs.datadoghq.com/api/latest/roles/list-permissions/)
and [Google IAM eligibility](https://docs.cloud.google.com/iam/docs/custom-roles-permissions-support).

**Using shared connections · approved.** Require `destinations:write`
on the target and `connections:use` on the chosen connection when attaching
or changing a destination’s connection. A read of redacted metadata does
not authorize attachment. An account invoking a configured destination
needs `destinations:invoke` for delivery, without a connection grant.
Preserve per-attempt authorization and connection safety checks. See
[AWS PassConnection](https://docs.aws.amazon.com/dtconsole/latest/userguide/security-iam.html)
and [Azure service connections](https://learn.microsoft.com/en-us/azure/devops/pipelines/policies/permissions).

**Shared notification connections · approved.** Use `connections:read`
for redacted metadata and `connections:write` to create, rotate or disable
shared notification connections. Support workspace grants and individual
connection grants. Creation requires workspace scope because the connection
does not exist yet. Destination permissions confer no connection administration.
Keep credential storage, redaction, provider checks and current-credential
resolution at delivery under the [connection owner](../../../../architecture/wyrd-design.md#L3605).
This decision covers notification connections only. It does not change
GitHub or identity-provider permissions.

**Destination scope · approved.** Extend the existing typed assignment
scopes to cover one tenant destination alongside workspace-wide grants.
Apply read, write and invoke independently. For example, a grant to invoke
the engineering Slack destination does not grant production PagerDuty
access, destination edits or connection administration. Preserve current
authorization checks on declaration and each attempt. See [Grafana contact
points](https://grafana.com/docs/grafana/latest/alerting/set-up/configure-roles/)
and [SNS topic grants](https://docs.aws.amazon.com/sns/latest/dg/sns-using-identity-based-policies.html).
The [scope contract](../../../../crates/wyrd-spec/src/auth/permission_scope.rs#L54)
needs revision before implementation.

**Permission catalog after Card removals · approved.** Author inline
activation rules with the owning Card’s scoped `cards:write`. Remove
`triggers:write`. Replace `operators:read`, `operators:write` and
`operators:invoke` with `destinations:read`, `destinations:write` and
`destinations:invoke`. Using a destination does not confer administration
or credential access. Preserve separate tenant connection ownership and
the current authorization check on every delivery attempt. Keep `audit:read`
for administrative history without restoring an Audit Card or navigation.
Keep `executions:read` independent. These are permission resources.

Apply the [connection contract](../../../../architecture/wyrd-design.md#delivery),
role bundles, checks and grant surfaces through the spec. The [current
operations](../../../../crates/wyrd-spec/src/auth/permission.rs#L618) are
tenant-wide. The Roles study
illustrates layout only where its operation names differ.

**Card and execution reads · separation approved.** A grant of
`cards:read` no longer implies `executions:read` in the proposed model,
including at workspace scope. Each operation applies independently at the
assigned scope. Keep family and exact-version containment, trusted execution
parents, credential ceilings and sensitive-content controls. A role may
explicitly include both. No Execution Card or new scope type.

For Repository/support-api, Card read alone shows the registered definition
and bindings. Execution read alone covers retained PR reviews, results,
findings and evidence for that Repository without exposing its definition.
Both allow both views. Neither read grants approval, rerun or feedback writes.
Enforce the distinction on lists, counts, searches, direct reads, downloads
and Bifrost queries. Retain additional checks for each surface.

Spec handoff must revise the [current compiler rule](../../../../crates/wyrd-spec/src/auth/access.rs#L366),
[Repository contract](../../../../architecture/wyrd-design.md#L3694) and
[visibility rules](../../../../architecture/wyrd-security-posture.md#L1075).
Review built-ins and approval prerequisites explicitly. Existing roles that
name both operations still grant both. This decision changes design only.

**Service account creation · approved.** Allow a tenant admin to include one
optional scoped role in the existing atomic creation request. Default to no
grant. Keep the optional Service family restriction separate. It grants no
access. A credential administrator without tenant administration can still
create an account without either option. Show the first key once.

**Data expiration · approved.** The maintainer selected [C, inspector](new_style/expiration/review.md).
Show the effective period alongside the stored rule, inherited default and applicable bounds.

**Workspace subscription · C approved.** Keep current usage, the comparison table and the contextual upgrade preview together. [Anniversary billing A approved](new_style/usage/anniversary-billing.md). Prospective prorated ingress grants A approved. Preserve accrued overages. No rollover approved. Incremental upgrades and prospective rate changes approved. Original UTC anniversary with short-month fallback approved. Over-limit downgrades A approved. Failed renewal A approved with 14 days of grace. Hosted 90-day nonpayment lifecycle A approved. Day 90 triggers review. Staged erasure A approved. Self-service deletion approved with 30-day recovery. Invoice corrections A approved with a 24-hour reconciliation window. Aggregate-first invoice precision A approved. Cancellation, reactivation and provider-managed hosted tax approved. Hybrid billing management A approved. Wyrd owns plans and usage. The hosted portal owns payments, billing details and invoice documents. [Billing C approved](new_style/billing/review.md). [Subscription lifecycle C approved](new_style/lifecycle/review.md). [Workspace deletion C approved](new_style/deletion/review.md). [Notifications C approved, including a Test action](new_style/notifications/review.md). [Platform navigation and overview C approved](new_style/platform-overview/review.md). [Platform workspaces and admins C approved](new_style/platform-directory/review.md). [Platform configuration C approved](new_style/platform-config/review.md). [Security revision approved](new_style/platform-config/review.md#approved-security-revision). Remove browser maintenance and ordinary platform-admin recovery. Retain workspace credential management and deployment-managed encryption. [Platform performance, subsystems and operational traces A approved](new_style/platform-performance/review.md). [Subscription study](new_style/subscription/review.md).

**Workspace quota overrides · C approved.** Keep the selected resource, measurements and effective-limit preview together in platform administration. [Quota study](new_style/quota/review.md).

**Storage management · C approved.** Keep the size-ranked inventory and contextual inspector, ownership-aware actions, single-file confirmation and measured capacity refresh. [Storage study](new_style/storage/review.md).

**Resource allowances · approved direction.** Separate monthly accepted ingress with eligible retention from standalone storage capacity. No automatic hosted storage overages. Billing simulation belongs in normal integration tests and plain `mise run dev:full` alongside the GitHub mock. [Approved design, sequencing and acceptance matrix](new_style/usage/delivery-plan.md) for the revised spec. Anniversary billing supersedes the original midmonth terms. Capacity values are illustrative fixtures.

**Accounting correctness · approved outcome.** Meter confirmed object lifetimes. Withhold unverifiable charges and totals. Include backend and browser pricing scenarios in OSS. Keep Stripe integration external and disable commercial actions on ordinary installs. [Accounting design](new_style/usage/accounting-design.md) · [Expected results](new_style/usage/pricing-cases.csv).

**Usage, cleanup, quota and plans · scope approved.** Correct storage accounting within this console rebuild. Users must be able to delete eligible data to reclaim space. Platform administrators must be able to raise a workspace quota, including on self-hosted installations. SaaS workspace administrators must be able to see current plan terms and upgrade. Keep commercial upgrades disabled in regular OSS operation with a local test path. See the [accounting evidence](new_style/usage/accounting-review.md) and [approved billing decisions](new_style/usage/anniversary-billing.md).

**Usage · approved.** The maintainer selected [C and the Overview correction](new_style/usage/review.md).
The [usage accuracy findings](new_style/usage/accounting-review.md) require correction within this change before relying on estimates for billing.
The usage report supplies ingress by source and current storage for the whole workspace.
Keep current storage separate from time-window ingress.

**Integrations entry · approved.** The maintainer selected [C, direct](new_style/integrations/review.md).
The approved GitHub detail layout remains unchanged.

**Secrets · approved.** The maintainer selected [C, grouped](new_style/secrets/review.md).
Preserve owner-specific actions. Replacing a credential changes the value.
Renewing encryption reseals the same value with a new data key. Deployment
wrapping-key rotation stays outside workspace Settings.

**Sign-in · approved.** The maintainer selected [C, grouped](new_style/sign-in/review.md).
Keep company SSO activation and enforcement separate.

**Service accounts layout · approved.** The maintainer selected [C, grouped](new_style/service-accounts/review.md).
C keeps runtime, keys and roles together in the selected account pane and
places identity beside the optional grant during creation.

**Roles · approved.** The maintainer selected [C, grouped permissions](new_style/roles/c.png)
with a persistent selection summary and the [People assignment preview](new_style/roles/grant.html).
Preserve one role and one scope per grant. The [study](new_style/roles/review.md) uses an
illustrative catalog subset and supersedes the earlier editor screenshots.

**People · approved.** The maintainer selected [C, compact](new_style/people/c.png). [Design record](new_style/people/review.md).
C combines a compact directory with Members and Invitations tabs and one
selected-person pane. Show grant source and scope, separate direct removal
from inherited access, and require a reason for suspension.

**Account · approved.** The maintainer selected [C, grouped](new_style/account/c.png). [Design record](new_style/account/review.md).
C pairs sign-in and session controls above personal key metadata. The
workspace switch is shown only for multiple signed-in workspaces.

**Workspace Overview · approved.** The maintainer selected [C, grouped](new_style/workspace-overview/c.png). [Design record](new_style/workspace-overview/review.md).
C leads with exceptions, groups access and security beside usage and
expiration, and gives Gateway a full-width section. Keep Overview read-only.

**Settings navigation · approved.** The maintainer selected
[C, dividers](new_style/settings-navigation/c.png) in the
[navigation study](new_style/settings-navigation/review.md). Keep Account
and Workspace headings, open Overview and keep Gateway separate.

**Home · approved.** The maintainer selected [C, side by side](new_style/home/c.png). [Design record](new_style/home/review.md).
C puts grouped failures beside observed Services, then the viewer’s charts
and all-time Card inventory. Preserve independent section states and the
existing Home selection rules.

**Gateway Pricing · approved.** The maintainer selected [C, inline history](new_style/gateway-pricing/c.png). [Compare A, B and C](new_style/gateway-pricing/review.md).
C keeps the rates visible while one model’s version history opens inline.
Show when budgets use a different version and keep negotiated price changes
separate from policy changes. The fixtures use illustrative amounts.

**Gateway Capture · approved.** The maintainer selected
[C, individual fields](new_style/gateway-capture/c.png) in the [study](new_style/gateway-capture/review.md). Show one metadata-only state and independent request and
response content choices. Show the saved policy, access requirements,
redaction limits and the effect of a full recording queue before saving.
Capture is best effort in every mode. If staging is full, drop the recording,
count it for the tenant and expose the loss in Gateway Overview. Inference
continues subject to normal authorization, admission and accounting. Keep
asynchronous Scribe delivery to Bifrost. The spec must revise the
[standalone reservation rule](../../../../architecture/wyrd-design.md#L854)
and its capture-only refusal. This is a design decision pending implementation.

**Gateway budget editor · approved.** The maintainer selected
[C, identity-first editor](new_style/budget-editor/c.png) in the [study](new_style/budget-editor/review.md).
Budget by workspace, role, Service account or user. Use principal IDs for
Service accounts and users. Include kind on the existing principal choices
read. Keep invocation permission separate. Expose target and exhaustion
behavior. Default to Report only. Check duplicates by subject, target and
UTC period. Show how rejecting affects unpriced attempts and fallbacks.

**Gateway Controls · approved.** The maintainer selected
[C, hybrid](new_style/gateway-controls/c.png) in the [study](new_style/gateway-controls/review.md). Keep a summary and unsaved indicator for each section. Edit
one section at a time with independent Save and Discard. Unknown cost
stays with Budgets. Capture explains that call metadata is always recorded.

**Gateway Deployments · approved.** The maintainer selected
[C, hybrid](new_style/gateway-deployments/c.png) in the [study](new_style/gateway-deployments/review.md).
Group deployment and adapter, show current admission state and open the
selected route in the inspector. Keep historical usage in Overview. Explain
that qualifying failures temporarily move a route behind healthy candidates
on the serving replica. Cooldown alone never refuses a call.

**Gateway Overview · approved.** The maintainer selected
[C, hybrid](new_style/gateway-overview/c.png) in the [design record](new_style/gateway-overview/review.md). Align successful calls, failures and refusals, and latency above
the deployment and model table. Show known cost by currency and count
unpriced calls separately. Keep server-local recording counters distinct.

**GitHub integration · approved.** The maintainer selected
[C, hybrid](new_style/github-integration/c.png) in the [study](new_style/github-integration/review.md). Keep connection management in Settings, linked from Review.
Separate the GitHub access action from disconnect. Show repository access
and automatic verification independently. Missing Card data stays unknown.

**Pull requests list · approved.** The maintainer selected
[C, hybrid](new_style/pull-list/c.png) in the [study](new_style/pull-list/review.md).
Keep repository and number with
the title and align commit, trigger, admission counts and time. Each row
opens the exact review, including repeated reviews of the same commit.

**Pull request review.** Use the selected execution, member navigation and finding
layouts below. Preserve readable reports if source is unavailable. Feedback
never changes the verdict.

**Multi-step Verifier execution · graph first approved.** Use the
[execution graph](new_style/review-workflow/sweeps.png) above a contextual
inspector for all multi-step Verifiers. This supersedes the earlier default
layout for multi-step runs. Keep explicit result, report and finding links
pinned. Select the failed requirement for a completed failure with no explicit
selection. Keep one node per authored step, with exact invocation selection
below. Preserve the recorded-work fallback without definition access.
The [connected PR walkthrough](new_style/review-workflow/index.html) shows
the default dev:full example. Its [fixture and comparison](new_style/review-workflow/review.md)
separate example-specific authored rules from general behavior.

Use the existing grammar-aware renderer on all supported code surfaces,
including excerpts, patches, suggestions, declarations and structured output.
Center button labels and icons together.

**Review outcomes · approved.** Lead with completion, finding count and
severity for the selected readable report. Show the recorded verification
verdict beside the authored requirement. Preserve unavailable and incomplete
states. Never infer success from zero findings or combine member verdicts.
Use a coverage-based advisory example first in documentation. Also show how
to enforce severity thresholds through authored requirements. No new runtime
mode. The [dev:full study](new_style/review-workflow/overview.png) retains
its intentionally failing enforcement example. Repository rules decide
whether a check blocks merging.

**Multiple Verifiers on one PR · approved.** The maintainer selected
[C, persistent navigator](new_style/review-navigation/c.png). Use the existing
sidebar for filtering and selection. When hidden, use [B, scrollable tabs](new_style/review-navigation/narrow.png).
Distinguish review sets on the same commit and preserve each member’s
selection independently. Keep verdicts separate. This supersedes the
horizontal member strip in earlier desktop report studies. See the [navigation study](new_style/review-navigation/review.md).

**Finding navigation · approved.** The maintainer selected
[C, hybrid](new_style/findings/c.png) in the [24-finding study](new_style/findings/review.md).
Group findings by file within the selected report. Filter by severity,
search by title, path or ID, and move between matching findings. Show the
explanation, retained source, suggested change and then feedback in one
reader. On [narrow screens](new_style/findings/narrow.png), switch between
list and reader. Keep the Verifier navigator independent.

**Card inventory.** Keep the ten kinds in the [root rules](../../../../AGENTS.md).
[Lineage](../../../../architecture/wyrd-design.md#lineage), provenance queries
and Bifrost permission audit survive independently of Card registration.

**Invitation acceptance · C approved.** [Compact enrollment](new_style/invitation/index.html) mirrors workspace sign-in. A link supplies the one-use code privately. Show a masked code field only on manual entry. Offer only server-allowed enrollment methods. Opening the page consumes nothing. Successful redemption creates the account, assigned access and session together. Existing identities return to sign-in without merging. For an unusable invitation request a fresh link from the administrator. Continue to Home. Offer Getting started on first entry and keep it available from Home.

**Getting started · approved.** [Three independent guides](new_style/quickstarts/index.html) cover authoring and running a Verifier, registering a Bifrost table and writing and reading a row, and configuring Wyrd-managed OpenTelemetry. Keep setup collapsible and use the selected SDK throughout. Carry the [executable example requirements](new_style/quickstarts/review.md#acceptance-for-the-ui-refactor) into the revised spec and UI tasks. Completion requires running the published examples in all three languages against a real Wyrd test server and verifying their results.

**Contact verification · C approved.** [Account → Recovery email](new_style/account/review.md#recovery-email--c-approved) leads with the emailed link. Offer Enter code for people reading mail elsewhere. Require the initiating browser and a live session for the same workspace User. Request within five minutes of human sign-in, verify within fifteen minutes of issuance. Show this setting when email discovery is available. Keep profile email separate. On replacement notify the old address and invalidate its reset proofs. Reuse the browser email request and verify endpoints.

**Browser API key removal · C approved.** [Workspace sign-in](new_style/workspace-login/index.html) accepts human sign-in methods only. Retire the key form and browser key-to-session exchange for both personal and Service account keys. Preserve programmatic authentication and scoped API access. Before retiring the route, replace the lost initial password instructions in `wyrd init`. An authorized administrator must be able to issue a one-use reset code through the CLI using the existing User administration API without SMTP or a browser session. Verify this from a clean installation, migrate browser fixtures to human sign-in, and prove neither key type creates a browser session. Required SSO still uses provider recovery. Reconcile the signed-out route inventory and security posture in the specification revision.

**Password recovery · C approved.** [Staged reset](new_style/password-reset/index.html) starts with the workspace username and gives the same accepted response for every admitted request. Keep “I already have a code” beside the return link. Without mail delivery, go straight to the administrator-issued code form. Submit the single-use 15-minute code and new password together. Expired, used and invalid codes share one retry message. Return to sign-in with confirmation and require a fresh login. Invalidate password sessions and password-based CLI renewals. API keys remain valid. Hide reset when password sign-in is disabled and direct stale links back to the permitted provider.

**Workspace sign-in · C approved.** [Compact sign-in](new_style/workspace-login/index.html) keeps the unboxed composition and names the workspace once. Show Forgot password beside Password whenever password sign-in is enabled. Only the email request depends on mail delivery. Show the permitted password form, full-width company SSO and paired social providers in server order. Promote SSO when it is the only routine method. Keep invitation entry secondary. Preserve Rust policy, pending, rejection, recovery and unavailable states.

**Workspace entry · C approved.** [Open a workspace](new_style/workspace-entry/index.html) uses the unboxed login composition. Accept a key or extract the key from a pasted workspace URL and continue to same-origin workspace sign-in. Show Find my workspaces and Create a workspace as secondary rows only when the server offers each flow. Hide the section when neither is available. Email discovery gives the same response for every address. Only after browser-bound verification show workspace names and keys. Selecting one starts normal sign-in. Keep active-session switching in Account. Local auth retains its direct development sign-in.

**Platform Performance overview · A approved.** Keep the [replica table](new_style/platform-performance/review.md) above the four aligned charts. Selecting a replica scopes the charts and preserves the fleet rows. Gateway rates are aggregate measurements. No workspace evidence or capture access. The maintainer also approved A for all four subsystem pages. Keep the aligned trend charts above the breakdown table. [Operational traces A](new_style/platform-performance/review.md#operational-traces--a-approved) is approved. Show up to five sampled server traces below each subsystem breakdown. Open the shared full-page waterfall with a platform-only inspector. Back restores the subsystem and scroll position.

## Binding configuration · design decision

The maintainer approved removing Trigger as a standalone Card kind.
Keep optional inline `runs_on: TriggerSpec` on each verification binding.
Omission retains explicit-only activation. Preserve schedule windows and
timezone defaults, group quiet periods measured from acknowledged evidence,
Repository-only pull request eligibility, and validation against the bound
Verifier. Freeze the inline declaration with its owning Card version using
the [existing digest path](../../../../crates/wyrd/wyrd-server-registry/src/cards/service.rs#L1957).
Changing one binding must leave every other binding and prior version intact.

Show the rule directly in binding details. Remove Trigger from Card navigation,
registration, reference resolution and standalone detail. Carry the change
through schemas, clients, CLI, MCP, SDKs, examples and docs. No compatibility
alias. The four-product review found
[inline event rules](https://docs.github.com/en/actions/reference/workflows-and-actions/events-that-trigger-workflows),
[intervals attached to DAGs](https://airflow.apache.org/docs/apache-airflow/stable/dag-run.html)
and [evaluation settings](https://grafana.com/docs/grafana/latest/alerting/fundamentals/alert-rule-evaluation/).
[Temporal schedules](https://docs.temporal.io/web-ui) have independent operational controls.
Wyrd activates only through bindings.

The [binding activation contract](../../../../architecture/wyrd-design.md#binding-activation)
owns these rules.

**Operator decision.** The maintainer approved removing Operator as a
standalone Card kind and retaining reusable tenant destinations. Bindings
select destinations for failure or group verdict changes. Keep tenant
connections as credential owners. Preserve authorization, HTTP and notification
delivery, independent dispatches, retries and history. See the
[delivery contract](../../../../architecture/wyrd-design.md#delivery).

**Binding detail layout · approved.** The maintainer selected
[C, structured expansion](new_style/binding-detail/c.png) in the
[interactive study](new_style/binding-detail/index.html). The same Agent has
24 bindings in declaration order. Inspect the hourly refund-window binding
to compare its Slack override with its inherited PagerDuty summary.
[Grafana](https://grafana.com/docs/grafana/latest/alerting/monitor-status/view-alert-rules/)
uses a filterable rule list. [Carbon](https://carbondesignsystem.com/components/data-table/usage/)
suggests expanding supplementary information and using a panel for more
involved content. Keep the activation rule and destinations together under the selected row.
Label each message as Default or Override. Stack sections at narrow widths.
Show declared configuration only.

**Notification templates · approved.** Follow [OpenObserve’s default and
override model](https://openobserve.ai/docs/user-guide/analytics/alerts/notification-dependencies/).
Each destination supplies a default message template. A binding may override
the message for a selected destination using Wyrd’s existing template syntax.
Resolve the override or inherited default when creating the dispatch. Keep
routing and credentials separate from the message. Defer a template registry.

**Destination changes and history · approved.** [OpenObserve links destinations
by name](https://openobserve.ai/docs/user-guide/analytics/alerts/notification-dependencies/)
and resolves configuration [per send attempt](https://github.com/openobserve/openobserve/blob/58bdd61279bda05d8d0f394abd504787d7b1a1e0/src/core/src/alerts/alert.rs#L3301-L3335).
Scheduled partial retries [skip successful destinations](https://github.com/openobserve/openobserve/blob/58bdd61279bda05d8d0f394abd504787d7b1a1e0/src/core/src/alerts/scheduler/handlers.rs#L4815-L4855).
Its [evaluation history](https://openobserve.ai/docs/user-guide/analytics/alerts/alert-history/)
and [Enterprise audit trail](https://openobserve.ai/docs/user-guide/account-administration/management/audit-trail/)
serve different purposes. Wyrd applies edits to new dispatches.
Block deletion while a binding references the destination.

At dispatch creation, preserve the resolved non-secret target and template.
Retries keep the dispatch ID and original target and template. Retry only
failed destinations eligible under the existing retry policy. Before each
attempt, check current authorization, destination and connection status,
provider compatibility and HTTP origin restrictions. Use current credentials
for that attempt only. If access is revoked, the destination or required
connection is disabled or deleted, or the target is no longer allowed, fail
that dispatch without redirecting it. Never retain credentials in the
dispatch or history.

Keep delivery outcomes and permission audit events in Bifrost. PostgreSQL
owns configuration, authorization metadata and dispatch coordination only.

## Architecture redesign · 2026-12-16

[UI architecture](ui-architecture.md) defines the runtime, session, deployment
and read contracts for the rebuild. The visual references above govern styling.

The console uses React, Vite, TanStack Router and TanStack Query. Rust
serves the SPA and same-origin APIs without a production Node process.
All callers share one tenant-scoped product API under
`/v1/tenants/{tenantKey}/…`. Replace the old paths before v1 without aliases.
The redesign also includes the [SDK endpoint default](ui-architecture.md#agreed-sdk-endpoint-default).
HTTPS uses the same origin for gRPC unless overridden. Plain HTTP keeps
the separate gRPC port.

Agreed surface scope: typed Rust HTTP endpoints consumed by the UI. Adding
an endpoint does not require a new SDK method, CLI command or MCP tool.
Preserve existing MCP server tools and discovery. The redesign will remove
the interactive MCP App, its standalone bundle and its executor.
Remove the Node executor and drop public npm distribution of `wyrd-ai-ui`.
Keep shared React components and loaders internal to the console. External
applications use Wyrd's HTTP API and existing SDKs.

Read contracts and budgets cover [Verify](ui-architecture.md#verify-read-contract-and-budgets),
[Observe, Execution and Trace](backend-reads.md), and
[Gateway, Home, Experiments and Service charts](product-reads.md).

## Authentication references

The approved [workspace sign-in composition](new_style/workspace-login/index.html) covers method selection,
password, SSO, pending, recovery and error states without navigation or a raised
panel. Approval covers the composition. [Platform sign-in and contextual reauthentication C](new_style/platform-auth/review.md) are approved. Keep platform and workspace access separate. Show the acting administrator and pending change. Retain the draft on cancellation or failure and resume only the still-pending action after fresh proof from the same administrator using the original method.
