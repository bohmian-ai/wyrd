# TASK-004-R7-option-b.md

**Disposition — FIX_REQUIRED. Hold TASK-005 until independent closure review passes.**

This packet replaces the successive localized remediation approach with five ordered corrections at the owners of evidence identity, saved revisions, investigation state, analytical meaning and verification.

The workspace is read-only, so I am returning the document content here. I performed static inspection only. No builds, tests, cargo, pnpm, scripts or benchmarks were run. Commands below are prospective verification instructions.

---

## 1. Authority and scope

| Field | Value |
|---|---|
| Original task | `TASK-004` |
| Specification | `SPEC-platform-console`, approved revision **5** |
| Suggested destination | `changes/active/platform-console/review/task-004-07/TASK-004-R7-option-b.md` |
| Governing audit | `/home/thorrester/.gemini/antigravity-cli/brain/092e9c29-aa6c-4d87-9777-ccc50af3a86e/scratch/task-004-astra-high-audit.md` |
| Original task definition | `changes/active/platform-console/tasks/TASK-004-investigation.md` |
| Historical review | `changes/active/platform-console/review/task-004-06/verdict.md` |
| Historical HEAD | `02760d6e41a1cd9081dc8d788f5603287e3b69bd` |
| Round 6 manifest SHA-256 | `71396c82d3162748bbeab7a51ca2a2754353a3621706e98d8b014a954b5c20cb` |
| Reviewed state | Working tree following Round 6. The audit identifies changes to `board.integration.test.ts`, `pg_verify_search.rs` and the additional `spa/query-lifecycle.test.ts`. Capture the current manifest before implementation. |
| Requirements | Q-1–6, RT-4–5, STORE-1–2, VIS-1, AC-2, DATA-1, READ-1–3, PERF-1–2, AC-P, AC-I |

### Governing documents

- `architecture/wyrd-design.md`, particularly recorded group selection, execution inspection, retained evidence and recording consistency.
- `architecture/bifrost-design.md`, particularly authorization, durability, query execution and pruning.
- `changes/active/platform-console/spec.md`, especially lines 30–35, 52–56, 70–88, 174–190 and 193–221.
- `changes/active/platform-console/design/notes.md`, lines 24–40 and 660–674.
- `design/ui-architecture.md`, predicate, investigation URLs, pagination, sharing and Verify budgets.
- `design/backend-reads.md`, Observe, Execution and Trace budgets.
- `design/product-reads.md`, Home.
- `.agents/skills/wyrd-implement/SKILL.md` and `.agents/skills/wyrd-task-review/SKILL.md`.

### Source prefixes

| Prefix | Repository path |
|---|---|
| `S` | `crates/wyrd-spec/src` |
| `V` | `crates/wyrd/wyrd-server-verification/src` |
| `A` | `crates/wyrd/wyrd-server-analytics/src` |
| `UI` | `crates/wyrd/wyrd-server/wyrd-ui` |
| `T` | `crates/wyrd/wyrd-testing/tests` |
| `P` | `changes/active/platform-console` |

Page filenames below refer to `UI/spa/features/<feature>/<Page>.tsx`.

---

## 2. Preserved infrastructure

The following infrastructure is already correctly owned. **Do not replace it.**

| Infrastructure | Preserve |
|---|---|
| Server composition | Existing `wyrd-server` router and boot wiring. Verification owns execution inspection. Analytics owns analytical reads and saved assets. |
| Verify search | Full ordering tuples, keyset continuation, independent summaries, bounded results and strict drift predecessors. |
| Exact inspection | `VerificationControl::get_execution`, retained-parent authorization and rejection of inconsistent result pins. |
| Trace selection | Qualifying spans establish membership. Whole authorized traces determine duration and ordering before pagination. |
| Dashboard execution | Viewer-scoped execution, batched pin resolution, deduplicated reads, four-way concurrency and independent panel outcomes. |
| Short-link persistence | Existing migration, forced RLS, tenant-qualified lookup, fixed expiry, expiry index and bounded cleanup worker. |
| Session infrastructure | Session-owned QueryClient, `resetForIdentityChange`, cancellation, disposal, reconciliation and Recent clearing. |
| Execution reuse | Shared execution query options consumed by Home, Verify and Execution. |
| Trace rendering | Parallel exact detail and page-one reads, retained pages, virtualization and existing inspector. |
| Bifrost execution | Existing Oracle admission, stream cancellation, query controls and TopK predicate rendering. |
| Test infrastructure | Existing real-server launcher, PostgreSQL fixtures, Oracle probes, `StatementCapture`, browser recorder and seeded workspaces. |

No new persistence layer, migration, SDK convenience API, CLI operation, MCP operation, generic SQL proxy, platform-crate capability, session generation, browser remote-data store or benchmark.

### Global implementation rules

1. Complete slices in order. Each slice supplies its own regression evidence before proceeding.
2. Zero task, remediation or finding identifiers in production source, rustdoc or comments. Remove existing identifiers and defensive victory comments from touched code.
3. Zero production Rust `unwrap()`. Use typed errors and explicit invariant handling. Every changed Rust item receives complete rustdoc, including applicable error and panic sections.
4. Keep durable contracts in `wyrd-spec`. Update the owning `utoipa` declarations and `crates/wyrd-spec/examples/gen_schemas.rs` registrations. Run `mise run codegen:regen`. Never hand-edit generated TypeScript.
5. Preserve the existing HTTP mount `/v1/tenants/{tenantKey}` and application mount `/t/{tenantKey}`.
6. Use generated wire types directly. No page-local reinterpretation of server JSON or casts that bypass an available generated type.
7. A successful authenticated read cannot establish permission for a subsequent read. Retain server authorization at every existing boundary.
8. Preserve warm Oracle's zero additional catalog statements. No new wait on PostgreSQL, Scribe, object storage or Vault in any execution hot path.
9. Do not run full suites, aggregate gates, unfiltered board journeys or benchmarks. Use the focused command selections below.
10. Preserve the historical candidate and its evidence. Record each new candidate independently with the complete tracked and untracked delta, base, checksums, exact commands, failures and assertion locations.

If implementation establishes that a required correction needs a new persistence contract, an unapproved durability boundary or a change to an approved read budget, stop with `SPEC_REVISION_REQUIRED`.

### Finding ownership

| Slice | Audit findings |
|---|---|
| SLICE-1 | A, H and execution-specific short-link validation |
| SLICE-2 | B, C, Workbench portion of D, Home, dashboard resize observation and shared-link duplication |
| SLICE-3 | D, E, I, route validation, Observe structured filter validation and RUM navigation |
| SLICE-4 | F, G, chart interpretation and chart interaction duplication |
| SLICE-5 | Predicate compiler, review joins, bucket alignment, SQL helpers, collection, checkpoint selection, §3.3 EXPLAIN and Metrics evidence |

---

## 3. Focused verification command key

The following identifiers are referenced from the closure tables. Existing tests must be extended in place where named. Browser case names introduced below are required additions.

Run PostgreSQL selections against the repository's prepared isolated test PostgreSQL with the applicable migrations and embedded SPA available. Missing fixtures fail the selection.

### Contract and static checks

**C1 — Generated projections**

```bash
mise run codegen:regen
```

Inspect the generated diff, including `UI/spa/generated/contracts.ts` and any affected SDK wire output. A second regeneration must produce no additional changes.

**C2 — SPA type checking**

```bash
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui run check
```

**C3 — Served OpenAPI**

```bash
mise exec -- cargo nextest run --locked -p wyrd-testing \
  --test server_transport \
  -E 'test(=pg_openapi_contract::the_served_document_describes_the_composed_surface)'
```

**C4 — Affected Rust lint and formatting**

```bash
mise exec -- cargo fmt --check -p wyrd-spec \
  -p wyrd-server-analytics -p wyrd-server-verification -p wyrd-testing
mise exec -- cargo clippy --locked -p wyrd-spec \
  -p wyrd-server-analytics -p wyrd-server-verification \
  --no-deps -- -D warnings
mise exec -- git diff --check
```

Restrict package selections to packages changed in the slice.

### Rust journey selections

**V1 — Verify and progressive inspection**

```bash
mise exec -- cargo nextest run --locked -p wyrd-testing \
  --test server_verification \
  -E 'test(=pg_verify_search::verify_search_summary_values_and_progressive_reads)'
```

**V2 — Retained evidence and publication authority**

```bash
mise exec -- cargo nextest run --locked -p wyrd-testing \
  --test server_verification \
  -E 'test(=pg_verification_routes::details_preserve_retained_execution_evidence) | test(=pg_verification_routes::details_preserve_visibility_and_read_authority) | test(=pg_verification_routes::local_publication_downloads_redeem_under_verifier_read)'
```

**V3 — Approval and terminal state**

```bash
mise exec -- cargo nextest run --locked -p wyrd-testing \
  --test server_verification \
  -E 'test(=pg_approvals::a_pending_approval_is_decided_once_and_resumes_the_same_execution) | test(=pg_approvals::an_approval_expires_with_its_execution) | test(=pg_verification_runtime::cancellation_and_deadline_settle_without_a_verdict)'
```

**A1 — Observe, Metrics and Trace**

```bash
mise exec -- cargo nextest run --locked -p wyrd-testing \
  --test server_registry \
  -E 'test(=pg_observe::observe_and_home_services_honor_predicates_whole_trace_and_paging)'
```

**A2 — Short-link persistence and reauthorization**

```bash
mise exec -- cargo nextest run --locked -p wyrd-testing \
  --test server_registry \
  -E 'test(=pg_observe::short_links_enforce_rls_expiry_reaper_and_reauthorization)'
```

**A3 — Analytics and Home**

```bash
mise exec -- cargo nextest run --locked -p wyrd-testing \
  --test server_registry \
  -E 'test(=pg_analytics::dashboard_panels_run_independently_as_the_viewer) | test(=pg_analytics::dashboard_pins_cost_constant_statements_whatever_the_panel_count) | test(=pg_analytics::home_points_each_user_at_an_ordinary_dashboard_of_their_own) | test(=pg_analytics::a_dashboard_range_reaches_a_chart_only_through_its_range_bindings) | test(=pg_analytics::an_abandoned_or_overdue_family_run_stops_on_the_server)'
```

**A4 — Predicate and collector owners**

```bash
mise exec -- cargo nextest run --locked -p wyrd-server-analytics \
  --lib \
  -E 'test(/^query::floor::tests::/) | test(/^query::collect::tests::/)'
```

**A5 — Short-link owner**

```bash
mise exec -- cargo nextest run --locked -p wyrd-server-analytics \
  --lib -E 'test(/^short_links::service::tests::/)'
```

### Browser selections

Extend `T/server_platform/identity_ui_e2e.rs::BOARD_INVESTIGATION_CASES` with the exact new test titles as each slice lands. Keep its existing fail-closed case selection and Vitest report verification.

**B1**

```bash
WYRD_UI_BOARD_FILTER='^Execution (snapshot|projection|publication|recovery)' \
  mise run test:board:ui
```

**B2**

```bash
WYRD_UI_BOARD_FILTER='^(Workbench|Dashboard|Home|Sharing) ' \
  mise run test:board:ui
```

**B3**

```bash
WYRD_UI_BOARD_FILTER='^(Investigation|Facets|Trace|Logs|RUM|Verify population) ' \
  mise run test:board:ui
```

