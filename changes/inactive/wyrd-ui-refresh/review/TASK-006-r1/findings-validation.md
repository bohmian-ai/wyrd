# TASK-006 r1 findings validation

Subject: base 6f13dfc333fef02caa3157d30239e40314bf4974; candidate d5bb1b09e8b74f15b00c51a439487c638a3e88ea. Approved spec: revision 4. Original task: changes/active/wyrd-ui-refresh/tasks/TASK-006-platform-performance.md. Independently inspected source, affected consumers, assertions and all three discovery reports. The reviewed source is unchanged.

The maintainer-designated revised task-review skill, TESTING.md, implementation-execution.md and spec-driven-development.md govern. Historical execution-order wording creates no finding. Root and applicable nested instructions, owning telemetry/security/Bifrost authority, the approved spec, plan rulings, and the UI skill govern behavior. No additional public language surface, benchmark, durable coordination, generic framework or delivery guarantee is inferred.

## Dispositions

All original proposals below are CONFIRMED, with correction/proof scope narrowed where stated. IDs are assigned for this first round. Requirements remain settled; the recommendation is FIX_REQUIRED.

### FIND-TASK-006-1 — Automatic refresh repeats trace search

Source proposal: B1. Classification: INCORRECT. Authority: REQ-024 explicitly distinguishes 15-second metric refresh from explicit trace refresh; S05a.

Location: crates/wyrd/wyrd-server/wyrd-ui/src/routes/platform/ui/performance/+page.svelte:19-24 and +page.server.ts:39-78. An administrator leaves Memory, Verification, Bifrost or Gateway visible with traces available. The timer invalidates platform:performance, whose combined load always issues traces/search alongside metrics. Each idle page adds one Bifrost SQL every 15 seconds; even trace-only pages refresh automatically. Expected: the timer updates metrics while explicit viewer actions update trace results. Existing timer assertions count invalidations and the browser counts backend metric calls, so neither prevents the extra SQL.

Smallest correction: separate timer-driven metric refresh from trace refresh within the existing UI/BFF owners; keep explicit navigation/filter/reload actions effective. Do not introduce persistent state or another telemetry workflow. Closure: in a focused browser/load test, advance two visible refresh periods, observe metric reads advancing and trace-read count unchanged, then explicitly refresh/navigate and observe one trace read. Preserve hidden-view behavior and the existing one-batch query guard.

### FIND-TASK-006-2 — Coarse alignment misclassifies stale current views

Source proposal: B2. Classification: INCORRECT. Authority: REQ-020 metric meaning; REQ-024 recent samples older than 60 seconds are stale; S03b/S05a.

Location: crates/wyrd/wyrd-server/src/components/platform/telemetry/metrics.rs, Window::of alignment at approximately 305-310 and closed at 591-598; UI performance.ts RANGES. The default six-hour request ending at 12:09 aligns its end to 12:00. If the last returned point is at 11:40, closed computes recent=false from the aligned end and falls through to Live. Expected: this current view is stale. This directly follows the production branches and does not depend on a particular Prometheus lookback implementation. The existing stale test uses the default 15-second step; UI tests supply an already-stale flag.

Smallest correction: retain the current/historical meaning of the requested window before display-step alignment and use it for freshness, while continuing to return actual served bounds. Closure: deterministic adapter tests for a current coarse-step view with old points, fresh points and a genuinely historical window, plus the stale result rendered by the existing UI seam. No new sampler or metrics store is needed.

### FIND-TASK-006-3 — Range peak is an inexact browser aggregate

Source proposal: B3. Classification: INCORRECT. Authority: REQ-001 approved mock; UI skill server-owned aggregation; plan exact-aggregate rule; S03b/S05b.

Location: crates/wyrd/wyrd-server/wyrd-ui/src/routes/platform/ui/performance/+page.svelte:251-270; metrics.rs PanelQuery::of(MemoryPools). A 15-second retained scrape records a pool spike between the ten-minute display samples of the ordinary six-hour view. The browser computes Math.max over those returned samples, so the displayed Peak in range can miss the spike. The added footer substitutes largest displayed sample for the mock's range peak; no recorded ruling authorizes that substitute. The retained backend measurements exist, so this is not a missing-server-data exception.

