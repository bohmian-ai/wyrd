---
id: SPEC-verification-agent-evidence-context
revision: 19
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

Reuse ordinary Cards for definitions and exact associations, Artifact publication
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
recording operation. **Visible** means a read can retrieve the recorded operation.
These stages are distinct. An accepted parameter/request/sequence below means
server-accepted, never merely locally queued. A terminal Run is
**recording-complete** only when readers can retrieve its completed recording,
including the records drained before its terminal transition. Terminal status
alone is insufficient. The internal closed sequence and terminal expected counts
support this read projection entirely within Bifrost; they do not require a public
writer-coordination protocol.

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
no Model/Data fields. Exact Model/Data associations describe the Run separately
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

**REQ-004 — Parameter and retry integrity.** A parameter name has one immutable
value within its Run. Repeating the same value succeeds; a different value
conflicts, including after sequential resume. Ordinary transport retries must not
duplicate accepted observations or associations, and changed content cannot reuse
the identity of an accepted request. Validate recording inputs before enqueueing;
logging after completion is refused. These guarantees serve the single-writer
lifecycle and ordinary delivery retries. They do not require multi-writer
serialization, a separate admission ledger, leases or distributed-job coordination.

**REQ-005 — Live recording with honest visibility.** `log_metric`, `log_metrics`,
`log_parameter`, and `log_parameters` validate and enqueue into a bounded writer.
Success means local acceptance, not durable/queryable data. Periodic delivery
makes advancing steps visible before end, including sparse single-metric updates
without another logging call to wake delivery. No public `flush` method or tool
is exposed. Queue saturation and asynchronous delivery failure are explicit, never
silent drops.
Reads distinguish pending recording from a complete terminal cut; analytical
visibility is not implied by a successful model call or locally buffered log.
Metric history preserves distinct repeated samples. Latest summaries use largest
step, observation time and stable accepted ordering within each measurement
series. A user series is Run/name; hardware series live separately and preserve
producer, scope, resource and unit dimensions.
Different cores or interfaces cannot collapse into one series. Completion cannot
claim complete history while accepted records are missing from the selected
recording boundary.

**REQ-006 — Publish snapshots and link Cards.** Run handles provide `log_artifact`
(file, directory or exact Artifact reference), `log_plot`, `log_table`, `log_text`,
`log_json`, `log_data`, and `log_card`. Python alone additionally provides
`log_model`; Rust/TypeScript link an exact Model through `log_card`. Model/Data
helpers accept Cards or exact references, reusing existing declaration and
serialization rather than accepting arbitrary raw models. Associations retain
exact Card identity, `input|output` role and optional purpose context.

Artifact helpers publish ordinary snapshots with safe Run-relative logical paths.
Changed content at the same logical path retains prior exact associations;
attaching an existing Artifact does not upload it again. Failed association after
successful publication exposes the exact published reference for retry without
rollback deletion. Actual file reads can select current outputs or their history.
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
become successful finished completion. Persist output bindings on Run metadata,
including zero-row outputs; terminal metadata retains accepted row totals per output
for the completeness rules in REQ-009.

**REQ-007 — Find and correlate results.** Expose `get_run`, `search_runs`,
`get_metric_history`, `list_artifacts`, and artifact download conveniences through
the tracking client. Read-only Run records never implicitly open writers. Searches
support Experiment and lifecycle filters, exact Model/Data association filters
with optional role/context, label and parameter equality, finite metric predicates
(`eq|ne|lt|le|gt|ge`) by metric name, selected Run IDs, parent Run, exact
producing-repository/commit and independent optional Run/observation time filters.
Filters combine with AND. Results use bounded
paging and explicit ordering. Latest and best remain distinct: best requires a metric
and direction; latest uses server lifecycle time and a stable tie-breaker.
Missing metrics do not satisfy comparisons. A latest-finished lookup explicitly
selects finished, recording-complete results. Cursors retain the selected query
and Experiment identity.

Bifrost owns Run discovery, recorded metadata, evidence filters, completeness,
ordering and pagination. The server uses its existing Bifrost query owner rather
than selecting candidate Runs in PostgreSQL or filtering/ranking their evidence
in application memory. Limits bound returned pages, not the searchable history.
Card definition search and exact Card identity resolution remain with the registry.
All recording consumers use the same server-owned recorded-result projection.

