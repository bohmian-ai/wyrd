# TASK-006–008: minimal delivery proposal

Status: finalized. The maintainer agreed to this replacement proposal. The maintainer
retains the Bifrost client update and table-schema decisions, and has supplied
the ingestion rules below. The task approach below is agreed.

## Retained decisions and boundaries

- Keep the agreed table schemas in [experiment-tables.md](experiment-tables.md).
  This approval covers schema changes, including the already agreed PostgreSQL
  schema cleanup; it does not authorize additional PostgreSQL coordination.
- Update the existing `wyrd_client::Bifrost` and its thin SDK projections only
  where required. It already provides acknowledged batch writes and queries.
  Reuse those capabilities; no separate Experiment transport or client.
- The only ingestion acknowledgement is the existing Scribe ACK. Preserve its
  current meaning and the accepted gap. No read-visibility barrier or polling
  wrapper is added to writes.
- Remember uploaded paths/references on the client-side Run and check before
  uploading again. Sequential resume may populate that state through existing
  reads. Reuse existing transport retries. This is best-effort duplicate
  avoidance, not a cross-client uniqueness guarantee.
- Reuse existing upload, ingestion, query, authorization and preview owners.
  No new Experiment-specific PostgreSQL logic, upload ledger, locks, receipt
  queries, Oracle coverage protocol or per-batch completion markers.
- Keep existing client drain/ACK ordering before Run close. Do not add a server
  completeness proof. General row update/delete is outside these tasks.

All earlier remediation decisions outside the retained client/schema scope are
withdrawn as approvals. Existing task outcomes are the starting scope below,
not a reason to revive withdrawn implementation proposals.

## Shared preparation

Apply the retained schema changes at their existing owners and update their
writers, readers, contracts and SDK projections together. Files/plots and native
table references are listed in `bifrost.experiments.artifacts`; native table data
stays in its Bifrost table. `run_cards` holds registered Card references.
Use the existing upload result for file references and existing Bifrost writes
for registration. Do not introduce a new Run-owned upload protocol or namespace.
Preserve current authorization checks. Removing Artifact Card creation is not
part of the retained schema approval and is not proposed as a prerequisite.

Keep the existing Bifrost client methods where they already suffice. Add only
missing client exposure needed by these consumers; do not build generic CRUD
or replace the existing server ingestion route merely for this change.

Proof: real SDK writes, Scribe ACK, then existing reads returning the agreed
schema and references. Reads may require ordinary refresh while data becomes
visible. Tests can wait within the existing harness deadline; this creates no
production consistency promise. Exercise client duplicate avoidance and drain
failure through the existing journey tests.

## TASK-006: Experiment UI

Deliver Runs, Metrics, Parameters, Artifacts, Plots, Hardware and Lineage using
the existing UI/BFF/query/preview owners and approved visual reference. Read the
agreed schemas: artifact listings from `experiments.artifacts`, native table
contents from their recorded table reference, and stored bytes through existing
storage readers. Adapt hardware filters/series to the retained schema.

Load the selected tab and bounded pages; reuse loaded Run identity and existing
pagination/refresh patterns. Keep current authorization and tenant isolation.
No new session architecture, coordination cache, SQL-count target or special
completeness status is proposed. Use the actual UI host available at execution;
TASK-005A owns merging thorrester/wyrd-ui-react and all agreed Experiment
remediation. TASK-006 uses that merged React host; it does not introduce another
framework or perform a separate merge.

Proof: record with the real SDK, then browse/compare Runs, page data and open the
selected file/plot/table. Include denied access and tenant isolation. Report
existing required checks; do not invent a performance project.

## TASK-007: Agent context

Implement context accounting and compaction once in the shared Skald Agent loop,
for both SDK and hosted verification. Retain the agreed defaults:
300000 tokens, compact at 90 percent, with explicit failure if a request cannot
fit. Count the actual prepared input, tools/media and reserved output.

Use provider-native compaction where supported; otherwise a bounded same-model
summary with tools disabled. Preserve task instructions, complete recent
exchanges and exact evidence references through existing session/journal
continuation. Charge existing execution allowances. Do not replay completed
side effects. Use delivered tool-discovery behavior rather than recreating it.
No model-capacity registry, new persistence table or separate hosted runtime.

Proof: small-budget deterministic tests inspect Run A, compact, recover and
reread A after Run B exists; verify actual outgoing content and no repeated
side effects. Cover supported provider accounting and explicit failure paths.

