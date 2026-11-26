# TASK-007 independent behavior review

Subject: TASK-007, first review; base 64c0668ab; candidate 1e377e7a122854d28e9b36ad6c892b3c89adaeb8; approved SPEC-wyrd-ui-refresh revision 4. Source remained immutable during this review. Inspected the direct cumulative diff, including shared RecordTable and SDK/protocol consumers.

Scope: assigned requirements and scenario coverage, Query workbench/UI and approved mock, wire/client projections, applicable repository rules, assertions and evidence. Oracle execution capture, history authorization/retention and the independent production query-count audit are assigned separately to domain review.

Authority read: root and SDK/docs AGENTS.md; revised wyrd-task-review and TESTING.md, changes/implementation-execution.md and changes/spec-driven-development.md from the maintainer's wyrd-ui-refresh checkout; approved spec; original task and evidence; implementation-plan.md including current rulings/hard rules; maintainer-style, Rust/error/agent-surface guides; wyrd-ui skill; architecture authority map, Bifrost terminal/profile contract and security retained-data visibility. Older per-scenario TDD mechanics are superseded. No historical RED finding is proposed.

## Navigation and behavioral assessment

The Query page delegates to Workbench. Query URL/form parsing and read planning live in query-host.ts; the route executes them through nodeExecutor and the TypeScript Bifrost SDK. Workbench composes SchemaBrowser, SqlEditor, ChartBuilder, ProfileView and the package RecordTable. Profile layout/formatting/ranking lives in query-profile.ts. Typed Rust contracts in wyrd-spec feed protobuf conversion, JSON result projection, Rust/TypeScript/Python clients and MCP. UI assertions reside in ui-pages.test.ts and the real-server ui-pages.integration.test.ts; language profile journeys are in the existing SDK Bifrost test files.

REQ-001 / S05a: responsive schema disclosure, keyboard editor resizing, token/mode styling and contained regions have source coverage in Workbench/SchemaBrowser/SqlEditor; browser assertions at ui-pages.integration.test.ts:4624–4647 and 4650 onward cover narrow keyboard operation and ten width/mode combinations. The supplied task records an actual side-by-side comparison. Compared mock Query.svelte layout/controls/labels and production composition; accepted midpoint differences were excluded. B3 below is an additional behavioral difference.

REQ-006 / S03a: real browser coverage at ui-pages.integration.test.ts:4514 onward checks authorized schema/envelope, range binds, a real bounded profiled run, tenant separation, Results headers, CSV content, Chart/Details/Profile visibility and edited SQL execution. ui-pages.test.ts:1718 onward checks load/run operation counts, malformed form refusal, terminal/request details, column grouping and no extra reads for view/node selection. These tests do not exercise B1–B3. S03a cancellation proof is inadequate as described in B4. Filtering only already-described columns is accepted by the maintainer.

REQ-006 / S03b: UNRESOLVED dependency, explicitly awaiting TASK-003's real shared save APIs and structured Service population handoff. This is not a TASK-007 defect and must be checked after integration. History list remains disabled under its accepted ruling; request-identity profile reopen is implemented.

REQ-025 / S01a–b, S02a: typed request opt-in and terminal document are present in wyrd-spec, protobuf conversion and JSON projection. Rust facade sql_profiled/profile, Python sql(profile=True)/profile and terminal getter, TypeScript stream(profile:true)/profile and MCP query/query_profile provide connected projections. Inspected Python test_profiled_sql_reports_and_reopens_its_own_execution, TypeScript profiled stream test, MCP/discovery changes and terminal conversion. They assert opt-out, real execution facts, redacted binds, retained equality, stranger denial and missing IDs. Task records focused passing distributed/Rust/Python/TypeScript/MCP execution and generated/type checks. Deeper execution/retention validation belongs to domain review.

REQ-026 / S04a–b, S05b: graph pan/zoom/fit/select and actual row-flow labels are implemented in ProfileView; query-profile.ts ranks only reported actual compute, labels summed versus wall time, and keeps absent metrics unknown. Unit/component assertions at ui-pages.test.ts:1781 onward cover graph identities, ranking, unknown statistics, measured insights and partial coverage; browser assertions at ui-pages.integration.test.ts:4565 onward exercise the real terminal profile and reopen without rerun. Missing, denied and failed profile states are separately asserted at ui-pages.test.ts:1815 onward. Source permission/recording-loss semantics are assigned to domain review. Physical expiry in S02b remains a TASK-009 dependency, not a finding.

REQ-030: source/projection updates cover the shared typed request/terminal/error schema, generated TypeScript, Python authored public stubs/exports, MCP catalog and the owning Bifrost/security architecture. The all-seven envelope grouping is server-projected from MANAGED_COLUMNS and reaches SDK/browser/MCP assertions. TASK-004 exact-text RecordTable updates preserve authored headings, no canonical status/error/time behavior, sorting and WyrdView semantics; the shared table treatment has an explicit maintainer ruling. No additional scope or product authority is proposed.

## Proposed findings

### B1 — INCORRECT: newly authored binds cannot be entered as numeric or boolean values

Authority: REQ-006 explicitly requires editing SQL and typed binds. Location: src/lib/query/Workbench.svelte:61–62, 96–108 and bind input at 251–265 under crates/wyrd/wyrd-server/wyrd-ui.