`get_run`, `get_metric_history` and `list_artifacts` also read recorded Run state
from Bifrost, without a PostgreSQL tracking-row fallback or metadata overlay.
Start/resume/record/end responses may acknowledge coordination state before read
visibility and must not claim complete history. Before its first Run revision is
visible, a Run is absent from search and `get_run` returns the existing Run-not-found
result; an accepted start does not promise immediate read visibility. Failed or
truncated query execution is not a successful result, and degraded visibility
cannot establish recording completeness.

Record optional producing Repository/commit, URI and dirty state independently
of a review's PR identity. Commit requires Repository identity; a source URI is
not fetched automatically. Labels and description can change while running,
without mutating the Experiment definition. Compare metrics by Run/name and
retain exact Model/Data identity as separate Run associations. Ambiguous or absent
provenance cannot become a claim that
an old result validates changed code. Once an invocation selects a Run/output,
subsequent reads and recovery keep those exact identities; a new explicit search
may select a different result.

**REQ-008 — Portable hardware observations.** Optional `record_hardware` measures
the producing host/process using the established OpsML hardware fields and
portable Rust/sysinfo sampling approach, adapted to Wyrd’s shared Rust client.
Preserve its CPU, memory, network and timestamp meanings as defined in the hardware
appendix below. Extend that baseline with process resident memory and process disk
I/O; the inspected predecessor does not already supply those measurements. Samples identify producer, resource, scope, units and the
elapsed interval needed to interpret deltas. Missing baseline or unavailable
measurements are reported as limitations, never zero or fabricated values.
Optional sampler failures are exposed through `RunRecord.hardware.limitations`
and do not fail training. This does not suppress tracking-delivery failures under
REQ-005. Enabled state and available measurements remain inspectable.
Stopping the sampler attempts a final meaningful sample before lifecycle draining,
reporting a limitation when unavailable. No synthetic host load is required to
establish this behavior.

**REQ-009 — Tracking storage ownership.** Five tenant-local built-in analytical
tables hold accepted tracking history: bifrost.experiments.runs, parameters,
metrics, hardware and associations. The schema/layout appendix fixes their fields,
row meanings and physical layout. All are append-only and fenced. Highest accepted
Run sequence gives recorded current lifecycle/metadata; metric-only delivery does
not itself repeat a Run revision. Parameters have native typed scalar slots and
JSON fallback; user metrics are Run/name observations; hardware is separate.
Readable Experiment/source/Card descriptors must agree with their exact resolved
identities. Labels remain Variant. Associations reference existing Cards;
original files remain in object storage.

The existing wyrd.experiment_runs row coordinates registration, lifecycle,
parameter/association validation, retries, output bindings and accepted counts.
It retains only the state needed to validate writes and construct revisions, not
dataframe values or analytical history. It is never a source for recorded-result
search, displayed metadata or read completeness; reads remain independent of it.
No per-Run analytical destination, SQL evidence mirror, second Experiment registry,
maintained summary table or projection worker is introduced.

Terminal Run revisions carry expected_parameter_count, expected_metric_rows,
expected_hardware_rows, expected_association_rows and closed_sequence from the same
accepted terminal snapshot. These count immutable parameter names and accepted
observation/association rows, not latest summaries. Running totals are null;
terminal totals are nonnegative Int64, including zero. table_outputs retains one
logical name and resolved table identity per output, with null expected_rows while
running and the accepted row total at close. Bindings survive resume; typed empty
outputs remain discoverable. Same-status end replay preserves the terminal snapshot.
Existing coordination/acknowledgement owners fence close against accepted table
writes; output rows retain internal Run sequence for the same close boundary.

Bifrost establishes complete recording only from a visible terminal revision and
matching counts for all four child kinds and every listed output, scoped to the
exact Experiment/Run through closed_sequence. Query observation-date bounds never
narrow those completeness counts. Missing/inconsistent/degraded evidence remains
pending; failed/truncated execution cannot return successful recorded results.
Complete-only filtering precedes ordering and page selection. Default live search
can select a page first and assess its recording state during hydration.

Composable SQL uses typed binds and requested projections, conditional child
joins/semijoins and narrowed ordered latest-value aggregation. Current-state
predicates must not select obsolete revisions; latest-value comparisons follow
latest selection. Date predicates reach source columns where valid; do not infer
observation bounds from Run dates. Hydration is limited to returned Run IDs after
selection/order. No page-proportional work or unbounded-history latency guarantee
is made. Schemas use existing partition/sort/Bloom/pruning owners, not new engines.

