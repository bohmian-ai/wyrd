# Execution detail

Status: page read contract agreed; implementation and verification pending.

Approved/implemented: latest accepted result through the existing execution API; completed normal loads avoid eager invocation history. Also approved: shared metadata lookup and reuse of completed-result references.
Also approved: one bounded summary query for session-source members, 50 per
page in recorded order. Drift context/history selection is also approved below.


### Current views and their existing reads

| View/action | Existing read | Recommendation |
|---|---|---|
| Status, latest accepted verdict/requirements | verification.get_execution | Keep; server already owns selection and authorization |
| Verifier definition/graph | cards.get_by_ref from result, otherwise UID lookup | Keep exact identity; share the metadata lookup below |
| Completed details/review report | verification.get_execution_details on demand | Keep; no include_invocations flag |
| Steps / progress | verification.list_invocations, page size 200 | Keep on unfinished work or selected step/history; completed normal load already avoids it |
| Output list / output content | list_publications/get_publication/read_publication_text | Keep on demand; manifests first, text at most 65,536 bytes |
| Finding feedback | existing finding-feedback read after selected report | Keep scoped to the selected report/finding and cursor |
| Session source members | Up to 50 get_execution calls on selection | Replace with one bounded execution-summary query |
| Accepted input | One identity lookup of inputs | Keep on demand |
| Drift context/history | Unordered result LIMIT 1, then latest produced results for binding | Correct result selection using the shared source |
| PR breadcrumb | Extra input-row subject-name lookup | Approved: reuse completed subject reference; otherwise share metadata query |

### Agreed finding-feedback read

Approved by the maintainer ("Agree"): selecting a report finding loads only
that finding's recorded feedback, using the existing server-owned operation:

```ts
verification.get_finding_feedback({ execution_id, step, item, finding, cursor })
```

The selected report supplies step and optional item; verify that it contains
the requested finding before reading feedback. Omit absent optional fields,
keep the existing cursor/permission contract, and never fetch feedback per
finding merely because the report opened. Intentional hover of that exact
finding navigation destination can preload the same read. No new UI SQL/API.

### Agreed output browsing and preview reads

Approved by the maintainer ("Agree") after reviewing their purpose: these reads
power the Outputs/step panel and inspect supporting files such as report.md or
findings.json. They are not needed for the main verdict/requirement view.

```ts
verification.list_publications({ execution_id, limit: 200, cursor })
verification.get_publication({
  execution_id, step_id, name, item_index, iteration_index, attempt
})
verification.read_publication_text({
  execution_id, step_id, name, item_index, iteration_index, attempt,
  max_bytes: 65536
})
```

Use existing cursor/selector contracts, omitting optional fields when absent.
Open Outputs or a step to read a bounded manifest list. Opening an exact output
reads its metadata, then a single-file text preview only if at most 65,536 bytes.
Directories show their manifests; larger files offer download through the
existing File/publication path. Do not download every listed output. Intentional
hover of the exact navigation destination may start those same bounded reads.
Keep authorization, artifact resolution and content reading in existing server
owners; no new UI SQL or publication API.

### Agreed completed details and report read

Approved by the maintainer ("Agree"): use the existing server-owned operation
when a report is selected or completed details are explicitly requested:

```ts
verification.get_execution_details({ execution_id })
```

Do not eagerly fetch full details for the initial status/result view. An exact
report/details navigation destination can preload on hover under the shared
policy. When no completed result is visible, show details as unavailable.
Keep accepted-result selection and authorization in the existing server owner;
do not rebuild reports from invocation history or introduce UI-owned SQL.

### Agreed invocation loading

Approved by the maintainer ("Agree"): completed executions with a readable
Verifier definition do not automatically fetch invocation history. Unfinished
executions retain the existing progress read. Selecting a step or an explicit
history page uses the existing server-owned paginated operation:

```ts
verification.list_invocations({ execution_id, limit: 200, cursor })
```

