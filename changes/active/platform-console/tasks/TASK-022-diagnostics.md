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
| 1 · Refusal | `a refused telemetry status reads nothing further until access returns`: the grant is withdrawn in PostgreSQL, so the 403 is the server's own. On an open page the next refresh is refused, metrics and traces leave together and polling ends |
| 1 · Server cost | `platform_telemetry::fleet_metrics_are_safe_and_reauthorized_on_every_read` finds no SQL under any of the four handlers, one Bifrost query under a trace search or trace read, and none under status or metrics. `tenant_work_reads_back_as_a_safe_platform_trace` counts one for a selected trace that exists. The four concurrent backend calls are pinned by the existing `wyrd-server-platform` metrics tests |
| 2 · Replica and Back | The configured case sees one metrics request each way, with the fleet rows and the five slowest traces unchanged |
| 2 · Refresh | `a visible page refreshes metrics alone, never twice at once and never while hidden` |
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
