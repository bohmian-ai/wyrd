# Observable design scenarios

Status: journeys/scenarios approved by the maintainer; not a specification, task packet or executed verification. They express the agreed user journeys and clarify what observation establishes success. Exact test decomposition belongs to later planning.

## #1: publish, discover and inspect experiment outputs

| Scenario | User journey and observable outcome |
|---|---|
| Record and compare trials | A scientist opens two Runs in one Experiment through the first-class SDKs, records typed/dictionary parameters and step metrics, associates exact input/output Cards and publishes plots/tables. While a Run is active, reads and the approved UI show advancing steps without flush or end. Finishing records a terminal state and complete data becomes queryable. Both trials remain separately retrievable/comparable with the same producing provenance. |
| Search and compare through optional filters | The scientist supplies or omits independent Run-date and metric-observation bounds, filters native parameters/Run associations, compares selected Runs by named metrics and requests top results with an explicit direction. Equivalent API and direct-SQL requests select the same population; UI date presets are explicit inputs. Missing metric values remain missing, obsolete observations do not satisfy latest-value filters, and chart windows never truncate completeness counts. These cases are covered by the approved spec's REQ-007 and recorded-result read contract. |
| Inspect mounted Artifacts | An Agent is given an existing exact Artifact mount. It lists files, opens a plot and reads selected prediction columns/rows. Its outgoing model request actually contains the selected image pixels and table values, and its result can cite those exact source locations. Reading metadata or receiving a path alone does not establish visual inspection. |
| Discover and download independently of a PR | A later PR references a Model whose experiments were produced earlier. The Agent finds a related completed Run, lists its Artifact files, downloads a selected file into /work and opens it. The downloaded digest matches the selected file; the judgment retains both the reviewed PR identity and the earlier producing Run/commit. No matching experiment or insufficient provenance is reported honestly rather than fabricated as candidate-code validation. |
| Consume newly published CI output | Review starts before its declared deferred plot/table input is available. Existing independent work can proceed; the waiting consumer resumes when the matching CI publication arrives and inspects that exact version. Another tenant, commit or input publication cannot replace it; timeout/conflict remain observable failures under existing rules. |
| Bound large and mixed-format inspection | An Artifact contains a large table, large image and multipage PDF/TIFF. Listing does not download originals. A table selection returns bounded actual cells and continuation; image/page selection delivers the requested representation with source locations and limitations. Following continuation reads the next selected portion without changing versions. An over-limit explicit full download is refused even if a bounded open succeeds. Unsupported format/model vision is explicit, never reported as successful inspection. |
| Keep selection stable while new results arrive | The Agent resolves latest completed Run A and opens a file. Run B finishes, or another Artifact version is published, before the next read. Continued reads still name A and the selected file version. A new explicit discovery may select B separately. Another tenant's records/bytes remain unreadable; tool grants alone do not bypass source permissions. |
| Query a user's MLflow | Through operator-configured external MCP tools (MLflow example), the Agent searches external experiments/Runs, reads metric history, lists files and inspects selected image/table bytes. Results retain external IDs and consumed-content digests without automatic Card/history import. Bad credentials, unavailable artifact storage and disallowed destinations produce usable limitations/errors. Standard MCP authorization and operator-controlled egress policy apply; no MLflow-specific server connector is implied. |

Tracking failure coverage stays part of the same journey: interrupted work resumes the same unfinished Run, terminal Runs refuse writes/resume, same-value parameter retries succeed, conflicting parameters are rejected, and an exception during training remains observable through managed cleanup. Repeat normal workflows on Rust/Python/TypeScript where supported, including Python-only log_model, and run the portable hardware journey on all three supported platforms without synthetic host load. Hardware results identify producer/scope/units; missing measurements are unavailable, not zero.

## #2: bound active context and continue after compaction