cursor is omitted on the first page and otherwise uses the existing API cursor
contract. Preserve the existing bounded history fallback if the definition is
unreadable, so recorded steps remain navigable. Do not reproduce invocation SQL
in the UI. Hovering an actual navigation link can preload that exact selection
under the shared SvelteKit policy; do not preload all steps on page render.

### Exact execution result selection: reuse, do not reimplement

Current InputResolver.latest_state selects the accepted checkpoint:

```sql
SELECT sequence, value
FROM bifrost.verification.execution_events
WHERE execution_id = $1 AND event = 'checkpoint'
ORDER BY sequence DESC
LIMIT 1;
```

The service then reads the result named by that state, not the newest-produced
result. Its existing selected-result lookup is:

```sql
SELECT r.verdict, r.run_id, o.output, i.origin, i.inputs, i.activation
FROM bifrost.verification.results r
JOIN bifrost.verification.execution_outputs o ON o.result_id = r.result_id
JOIN bifrost.verification.execution_inputs i ON i.execution_id = r.execution_id
WHERE r.result_id = $1
LIMIT 1;
```

Direct work has its existing direct-result path. Retained lifecycle after
queue removal uses its existing latest status row:

```sql
SELECT status, value
FROM bifrost.verification.execution_events
WHERE execution_id = $1 AND event = 'status'
ORDER BY occurred_at DESC, event_id DESC
LIMIT 1;
```

These describe the main owned Bifrost statements, not the complete internal
SQL budget of get_execution. That endpoint also performs existing authorization,
queue/accepted-state coordination and conditional record reads. Do not call
its internal PostgreSQL count zero or claim two UI calls equal two SQL statements.
Keep service code/authorization in its owner; UI does not read a queue table.

### Agreed execution metadata lookup

Approved by the maintainer ("Agree"): replace the separate
VERIFIER_UID/REPOSITORY reads with one promise inside
loadExecution, shared by those two consumers. No new cache or cache helper:

```sql
SELECT verifier_card_uid, subject_kind, subject_name
FROM bifrost.verification.execution_inputs
WHERE execution_id = $1
LIMIT 1;
```

A completed result already has exact verifier and subject references; use them
for definition and the Repository breadcrumb, with no extra metadata statement.
An unfinished execution uses this row for both needs, then the existing Card
UID read. Do not wait for PR metadata to display the execution.

### Agreed accepted-input query

Approved by the maintainer ("Agree"): keep one selected ordinary-input read.
The caller selects the clicked input name from the returned recorded object.
Do not rerun extractors; missing retained input is shown as unavailable.
Session-source inputs use the separately approved member query. Run this read
only for the selected input, including an intentional preload of that exact
selection under the shared navigation policy.

Accepted input remains one selected-input read:

```sql
SELECT to_json(inputs) AS inputs
FROM bifrost.verification.execution_inputs
WHERE execution_id = $1
LIMIT 1;
```

Return recorded input values only; do not re-execute evidence extractors.

### Agreed session-member summary query

Approved by the maintainer ("Agree") after reviewing the input-panel journey:
a grouped/session input lists the earlier verifier executions supplying that
input, with execution ID, status and verdict. Replace per-member full execution
API calls with one summary query for up to 50 displayed IDs. Preserve the
recorded source order, page larger frozen inputs and open an individual member
through the existing execution page. This changes display reads, not evaluation.

```sql
SELECT execution_id, status, verdict
FROM executions
WHERE execution_id IN ($1, $2 /* ... up to 50 bound IDs */);
```

