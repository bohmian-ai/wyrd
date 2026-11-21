---
id: TASK-006
kind: implementation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 6
requirements: [REQ-017]
depends_on: [TASK-004, TASK-005]
---

# Render the approved Experiment workspace using real APIs

A scientist opens the Experiment Card, compares recorded trials and inspects the
selected Run's metrics, parameters, Artifacts, plots, hardware and lineage using
the approved screens and real recording/inspection results.

## Flow and owners

Use [approved UI behavior](../spec.md#review-results-in-the-ui),
[preview mechanics](../design/artifact-preview-mechanics.md) and the actual
[Svelte mock](../design/mock/README.md). Apply wyrd-ui and local UI guidance during
implementation. Extend existing Experiment Card workspace/view loaders/executors,
shared wyrd-ai-ui components and server-owned preview/reader endpoints; the mock is
presentation reference, not a second UI application to ship.

TASK-004 supplies real SDK-published Runs, metrics, parameters, exact Card outputs
and hardware/limitations. TASK-005 supplies real bounded file/selection APIs and
provenance. Consume their outputs through existing UI/BFF/client patterns rather
than fixture-only data or browser-owned tracking logic. Reuse existing chart and
syntax-coloring components; plot recorded points with no invented smoothing/noise.
Preview presentation may differ from Agent content (isolated HTML/browser playback),
while sharing appropriate source/reader/resource owners.

Outputs are the approved navigable screens backed by real APIs, live incremental
read refresh and bounded previews. Preserve source identity and authorization;
unsupported/over-limit previews expose their limitation and original-download
option. Fixture contents/private mock mechanics add no requirements.

## Acceptance scenarios, in implementation order

Append actual assertion locations, exact commands, RED/GREEN and limitations.

1. **Select a real recorded Run** (REQ-017). Record two different trials through
   TASK-004's public SDK, then load the Experiment Card in the actual host. Its
   overview/list and selected Run show those server identities and values. Pointer
   anywhere on a row or Enter/Space selects it; comparison checkbox/link actions
   retain their independent behavior. Current fixture/authored-summary dependence
   should fail first. Tier 1 real SDK → server → UI/browser journey, with focused
   component interaction tests; compare against the approved mock visually.
2. **Read and compare the selected trial** (REQ-017). For those same Runs, navigate
   metrics, parameters, plots, hardware and lineage. Recorded history/context and
   available hardware/limitations match API readback; active step updates become
   visible before end through the existing refresh pattern. Compare selected trials
   without mixing Model/Data contexts. Hover/focus metric/hardware points shows the
   existing chart tooltip pattern; straight recorded series contain no synthetic
   noise. Tier 1 host integration plus component keyboard/chart tests.
3. **Navigate real Artifact files** (REQ-017). Use TASK-004's uploaded directory
   and TASK-005's inventory/content path, select a file on the left and inspect it
   on the right. Image/JPEG, TIFF/GIF selection, PDF, CSV/table, bounded text and JSON
   use their real reader responses; JSON follows existing syntax coloring. Downloads
   select the actual original. Test standard empty/unsupported/over-limit results
   and denied content without fixture success fallbacks. Tier 1 browser/API journey
   plus focused viewer components, using real published identities.
4. **Render HTML and media safely** (REQ-017; security authority). Click an HTML
   Artifact: its viewer renders in an isolated restrictive sandbox with Source
   toggle, not authenticated host DOM; scripts/network/host-session access cannot
   escape. Browser-supported media uses controlled lazy playback without autoplay.
   Tier 2 browser isolation tests plus a real Artifact host journey; no Agent browser
   tool is implied by this preview capability.
5. **Bound loading and selection races** (REQ-017). Open a large table, multipage
   PDF/TIFF and large image through TASK-005 derivatives/pages/range delivery where
   supported. Observe actual bounded server/network acquisition and memory rather
   than only short DOM output. Listing/opening one file does not eagerly acquire
   every original. Change selection before a delayed response completes: obsolete
   work is cancelled and stale data cannot replace the current selection. Tier 2
   controlled response/resource tests plus real large-file browser journey.

## Verification owners and runners

Use existing UI component/browser tests and real loader/executor integration, not
only the mock selfcheck. `mise run ui:check` owns package/host types and component
checks; use the repository's existing browser runner discovered under wyrd-ui for
new real-server journeys and record its exact new selectors before RED. Backend
reader behavior remains TASK-005 proof, but this task must demonstrate the UI uses
its actual outputs. Run codegen:check if view contracts/generated examples change;
SDK/backend checks only when those owners change. No restart of the stopped mock
is required for planning, and no unrelated UI redesign is authorized.
