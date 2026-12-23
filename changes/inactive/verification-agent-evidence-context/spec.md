---
id: SPEC-verification-agent-evidence-context
revision: 23
status: approved
---

# Experiment tracking, Artifact inspection and bounded Agent context

A scientist can record comparable trials in Wyrd, publish their plots and tables,
and ask a verification Agent to review those results later. The Agent can find
results independently of the pull request, consume actual image pixels and table
cells, and cite the selected versions. Authors can select whole tool catalogs
instead of enumerating every tool, including external MCP servers. Long reviews
can compact their active conversation while retaining references to the original
material for rereading.

Revision 23 records the maintainer's explicit task correction on 2026-12-09:
TASK-005A must merge thorrester/wyrd-ui-react into this change and complete all
agreed Experiment remediation. The merge, conflict resolution and integrated
verification are work inside TASK-005A, not an input the caller must supply.
TASK-006 implements the Experiment screens in that merged React host. TASK-007
keeps its independent shared-context scope; TASK-008 consumes the merged/remediated
recording and inspection paths without waiting for TASK-006. The approved
product, schema, SDK parameter and Scribe ACK decisions are unchanged.
[Revision 22](spec-revisions/revision-22.md) preserves the prior handoff.

Revision 22 records the maintainer's explicit adoption of SDK-side parameter
immutability on 2026-12-09. The shared Rust Run handle remembers typed parameter
values, accepts identical repeats without another enqueue, and rejects changed
values locally before enqueueing. Resume seeds the cache from existing Bifrost
reads. This protects the supported active SDK handle; direct writes and the
accepted resume visibility gap are not a global immutability guarantee.
PostgreSQL state stays deleted. No server conflict enforcement, stronger read,
new acknowledgement, persistence or explicit mutation override is introduced.
[Revision 21](spec-revisions/revision-21.md) preserves the prior contract.

Revision 21 records the maintainer's explicit follow-up decisions on 2026-12-09.
The PostgreSQL state deletion remains settled. Remove the parameter-conflict
check and its preserved-immutability guarantee rather than retaining or replacing
its deleted state; parameter reads use the agreed first-recorded-value rule.
Retain record_ordinal on experiments.artifacts and existing sequence/ordinal
current-snapshot/history ordering. This revision is approved by those explicit
instructions. [Revision 20](spec-revisions/revision-20.md) preserves prior context.

Revision 20 is approved by the maintainer's explicit specification approval and
subsequent role/context decision on 2026-12-09. It retains the agreed schemas,
updates the existing Bifrost client only where needed, reuses existing upload/
write/read paths and existing Scribe ACK semantics with their accepted gaps.
Duplicate avoidance uses client Run state. Count-certified completeness, new
Experiment PostgreSQL logic and mandatory query-scale/SQL-budget work are removed.
Card logging helpers remain, with role/context options, read fields and filters
removed. TASK-005A prepares shared schemas/client consumers before TASK-006/008;
TASK-007 can start independently and TASK-008 does not depend on the UI.
The [approved revision 19](spec-revisions/revision-19.md) preserves prior evidence.
The [finalized minimal design](design/tasks-006-008-proposal.md) supplies the
agreed implementation flow. Earlier revision descriptions below are historical;
revision 20 supersedes their affected requirements and appendices.

Revision 9 integrates two lines of this contract that were revised independently
and each numbered their revisions 7 and 8: the TASK-002 line (external-tool
authorization, per-attempt MCP version resolution) and the TASK-003 line (tracking
read ownership, TASK-003A schemas and table outputs). The two lines change
disjoint requirements and both apply. Revision 9 adds no behavior and was approved
by the maintainer on 2026-11-23. Earlier task and review records keep the revision
number of the line they were written against.

