# Prompt Card · Reading the template

[Interactive study](index.html) · [Narrow](narrow.png)

Open `Prompt/return-triage@2.3.0`. Find what the model should do when information is missing. Distinguish the example response from the final user template. Hover over or focus a variable name to locate it. In Versions, compare 2.2.0. The instruction and temperature change. The selected Card stays at 2.3.0.

**The maintainer selected C for portable Prompts and B for native bodies and YAML.** The portable and native views fit this example at 1440 × 900. C keeps the example response distinct from the parameterized message. Preserve B’s source treatment for the [native body](native.png) and YAML. Native bodies keep their protocol structure. The interactive study switches between two different exact versions to demonstrate the two forms.

## Product comparison

- [Comet Opik](https://www.comet.com/docs/opik/development/prompt-library/overview) distinguishes text and multi-message chat templates with variables. A takes its role-by-role reading pattern from chat templates.
- [MLflow](https://mlflow.org/docs/latest/genai/prompt-registry/create-and-edit-prompts/) documents immutable versioned templates in text and chat forms. The source-first layout is a Wyrd proposal.
- [Langfuse](https://langfuse.com/docs/prompt-management/features/prompt-version-control) lets the reader choose a version and inspect content and configuration changes. C combines explicit comparison with the role and variable treatment above.

## Wyrd boundaries

Use the approved [shared frame](../card-detail/review.md) with [Prompt-specific rules](../../../../../inactive/wyrd-ui-refresh/design/closeout-001-sql/cards/prompt.md). The [Prompt contract](../../../../../../architecture/wyrd-design.md#prompt) owns authored messages, native format, settings and derived status. Variables come from status, text first and media second when supplied. Color and hover are supplementary. Used by lists exact Agent references. Other relationships exclude those Agents.

The [current comparison owner](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/cards.ts#L385) compares authored fields and derived variable lists after an explicit choice. The example keeps variables unchanged. Overview has no predecessor lookup, playground, deployment labels, usage charts or telemetry reads.

These are offline design fixtures with a fictional Prompt family, text variables, an empty Files state and a short Agent destination. The source display is formatted from sample values. No production code, server operations or actual model calls are involved.