| Scenario | User journey and observable outcome |
|---|---|
| Apply defaults and author overrides | Author/load an Agent without overrides and observe max_context_tokens=300000, context_overflow=compact and compact_at_percent=90 on the public surfaces. An explicitly smaller test budget and different trigger take effect through each supported wrapper. Invalid limits/percentages or impossible reserves fail clearly. For a bounded normal request, no needless compaction call is made. |
| Continue using native compaction | A tool-using Agent grows past its configured safe trigger on a route supporting native compaction. A compaction event records before/after accounting and the Agent continues from the returned native state with the same task and valid tool-call/result structure. The next admitted request respects the configured budget under the declared accounting contract; opaque native state is preserved as required by its provider. |
| Continue using summary fallback | The same journey uses a route without native compaction. A bounded same-model summarization call retains original authoritative instructions, current task, recent complete exchanges, findings/uncertainties and exact Artifact references. Replacement happens only after successful validation/recount; the Agent continues and can reopen the selected original plot/table. Tools are disabled during the summarization request. |
| Honor stop and compaction failures | With context_overflow=stop the Agent reaches the limit and receives an explicit context failure without a summarization call. With compact enabled, a failed or ineffective summary, oversized immutable input/tool content, or unsupported token accounting cannot cause an over-budget normal call or fabricated successful judgment. Existing bounded transient retries are distinguished from repeatedly compacting without progress. |
| Resume without repeating completed work | After compaction, resume using the configured journal/session/capture policy. The Agent retains the same task/selected sources and can reread retained content without replaying completed side-effecting tools. Compaction time and usage remain charged; permissions, iteration allowances and deadlines do not reset. Retention restrictions remain explicit rather than promising recovery of bytes never retained. |

## Connected #1 + #2 scenario

A reviewer discovers Run A, sees its ROC plot and a prediction-table page, then performs enough further permitted work to compact. Meanwhile Run B finishes. After compaction/resume, the reviewer reopens A's retained plot and reads the next table page, then returns its declared response with citations to A. Observe both actual media delivery before/after compaction and stable original identities; no retarget to B and no replay of completed tools. This proves that Artifact inspection and context management work together, rather than only in separate tests.

## How these outcomes become trustworthy evidence

Use real SDK → WyrdTestServer/repository Postgres → shared server/Bifrost/storage read paths for user journeys; include MCP/HTTP/CLI surfaces where shipped. Provider protocol fixtures establish exact media/request structure, accounting and failure paths deterministically. A small known visual/table fixture exercised against an actual supported provider complements those checks; do not make an exact free-form verdict the sole proof that the tool delivered the right content. External MLflow compatibility needs a controlled HTTP fixture plus a real supported-server journey. Observe the actual bounded IO/selected bytes on large-file cases, not merely a small DOM or short response. Reuse existing lifecycle, custody, authorization and provider test owners; do not add a test framework or crash hooks merely to express these outcomes.

## Settled boundaries and handoff

The single-writer Run lifecycle, standard external MCP startup/runtime registration,
source selection, resource bounds and common Skald accounting are settled in spec
revision 7 and carried into approved revision 10. The approved contract and
owning architecture record the agreed tracking replacement, inherited identity
Blooms, shared hardware sample reads and parent authorization alignment. The
remaining handoffs have no outstanding draft-revision approval prerequisite.
These scenarios guide the eight task acceptance lists; private reader,
provider calculation and physical tuning decisions belong to implementation.
No runtime evidence is claimed by this design document.

## Maintainer-required executable review smoke

The maintainer approved the journeys above and requires a runnable smoke patterned after sdks/wyrd-sdk-python/tests/smoke/test_verification_providers.py. This is an additional accepted verification outcome, not authorization to implement before spec/tasks.

### Additional independent MLflow live journey

