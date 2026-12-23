# CLOSE-002 r1 task review verdict

**Verdict: FAIL. Skill disposition: FIX_REQUIRED.**

Five validated blocking findings remain in candidate `5b08e84fad77b85e1f6bfbb6f7706fdcbedd5691`: `FIND-CLOSE-002-1` (Traces `approx_distinct(trace_id)` totals and trace facet counts are not labeled as estimates per `traces.md`), `FIND-CLOSE-002-2` (`vala-bifrost-redux` unit test `tables::tests::verification_tables_match_their_approved_schemas` still hardcodes the 7-column managed envelope and deterministically fails against the 8-column `MANAGED_COLUMNS` envelope), `FIND-CLOSE-002-3` (`architecture/bifrost-design.md:2362` still states `envelope_fields` has seven managed columns, contradicting line 63), `FIND-CLOSE-002-4` (`observe/metrics/+server.ts` passes `request.signal` directly instead of `untilDeparted`, `offerKeys` passes no `AbortSignal`, and `/observe/metrics` upstream cancellation lacks `abandoned` proof), and `FIND-CLOSE-002-5` (`verify/+page.svelte:100` writes `extra[column]` without checking `reading.get(column) === controller`, allowing a late-settling facet read to shadow a newer population). Approved behavior is settled; no `SPEC_REVISION_REQUIRED` is needed.

Findings are defined once in [findings-validation.md](findings-validation.md). Remediation: [CLOSE-002-R1-remediation.md](CLOSE-002-R1-remediation.md).

## Immutable subject and authority

- Repository root: `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh`, branch `change/wyrd-ui-refresh`.
- Base commit: `40fbc7387d50c9bb1c5e9a9369b3079623f65acc`.
- Reviewed candidate (r1): `5b08e84fad77b85e1f6bfbb6f7706fdcbedd5691` (48 commits in `40fbc7387..5b08e84fa`: 47 CLOSE-002 commits + `abad7e138` preserving `review/diag-review-sets/proposal.md`; 71 files changed, +6617 / -2835).
- Approved contract: `changes/active/wyrd-ui-refresh/spec.md`, `SPEC-wyrd-ui-refresh` revision 7 (`status: approved`); assigned obligations `REQ-001, REQ-005, REQ-007, REQ-008, REQ-009, REQ-010, REQ-011, REQ-030, REQ-032, REQ-033, REQ-034`.
- Original task & recorded evidence: `changes/active/wyrd-ui-refresh/tasks/CLOSE-002-observe-verify-reconciliation.md`.
- Governing authority: `AGENTS.md`, `sdks/wyrd-sdk-python/AGENTS.md`, `sdks/wyrd-sdk-ts/AGENTS.md`, `changes/spec-driven-development.md`, `agent_docs/maintainer-style.md`, `architecture/wyrd-design.md`, `architecture/bifrost-design.md`, `architecture/wyrd-security-posture.md`, `TESTING.md`, `.agents/skills/wyrd-ui/SKILL.md`, `changes/active/wyrd-ui-refresh/review/close-002-row-identity/proposal.md`, and the task-linked finalized design and page SQL owners under `changes/active/wyrd-ui-refresh/design/{closeout-002,closeout-001-sql}/`.
- Subject & navigation map: [subject.md](subject.md).
- Candidate HEAD remained `5b08e84fad77b85e1f6bfbb6f7706fdcbedd5691` throughout review start, discovery, validation, and final check. Working tree held only pre-existing uncommitted closeout-003 design drafts (`design/notes.md`, `design/closeout-003/`) outside candidate source plus this review directory; no candidate or source files were modified.

## Independent assignments

