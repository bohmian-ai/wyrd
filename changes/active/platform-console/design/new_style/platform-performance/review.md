# Platform Performance overview · approved

[Replicas first](a.png) · [Dark](dark.png) · [Selected replica](replica.png) · [Interactive overview](index.html)

Which replica is busiest, and did memory return to baseline after demand eased? The table identifies wyrd-02. The four aligned charts show that active runs and request rates fell after 14:10 UTC while that replica’s managed memory stayed elevated. The timing alone cannot establish a cause.

## Existing Wyrd behavior

Keep the [route](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/platform-performance.tsx) and [registered overview panels](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/lib/performance.ts) as the behavioral reference. The deployment status read precedes one metrics batch. Replica selection scopes the charts and preserves the fleet rows. No per-row requests or trace search on Overview. Keep visible refresh, UTC timestamps, missing samples as gaps and independent panel failures.

The [platform telemetry boundary](../../../../../../architecture/wyrd-security-posture.md#platform-telemetry) requires platform_telemetry:read. Only aggregate measurements with approved labels appear here. Gateway call rates do not expose captures, identities, customer traces, prompts or payloads.

## Comparison evidence

- [GitLab](https://docs.gitlab.com/administration/monitoring/performance/grafana_configuration/) links the instance metrics dashboard from Admin → Monitoring.
- [OpenObserve](https://openobserve.ai/blog/monitoring-openobserve-internal-metrics-prometheus-opentelemetry/) puts node health in Management → Nodes under the system organization.
- [Grafana](https://grafana.com/docs/grafana/latest/visualizations/simplified-exploration/traces/investigate/) starts investigation from a metric and provides breakdowns for a spike.
- [Sentry](https://docs.sentry.io/api/dashboards/edit-an-organizations-custom-dashboard/) supports table and time-series widgets grouped by dimensions.

The exact ordering is a Wyrd design recommendation. The mock uses a static six-hour fixture. Choose a replica or switch themes. Time controls and freshness are illustrative. No backend calls.

## Subsystems · A approved

Keep aligned trends first and a full-width breakdown below them. Preserve the selected time range and replica across tabs. Duration panels show p95 per replica at fleet scope, then p50 and p95 for one replica. Sources are registered deployment metrics. The examples show the same illustrative six hours.

| Subsystem | Measurements | Breakdown |
| --- | --- | --- |
| [Memory](memory.png) | Managed and resident memory, pressure and CPU | Current and peak sizes by pool |
| [Verification](verification.png) | Active and queued runs, duration and attempts | Unsuccessful execution outcomes, separate from verification verdicts |
| [Bifrost](bifrost.png) | Gate requests and duration, publication latency and maintenance | Refusals and failures by reason |
| [Gateway](gateway.png) | Call outcomes and duration | Failure class and credential resolution counts only |

The [metric registry](../../../../../../crates/wyrd/wyrd-server/src/components/platform/telemetry/metrics.rs) owns available series and aggregation.

## Operational traces · A approved

Show [up to five samples](samples.png) below the breakdown. Rank by the duration of the first retained server span. Memory covers all subsystems. Verification, Bifrost and Gateway filter by subsystem. The replica selector scopes charts only. Preserve the page and scroll position on return. The first Bifrost row opens the interactive example.

Use the [shared waterfall](trace.png), [Tree](trace-tree.png) and [Graph](trace-graph.png) with 26 px span rows, search, selection and a resizable inspector [beside or below](trace-below.png). Preserve missing parents as independent branches and indicate partial results. Only display registered server operations and permitted timing, replica, status and correlation fields. Never join to workspace evidence, SQL, payloads, identities, exception text or Gateway captures. Require platform telemetry permission on both reads.

[OpenObserve](https://openobserve.ai/docs/user-guide/data-exploration/traces/traces/), [Grafana](https://grafana.com/docs/learning-paths/drilldown-traces/view-trace-details/), [Sentry](https://sentry.io/changelog/trace-waterfall-view-improvements/) and [GitLab](https://docs.gitlab.com/operations/observability/observability/) informed the list-to-detail interaction. Wyrd owns the stricter data boundary.
