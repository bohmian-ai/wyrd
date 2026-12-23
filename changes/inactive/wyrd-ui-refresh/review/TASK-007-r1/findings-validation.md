# TASK-007 findings validation

Subject: base `64c0668ab3d5f215ec086f8eb940bf74267aafa6`, candidate `1e377e7a122854d28e9b36ad6c892b3c89adaeb8`, SPEC-wyrd-ui-refresh revision 4. Independently checked both discovery reports, their requirement references, affected producers/consumers and assertions against the immutable cumulative source. No new finding originated in validation. All five proposals are retained below; there are no rejected proposals or optional remediation items.

## FIND-TASK-007-1 — Typed binds cannot be authored in the workbench

Disposition: CONFIRMED from B1. Classification: INCORRECT. Authority: REQ-006, TASK-007 S03a.

Location: `crates/wyrd/wyrd-server/wyrd-ui/src/lib/query/Workbench.svelte:61–62,96–108,248–265`; downstream `src/lib/query-host.ts:249–266` and Query run action.

Starting with a new placeholder, the displayed missing bind is null. Entering `true` or `42` always takes editBind's string branch: numeric and boolean conversion requires the value to have that type already. No type selector or alternative authoring control exists. The form serializes that string unchanged; readRun accepts it and runRequest submits it. Even entering `null` yields a string, while clearing an existing non-null value does not restore null. Expected behavior is authoring the supported typed values through the UI while preserving literal strings. Actual behavior requires an externally constructed typed URL to create numbers or booleans. An engineer cannot supply the intended typed parameter for ordinary authored SQL; SQL casts are a query change that does not repair the bind editor.

Independent check: traced shownBinds → editBind → hidden JSON params → readRun → runRequest. Existing browser proof changes SQL but only reuses the example's timestamp string binds; it never authors a new numeric/boolean/null value. The schema's supported values are explicitly strings, numbers, booleans and nulls.

Smallest correction: fix type authoring at the existing workbench bind editor and keep the current typed form/protocol. Verify string, numeric, boolean and null values through a focused browser-to-real-query scenario, including a new placeholder. No server contract expansion is needed.

## FIND-TASK-007-2 — Editing SQL or binds leaves a stale shared URL

Disposition: CONFIRMED from B2. Classification: INCORRECT. Authority: REQ-006 and the wyrd-ui frontend rule that shared/reloaded investigation state lives in the URL; TASK-007 S03a.

Location: `crates/wyrd/wyrd-server/wyrd-ui/src/lib/query/Workbench.svelte:64–70,96–108,246`; `src/lib/query/SqlEditor.svelte:58`.

Open Query, edit SQL or a bind, then reload or share the address before another control or a successful Run triggers sync. SqlEditor updates its bound value, and editBind updates binds, but neither path calls the existing URL serializer. The address retains the old SQL/binds; readQuery restores those old values on reload. Expected behavior is restoring the current authored investigation. Actual behavior loses work or sends another viewer a different query. A later tab/range/limit change happens to synchronize the state and does not cover this supported sequence.

Independent check: traced the only sync call sites and readQuery/writeQuery. The URL round-trip test exercises serialization in isolation, not edit-to-URL propagation. No ruling accepts stale edited state.

Smallest correction: connect SQL/bind edits to the existing URL owner without issuing reads. A focused browser assertion must edit only these fields, verify the URL, reload, and recover the exact SQL and typed values without executing SQL.

## FIND-TASK-007-3 — Switching result views discards the configured chart

Disposition: CONFIRMED from B3. Classification: REGRESSION against the approved mock. Authority: REQ-006 and implementation-plan Maintainer hard rule 1; TASK-007 S03a.

Location: `crates/wyrd/wyrd-server/wyrd-ui/src/lib/query/Workbench.svelte:312–314`; `src/lib/query/ChartBuilder.svelte:25–32`. Mock: `changes/active/wyrd-ui-refresh/design/mock/src/pages/Query.svelte:29–38`; actual mock host `design/mock/src/App.svelte:157`.

After one run, configure Chart's type, axes, unit or title, open Results/Details, and return to Chart. Production conditionally destroys ChartBuilder on leaving the view; its local state is initialized again from the example/default on return. The approved mock keeps chart state in Query, and its host key includes route/example but excludes view. Therefore the mock preserves configuration through this exact sequence. Expected behavior is keeping chart settings while investigating different views of the same result. Actual behavior silently discards them and forces repeated configuration. The accepted RecordTable and editable-input differences do not authorize this lifecycle change.

Independent check: traced both production mount ownership and the mock's real host key, rather than inferring persistence from a state declaration alone. Current browser assertions check that the chart form appears, then leave it without editing settings.

