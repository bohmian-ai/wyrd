---
id: SPEC-verification-agent-evidence-context
revision: 7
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

Revision 6 is approved for task decomposition by the maintainer’s instruction to
`wyrd-plan` on 2026-11-20. The eight tasks implement this single contract; they do
not add requirements. The rejected multi-writer admission-ledger proposal remains
outside scope.

Revision 7 is approved by the maintainer's TASK-003 remediation instruction on
2026-11-21. It retains `wyrd.experiment_runs` for write coordination, assigns all
recorded-result reads and search to Bifrost, and adds terminal expected counts to
the existing Run history table. It supersedes only those portions of revision 6;
unaffected task assignments and requirements carry forward. This approval is a
contract revision, not evidence that the candidate implements it.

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
Bifrost tools remain the path for large registered analytical tables.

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
`Parameter(name, value)` and `Metric(name, value, step=0, timestamp=None,
model=None, data=None)` records. Singular Python logging accepts a record or field
dictionary; plural logging accepts sequences of either or name/value mappings.
Metric mapping inputs may share step/timestamp/model/data options; explicit record
sequences reject competing batch options. TypeScript accepts equivalent typed
objects and mappings; Rust uses typed records. All forms use shared validation:
finite metric values, nonnegative Int64 steps, timezone-aware timestamps and
exact matching-kind Model/Data references associated with the Run, including an
association queued earlier on the same handle. A caller can log a Data Card and
immediately use its returned reference in a metric without waiting for read
visibility. Missing observation timestamps are captured when logging, not when
delivery completes.
Parameters preserve the existing scalar/JSON value contract and signed-64-bit
integers without rounding; TypeScript uses bigint where necessary. Unknown record
fields and invalid references/values fail before enqueueing.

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
series. A user series is metric name plus exact Model/Data context; hardware
series additionally preserve producer, scope, resource and unit dimensions.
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
rollback deletion. `log_table` publishes an Artifact, not a Bifrost table: its
portable value has ordered unique columns and equal-width rows of JSON scalars,
with null cells and no nonfinite numbers. Python may adapt supported dataframes;
portable plot inputs are PNG/JPEG bytes or files, with Python Matplotlib figure
adaptation when installed. Unsupported framework objects require explicit
conversion. Reads can select current outputs or their history.

**REQ-007 — Find and correlate results.** Expose `get_run`, `search_runs`,
`get_metric_history`, `list_artifacts`, and artifact download conveniences through
the tracking client. Read-only Run records never implicitly open writers. Searches
support Experiment and lifecycle filters, exact Model/Data association filters
with optional role/context, label and parameter equality, finite metric predicates
(`eq|ne|lt|le|gt|ge`) with optional Model/Data context, parent Run and exact
producing-repository/commit filters. Filters combine with AND. Results use bounded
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
without mutating the Experiment definition. Preserve exact Data/Model context
when comparing metrics. Ambiguous or absent provenance cannot become a claim that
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

**REQ-009 — Tracking storage ownership.** Exactly four new tenant-local built-in
analytical tables hold accepted history: `bifrost.experiments.runs`, `parameters`,
`metrics`, and `associations`. Use the field/type/nullability definitions in the
schema appendix below. Lifecycle revisions are append-only; highest accepted
Run sequence gives recorded current state. User and hardware observations share
the metrics table without a duplicate telemetry mirror. Associations reference
existing Cards/manifests; original and derived files stay in object storage.
No per-Run analytical table, PostgreSQL analytical-history copy or separate
Experiment definition registry is introduced.

The maintainer-approved `wyrd.experiment_runs` table coordinates Run writes:
registration/start identity, exact Experiment and parent, lifecycle transitions,
parameter validation, association validation, retry identity and accepted-record
counts. It may retain the current state needed to validate writes and construct
history revisions. It is not a source for recorded-result search, displayed Run
metadata or read completeness; no recorded-result read depends on its row.

Terminal Run revisions carry `expected_parameter_count`, `expected_metric_rows`
and `expected_association_rows` with the existing `closed_sequence`. Values come
from the same accepted terminal coordination snapshot and remain unchanged on
same-status end replay. They count distinct immutable parameter names, all metric
observation rows (including repeated samples and hardware), and all accepted
association rows, respectively; they do not count latest summaries or only current
outputs. Running revisions leave these totals null; terminal revisions require
all three nonnegative Int64 values, including zero for empty recordings.