**B4**

```bash
WYRD_UI_BOARD_FILTER='^(Overview|Metric values|Charts) ' \
  mise run test:board:ui
```

**B5**

```bash
WYRD_UI_BOARD_FILTER='^(Metrics lifecycle|Investigation transport|Verify budgets) ' \
  mise run test:board:ui
```

**U1 — Focused lifecycle tests**

```bash
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui \
  exec vitest run spa/query-lifecycle.test.ts
```

The launcher must report the expected individual cases. An empty selection, skipped case or missing report fails.

---

# SLICE-1 — Evidence Identity & Execution Projections

**Outcome.** An investigator can reopen a recorded execution and see exactly the evidence available to the original judgment, including recorded absence, after subsequent completion, queue cleanup and sharing.

**Closes:** A, H, execution-specific sharing. Q-1, Q-3, Q-4, READ-1–3, AC-2, AC-I, DATA-1.

## 1.1 Recorded group membership

### Authoritative owner

`V/control/search.rs::VerifySearch::execution_group_members`

Retain its public signature.

```rust
pub async fn execution_group_members(
    &self,
    execution_id: ExecutionId,
    query: &ExecutionGroupMembersQuery,
) -> Result<ExecutionGroupMemberPage, WyrdError>
```

The immutable authority is `V/inputs.rs::SlotSelection.executions`, an ordered `Vec<SourceRef>` containing `ExecutionId` and `Option<VerificationResultId>`.

`GroupSourceSnapshot.execution_ids` remains useful for the existing execution status projection. It cannot determine which result was selected.

### Wire correction

Extend `S/verification/search.rs::ExecutionGroupMemberItem`.

```rust
pub struct ExecutionGroupMemberItem {
    pub ordinal: u32,
    pub execution_id: ExecutionId,
    pub result_id: Option<VerificationResultId>,
    pub status: Option<String>,
    pub verdict: Option<String>,
}
```

`ordinal` is the absolute zero-based index in the recorded slot.

Serialize `result_id: None` explicitly as JSON `null`. Recorded absence must be distinguishable from an omitted or malformed response.

Retain `ExecutionGroupMemberPage { slot, offset, total, items, problem }`.

### Dependency decision (resolved)

The pinned DataFusion fork previously lacked native Variant array cardinality, and Wyrd-local Variant UDFs are prohibited by `architecture/bifrost-design.md`. Native `variant_array_length(v VARIANT) -> BIGINT` is implemented in `datafusion-functions-variant` (`datafusion/functions-variant/src/length.rs`, registered in `all_default_variant_functions()`) and pinned consistently across Oracle leader and worker paths at `0d3876567c3ae78f39f4f5ae4e6e22c2cf7f838b`. The public predicate grammar remains unchanged.

### Query correction

One authorized Bifrost statement per requested page, owned by `V/control/sql.rs::VerifySql`.

Read the exact authorized parent and recorded slot. Obtain array cardinality directly from the approved native `variant_array_length` capability. Generate only the requested ordinal range using bound integer limits (`range($3, $4)`). Preserve parent metadata and total on empty pages through an outer ordinal join. Extract recorded execution and optional result IDs by ordinal (`variant_get_text(p.members, n.ordinal, ...)`). Left join authorized results on both identities (`r.execution_id = page.execution_id AND r.result_id = page.result_id`). Return no serialized selection. The submitted statement must contain no recursive query, existence-probe search, string membership, or current checkpoint selection.

Use checked arithmetic for `offset + limit`. Enforce `1..=50`.

Return at most one parent record plus 50 member records. Never return the serialized slot or execution array to the collector.

For an exact joined result, report `completed` and its recorded verdict. For a missing recorded result, preserve the execution and ordinal with null status and verdict. For an unavailable pinned result, preserve the pin, omit unavailable values and show incomplete evidence.

Authorization of the recorded parent precedes disclosure. Member evidence must remain subject to the caller's authorized analytical population.

### SQL ownership (SLICE-1)

- Introduce `V/control/sql.rs::VerifySql` (mirroring `RumSql`).
- Move input slot, group-member, drift, and review SQL into `VerifySql`.
- Consume the shared selected-result owner (`A/query/executions.rs`) and shared parameter/checked-extraction helpers (`A/query/sql.rs`).
- Preserve retained-parent authorization and exact result pins; reject unrelated requirement and review identities.
- Cover regression obligations: empty slot, offset == total, offset > total, missing slot, repeated execution references, wrong origin, recorded null followed by later completion, unavailable pinned evidence, nonmatching result attached to the same execution, and exactly 1 analytical submission per page.

**Delete**

- `to_json(inputs -> 'slots' -> $2) AS slot_json` as a returned projection.
- Any `WITH RECURSIVE`, existence-probe search, or `strpos` membership and ordering.
- Current checkpoint and direct-result selection for historical members.
- Rust deserialization of the entire recorded selection.
- `by_id` reconstruction and the second `all_ids[start..end]` pagination.

## 1.2 Typed execution inspection

### Files and symbols

- `S/verification/execution.rs`
- `S/verification/report.rs`
- `S/verification/feedback.rs`
- `S/verification/search.rs`
- `S/short_link.rs::ExecutionShortLinkState`
- `V/control/{routes,service}.rs`
- `V/control/service/{inspection,evidence,approvals,feedback}.rs`
- `UI/spa/features/execution/ExecutionPage.tsx`
- `UI/spa/lib/{http,queries}.ts`
- `UI/spa/features/shortlink/ShortLinkPage.tsx`

Use the generated `Step`, `DependsOn`, `Producer`, `Publication`, `PublicationSelector`, `VerificationDetails`, `ReviewInspection`, `ReportSource` and `FindingFeedbackQuery` types.

### Authored graph

Build the graph from the authorized exact Verifier version.

- `DependsOn::After` contributes ordering edges.
- `DependsOn::AnySucceeded` contributes explicitly labeled alternative prerequisite edges.
- Include each step's own `requirements` and the Verifier-level requirements.
- Preserve one node per authored step and all recorded invocation attempts below their step.
- Preserve the existing graph viewport and expansion state during progressive reads.
- If the definition is unavailable, retain the recorded-work presentation.

Delete `st.needs`, invented `step-${idx}` identities, inferred step kinds and empty step-requirement arrays.

### Evidence selection

Use the following URL-owned selection model.

```ts
type ExecutionSelection = {
  executionId: string;
  resultId?: string;
  tab:
    | 'overview'
    | 'invocations'
    | 'publications'
    | 'inputs'
    | 'group'
    | 'drift'
    | 'review';
  requirement?: string;
  invocation?: Producer;
  publication?: {
    producer: Producer;
    name: string;
    path?: string;
  };
  finding?: string;
  slot?: string;
  groupOffset?: number;
  invCursor?: string;
  pubCursor?: string;
  feedbackCursor?: string;
};
```

Map these fields losslessly to `ExecutionShortLinkState`, with snake_case wire names. Reuse `Producer` rather than representing a producer through a partially populated set of fields.

A `Producer` contains `step_id`, optional zero-based `item_index`, optional zero-based `iteration_index` and positive `attempt`.

The browser must never search the current page for a publication having the same name and step when its exact coordinates are absent.

| Selection | Behavior |
|---|---|
| Group member with recorded result | Navigate with `execution_id` and recorded `result_id`. |
| Group member without recorded result | Display recorded absence. Do not open its current execution as historical evidence. |
| Explicit requirement or invocation | Honor it before automatic selection. |
| Explicit report | Load exact pinned details. Use `details.review`. |
| Explicit finding | Resolve within `ReviewInspection::Selected.findings` before fetching feedback. |
| Drift requirement | Derive from route state. Remove `driftReq` precedence. |
| Missing verdict | Render actual lifecycle status, including cancellation, timeout, error and unavailable evidence. |
| Invalid selection | Show unavailable selection. Do not silently switch to a sibling. |

Use the existing `ReviewInspection` variants `Selected`, `Invalid`, `Ambiguous`, `Unavailable` and `NoRetainedEnvelope`. Only `Selected` identifies a report. Resolve its exact `ReportSource { step, item }` in the retained output.

Remove report inference through arbitrary JSON or publication text.

### Query identities

Continue using the existing session prefix `['tenant', tenant, viewer]`.

| Resource | Remaining key |
|---|---|
| State | `['execution', executionId, 'state', resultId ?? '']` |
| Details | `['execution', executionId, 'details', resultId ?? '']` |
| Invocation page | `['execution', executionId, 'invocations', {limit:200,cursor}]` |
| Publication page | `['execution', executionId, 'publications', {limit:200,cursor}]` |
| Publication | `['execution', executionId, 'publication', stepId, name, selector]` |
| Feedback | `['execution', executionId, 'feedback', resultId, query]` |
| Group | `['execution', executionId, 'group-members', {slot,offset,limit:50}]` |
| Drift | `['execution', executionId, 'drift', {requirement,result_id}]` |

Reuse the existing server inspection pin check. Gate result-dependent reads on successful exact status resolution.

## 1.3 Publication routing

Under `/verification/executions/{execution_id}/publications/{step_id}/{name}`:

| Operation | Contract |
|---|---|
| Inspect | `GET` with exact `PublicationSelector`, returning `Publication`. |
| JSON | Render `PublicationContent::Json.value`, including JSON null. |
| Small UTF-8 file | `GET /text`, preserving the 65,536-byte limit. |
| Directory | Render the returned manifest and file paths. |
| File download | `POST /download` with producer coordinates and no path. |
| Directory entry download | `POST /download` with the exact manifest-relative `path`. |
| Transfer | Follow `DownloadInitResponse.plan.get_url`. |

Delete direct construction of `/content` URLs. That route remains the existing local-storage redemption implementation.

Do not persist presigned URLs in Query caches, Recent or short links. Initiate downloads only through explicit user action.

## 1.4 Mutation recovery

Replace `reconcileAfterAmbiguous` and independent polling races with one operation state.

```ts
type ExecutionAction =
  | { kind: 'cancel'; executionId: string }
  | {
      kind: 'approval';
      executionId: string;
      approvalId: string;
      decision: ApprovalDecision;
    };

type Recovery =
  | { state: 'idle' }
  | { state: 'submitting'; action: ExecutionAction }
  | { state: 'reading'; action: ExecutionAction }
  | { state: 'confirmed'; action: ExecutionAction }
  | { state: 'superseded'; action: ExecutionAction }
  | { state: 'unknown'; action: ExecutionAction };
```

Capture initiating QueryClient, execution identity and action before dispatch.

1. Disable duplicate actions synchronously.
2. Suspend progress polling and cancel the exact outstanding status read.
3. Submit the mutation once with automatic retries disabled.
4. On confirmation, refresh exact state.
5. On ambiguous transport failure, perform one fresh exact state read through Query with `retry: false`.
6. Accept only initiating-session and initiating-target completions.
7. Restore polling only when the operation is settled or authoritative reconciliation is needed.

| Readback | Recovery |
|---|---|
| Exact approval has requested terminal decision | Confirmed |
| Exact approval has conflicting terminal decision or expired | Superseded |
| Approval missing or pending | Unknown |
| Cancellation and state is cancelled | Confirmed |
| Cancellation and different terminal settlement | Superseded |
| Cancellation and nonterminal state | Unknown |
| Readback unavailable or refused | Unknown, with applicable resource eviction |