Smallest correction: retain the current result's chart definition in the existing workbench workflow across view changes, preserving initialization for a genuinely new result/example. Verify settings survive Chart → Results/Details → Chart and that the transitions issue zero queries. This does not add durable saving or TASK-003 behavior.

## FIND-TASK-007-4 — Real accepted-query cancellation lacks journey proof

Disposition: CONFIRMED from B4 as an evidence gap only. Classification: EVIDENCE_GAP. Authority: REQ-006 run/cancel, TASK-007 S03a/S05b, root Testing rule and revised TESTING.md negative-flow journey requirements.

Location: `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.integration.test.ts:4612–4622`; affected production path is Workbench cancel → Query run action → node executor → TypeScript/native stream → server lifecycle.

The claimed cancellation journey holds the browser's POST in a Playwright route for three seconds before forwarding it. Cancel is clicked while that POST is held. Assertions prove local early abort and absence of displayed rows; they do not establish that a real accepted query is cancelled or settled. The executor integration's already-aborted signal also misses that seam. Expected proof is cancellation of an accepted, executing query through the production browser/BFF/SDK path, settlement of its server lifecycle and no late result, followed by a usable subsequent run. Available proof never reaches that condition.

Independent check: traced the route interception and assertions against the production forwarding/stream closure code. The source forwards request.signal and closes the stream, so this finding does not assert a production cancellation defect. Timeout coverage in the distributed profile journey does not prove browser cancellation propagation.

Smallest correction: add and execute a focused real-server browser journey using the existing server/browser fixture and controlled query lifecycle/completion. No production changes are required unless that proof reproduces a defect. Preserve useful early-abort coverage.

## FIND-TASK-007-5 — Source-permission truncation lets history bypass revocation

Disposition: CONFIRMED from DOMAIN-1. Classification: VIOLATION. Authority: REQ-026 current original table/Card/payload rights and revocation; architecture/wyrd-security-posture.md Resource and retained-data visibility; TASK-007 S02f.

Location: `crates/vala/vala-bifrost-redux/src/oracle/profile.rs:382–401`, especially line 389; consumer `crates/wyrd/wyrd-server/src/query/service.rs:329–339`. Bound: `crates/wyrd-spec/src/vala/query_profile.rs:29–30,65–72,280–281`.

A caller executes a profiled SELECT over 65 distinct authorized tables, for example a short UNION ALL of one projected column from each registered table. OraclePlanner authorizes every resolved source and record_sources captures every table scope. document then sorts/deduplicates and silently truncates the vector to 64. After recording, revoke a source right omitted by that cutoff while preserving another admission right and creator/history authority. Reopen checks only the retained vector and succeeds despite the revoked original source. Expected behavior is refusing after any original source revocation. Actual behavior drops an authorization obligation, exposing retained execution information outside the required current-source boundary.

Independent check: followed parse_select's collection of all table references and planner check_floor/read_and_materialize to record_sources; no source-count cap limits supported SQL to 64 tables. The default 64-KiB SQL bound admits this small query. The profile's display-node bound is unrelated. Permission Display omits object scope, so sort does not merge distinct table scopes; dedup preserves their distinction before truncation. The history service uses `.all` only over the now-incomplete vector. Ordinary one-table and payload revocation journeys do not cover overflow.

Smallest correction: keep bounded profile handling while ensuring incomplete source authority can never produce reopenable history. Preserve all authorization obligations or fail closed for retained history when they cannot be represented, without failing the original successful query or introducing a new SQL/table-count product limit. Use existing QueryProfile/recorder/history owners. Add focused real-server proof beyond the former cutoff and verify revocation of an otherwise omitted source refuses access; preserve ordinary creator/history/payload/key-ceiling cases.

## Coverage validation and limits

The primary review covers workbench/mock behavior, UI states/accessibility, shared RecordTable, client/wire projections and applicable rules. Domain review covers actual execution, partial terminal facts, Scribe loss isolation, retention, tenancy/source rechecks and the route query audit. Their scopes cover the materially affected boundaries; no additional specialist gap remains. The verdict contains the single reconciled acceptance matrix.

Existing evidence is usable for unchanged inputs: candidate `1e377e7a1` changes only task evidence after `a1f2ec35a`; that preceding commit renames internal field classes and records focused checks. No historical RED order is assessed. TASK-003 shared save/Service handoff and TASK-009 physical expiry remain explicit dependencies, not retained findings. Docker socket denial and pnpm StoreIndex setup failure prevented independent runtime reruns before assertions; neither is a product defect. No source or tests were changed.