| Reviewer | Concrete boundary | Report / result |
|---|---|---|
| `behavior-rev` (Primary) | Full acceptance audit across REQ-001, 005, 007–011, 030, 032–034 and S1–S10, design-owner SQL fidelity, exclusions, scenario assertions/execution evidence, and repository/maintainer rules | [task-review-behavior.md](task-review-behavior.md) (1 proposed: `BEH-1`) |
| `domain-rev` (Specialist) | Persistent data (`wyrd_row_id` managed column, Scribe preprocessing/dedup/meter-v1), Oracle SQL-owned-time & Service population scoping, `ExecutedQuery.range` removal & SDK/MCP/codegen parity, architecture authority, Rust `StatementCapture` tests | [task-review-domain.md](task-review-domain.md) (2 proposed: `DOM-1`, `DOM-2`) |
| `invariant-rev` (Specialist) | UI/host state, cancellation/abort lifecycle (`untilDeparted`, `Streamed`, `offerKeys`, facet controllers), cursor paging (`wyrd_row_id` tie-breaking, URL state), `plot.ts` SQL-owned stats invariant, read/wave/HTTP budgets, hover preload, responsive/keyboard regions, removed-field reconciliation | [task-review-invariant.md](task-review-invariant.md) (2 proposed: `INV-1`, `INV-2`) |
| `ponytail-rev` (Validator) | Fresh independent validation of all 5 proposed findings, requirement coverage, proof strength, and specialist completeness | [findings-validation.md](findings-validation.md) (5 `CONFIRMED`, 0 `REJECTED`, 0 new blockers) |

Omitted specialists (`repo-rev`, `maintainer-rev`, `system-rev`) leave no coverage gap: cross-tier SDK/MCP/codegen/rustdoc rules were audited by `domain-rev` and `behavior-rev`; no new abstraction layer or distributed failure/recovery topology was introduced. No reviewer validated its own finding, and `ponytail-rev` discovered no new blockers beyond the five discovery proposals.

## Validated finding references

All retained findings are defined in [findings-validation.md](findings-validation.md):

- `FIND-CLOSE-002-1` (`MISSING`, `REQ-032` / `traces.md:220,277–278`) — Traces `approx_distinct(trace_id)` totals (`observe/+layout.svelte:492,501,526`) and trace facet counts (`FacetRail.svelte:65`) are not labeled as estimates.
- `FIND-CLOSE-002-2` (`REGRESSION`, `REQ-030` / `proposal.md` §6 / `AGENTS.md`) — `crates/vala/vala-bifrost-redux/src/tables/mod.rs:2029–2091` (`verification_managed_envelope` / `verification_tables_match_their_approved_schemas`) still asserts 7 managed columns instead of 8 and deterministically fails in `vala-bifrost-redux --lib`.
- `FIND-CLOSE-002-3` (`DRIFT`, `REQ-030` / `AGENTS.md`) — `architecture/bifrost-design.md:2362` still states `envelope_fields` has seven managed columns, contradicting line 63 (eight managed columns).
- `FIND-CLOSE-002-4` (`INCORRECT` / `EVIDENCE_GAP`, `REQ-032` / `metrics.md:165–166,241–245`) — `observe/metrics/+server.ts:33` passes `request.signal` directly without `untilDeparted`, `offerKeys` (`observe/+layout.svelte:383`) passes no `AbortSignal`, and `/observe/metrics` upstream cancellation has no server-side `abandoned` proof.
- `FIND-CLOSE-002-5` (`INCORRECT`, `REQ-033` / S7 / S10) — `verify/+page.svelte:100` writes `extra[column]` without checking `reading.get(column) === controller`, allowing a late-resolving facet response after `forget()` or facet close to shadow a newer population's facet counts.

## Reconciled acceptance matrix

