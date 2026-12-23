# Verifier Card · C selected

[Interactive study](index.html) · [Rebuild references](../references.md)

**Selected · C, Hybrid.** A reader should be able to explain one requirement
from its evidence to the final decision. Keep the graph compact and leave
every statement visible below it. Select a node to inspect the declaration.
On narrow screens, switch to [expandable sections](narrow.png).

C keeps the
statements in view at the cost of smaller nodes. Long graphs can scroll
horizontally. YAML

## What the four products contribute

These products offer precedents for individual interactions. Wyrd defines
the Verifier, its dependencies, requirement scopes and decision semantics.

| Product | Documented pattern | Application to Wyrd |
| --- | --- | --- |
| [Langfuse](https://langfuse.com/docs/evaluation/evaluation-methods/llm-as-a-judge) | Evaluator criteria and variable mappings | Show the literal requirement statement and the inputs its check uses. |
| [LangSmith](https://docs.langchain.com/langsmith/evaluation-types) | Distinguishes evaluator approaches, including code and LLM judges | Label check kind separately from the statement. An Agent can be a preparation action or a check. |
| [Braintrust](https://docs.braintrust.dev/best-practices/scorers) | Scorers describe criteria and can use code or prompts | Keep each criterion independently inspectable. Wyrd combines requirement outcomes using its own decision rule. |
| [MLflow](https://mlflow.org/docs/latest/genai/eval-monitor/quickstart/) | Drill from an evaluation result to rationale and trace | Retain that inspection path in Execution detail. The Card explains what would be judged. |

## Review journey

1. In Refund, expand `policy-format`. It belongs to `policy-text` and is
   judged before dependent steps start. Select `within-limit` to see the
   path `steps.compare.output.within_limit` and expected Boolean. This
   whole-Verifier requirement is judged after all preparation steps finish.
2. Switch to Pass rate. The same requirement set now needs 65% of applicable
   requirements to pass. Inconclusive outcomes stay in the denominator.
   Both decision rules exclude not-applicable outcomes. No applicable
   requirements yields an inconclusive verdict.
3. Open PR review and select consensus. Inspect the explicit
   dependency on `critic` and the output references to both `sweeps` and
   `critic`. Expand Python source. Eight sweeps are one declared repeated step.
4. Check Agent judge and Drift. These are check kinds on the same Card kind.
   The scheduled drift example declares no preparation step.

## Wyrd boundaries and fixtures

Follow the [Verifier architecture](../../../../../../architecture/wyrd-design.md#verifier),
[VerifierSpec](../../../../../../crates/wyrd-spec/src/card/verifier/mod.rs#L59)
and [reference](../../../../../../docs/src/content/docs/reference/verifier-card.md).
The graph shows data and ordering dependencies. Its placement conveys no
elapsed time, live progress, execution status or verdict. Selection uses plum.
Queue-only eligibility is server-derived. Subjects, triggering conditions and
failure reactions belong to bindings. Recorded evidence and outcomes belong
to [Execution detail](../executions/review.md).

The two fictional refund versions adapt the [PDF recipe](../../../../../../docs/src/content/docs/build-and-verify/verify/verifier-recipes.mdx#L323)
with a step requirement and an approval assertion. The other illustrations
use [code review](../../../../../../examples/review-a-pull-request/verifier.yaml),
[refund letters](../../../../../../examples/support-desk-app/service/follows-policy.yaml)
and [scheduled latency](../../../../../../examples/scheduled-check/checkout/latency-budget.yaml).
Local Agent paths are shown as exact references using those examples’ Agent
declarations. Registration metadata is illustrative.

[HTML](index.html) · [CSS](verifier.css) · [Interactions](verifier.js) · [Offline fixtures](examples.js)

The diagrams are arranged for these examples. They demonstrate visual
behavior only. The study neither registers the fixtures nor evaluates
them. Controls switch examples. They are outside the production UI.