Smallest correction: the existing metrics adapter/backend owns the range peak and returns a typed aggregate for the UI to display; retain the batch and remove the substitute-semantics footer. Closure: feed a known narrow spike between display steps and show the correct retained-measurement peak across supported resolutions and replica populations. Test the adapter meaning and its UI rendering; no per-row reads or generic aggregation framework.

### FIND-TASK-006-4 — Subsystem search loses local request work

Source proposal: B4. Classification: INCORRECT. Authority: REQ-001 approved section trace panels; REQ-021/023 native server trace investigation; S01a/S05a.

Location: crates/wyrd/wyrd-server/src/components/platform/telemetry/traces.rs:159-164,186-195; UI performance.ts TRACE_SUBSYSTEM and performance/+page.server.ts:70-77. A real SDK SQL request uses HTTP POST /v1/query (wyrd-client/src/bifrost/query.rs:205-220). Its HTTP request root belongs to Http; local Bifrost spans retain a local parent. Search simultaneously requires an entry span and a Bifrost operation on the same row. Neither root nor local child qualifies. The analogous ordinary Gateway HTTP route has a local gateway.invoke span. Expected: a section can list its retained work and open its safe graph. Actual: relevant sections can say no traces while Memory's unfiltered graph remains readable. Existing real journeys inspect unfiltered results and the browser opens a trace only from Memory.

Smallest correction: select matching traces or appropriate subsystem entries through the existing single bounded server query, preserving fixed owner/table, time pruning, ordering and limits. Combine this with FIND-TASK-006-7's per-trace query correction rather than adding reads per trace. Closure: execute sampled real HTTP work, search the applicable subsystem and open that trace through Platform; assert unrelated subsystem work is excluded.

### FIND-TASK-006-5 — Connected metric-semantic proof is missing

Source proposal: B5. Classification: EVIDENCE_GAP. Authority: REQ-020; AGENTS.md connected journey proof; task S03a/S03b explicitly require actual emitted server series as well as fixtures.

Location: platform_telemetry.rs::fleet_metrics_are_safe_and_reauthorized_on_every_read; ui-pages.integration.test.ts::startFakePrometheus; metrics.rs::every_panel_renders_a_complete_query; task S03a/S03b evidence. The Rust backend returns a predetermined matrix for every query, and the browser backend manufactures values from query text. The syntax test checks balanced delimiters, placeholders and selector count. None consumes actual emitted measurements or establishes numeric reset/histogram/population results. These tests credibly prove transport, credentials, closed dimensions, UI wiring and authorization; they do not prove the connected metric semantics claimed by those scenarios.

Smallest correction: add bounded connected evidence consuming real emitted server measurements through the configured adapter path and asserting representative gauge/population, resettable counter and histogram results. An existing controlled backend is sufficient if it actually consumes and evaluates those measurements; this finding does not mandate a new production or test dependency, a generic evaluator, a metrics store or a benchmark. Record a focused candidate-bound execution. No production change is required solely for this evidence gap. Consolidate this proof with adapter corrections above and any validated metric-boundary defect.

### FIND-TASK-006-6 — Private peer guard leaves canonical metadata outside privacy validation

Source proposal: DOM-1. Classification: INCORRECT. Authority: REQ-021 same safe schema at private ingress; REQ-022 privacy before storage; REQ-024 record ceiling; security authority Platform telemetry.

Location: crates/wyrd/wyrd-server/src/components/platform/telemetry/traces.rs:428-452,462-520; grpc/capture_peer.rs:75-89. A private authenticated peer supplies an otherwise safe canonical record with customer.secret in scope_attributes, or content in scope/resource schema metadata. decode checks span/resource attribute maps, identity and selected fields; admits_diagnostic_frame additionally checks trace state, status text, events and links. It does not inspect scope_attributes, scope_name/version/schema_url, resource_schema_url/entity_refs, require the projection marker, or enforce the per-record ceiling. The canonical table stores these fields; its generic derivation validator concerns timestamps/promoted attributes and does not remove valid scope metadata. Thus the private guard admits prohibited stored content, even though the normal local producer is closed and read DTOs mask it.