Bifrost establishes complete recording only from a visible terminal revision and
matching visible counts for that exact Experiment/Run through its closed sequence.
Missing/inconsistent completion evidence remains pending; it cannot satisfy a
complete-only search. Complete-only filtering occurs before result ordering/page
selection. This schema change follows Bifrost's creation-only built-in policy:
affected warehouses are rebuilt, without a schema migration, backfill or alias.

Existing `bifrost.storage.objects` remains the durable completed-object inventory.
PostgreSQL coordinates ordinary Card registration, upload sessions and declared
manifests; Card listing/hydration/downloads continue serving completed declared
files from that manifest, rather than querying Bifrost inventory. This change
neither replaces that authority nor authorizes additional tracking SQL tables
beyond the explicitly retained Run write-coordination table.

### Select internal and external tool catalogs

**REQ-010 — Source selection.** Agent `tool_sources` selects catalogs alongside
optional existing `tool_names`; do not add a second `tools` field. Selections form
a deduplicated union; true qualified-name collisions fail. The public forms are
`ToolSource.wyrd()` and `ToolSource.mcp(name, version=None)`, with optional exact
name narrowing, projected consistently in SDKs and tagged YAML. An omitted MCP
version resolves latest Active within the tenant once at invocation start.
Retain the exact selected Card and discovered tool definitions through that
invocation/recovery; additions become available on later invocations. Selection
grants no permission. Context-dependent workspace tools bind only to the current
invocation's accepted authority and workspace.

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
| Publish/attach Cards and snapshots through all three SDKs; sample hardware on supported platforms | Exact input/output references and producing source survive readback; typed and mapping inputs agree; table remains an Artifact; portable hardware units/limitations are honest | REQ-003, REQ-006–009 |
| Register a controlled remote MCP through startup and runtime; select it by name and exact version alongside Wyrd tools | No runtime restart; standard MCP authorization and unauthenticated access work against controlled protocol servers; tenant isolation and destination policy hold; name-only pin stays fixed; internal tools use direct dispatch and remote tools preserve standard schemas/content | REQ-010–013 |
| Through the registered external MCP, discover an external experiment/Run, list its files and consume a selected plot and table through the shared content path | Actual image pixels and table cells reach the model; retained citations identify the external server/tool, experiment/Run/file and consumed-content digest, without automatic native tracking/Card import. Denied credentials, unavailable file access and disallowed destinations fail explicitly | REQ-011–016 |
| Inspect mounted, delayed-CI and independently discovered prior results; newer results arrive mid-review | Actual pixels/cells and verified downloaded bytes reach the consumer; citations retain the selected version and producing provenance; unrelated tenant/commit/input cannot substitute | REQ-007, REQ-013–016 |
| Open large/mixed-format selections and navigate the real UI | Bounded rows/pages/media and continuation; no eager originals; explicit unsupported/denied/over-limit results; approved selection, preview and chart interactions | REQ-014–017 |
| Drive defaults, overrides, native/fallback, stop/failure and journal recovery with small test budgets; supply identical ContextUsage results from different adapters and test each adapter’s model-specific calculation | Identical accounting results produce identical shared budget/trigger decisions; calculation fixtures cover the actual outgoing representation; valid continuation or explicit failure, preserved instructions/call groups, charged actual usage and no repeated effects; inspect A → compact → reread A while B finishes | REQ-018–020 |

### Connected smoke: publish, submit, wait, inspect

**REQ-021 — One runnable journey in two modes.** Through public Python interfaces,
register a review pipeline with one Agent (at most two), record two completed,
read-visible experiment Runs with different tiny plot/table contents at the same
logical paths, call **`observe.submit`**, and wait through the queued execution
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

## Public tracking interface appendix