Unknown offers **Check status**. It never offers automatic mutation replay or asserts the original action failed.

Keep five-second visible progress polling, thirty-second waiting polling and zero hidden, departed or terminal polling.

## 1.5 Closure proof

| Failure prevented | Real trigger | Independent expected result | Reversion-sensitive assertion | Check |
|---|---|---|---|---|
| Later completion rewrites history | Record unfinished member, complete it after cutoff, remove queue state, reopen | Recorded result remains absent | `result_id === null`, null verdict and no current-result navigation | V1, B1 |
| Pagination changes membership | Seed 51 ordered members, including unavailable evidence, request offsets 0 and 50 | Concatenated tuples equal recorded fixture | Exact ordered ordinal, execution and result tuples, `total === 51`, one submission per page | V1 |
| Wrong checkpoint displayed | Retain earlier result and publish newer judgment | Exact earlier verdict or explicit pin refusal | Returned result ID equals recorded ID, never newer ID | V1, V2 |
| Graph loses authored semantics | Load alternative dependencies and step-local requirement | Exact authored nodes and edges | Assert alternative edge labels, step requirement ID and repeated producer coordinates | B1 |
| Report inferred from decoy JSON | Supply selected report plus unrelated report-shaped output | Only server-selected report resolves | Assert exact `source.step`, `source.item`, finding and feedback request | B1 |
| Share changes evidence | Share a later invocation/publication page and finding | Same producer, page and finding after reload | Compare complete resolved selection to independent fixture | B1, A2 |
| Directory or JSON treated as file | Inspect all three publication kinds and download a directory entry | Exact JSON and bytes | No JSON download, exact POST selector, exact downloaded bytes, denied reader concealed | V2, B1 |
| Lost response causes duplicate approval | Drop approval reply, return pending, then terminal readback | Unknown until terminal settlement | One mutation, one initial readback, no replay, terminal confirmation after Check status | V3, B1 |
| Poll overwrites reconciliation | Hold poll across approval or cancellation | Reconciliation wins | No overlapping status read, stale poll cannot replace confirmed state | B1 |
| Non-verdict terminal work appears unfinished | Cancel and expire real executions | Correct terminal labels | Exact status, zero terminal polling | V3, B1 |

Required browser titles:

- `Execution snapshot preserves recorded member identity`
- `Execution projection restores authored evidence and findings`
- `Execution publication selects exact producers and downloads`
- `Execution recovery distinguishes unknown and terminal outcomes`

**Exit checks:** C1–C4, V1–V3, A2, B1.

---

# SLICE-2 — Saved Targets & Immutable Revision State

**Outcome.** A user can switch between private saved queries, edit and save complete definitions, and navigate dashboard history without leaking SQL, overwriting immutable cache entries or re-executing presentation-only edits.

**Closes:** B, C, Workbench portion of D, Home, dashboard observation and shared-link duplication. Q-3, Q-6, RT-4, STORE-1, READ-1–2, AC-I.

## 2.1 Exclusive Workbench ownership

### Files

- `QueryPage.tsx`
- `DashboardPage.tsx`
- `HomePage.tsx`
- `ShortLinkPage.tsx`
- `UI/spa/lib/{queries,http}.ts`
- `UI/spa/components/{InvestigationBar,Charts}.tsx`
- `S/{analytics,short_link}.rs`
- `A/short_links/service.rs`
- `A/analytics/service.rs`, existing asset authorization and execution paths

Use `AnalyticsAsset.revision` as the loaded revision. `AnalyticsAsset.summary.revision` describes the current asset summary and must never substitute for a historical pin.

```ts
type SavedTarget = {
  id: string;
  revision: number | null;
};

type EditableDefinition = Extract<
  AnalyticsDefinition,
  { kind: 'query' | 'chart' }
>;

type WorkbenchState =
  | { state: 'draft'; definition: EditableDefinition }
  | { state: 'loading'; target: SavedTarget }
  | {
      state: 'ready';
      target: SavedTarget;
      asset: AnalyticsAsset;
      original: EditableDefinition;
      edited: EditableDefinition;
    }
  | {
      state: 'refused';
      target: SavedTarget;
      problem: ShownProblem;
    };
```

Mount the editor by resolved target identity. Transitioning A→B synchronously removes A's editor, parameters, result, chart configuration, pending callbacks and share dialog.

A mismatched or pending asset read cannot render the previous editor.

| State | Run | Save | Share |
|---|---|---|---|
| Draft | Explicit definition | Create | Inline draft only |
| Loading | Disabled | Disabled | Disabled |
| Ready, clean | Exact asset revision | Edit permission | Exact saved reference |
| Ready, edited | Explicit preview of edited definition | Update with loaded base revision | Disabled until saved or reverted |
| Refused | Disabled | Disabled | Disabled |

For a chart referencing a saved query, require successful authorization of its exact `AssetRevisionRef` before displaying referenced SQL. Preserve the reference on chart edits.

Delete `activeAssetId`, `activePinnedRev`, `activeRevision`, `hydratedKey`, independent `activeChartViz` and `pinnedQueryRef` reconciliation effects.

### Complete authored definitions

Use the generated `AnalyticsDefinition`, `QueryDefinition`, `ParameterBinding`, `Visualization`, `ChartDefinition`, `ChartQuery`, `ExecutionSelections` and `ExecuteAnalyticsRequest`.

Preserve every parameter in its original order.

| Binding | Required behavior |
|---|---|
| `range_start`, `range_end` | Preserve role and resolve through the execution range. |
| `bucket` | Preserve role and server interval binding. |
| `service`, `environment` | Preserve role and corresponding selection. |
| `variable` | Preserve name, scalar type, default presence and value. |

Distinguish omitted defaults, null, false, zero and empty string. Keep authored defaults separate from runtime selections.

Remove `extractDefaults` and reconstruction of saved assets through `buildBindings`. Restrict conversion from positional Workbench binds to the creation of a new explicit draft.

Use `ExecutionTarget::Asset` for unchanged saved execution and `ExecutionTarget::Definition` for an authored preview.

Expose the complete existing visualization choices:

- Timeseries with temporal `x`, all `y` columns, optional `series`, line or bar mark.
- Bar with categorical `x` and all `y` columns.
- Stat with optional `y`.
- Table.
- Optional unit.

An inline chart preserves its inline definition. A saved-reference chart preserves its exact query pin. A chart edit never updates the referenced query implicitly.

An explicit transition to a new draft requires a user action. A failed saved-target read cannot trigger it.

### Asynchronous operations

Use Query-owned reads with `AbortSignal` forwarded through `postExecuteAnalytics`.

Bind every run, preview, save and Share completion to its initiating QueryClient and target. Cancel superseded reads. Ignore results for disposed clients or changed targets, including Recent writes and navigation.

Mutations use `retry: false`.

Preserve the complete edited definition on revision conflict. Show the conflict and permit explicit reload. Do not retry against a newer base revision automatically.

## 2.2 Closed short-link targets

Replace `S/short_link.rs::QueryShortLinkState`'s independently optional fields with a tagged union.

```rust
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
pub enum QueryShortLinkState {
    Draft {
        sql: String,
        range: Option<ResolvedRange>,
    },
    Saved {
        asset_id: Uuid,
        revision: u32,
        range: Option<ResolvedRange>,
    },
}
```

Use `ResolvedRange` from `S/analytics.rs`. Validate `from < to` and positive revision.

Keep `ShortLinkTarget`'s outer `route_kind` discriminant.

For an inline draft requiring positional values that the link cannot represent safely, disable Share with an explicit explanation. Never discard required parameters or embed a saved definition as draft SQL.

At `A/short_links/service.rs`:

- `validate_target(&ShortLinkTarget) -> Result<(), WyrdError>` owns semantic validation.
- `authorize_target` owns permission checks and pinned asset authorization.
- `create` validates, authorizes, serializes once, checks `MAX_SHORT_LINK_STATE_BYTES` and performs one insert.
- `resolve` performs one qualified lookup, decodes, checks route-kind agreement, validates and authorizes before returning any protected text.
- Validate saved asset kinds. Query accepts Query or Chart. Home and Dashboard accept Dashboard.
- Replace partial optional time acceptance with paired bounds or neither.
- Check malformed stored targets without returning their contents.

Preserve the 32,768-byte state ceiling, configured TTL, default 30 days, RLS and reaper.

Extract the existing Share dialog from `InvestigationBar.tsx` into one shared component consumed by Query, Execution, Trace, Verify, Observe, Home and Dashboard. Keep creation in the explicit submit handler. Freeze displayed bounds and warn about literal filter disclosure.

## 2.3 Immutable asset caches

Retain the existing definition identity.

```ts
queryKeys.analyticsAsset(tenant, viewer, id, revision)
```

`null` represents the latest projection. A number represents an immutable revision.

Add a single shared successful-save owner in `UI/spa/lib/queries.ts`.

```ts
function publishSavedAsset(
  client: QueryClient,
  tenant: string,
  viewer: string,
  updated: AnalyticsAsset,
): void
```

On successful create or update:

1. Cancel obsolete latest reads for the same asset.
2. Populate the exact new revision key using `updated.revision`.
3. Update latest only when the incoming revision is at least as new as the existing latest.
4. Refresh affected asset lists and the selected Home projection.
5. Leave older immutable entries untouched.
6. Move a pinned editor to the new explicit revision. A latest editor stays on latest.
7. Never promote results from an old session or obsolete target.

Delete writes and invalidations against the previous pinned key.

## 2.4 Dashboard execution equivalence

Delete `execRevision`, `layoutEquivExecRef`, `prevDashboardIdRef`, their effects and `effectiveExecRevision`.

Derive the execution descriptor synchronously from the successfully resolved asset.

```ts
type DashboardRunIdentity = {
  dashboardId: string;
  panels: readonly {
    id: string;
    chart: PanelChart;
  }[];
  variables: DashboardDefinition['variables'];
  selections: ExecutionSelections;
  variableText: Readonly<Record<string, string>>;
};
```

Use the existing session prefix followed by:

```ts
['analytics', 'dashboard-exec', runIdentity]
```

Canonicalize panel identity by panel ID. Include the exact saved chart/query pins and inline query definitions. Exclude layout, coordinates, titles and presentation-only metadata that do not affect execution. Resolve the actual absolute range before constructing the descriptor.

The query function always submits `ExecuteDashboardRequest.revision = displayedAsset.revision` when a new request is needed.

This separates **execution equivalence** from the immutable revision displayed by the editor.

- Equivalent layout changes keep the existing Query observer and its loaded, pending or failed state.
- Do not invalidate or automatically retry the execution on a layout save.
- A changed selection produces a new execution request for the displayed revision.
- A changed query definition or pin produces a different execution identity.
- Render layout and titles from the displayed asset. Associate returned panel outcomes by panel ID.
- Never overwrite `DashboardExecution.dashboard` or `.asset` to imply a different revision executed.

Keep failed equivalent executions from retrying merely because the presentation remounted. Manual Retry uses the current displayed revision.

Scope unsaved layouts to `(dashboardId, revision)`. Install `ResizeObserver` through the mounted grid element's callback ref and detach it when the element changes or unmounts.

## 2.5 Home