Revision 10 records the maintainer-directed authorization-parent alignment on
2026-11-23, approved by the instruction to revise the remaining handoffs after
the merge. Its original current-grant wording is corrected by revision 16:
protected actions check accepted run authority through the owning
[security contract](../../../architecture/wyrd-security-posture.md#permission-check),
with grant revocation effective at the next accepted run. The fixed ceiling
never widens. This aligns REQ-010 with the integrated parent without adding a feature,
changing requirement IDs or introducing per-Experiment authorization. Remaining
tasks retain revision 10's assignments except for TASK-008's revision 11 addition
below; completed task/review records retain their historical revision references.

Revision 11 adds the maintainer-requested independent live MLflow/MCP smoke
scenario to REQ-021 on 2026-11-23. It records a real MLflow experiment, registers
an external MCP server in Wyrd through an Mcp Card, and has an Agent-backed
Verifier query and analyze the external experiment, metrics and plot. The
request explicitly approves this additional scenario; native offline/live
requirements and unrelated task assignments are unchanged.

Revision 12 records the maintainer-approved complete Arrow C++ cast semantic
port on 2026-11-24. The instruction to revise the remediation plan approves this
direction: extend the existing Arrow Rust dispatcher, translate and execute the
C++ cast cases, and verify the shared log_table integration. This replaces the
fractional-only remediation; unrelated requirements and historical evidence are
unchanged. See REQ-006 and the finalized schema-cast design.

Revision 13 records one maintainer-approved exception to the revision 12 port
on 2026-11-24: Arrow C++ `allow_invalid_utf8` lets a binary-to-string cast
produce string arrays that fail full validation, which a Rust string array
cannot soundly hold. Those conversions stay refused. See REQ-006.

Revision 14 records four further maintainer-approved exceptions on 2026-11-25,
found by the full cast audit after TASK-004-R9: non-nullable children holding
nulls, C++ undefined float-to-Decimal64 shifts, temporal values beyond the
representable day and zone range, and zone rules from the bundled time zone
database. Each is listed in REQ-006; nothing else changes.

Revision 15 records two further maintainer-approved exceptions on 2026-11-25,
found while closing TASK-004-R10: FixedSizeList values outside the selected
rows, and zoned timestamps far beyond the formattable years. Each is listed in
REQ-006; nothing else changes.

Revision 16 applies the maintainer's explicit instruction to reconcile REQ-010
with the narrower security authority and the completed TASK-005 ruling. Protected
actions use the accepted run authority through its deadline; grant revocation
takes effect at the next accepted run. Current external source revocation remains
an independent per-call check. No identity, permission, storage, source-selection,
tracking, UI, compaction or smoke outcome is added or removed. The prior
[approved revision 15](spec-revisions/revision-15.md) preserves historical task
and review context. This correction is approved by the maintainer's instruction
to apply it, not by a planning or implementation verdict.

Revision 17 records the maintainer's explicit agreement and instruction on
2026-11-26 to extend TASK-008 with an offline/live Artifact inspection smoke:
one test per supported format, four Agent checks, and correlated Bifrost tool,
span and gateway request/response payload evidence. The original native
Experiment and independent MLflow journeys retain their OpenAI-only live scope.
Other requirements and completed evidence are unchanged; the
[approved revision 16](spec-revisions/revision-16.md) preserves prior context.

Revision 18 records the maintainer's explicit agreement on 2026-11-26 to rename
`bifrost.experiments.associations.card_uid` to `associated_card_uid`. Bare
`card_uid` was the retired attribution column; every table now carries managed
`subject_card_uid` and `workload_card_uid`, so the associated Card keeps a name
that cannot read as the row's attribution. Only the column name and its Bloom
entry change; the
[approved revision 17](spec-revisions/revision-17.md) preserves prior context.

Revision 19 records the maintainer's explicit approval of the updated TASK-006–008
handoff and its stated specification alignment. REQ-017 carries the locked page
journey, cross-page data reuse, shared listing pagination and small/large-data
query verification. REQ-009 makes Bifrost the source of truth for storage-object
metadata used by shared Card file reads; PostgreSQL upload coordination is not
UI data or an object-read fallback. No separate UI completeness workflow,
source-count cutoff, numerical query/latency budget or new read API is introduced.
Context compaction and the existing smoke/provider scope remain unchanged.
The [approved revision 18](spec-revisions/revision-18.md) preserves prior context.

Revision 7 (TASK-002 line) records the external-tool authorization and recording decision and was
explicitly approved by the maintainer on 2026-11-21. Revision 6 was approved
for task decomposition on 2026-11-20. The owning authority is aligned with revision
7; affected TASK-002 scenarios must be updated before implementation resumes. The eight
tasks implement this single contract; they do not add requirements. The rejected
multi-writer admission-ledger proposal remains outside scope.

An Agent selecting `mlflow` may discover `get_run`, but catalog access alone must
not let it send arguments using the integration's credentials. The existing tool
permission and call record can identify only built-ins. This revision extends
those existing owners with an exact external identity, so a caller can be granted
one remote tool and a reader can identify which registered version was called.
Exact grants must be issued for each tool/version; existing broad `tool:invoke`
grants intentionally cover external tools as well.

Revision 7 (TASK-003 line) is approved by the maintainer's TASK-003 remediation instruction on
2026-11-21. It retains `wyrd.experiment_runs` for write coordination, assigns all
recorded-result reads and search to Bifrost, and adds terminal expected counts to
the existing Run history table. It supersedes only those portions of revision 6;
unaffected task assignments and requirements carry forward. This approval is a
contract revision, not evidence that the candidate implements it.

Revision 8 (TASK-003 line) records the maintainer-agreed TASK-003A replacement and subsequent
instruction to inherit identity Blooms on native outputs, clarify hardware reads,
and update the spec/architecture. It replaces the affected tracking schemas,
metric context, query inputs and log_table contract below. Unaffected obligations
and historical TASK-003 evidence remain intact. Revision 8 is approved by the
maintainer's explicit instruction on 2026-11-21 before TASK-003A implementation.

## Scope and approach

An **Experiment** is a named, versioned comparison group. A **tracking Run** is one
explicit trial within an exact Experiment version; it uses Wyrd's Run identity,
not another Card kind. An application Run submitting a review and the training Run
being reviewed remain distinct identities. The user chooses the Experiment;
changing parameters, models or datasets does not automatically create a group.

For example, two trials of `churn-training` publish different `plots/roc.png` and
`tables/predictions.json` snapshots. A later review discovers a relevant finished
trial, downloads one selected original into `/work`, opens the plot and table,
and reports facts from their contents. Its report preserves the producing trial
and commit separately from the pull request under review.

Reuse ordinary Cards for definitions and exact registered references, Artifact publication
for bytes, Bifrost for tracking history, existing verification workspaces for
inspection, and Skald for model/tool execution and compaction. The Rust server
owns durable behavior; `wyrd-client` owns shared client recording, batching,
transport and portable hardware sampling. Python/PyO3 and TypeScript/native
bindings project that client. There is no separate tracking service or UI-owned
workflow.

Included: native tracking in Rust/Python/TypeScript and machine-facing surfaces;
external MCP registration and Agent source selection; Artifact inspection;
the approved Experiment UI; context policy; and connected offline/live proof.
Excluded: a dedicated MLflow connector or automatic history import; raw HTTP API
operation mappings; spawning local stdio MCP processes;
automatic model/route context-limit discovery; arbitrary URL fetch, notebook
execution, pickle deserialization, OCR or Agent browser execution. Existing
Bifrost queries serve native log_table outputs and other registered analytical
tables; actual file snapshots remain Artifacts.

Design sources: [notes](design/notes.md), [public tracking interface](design/experiment-public-interface.md),
[storage](design/experiment-storage.md), [Artifact tools](design/agent-evidence-tools.md),
[final MCP/tool decisions](design/remaining-mechanics.md#external-mcp-use-the-standard),
[approved UI](design/artifact-preview-mechanics.md#locked-ui-approval), and
[approved journeys](design/observable-scenarios.md). Historical exploratory prose
in those documents does not add obligations to this specification.

## Recording terms

**Locally queued** means a client writer accepted a record into its bounded
process buffer. **Server-accepted** means the tracking server accepted its
operation. **Acknowledged** uses the existing Scribe ACK and its existing meaning;
the accepted gap to Scribe is not repaired by this change. **Visible** means an
ordinary read can retrieve the record. Local acceptance, server acceptance,
acknowledgement and analytical visibility are not interchangeable. Ending a Run
stops/drains existing recording before its terminal transition; terminal status
is lifecycle metadata, not proof of a complete analytical cut. No additional
acknowledgement, visibility barrier, count certification or polling wrapper is
introduced.

## Required behavior

### Record and compare trials

**REQ-001 — Explicit trial lifecycle.** `start_run(experiment, ...)` creates a fresh
Run; `resume_run(run_id, ...)` opens the same unfinished Run and preserves its
Experiment, parameters, source and outputs. A name selects the latest Active
Experiment version at start and may create a missing minimal Experiment through
ordinary declaration. An exact reference never retargets or creates another
version. The returned handle exposes its Run ID and resolved exact Experiment.
One active recording handle per Run is the supported usage model. Resume is
sequential, after the previous writer stops. Status is lifecycle metadata, not
an exclusive writer lease or proof that the process is alive. Distributed writers,
heartbeats and takeover coordination are outside scope. Handles do not share an
ambient active-Run stack. Explicit parent/child trials belong to the same exact
Experiment; the parent must be active at child creation,
and histories remain separate.

**REQ-002 — Completion and interruption.** States are `running`, `finished`,
`failed`, `killed`. Python context exit and TypeScript `withRun` stop sampling,
drain buffered records, and end finished on success or failed on application
failure. Preserve the original application error and expose cleanup failure;
a failed drain cannot report successful completion. Explicit start/end is also
available. Same-status repeated end is idempotent; a different terminal status
conflicts. Explicit cancellation ends `killed`. No `scheduled` status is added.
Terminal Runs refuse new writes and resume. Abrupt client loss may leave a
`running` status; that unfinished Run remains eligible for resume, without promising recovery of its lost
local buffer or reexecution of training code. Rust requires explicit awaited
completion; Drop does not block or create a runtime.

**REQ-003 — Typed records and dictionary convenience.** Provide immutable
`Parameter(name, value)` and `Metric(name, value, step=0, timestamp=None)` records.
A user metric series belongs to its exact Experiment/Run and metric name; it has
no Model/Data fields. Exact registered Model/Data references describe the Run separately
and do not establish a metric-to-dataset relationship. Singular Python logging
accepts a record or field dictionary; plural logging accepts sequences of either
or name/value mappings. Mapping inputs may share step/timestamp options; explicit
record sequences reject competing batch options. TypeScript accepts equivalent
typed objects and mappings; Rust uses typed records. Shared validation requires
finite metric values, nonnegative Int64 steps and timezone-aware timestamps.
Missing timestamps are captured when logging, not when delivery completes.
Parameters preserve the existing scalar/JSON value contract and signed-64-bit
integers without rounding; TypeScript uses bigint where necessary. Unknown record
fields and invalid values fail before enqueueing, including removed metric
Model/Data selectors.

**REQ-004 — SDK parameter integrity and ordinary retries.** The shared Rust
ExperimentRun handle remembers accepted typed parameter values by name. Rust,
Python and TypeScript use this one client implementation. For an open handle,
the first value validates and enqueues normally; an identical typed value
succeeds without another enqueue; a different value returns the existing
parameter-conflict error locally before enqueueing. Use existing typed value
equality, without stringification or a persisted hash map. Validate a plural
call against remembered values and itself before changing the cache or queue;
a refused call leaves both unchanged. Failed queue admission does not remember
an unqueued value. Logging on a closed/failed writer retains existing errors.

Sequential resume seeds the cache from the existing Run read/resume results
through ordinary Bifrost reads before accepting new logging calls. Logging does
not perform a network read per parameter. Reuse already returned parameter values
where available. Read errors remain explicit; do not seed from a failed query.
The accepted read-visibility gap remains: an earlier value not yet visible at
resume cannot be checked by this client. Direct HTTP/MCP/raw writes do not acquire
a new server-side cross-record conflict check, and no cross-client or globally
atomic immutability guarantee is made. Existing first-recorded parameter read
projection remains; this revision does not adopt the exploratory latest-value
or all-values read-shape proposals.

Delete the PostgreSQL state and old server parameter-conflict check without
replacement coordination or server hash storage. Ordinary field/type/size and
permission/lifecycle validation remain. No explicit allow-change override is
introduced. Values that evolve over steps can use the existing metric API.

Ordinary transport retries retain existing batch identities and do not duplicate
accepted observations or reference registrations. Changed content cannot reuse
the identity of an accepted batch. These are existing delivery/lifecycle rules,
not a new multi-writer guarantee, admission ledger or lease system.

**REQ-005 — Live recording with honest visibility.** `log_metric`, `log_metrics`,
`log_parameter`, and `log_parameters` validate and enqueue into a bounded writer.
Success means local acceptance, not durable/queryable data. Periodic delivery
makes advancing steps visible before end, including sparse single-metric updates
without another logging call to wake delivery. No public `flush` method or tool
is exposed. Queue saturation and asynchronous delivery failure are explicit, never
silent drops.
Reads use the existing Bifrost query path and visibility semantics. A successful
local log, model call or terminal lifecycle response does not certify analytical
visibility. Metric history preserves distinct repeated samples; latest summaries
use largest step, observation time and stable accepted ordering. User metric
series and simplified hardware series are identified by Run/name. Query failures
retain existing error reporting; no additional completeness projection is added.

**REQ-006 — Publish snapshots and link Cards.** Run handles provide `log_artifact`
(file, directory or exact Artifact reference), `log_plot`, `log_table`, `log_text`,
`log_json`, `log_data`, and `log_card`. Python alone additionally provides
`log_model`; Rust/TypeScript link an exact Model through `log_card`. Model/Data
helpers accept Cards or exact references, reusing existing declaration and
serialization rather than accepting arbitrary raw models. Registered Card references retain exact Card identity. Card helper options,
Run read fields and filters do not include role/context; the methods themselves
remain. No additional association store or columns replace those removed fields.

Artifact helpers publish ordinary snapshots with safe Run-relative logical paths.
Changed content at the same logical path keeps existing snapshot-publication behavior;
attaching an existing Artifact does not upload it again. Failed reference registration
after successful publication exposes the exact published reference for retry without
rollback deletion. Actual file reads can select current outputs or their history.
The shared Rust client Run remembers uploaded paths/references and checks before
repeating an unchanged upload. Sequential resume can restore that state through
existing reads. This is best-effort duplicate avoidance, without new server guards
or uniqueness guarantees across clients, crashes or incomplete read visibility.
Use existing upload/publication and resource authorization; no Run-owned upload
protocol, upload record extension or new storage namespace is introduced.
Portable plot inputs are PNG/JPEG bytes or files, with Python Matplotlib figure
adaptation when installed. Unsupported framework objects require explicit conversion.

`log_table(data, name=..., schema=None, layout=None)` appends queryable Bifrost rows.
Infer the initial Arrow schema or validate an explicit one, automatically register
one destination per Experiment name and logical output name, and reuse it across
Experiment versions and Runs. Table names contain neither version nor Run identity;
use existing stable collision-safe identifier derivation. Return the ordinary
resolved Bifrost table reference. No Data Card, destination override, publication
ID, per-call snapshot or publication metadata table is introduced.

Explicit-schema Arrow conversion in log_table uses the safe cast semantics of
Apache Arrow C++ 24.0.0, ported as the complete cast operation into the managed
Arrow Rust fork's existing dispatcher and kernels. The port includes the full
reference operation's type dispatch, conversion options and evaluation semantics,
not just fractional-to-integer checks. Existing Arrow Rust cast APIs and defaults
remain compatible for other consumers; only this log_table conversion opts into
the reference behavior in Wyrd. SDKs do not implement their own casts. Ported C++
cases and identical-input reference comparisons establish conformance; existing
SDK journeys establish delivery and completion behavior. This does not add SDK
arguments, Bifrost-supported storage types, or unrelated C++ compute operations.
One approved exception: a binary value that is not valid UTF-8 is refused
(`Invalid`) on conversion to Utf8, LargeUtf8 or Utf8View even when
`allow_invalid_utf8` is set, because Rust string arrays must hold valid UTF-8.
The reference comparison reports these cases as approved exceptions, not as
agreement; any other difference in those cases fails the comparison. log_table's
SAFE conversion never sets the flag, so its behavior is unaffected.
Four further approved exceptions, reported the same way:

- A result whose non-nullable child (list or list-view item, map value, struct
  field) would hold a null at a valid parent slot is refused (`Invalid`),
  because Rust arrays cannot soundly hold it; Arrow C++ converts.
- Float to Decimal64 where Arrow C++ shifts by 64 or more bits (undefined
  behavior, e.g. `0.0001` to Decimal64(18,0)) returns the correctly rounded
  value instead of the C++ result.
- A timestamp whose local day lies outside the int32 range, or whose instant
  lies outside the calendar range of the Rust date library (about ±262,143
  years), is refused (`Invalid`) on conversion to a date or time instead of
  returning the wrapped C++ value.
- Named time zones resolve through the time zone database bundled with the
  fork rather than the host's tzdata, so instants after the host database's
  coverage or rule changes may localize differently; `localtime` is refused.

Two further approved exceptions (revision 15), reported the same way:

- A FixedSizeList cast converts only the child values its rows select. A child
  value outside the selection (before a sliced array's offset, or past
  `length * size`) is not converted, so an invalid one there does not refuse
  the cast. Arrow C++ converts the whole child and refuses (`Invalid`). Rust
  FixedSizeList arrays do not keep the unselected values.
- A zoned timestamp whose instant lies far beyond the formattable years, where
  Arrow C++ prints wrapped text (e.g. 2^62 seconds), is refused (`Invalid`) on
  conversion to a string.

Rows carry validated Experiment UID/name/version, managed Run ID and internal
Run sequence; caller collisions with protected columns are refused. Native output
layouts inherit Blooms on experiment_card_uid, experiment_name,
experiment_version and run_id. User layout choices retain this base set and may
add eligible columns within existing layout limits; do not silently discard
identity Blooms. Other omitted layout settings use ordinary Bifrost defaults.
Run sequence remains a close-boundary range field, not a default Bloom column.

Use existing Arrow conversion, catalog registration, transport/admission, Scribe
WAL/fences, Forge and Oracle. The client does not publish Parquet files or row-JSON
copies of the dataframe. Portable TableData retains ordered unique columns,
equal-width rows, JSON scalar/null cells and finite numbers; supported typed Arrow
and Python dataframe inputs retain Bifrost-supported types. Ambiguous untyped
empty/all-null input needs explicit types; typed empty input can register an output.
Identical initial registration reuses the destination. Incompatible schemas/layouts
fail without silent alteration or version-suffixed tables; compatible schema edits
remain explicit existing Bifrost operations.

Repeated helper calls are new appends. Existing batch identities deduplicate
transport retries; multi-batch calls do not promise atomicity or whole-call replay.
Accepted batches survive partial failure, which remains explicit and cannot silently
become successful finished completion. Register native output references in
experiments.artifacts, including typed zero-row outputs. Subsequent appends reuse
the recorded table reference. No Run table_outputs storage or terminal accepted
row totals are retained.

**REQ-007 — Find and correlate results.** Expose `get_run`, `search_runs`,
`get_metric_history`, `list_artifacts`, and artifact download conveniences through
the tracking client. Read-only Run records never implicitly open writers. Searches
support Experiment and lifecycle filters, exact registered Model/Data Card filters, label and parameter equality, finite metric predicates
(`eq|ne|lt|le|gt|ge`) by metric name, selected Run IDs, parent Run, exact
producing-repository/commit and independent optional Run/observation time filters.
Filters combine with AND. Results use bounded
paging and explicit ordering. Latest and best remain distinct: best requires a metric
and direction; latest uses server lifecycle time and a stable tie-breaker.
Missing metrics do not satisfy comparisons. A latest-finished lookup explicitly
selects finished results through ordinary reads. Cursors retain the selected query
and Experiment identity.

Bifrost owns Run discovery, recorded metadata, evidence filters,
ordering and pagination. The server uses its existing Bifrost query owner rather
than selecting candidate Runs in PostgreSQL or filtering/ranking their evidence
in application memory. Limits bound returned pages, not the searchable history.
Card definition search and exact Card identity resolution remain with the registry.
All recording consumers use the same server-owned recorded-result projection.

`get_run`, `get_metric_history` and `list_artifacts` also read recorded Run state
from Bifrost, without a PostgreSQL tracking-row fallback or metadata overlay.
Start/resume/record/end responses may acknowledge coordination state before read
visibility and do not certify a complete analytical cut. Before its first Run revision is
visible, a Run is absent from search and `get_run` returns the existing Run-not-found
result; an accepted start does not promise immediate read visibility. Preserve
existing failed/truncated/degraded query reporting. Do not add accepted-source
coverage checks, receipt queries or PostgreSQL result overlays.

Record optional producing Repository/commit, URI and dirty state independently
of a review's PR identity. Commit requires Repository identity; a source URI is
not fetched automatically. Labels and description can change while running,
without mutating the Experiment definition. Compare metrics by Run/name and
retain exact Model/Data identity as registered Run Card references. Ambiguous or absent
provenance cannot become a claim that
an old result validates changed code. Once an invocation selects a Run/output,
subsequent reads and recovery keep those exact identities; a new explicit search
may select a different result.

**REQ-008 — Portable hardware observations.** Optional `record_hardware` measures
the producing host/process using the established OpsML hardware fields and
portable Rust/sysinfo sampling approach, adapted to Wyrd’s shared Rust client.
Preserve its CPU, memory, network and timestamp meanings as defined in the hardware
appendix below. Extend that baseline with process resident memory and process disk
I/O; the inspected predecessor does not already supply those measurements. The
simplified stored series uses Run/name/value/observed_at and stable sequence/
ordinal ties. Measurement names retain their meaning and distinguish relevant
core/interface/process measurements without requiring removed metadata columns. Missing baseline or unavailable
measurements are reported as limitations, never zero or fabricated values.
Optional sampler failures are exposed through `RunRecord.hardware.limitations`
and do not fail training. This does not suppress tracking-delivery failures under
REQ-005. Enabled state and available measurements remain inspectable.
Stopping the sampler attempts a final meaningful sample before lifecycle draining,
reporting a limitation when unavailable. No synthetic host load is required to
establish this behavior.

**REQ-009 — Tracking storage ownership.** Six tenant-local built-in analytical
tables hold tracking facts: bifrost.experiments.runs, parameters, metrics,
hardware, artifacts and run_cards. The schema/layout appendix fixes their fields
and row meanings. Existing Scribe and Oracle owners write and read them; no
Experiment-specific transport, acknowledgement or query protocol is introduced.
Highest Run sequence selects recorded lifecycle/metadata. Emit Run revisions for
metadata/start/end changes, not an additional completion revision per batch.

Artifacts store existing file/plot storage references or native table references;
file bytes stay in object storage and native rows stay in their Bifrost table.
run_cards stores exact registered Card UID/kind/name/version, without role/context.
Readable Experiment/source/Card descriptors agree with exact resolved identities.
Labels remain Variant. Parameters retain typed scalar/JSON slots with the
first-recorded-value read rule; hardware uses the agreed simplified schema and stable
pagination ties. The associations table and Run table_outputs storage are removed.

The existing wyrd.experiment_runs owner retains existing lifecycle, authorization,
typed input validation and retry responsibilities. Remove the old parameter-
conflict check with its deleted state; parameter-value checks belong only to
the shared SDK Run handle under REQ-004, without replacement server enforcement. Apply only the approved schema
cleanup in the appendix and necessary adaptations of existing callers. No new
Experiment-specific PostgreSQL coordination logic, locks, retained ledger,
receipt query, upload extension, outbox or analytical fallback is added. Existing
shared upload coordination stays with storage. Recorded results and object
metadata are not sourced from PostgreSQL coordination state.

Remove terminal expected counts, native-output accepted-row totals and the
recording=pending|complete projection and complete-only selection contract.
Close preserves existing client stop/drain/ACK ordering and explicit failure;
it does not wait for a read-visible cut. Use ordinary queries with existing
visibility limitations. No completeness cache, Oracle coverage protocol or new
server uniqueness guard is introduced. Client Run state avoids ordinary repeat
uploads, without a global duplicate guarantee.

Compose queries through existing typed binds, requested projections, filters,
latest-value selection, ordering and bounded pagination. Highest-sequence Run
selection precedes current-state filters. Observation bounds are explicit and
independent of Run dates. No per-Run analytical destination, maintained summary
worker, SQL evidence mirror or new query engine is introduced. Update the existing
Bifrost client and thin SDK projections only where a needed capability is missing;
reuse acknowledged batch writes, reads and table operations that already exist.
General row update/delete is outside this change.

Changed Bifrost built-ins follow the creation-only rebuild policy: no automatic
destructive reset, schema migration, backfill or alias. Approved PostgreSQL schema
changes use forward migrations; do not modify applied migrations or recreate the
already dropped experiment_runs_by_experiment index.

bifrost.storage.objects remains the completed-object metadata source for Card
hydration, file listing, previews and downloads. Use its existing event semantics
and authorized readers; PostgreSQL manifests/upload-state rows are not an object
read fallback. Preserve tenant/resource checks and original source identities.
Actual file snapshots retain ordinary Artifact publication and readers; removing
Artifact Card creation is not part of this change. Native table references use
existing Bifrost queries and are not downloadable Artifact files.

### Select internal and external tool catalogs

**REQ-010 — Source selection.** Agent `tool_sources` selects catalogs alongside
optional existing `tool_names`; do not add a second `tools` field. Selections form
a deduplicated union; true qualified-name collisions fail. The public forms are
`ToolSource.wyrd()` and `ToolSource.mcp(name, version=None)`, with optional exact
name narrowing, projected consistently in SDKs and tagged YAML. An omitted MCP
version resolves latest Active within the tenant once as each attempt starts.
That attempt keeps the exact selected Card and discovered tool definitions for
all its calls; a later attempt, a recovered run or a new invocation resolves
again and uses what is registered then. Selection
grants no permission. Context-dependent workspace tools bind only to the current
invocation's accepted authority and workspace.

Each call requires the existing `tool:invoke` permission under the invocation's
accepted authority. Its typed tool scope distinguishes a built-in from an external
tool identified by the tenant-local exact Mcp Card UID and upstream tool name.
An exact external grant covers only that pair: it does not follow a new Mcp Card
version or authorize another tool added to the catalog. `All` on `tool:invoke`
covers built-in and external tools, including tools discovered in later
invocations. Catalog metadata readability is not invocation authority.

Before sending tool arguments, the invocation performs the ordinary exact
permission check and non-blocking audit and enforces current source
availability/revocation, destination policy and call limits. A denied or revoked
source sends no upstream tool request and returns no source content. Bound
definitions do not cache an authorization bypass. The invocation retains its
accepted identities and fixed permission ceiling across calls, compaction,
retry and recovery. Each protected action checks that accepted run authority
through the existing authorization owner; it does not replace it with later
account or delegation grants. Later grants cannot widen accepted authority.
Grant revocation takes effect at the next accepted run; an already accepted run
remains bounded by its deadline. Current external source availability/revocation
remains an independent per-call check and can refuse further upstream calls.

```yaml
spec:
  tool_sources:
    - kind: wyrd
    - kind: mcp
      name: mlflow
      # version: "1.0.0"
```

**REQ-011 — One external MCP registration contract.** An independently deployed
Streamable HTTP MCP is registered either from operator `server.toml` at startup
or through runtime registry declaration of an `Mcp` Card. Both use the same
connection/resolution owner; runtime registration needs no restart. Card metadata
owns name/version. Replace the redundant `server_name` contract; do not shadow
remote tools as Cards or require manually authored schemas. Same exact identity
and identical content is a no-op; changed content conflicts and a new version
uses normal declaration. Use MCP discovery, tool schemas, calls, pagination and
typed results through the existing official protocol implementation, preserving
upstream argument/cursor contracts.

```yaml
apiVersion: wyrd/v1
kind: Mcp
metadata:
  name: mlflow
  version: "1.0.0"
spec:
  transport: http
  url: https://mlflow.internal.example/mcp
```

```toml
[[mcp.registrations]]
tenant_key = "retention"
card = "/etc/wyrd/mcp/mlflow.yaml"

[mcp.network]
private_origins = ["https://mlflow.internal.example"]
```

**REQ-012 — Standard MCP authorization and destination policy.** Wyrd acts as a
standard MCP client of external servers. Use the official MCP SDK's transport,
protocol discovery, tool discovery/calls, typed results and HTTP authorization
flow. Authorization follows the MCP standard, including authorization-server
discovery, client registration/identification, token acquisition and refresh as
applicable. Servers that do not require authorization also work. Do not substitute
a Wyrd-specific bearer/header authentication protocol or credential-binding schema,
or defer standard authorization in favor of custom API-key support.

Keep tokens and client secrets in the existing secure credential owner, outside
Card specs, model arguments and diagnostics. Preserve tenant isolation and the
standard's resource/audience and token-handling rules; Wyrd caller credentials
are never forwarded to external servers. The MCP SDK owns protocol mechanics;
Wyrd configuration selects the endpoint, tenant and existing access policy.

Production destinations require HTTPS, screened/pinned addresses and existing
cancellation/response bounds. Automatic HTTP redirects on MCP transport requests
are disabled initially; this does not disable the standard authorization flow’s
redirects, which remain subject to destination validation. Private origins
require explicit operator allowlisting, equally for startup/runtime Cards;
runtime authors cannot widen network policy. Metadata/link-local remain denied.
The approved private-origin exception requires its owning security update.

**REQ-013 — Shared handlers and typed results.** Hosted Agents invoke trusted
internal Wyrd handlers directly under their accepted invocation context, without
HTTP/JSON-RPC calls back into Wyrd or another login. External clients accessing
Wyrd MCP still use its normal authenticated transport. External MCP tools use the
shared remote HTTP client and integration credentials, never forwarded Wyrd
credentials. Bind/reuse catalog definitions and connection resources rather than
rediscovering/rebuilding them for each tool call. Shared tool results preserve
text, structured data and supported image content through provider conversion,
journals and session continuation. A JSON-only bridge must report its media
limitation. Measure internal dispatch overhead against the existing local path;
no fixed latency or external-network performance claim is made here.

The existing tool-call record uses the same typed tool identity as permission
scope. External calls also retain the pinned exact Mcp Card reference, including
version and UID, as provenance; a displayed qualified name alone is insufficient.
Preserve the existing arguments, recipient, delivered-output digest/byte count
and error semantics, including refused calls delivering no source content. Reuse
the existing recording and audit owners; do not add a separate MCP permission
resource, per-tool Cards or a second recording pipeline. Project the changed
public contracts consistently through Rust, Python and TypeScript.

### Inspect published material

**REQ-014 — List and download originals.** Reuse `cards.list/get` for definitions,
tracking tools for Run outputs, and the existing inventory owner behind
`artifacts.list_files`. Listing returns bounded paths, size/digest/format and
available read kinds without downloading originals. `artifacts.download` takes
an exact Artifact, file path and invocation `/work` destination, transfers and
verifies the original, and returns its local path, original Card/path, size and
digest. It is not merely a signed-URL response. Safe paths, no overwrite by
default, scratch/transfer budgets, staging verification and failed-transfer
cleanup apply. Preserve original provenance until local modification invalidates
that mapping. A successful download alone does not claim visual inspection.

**REQ-015 — Open bounded, model-visible content.** `artifacts.open` accepts one
typed source: exact Artifact/file, admitted workspace path, or an invocation- and
tenant-bound external file handle. It accepts auto, image/page/frame/crop, table
(sheet/columns/rows/cursor), or text/document selection. It returns actual bounded
pixels, ordered cells or text, with exact source identity/digest, consumed
locations, actual selection, citations, continuation and limitations. Provider
adapters deliver image media in their native conversation form, retaining its
link to the tool call; metadata, a textual description, URL or JSON base64 field
alone is insufficient.

Mounted Artifacts, matching deferred CI publications and dynamically discovered
outputs converge on the same readers. Reuse supported image/tabular/document
extractors with bounded selected-page PDF/TIFF conversion. Agent HTML inspection
initially extracts text/structure; it does not execute browser scripts. Unsupported
formats or model-media routes explicitly report a limitation. No arbitrary URL
fetch is implied by an external handle; remote MCP servers must actually expose
accessible content. Generic MCP registration does not guarantee that a particular
MLflow deployment supplies artifact-serving tools.

**REQ-016 — Bound selection and preserve identity.** Native inventory/table reads
default to 50 entries/rows with maximum 200, additionally constrained by existing
byte/memory/media limits. Image decoding and document/page conversion are bounded;
opening a selection must not eagerly render/download every original in a
collection. Full download may fail its budget while bounded open succeeds.
Continuation preserves source version and query. Oversized structured remote
results fail explicitly rather than becoming invalid truncated JSON; remote MCP
pagination remains upstream. Retain consumed originals/references under existing
capture policy for rereading after compaction; report retention limitations
honestly. Permissions are checked at the underlying source even when a catalog
or related Experiment was readable.

### Review results in the UI

**REQ-017 — Approved Experiment screens.** Implement the approved
[Svelte mock](design/mock/README.md) using real APIs and existing UI styling and
components: Experiment overview and Run comparison; selected-Run metrics,
parameters, Artifacts, plots, hardware and lineage. A Run row selects on pointer
activation or Enter/Space; comparison controls and links retain independent
actions. Artifacts use a left directory and right viewer. JSON uses existing
syntax coloring. Metric/hardware charts draw recorded points with the existing
chart pattern and hover/keyboard tooltips, without invented smoothing/noise.
Hardware samples use the bounded, parameter-bound Bifrost query path specified
in the read appendix; get_run supplies enabled state and limitations, not embedded
sample history. Native table outputs use that same authenticated query machinery
with exact Experiment/Run filters. The UI never owns another tracking engine.

The locked journey is Experiment Runs followed by selected-Run Metrics,
Parameters, Artifacts, Plots, Hardware and Lineage, as detailed in the
[finalized UI design](design/experiment-ui-performance.md). Carry loaded Run
identity/name/status/start time and comparison selections across tabs; reuse
available parameter, registered-Card, file and sample data when it satisfies the
requested view. A tab change alone does not reread Run metadata. Direct links
and reloads load missing dependencies once; the shared active refresh owner
updates visible mutable data. The list and selected view use the same
authoritative Run status from the latest recorded Run revision; there is no
additional UI completeness-check workflow or status.

Listings reuse existing server/client pagination and shared UI controls.
Filtering, sorting, latest/current-row selection and object deduplication/deletion
semantics precede pagination. Preserve each owner's continuation and existing
URL-state patterns for selection, filters, order and page navigation. Do not
fetch all pages, filter/sort an incomplete collection in the browser or issue
full reads per Run/file/chart. File search joins file-kind Run artifact references
to Bifrost object facts before filtering and paging. Native outputs remain in selected-Run
output inspection and query only the selected table through the existing owner.

Real-server UI tests exercise SDK-recorded trials, selected file/plot/native
table content, ordinary refresh and existing shared pagination. Include multipage
data, tied sort values, filtering beyond page one, navigation/reload, reuse,
selection races, authorization and tenant isolation. Assert real values, exact
identities, bounded pages and no eager unselected content. No mandatory small/
large-data SQL-count matrix, scan audit, numerical query/latency budget, session
rewrite or performance project is included. TASK-005A owns merging
thorrester/wyrd-ui-react and completing the agreed Experiment remediation,
including conflict repair and verification of the integrated React host and
shared server/client/reader seams. TASK-006 uses that React host; the Svelte mock
is a visual/interaction reference only. No additional UI framework migration or
parallel production UI is introduced.

Previews are lazy and bounded: image derivatives, selected TIFF pages, paged PDF
rendering/range delivery where supported, server-selected table pages and bounded
text/JSON. HTML renders in an isolated sandbox with a Source toggle and restrictive
script/network policy, never in the authenticated host DOM. Browser-supported
media uses controlled lazy playback, no autoplay. Unsupported/over-limit previews
show the limitation and original-download option. Selection changes cancel obsolete
work and stale responses cannot replace the selected file. The linked mock is
the approved visual reference for these screens; its fixture values and simulated backend behavior create no additional requirements. It
establishes presentation, not production large-file or authorization proof.

### Bound active Agent context

**REQ-018 — Public policy and accounting.** Agent `run_config` defaults to
`max_context_tokens: 300000`, `context_overflow: compact`,
`compact_at_percent: 90`. Authors may set a different positive budget and valid
trigger percentage or choose `stop`; reject invalid or impossible settings.
Apply this policy to step/check Agents and ordinary SDK Agent loops. The budget
is Wyrd policy, not automatic provider capacity discovery. A provider may reject
a configured budget above its actual capacity.

One shared context-accounting owner in Skald serves every Agent loop. It owns the
current accounting state, arithmetic over totals, budget checks, trigger decisions
and recounting after compaction. Provider adapters supply only the model- and
representation-specific token calculation, not separate accounting stores,
policies or compaction triggers.

Before every provider call, assemble the complete rendered request, including
instructions, history, tools, media, response schema and hooks. The selected
adapter calculates input cost from the representation that will actually be sent;
normalize the result into one shared value:

```text
ContextUsage:
  input_tokens
  reserved_output_tokens
  accounting_method: exact | conservative
```

The shared owner compares input plus reserved output against the configured
budget and trigger, reserves compaction headroom and rechecks rebuilt requests.
Use supported model-aware calculations or an explicit conservative bound;
character estimates alone cannot establish a hard multimodal ceiling. Unsupported
accounting produces an explicit limitation/failure, not a claimed hard guarantee.
Compact earlier than the nominal trigger when safe headroom requires it. No normal
request knowingly exceeds the budget; with stop, overflow fails without a summary.

Keep current ContextUsage in invocation state. Record accounting and compaction
events through existing journal/observability owners, with no per-provider storage
or new accounting table. Provider-reported usage remains the actual consumption
used for execution allowances; a preflight estimate is not a substitute for it.

**REQ-019 — Native-first, safe fallback.** Prefer supported provider-native
compaction and preserve/replay its returned continuation representation. Otherwise
make a bounded same-model summary call with tools disabled. Preserve authoritative
instructions, current task and recent complete exchanges; summarize older
findings, uncertainty, completed actions, next work and exact source references.
Original evidence is data, not replacement instructions. Compact only at complete
exchange boundaries and preserve tool-call/result groups. Commit replacement only
after validation and recount show it fits. At most one successful compaction per
pending normal model call is allowed, with existing bounded transient retries.
Failed or ineffective compaction ends explicitly, without silent truncation or
an unbounded compaction loop. Oversized immutable input that cannot fit also
fails explicitly. Native opaque state need not have a human-readable summary.

**REQ-020 — Continue and account honestly.** Compaction retains exact selected
Run/Artifact identities and reread locations, not a promise to preserve all image
pixels in the active prompt. A later read or recovered invocation uses those
pinned sources rather than resolving latest again; completed tool effects are not
replayed. Persist continuation using existing journal/session/capture owners.
Compaction time and token usage count against existing execution allowances and
deadlines; emit a compaction event with before/after accounting. Provider-bound
native state does not imply cross-provider portability. No separate user-selected
compaction model is introduced.

## Acceptance observations

The following observations cover the obligations once. They are journeys to be
made executable, not claims that implementation or live verification has occurred.
Each shipped SDK and machine-facing surface needs the repository-required real
client → server/dependency → client proof; language lifetime behavior is tested in
its own language.

| Observation | Required result | Obligations |
|---|---|---|
| Record two unique trials; inspect active progress; finish, fail or cancel; interrupt and sequentially resume an unfinished Run; retry delivery and repeat/change a parameter | Separate comparable trials, live steps without flush, SDK identical-value no-op and local changed-value conflict, cache restoration on ordinary resume reads with accepted visibility limits, truthful completion, explicit post-end rejection and no duplicated retry records; an abrupt client loss is not falsely classified as successful completion | REQ-001–005 |
| Publish/attach Cards and snapshots through all three SDKs; sample hardware on supported platforms | Exact registered Card references and producing source survive readback; typed and mapping inputs agree; native table rows/schema/Run stamps are queryable and reused across versions; actual files remain Artifacts; portable hardware units/limitations are honest | REQ-003, REQ-006–009 |
| Register a controlled remote MCP through startup and runtime; select it by name and exact version alongside Wyrd tools | No runtime restart; standard MCP authorization and unauthenticated access work against controlled protocol servers; tenant isolation and destination policy hold; name-only pin stays fixed; internal tools use direct dispatch and remote tools preserve standard schemas/content | REQ-010–013 |
| Invoke a registered remote tool with an exact grant, readable catalog metadata alone, another tool/version, and an `All` grant; revoke its source after binding | Exact grants authorize only their pinned UID/tool pair; broad grants cover external tools. Denial and source revocation send no upstream tool request or source content. Permission audits and call records identify the attempted tool, and external call provenance retains its exact Card version | REQ-010, REQ-013 |
| Through the registered external MCP, discover an external experiment/Run, list its files and consume a selected plot and table through the shared content path | Actual image pixels and table cells reach the model; retained citations identify the external server/tool, experiment/Run/file and consumed-content digest, without automatic native tracking/Card import. Denied credentials, unavailable file access and disallowed destinations fail explicitly | REQ-011–016 |
| Inspect mounted, delayed-CI and independently discovered prior results; newer results arrive mid-review | Actual pixels/cells and verified downloaded bytes reach the consumer; citations retain the selected version and producing provenance; unrelated tenant/commit/input cannot substitute | REQ-007, REQ-013–016 |
| Navigate the real UI with multipage listings and mixed-format selections | Reused loaded data, shared pagination, exact values and continuation; bounded rows/bytes/media, no eager originals and explicit denied/unavailable/unsupported states | REQ-014–017 |
| Drive defaults, overrides, native/fallback, stop/failure and journal recovery with small test budgets; supply identical ContextUsage results from different adapters and test each adapter’s model-specific calculation | Identical accounting results produce identical shared budget/trigger decisions; calculation fixtures cover the actual outgoing representation; valid continuation or explicit failure, preserved instructions/call groups, charged actual usage and no repeated effects; inspect A → compact → reread A while B finishes | REQ-018–020 |

### Connected smoke: publish, submit, wait, inspect

**REQ-021 — Native review, provider/format inspection and external MLflow smoke.** Through public Python interfaces,
register a review pipeline with one Agent (at most two), record two completed,
read-visible experiment Runs with different tiny plot/table contents at the same
logical paths (publish the downloadable table as an actual CSV/JSON Artifact,
not native log_table), call **`observe.submit`**, and wait through the queued execution
interface. Do not substitute direct Agent invocation or `observe.verify`.

The Agent discovers the latest finished Run through ordinary reads, lists outputs and
files, downloads at least one original into `/work`, then opens that file using
the returned workspace path so the test exercises transfer and original-source
mapping. It consumes actual plot media and table cells; direct open may serve the
other Artifact. Prebound plot/table inputs cannot bypass discovery. Its structured
report names the selected Run, a fact available only in the plot, independent
table values/aggregation and source citations.
Assertions check exact facts, selected versions and queued completion. Older
content is a decoy; expected answers are not leaked through prompts or metadata.
Existing harness visibility controls establish test inputs; no arbitrary sleeps,
direct database setup or new production visibility endpoint is required.

Both modes use the real managed gateway deployment and queued verification path.
Default mode uses the real test server, repository PostgreSQL/Bifrost/storage and
native provider mocks through that gateway, without operator/provider credentials.
The mock verifies actual media/cells and tool continuity before producing its
report; this proves plumbing,
not visual reasoning. Explicit live mode runs the same journey against OpenAI
`gpt-6-luna` only, requiring only its configured credential. Key presence never
silently enables live mode. Use tiny fixtures, bounded calls/output and supported
low reasoning effort; report aggregate requests, tokens including reported
reasoning and elapsed time. Do not automatically repeat the whole paid journey
until it passes or sweep other providers. Supply runnable owning smoke commands
when implemented. Compaction proof stays in small-budget protocol journeys rather
than expanding this paid smoke to a 300K request.

An additional, independently selected live smoke provisions a real MLflow
tracking service and a compatible external Streamable HTTP MCP server. Record
a small completed experiment through MLflow's own SDK, including known metrics
and a plot. Register the MCP endpoint in Wyrd through an ordinary Mcp Card and
declare an Agent-backed Verifier using that exact registered tool source. Submit
and wait through Wyrd's public queued verification flow. The Agent must query
the external experiment/Run and metrics through MCP, consume actual plot content
through the existing remote-content/reader path, and analyze both in a structured
result with external source identities and citations. Do not import the external
Run into native Wyrd tracking or substitute direct MLflow access by the Agent.

This MLflow scenario has its own runnable live command and explicit selection;
it is excluded from core integration tests, aggregate gates, default smoke and
generic live-provider sweeps. Provider-key presence and the native live selector
must not activate it. It uses the same bounded OpenAI gpt-6-luna policy as the
native live smoke, without automatic paid retries or a second judge. Its setup
documents pinned service versions, endpoint capabilities and cleanup. Missing
plot access or incompatible transport is an explicit setup failure, never a
metadata-only pass. Missing required live access is reported as unperformed,
not passed. No new Wyrd MLflow adapter, stdio transport or credential scheme is
introduced by this smoke.

An additional runnable Python smoke example covers PNG, JPEG, GIF, TIFF, PDF,
CSV, XLSX, text, Markdown, JSON, HTML, DOCX and PPTX Artifact inspection. Each
format test uploads real bytes and registers one Verifier with four requirements,
one Agent check per tool-capable request dialect: OpenAI Chat, OpenAI Responses,
Anthropic Messages and Gemini GenerateContent. Cover image selections for
PNG/JPEG/GIF/TIFF, image and text for PDF, table and text for CSV/XLSX, and text
for the remaining formats. Unsupported tool/vision modes cannot count as passed
inspection. This adds no provider capability or new credential mode.

Each check discovers the selected tools, lists files, downloads the original to
its own workspace and opens the returned path with the selected read kind.
Submit and wait through the public queued verification API. Expected facts stay
only in fixture content and independent assertions, never prompts, filenames,
metadata or duplicate sources. Require each check's content-derived answer and
valid source citation. Offline native provider mocks validate actual delivered
content before answering; opt-in live mode runs the same cases against real
models and checks their answers directly, without another LLM judge.

Explicitly enable existing gateway payload capture for request and response.
Through public Bifrost reads and bounded visibility waits, correlate execution,
check, tool records, spans and gateway calls. Require successful download/open
records with exact source identity and nonempty delivered output, followed by a
captured request with the matching tool result and actual image media or selected
text/cells. Resolve existing captured binary references and compare delivered
bytes/digest and MIME type to the selected representation; rendered, cropped or
downscaled images need not match the original file digest. Require the captured
answer and final check result to contain the expected fact and citation.
Missing/null payloads, metadata-only capture, unresolved binary references or
tool spans without delivered content cannot pass. Reuse existing capture,
redaction, storage and correlation owners; no payloads added to span attributes
or second capture store. Capture proves the recorded gateway request, not an
independent provider-side receipt.

Dedicated offline/live selectors report outcomes per format, read kind and
dialect. Credentials alone never activate live mode. Full live selection needs
all three providers' credentials; partial selections report partial coverage,
and missing access is unperformed rather than passed. Document supported model
choices, bound calls/output and report measured usage/time per case. Clean up
run-owned resources and restore capture changes. No automatic whole-journey paid
retries, unrelated provider sweep, forced large compaction or implicit MLflow
activation. Revising this packet does not run or authorize paid tests now.

## Public tracking interface appendix

This appendix completes REQ-001–008 under the single-writer lifecycle. Python
names are snake_case, TypeScript methods/options are camelCase, and wire fields
remain snake_case. Python projects shared typed records, including read results,
as PyO3 classes. TypeScript uses Metric/Parameter value wrappers and generated
structural read types, with only the language overlays needed to preserve their
values. The input conveniences in REQ-003 remain supported. No separate
wrapper-owned recording engine is introduced.

### Start, resume and handle ownership

Python entry points in `wyrd.experiment` use the configured client unless an
explicit `client` is supplied; standalone tracking requires no Service bundle.
The Experiment reference must be exact when a CardRef is supplied.

```python
start_run(
    experiment: str | CardRef,
    *,
    run_name: str | None = None,
    description: str | None = None,
    labels: Mapping[str, str] | None = None,
    parent_run_id: RunId | None = None,
    source: ExperimentSource | None = None,
    record_hardware: bool = False,
    client: WyrdClient | None = None,
) -> ExperimentRun

resume_run(
    run_id: RunId,
    *,
    record_hardware: bool = False,
    client: WyrdClient | None = None,
) -> ExperimentRun
```

`ExperimentSource` has optional exact Repository `repository`, `commit`, `uri`
and `dirty` fields, with the validation in REQ-007. `ExperimentRun` exposes
read-only `run_id`, `experiment_ref`, `run_name`, and `status`. Entering its Python
context does not start another Run. Resume only configures the local sampler and
client; it preserves Run metadata and requires the previous writer to have stopped.
It does not implement automatic detection or takeover of another live writer.

Rust uses `client.experiments()` and
`StartRun::builder(experiment).run_name(...).record_hardware(true).build()?`.
The consuming builder validates locally; omitted name stays absent and hardware
defaults to false. Start/resume, publication/declaration, end and reads await IO.
Enqueue-only recording methods are synchronous and fallible, borrowing typed
record slices for plural methods. Rust has no blocking Drop cleanup.

TypeScript `client.experiments.startRun(options)` and `resumeRun(runId,
{recordHardware?})` return Promises of handles. `withRun(options, callback)` returns
a Promise of the callback's value and applies REQ-002 cleanup; callback and cleanup
failures together surface as AggregateError. IO methods return Promises; buffered
recording validates/enqueues synchronously. Python uses its existing client runtime
bridge for synchronous public calls. Timestamps are timezone-aware datetime in
Python, DateTime<Utc> in Rust, and RFC3339 strings in TypeScript.

### Handle methods

The following table uses Python-facing types/defaults. `MetricInput` and
`ParameterInput` are the corresponding field dictionaries, not new required
collection wrappers. Plural metric mapping options expand to records as specified
in REQ-003; supplying them for record sequences is rejected.

| Method | Input/defaults | Result |
|---|---|---|
| `log_metric` | `Metric | MetricInput` | `None` |
| `log_metrics` | sequence of metric records/field dictionaries, or name/value mapping; mapping-only `step=0`, `timestamp=None` | `None` |
| `log_parameter` | `Parameter | ParameterInput` | `None` |
| `log_parameters` | sequence of parameter records/field dictionaries, or name/value mapping | `None` |
| `log_artifact` | file/directory PathLike or exact Artifact CardRef; `path=None` | exact Artifact CardRef |
| `log_plot` | rendered image bytes/file or supported Python figure; required `path` | exact Artifact CardRef |
| `log_table` | supported tabular input; logical `name`; optional `schema`, `layout` | resolved Bifrost table reference |
| `log_text` | text; required `path` | exact Artifact CardRef |
| `log_json` | JSON-compatible value; required `.json` `path` | exact Artifact CardRef |
| `log_model` (Python only) | ModelCard or exact Model reference; existing `version_bump=None`/`save_args=None` where supported | exact Model CardRef |
| `log_data` | DataCard or exact Data reference; supported existing declaration options | exact Data CardRef |
| `log_card` | declarable Card or exact reference; supported existing declaration options | exact CardRef |
| `set_label` | key/value under existing label validation | `None` |
| `set_labels` | label mapping | `None` |
| `set_description` | string or `None` to clear | `None` |
| `end` | `status="finished"`; terminal values in REQ-002 | RunSummary |

Path omission for a local file/directory uses its basename; for an exact Artifact
it uses the Card name. A directory is one collection with directory-relative file
paths. Publication returns after ordinary upload completion/activation and queues
the Run file reference; it does not imply analytical visibility. Label updates replace
the current value for a repeated key and record history; protected keys remain
protected. These operations do not redeclare the Experiment.

### Read results and queries

The `Experiments` client exposes these operations, with matching top-level Python
read conveniences accepting optional `client`:

| Method | Input/defaults | Result |
|---|---|---|
| `get_run` | RunId | RunRecord |
| `search_runs` | RunQuery | Page[RunSummary] |
| `get_metric_history` | RunId, metric name, optional observation bounds/order/direction and PageRequest | Page[MetricPoint] |
| `list_artifacts` | RunId, `path=""`, `history=False`, PageRequest | Page[RunArtifact] |
| `download_artifact` | RunId, logical path, destination; optional exact Artifact reference for an earlier snapshot | existing DownloadOutcome |

Read shapes carry the following fields; `?` means optional/nullable. Metric history
and file inventories remain separate bounded pages, rather than unbounded fields
on RunRecord.

| Type | Fields |
|---|---|
| RunSummary | `run_id`, exact `experiment_ref`, `run_name?`, `parent_run_id?`, `status`, `started_at`, `ended_at?`, `description?`, `labels`, `parameters`, `metrics: list[MetricSummary]`, `source?` |
| RunRecord | RunSummary plus `cards: list[RunCardAssociation]`, `hardware: HardwareRecording` |
| RunCardAssociation | exact registered `card`; no role/context fields |
| RunArtifact | logical `path`, `kind=file|table`, server `recorded_at`; file items carry `storage_path` plus optional resolved `card_ref?` and `relative_path?` (resolved in bulk without per-row queries when backed by a stored Artifact Card, usable directly with `artifacts.open` or `artifacts.download`); table items carry native `table_uid`/`table_name` |
| MetricPoint / MetricSummary | `name`, finite `value`, `step`, observation `timestamp`, server `recorded_at`; summary selects the latest point under REQ-005 |
| Page[T] | `items`, `next_cursor?` |
| PageRequest | `cursor?`, `limit` default 50, maximum 200, subject to resource limits |

`HardwareRecording` exposes enabled state, available measurements and limitations;
limitations retain existing typed producer/measurement/reason/time records;
these are limitation metadata, not columns on numerical sample rows. These reads describe recorded Run hardware state, not
the reading handle’s local sampler preference. Resuming with hardware disabled
does not hide previously recorded measurements or limitations. Hardware fields
follow the established baseline and simplified storage below. Internal sequences
retain their nonnegative Int64 range. There is no recording-completeness field,
include_pending filter, public through_sequence coordination argument or custom
receipt. Read visibility remains eventual after delivery.

RunQuery retains REQ-007 filters and adds optional run_ids, started_from/
started_before, ended_from/ended_before, metric_observed_from/metric_observed_before.
Bounds are independent UTC instants: lower inclusive, upper exclusive, and a
supplied pair requires lower < upper. Omission adds no predicate; null ended_at
does not match an end bound. Filters combine with AND; values within Run/status
sets are alternatives, and empty sets impose no restriction.

Run bounds select trials. Metric observation bounds select the observations used
for metric predicates, sorting and returned summaries; latest then means latest
within that interval. Omitted bounds mean lifetime latest. get_run retains lifetime
summaries. Latest ordering is step, observed_at, run_sequence, record_ordinal,
descending. Missing metrics never satisfy comparisons, including ne.
MetricHistoryQuery adds observed_from/observed_before and order/direction:
recorded (default ascending sequence/ordinal), step (step, observed_at, sequence,
ordinal), or observed_at (observed_at, sequence, ordinal). Preserve bounded pages
and indicate loaded ranges without claiming a partial curve is lifetime complete.

Default search includes running/terminal Runs; sort is ended_at
DESC NULLS LAST, then run_id ASC. Explicit started/ended sorts and named metric
sorts require a direction; missing sort values come last and Run ID breaks ties.
Sort-only top-N can include missing values last; a metric predicate excludes them.
Overview explicitly requests started_at descending. Name-only Experiment selection
resolves latest Active once; cursors bind its exact UID, all filters/bounds/sort
and last key. Timestamp keys preserve exact UTC precision, never Float64 conversion.
No cross-request snapshot isolation is promised as live data changes. Latest-finished
selection requests finished status explicitly. Cards remain the definition registry.

### Shared hardware and native-output query path

HardwareRecording contains enabled state, measurement names and limitations, not
sample arrays. UI hardware charts and SDK/Query UI consumers read
bifrost.experiments.hardware through the existing authenticated Bifrost query API
and UI server executor, reusing Oracle, typed QueryParam binds, cancellation and
query limits. No new hardware-only endpoint or browser-side tracking store is added.
The chart scopes by selected exact Experiment UID and Run ID; optional
observation bounds and measurement-name filters are bound values. Project
observation, value and name needed for the chart. Read bounded ascending pages
ordered by observed_at, run_sequence, record_ordinal; the next page supplies the
last tuple as a keyset predicate. Keep Run/name series separate and show loaded
ranges/gaps honestly. A chart interval does not certify lifetime visibility.
Native output tables use the same query API/executor, scoped to their discovered
table identity and exact Experiment/Run; they are not Artifact reader inputs.
These chart query conventions do not restrict general SDK/Query UI SQL, which
can select multiple Runs/Experiments through the existing query API.
UI range controls reuse Observe/Verify URL-state patterns and pass explicit
absolute bounds; the backend has no hidden range and no new UI preset is mandated.

### Hardware fields and sampling reuse

Reuse the established sample field names and meanings from OpsML's inspected
`HardwareMetrics`, `CPUMetrics`, `MemoryMetrics` and `NetworkRates`. Adapt the
portable sampler and background publication to Wyrd's existing shared-client
lifecycle; do not introduce another hardware collection framework. This is source
reuse, not a legacy package dependency or compatibility API. Wyrd names its own
public types and projects measurements into REQ-009's separate hardware table.

| Sample field | Value/type | Unit and scope |
|---|---|---|
| `created_at` | UTC observation timestamp | producer sample time |
| `cpu.cpu_percent_utilization` | finite f32 | percent, host CPU |
| `cpu.cpu_percent_per_core` | sequence of finite f32 | percent per CPU core, retaining core identity |
| `memory.free_memory` | nonnegative i64 | bytes, host |
| `memory.total_memory` | nonnegative i64 | bytes, host |
| `memory.used_memory` | nonnegative i64 | bytes, host |
| `memory.available_memory` | nonnegative i64 | bytes, host |
| `memory.used_percent_memory` | finite f64 | percent, host |
| `network.bytes_recv` | nonnegative i64 | received bytes since previous refresh, aggregated host interfaces |
| `network.bytes_sent` | nonnegative i64 | sent bytes since previous refresh, aggregated host interfaces |

Network values are interval byte counts, not bytes/second or process-exclusive
traffic. These recorded counts are not silently relabeled as rates. Preserve interface identity for interface-level measurements, and core
identity for per-core measurements. A missing initial baseline is unavailable,
not a zero reading.

The required additions use the same portable sampling owner: process resident
memory in bytes and process disk bytes read/written over the sample interval.
Measurement names preserve the process/measurement meaning. These are additions
to the inspected baseline, not capabilities already verified there. The simplified
Bifrost rows do not retain separate producer/unit/scope/resource/interval columns. Numerical observations project into its Float64 value field without
encoding a CPU vector as one scalar value or mixing hardware into user metrics.

Sampler interval tuning and private adapter structure remain implementation-owned.
No GPU collection, synthetic host load or OS-specific replacement sampler is
introduced. Source inspection establishes reuse; actual supported-platform
behavior and lifecycle cleanup still need implementation verification.

## Schema appendix: agreed tracking history

These retained schema targets are approved for TASK-005A. Inherited managed
fields/shared dimensions remain canonical, tenant-local and present exactly once;
Run IDs and attribution retain existing validation. Timestamps are UTC and
sequence/ordinal/step values are nonnegative Int64. Values are finite where
required. Hardware Run/name and metric Run/name remain distinct series.

Column tables below describe deltas from the archived revision-19 implementation;
references to earlier numbered schema decisions are historical provenance, not
approval of their unrelated policy proposals. There is no role/context column,
helper option or Run read/filter. Card helpers register exact Card references.

### Columns

Shared columns. `with_shared_dimensions` appends the attribution dimensions
(including `run_id`) and the catalog appends managed ingest columns to every
Bifrost table. Child tables (`parameters`, `metrics`, `artifacts`,
`run_cards`) also lead with `experiment_card_uid`, `run_started_at`,
`run_sequence` (`child_fields`). Hardware keeps decision 18's sample fields
plus the sequence/ordinal pagination ties retained by decision 36.

**`wyrd.experiment_runs`** (PostgreSQL; write-path gate, never read by the UI,
REQ-009). Migration delta from today:

| Column | Type | Today | Target |
|---|---|---|---|
| `data_tenant_id`, `run_id` | UUID | primary key | keep |
| `start_key` | UUID | unique per tenant | keep |
| `experiment_card_uid` | TEXT | | keep |
| `parent_run_id` | UUID | self-reference | keep |
| `status` | TEXT | `running`/`finished`/`failed`/`killed` | keep |
| `started_at`, `ended_at` | TIMESTAMPTZ | | keep |
| `run_sequence`, `closed_sequence` | BIGINT | | keep |
| `last_request_key`, `last_request_hash` | UUID, TEXT | | keep |
| `state` | JSONB | name, description, labels, source, hardware, parameter digests, bound outputs | **drop** (decision 10) |
| `metric_rows`, `hardware_rows` | BIGINT | accepted counts | **drop** (decision 35) |
| `association_rows` | BIGINT | accepted count | **drop** (decision 12) |
| `run_name`, `description` | TEXT NULL | in `state` | **add** (decision 20) |
| `labels` | JSONB NOT NULL, object | in `state` | **add** |
| `source_repository_uid`, `source_commit`, `source_uri` | TEXT NULL | in `state` | **add** |
| `source_dirty` | BOOLEAN NULL | in `state` | **add** |
| `hardware_enabled` | BOOLEAN NOT NULL | in `state` | **add** |
| `hardware_limitations` | JSONB NOT NULL, array | in `state` | **add** |
| `start_hash` | TEXT NOT NULL | in `state` | **add** |
| index `experiment_runs_by_experiment` | | created by initial migration | already dropped by `20261123000002_experiment_hardware_rows.sql`; do not recreate |

RLS, `tenant_isolation`, `operator_access` and the status/`ended_at`/
`closed_sequence` checks are unchanged.

**`bifrost.experiments.runs`** (keep as Run history, decisions 17, 20). One
row per metadata change; the highest `run_sequence` per `run_id` is the latest
Run state (decision 40).

| Column | Type | Today | Target |
|---|---|---|---|
| `experiment_card_uid`, `experiment_name`, `experiment_version` | utf8 | | keep |
| `run_sequence` | int64 | | keep |
| `run_name` | utf8 null | | keep |
| `parent_run_id` | utf8 null | | keep |
| `status` | utf8 | | keep |
| `started_at` | timestamp | partition column | keep |
| `ended_at` | timestamp null | | keep |
| `description` | utf8 null | | keep |
| `labels` | variant | | keep |
| `source_repository_uid`, `source_repository_name`, `source_repository_version`, `source_commit`, `source_uri` | utf8 null | | keep |
| `source_dirty` | bool null | | keep |
| `hardware_enabled` | bool | | keep |
| `hardware_limitations` | list<struct> | | keep |
| `closed_sequence` | int64 null | | keep |
| `expected_parameter_count`, `expected_metric_rows`, `expected_hardware_rows`, `expected_association_rows` | int64 null | completeness | **drop** (decision 9) |
| `table_outputs` | list<struct name, table_uid, table_name, expected_rows> | | **drop**; output references live in `artifacts` (decision 33) |
| `recorded_at` | timestamp | not present | **add** (decision 20) |

**`bifrost.experiments.parameters`** (unchanged): `name`, `value_type`,
`value_int`, `value_float`, `value_string`, `value_bool`, `value_json`. First
row per name wins (decision 11).

**`bifrost.experiments.metrics`** (layout change only): `record_ordinal`,
`name`, `value`, `step`, `observed_at`.

**`bifrost.experiments.hardware`** (decisions 18, 36). Authored sample columns:
`experiment_card_uid`, `run_id`, `name`, `value`, `observed_at`. Retain
`run_sequence` and `record_ordinal` as stable pagination tie fields (decision
36). Drop `producer_id`, `unit`, `scope`, `resource_key`,
`sample_interval_ms` and `run_started_at`.

**`bifrost.experiments.artifacts`** (new, decision 33): common identity fields
`experiment_card_uid`, `run_id`, `run_started_at`, plus `path` (logical output
name), `kind` (`file` or `table`), `recorded_at`, and nonnegative Int64
`record_ordinal`. File rows populate
`storage_path` (joins `storage.objects.storage_path`); table rows populate
`table_uid` and `table_name`. The other kind's reference fields are null,
validated by the server. Each native table output registers once, even when
empty; later calls append to its existing Bifrost table. No separate
`table_outputs` column or reference table is added. Existing request order sets
record_ordinal within a Run sequence. Select the current snapshot for each path
by greatest (run_sequence, record_ordinal); history pagination preserves the
existing path/sequence/ordinal ordering. Object publication time/version does
not replace attachment order.

**`bifrost.experiments.run_cards`** (new, decision 16): `card_uid`,
`card_kind`, `card_name`, `card_version`, `recorded_at`.

**`bifrost.experiments.associations`**: deleted (decision 12).

**`bifrost.storage.objects`** (unchanged): `storage_path`, `upload_id`,
`backend`, `sha256`, `size_bytes`, `content_type`, `sse_marker`, `origin`,
`relative_path`, `state`, `recorded_at`, `subject_card_uid`.

### Layouts

`Day(column) | sort keys | Bloom columns`. "Today" is the current
`tracking_tables_declare_the_approved_layouts` assertion.

| Table | Today | Target |
|---|---|---|
| `runs` | `Day(started_at) \| experiment_card_uid, started_at DESC, run_id, run_sequence DESC \| experiment_card_uid, experiment_name, run_id, parent_run_id, source_repository_uid` | unchanged |
| `parameters` | `Day(run_started_at) \| experiment_card_uid, name, run_id \| experiment_card_uid, run_id, name, value_string` | unchanged |
| `metrics` | `Day(observed_at) \| experiment_card_uid, name, run_id, step DESC \| experiment_card_uid, run_id, name` | sort adds `observed_at DESC` after `step DESC` (decision 8) |
| `hardware` | `Day(observed_at) \| experiment_card_uid, run_id, producer_id, observed_at \| experiment_card_uid, run_id, name, producer_id, resource_key` | `Day(observed_at) \| run_id, observed_at \|` hardware Bloom selection remains implementation-owned over retained fields |
| `artifacts` | new | `Day(run_started_at) \| experiment_card_uid, run_id, path \| run_id, storage_path` |
| `run_cards` | new | `Day(run_started_at) \| experiment_card_uid, run_id \| run_id, card_uid` |
| `associations` | `Day(run_started_at) \| ...` | deleted |

A Run revision is selected by greatest run_sequence for the exact Run.
Parameter value_type selects one native scalar or JSON slot; integers never pass
through Float64, and JSON null differs from an absent parameter row. Native
outputs retain protected Experiment UID/name/version and Run/sequence stamps and
the identity Blooms in REQ-006. Existing writer geometry, limits, sorting/Bloom
validation and pruning machinery remain. Hardware Bloom choice is a private
layout decision among retained columns, not a new product requirement.

## Owning authority alignment

Applicable owners are [Wyrd Cards, recording and workspaces](../../../architecture/wyrd-design.md),
[Bifrost history and completed objects](../../../architecture/bifrost-design.md),
and [outbound credentials/network policy](../../../architecture/wyrd-security-posture.md#outbound-credentials-and-ssrf-defense).
The narrow Experiment sections are aligned to revision 20: six tracking tables,
file/native-table references in artifacts, exact registered Cards in run_cards,
simplified hardware, existing Scribe ACK and ordinary Bifrost reads. Existing
PostgreSQL lifecycle/registry/shared-upload responsibilities stay; only the
approved schema cleanup changes, without new Experiment coordination logic.
Client draining precedes end, not analytical completeness certification. No
role/context helper options, read fields or filters remain. Native table registration,
Arrow casts/transport and exact output stamps stay at their existing owners.
Security, MCP authorization and workspace/content safeguards remain unchanged.

Revision 7 additionally requires alignment of the owning security
[permission model](../../../architecture/wyrd-security-posture.md#permission-model)
with exact built-in/external tool scopes, broad-grant coverage and the per-call
boundary, and of the Wyrd public tool-call contract with external identity and
exact Card provenance. These authority updates are recorded in the owning documents.
`$wyrd-plan` must update affected
TASK-002 scenarios and revision references without discarding existing evidence.
The remaining hosted-media, isolation and overhead proof stays required.

Reader/provider support and token-calculation coverage require implementation
evidence against the agreed behavior. They are not additional configuration
matrices or unresolved product decisions. Owning
architecture alignment is recorded above. Rust's start builder and TypeScript
`startRun`, `resumeRun`, `withRun` naming stay unchanged; no old-name aliases.

Revision history:

- Revision 23 (approved by explicit task direction, 2026-12-09): TASK-005A owns
  the thorrester/wyrd-ui-react merge and all agreed Experiment remediation;
  remaining tasks consume its integrated output without offloading the merge.

- Revision 22 (approved 2026-12-09): shared SDK Run parameter cache and local
  changed-value rejection, seeded on resume by existing reads; no global or
  server-side immutability guarantee and no PostgreSQL state restoration.

- Revision 21 (approved 2026-12-09): remove the immutable-parameter conflict
  requirement with its deleted state; keep first-recorded parameter reads and
  retain artifact record_ordinal for existing current/history ordering.

- Revision 20 (approved 2026-12-09): approved minimal preparation/UI/context/smoke
  design, retained schemas and existing Bifrost client/path reuse; removed
  completeness machinery and role/context; added TASK-005A preparation.

- Revision 1: initial draft from the locked design.
- Revision 2: maintainer-agreed corrections restore public API/default/result and
  sync/async details, queued-association validation, nonfatal sampler behavior,
  no public flush, download-to-workspace consumption and gateway smoke paths,
  plus connected external MCP inspection proof. Admission remains unresolved.

- Revision 3: approved simple running/finished/failed/killed lifecycle; one unique
  Run per trial and one active writer with sequential unfinished-Run resume;
  removed concurrent-writer scenarios and the admission-ledger design blocker.
  Terminal Runs stay closed; final delivery and read visibility remain distinct.

- Revision 4: follow the MCP standard and official SDK for external connections,
  including standard HTTP authorization. Removed custom bearer/header binding
  schemas and the interactive OAuth deferral. Startup/runtime registration and
  Agent source selection remain unchanged.

- Revision 5: reuse the predecessor’s established hardware sample fields and
  portable sampler as the baseline; identify process memory and disk I/O as the
  required additions. Hardware naming is no longer an open design item.

- Revision 6: one shared Skald context-accounting owner and ContextUsage value;
  adapters provide model-specific input-token calculation only. Invocation state
  and existing journals/observability retain accounting; no per-provider stores
  or new accounting table. Shared policy and adapter calculations have distinct
  verification observations.

- Revision 7, TASK-002 line (approved 2026-11-21): retain `tool:invoke`, extend typed tool identity to an exact
  Mcp Card UID/upstream tool pair, specify exact and broad grant coverage and
  per-call refusal, and retain external identity/exact Card provenance through
  existing call records. No change to source selection or accepted-authority
  lifetime, and no additional logging pipeline.
- Revision 8, TASK-002 line (approved 2026-11-22): an omitted MCP version resolves as each
  attempt starts and holds for that attempt only; a retry or recovered run
  resolves again, since the earlier version may no longer exist.

- Revision 7, TASK-003 line (approved 2026-11-21): maintainer-approved TASK-003 remediation retains the PostgreSQL
  Run table solely for write coordination. Bifrost owns recorded-result reads,
  discovery, filtering, completeness, ranking and pagination; terminal Run
  revisions retain the three expected counts needed to prove completeness there.
  The built-in change uses the existing creation-only warehouse policy. Full
  recording/search journeys and a server-tier coordination-row independence
  scenario verify the boundary. Existing findings and TDD history are preserved.

- Revision 8, TASK-003 line (approved 2026-11-21): maintainer-agreed TASK-003A replaces tracking schemas and
  layouts, separates hardware, removes metric Model/Data context, types parameter
  scalars, adds composable optional time bounds/exact cursors, and publishes native
  table rows with inherited identity Blooms and Bifrost-visible output completeness.
  Hardware charts use the shared bounded Bifrost query path. Unaffected obligations
  and historical implementation/review evidence remain intact.

- Revision 9 (approved 2026-11-23): integrates the TASK-002 and TASK-003 lines,
  which were revised independently and each used revision numbers 7 and 8. All
  four entries above apply; none is renumbered, so existing task and review
  records stay accurate against their own line. No requirement is added,
  removed or changed.

Approval records the agreed contract, not implementation evidence. The task packet
contains the proposed execution scenarios; no production change, migration or
provider verification has been performed during planning.