This appendix completes REQ-001–008 under the single-writer lifecycle. Python
names are snake_case, TypeScript methods/options are camelCase, and wire fields remain snake_case. Shared typed records are projected
as Python PyO3 classes and TypeScript value wrappers, with the input conveniences
in REQ-003. No separate wrapper-owned recording engine is introduced.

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
| `log_metrics` | sequence of metric records/field dictionaries, or name/value mapping; mapping-only `step=0`, `timestamp=None`, `model=None`, `data=None` | `None` |
| `log_parameter` | `Parameter | ParameterInput` | `None` |
| `log_parameters` | sequence of parameter records/field dictionaries, or name/value mapping | `None` |
| `log_artifact` | file/directory PathLike or exact Artifact CardRef; `path=None` | exact Artifact CardRef |
| `log_plot` | rendered image bytes/file or supported Python figure; required `path` | exact Artifact CardRef |
| `log_table` | portable TableData or supported Python dataframe; required `.json` `path` | exact Artifact CardRef |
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
| `get_metric_history` | RunId, metric name, optional exact Model/Data context and PageRequest | Page[MetricPoint] |
| `list_artifacts` | RunId, `path=""`, `history=False`, PageRequest | Page[RunArtifact] |
| `download_artifact` | RunId, logical path, destination; optional exact Artifact reference for an earlier snapshot | existing DownloadOutcome |

Read shapes carry the following fields; `?` means optional/nullable. Metric history
and file inventories remain separate bounded pages, rather than unbounded fields
on RunRecord.

| Type | Fields |
|---|---|
| RunSummary | `run_id`, exact `experiment_ref`, `run_name?`, `parent_run_id?`, `status`, `started_at`, `ended_at?`, `description?`, `labels`, `parameters`, `metrics: list[MetricSummary]`, `source?`, `recording` |
| RunRecord | RunSummary plus `cards: list[RunCardAssociation]`, `hardware: HardwareRecording` |
| RunCardAssociation | exact `card`, `role`, `context?`; deduplicated by these values |
| RunArtifact | logical `path`, exact Artifact `card`, server `recorded_at`, `current` |
| MetricPoint / MetricSummary | `name`, finite `value`, `step`, observation `timestamp`, server `recorded_at`, exact `model?`/`data?`; summary selects the latest point under REQ-005 |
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

RunQuery supplies the filters in REQ-007, `include_pending=True`, sort and
cursor/limit. Default statuses include active and terminal Runs; the default sort
is `ended_at` descending, then RunId, with missing values last. Explicit sort
supports started/ended time ascending/descending or metric name/Model/Data context
and direction, with RunId as stable tie-breaker. An unqualified metric predicate
matches any context of that metric; absent metrics never satisfy `ne` either.
A name-based Experiment selector resolves once per query/cursor. Latest-finished
selection explicitly filters `finished` and excludes pending recording; default
search remains suitable for live progress. Definition declaration/list/read stays
with Cards; comparison uses these query projections, without a second registry or
opaque comparison service.

### Hardware fields and sampling reuse

Reuse the established sample field names and meanings from OpsML's inspected
`HardwareMetrics`, `CPUMetrics`, `MemoryMetrics` and `NetworkRates`. Adapt the
portable sampler and background publication to Wyrd's existing shared-client
lifecycle; do not introduce another hardware collection framework. This is source
reuse, not a legacy package dependency or compatibility API. Wyrd names its own
public types and projects measurements into REQ-009's existing metrics table.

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
changing the four-table schema or encoding a CPU vector as one scalar value.

Sampler interval tuning and private adapter structure remain implementation-owned.
No GPU collection, synthetic host load or OS-specific replacement sampler is
introduced. Source inspection establishes reuse; actual supported-platform
behavior and lifecycle cleanup still need implementation verification.

## Schema appendix: agreed tracking history

These definitions carry forward the approved storage schema without adding a
second storage owner. `?` means nullable; identity strings retain existing domain
validation. All timestamps are `Timestamp(us, UTC)`. All tables inherit the
canonical managed fields and shared dimensions once, with no analytical tenant
column. Tracking requires the shared nullable `run_id` to be populated.