Replace `saveEmptyOrCustomize` with explicit editing and selection states.

```ts
type HomeEdit =
  | { state: 'closed' }
  | {
      state: 'editing';
      base: AnalyticsAsset | null;
      definition: DashboardDefinition;
    }
  | {
      state: 'selecting';
      saved: AnalyticsAsset;
    };
```

Preserve the saved asset after successful creation when selection fails. Retry selection with `putAnalyticsHome` only.

- Unset Home resolves the named server starter preset.
- An explicitly empty saved dashboard issues zero execution requests.
- A denied or unavailable dashboard shows its own failure with Retry.
- Never fabricate revision `1`.
- Enable customization for populated dashboards.
- Preserve existing panels, variables, range and layout through edits.
- Expose distinct Retry actions for selection, dashboard execution, inventory, Services and failures.
- Render Service trend counts against `bucket_starts` and `interval_ms`. Preserve ranking if trends fail.
- Preserve exact failure execution/result links and independent initial requests.

### Home SQL redesign (SLICE-2 amendment)

Replace copied Home SQL with the shared `NAMED_OPERATIONS_PREDICATE` and `ExecutionSelection::completed_range` owners in `A/query/executions.rs`:

- Move Home Service ranking and dependent trends into `ObserveSql` and share the ranking builder with Overview Services.
- Reuse `NAMED_OPERATIONS_PREDICATE` in Home starter operations without restricting to the 12 visible Services.
- Replace the 3-way duplicated `bifrost.verification.results` subqueries in `home_starters_definition()` with `ExecutionSelection::completed_range` (completion-driven, preserving direct results and winning queued results, retaining executions recorded before the window that completed inside it).
- Restrict the named `home_starters` preset to its intended Home execution shape (cannot be mixed with generic batches, family populations, or scope).
- Keep batched chart/query pins, deduplicated reads without redundant re-serialization, 4-wide concurrency, local missing-pin errors where allowed, and empty/refused selection semantics.
- Prove both an execution recorded before the selected window and completed inside it, plus a losing queued result completed in range.

### Preserved Home budgets

| Interaction | HTTP | Browser waves | Bifrost |
|---|---:|---:|---:|
| Starters | 5 | 2 | 5 |
| Saved dashboard with D distinct reads | 5 | 2 | 3 + D |
| Empty or refused | 4 | 1 | ≤3 |
| Services refresh | 1 | 1 | ≤2 |
| Failure refresh | 1 | 1 | 1 |

## 2.6 Closure proof

| Failure prevented | Real trigger | Independent expected result | Reversion-sensitive assertion | Check |
|---|---|---|---|---|
| A's SQL disclosed during B load | Open private A, hold B asset request, attempt Run and Share | No active editor for A | A's sentinel SQL absent, disabled actions, zero execution and link POSTs | B2 |
| Refused B becomes draft | Deny B after A | Refusal remains exclusive | No SQL, parameters, chart or result from A, zero draft fallback | B2 |
| Malformed short-link accepted | Submit mixed SQL/reference, neither, half range and revision zero | Validation refusal before persistence | Exact 400 and zero inserts | A2, A5 |
| Saved definition loses bindings | Load all six binding roles, change title and save | Original definition preserved | Deep equality of independently authored definition and persisted revision | A3, B2 |
| Chart overwrites saved query | Edit a chart pinned to query revision 2 | Chart revision advances alone | Query pin and query revision unchanged, exact visualization survives reload | B2 |
| Pinned save corrupts prior revision | Save loaded revision 1 to revision 2 | Separate immutable cache entries | Revision 1 still returns original definition, revision 2 and latest return update | B2, U1 |
| History pairs wrong execution | Use seeded `42 → 77 → 42 → 77` navigation and save layout | Each display matches authored data | Exact values at each history position and zero extra layout executions | B2 |
| Layout edits duplicate work | Save with loaded, pending and failed execution | Existing state retained | `/execute` delta equals zero in all three cases | B2 |
| Later brush submits old pin | Save layout revision 2 and brush a new range | New request uses revision 2 | POST body revision and range equal displayed asset and brushed instants | B2 |
| Resize installation missed | Delay asset until after initial render, mount grid, resize | Grid responds at both widths | Exact persisted positions and changed measured grid width | B2 |
| Selection retry creates another asset | Fail Home selection after successful create, click Retry | One asset, repeated selection only | One create, zero redundant updates, two selection attempts | B2 |
| Empty or denied Home becomes starters | Select empty, denied and shared unavailable dashboards | Independent failure or empty presentation | Zero starter and dashboard executions in each applicable case | A3, B2 |
| Home loses useful siblings | Hold inventory, fail trends, retry individual section | Failures and Services remain visible | Exact failure links, preserved Service rankings, only affected retry request | A1, B2 |
| Obsolete callback changes new target | Hold A run/save, navigate B or relogin, release A | B remains authoritative | No A result, navigation, Recent write or latest cache mutation in new client | B2, U1 |

Required browser titles:

- `Workbench target isolation and refusal`
- `Workbench definition and chart round trip`
- `Workbench obsolete completion and conflict`
- `Dashboard immutable pinned and latest revisions`
- `Dashboard layout equivalence and navigation`
- `Dashboard resize and range execution`
- `Home independent sections and selection recovery`
- `Sharing exclusive targets and reauthorization`

**Exit checks:** C1–C4, A1–A3, A5, B2, U1.

---

# SLICE-3 — Validated URL State, Shared Investigation Lifecycle, Per-Field Facets & Trace Context

**Outcome.** A pasted URL, Back navigation, Share resolution and interactive filter change identify the same investigation. Obsolete work cannot replace it, and facet interactions cost only the work they request.

**Closes:** D, E, I, structured Observe validation, remaining short-link validation and RUM navigation. Q-1–5, RT-4–5, PERF-1, READ-1–3, AC-2, AC-I.

## 3.1 Router ownership

### Files

- `UI/spa/router.tsx`
- `UI/spa/lib/{time,queries,query,session,http}.ts`
- `UI/spa/routes/tenant/TenantLayout.tsx`
- `VerifyPage.tsx`, `ObservePage.tsx`, `TracePage.tsx`
- Query, Dashboard, Execution, Home and ShortLink route consumers
- `UI/spa/components/{FacetRail,InvestigationBar}.tsx`
- `S/short_link.rs`
- `V/control/search.rs`
- `A/observe/{service,sql}.rs`

Register `validateSearch` for every investigation route.

| Route | Validated identity |
|---|---|
| `/verify` | Absolute range, `VerifyFilter`, sort, direction, grouping, cursor, facet selection and rail visibility |
| `/verify/executions/$executionId` | Execution selection from SLICE-1 |
| `/observe` | Signal tab, absolute range, structured filters, ordering, paging, selected log, Metrics identity, RUM state and presentation |
| `/observe/traces/$traceId` | Trace ID, span ID, view, origin context and correlated-log selection |
| `/query` | Exclusive draft or saved target, complete ordered binds and range |
| `/dashboards/$dashboardId` | Dashboard identity, optional positive revision and absolute selections |
| `/` | Home selections and optional shared target |
| `/s/$linkId` | Valid opaque link ID. Resolve and pass through the same target validators. |

Use one typed parser/serializer for each route, shared by navigation and resolved short links.

### Validation decisions

- Apply defaults only when a field is absent.
- Reject unknown enums, invalid numeric encodings, nonpositive revisions, malformed IDs, malformed cursors and one-sided ranges.
- Preserve `facets=[]` or the existing explicit empty `facets=` as deliberately closed facets. Absence selects defaults.
- Represent multiple values as Router-serialized arrays. Delete comma splitting and joining.
- Preserve ordered columns. Normalize unordered selection sets by deduplicating and sorting.
- Validate predicate raw UTF-8 bytes before trimming.
- Accept only real RFC3339 instants. Preserve supplied fractional precision up to nanoseconds.
- Compare instants through integer epoch nanoseconds. Do not round-trip committed bounds through JavaScript `Date.toISOString()`.
- Resolve preset defaults once, then replace the route with absolute UTC bounds.
- Resolve local calendar start and end independently across DST.
- Validate exact trace and span hex identifiers. Keep leading zeros.
- Log selection stores `{ row_id, timestamp }` matching `ObserveLogDetailRequest`.
- Use the generated sort and group unions. Verify defaults to `recorded_at` descending. Traces and Spans default to `start_time` descending.
- Reject malformed navigation before mounting analytical query observers.

Delete page-local `useSearch({strict:false}) as ...`, permissive enum fallbacks, local cursor-history ownership and invalid-range fallback reads.

An invalid route renders a typed problem with zero analytical requests. A valid route containing invalid SQL is rejected by Rust before Oracle submission.

Keep the opaque short-link URL through initial resolution and reload. User navigation creates the corresponding ordinary validated route.

## 3.2 Shared investigation lifecycle

Create one shared controller hook in `UI/spa/lib/investigation.ts`, using existing Query options, session controller and Router navigation.

```ts
type InvestigationPhase<T> =
  | { state: 'applied'; applied: T }
  | { state: 'applying'; applied: T; candidate: T }
  | { state: 'rejected'; applied: T; problem: ShownProblem };

type LiveState<Row> =
  | { state: 'paused' }
  | { state: 'following' }
  | {
      state: 'held';
      rows: readonly Row[];
      arrivals: ReadonlySet<string>;
    };
```

The hook owns drafts, candidate transitions, Live scheduling and hold interaction. Query owns all remote results. Router owns applied identity.

```ts
useInvestigationLifecycle<TSearch, TRow>({
  applied,
  buildQueries,
  navigate,
  rowIdentity,
  liveEnabled,
})
```

The page supplies domain-specific request construction. It does not implement polling or transport.

### Apply

1. Normalize a candidate and remove continuation state when population or ordering changes.
2. Keep the previous applied result visibly identified.
3. Start candidate page and independent support reads through the same Query options used by ordinary navigation.
4. Pass each Query signal through the HTTP owner.
5. Commit the new validated route only when the candidate population read succeeds and its initiating scope remains active.
6. Preserve independent support failures.
7. Reject invalid candidate SQL without replacing the previous applied result.
8. Cancel obsolete candidate work on edits, navigation, disposal or identity changes.

Delete imperative `postVerify*`, `postObserve*`, manual success cache writes and separate Apply lifecycle flags in the pages.

### Live

- One visible ten-second scheduler per active investigation.
- Resolve one absolute window per cycle.
- Page one, summaries and active facets use that same window.
- Starting Live resets continuation both in the URL and observer identity.
- Freshness never suppresses a scheduled refresh.
- A cycle remains active until its issued reads settle. Coalesce ticks while active.
- Pause for brush, custom range, departure, hidden document and explicit Pause.
- Hover, focus, scrolling and open log detail retain displayed rows.
- Count distinct arrivals by execution ID or exact log identity. Repeated rows do not increment the count.
- Resume reveals the current authoritative page.
- Population or tenant change clears the hold and arrival set immediately.

Keep native retry policy of two transient retries with backoff. Provide explicit Retry after exhaustion.

### Resource refusal

Move refusal handling from the profile-only effect into the session-owned query error boundary in `lib/query.ts` and `lib/session.ts`.

A `SpaHttpError` classified `refused` evicts only the affected exact resource and its directly dependent projection. Suppress stale data in the refused view immediately. Avoid automatic remount/refetch loops.