Here executions is the identity-scoped shared SQL source, without an overview
time-range restriction. Bind IDs as values and associate returned rows with the
recorded list; SQL IN does not imply display order. Missing evidence remains
missing. Use the [bounded ID-set query](README.md#one-id-set-execution-query-for-session-members-and-pr-rows) once for the displayed IDs.

Page a frozen session source before fetching: show/read 50 IDs, then continue
the same recorded source. Use a members field in the UI component/URL
state for the approved member pagination: a nonnegative integer offset into that frozen source, default 0, advancing by 50 and reset
when the selected source node changes. This field is currently absent and is the proposed private input spelling for
the approved navigation behavior; reuse existing URL-state conventions. It is an
index into an already-frozen ID list, not SQL OFFSET over telemetry. Do not
render an unbounded list with status read only for the first 50.

### Agreed drift context and history queries

Approved by the maintainer ("Agree"): use accepted-result selection for the
selected execution context and same-binding history; retain two statements,
the selected result finish-time cutoff and the 30-execution history bound.
Return recorded requirements, never recompute drift in the UI.

Current DRIFT_ROW has no ORDER BY or checkpoint selection. It can select an
arbitrary produced result, despite the initial page correctly selecting its
accepted result. Replace it with a projection of the ID-set source above:

```sql
SELECT binding_id, result_id, window_start, window_end, ended_at
FROM executions
WHERE execution_id = $1;
```

Here executions is the identity-mode source with the single bound ID, not
another persisted table. VerificationExecutionState does not currently expose
result_id; do not invent a new public field to avoid this existing context read.

For history, use the same source owner scoped to input rows of the exact
binding, and reduce events only for those input IDs. Preserve both lifecycle
and checkpoint selection. The scope is:

```sql
SELECT execution_id
FROM bifrost.verification.execution_inputs
WHERE binding_id = $1;
```

Use that SELECT as the event/input scope in the same execution-source builder.
The history tail is:

```sql
SELECT e.execution_id, e.ended_at, e.window_start, e.window_end,
       to_json(o.output -> 'requirements') AS requirements
FROM executions e
LEFT JOIN bifrost.verification.execution_outputs o ON o.result_id = e.result_id
WHERE e.binding_id = $1 AND e.result_id IS NOT NULL
  AND e.ended_at <= $2::timestamptz
ORDER BY e.ended_at DESC, e.execution_id
LIMIT 30;
```

The caller selects the already-known requirement ID from the recorded judgments;
it does not infer drift from JSON text or choose whichever result ended last.
The 30-row limit is recent executions of that binding, not a promise of 30
non-empty drift reports. Keep the existing same-binding/full-retained-history
meaning; do not add arbitrary lookback days. This identity-scoped history still
has scan/aggregation cost; use existing grants/deadlines and verify its plan.

### Detail read budgets and behavior

UI operations, excluding the existing execution APIs' internal SQL:

- Normal completed load with readable definition: get_execution + exact Card,
  already implemented. No invocation/publication/detail read merely because
  the execution is completed. A PR breadcrumb adds no metadata read when its
  result already supplies the Repository subject.
- Unfinished load: get_execution + one shared metadata query + Card UID read +
  invocation page, at most 4 UI operations, excluding selected sections.
- A completed load with an unreadable definition retains its existing bounded
  invocation fallback so recorded steps remain navigable.
- Selected input: one extra input query. Selected session source: one extra
  ID-set summary query for at most 50 shown members, not 50 execution calls.
- Selected drift requirement: current context + history, 2 extra statements.
  Existing automatic first-failed-requirement selection can trigger this on
  initial load; do not hide it in the base budget.
- Selected step/output/report/feedback uses the existing API actions above;
  each selected list is cursor-paged at 200 and content is read on demand.
  Existing get_execution_details may also be needed after selecting a report.

Capture the internal endpoint statements separately in the owning service's
existing tests. This proposal does not claim a new API SQL count from source
inspection or bypass authorization to reduce request totals.


## SvelteKit navigation

Follow the [shared loading/preloading contract](../README.md#sveltekit-loading-and-hover-preloading).
An execution route or selected-input URL can preload on hover, using the same
bounded loader and authorization as navigation. Do not eagerly fetch every
member, graph input, report or output when rendering the page.

## Implementation evidence required

Use existing tests for accepted-result selection, applicable filters, cursor
boundaries and permission failures. Capture row-independent statement budgets
at 1 and 50 rows; verify Bifrost range/identity pruning with existing evidence.
The newly specified SQL has not been runtime-verified: the local backend probe failed with
transport down. No production changes are authorized by this document alone.
