# CLOSE-003 execution state

Task: [CLOSE-003](tasks/CLOSE-003-cards-settings-integrated-closeout.md). Status: IN PROGRESS.
Authority is the task, [spec revision 8](spec.md) and the task's linked design
owners only. Evidence is recorded in the task's scenario entries; this file
tracks execution mechanics, progress and orchestrator decisions.

## Inputs

- Base: `change/wyrd-ui-refresh` at `9f1424463` (CLOSE-003 design inputs
  committed on top of `e1c339f74`).
- CLOSE-001: PASSED (maintainer, candidate e3563a285), already on the branch.
- CLOSE-002: maintainer instruction (2026-12-01) to treat `e1c339f74` (the
  FIND-CLOSE-002-4 remediation after r2 FIX_REQUIRED) as accepted CLOSE-002
  output. No r3 review record exists; this is the maintainer's ruling, not a PASS.
- Commits: the maintainer asked to commit often (overrides the task's "do not
  commit" line for local commits only). No push, merge to main, or review launch.

## Mechanics

- Streams run in separate worktrees `../wyrd-ui-refresh-CLOSE-003-<stream>` on
  `close003/<stream>` branches from the base, committing locally. Finished
  streams are merged into `change/wyrd-ui-refresh` by the orchestrator.
- Worker briefs contain only: owned scenario numbers (read verbatim from the
  task), the design owners those scenarios link, repository rules and the
  `$wyrd-implement` / `$wyrd-ui` skills. No orchestrator-added behavior.
  (CLOSE-001 restart 1 was discarded for violating this.)
- Orchestrator decisions cite the exact design passage; reversible local
  details are the worker's. Conflicts between approved readings go to the
  maintainer, quoted.
- At most three concurrent streams (cargo/Postgres load).

## Streams

| Stream | Scenarios | Wave | Branch | Status |
|---|---|---|---|---|
| cards | 1, 2, 3 | 1 | `close003/cards` | MERGED at 8a9356892 (head 481553a38; header time restored per decision 5) |
| admin | 9, 10, 11 | 1 | `close003/admin` | MERGED at a048c262e (head 23e373c4c) |
| rum | 13 | 1 | `close003/rum` | MERGED at e22e93392 (head f6f09a583; release proof added after one send-back) |
| home | 4, 5 | 2 | `close003/home` | IMPLEMENTED at 8a41d2675; merging change branch into home to resolve analytics conflicts |
| gateway | 6, 7, 8 (S8 Controls consumes admin Role pages) | 2 | `close003/gateway` | MERGED (head 244aa8a21) |
| analytics | 12 | 2 (started early: independent of cards/admin) | `close003/analytics` | MERGED (head 40c876ef0) |
| query-platform | 14, 15 | 3 (started early) | `close003/query-platform` | MERGED (head b9edc4bf4, evidence only; no drift found) |
| integrated | 16 + authority docs + final checks | 4 | `close003/integrated` | first pass merged at af254b915; fixing gate items 2,3,5,6; items 1,4 + visual diffs await maintainer |

## Orchestrator decisions

1. Wave order: gateway follows admin because task S8 says "Controls uses the
   later administration contract's on-demand Role pages". Home follows cards
   because both edit Service detail UI (S2 Overview, S5 Charts).
2. admin owns the layout `roleNames` removal and adds the shared Role page owner
   (BFF `settings/roles.json` + RolePicker); it makes only the minimal Gateway
   Controls change needed to build. Gateway stream consumes it (task S8, S9).
3. admin owns stale Settings Usage `object_content` consumers (task S11;
   closeout-001-state.md integration obligations).
4. Redacted issuer/Operator/platform lists: HTTP takes optional limit/after;
   without them it keeps the complete listing; response becomes a page object;
   client/CLI/MCP keep complete-list semantics, the client only unwraps. Every
   UI consumer always sends limit. Basis: delete-list.md row afdca2754
   ("bounded/redacted ... directories ... HTTP/UI consumers"; excludes
   "Client-surface expansion") and closeout-003/administration.md:78-81 ("do not
   ... add machine surfaces for the HTTP/UI-only optimization reads").
5. Card header keeps "registered <time>": the approved mock shows it
   (design/mock/src/pages/{Service,Model,Data,ServiceCharts}.svelte:28-29).
   Source: UI `cards.get_by_ref` returns the server's whole GetCardResponse
   (card + created_at/updated_at); hosts pass it through; no SDK change, no extra read.

6. S14 "Preserve actual SQL, population, chart and resolved range": "chart" is
   the source chart's query/population/range, not its visualization settings.
   Basis: spec REQ-006 "Open in Query ... preserves SQL, typed bindings, range and
   structured population context". No chart-config handoff is implemented.

7. Gateway Overview page may take its window from the URL instead of parent()
   only if it is the layout's single frozen resolved window (no second clock
   read); explicit refresh re-resolves and refreshes every section. Basis:
   gateway/overview.md:341 and :404-406.

8. Gate pass 2 follow-ups (local fixes; redesign returns to maintainer):
   recorder->outbox cycle broken by clearing the binding in Bifrost shutdown
   (strong hold kept); Oracle zero-file statistics diagnosed before any change,
   counted per file if per-range subtraction is the cause; small-outbox test
   boots restart from default capacity in the shared test-server builder
   (production saturation refusal unchanged, CLOSE-001 F4); gate-only
   table-definition cache miss diagnosed against the hot-path read-through rule.

9. Supersedes part of 8 after the read-only Codex review
   (review/CLOSE-003-diag/codex-fix-review.md): the small-outbox test-builder
   restart is dropped because outbox capacity is a production setting
   (config.rs:444/:1704) and the workaround would hide a boot failure; the
   production fix goes to the maintainer. Recorder unbind only after producers
   settle (or refuse further recording). File-count fix must cover the
   distributed aggregation path. Usage lookup keeps zero-read expectation.

10. Maintainer decision (2026-12-02): an `outbox_capacity` too small for the
   server to finish boot is rejected at config validation with a clear error
   naming the minimum; no boot retry. Small-capacity saturation tests use the
   smallest capacity that boots.

11. Maintainer decisions (2026-12-02):
   - The five extra test-server hooks (project_usage, backdateUsagePricing,
     withdrawPlatformPermission, removeSettledExecutionRow,
     bifrostReadDecisionCount) are sanctioned in TESTING.md; the strict
     control test stays.
   - The analytics.* MCP write tools (create, update, copy, archive, grant,
     revoke, set_maintainer) are removed; read/execute tools stay. Saving and
     sharing remain on UI/HTTP/SDK/CLI.
   - UI is accepted where it matches the approved closeout design; the
     maintainer reviews each mock difference personally.
   - Staging journeys (Py/Rust/TS) fill until the first refusal and prove
     recovery (Codex diagnosis: test defect, shared reserved share).

## Log

- 2026-12-01: state file created; planning inputs committed at 9f1424463.
- 2026-12-01: wave 1 launched (cards, admin, rum) with task/design-only briefs.
- 2026-12-01: rum returned IMPLEMENTED (8 commits, all focused lanes green). Sent back: S13 "latest-event release ... instead of lexical maxima" unproven for release.
- 2026-12-01: rum release gap closed (f6f09a583, journey 1/1, test:rum:journey green); merged into change branch at e22e93392.
- 2026-12-01: analytics stream launched early in rum's slot (no dependency on cards/admin).
- 2026-12-01: cards returned IMPLEMENTED (6 commits). Accepted: no CLI --order (task S1 names Postgres/SDK journeys only; TS SDK takes the typed request); Data drops Observe/Query actions (S2 "Data follows a referencing Verifier to Verify"); Repository index keeps its connection read (S3 removes it from detail only). Sent back: header "registered <time>" removal has no design basis.
- 2026-12-01: cards merged at 8a9356892. Generated `card-types.ts` auto-merged with rum's changes; integrated stream must run codegen:check. Home launched.
- 2026-12-01: analytics returned IMPLEMENTED (5 commits; pg_analytics 16/16, SDK/CLI/MCP journeys, native plans). Accepted: failure-not-zero shown by source (`?` propagation), stated as such in S12 evidence. Merged.
- 2026-12-01: query-platform launched early in analytics' slot. Home/Service Charts Open-in-Query handoff is re-verified by the integrated stream after home merges.
- 2026-12-01: admin returned IMPLEMENTED (12 commits). Accepted: `GET /platform/overview` (salvage afdca2754 platform/ui +page.server.ts). Sent back: (a) tenant/admin directory plan under the operator session picks full scan + sort (production defect; S16 native-plan requirement); (b) undiagnosed `stored_secrets` concurrency failure in a file this stream edited.
- 2026-12-01: query-platform returned IMPLEMENTED (no code change; existing proof rerun on 1482bd5b3). Merged. Integrated stream owes: Home/Service Charts Open-in-Query handoff after home merges; Verification/Gateway subsystem trace match only unit-proven (same check as Bifrost).
- 2026-12-01: admin fixes: dd62738f3 (operator_access policy on platform.tenants/principals rewritten to `USING ((SELECT wyrd.operator_session()))`, same predicate evaluated once; schema_check accepts it only on tables without a tenant policy; plans now indexed under operator_pool), e26612354 (stored_secrets test barrier counted all decrypts; now per-owner). Merged at a048c262e. Integrated stream: reflect the policy form in wyrd-security-posture.md if it documents operator_access; flag the readiness-check change to the maintainer. Gateway launched.
- 2026-12-02: home returned BLOCKED: everything passes except the Service Charts browser cancel (family scope: aborted query keeps running; 30 s deadline unenforced in both modes). Rejected as blocker: cause undiagnosed and the fix site is in scope (S14 "Correct integrated drift at existing owners"; REQ-006 cancel). Sent back with the diagnose procedure; redesign of Oracle execution, if needed, comes to the maintainer. Integrated stream owes: update the Focused verification `-t` selection (old journey names).
- 2026-12-02: gateway returned IMPLEMENTED (4 commits). Sent back per decision 7, plus native separate-currency proof (S7 "separate currencies").
- 2026-12-02: gateway fixes a11f1985a/244aa8a21: layout resolves `at` once and redirects; page never reads the clock; refresh drops `at`+cursor; native EUR/USD via retired-then-new price (server allows one active currency). Merged. Note for maintainer: initial Overview load costs one redirect round trip.
- 2026-12-02: home diagnosed with a read-only diagnostician: Oracle only checked deadline/cancel when the stream returned Pending; in-memory joins (CrossJoinStream) never yield. Fix 8a41d2675: `YieldingJoins` rule wraps joins in DataFusion `CooperativeExec` in the Oracle session template (affects every Oracle read). Regression tests at Oracle and server owners. Open for maintainer: overdue analytics run ends as edge 504 (edge 30 s timeout precedes the 30 s read deadline; route not staged).
- 2026-12-02: merging home conflicted with analytics (S12) in analytics routes/service/SQL and gen_schemas. An orchestrator `commit -a` recorded the conflicted merge (1bef0a5f3); it was removed by resetting the change branch to 0e3a551cc before any use. Home stream resolves by merging the change branch into close003/home.
- 2026-12-02: home merged at 32fba4bf4 (all seven implementation streams merged). Pre-commit review found the population resolver silently preferring `selections.scope` when `family` was also set, against the wyrd-spec field doc "Never set with `scope`"; orchestrator fix refuses the combination as WYRD_SPEC_400_VALIDATION (field `family`), asserted in pg_analytics::family_mode_aggregates_one_service_name_across_versions (1/1). Integrated stream launched.
- 2026-12-02: integrated first pass BLOCKED on gate (11 tasks). Fixed: stale tests/docs, rustdoc links, TS pack/format, llms index, Oracle fixture row id; all UI journeys green (ui-pages 54/54, ui-library 36/36, ui-rum 7/7); codegen/napi clean; authority docs reconciled. Merged at af254b915. Sent back: Bifrost harness vs storage.objects inventory (24), staging capacity test, Python usage tenant, nextest Postgres slots.
- Awaiting maintainer: (1) test-server hooks beyond TESTING.md's six sanctioned controls; (4) viewer offered analytics.* MCP write tools (save needs only bifrost_query:read) vs AGENTS.md "write tools need explicit scopes"; visual differences list (screenshots ~/.cache/wyrd-close003-integrated/shots/).
- 2026-12-02: gate pass 2: ~40 -> 15 failures (bifrost 5/364, test:wyrd 2, python 4 incl. 3 awaiting maintainer item 4). Fixes merged at b2d05a197. Sent back with decision 8.
- 2026-12-02: Codex read-only review: all merged test updates CORRECT (incl. e9d85f489, 8a41d2675, dd62738f3, e26612354); small-outbox workaround MASKS DEFECT; WIP unbind and pruning fixes incomplete; usage lookup undiagnosed. Corrections sent (decision 9).
- 2026-12-02: maintainer chose config-validation rejection for too-small outbox capacity (decision 10); sent to the integrated stream.
- 2026-12-02: outbox minimum 27 committed on integrated (1877c81a8). Decision 11 sent to the integrated stream with a final gate run.