Authentication expiry continues through the existing identity-reset path. Resource refusal must not sign the user out.

## 3.3 Independent facet ownership

Replace batch-keyed `verifyValues` and `observeFacetValues` caching with field-owned identities.

```ts
type FacetKeyInput = {
  domain: 'verify' | 'observe';
  signal?: ObserveSignalKind;
  field: string;
  from: string;
  to: string;
  filters: VerifyFilter | ObserveFilter;
  search: string;
  limit: number;
  cursor: string | null;
};
```

```ts
['tenant', tenant, viewer, 'facet', normalizedFacetKeyInput]
```

`filters` contains the complete committed population with only the requested field's structured selection removed. Preserve the complete WHERE expression.

Batch simultaneous compatible field misses within the existing QueryClient lifecycle. One transport request may resolve several field promises. Each field receives its own result or problem. Cancel a shared request only when none of its field consumers remain active.

Use one field's continuation, request and field-specific search for subsequent pages.

### Server validation

At `VerifySearch::values` and `ObserveService::facet_values`:

1. Validate range, predicate and structured values once.
2. Validate fields and cursor ownership before scheduling work.
3. Deduplicate requested fields in first-occurrence order.
4. Bound Verify to its nine existing `VerifyFacetField` variants.
5. Bound Observe to nine distinct requested fields per batch, with eligible dynamic attribute fields validated by `facet_sql_expr`.
6. Enforce facet value limit `1..=100`, default ten.
7. Reject cursors for unrequested fields.
8. Dispatch at most one statement per distinct field in one wave.
9. Preserve independent section failures and a single Verifier-label batch.

Replace Observe decimal offsets with the existing `ObserveCursor` encoding.

```text
t   = tenant UUID
ctx = fingerprint(signal, field, range, self-excluded filters, search, limit, order)
k1  = exact bucket count
k2  = exact bucket value
k3  = absent
```

Use `ORDER BY cnt DESC, val ASC` and continuation:

```sql
cnt < $last_count OR (cnt = $last_count AND val > $last_value)
```

Apply continuation after grouping and fetch `limit + 1`.

Update Verify facet context to use the same self-exclusion rule. Reject malformed or mismatched continuation before submission.

### Facet UI

`FacetRail.tsx` renders selected values independently of the current returned page. Do not invent missing counts. Preserve deselection when the value is off-page or search returns no matches.

Verify service selection uses the same OR-within-field behavior as other multi-select facets.

Connect `observeAttributeKeysQueryOptions` to on-demand discovery. Do not run discovery on initial navigation. Debounce eligible value search for 300 ms and cancel the superseded request.

### Verify & Observe SQL consolidation (SLICE-3 amendment)

- Complete `VerifySql::page`, `timeline`, `verdicts`, `top_verifiers`, and keyset `facet` in `V/control/sql.rs`.
- Move Logs, Trace search, Span search, Trace summary, Trace detail, Overview, Metrics, and Home Services/trends SQL into `A/observe/sql.rs::ObserveSql` (mirroring `RumSql`).
- Replace `needs_reviews` substring matching with `compile_predicate_with_columns` identifier dependencies.
- Replace both Verify and Observe facet offset pagination with keyset `(count, value)` continuation (`cnt < $last_count OR (cnt = $last_count AND val > $last_value)`).
- Replace arbitrary first-100/200 attribute discovery samples with authorized native Arrow Variant batch folding (`BoundedQuery::fold_batches`, `sql-redesign-audit.md §11.9`).
- Project whole-trace bounds (`trace_start_time`, `trace_end_time`, nanosecond strings) on `TraceSpansPageResponse` before page continuation, and distinct sorted nonempty `services` on `ObserveTraceRow`.

### Verify ceilings

| Interaction | HTTP | Browser waves | Bifrost |
|---|---:|---:|---:|
| Default two facets | 3 | 1 | ≤5 |
| Closed facets | 2 | 1 | ≤3 |
| Page, sort or regroup | 1 | 1 | 1 |
| Open one uncached field | 1 | 1 | 1 |
| Close field | 0 | 0 | 0 |

## 3.4 Trace context and correlated evidence

Use one complete origin representation.

```ts
type TraceOrigin = {
  tab: 'traces' | 'spans';
  from: string;
  to: string;
  filters: ObserveFilter;
  sort: ObserveTraceSortField;
  dir: ObserveSortDirection;
  cursor?: string;
  facets?: readonly string[];
  facetOpen?: boolean;
};

type TraceSelection = {
  traceId: string;
  spanId?: string;
  view: 'waterfall' | 'tree' | 'graph';
  origin?: TraceOrigin;
  logScope: 'trace' | 'span';
  log?: ObserveLogDetailRequest;
};
```

Extend `TraceShortLinkState` to carry the corresponding typed origin and selected log.

`traceSpansInfiniteQueryOptions` must use:

```ts
['tenant', tenant, viewer, 'trace', traceId, 'spans', {
  limit: 10_000,
  highlight_from,
  highlight_to,
  highlight_filters,
}]
```

The continuation remains the infinite-query `pageParam`.

Exact detail remains keyed by `(tenant, viewer, traceId, spanId)`.

- Pass the complete origin across Observe, Trace view changes, Share, reload and return navigation.
- Use exact selected `TraceSpanDetailResponse.summary` bounds for span-scoped logs, including later-page deep links.
- Construct half-open bounds from integer nanoseconds. Include a zero-duration span by extending its end by one nanosecond.
- Span-scoped logs always require both trace and span ID.
- Trace-scoped correlation uses authoritative whole-trace bounds. Carry those bounds from the selected trace row, or project them alongside the existing trace-page response when entering directly.
- Delete the fixed ±60-second margin, current-time fallback and loaded-page approximation.
- No correlation request before the corresponding evidence bounds are available.

At `A/observe/service.rs::search_traces`, aggregate distinct nonempty authorized `service_name` values in the whole-trace aggregation. Return the complete sorted unique `ObserveTraceRow.services` list. `root_service` remains independent.

Replace `buildSpanHierarchy`'s repeated ancestor traversal with one indexed parent/child construction and an iterative three-color traversal. Mark only the actual cycle segment. Preserve descendants and unresolved parents.

`SpanSemanticIcon` uses `gen_ai_operation_name`, `gen_ai_request_model`, `db_system`, `http_method` and OTel `kind`. Remove name substring heuristics.

Keep earlier pages after failed Load More. Preserve the 26px virtualized waterfall, exact linked detail alongside page one and zero reads for loaded view changes.

## 3.5 Observe validation and RUM

In `A/observe/sql.rs::build_observe_where`, replace `filter_map` suppression with checked parsing.

| Field | Accepted values |
|---|---|
| Status | `UNSET`, `OK`, `ERROR`, or `0`, `1`, `2` |
| Kind | `INTERNAL`, `SERVER`, `CLIENT`, `PRODUCER`, `CONSUMER`, or `1`–`5` |

Normalize valid aliases before cursor fingerprinting. Reject the entire invalid selection before query submission, including invalid values in a self-excluded facet.

Reuse `S/rum.rs::RumExplorerQuery` and `RumExplorer`.

Preserve `cursor`, `event_cursor`, `occurrence_cursor`, `session`, `error`, `error_type`, app, tab and range through route changes and short links. Use each corresponding response `next_cursor`.

Label page lengths as displayed rows. Show population totals only when returned by the server.

## 3.6 Closure proof

| Failure prevented | Real trigger | Independent expected result | Reversion-sensitive assertion | Check |
|---|---|---|---|---|
| Invalid URL silently broadens work | Enter bad revision, enum, malformed tuple, reversed bounds and oversized predicate | Visible refusal | Zero analytical HTTP requests and Oracle submissions | B3, V1 |
| URL loses values or precision | Select `east,blue`, two services and nanosecond bounds, reload and navigate Back | Original structured values and instants | Deep-equal normalized request and exact original instants | B3 |
| DST changes population | Select calendar day across spring and fall transitions | 23-hour and 25-hour windows | Exact UTC boundaries and unchanged instants after zone toggle | B3 |
| Late Apply wins after navigation | Hold candidate A, apply B, release A | B remains active | URL, rows, totals and facets all equal B | B3, U1 |
| Invalid candidate erases evidence | Enter invalid boolean expression after valid population | Previous identified result remains | Exact previous IDs and `WYRD_VALA_400_QUERY_INVALID_SQL` | V1, B3 |
| Live overlaps or polls wrong cursor | Start Live from later page, hold across two ticks, brush | One first-page cycle and paused brush | Cursor absent, one active cycle, identical bounds, zero ticks after Pause | B3 |
| Held rows count duplicates | Hover or focus, insert two distinct arrivals and repeat one | Two arrivals | Counter equals two, rows remain fixed, Resume reveals exact new IDs | B3 |
| Refusal leaks cache or logs out | Revoke resource while session remains valid | Refused resource removed, siblings preserved | No stale resource, session valid, unrelated reads unchanged | U1, B3 |
| Closing facet refetches sibling | Open status and verdict, close status, open service | Zero close reads, one service read | Exact recorder counts and requested field arrays | V1, B3 |
| Duplicate field launches duplicate work | Submit repeated fields and invalid cursor | Distinct work only, malformed continuation refused | One statement per distinct field, zero on invalid cursor | V1, A1 |
| Facet paging loses selections | Select an off-page value, use real continuation, clear search | Selected value remains removable | Exact second-page values and retained selected control | B3 |
| Discovery blocks valid input | Hold search through 299 ms, change text, fail discovery | Only current suggestion request, valid manual Apply | No early request, obsolete reply excluded, manual result correct | B3 |
| Trace loses filters | Navigate from filtered Observe, switch views, Share and return | Complete original population | Exact `highlight_filters`, origin URL and zero local view reads | A1, B3 |
| Later span misses logs | Select later-page span beyond initial bounds with duplicate span ID in another trace | Exact correlated log population | Exact independently seeded log IDs and zero foreign-trace IDs | A1, B3 |
| Broken hierarchy mislabels descendants | Seed cycle, descendant and missing parent | Only cycle members marked | Exact cycle set, descendant preserved, one row per span | B3 |
| Wrong service count | Multi-service trace with one root Service | All distinct authorized Services | Exact sorted `services` array | A1 |
| RUM loses continuation | Navigate real session and occurrence pages | Correct subsequent records | Outbound cursor equals returned cursor, page count distinguished from total | B3 |

Required browser titles:

- `Investigation validated routes and calendar precision`
- `Investigation candidate cancellation and refusal`
- `Investigation Live hold and brush`
- `Facets independent cache and continuation`
- `Facets autocomplete and off-page selections`
- `Verify population authorization and restoration`
- `Logs selected detail and history`
- `Trace origin and exact correlated logs`
- `Trace tied pagination and malformed hierarchy`
- `RUM retained continuation and page labels`

**Exit checks:** C1–C4, V1, A1–A2, B3, U1.

---

# SLICE-4 — Observe & Metrics Analytical Correctness

**Outcome.** Every visible quantity preserves the metric, aggregation, unit, population and missing-value meaning produced by the analytical owner.

**Closes:** F, G, chart duplication and analytical interpretation defects. Q-1, Q-2, Q-5, Q-6, VIS-1, READ-1–2, AC-2, AC-I.