Changed built-ins follow Bifrost's creation-only rebuild policy without schema
migration, backfill, alias or automatic destructive reset. PostgreSQL coordination
changes use forward migrations, including removal of the unused
experiment_runs_by_experiment index after confirming its callers; do not edit the
applied creation migration.

`bifrost.storage.objects` is the source of truth for completed-object metadata,
including file listing and metadata used by Card hydration, previews and downloads.
Shared Card/storage readers use its completion/deletion facts after ordinary
Card/resource authorization; PostgreSQL manifests or upload-state rows never
substitute for an object fact. PostgreSQL retains Card registry and upload
coordination responsibilities; the Experiment UI does not query or display upload
coordination. Original bytes remain in object storage through the existing
authorized readers. Native output rows are read through Oracle, not pretended
Artifact files. No additional tracking SQL table or separate UI storage owner
is added.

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
available parameter, association, file and sample data when it satisfies the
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
full reads per Run/file/chart. File search joins Run associations to Bifrost
object facts before filtering and paging. Native outputs remain in selected-Run
output inspection and query only the selected table through the existing owner.

Real-server UI/query tests cover empty/small, page-boundary and large multipage
populations, including relevant unrelated data. Assert independent expected
values and displayed counts, exact continuation without missing/duplicate entries,
bounded response/rendered cardinality and cross-page reuse. Capture actual HTTP,
PostgreSQL statements and Bifrost SQL at different sizes, including infrastructure
in complete statement counts; fetching the same-sized page must not add statements
per displayed Run/file/parameter/chart as the population grows. Physical-plan and
scan evidence checks source projection/predicates/pruning and unnecessary repeated
work, with fixture sizes and relevant timing recorded. Fixed statement counts
alone do not prove efficiency or correctness. Reuse existing test owners and
runners; no new benchmark or unmeasured numeric latency ceiling is required.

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
| Record two unique trials; inspect active progress; finish, fail or cancel; interrupt and sequentially resume an unfinished Run; retry delivery and repeat/change a parameter | Separate comparable trials, live steps without flush, unchanged immutable parameters across resume, truthful completion, explicit post-end rejection and no duplicated retry records; an abrupt client loss is not falsely classified as successful completion | REQ-001–005 |
| Publish/attach Cards and snapshots through all three SDKs; sample hardware on supported platforms | Exact input/output references and producing source survive readback; typed and mapping inputs agree; native table rows/schema/Run stamps are queryable and reused across versions; actual files remain Artifacts; portable hardware units/limitations are honest | REQ-003, REQ-006–009 |
| Register a controlled remote MCP through startup and runtime; select it by name and exact version alongside Wyrd tools | No runtime restart; standard MCP authorization and unauthenticated access work against controlled protocol servers; tenant isolation and destination policy hold; name-only pin stays fixed; internal tools use direct dispatch and remote tools preserve standard schemas/content | REQ-010–013 |
| Invoke a registered remote tool with an exact grant, readable catalog metadata alone, another tool/version, and an `All` grant; revoke its source after binding | Exact grants authorize only their pinned UID/tool pair; broad grants cover external tools. Denial and source revocation send no upstream tool request or source content. Permission audits and call records identify the attempted tool, and external call provenance retains its exact Card version | REQ-010, REQ-013 |
| Through the registered external MCP, discover an external experiment/Run, list its files and consume a selected plot and table through the shared content path | Actual image pixels and table cells reach the model; retained citations identify the external server/tool, experiment/Run/file and consumed-content digest, without automatic native tracking/Card import. Denied credentials, unavailable file access and disallowed destinations fail explicitly | REQ-011–016 |
| Inspect mounted, delayed-CI and independently discovered prior results; newer results arrive mid-review | Actual pixels/cells and verified downloaded bytes reach the consumer; citations retain the selected version and producing provenance; unrelated tenant/commit/input cannot substitute | REQ-007, REQ-013–016 |
| Navigate the locked real UI with small/large listing populations and mixed-format selections | Reused loaded data, shared pagination, exact values/displayed counts and continuation; captured statements do not grow per displayed item for the same-sized page; bounded rows/bytes/media, source scan evidence, no eager originals and explicit denied/unavailable/unsupported states | REQ-014–017 |
| Drive defaults, overrides, native/fallback, stop/failure and journal recovery with small test budgets; supply identical ContextUsage results from different adapters and test each adapter’s model-specific calculation | Identical accounting results produce identical shared budget/trigger decisions; calculation fixtures cover the actual outgoing representation; valid continuation or explicit failure, preserved instructions/call groups, charged actual usage and no repeated effects; inspect A → compact → reread A while B finishes | REQ-018–020 |