Starting conditions/trigger: author SQL containing a new placeholder beyond the example's existing binds, for example SELECT CAST($3 AS BOOLEAN), and enter true into Bind $3. A new bind starts null. editBind parses numbers only when the previous value was already numeric and booleans only when already boolean; every nonempty entry for a new null bind becomes a string. The form consequently submits params with a string, and there is no UI type-changing path. The same restriction affects newly authored numeric parameters and changing existing string parameters to numbers/booleans. Sending SQL CAST expressions is not editing a typed bind; it changes the query to compensate.

Expected: the viewer can author the supported bind types and submit their intended JSON types through the existing typed form/protocol. Actual: type authoring is only possible by constructing an external typed URL; UI editing merely preserves some pre-existing types. Consequence: the typed-bind portion of the workbench is unavailable for ordinary SQL authoring and can produce type/coercion failures or unintended parameter semantics.

Smallest correction: at the existing Workbench bind editor, provide an unambiguous way to enter/select supported parameter types while preserving string values and null; keep the existing readRun/runRequest/SDK contract. Add a focused UI-to-real-query assertion that newly authored numeric/boolean/null binds arrive with their intended types, plus the ordinary string case. No new server behavior is needed.

### B2 — INCORRECT: SQL and bind edits are absent from the shared/reloaded URL

Authority: wyrd-ui frontend rule requires state users share/reload/go Back to to live in the URL; REQ-006 owns editable SQL/binds and context-preserving Query. Location: Workbench.svelte:64–70, 97–108 and SqlEditor usage at 247; SqlEditor.svelte:58.

Starting conditions/trigger: open Query, edit SQL or a bind, then copy the current address or reload before selecting a different tab/limit/range or finishing a successful run. sync is called by those other controls and the successful run callback, but neither SQL textarea edits nor editBind calls it. The address still contains the earlier SQL/binds.

Expected: reopening the current workbench URL restores the work being edited. Actual: reload/share silently restores the previous query/values. Consequence: an engineer loses authored work or shares a different investigation. The existing round-trip unit test covers readQuery/writeQuery in isolation and does not assert edit-to-URL synchronization.

Smallest correction: connect SQL and bind editing to the existing URL serialization owner, preserving typed binds and avoiding backend reads. Add a browser assertion that edits alone update URL state and reload restores those exact edits without executing SQL.

### B3 — REGRESSION: leaving Chart discards its configuration

Authority: REQ-006 configure Chart; mandatory mock fidelity rule. Approved mock design/mock/src/pages/Query.svelte:29–38 holds chart state at Query component scope; its view condition renders the chart but does not own that state. No midpoint ruling accepts resetting configured charts on tab switches.

Location: production Workbench.svelte:312–314 conditionally mounts ChartBuilder, whose ChartBuilder.svelte:25–32 initializes local chart state.

Starting conditions/trigger: run a query, open Chart, change type/axes/unit/title, switch to Results or Details, then return to Chart without another query/example. ChartBuilder is destroyed on leaving the tab and re-created with initial example/default settings on return.

Expected: views of the same bounded result preserve the configured chart as the approved mock does. Actual: user configuration is silently lost. Consequence: checking raw values or terminal details forces the viewer to rebuild their chart. The current tests only assert the builder exists; they do not edit settings and revisit it.

Smallest correction: retain the current result's chart definition at the workbench owner (or otherwise preserve it across view changes), with appropriate initialization when the result/example changes. Add a focused interaction regression asserting type/axes/unit/title persist through Chart → Details/Results → Chart and switching views sends no new query. This does not add TASK-003 save semantics.

### B4 — EVIDENCE_GAP: cancellation proof never reaches an executing server query

Authority: REQ-006 run/cancel; TASK-007 S03a; root Testing rule and revised TESTING.md require real user-journey proof for user-facing negative flows. Location: ui-pages.integration.test.ts:4612–4622; Workbench cancel callback:152–156; query/+page.server.ts run action:26–32; packages/ui/src/lib/node.ts:62–76.

Starting conditions/trigger: the recorded cancellation browser test intercepts the browser's POST /query?/run and holds it for three seconds before route.continue. It clicks Cancel while that request is still held. Therefore its assertions establish local cancellation/no rows while the BFF has not admitted the query. They cannot establish that disconnect abort reaches the real Node SDK/server stream or releases an accepted query. The other inspected UI integration cancellation assertion passes an already-aborted signal before reads; it also does not establish this path.

Expected proof: cancel an accepted, running query through the production browser/BFF/SDK path; assert the actual server lifecycle settles and no late result is presented, then a subsequent run works. Available proof: local early abort only. This is not a claim that production cancellation is broken; the source does forward request.signal and closes the SDK stream.

Smallest correction: add/execute focused journey proof against a real accepted query with controlled completion. Reuse the existing production browser/server fixture and query lifecycle/status mechanisms. Keep the existing early-abort assertion if useful. No production change is required without a reproduced defect.

## Verification limits

No runtime assertions were independently executed by this reviewer. Root confirmed Docker socket access is denied; the focused pnpm invocation exits during recursive dependency setup with StoreIndex SQLite unable to open database, before assertions. These are environment limits, not product findings. Supplied passing execution records remain usable where source/authority/dependencies are unchanged. Historical RED order is not assessed. No source, test, task, architecture or generated files were edited. Proposed findings need fresh independent validation before retention and stable IDs.
