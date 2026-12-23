# Pull request review from declaration to judgment

**Graph first approved for multi-step Verifiers. Findings-first summary approved.** [Open the walkthrough](index.html). All
controls use local data. Select a graph node, switch the selected sweep,
inspect the recorded value, follow a citation back to extraction or inspect
the matching authoring files. Browser Back returns to a previous selection.
The graph can scroll, pan and zoom. Hide definition shows the recorded work
fallback. Feedback is local to this page and clears on reload.

## What a reviewer can answer

| Question | Screen |
| --- | --- |
| Which review and exact Verifier ran? | [Review set](overview.png) |
| How was it built? | [Definition and YAML](definition.png) · [existing definition study](../verifiers/index.html?name=code-review&layout=c) |
| What changed between the pinned commits? | [Extracted changes](extract.png) |
| Which source ranges were included or left out? | [Context](context.png) · [Omissions](omissions.png) |
| Which values and workspace files could each Agent see? | [Agent inputs](inputs.png) |
| Which invocations ran under one authored step? | [Graph and sweeps](sweeps.png) · [item 4 recorded value](recorded.png) |
| What did the critic group? What did the code accept? | [Critic](critic.png) · [Consensus](consensus.png) |
| Which output became the report? | [Producer](render.png) · [Finding and feedback](report.png) |
| Which authored requirement failed after the execution completed? | [Judgment and citations](judgment.png) |
| What did GitHub receive? | [Illustrative delivery](delivery.png) |
| Can I inspect recorded work without definition access? | [Fallback](fallback.png) · [Dark graph](dark.png) |

## Evidence and fidelity

This is a source-based reconstruction. No running development session was
queried. The [startup task](../../../../../../mise.toml#L1489) uses a local
GitHub App by default. The [checkout script](../../../../../../scripts/dev/example-app.sh#L134)
compares the first parent to HEAD. The [mock](../../../../../../crates/wyrd/wyrd-testing/src/bin/dev_github.rs#L39)
serves PR #1, and the [registration script](../../../../../../scripts/dev/review_repository.py#L66)
declares one Repository binding, requests a fresh review and prints links
to the set and each execution's report. Real GitHub mode does not force PR #1.

The example checkout was bohmian-ai/wyrd-example-py at
`c2af97c45f05c143244085f7b197b2285500d435`. Its first parent was
`a0763ff0f24571a9adfea277e86988ecd225ea41`. The [offline fixture](fixture.js)
contains those four changed files, their patches and the three authoring
files from that checkout. The examples show what the developer wrote on disk.
The registered definition uses resolved references. A production UI cannot
infer local file paths from registered Cards or fetch Agent YAML without access.

The [scripted sweep](../../../../../../tests/fixtures/mockserver/expectations.json#L109)
and [critic](../../../../../../tests/fixtures/mockserver/expectations.json#L254)
are fixed development data. The critic accepts a group supported by items
0–7. The authored consolidation code requires eight settled outputs, accounts
for each candidate once and accepts a critic-approved group with support
from at least three distinct sweeps. The report step emits the ordinary
code_review envelope. Incomplete coverage yields inconclusive. Otherwise a
critical or high finding fails the requirement. All steps can complete and
the requirement can still fail. This is the expected scripted path.

The scripted anchor names the parent commit and review/code-review.yaml.
That file is unchanged between these pins, outside the four-file diff.
A selected context span could still support a source excerpt. Only the
server's retained placement determines that. There is no head-side hunk for
this location. The proposed change to four sweeps would violate the example's
eight-output guard. This is an illustration of an unapplied suggestion.

Set, execution and policy identifiers, attempts, context selection, coverage,
budget, omissions, publication availability and delivery state are illustrative.
The source passages are real. Selection and token counts are examples.
The [extraction type](../../../../../../crates/wyrd/wyrd-server/src/components/github/extraction/output.rs#L24)
separates the full PR from the active comparison. For later incremental reviews,
show the previous execution and head, the active comparison base, and the full
PR range. For fallback show the recorded reason. Never infer an empty change
or a clean verdict from incomplete source. The study depicts the first review.

## Generalization and tradeoffs

Use the existing [execution inspector](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/components/VerificationExecution.tsx#L491)
for a selected review member. Keep the multiple-member example
for independent Verifiers. Repeated work stays on its authored node.
The graph depicts declared dependencies, with a recorded status overlay.
Solid links show prerequisites. Dashed links expose additional data reads.
The stage-specific prose, sweep-support links and consensus summaries illustrate
this authored example. They require no built-in stages or inferred semantics
for arbitrary outputs. Prefer the recorded-value inspector for custom steps.
Never infer a report by scanning JSON or matching a step name. Use server
selection and source placement. Present extraction only when its retained
value is available. Separate captured returns from published artifacts.

Keep the [review reader contract](../../../../../inactive/verification-workflow-ui/spec.md#L551)
and [execution budgets](../../backend-reads.md#L197). Fetch the selected report
and feedback progressively. A review set must not fetch every member's details.
Preserve the user's set, execution, result, producer, item, attempt and finding.
The example uses short hash links and static styling. It demonstrates the layout,
not authentication, persistence, full graph layout, grammar rendering or all
loading, conflict and failure states. It authorizes no new endpoint, in-browser
authoring, provider edits, graph inference or review policy.

## Comparable products

| Source | Observed convention | Application |
| --- | --- | --- |
| [GitHub Actions](https://docs.github.com/en/actions/how-tos/monitor-workflows/use-the-visualization-graph) | Select a job in the run graph to investigate it. | Node selection changes the inspector. |
| [GitLab CI](https://docs.gitlab.com/ci/jobs/#group-similar-jobs-together-in-pipeline-views) | Group similar jobs in the pipeline graph. | Keep the eight sweep items within one authored node. |
| [Langfuse](https://langfuse.com/docs/observability/features/agent-graphs) | Agent graphs expose multi-step execution structure inferred from observations. | Reuse the visual navigation. Wyrd already has declared dependencies. |
| [CodeRabbit](https://docs.coderabbit.ai/knowledge-base) | Context can extend beyond changed lines. | Distinguish changes, selected evidence and what the Agents actually received. |
| [SonarQube](https://docs.sonarsource.com/sonarqube-server/user-guide/about-new-code) | Clearly scope the change being judged. | Name the pinned comparison range and keep coverage separate from verdict. |

[Markup](index.html) · [Interaction](workflow.js) · [Styles](workflow.css)

## Review outcome decision

[GitHub distinguishes status from conclusion](https://docs.github.com/en/pull-requests/reference/status-checks).
[SonarQube evaluates explicit conditions](https://docs.sonarsource.com/sonarqube-server/quality-standards-administration/managing-quality-gates/introduction-to-quality-gates).
In this study, the page header belongs to the selected execution. Use the
recorded verdict for the review policy and the selected report for finding
counts. Lead with completion, count and severity. Keep the verdict beside its requirement.
The documentation should start with an advisory coverage check and include
a severity-based enforcement example like this dev fixture. Both use ordinary
authored requirements. [CodeRabbit](https://docs.coderabbit.ai/reference/configuration)
also separates advisory findings from configured blocking thresholds. If execution errors before
judgment, show that error and leave the verdict absent. A report is optional.
A PR with several members keeps each member’s own outcome.

The [offline token preparation](highlight.mjs) reuses the existing UI
highlighter. Its token ranges are scoped to this fixture. Production rendering
uses the shared highlighter with full source context and plain-text fallback.