### Connected smoke: publish, submit, wait, inspect

**REQ-021 — Native review, provider/format inspection and external MLflow smoke.** Through public Python interfaces,
register a review pipeline with one Agent (at most two), record two completed,
read-visible experiment Runs with different tiny plot/table contents at the same
logical paths (publish the downloadable table as an actual CSV/JSON Artifact,
not native log_table), call **`observe.submit`**, and wait through the queued execution
interface. Do not substitute direct Agent invocation or `observe.verify`.

The Agent discovers the latest finished/recording-complete Run, lists outputs and
files, downloads at least one original into `/work`, then opens that file using
the returned workspace path so the test exercises transfer and original-source
mapping. It consumes actual plot media and table cells; direct open may serve the
other Artifact. Prebound plot/table inputs cannot bypass discovery. Its structured
report names the selected Run, a fact available only in the plot, independent
table values/aggregation and source citations.
Assertions check exact facts, selected versions and queued completion. Older
content is a decoy; expected answers are not leaked through prompts or metadata.
Bounded public visibility waits replace arbitrary sleeps or direct database setup.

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
| `log_model` (Python only) | ModelCard or exact Model reference; `role="output"`, `context=None`, existing `version_bump=None`/`save_args=None` where supported | exact Model CardRef |
| `log_data` | DataCard or exact Data reference; same role/context and supported existing declaration options | exact Data CardRef |
| `log_card` | declarable Card or exact reference; same role/context and supported existing declaration options | exact CardRef |
| `set_label` | key/value under existing label validation | `None` |
| `set_labels` | label mapping | `None` |
| `set_description` | string or `None` to clear | `None` |
| `end` | `status="finished"`; terminal values in REQ-002 | RunSummary |

Path omission for a local file/directory uses its basename; for an exact Artifact
it uses the Card name. A directory is one collection with directory-relative file
paths. Publication returns after ordinary upload completion/activation and queues
the Run association; it does not imply analytical visibility. Label updates replace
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
| RunSummary | `run_id`, exact `experiment_ref`, `run_name?`, `parent_run_id?`, `status`, `started_at`, `ended_at?`, `description?`, `labels`, `parameters`, `metrics: list[MetricSummary]`, `source?`, `recording` |
| RunRecord | RunSummary plus `cards: list[RunCardAssociation]`, `hardware: HardwareRecording`, `table_outputs: list[RunTableOutput]` |
| RunTableOutput | logical `name`, resolved `table_uid`, `table_name`, nullable terminal `expected_rows` |
| RunCardAssociation | exact `card`, `role`, `context?`; deduplicated by these values |
| RunArtifact | logical `path`, exact Artifact `card`, server `recorded_at`, `current` |
| MetricPoint / MetricSummary | `name`, finite `value`, `step`, observation `timestamp`, server `recorded_at`; summary selects the latest point under REQ-005 |
| Page[T] | `items`, `next_cursor?`, `recording` |
| PageRequest | `cursor?`, `limit` default 50, maximum 200, subject to resource limits |

`HardwareRecording` exposes enabled state, available measurements and limitations;
limitations project the approved typed producer/measurement/reason/time records
in the storage appendix. These reads describe recorded Run hardware state, not
the reading handle’s local sampler preference. Resuming with hardware disabled
does not hide previously recorded measurements or limitations. Hardware fields
follow the established baseline and required additions below. The `recording` value is `pending|complete`, independent of whether another page
exists. Internal sequence fields retain their approved nonnegative Int64 range;
no public `through_sequence` coordination argument or custom admission receipt
protocol is required. Read visibility remains eventual after final delivery.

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

RunQuery.include_pending defaults to true. Default search includes running/terminal
and pending recording; sort is ended_at
DESC NULLS LAST, then run_id ASC. Explicit started/ended sorts and named metric
sorts require a direction; missing sort values come last and Run ID breaks ties.
Sort-only top-N can include missing values last; a metric predicate excludes them.
Overview explicitly requests started_at descending. Name-only Experiment selection
resolves latest Active once; cursors bind its exact UID, all filters/bounds/sort
and last key. Timestamp keys preserve exact UTC precision, never Float64 conversion.
No cross-request snapshot isolation is promised as live data changes. Latest-finished
selection requests finished/complete explicitly. Cards remain the definition registry.

### Shared hardware and native-output query path