Expected: the same complete closed record policy is enforced before private storage. Current peer negatives alter only span attributes or invalid IPC, so do not prove it. This is an explicit ingress safety boundary; the finding does not posit a malicious public caller or claim the current local producer emits secrets.

Smallest correction: complete validation of canonical diagnostic envelope fields, required projection metadata and per-record size at the existing policy/private-ingress owner. Preserve tenant canonical storage and existing transport. Closure: extend the focused peer admission test with safe canonical defaults, scope/resource metadata content, missing projection metadata and oversized records; every unsafe frame is refused before admission, and safe frames still pass. No new protocol or durable state.

### FIND-TASK-006-7 — Trace pagination precedes trace identity selection

Source proposal: DOM-2. Classification: INCORRECT. Authority: REQ-023 trace summaries; REQ-024 stable start-time/trace-ID pagination; S04b.

Location: crates/wyrd/wyrd-server/src/components/platform/telemetry/traces.rs:159-164,227-274. A distributed client trace makes two genuine Wyrd requests sharing one trace ID at different times. Both request spans are valid remote entries. With limit=1, SQL orders/limits entry rows, then the page-local set deduplicates trace IDs. Page one returns the later entry of T. Its cursor admits the earlier entry of T on page two, whose fresh set returns T again. Larger pages can underfill because duplicate entries consumed the row limit. Expected: each trace has one deterministic ordering position before cursor and limit. Existing tests cover distinct traces and within-page uniqueness only.

Smallest correction: choose one deterministic trace summary inside the existing server query before cursor/limit; reuse that owner for FIND-TASK-006-4. Preserve one SQL, SYSTEM_OWNER and time pruning. Closure: a real trace containing multiple server requests plus other traces, traversed with small pages over a fixed window, returns each trace once without losing other traces. This requires no durable deduplication state and does not extend delivery guarantees.

### FIND-TASK-006-8 — Diagnostic reads retain their own HTTP origin

Source proposal: SYS-01. Classification: INCORRECT. Authority: REQ-022 private diagnostic read/write origin and descendants excluded; security authority states diagnostic reads/writes are never themselves projected; S02c.

Location: crates/wyrd/wyrd-server/src/components/platform/telemetry/traces.rs:376-408; DiagnosticExport::on_start/on_end; platform_telemetry.rs:338-357. With collection enabled and the read sampled, an administrator searches or opens a diagnostic trace. Only the inner Oracle future carries diagnostic_work. The enclosing registered HTTP request span is already eligible and later persists. The journey explicitly permits the reads' HTTP edges and counts only bifrost.* rows. Expected: the diagnostic-read origin itself, as well as descendants, is excluded; audit and normal metrics continue. Actual inspection adds diagnostic records of that inspection. This violates the named boundary without implying an infinite recursion loop.

Smallest correction: mark/exclude the entire trusted diagnostic read at the existing request/projection owner, including its root, using internal context rather than public headers. Closure: repeat real Platform searches/details under known IDs, settle the outbox and assert none of those origins or descendants are stored; unrelated customer work is still collected and each permission decision is audited. Strengthen the existing journey rather than introduce a new recursion framework.

### FIND-TASK-006-9 — Unattached sink loss is uncounted

Source proposal: SYS-02. Classification: INCORRECT. Authority: REQ-021 boot before sink attachment skips/counts; S01b/S04a.

Location: crates/wyrd/wyrd-server/src/scribe_outbox.rs:1211 and its diagnostics_are_bounded_independently_of_tenant_spans test at 4104. Offering a diagnostic before attachment takes the None branch and silently drops it. Writer-local dropped health/metrics do not exist on that branch. Expected: skip and count immediately; actual: the test proves only no write and loss remains invisible. This is an explicit required lifecycle branch even though uncommon during normal serving.

Smallest correction: count unattached enabled-collection loss through bounded process-local state at the existing sink/telemetry owner, preserving disabled-collection semantics, no waiting and no startup buffer. Closure: extend the existing owner test to assert a counted unattached drop with no staged write, followed by safe post-attach delivery; preserve full/oversize counts and tenant independence.

