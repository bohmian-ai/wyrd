# Service Card overview

[Open the interactive study](index.html) · [Narrow](narrow.png)

**Approved C · Hybrid.** An engineer opening `support-desk@3.2.0` can see what the Service contains, select Agents, then compare two uses of the same Agent version. Each alias keeps its own bindings.

## Try the binding scopes

1. Select Agents. Both `returns` and `returns_es` reference `Agent/returns-agent@2.4.0`.
2. Open six bindings on returns. Switch the scope to `returns_es` to see its two. These are the bindings declared against each alias in this Service version. Opening the Agent itself shows its own declaration.
3. Select Service bindings to see the three that apply to the Service. All bindings brings together 3 Service and 17 component bindings. The total counts attachments, including repeated references to the same Verifier.
4. Choose Small example to see the layout with just two aliases. Open YAML to inspect that example.

## Design boundaries

The graph groups declared components by kind. Connecting lines mean membership. No calls, health, inferred dependencies or verdicts appear here. The [Service contract](../../../../../../architecture/wyrd-design.md#service), [Service spec](../../../../../../crates/wyrd-spec/src/card/service.rs) and [composition model](../../../../../../crates/wyrd-spec/src/graph/composition.rs) determine which facts can appear. The inventory and filters work from one declaration without fetching each referenced Card.

[Backstage](https://backstage.io/docs/getting-started/viewing-entity-relationships/) uses a filterable catalog graph for exploring relationships. [Datadog](https://docs.datadoghq.com/tracing/services/services_map/) derives its service map from observed traffic. Wyrd has a declaration here, so the first pattern fits. The compact grouping in C is a Wyrd design proposal.

These offline examples cover Overview. Only references with companion studies link out. Charts, live verification results and the handoff to Verify remain outside the mock. The [existing Service requirements](../../../../../inactive/wyrd-ui-refresh/spec.md#L140) keep the recorded Service name and resolved time range for that handoff.