Revision 11 adds TASK-008 scenario 5 at the maintainer's request. Provision real
MLflow and an existing compatible external Streamable HTTP MCP server; record
a small experiment with known metrics and a plot through MLflow's SDK; declare
the endpoint in Wyrd as a versioned Mcp Card; then submit an Agent-backed Verifier
that discovers the external Run, queries metrics and consumes the actual plot.
Assert exact metric and visual facts, source citations and queued completion
through real gpt-6-luna. No native Run import, direct Agent-side MLflow shortcut
or fixture-only remote server can substitute. Its own explicit live selector and
service setup keep it out of integration/default/generic provider smoke suites.
Record the real MCP server's pinned version, transport and artifact capabilities
before paid execution; the registration example is not proof of compatibility
with an actual MLflow deployment. Setup, credential and unsupported-content
failures are explicit, and live execution is never claimed when unperformed.

### Shared user journey in both modes

1. User registers one review pipeline with one Agent (two maximum allowed by the maintainer; recommend one) using the normal public Python authoring/declaration workflow. The Agent has only the selected Experiment/Artifact read tools and a compact structured report contract.
2. User records two completed Runs in the same Experiment through the agreed tracking SDK. Each publishes a small plot and table with the same logical paths but different contents. Wait for declared completed/read-visible eligibility through bounded public reads before submitting, without arbitrary sleeps or direct database mutation.
3. User opens the normal observed subject Run, calls observe.submit for the registered review pipeline with the Experiment selector, then waits on the returned queued execution through the public execution interface. This must exercise queued submission, not substitute observe.verify or invoke an Agent directly. The experiment tracking Run and observed application Run are distinct identities with their own correlations.
4. The pipeline Agent discovers the latest completed experiment Run, lists its Artifact outputs/files, downloads at least one selected original into /work, opens the plot as actual image content and reads actual table cells using the declared tools. No prebound plot/table bypasses discovery. A small download followed by open from the returned workspace path exercises transfer and original-source mapping; direct open may be used for the other Artifact.
5. The Agent returns a structured report containing the selected experiment Run ID, specific information read only from the image, specific table values/aggregation, and source references. Deterministic test assertions validate exact results and selected versions, not merely verdict=passed or tool-call presence. The expected answers are not put in instructions, input text, names, metadata, experiment metrics, table alt text or a second duplicate source.
6. Inspect the normal execution result/details and recording paths after bounded visibility waits. Assert correct latest selection, both consumed source versions/locations, queued completion and exact reported facts. Older Run content is a decoy so using stale results fails visibly.

### Suggested small fixture and answer contract

Concrete values are illustrative fixture proposals, not new production requirements. Use a legible small raster bar chart with three named bars and printed integer values, for example north=17, south=43, east=29. Ask which category is largest and its value, without giving those answers in the prompt. Independently publish a three-row table with segment/count values oak=12, pine=7, birch=19; ask for pine's count and the total count. The answer contract might be {selected_run_id, plot_max_category, plot_max_value, table_selected_count, table_total, citations}. Expected answers 43/south and 7/38 stay in the test's assertions; older Run artifacts use different values. The plot's answers are not inferable from the table and vice versa. Clear chart labels avoid making visual ambiguity the test's primary challenge. Use existing fixture/render tooling; no new chart dependency is earned merely to create this fixture.

### Credential-free smoke mode

Reuse WyrdTestServer, real repository Postgres/Bifrost/storage and the gateway deployment path with the existing native provider mock. No operator/provider credentials are required, even if present in the shell; credentials alone must never activate live mode. The local scripted provider drives the tool sequence and returns the fixture's structured report only after validating the actual request/result content and identities. Request inspection establishes plot media delivery (decoded bytes/digest or equivalent selected representation), table values, tool continuity and source selection. Report this as deterministic plumbing/contract verification, not proof that a mock model visually understood the plot. Reuse or minimally extend existing provider fixture behavior rather than introducing another fake tracking/storage implementation.

### Opt-in live mode for the native Experiment journey