## Coverage and proof reconciliation

A focused additional concern about BifrostDuration using the Gate request-opening histogram rather than the terminal stream histogram is REJECTED. The Gate producer distinguishes those two metrics; Bifrost authority defines the former as request opening, and the approved mock and shipped UI label it Gate request duration rather than completed query duration. No current DTO or chart claims that the query completed. Requiring a new terminal-duration panel would add an unapproved feature. This rejection creates no remediation work and does not substitute for FIND-TASK-006-5's required connected proof.

The primary and both selected specialists supplied complete reports. Their boundaries are sufficient: UI/metric contracts and general repository rules, sensitive platform/private persistence, and lifecycle/failure/expiration. No separate coordination, broad-repository or abstraction review is needed for an additional vote. The candidate reuses its existing outbox, authorization, canonical tracing and Forge owners without unjustified added durable machinery.

Independently counted: Overview has status plus one metrics batch, 8 cold backend panel evaluations (10 with a selected replica), and zero Bifrost data SQL. Memory/Verification/Bifrost/Gateway have status plus one metrics batch (7/5/6/4 panel evaluations) concurrently with one trace search, hence one Bifrost data SQL. Trace detail/cursor pages perform one platform call and one Bifrost SQL. Range/replica/section actions rerun those bounded loads. The current timer additionally repeats the search, as FIND-TASK-006-1 records. Authorization/catalog lookups and nonblocking audit writes are separate from these data-query counts.

Search has both time bounds, SQL ordering/limit and fixed SYSTEM_OWNER table capability; detail has trace-ID equality, seven-day lower bound and cursor/limit. No tenant selector, N+1 or unbounded browser fetch/sort is introduced. Metrics and trace reads are concurrent after status. Existing query-count tests at ui-pages.test.ts:1942 and :2049 protect load/cursor calls; adapter tests protect panel call count. Counts alone do not repair trace selection/pagination or timer behavior.

Credible existing proof covers native single/multi-replica collection and identity, disabled collection, independent producer cap/oversize drop, tenant outcome preservation, platform token separation and live grant revocation including cache hits, one metrics-batch decision, safe local projection, bounded metrics failures/cache, trace visibility/partial ancestry, and physical expiry through TASK-009. C9's real Forge scenario expires only the old system-owner diagnostic partition while retaining recent diagnostics and old tenant spans. No new ingest/query wait is added: projection/try-stage is synchronous and nonblocking; existing outbox ACKs remain in workers, Oracle reads remain caller-requested bounded work, and Forge expiration remains background maintenance.

Accepted mock differences remain those justified by absent server data, REQ-020, or recorded rulings. Unequal replica capacity cannot truthfully share a scalar threshold; the spec's population constraint justifies omission. The real trace viewer, pager and coverage note follow the approved behavior. Shared shell width belongs to its separate task. The sampled-peak substitute is the retained unapproved difference. Source comparison and supplied capture evidence support remaining layout coverage; no new capture was performed here.

The final verdict matrix should mark REQ-001/S05b affected by FIND-3; REQ-020/S03a-b affected by FIND-2/3/5; REQ-021/S01b affected by FIND-9; REQ-022/S02a-c affected by FIND-6/8; REQ-023/S01a/S04b affected by FIND-4/7; REQ-024/S04b/S05a affected by FIND-1/2/6/7; REQ-030 authority/surface delivery and REQ-031/S01b physical-expiry seam pass their scoped checks. Cross-reference the complete findings rather than duplicate them in the verdict.

## Execution limits

Reviewed the actual diff and assertions. Supplied C1-C9 evidence is bound to runtime/test source unchanged between 6194e9d8b and the candidate; later changes are evidence and an owning architecture clarification. The orchestrator-supplied exact-candidate Clippy log ends exit 0. Local mise cannot create its trust symlink outside writable roots, so additional Cargo/UI/Postgres reruns are not claimed. This setup limit is not a product finding. Source-backed defects and missing connected assertions remain actionable despite passing recorded checks. No historical RED, benchmark or broad aggregate is required for closure. HEAD remains the immutable candidate.
