---
id: TASK-022
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [ADM-3, AC-5, READ-3, AC-I]
depends_on: [TASK-021]
---

# Inspect fleet health without workspace evidence

Use 021’s platform session with the existing platform telemetry router and operational trace owner. Keep workspace Observe reads out of this flow.

**[Focused proof](README.md#focused-checks)** — Focus `server/platform_telemetry` and restore the platform performance Chromium cases through the existing Identity launcher. Inspect raw bodies with seeded workspace sentinels before projection.

## Acceptance

1. **ADM-3, READ-3** — Open configured and unconfigured deployments. Check status first. Refusal suppresses dependent reads. Overlap configured metrics and permitted trace search within the panel and call ceilings.

2. **ADM-3, AC-I** — Select a replica and return with Back. Only metrics change. Preserve fleet rows and the five slowest samples. Change range separately. Hidden and overlapping refreshes add no polls.

3. **ADM-3** — Open an exact operational trace. Reject customer text, payloads, identifiers from customer traces and credentials in the response and view.

## Evidence

Results are for the commit that adds this section. The commands and their
outcomes are reported with it. Browser cases are in
`tests/platform.integration.test.ts`, run by `mise run test:identity:ui`
against two real servers of one deployment: one without telemetry, and one that
keeps its own traces and reads metrics from a loopback Prometheus stand-in.

| Criterion | Proof |
| --- | --- |
| 1 · Status first, two waves, three requests | `configured telemetry: a replica change and Back reload metrics alone; a range change reloads the view` holds the status answer and sees nothing else sent, then holds metrics and trace search to see both in flight. Overview sends no trace search. `performance.test.ts` pins every view to one batch of at most 16 distinct reads |
| 1 · Unconfigured | `unconfigured telemetry: the page says so and reads nothing more`: one status read, then none across three refresh intervals, a replica in the address and Back |
| 1 · Refusal | `a refused telemetry status reads nothing further until access returns`: the grant is withdrawn in PostgreSQL, so the 403 is the server's own. On an open page the next refresh is refused, metrics and traces leave together and polling ends. Back to a trace read earlier asks the server again and is refused. A refused trace search cancels the metrics still in flight |
| 1 · Server cost | `platform_telemetry::fleet_metrics_are_safe_and_reauthorized_on_every_read` finds no SQL under any of the four handlers, one Bifrost query under a trace search or trace read, and none under status or metrics. `tenant_work_reads_back_as_a_safe_platform_trace` counts one for a selected trace that exists. The four concurrent backend calls are pinned by the existing `wyrd-server-platform` metrics tests |
| 2 · Replica and Back | The configured case sees one metrics request each way, with the fleet rows and the five slowest traces unchanged. In Memory, Verification, Bifrost and Gateway it reads a chart's drawn values and the breakdown table before the selection, after it and after Back |
| 2 · Refresh | `a visible page refreshes metrics alone, never twice at once and never while hidden`. Returning to the tab, after a long or a short absence, sends nothing before the next scheduled refresh |
| 3 · Exact trace, no customer data | `an operational trace opens and returns with no customer data in any answer or view`: six customer queries and an exported customer span are stored first. No raw telemetry answer or rendered view holds the prompt text, service name, trace or span id, token or API key, no workspace route is called, and the customer's trace id answers 404. The Rust journey checks the same on raw HTTP bodies |
| VIS-1 | `platform pages fit the approved studies in both themes and at every width`, with captures at 1440, 1280 and 390 pixels compared by eye with `platform-performance` |

With the status gate removed and background polling turned on, the configured,
unconfigured, refused and refresh cases were each seen to fail.

Decisions a reviewer should know:

- The trace view is the workspace one. `TraceWorkbench.tsx` holds the hierarchy,
  waterfall, tree, graph and minimap that were in `TracePage.tsx`, and both
  pages give it their own reads and inspector.
- The telemetry `MetricPoint` is published as `PanelPoint` in JSON Schema,
  because the experiment contract already owns `MetricPoint` and registering
  both renamed the SDK type.
- The hidden case attaches to full Chromium without Playwright's defaults, which
  otherwise keep every page visible. Another tab in front then hides the page,
  and the browser itself sends the event.
- A caller that sends its own sampled `traceparent` shares that trace id with
  the server's spans, as the Trace context section of
  `architecture/wyrd-design.md` specifies. The operational trace then shows that
  id and a missing parent, never the caller's spans.

### Review closure

The independent review of `38830347937e4d244c81aca62dec74bbda63832c` returned
`FIX_REQUIRED`. The fixes are in `e63c18a0afd9fe777434f49329c5f25a296de343`.

| Finding | Fix | Proof |
| --- | --- | --- |
| F-022-01 · Withdrawal leaves reusable telemetry | `createSessionQueryClient` takes `sharedPermissions`. A `403` on one read under such a prefix cancels every other read under it and drops its answer. The platform session names its telemetry keys. Without a status, polling stops. Retry starts again from the status | `a refused telemetry status reads nothing further until access returns`: real grant withdrawal, then Back to a trace already read, then a refused trace search with metrics in flight |
| F-022-02 · Wrong representative span | Slowest first takes each trace's first entry span retained in the window, then filters and ranks by that span's duration, still in one Bifrost statement. Newest first is unchanged | `tenant_work_reads_back_as_a_safe_platform_trace`: a trace with a quick first entry and the longest later one ranks below a trace of middling length, and a duration filter that only the later entry passes leaves it out |
| F-022-03 · Replica changes breakdowns | Breakdown panels are read over every replica. Only charts take the selected one. Every section stays within one batch of 16 | The configured case compares drawn chart values and table text before selection, after it and after Back. `performance.test.ts` pins which panels are scoped |
| F-022-04 · Focus reads metrics | The metrics read no longer overrides the session's disabled focus refetch | The refresh case hides and restores a real tab: no request until the next scheduled refresh, then one |

Each browser case was seen to fail with its own fix removed, and the server
case with the former ranking.

- The approved `bifrost-replica` study shows breakdown counts that change with
  the replica. READ-3 scopes charts alone, so the page follows READ-3 and labels
  its breakdowns `All replicas` while a replica is selected.
- Metrics keep `staleTime: 0`, so a replica change and Back each read one batch,
  as criterion 2 requires.
