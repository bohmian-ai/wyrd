---
id: TASK-006
kind: implementation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 16
requirements: [REQ-017]
depends_on: [TASK-004, TASK-005]
---

# Render the approved Experiment workspace using real APIs

A scientist opens the Experiment Card, compares recorded trials and inspects the
selected Run's metrics, parameters, Artifacts, plots, hardware and lineage using
the approved screens and real recording/inspection results.

Contract baseline: [approved Experiment revision 16](../spec.md), REQ-017.
Revisions 12–15 change the shared cast contract, not these approved UI outcomes;
consume the completed recording/inspection behavior without replaying that work.

Execution prerequisite: the maintainer-required branch integration and
[tool-discovery TASK-009](../../tool-discovery/tasks/TASK-009-compact-mcp-discovery.md)
precede this task. TASK-009 has its own approved revision-2 contract and
execution prerequisites; it is not Experiment TASK-008. TASK-004/005 remain the actual data/reader inputs below.
Keep the existing UI boundary: SDK/HTTP/BFF operations serve this browser
journey; no CLI/MCP/SDK domain mirror is added solely for UI parity.

## Flow and owners

Use [approved UI behavior](../spec.md#review-results-in-the-ui),
[preview mechanics](../design/artifact-preview-mechanics.md) and the actual
[Svelte mock](../design/mock/README.md). Apply wyrd-ui and local UI guidance during
implementation. Extend existing Experiment Card workspace/view loaders/executors,
shared wyrd-ai-ui components and server-owned preview/reader endpoints; the mock is
presentation reference, not a second UI application to ship.

TASK-004 supplies real SDK-published Runs, metrics, parameters, exact Card outputs
and hardware/limitations using TASK-003A's revised core under approved spec
revision 16. Native table outputs are discovered on Run
metadata and queried through Oracle by exact Run/version, not Artifact JSON paths.
Use explicit optional date/filter/sort inputs and existing Observe/Verify URL/range
patterns; the API adds no hidden time bound. No new UI range preset is mandated.
Hardware charts query bifrost.experiments.hardware through the existing
Bifrost query API/UI server executor: exact Experiment/Run, typed bound optional
observation/name/producer/scope/resource/unit filters and required-column projection.
Use bounded ascending observed_at/run_sequence/record_ordinal pages, continuing
after the last tuple; preserve producer/resource series and loaded ranges/gaps.
get_run supplies enabled/limitation metadata, not sample arrays. No hardware-only
endpoint or UI-owned store is added. TASK-005 supplies bounded reader/resource
behavior and original provenance; its artifacts tools are Agent-only, not public
MCP/HTTP/SDK endpoints. Reuse the underlying reader/resource owners through
authenticated host/BFF/server executors for this UI journey. Do not expose an
Agent workspace or route browser work through wyrd.tool merely to reuse a reader.
Consume actual reader outputs through existing UI/BFF/client patterns rather
than fixture-only data or browser-owned tracking logic. Reuse existing chart and
syntax-coloring components; plot recorded points with no invented smoothing/noise.
Preview presentation may differ from Agent content (isolated HTML/browser playback),
while sharing appropriate source/reader/resource owners.

Outputs are the approved navigable screens backed by real APIs, live incremental
read refresh and bounded previews. Preserve source identity and authorization;
unsupported/over-limit previews expose their limitation and original-download
option. Fixture contents/private mock mechanics add no requirements.

Use the integrated authenticated host/BFF loaders and server executors for tracking,
Oracle queries and Artifact previews/downloads. Keep resource permission and
tenant checks in their existing server owners, including denied-content paths;
do not introduce browser-held integration secrets or a parallel permission path.
The UI consumes current grants and existing tracking access semantics; it does
not add per-Experiment authorization.

## Acceptance scenarios and implementation evidence

Add actual assertion locations, exact focused commands/results and limitations
to these entries. Record observed pre-fix failures when available; no separate
RED/GREEN cycle or forced scenario order is required. Reuse unchanged predecessor
proof and run one focused affected verification set without overlapping lanes.

1. **Select a real recorded Run** (REQ-017). Record two different trials through
   TASK-004's public SDK, then load the Experiment Card in the actual host. Its
   overview/list and selected Run show those server identities and values. Pointer
   anywhere on a row or Enter/Space selects it; comparison checkbox/link actions
   retain their independent behavior; assertions distinguish real recorded values
   from fixture/authored-summary fallbacks. Tier 1 real SDK → server → UI/browser journey, with focused
   component interaction tests; compare against the approved mock visually.
2. **Read and compare the selected trial** (REQ-017). For those same Runs, navigate
   metrics, parameters, plots, hardware and lineage. Recorded Run/name history and
   available hardware/limitations match API readback; active step updates become
   visible before end through the existing refresh pattern. Compare selected trials
   with Model/Data shown as Run associations. Native output rows are queried from
   the returned Bifrost table for the selected Run/version; actual Artifact files
   still use TASK-005 readers. Hover/focus metric/hardware points shows the
   existing chart tooltip pattern; straight recorded series contain no synthetic
   noise. Hardware chart requests exercise the shared Bifrost executor with bounds,
   filters and continuation; loaded pages are not presented as complete lifetime
   curves and their bounds never change recording completeness. Tier 1 host integration plus component keyboard/chart tests.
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
new real-server journeys and record its exact new selectors after the tests exist. Backend
reader behavior remains TASK-005 proof, but this task must demonstrate the UI uses
its actual outputs. Run codegen:check if view contracts/generated examples change;
SDK/backend checks only when those owners change. No restart of the stopped mock
is required for planning, and no unrelated UI redesign is authorized.