HardwareRecording contains enabled state, measurement names and limitations, not
sample arrays. UI hardware charts and SDK/Query UI consumers read
bifrost.experiments.hardware through the existing authenticated Bifrost query API
and UI server executor, reusing Oracle, typed QueryParam binds, cancellation and
query limits. No new hardware-only endpoint or browser-side tracking store is added.
The chart scopes by selected exact Experiment UID and Run ID; optional
observation bounds and name/producer/scope/resource/unit filters are bound values. Project observation,
value and series dimensions needed for the chart. Read bounded ascending pages
ordered by observed_at, run_sequence, record_ordinal; the next page supplies the
last tuple as a keyset predicate. Keep separate producer/resource series and show
loaded ranges/gaps honestly. A chart interval never changes recording completeness.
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
traffic. Preserve elapsed interval metadata; only derive a rate using that actual
interval. Preserve interface identity for interface-level measurements, and core
identity for per-core measurements. A missing initial baseline is unavailable,
not a zero reading.

The required additions use the same portable sampling owner: process resident
memory in bytes and process disk bytes read/written over the sample interval.
The sampler must identify the producing process/scope and elapsed interval. These
are additions to the inspected baseline, not capabilities already verified there.
They retain the producer/unit/scope/resource metadata in the approved Bifrost
schema. Numerical observations project into its Float64 value field without
encoding a CPU vector as one scalar value or mixing hardware into user metrics.

Sampler interval tuning and private adapter structure remain implementation-owned.
No GPU collection, synthetic host load or OS-specific replacement sampler is
introduced. Source inspection establishes reuse; actual supported-platform
behavior and lifecycle cleanup still need implementation verification.

## Schema appendix: agreed tracking history

`?` means nullable. IDs retain domain validation; timestamps are Timestamp(us, UTC).
All five tables inherit canonical managed fields/shared dimensions once, without
a tenant column. Tracking requires the shared nullable run_id to be populated.

```text
shared dimensions:
  service_name, service_version, deployment_environment: Utf8?
  subject_kind, subject_name, subject_version: Utf8?
managed:
  workload_card_uid, subject_card_uid, run_id: Utf8?
  sub_principal_id, act_principal_id, wyrd_request_id: Utf8
  wyrd_ingested_at: Timestamp(us, UTC)

bifrost.experiments.runs:
  experiment_card_uid, experiment_name, experiment_version: Utf8
  run_sequence: Int64
  run_name, parent_run_id: Utf8?
  status: Utf8
  started_at: Timestamp(us, UTC)
  ended_at: Timestamp(us, UTC)?
  closed_sequence: Int64?
  expected_parameter_count, expected_metric_rows: Int64?
  expected_hardware_rows, expected_association_rows: Int64?
  description: Utf8?
  labels: Variant
  source_repository_uid, source_repository_name, source_repository_version: Utf8?
  source_commit, source_uri: Utf8?
  source_dirty: Boolean?
  hardware_enabled: Boolean
  hardware_limitations: List<Struct<
    producer_id: Utf8?, measurement: Utf8, reason: Utf8,
    observed_at: Timestamp(us, UTC)>>
  table_outputs: List<Struct<name: Utf8, table_uid: Utf8, table_name: Utf8,
    expected_rows: Int64?>>

common child fields (parameters, metrics, hardware, associations):
  experiment_card_uid: Utf8
  run_started_at: Timestamp(us, UTC)
  run_sequence: Int64

bifrost.experiments.parameters:
  + common child fields and inherited managed fields
  name, value_type: Utf8
  value_int: Int64?
  value_float: Float64?
  value_string: Utf8?
  value_bool: Boolean?
  value_json: Variant?

bifrost.experiments.metrics:
  + common child fields and inherited managed fields
  record_ordinal: Int64
  name: Utf8
  value: Float64
  step: Int64
  observed_at: Timestamp(us, UTC)

bifrost.experiments.hardware:
  + common child fields and inherited managed fields
  record_ordinal: Int64
  producer_id, name, unit, scope: Utf8
  value: Float64
  observed_at: Timestamp(us, UTC)
  resource_key: Utf8?
  sample_interval_ms: Int64?

bifrost.experiments.associations:
  + common child fields and inherited managed fields
  record_ordinal: Int64
  card_uid, card_kind, card_name, card_version, role: Utf8
  context, logical_path: Utf8?
```