## 4.1 Overview request and response

### Files

- `A/observe/service.rs::{overview_section,metric_names,metric_points,metric_series,compute_metric_buckets}`
- `A/observe/sql.rs`
- `S/observe.rs`
- `UI/spa/features/observe/ObservePage.tsx`
- `UI/spa/components/Charts.tsx`
- `QueryPage.tsx`
- Dashboard and Home chart consumers
- `UI/spa/lib/{http,queries}.ts`

Submit the existing strict request shape.

```ts
{
  from,
  to,
  section,
  filters: {
    services,
    environments,
  },
}
```

Use all selected services and environments. Delete top-level `service` and `environment`.

Use `useQueries` for the fixed independent Overview section descriptors.

Retain eight independent section requests and one optional selector request. Do not merge the sections into a blocking response.

### Section semantics

| Section | SQL result | Rendering |
|---|---|---|
| `requests` | Named operations count and errors | Successful operations `count - errors` plus errors, or a single total series |
| `error_rate` | `100 × errors / count` | Percentage points, formatted once |
| `latency` | p50, p95, p99 duration in milliseconds | Distinct labeled latency series |
| `trace_totals` | `traces`, `spans`, `errors` | Exact named fields |
| `log_totals` | `logs`, `errors` | Exact named fields |
| `service_count` | `services` | Distinct nonempty Service count |
| `services` | Ranked service summaries | Name, operations, errors, error percentage and p95 |
| `failures` | Exact recent error spans | Time, Service, operation and exact trace/span link |

Retain `NAMED_OPERATIONS` for request, error and latency populations.

Split the combined `Requests | ErrorRate | Latency` SQL projection. Only latency computes the three percentile aggregates. The request and rate statements select only their required counts.

Remove sorted-map first-value extraction. Convert totals to section-specific typed projections in `S/observe.rs` using the existing `ObserveOverviewSectionKind` discriminator. Each section carries only its authored measurements.

An empty successful count is zero. A missing percentile, absent denominator or unavailable section remains absent.

## 4.2 Metrics contract

Keep `ObserveMetricSeriesRequest.group_by: Vec<String>`. Implement the complete ordered grouping tuple.

Introduce a closed aggregation enum.

```rust
#[serde(rename_all = "snake_case")]
pub enum ObserveMetricAggregation {
    Avg,
    Sum,
    Min,
    Max,
    P50,
    P95,
    P99,
}
```

Use `Option<ObserveMetricAggregation>` on the request. The absent default is `Avg`.

Return the effective aggregation and temporality with `ObserveMetricSeriesResponse`.

Define a shared metric identity containing:

```rust
pub struct ObserveMetricIdentity {
    pub metric_name: String,
    pub metric_type: String,
    pub unit: Option<String>,
    pub temporality: Option<String>,
    pub is_monotonic: Option<bool>,
}
```

Use the existing recorded type and temporality spellings consistently across names, points, series and route selection. Normalize recorded temporality once at the Rust owner. Extend the relevant request projections with optional identity constraints for exact selection.

A name-only request may resolve an unambiguous population. If multiple incompatible identities match, return a typed validation problem requiring an exact selection. Never choose the first identity or combine them.

`metric_names` groups by the complete identity. `metric_points`, `metric_series` and group-key discovery preserve it.

Keep the selected metric independently of the first 100 discovery entries. Absence from that page does not clear selection or issue an unfiltered fallback read.

### Group selection

For `group_by = [k1, k2, ...]`:

- Validate each key through `facet_sql_expr`.
- Reject duplicates.
- Materialize one bound expression per key.
- Group and order by the complete typed tuple.
- Preserve null distinctly from the string `"(none)"`.
- Use deterministic rank by population descending and tuple ascending.
- Fetch 21 groups for overflow detection.
- Keep up to 20 groups. If more than 20 exist, return the top ten and `truncated = true`.
- Bind selected group tuples back to the plot query using null-safe equality.
- Return every selected grouping key in `group_values`.
- Keep presentation labels separate from series identity.

Never treat a concatenated display label as the group identity.

### Aggregation matrix

| Recorded input | Supported operations | Required behavior |
|---|---|---|
| Gauge | All seven operations | Aggregate recorded finite values |
| Delta sum | All seven operations | Aggregate the recorded deltas |
| Cumulative monotonic sum | All seven operations | Convert to per-series deltas before aggregation |
| Cumulative nonmonotonic sum | All seven operations | Preserve signed differences between compatible consecutive observations |
| Explicit histogram | Avg, sum, p50, p95, p99 | Combine compatible bucket populations |
| Unsupported metric or histogram form | None | Explicit typed refusal |

Cumulative processing partition identity includes the underlying series ID and complete metric identity. Order by exact timestamp and stable recorded identity.

For a monotonic counter, a decrease begins a reset and contributes the current value. The first observed cumulative sample establishes the baseline and contributes no invented delta.

For histograms:

1. Require strictly increasing finite bounds.
2. Require `bucket_counts.len() == explicit_bounds.len() + 1`.
3. Require the sum of counts to equal the recorded count.
4. Require compatible explicit bound values before combining or differencing samples.
5. Reject incompatible populations atomically.
6. For cumulative samples, detect resets before subtraction.
7. Update counts, total and sum together only after validation.
8. Compute weighted average as aggregate sum divided by aggregate count.
9. Use the existing histogram quantile interpretation on the merged compatible buckets.
10. Never substitute an average for unsupported min/max.

A missing histogram sum cannot silently become zero for sum or average.

Change the existing helper to return a fallible result.

```rust
fn compute_metric_buckets(
    rows: Vec<RowMap>,
    aggregation: ObserveMetricAggregation,
    identity: &ObserveMetricIdentity,
) -> Result<MetricBuckets, WyrdError>
```

`MetricBuckets` is the typed internal map from canonical group tuple to ordered bucket start and optional finite value.

Delete the mutable `metric_type` and `unit` output parameters, `min(metric_type)` identity selection, raw string fallback aggregation and length-only histogram compatibility.

### Preserved cost ceilings

| Operation | Bifrost statements | Engine waves |
|---|---:|---:|
| Names and points | 2 | 1 |
| Numeric ungrouped series | 1 | 1 |
| Grouped or histogram series | ≤2 | ≤2 |
| Individually labeled series | ≤3 | ≤2 |
| Group keys or cadence | 1 each on demand | 1 |
| Empty group selection | 1 | 1 |

Carry compatibility evidence inside the existing selection or aggregation statement. No identity preflight query.

Retain complete scalar aggregation without a raw 20,000-sample cutoff, the 16 MiB plot ceiling and the existing bounded collector.

## 4.3 Chart meaning and rendering

Replace `primary`, `secondary` and generic `rate` interchangeability.

```ts
type Quantity =
  | { kind: 'count' }
  | { kind: 'fraction' }
  | { kind: 'percentage_points' }
  | { kind: 'milliseconds' }
  | { kind: 'metric'; unit: string | null };

type PlotPoint = {
  at: string;
  value: number | null;
};

type PlotSeries = {
  id: string;
  label: string;
  quantity: Quantity;
  points: readonly PlotPoint[];
};

type TimePlot = {
  from: string;
  to: string;
  intervalMs: number | null;
  series: readonly PlotSeries[];
  mark: 'line' | 'bar';
};
```

Formatting is exhaustive by quantity.

- Verify `failure_rate` is a fraction and receives one multiplication by 100.
- Observe `error_rate` and `error_percent` are percentage points.
- Latency uses milliseconds.
- Metrics retain their recorded unit.
- Counts use exact integer presentation.
- Null samples create gaps. Do not bridge them or plot them as zero.

`TimelineChart` and `MultiSeriesChart` consume this common meaning. Keep separate visual components only where rendering behavior differs.

Extract a single pointer-to-range implementation for both charts. Convert against the resolved full interval, clamp to the visible extent, reject empty drags and commit half-open ranges.

Use the server-supplied interval. Authored SQL without a known interval uses actual x-coordinate positions. Never infer cadence from the first two rows.

### Shared SQL result adapter

Keep one parser at `Charts.tsx::extractPlotTable` and export the typed adapter for Workbench and Dashboard.

```ts
type PlotTable = {
  columns: readonly { name: string }[];
  rows: readonly (readonly JsonValue[])[];
  truncated: boolean;
};

function extractPlotTable(result: JsonValue): PlotTable | null;
```

Validate row width and column selection. Show a projection error for malformed data or missing authored columns.

Delete `QueryPage.tsx::parsePopulatedResult`.

Render every requested `y` series for bars and timeseries, preserve optional grouping, respect selected mark and unit, and preserve the result table and truncation indicator.

## 4.4 Closure proof

| Failure prevented | Real trigger | Independent expected result | Reversion-sensitive assertion | Check |
|---|---|---|---|---|
| Overview ignores selectors | Select two Services and one environment | Exactly filtered population | All eight POST bodies contain nested arrays, exact filtered IDs/counts | A1, B4 |
| Rate displayed 100× too high | Seed 100 requests and ten failures | 10% | Visible value exactly `10%`, never `1000%` | A1, B4 |
| Latency plots error rate | Seed uniform 250ms duration and 10% errors | p95 equals 250ms | Latency series and tooltip equal 250ms | A1, B4 |
| Request bars double-count | Same 100-request fixture | 90 successful plus ten failed | Rendered stack sum equals 100 | B4 |
| Totals use map order | Seed 37 logs, three errors, 12 traces, two failures | 37 logs and 12 traces | Exact named totals and independent error values | A1, B4 |
| Missing data fabricated | Include empty bucket and zero-denominator bucket | Count zero, latency/rate gaps | Count point zero, sample points null, SVG path discontinuity | B4 |
| Services/failures reduced to lengths | Seed named ranked Services and error span | Real names and exact links | Exact ranked row contents and trace/span href | B4 |
| Group keys lost | Select region and runtime with overlapping labels | Distinct full tuples | Exact tuple set, group values and per-tuple values | A1, B4 |
| Type or unit populations merge | Same metric name with incompatible units or types | Explicit refusal or exact selected identity | No mixed series, exact selected values | A1 |
| Histogram combines equal-length incompatible bounds | Seed `[10,20]` and `[10,30]` | Refusal | No computed percentile or partial aggregate | A1 |
| Unsupported aggregation returns mean | Request min/max over histogram | Typed rejection | Exact rejection, no average substituted | A1 |
| Counter reset produces plausible wrong answer | Seed cumulative `10,15,3,8` | Deltas `5,3,5` | Exact nonmissing bucket values and sum 13 | A1 |
| Histogram count includes rejected samples | Supply incompatible or inconsistent counts | Entire affected aggregation refused | No count, sum or percentile from excluded sample | A1 |
| Discovery loses selected metric | Select metric outside initial 100 names | Exact selected request retained | Every points/series request retains the selected metric | B4 |
| Raw truncation changes result | Seed more than 20,000 scalar points with distinguishing final value | Full-population aggregate | Exact seeded sum and last relevant bucket | A1 |
| Group overflow exceeds policy | Seed 21 groups and distinguish rank ties | Deterministic top ten | Exact ordered group tuples, `truncated === true`, ≤2 statements | A1 |
| Chart loses extra y columns | Author multi-column bar and temporal plot | All requested values visible | Exact series count, labels, values and missing-point behavior | B4 |

