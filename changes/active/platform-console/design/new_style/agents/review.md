# Agent Card · Inspecting a declaration

[Interactive study](index.html) · [Narrow](narrow.png)

Open `Agent/returns-agent@2.4.0`. Check which Prompt version it references, which tools the declaration selects and whether the Verifier has a trigger. Change to 2.3.0 to see an Agent with no declared tools or verification bindings.

**The maintainer selected C.** Keep the diagram compact, use A's structured values in the expanded sections and show the approved Prompt sequence first. A selected branch opens its matching section. Manually expand additional sections to compare details. On narrow displays the same targets wrap into a grid. For larger declarations, group sources and bindings by type and keep exact entries in the sections below.

Declaration YAML

## Evidence and scope

[Amazon Bedrock](https://docs.aws.amazon.com/bedrock/latest/userguide/agents-build-modify.html) organizes agent configuration around instructions and capabilities. [Langfuse Agent Graphs](https://langfuse.com/docs/observability/features/agent-graphs) derive execution structure from recorded observations. Here the lines show fields and references in an Agent declaration. They imply no execution order. Runtime investigation remains in Trace.

- The [Agent contract](../../../../../../architecture/wyrd-design.md#agent) owns the exact Prompt, declared route, tool selection, Run configuration and verification bindings. The configured route can be overridden at invocation. [Tool selection](../../../../../../crates/wyrd-spec/src/card/agent.rs#L513) grants no permissions. The example pins an Mcp version and narrows the catalog to two names.
- [VerificationBinding](../../../../../../crates/wyrd-spec/src/card/verifier/mod.rs#L1136) has no `runs_on` in this example. Explicit only describes activation. No verdict is implied.
- The [Agent overview contract](../../../../../inactive/wyrd-ui-refresh/design/closeout-001-sql/cards/agent.md) uses the exact Card, a page of referenced Prompts with definitions and an inbound relationship page. Diagram labels come from the declaration. No tool discovery, nested lookups, runtime metrics or verification aggregates are needed.
- This offline study uses sample records and the approved [Prompt presentation](../prompts/review.md). Files illustrates an empty state. The separate Prompt study has its own sample of referencing Agents. Only the Prompt destination and local section navigation are demonstrated. No production changes.

## Many attached Verifiers

[Interactive example](../binding-detail/index.html)

**Approved with C.** With zero bindings, omit the Verification node. For one binding, show the exact Verifier name and version. For multiple bindings, show one Verification node with the number of exact Verifier versions in the Agent’s own declaration. The [binding rules](../../../../../../architecture/wyrd-design.md#L2327) reject a duplicate exact Verifier version for one subject. Exclude bindings supplied separately by a Service component.

Select **24 Verifiers** and expand **refund-window**. Search by name or version and filter by activation. Use declaration order and sticky column headings. The [Carbon expandable table](https://www.carbondesignsystem.com/building-blocks/core/components/data-table/guidelines) supports this pattern. The mock uses explicit-only and referenced Trigger examples with zero or more failure Operators. Preserve inline declarations and identify verdict-change reactions separately where present. Show declared configuration only. The existing Agent read supplies the data for this view without fetching any individual Verifier, Trigger or Operator.