```text
shared dimensions:
  service_name, service_version, deployment_environment: Utf8?
  subject_kind, subject_name, subject_version: Utf8?
managed:
  workload_card_uid, subject_card_uid, run_id: Utf8?
  sub_principal_id, act_principal_id, wyrd_request_id: Utf8
  wyrd_ingested_at: Timestamp(us, UTC)

bifrost.experiments.runs:
  experiment_card_uid: Utf8
  run_sequence: Int64
  run_name, parent_run_id: Utf8?
  status: Utf8
  started_at: Timestamp(us, UTC)
  ended_at: Timestamp(us, UTC)?
  closed_sequence: Int64?
  expected_parameter_count: Int64?
  expected_metric_rows: Int64?
  expected_association_rows: Int64?
  description: Utf8?
  labels: Variant
  source_repository_uid, source_commit, source_uri: Utf8?
  source_dirty: Boolean?
  hardware_enabled: Boolean
  hardware_limitations: List<Struct<
    producer_id: Utf8?, measurement: Utf8, reason: Utf8,
    observed_at: Timestamp(us, UTC)>>

bifrost.experiments.parameters:
  experiment_card_uid: Utf8
  run_sequence: Int64
  name: Utf8
  value: Variant

bifrost.experiments.metrics:
  experiment_card_uid: Utf8
  run_sequence, record_ordinal: Int64
  name: Utf8
  value: Float64
  step: Int64
  observed_at: Timestamp(us, UTC)
  model_card_uid, data_card_uid, producer_id, unit, scope: Utf8?
  sample_interval_ms: Int64?
  resource_key: Utf8?

bifrost.experiments.associations:
  experiment_card_uid: Utf8
  run_sequence, record_ordinal: Int64
  card_uid, card_kind, role: Utf8
  context, logical_path: Utf8?
```

Sequences and ordinals are nonnegative; metrics are finite; sampling intervals,
when present, are positive. Hardware validation requires applicable producer,
scope, unit, interval and resource fields although user metrics may omit them.
Variant preserves typed JSON null, not an opaque JSON string. `workload_card_uid`
remains Service-only; Experiment identity has its own field. Physical layout and
performance tuning remain implementation-owned.

## Owning authority alignment

Applicable owners are [Wyrd Cards, recording and workspaces](../../../architecture/wyrd-design.md),
[Bifrost history and completed objects](../../../architecture/bifrost-design.md),
and [outbound credentials/network policy](../../../architecture/wyrd-security-posture.md#outbound-credentials-and-ssrf-defense).
The owning architecture documents now record the approved changes:

- Update Experiment's authored membership/summary fields to agree with derived
  tracking projections; add tracking and dynamic Artifact inspection contracts.
- Replace Mcp's connection schema, add Agent source selection and its narrow
  name/version selector exception to exact cross-Card references, and add the
  context policy. Other CardRef contracts stay exact.
- Record the approved operator-controlled private-origin exception in security
  authority; retain address screening and metadata/link-local denial.
- Document the simple Run registration/lifecycle and its Bifrost built-in
  projections. Run registration retains exact Experiment identity, status and
  start/end times; analytical history stays in the four approved Bifrost tables.
  Finalization drains logging before successful completion. It does not wait for
  analytical visibility or change unrelated asynchronous recording boundaries.
- Record the revision-7 write-coordination/read-projection boundary and terminal
  expected counts in Bifrost's tracking authority. Card definition lookup stays
  with PostgreSQL; recorded-result read/search/completeness stays with Bifrost.

The multi-writer PostgreSQL admission/fingerprint/replay-ledger proposal is
withdrawn. No additional design decision for that subsystem is required.
Ordinary parameter validation, retry handling and post-end rejection remain
required by REQ-004. The locked Int64 sequence columns remain internal ordering
and completeness metadata, without the earlier public u64 receipt/end protocol.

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

- Revision 7: maintainer-approved TASK-003 remediation retains the PostgreSQL
  Run table solely for write coordination. Bifrost owns recorded-result reads,
  discovery, filtering, completeness, ranking and pagination; terminal Run
  revisions retain the three expected counts needed to prove completeness there.
  The built-in change uses the existing creation-only warehouse policy. Full
  recording/search journeys and a server-tier coordination-row independence
  scenario verify the boundary. Existing findings and TDD history are preserved.

Approval records the agreed contract, not implementation evidence. The task packet
contains the proposed execution scenarios; no production change, migration or
provider verification has been performed during planning.