| Approved requirement / task scenario | Result | Evidence / open findings |
|---|---|---|
| REQ-001, 005, 030; S1 (Overview) | **PASS** | 10 independent plain reads via abortable `observe/overview/support/+server.ts` (`untilDeparted` + `Streamed`), `approx_percentile_cont`, range-start bins, 12-row error-rate preview, full distinct-Service count, 390 px single-line truncation, `plot.ts` pure grouping, unit/native/browser/pruning/cancellation proof in `ui-pages.test.ts`, `ui-library.integration.test.ts`, `ui-pages.integration.test.ts`. |
| REQ-001, 032; S2 (Traces & Spans) | **FAIL** | Child-matching trace discovery, 5 plain overview reads, lazy facets, `untilDeparted` cancellation, paging, costs, and pruning pass. **Blocked by `FIND-CLOSE-002-1`**: `approx_distinct(trace_id)` trace totals and trace facet counts are not labeled as estimates (`traces.md:220,277–278`). |
| REQ-001, 032; S3 (Logs) | **PASS** | `wyrd_row_id` keyset paging (120 tied logs forward/back) and detail lookup, lazy facets, shared filter/range population, unit/native/browser/pruning proof. |
| REQ-001, 032; S4 (Numeric Metrics) | **FAIL** | Approved SQL calculations, `(metric_name, metric_type, unit)` selection, measured cadence refinement, `wyrd_row_id` point paging (120 identical points), lazy facets, native pruning proof pass. **Blocked by `FIND-CLOSE-002-4`**: `observe/metrics/+server.ts` omits `untilDeparted`, `offerKeys` passes no `AbortSignal`, and no test proves upstream `abandoned` on `/observe/metrics`. |
| REQ-001, 032; S5 (Histograms) | **PASS** | Single active histogram view, SQL-owned statistics/quantiles/heatmap/distribution, native pruning and browser journey proof. |
| REQ-007–011, 030; S6 (Overview copies & Dashboards) | **PASS** | Blanket display-range injection removed from Oracle (`ExecutedQuery.range` removed), SQL-owned time proven in `pg_analytics.rs`, Service population scoping preserved, Share drawer is 1 access read / 0 data reads, editing/revisions/sharing/concurrency journeys pass. |
| REQ-001, 033; S7 (Verify discovery) | **FAIL** | Shared execution source, cursor paging (51/50), Repository facet (ignoring same-name Service), lazy facets, time pruning, accepted-retry writer proof, statement budgets pass. **Blocked by `FIND-CLOSE-002-5`**: `verify/+page.svelte:100` lacks `reading.get(column) === controller` guard, allowing stale facet overwrite. |
| REQ-001, 034; S8 (Exact execution inspection) | **PASS** | Shared metadata, 50-ID session member paging in URL, drift context/history, on-demand inspection/actions, `StatementCapture` at 1 and 50 members (`verification_runtime.rs:8284`). |
| REQ-001, 034; S9 (PR UI) | **PASS** | Flat `bifrost.github.pull_request_reviews` read by provider identity, P1–P4 waves/budgets, exact generation pin (missing pin never substitutes latest), independent requirement read, removed `generation`/`members` consumers reconciled. |
| REQ-001, 030, 032–034; S10 (Connected navigation, rendering & proof) | **FAIL** | Overview/Traces/Verify/PR hover preload, keyboard reach, 390 px focusable scroll regions, `POST /v1/query` `StatementCapture` (`query.rs:2382`), library host checks pass. **Blocked by `FIND-CLOSE-002-4`** (`/observe/metrics` upstream cancellation) and **`FIND-CLOSE-002-5`** (Verify facet stale-overwrite guard). |
| Applicable repository, persistent-data, projection & authority invariants | **FAIL** | `wyrd_row_id` Scribe stamping/dedup/meter-v1 exclusion, SDK/MCP projections, `codegen:check`, `ui:check`, `fmt`, `lints` pass. **Blocked by `FIND-CLOSE-002-2`** (deterministic unit test regression in `vala-bifrost-redux::tables::tests::verification_tables_match_their_approved_schemas`) and **`FIND-CLOSE-002-3`** (contradiction in `architecture/bifrost-design.md:2362`). |

## Verification limits and convergence

This review performed direct diff, source, caller/consumer, schema, authority, and recorded-evidence inspection only; no runtime, build, test, or generator commands were executed. Candidate source remained immutable throughout. Recorded task limitations (S8 single-server `WyrdTestServer` `StatementCapture`, S9 TS wire counts paired with Rust `query.rs:2382` `StatementCapture`, Verify ID-mode non-pruning, writer-owned retry selection, S1 SSR placeholders) were reviewed and accepted under the approved spec and `AGENTS.md`.

This is the first review round (`r1`); no convergence assessment is due. All five validated findings are small, self-contained, and directly actionable in one focused remediation pass.