## TASK-008: connected smoke

Use the public Python SDK to record a Run, upload a plot and CSV/JSON file,
submit verification with `observe.submit`, wait, and inspect the result.
Discover outputs through existing tools and the agreed artifact table. Provider
capture must show actual image/table content and the selected Run identity.
A native table reference is not a downloadable CSV/JSON file.

Default execution uses the existing server/PostgreSQL/Bifrost/storage fixtures
and provider mock, with no provider credentials. Keep the task's separate live,
MLflow and provider/format checks explicitly selected; no automatic paid run.
Reuse TASK-007's small-budget continuation proof. UI completion is not required.

## Order and handoff

1. Specification and task alignment is complete under approved revision 23,
   including the retained schemas, ingestion rules and removal of role/context.
   Use that contract and the ready task packet for the work below.
2. TASK-005A merges thorrester/wyrd-ui-react, resolves conflicts, completes all
   agreed Experiment remediation and verifies the integrated host/data paths.
3. Deliver TASK-006 and TASK-007 independently; consume TASK-009's actual tool
   discovery where required. TASK-006 consumes TASK-005A's merged React host and
   finished remediation. Shared Skald work can start independently; connected
   hosted proof uses the integrated candidate.
4. Deliver TASK-008 after the recording/inspection inputs and TASK-007 are ready;
   it does not depend on TASK-006.

No additional ingestion policy decision is needed. The maintainer agreed to the
task choices recorded here. Private helper placement and focused test
fixtures remain implementation-owned. The tasks and canonical approved spec revision 23 have been aligned.
The canonical approved specification and ready task packet govern implementation.

## Preparation task

The maintainer explicitly requires
[TASK-005A](../tasks/TASK-005A-experiment-preparation.md) to merge
thorrester/wyrd-ui-react and complete all agreed Experiment remediation. The merge,
conflicts, affected UI and non-UI repairs and integrated verification belong
inside TASK-005A, rather than to the caller or TASK-006. Its scope includes the
approved schemas/layouts, PostgreSQL state deletion, existing Bifrost client and
all affected write/read/inspection/public projections, SDK parameter/upload
memory, removed fields and existing lifecycle/ACK semantics. The task's complete
remediation scope and scenarios define the required delivery without reviving
rejected mechanisms.

TASK-006 builds the Experiment screens in the resulting React host, using the
Svelte mock as presentation reference only. TASK-007 keeps shared context work;
TASK-008 consumes the integrated remediated paths and continuation proof without
waiting for TASK-006. No second preparation task or additional framework project.

The maintainer approved [canonical revision 23](../spec.md), including removal
of role/context from Run reads, filters and Card helper options. Keep the Card
helpers and run_cards schema without extra fields or association storage. The
architecture and TASK-005A/TASK-006–008 references are aligned. Their ordinary
delivery dependencies remain; no additional policy choice is open.

The maintainer adopted the SDK parameter approach: shared Rust Run memory
stores typed values; identical repeats succeed without enqueueing; changed
values fail locally before enqueueing. Plural rejection/failed admission leaves
cache and queue unchanged. Resume seeds from existing reads, retaining the
accepted visibility gap. PostgreSQL state and server conflict enforcement stay
deleted. There is no global cross-client guarantee or allow-change override.
Existing read shapes and artifact record_ordinal ordering remain. Approved
revision 23 and TASK-005A record this agreement; exploratory latest/all-values
parameter read proposals are not adopted.

## Source evidence

Source inspection only; no runtime verification was performed for this proposal.

- [Bifrost client](../../../../crates/shared/wyrd-client/src/bifrost/): existing
  acknowledged writes and queries.
- [Experiment client](../../../../crates/shared/wyrd-client/src/experiments/mod.rs):
  recording retry state and drain-before-end behavior.
- [File publication](../../../../crates/shared/wyrd-client/src/experiments/publish.rs):
  existing Artifact publication path; do not invent another upload flow.
- [TASK-006](../tasks/TASK-006-experiment-ui.md),
  [TASK-007](../tasks/TASK-007-agent-context-compaction.md), and
  [TASK-008](../tasks/TASK-008-experiment-review-smoke.md): existing outcomes,
  consumer paths and verification scope. Their current handoffs assign the named React merge and complete agreed
  Experiment remediation to TASK-005A.