Required browser titles:

- `Overview filtered analytical quantities`
- `Overview independent service and failure sections`
- `Metric values identity grouping and overflow`
- `Metric values discovery selection and reset`
- `Charts authored series gaps and brushing`

**Exit checks:** C1–C4, A1, B4.

---

# SLICE-5 — Shared Query/Collector Cleanup, Production-Shape EXPLAIN & Split Falsifiable Browser Journeys

**Outcome.** The shared analytical implementation rejects invalid work before submission, preserves exact result semantics, and supplies independently reproducible evidence for the production paths exercised by the browser.

**Closes:** All remaining §1.3 shared implementation defects, §3.3 EXPLAIN and Metrics gaps, historical `FIND-004-8/17` and `FIND-004-6/15/18` evidence obligations. Q-1–6, READ-1–3, PERF-1–2, AC-P, AC-I, AC-2.

## 5.1 Single predicate interpretation

### Files

- `A/query/{floor,collect,service}.rs`
- `A/observe/{sql,service}.rs`
- `A/analytics/service.rs`
- `V/control/search.rs`

Preserve the public predicate entry points used by existing callers.

```rust
pub fn compile_predicate(
    expression: &str,
    schema: &PredicateSchema,
) -> Result<String, WyrdError>
```

Introduce one checked internal representation at the existing predicate owner.

```rust
pub struct CompiledPredicate {
    pub sql: String,
    pub columns: BTreeSet<String>,
}
```

```rust
pub fn compile_predicate_with_columns(
    expression: &str,
    schema: &PredicateSchema,
) -> Result<CompiledPredicate, WyrdError>
```

The existing string-returning function delegates to it.

Use one parse per supplied expression and one domain-validation traversal.

- Check the original byte length before trimming.
- Parse exactly one permitted boolean expression.
- Collect resolved column identifiers during validation.
- Preserve literal dotted attribute keys separately from nested Variant paths.
- Reject placeholders, comments, subqueries, aggregates, window functions and trailing constructs.
- Keep query authorization separate from syntax and domain errors.
- Return `WYRD_VALA_400_QUERY_INVALID_SQL` for invalid expressions before Oracle admission.

Consolidate `normalize_predicate`, `parse_predicate_expr`, `check_predicate`, `check_domain_expr` and `check_domain_function` around the same grammar and scalar signature owner. Retain the generic caller-supplied column authorization boundary where existing callers require it.

### Scalar signatures

Do not admit arrays or structs through `ArgExpectation::Any`.

| Function | Required operand |
|---|---|
| `array_length` | Array and optional integer dimension |
| `cardinality` | Supported collection type |
| `array_element` | Array and integer index |
| `array_position` | Array, compatible element and optional integer start |
| `get_field` | Struct and valid field |
| `variant_get` | Variant and supported path key |
| `variant_get_text` | Variant and supported path key |
| Mathematical functions | Numeric-compatible operands |
| `coalesce`, `nullif`, `nvl2` | Consistent branch types with preserved return type |

The currently exposed domain schemas do not establish ordinary text columns as arrays or structs. Refuse those combinations instead of inferring a permissive unknown scalar.

Do not extend the public grammar or raw-query function allowlist as part of the cleanup.

## 5.2 Verify SQL and checkpoint ownership

Replace `needs_reviews` substring matching.

```rust
fn needs_reviews(
    filters: &VerifyFilter,
    group_by: Option<VerifyGroupBy>,
    referenced_columns: &BTreeSet<String>,
) -> bool
```

The review join is required only by:

- `VerifyGroupBy::PullRequest`.
- A nonempty structured pull-request selection.
- An actual referenced identifier among `pull_request`, `review_set`, `head`, `policy`, `pr_number`.
- A requested projection or facet that explicitly needs those fields.

A literal containing `head`, `policy` or `pull_request` cannot activate a join.

Compile once per request and pass the checked expression to page, summary and facet builders as applicable.

Consolidate selected-result SQL fragments at the existing shared analytics query owner, which Verification already imports.

Preserve distinct source dimensions:

| Caller | Selection dimension |
|---|---|
| Verify list and summary | Input `recorded_at` window |
| Home starter outcomes | Result `ended_at` window |
| Exact execution | Exact authorized execution identity |
| Drift predecessor | Exact binding with strict `(ended_at,execution_id)` predecessor |
| Group snapshot | Recorded `(execution_id,result_id)` only |

Share checkpoint selection using `last_value(... ORDER BY sequence, event_id) FILTER (WHERE event='checkpoint')` and exact result joins. Keep status ordering by `occurred_at,event_id`.

Never apply current checkpoint selection to SLICE-1 group evidence.

## 5.3 Shared time, binding and row projection

Move reusable SQL helpers into the existing analytics query module and import them from Observe and Verification.

Retain these signatures.

```rust
pub fn ts_param(at: DateTime<Utc>) -> QueryParam;

pub fn bind_str(
    params: &mut Vec<QueryParam>,
    value: impl Into<String>,
) -> String;

pub fn bind_in_list(
    params: &mut Vec<QueryParam>,
    values: &[String],
) -> String;

pub fn bind_i64(
    params: &mut Vec<QueryParam>,
    value: i64,
) -> String;
```

Use `SecondsFormat::Nanos` for timestamp binds and one exact UTC origin for `date_bin` and Rust-side bucket generation.

Add bucket iteration to the existing `BucketInterval` owner.

```rust
impl BucketInterval {
    pub fn starts(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<DateTime<Utc>>, WyrdError>;
}
```

Generate ordered starts while `start < to`. Reject invalid width, arithmetic overflow and overflow of the existing bounded grid. Never silently truncate the grid.

Replace duplicated `col_str`, `col_u64`, `col_i64`, `col_f64` and `col_ts` behavior with common checked row extraction at the analytics query owner.

Required values return `Result<T, WyrdError>`. Nullable values return `Result<Option<T>, WyrdError>`.

A missing required count, invalid timestamp or overflowing integer is a projection failure. Only a successful empty bucket receives a fabricated count of zero.

## 5.4 One bounded collector

Retain existing `BoundedQuery::run` and `BoundedQuery::run_keyed` public signatures.

Use one private execution path for:

1. Cancellation before dispatch.
2. Query controls and request identity.
3. `stream_scoped_query`.
4. `open_cancellable`.
5. Deadline and query fault application.
6. Row and encoded-byte accounting.
7. Terminal stream validation.
8. Settlement and resource release.

Extend `ResultCollector` with a closed output mode.

```rust
enum CollectionMode {
    Positional,
    Keyed,
}

enum CollectedRows {
    Positional(JsonValue),
    Keyed(Vec<BTreeMap<String, JsonValue>>),
}
```

Select the output mode before consumption. Decode columns once. Construct keyed rows while processing each accepted batch.

Delete the `run_keyed` positional JSON envelope followed by column rediscovery and per-cell copying.

Preserve exact existing byte ceilings, row limits, cancellation semantics, completion validation, test fault injection and positional output contract.

Do not introduce a second collector, a single-implementation trait or a new runtime.

## 5.5 Production-shape EXPLAIN

### Files

- `V/control/search.rs`
- `T/server_verification/pg_verify_search.rs`
- `T/server_registry/pg_observe.rs`
- Existing Oracle submission and file/partition observation owners.

The current test already audits timeline sorts independently of mandatory TopK. Preserve that correction.

### Production SQL builder

Extract the actual submitted list query at `VerifySearch::search`.

```rust
pub struct VerifyPageSql {
    pub sql: String,
    pub params: Vec<QueryParam>,
    pub row_limit: u32,
    pub executed_sql: String,
    pub executed_params: Vec<QueryParam>,
}
```

```rust
pub fn build_verify_page_sql(
    tenant: &str,
    request: &VerifySearchRequest,
) -> Result<VerifyPageSql, WyrdError>
```

Production search and EXPLAIN consume the same builder.

`sql`, `params` and `row_limit` describe the actual cursor-bearing production request, including lookahead.

`executed_sql` and `executed_params` remain the cursorless Workbench transfer.

Do not explain the Workbench transfer as a substitute for the production page.

Retain the existing canonical `build_summary_timeline_sql`, `build_summary_verifiers_sql` and `build_facet_sql`.

### Deletion criteria (SLICE-5 amendment)

- Zero recursive product SQL (`WITH RECURSIVE`) or existence-probe cardinality hacks.
- Zero `strpos` membership or ordering.
- Zero duplicated execution/checkpoint selection fragments.
- Zero substring-based column dependency checks (`needs_reviews`).
- Zero duplicated time grids or permissive required-count extraction (`unwrap_or(0)`).
- Zero offset-based facet pagination.
- Zero `group_by.first()`, `min(metric_type)`/`min(unit)`, `"(none)"` group identity, raw string aggregate fallbacks, or length-only histogram compatibility.
- Zero product query construction in TypeScript.
- Zero additional warm catalog reads.

### Required plan matrix

| Operation | Plain | Filtered | Real continuation | Bounded ordering mandatory |
|---|---|---|---|---|
| Verify list | Yes | Yes | Yes | Yes |
| Summary timeline | Yes | Yes | N/A | No |
| Summary top Verifiers | Yes | Yes | N/A | Yes |
| Verdict facet | Yes | Yes | Yes | Yes |
| Grouped Verify list | Yes | Yes | Yes | Yes |

Use real server-issued continuation from populated first pages. The filtered continuation fixture must have enough qualifying rows to issue a real next cursor.

Verify plain and grouped 50-row pages submit a 51-row lookahead.

### Structural plan inspection

Preserve indentation when splitting logical and physical plan bodies. Materialize a parent/child node representation carrying operator, attributes and children.

For every applicable scan, verify its own pushed predicate or a filter in that scan's direct input branch.

- `execution_inputs` must have both `recorded_at` bounds.
- `execution_events` must retain its sanctioned lower bound.
- `results` must retain its sanctioned `ended_at` bound.
- Filtered identities must reach their corresponding scan branch before aggregation where applicable.
- Checkpoint result identity must occur on the relevant join operator.
- Mandatory ordering must use the correct ordering tuple and bounded fetch.
- Inspect **every** physical `SortExec`, including timeline plans.
- A bare limit or scan `fetch` does not establish pruning.
- A filter belonging to a sibling operator cannot satisfy a scan requirement.

Retain `top_k_scan.rs::fmt_as` predicate visibility. Do not modify TopK execution to make the test easier.

### Negative controls

Run live EXPLAIN variants through the same Oracle owner.

1. Remove the input lower bound.
2. Remove the input upper bound.
3. Replace the checkpoint result identity join.
4. Remove bounded ordering.
5. Add an unbounded timeline sort.
6. Move an expected identity predicate to an unrelated sibling branch.

Each control fails for its intended reason. A different failure does not count as detection.

Keep the production plan as the positive control before every mutation family.

### Measurement correction

Delete filters that discard `oracle_read_table_cut` observations.

Capture the complete statement stream. Classify transaction framing, authorization, metadata and catalog activity separately after capture.

At one and fifty rows:

- Assert exact expected SQLx metadata work.
- Assert zero additional warm Oracle catalog statements.
- Assert exact expected analytical submissions.
- Exercise a deliberate additional submission and catalog lookup to prove sensitivity.
- Include aborted, failed and speculative work in whole-interaction recording.
- Preserve the existing actual PostgreSQL index-plan proof for `short_links_pkey` and `idx_short_links_tenant_expiry`.