A Run revision is unique by Experiment/Run/sequence; a fixed parameter by
Experiment/Run/name; other child facts by Experiment/Run/sequence/ordinal within
their table. Joins use experiment_card_uid and run_id after selecting current Run
revisions, not every historical revision. Parameter value_type is int|float|str|
bool|json and exactly its selected slot is present. JSON null remains present
inside Variant; a missing parameter has no row. No integer passes through Float64.
User metric series are Run/name; hardware series additionally distinguish producer,
name, scope, resource and unit. Sequences/ordinals/steps are nonnegative; metric and
hardware values are finite; applicable intervals are positive. Hardware has no
artificial training step. Named Artifact current selection uses greatest accepted
sequence/ordinal per Run/path, preserving prior associations. Resolved descriptors
must agree with exact UIDs. workload_card_uid remains Service-only.

| Table | Partition / canonical time | Physical sort keys, in order |
|---|---|---|
| runs | day(started_at) | experiment_card_uid ASC, started_at DESC, run_id ASC, run_sequence DESC |
| parameters | day(run_started_at) | experiment_card_uid ASC, name ASC, run_id ASC |
| metrics | day(observed_at) | experiment_card_uid ASC, name ASC, run_id ASC, step DESC |
| hardware | day(observed_at) | experiment_card_uid ASC, run_id ASC, producer_id ASC, observed_at ASC |
| associations | day(run_started_at) | experiment_card_uid ASC, run_id ASC, logical_path ASC, run_sequence DESC |

Nullable sort fields use NULLS LAST. Replace generic tracking Bloom defaults with:

- runs: experiment_card_uid, experiment_name, run_id, parent_run_id, source_repository_uid.
- parameters: experiment_card_uid, run_id, name, value_string.
- metrics: experiment_card_uid, run_id, name.
- hardware: experiment_card_uid, run_id, name, producer_id, resource_key.
- associations: experiment_card_uid, run_id, associated_card_uid, card_name, logical_path.

Native datasets add Experiment UID/name/version and internal run_sequence alongside
managed run_id; their base identity Blooms are fixed in REQ-006. User columns and
optional layout use existing supported-type/limit validation. Preserve ordinary
Parquet writer geometry and Bloom policy. Day partitions, within-file clustering,
statistics/Blooms and live bounds are complementary; none implies global ordering,
index lookup or guaranteed pruning without matching predicates. No bucket partition
or writer-tuning subsystem is introduced.

## Owning authority alignment

Applicable owners are [Wyrd Cards, recording and workspaces](../../../architecture/wyrd-design.md),
[Bifrost history and completed objects](../../../architecture/bifrost-design.md),
and [outbound credentials/network policy](../../../architecture/wyrd-security-posture.md#outbound-credentials-and-ssrf-defense).
The owning architecture documents record the previously approved changes and
the approved TASK-003 line revision-8 amendment:

- Update Experiment's authored membership/summary fields to agree with derived
  tracking projections; add tracking and dynamic Artifact inspection contracts.
- Replace Mcp's connection schema, add Agent source selection and its narrow
  name/version selector exception to exact cross-Card references, and add the
  context policy. Other CardRef contracts stay exact.
- Record the approved operator-controlled private-origin exception in security
  authority; retain address screening and metadata/link-local denial.
- Document the simple Run registration/lifecycle and its Bifrost built-in
  projections. Run registration retains exact Experiment identity, status and
  start/end times; analytical history uses the five revision-8 Bifrost tables.
  Finalization drains logging before successful completion. It does not wait for
  analytical visibility or change unrelated asynchronous recording boundaries.
- Record the revision-7 write-coordination/read-projection boundary and terminal
  expected counts in Bifrost's tracking authority, extended by revision 8 for
  separate hardware and native table outputs. Card definition lookup stays with
  PostgreSQL; recorded-result read/search/completeness stays with Bifrost.
- Record native schema registration, protected Run/Experiment stamps, inherited
  identity Blooms and output bindings/counts. UI/API hardware and dataset reads
  reuse the existing authenticated Bifrost query path.
- Align shared Card file listing/hydration/preview/download metadata with Bifrost
  object truth; keep PostgreSQL registry/upload coordination separate and retain
  existing authorization, path validation and object-storage readers.

The multi-writer PostgreSQL admission/fingerprint/replay-ledger proposal is
withdrawn. No additional design decision for that subsystem is required.
Ordinary parameter validation, retry handling and post-end rejection remain
required by REQ-004. The locked Int64 sequence columns remain internal ordering
and completeness metadata, without the earlier public u64 receipt/end protocol.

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