Run the same user journey/assertions against OpenAI gpt-6-luna only, through the real managed-credential/gateway deployment. Existing smoke conftest MODELS currently sets openai=gpt-6-luna; the new live lane must not accidentally sweep every provider or honor a model override that silently selects a more expensive model. It needs only a configured OpenAI credential, no Anthropic/Gemini/Jev keys. Explicit live selection with a missing OpenAI credential fails setup clearly. No credentials are printed or included in reports. Live enablement follows existing explicit smoke mode, rather than automatic selection by key presence.

This mode establishes actual image/table interpretation using exact content assertions. Do not rerun until it happens to pass; a wrong structured answer fails with compact diagnostics sufficient to distinguish selection, delivery and interpretation failures. Provider protocol fixtures remain the deterministic coverage for failure cases and detailed call structure.

### Live cost controls for the native Experiment journey

Use one Agent, one submitted review, two tiny completed tracking Runs, one small readable image/table per Run and no model calls while recording experiments. Prompt requests only the small answer contract; no narrative review, second LLM judge, provider parameterization or training/model registration workload. Apply bounded iterations/tool calls, small output limits and the lowest supported reasoning effort appropriate to this tool/vision task. Exact numeric ceilings should be set from a successful measured run during implementation, not guessed as evidence here. Capture aggregate provider requests, input/output tokens including reported reasoning usage, and elapsed time in the smoke result so cost regressions are visible. The explicitly selected live lane runs only this case and uses existing bounded transport retries; it never repeats an entire paid journey automatically for success.

Do not inflate this live smoke to 300K input or force an additional compaction solely to cover #2. Existing approved native/fallback/stop/resume scenarios should exercise small author-configured budgets and protocol fixtures separately; the live smoke requested here primarily proves the #1 queued discover/download/consume journey at low cost. Future live compaction coverage would need an explicit cost/coverage decision rather than silently enlarging this test.

### Existing pattern inspected

- sdks/wyrd-sdk-python/tests/smoke/test_verification_providers.py declares a Service/Verifier and judges through the gateway; its OpenAI case reads a mounted policy and asserts a specific citation. It currently calls observe.verify, so the new submit/wait journey is an intentional additional coverage path.
- sdks/wyrd-sdk-python/tests/smoke/conftest.py provider_client defaults to native provider mocks; WYRD_SMOKE_LIVE=1 alone enables live mode. Its existing live fixture requires the full provider sweep; narrow setup for this case must require OpenAI only without weakening that existing test.
- mise.toml test:verification:smoke runs the credential-free provider case under repository Postgres. test:gateway:smoke:live currently sweeps tests/smoke. The new dedicated owning tasks/selection should follow that lifecycle while avoiding an all-provider paid run for this case. Commands must be delivered when implemented; no nonexistent task is represented as runnable now.

No smoke implementation or live provider call was performed to record this design.

## Provider/format Artifact smoke extension (2026-11-26)

The preceding OpenAI-only, one-Agent and no-provider-parameterization restrictions
apply to the native Experiment journey. The separate matrix in
[TASK-008 scenarios 6–8](../tasks/TASK-008-experiment-review-smoke.md) uploads
every supported Artifact format and uses four Agent checks per Verifier across
Chat, Responses, Anthropic and Gemini request dialects. Exercise each supported
read kind through upload → discover/list → download → workspace open → captured
request → content-derived answer and citation. Run the same assertions offline
and under dedicated live selection. Query correlated Bifrost tool records/spans
and gateway request/response payloads, resolving retained binary references to
verify delivered media. Reuse existing capture and resource owners. REQ-021 owns
scope, cost controls and per-case outcomes; no live execution occurred while
recording this extension.

## Approved external MCP registration extension

Both operator server.toml registration and user runtime Mcp Card registration must make an external Streamable HTTP MCP usable through the same resolver and Agent.tool_sources/tool_names. A user can declare the Card and invoke a permitted discovered tool without restarting Wyrd. Exercise both entry points against a controlled remote MCP fixture, preserving existing tenant permissions, standard MCP authorization and secure server-side credentials and typed tool results. This extends the agreed external-tool journey and does not approve the separate tracking-admission proposal.