For Observe, seed matching and unrelated physical partitions, including an out-of-window root. Record actual touched file or partition identities through the existing real Bifrost storage observation boundary. Compare them with the independently known fixture layout. Distinguish the matching scan from the whole-trace context scan.

## 5.6 Browser journeys split by failure mode

Replace the oversized scenarios in `UI/tests/board.integration.test.ts` with independently selectable cases. Maintain the real Rust launcher and existing fixture ownership.

Move shared setup and short request-hold helpers into the existing `UI/tests/support/` owners. Preserve the recorder's complete traffic observation.

Update `T/server_platform/identity_ui_e2e.rs::BOARD_INVESTIGATION_CASES` in lockstep. Remove the original two monolithic case titles only after their transfer assertions are assigned and retained.

### Successful late Metrics completion

The existing helper establishes server fetch and cancellation. It cannot establish a successful browser-side completion.

Use a browser-side test-only response-consumption gate installed before navigation.

1. Match the exact tenant, Metrics series endpoint and serialized request including `attributes.region`.
2. Send the genuine request with its original method, body, credentials and `AbortSignal`.
3. Allow Chromium to receive the real HTTP 200 and consume the native response body fully.
4. Hold the already-successful body-read promise immediately before its value returns to the production HTTP parser.
5. Independently assert that the received payload contains `us-east` and `eu-west`.
6. Select the ungrouped metric in the same surviving document.
7. Wait for the independently expected single ungrouped series.
8. Release the original successful body-read promise.
9. Observe successful production response parsing and completion of the obsolete operation separately from the current observer's state.
10. Assert the active chart, request identity and cache remain correct.

The gate may delay delivery of actual bytes. It must not fabricate a response, replace the body, disable cancellation, remove the signal or simulate a successful server result.

An aborted transport, aborted body read, missing parser completion or replaced document fails this case.

### Transport cancellation

Keep a separate request hold before browser delivery.

Observe the exact request's native abort signal and corresponding request failure. Require independently confirmed cancellation. An exception from `route.fulfill()` alone is an unexpected failure.

Do not classify arbitrary errors as aborted.

### Workspace switch

Use the real Account switch with equal bounds.

- Establish tenant A's populated chart and selected metric.
- Initiate held A work.
- Use Account to switch to B.
- Prove the document replacement and cancellation separately.
- Hold B names before rendering.
- Assert zero A names, choices, series, labels and Recent entries before B resolves.
- Resolve B and assert exact B data.
- Release the old transport and verify its actual classified outcome.

### Same-user relogin

Use real browser logout and password login for the same workspace and principal.

Keep identical Metrics parameters and seed distinguishable old and new values. Prove that the new session receives a newly created QueryClient, empty Recent and a new request despite identical keys.

Use a surviving browser context for the successful deferred-consumption case and document replacement for the transport-cancellation case. Never claim a destroyed document received a successful late body.

### Back and cross-tab logout

Use two actual tabs belonging to the same browser context.

- Load protected evidence and Recent in both.
- Hold Metrics in the first.
- Log out in the second.
- Verify credential-free notification and reconciliation.
- Navigate Back and exercise restored-page handling.
- Require protected content to remain hidden until reconciliation.
- Verify no A values return from the disposed client.

Keep `UI/spa/query-lifecycle.test.ts` as focused state-level evidence. Extend it with identical operation keys across same-user reset and explicit old-client/new-client cache assertions.

Mocked late promises alone cannot close the browser transfer obligation.

### Remaining transferred assertions

Reconcile every TASK-004 row in `P/acceptance.md:375–399` against the new case names and assertion locations.

Preserve these discriminating scenarios:

- Hold page, summary and facet requests simultaneously before releasing any.
- Assert the initial page renders while **both** support requests remain held.
- Compare all 50 ordered IDs and actual navigation targets.
- Include the restricted three-execution and privileged five-execution population control.
- Exercise actual brushing and Reset with reversed completion order.
- Demonstrate recovery by clicking Retry and observing the successful result.
- Compare exact saved definitions after conflict.
- Compare exact log populations across reused span IDs.
- Verify Metrics points pagination `50 → 10 → 50`.
- Verify at least six loaded Recent selections and one reselection produce five distinct entries with zero Recent reads.
- Exercise the actual later-page Trace link across a 10,000-start-time tie, failed Load More, successful Retry and final virtualized row.
- Check lost mutation replies with real authoritative readback, including failed readback.
- Preserve foreign-origin cancellation refusal before session resolution and same-origin single dispatch.
- Verify actual cold session lookup overlapping route module loading.

## 5.7 Closure proof

| Failure prevented | Real trigger | Independent expected result | Reversion-sensitive assertion | Check |
|---|---|---|---|---|
| Text accepted as array | Submit `array_length(status) > 0` and `array_element(status,1) = 'x'` | Invalid SQL | Exact error code, zero Oracle submissions | A4, V1 |
| Scalar branch erases type | Submit invalid `sqrt(coalesce(...))`, `nullif`, `nvl2` and mixed branches | Refusal | Invalid expressions rejected before dispatch, valid numeric controls succeed | A4, V1 |
| Literal triggers review joins | Compare `status = 'head'` with actual `head` reference | Only actual identifier needs review join | Production plan contains review relation only in applicable query | V1 |
| Timestamp precision empties grid | Seed fractional origin and bucket-boundary events | Exact half-open bucket population | Exact bucket starts and counts, sum equals independently seeded total | V1, A1 |
| Collection duplicates or loses cells | Feed identical positional and keyed projections | Same typed values including nulls | Exact row/value comparison and existing byte-boundary assertions | A4 |
| Cancelled read leaks resources | Cancel before submission and during real stream collection | No first submission, second stream settles | Probe delta zero before dispatch, cancellation and released resources during collection | A4, A3, B5 |
| EXPLAIN uses cursorless surrogate | Obtain real continuation and explain submitted query | Cursor predicate and lookahead present | Production params match submitted request, limit 51 for page 50 | V1 |
| Sibling predicate credited as pruning | Execute intentionally misplaced predicate control | Target branch rejected | Exact scan-local failure reason | V1 |
| Timeline bypasses sort inspection | Explain both timelines and live unbounded-sort controls | All sorts inspected | Unbounded timeline mutation fails even without TopK requirement | V1 |
| Catalog reads hidden by filter | Perform known extra catalog lookup | Probe records lookup | Positive control detects lookup, warm production count zero | V1, A1 |
| Whole-trace scan touches irrelevant files | Seed matching child, out-of-window parent and unrelated partitions | Exact qualifying and context populations | Compare touched file identities and exact trace order, durations and totals | A1 |
| Cancellation credited as successful late data | Delay consumption of real grouped 200 after browser receipt | Ungrouped view remains selected | Successful late parser completion, same document, one expected series, zero regional leakage | B5 |
| Arbitrary failure credited as abort | Cause a non-abort transport failure | Failure classified separately | Outcome is `failed`, abort case cannot pass | B5 |
| Previous workspace leaks into B | Real Account switch with equal bounds | Only B's data is visible | Zero A values before B delivery and exact B values afterward | B5 |
| Same principal reuses old client | Logout and password-login with identical parameters | New client and fresh request | Old client empty, new result distinct, Recent empty | B5, U1 |
| Cross-tab logout exposes restored content | Log out in sibling tab and use Back | Protected view hidden until reconciliation | No protected DOM or old cache after reset | B5, U1 |
| Support sequencing hides extra waves | Hold all three Verify POSTs | All start before any release | Three requests in one wave, rows before both support releases | B5 |
| Retry policy silently changes | Deliver three typed POST transient failures then click Retry | Initial request, two delayed retries and manual recovery | Exactly three automatic attempts, no fourth until click, successful fourth | B5 |
| Cache freshness introduces unrequested reads | Rerender pending, return fresh, return stale, change one input | Native Query lifecycle | One pending request, zero fresh requests, one stale refresh, only changed query refetched | U1, B5 |

Required browser titles:

- `Metrics lifecycle successful late body completion`
- `Metrics lifecycle confirmed transport cancellation`
- `Metrics lifecycle Account workspace replacement`
- `Metrics lifecycle same-user relogin`
- `Metrics lifecycle cross-tab logout and Back`
- `Investigation transport retries and cancellation`
- `Verify budgets independent support and probe sensitivity`

## 5.8 Live UI boot verification

After the targeted checks pass:

```bash
mise run dev:full
```

Use the actual embedded SPA served by the booted application. The configured task also prepares the sibling example application and generates its startup workload.

Verify manually through the running UI:

| Interaction | Required observation |
|---|---|
| Password login and initial Home | Selected workspace, visible independent sections and no runtime errors |
| Verify → Execution | Exact execution and result identity, compact load and selected evidence |
| Observe → Trace → Logs | Retained filters, exact selected span and correctly scoped logs |
| Metrics | Correct displayed unit, grouping and populated chart |
| Query → Dashboard | Explicit execution, saved revision, layout save and navigation |
| Share → Reload | Same resolved investigation and opaque URL |
| Logout → Back | Previous protected content stays hidden |

Inspect both 1280px and 1440px widths. Record the application URL, observed identities, visible results, product request counts, browser errors and any unavailable fixture.

A successful server startup alone does not close the live UI verification.

**Exit checks:** C2–C4, V1, A1–A4, B5, U1 and the targeted live boot observations.

---

# 4. Integrated handoff

## Required evidence for each slice

Record the following against the original task's acceptance entries.

| Evidence | Required content |
|---|---|
| Candidate | Base, working-tree checksum, changed-file manifest and cumulative delta |
| Ownership | Authoritative owner, removed duplicate state and affected consumers |
| Regression | Concrete production failure and the original failing observation where reproducible |
| Closure | Real triggering action, independently derived expectation and exact assertion location |
| Verification | Exact focused commands, selected cases, results and material limitations |
| Budgets | HTTP, browser waves, SQLx, Oracle submissions, engine waves and optional work |
| Structural review | Removed patch mechanisms, generated contract synchronization, prohibited production identifiers and rustdoc |
| Hot-path review | Added or moved waits, with governing allowance for each. Expected result is none. |

Do not overwrite historical verdicts or present their claims as current evidence.

## Completion criteria

| Slice | Independent acceptance condition |
|---|---|
| SLICE-1 | Recorded evidence identity and absence survive later work, cleanup, navigation, sharing and recovery. |
| SLICE-2 | Saved-target transitions are exclusive, authored definitions round-trip, revision entries remain immutable and layout equivalence preserves execution state. |
| SLICE-3 | Validated route state owns applied investigations, Query owns remote work, facet budgets hold and Trace preserves complete context. |
| SLICE-4 | Displayed analytical values match independently seeded quantities, units, grouping, resets and histogram compatibility. |
| SLICE-5 | Shared interpretation and collection are consolidated, production plans prove applicable pruning, and browser evidence distinguishes delivery, cancellation and identity reset. |

The independent closure reviewer must inspect the corrected owners and affected consumers together. Reopen previously accepted behavior only for a documented material defect or a changed dependency.

**TASK-004 remains `FIX_REQUIRED` until all five slices have executable evidence and an independent review returns `PASS`.** No implementation or verification result is claimed by this packet.
