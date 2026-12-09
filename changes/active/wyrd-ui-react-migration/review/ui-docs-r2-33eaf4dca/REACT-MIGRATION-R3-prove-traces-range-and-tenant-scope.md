# REACT-MIGRATION-R3 — Prove Traces range and tenant scope

Review candidate `33eaf4dca597826f520ab605821621ec70147391` against prior candidate `2dc4783ad5c34c803e1060056fe2b495c2a8aaef`, cumulative base `060713eadbcbb05b382a2ba303b39ec66d2b2da1`.

This task closes the two remaining evidence gaps from [R2 validation](findings-validation.md). The [original R2 task](../ui-docs-r1-2dc4783ad/REACT-MIGRATION-R2-close-board-and-journey-gaps.md), original migration inputs and approved carry-forward revisions remain the contract. Relevant authority is UI main integration rev 28, especially REQ-028, REQ-039 and AC-022, UI refresh rev 9, and existing tenant isolation. Retain all prior maintainer overrides and the Experiment detail deferral.

The reviewed production corrections appear sound. Extend the existing public seed and board browser journey to observe the two required boundaries. Change production only if those assertions expose a concrete violation, correcting its existing owner. Preserve the passing R2 cases and all other closed findings.

UI paths below are relative to `crates/wyrd/wyrd-server/wyrd-ui/`.

## FIND-REACT-MIGRATION-07 — Observe the Traces rate over its displayed bounds

**Diagnosed gap.** The original defect involved old Traces totals divided by the new window duration. R2 proves shared support invalidation through Logs and Verify, while the real Traces rate consumer remains unexercised. Observe computes minutes from its displayed range and renders `Spans / min`. The R2 statement dismissing rate assertions is inaccurate for this view.

**Owner and correction boundary.** Extend `app/lib/board.integration.test.ts` and the public seed in `crates/wyrd/wyrd-server/tests/integration/identity_ui_e2e.rs`. Use public OTLP trace ingestion, the real Traces route, existing chart brush/reset, support resources and recording proxy. Keep range identity and cancellation in `app/lib/board.ts` and the actual Observe consumer. Reuse the existing fixture and runner.

**Closure scenario.**

1. Seed distinguishable spans inside and outside a known fixed interval, with meaningful facet values. Open Observe Traces and establish visible settled totals and rate for the full range.
2. Brush to a narrower interval. Hold its support reply and observe the committed narrowed list. Previous rate, overview totals and facet counts must be absent while matching support is pending.
3. Settle matching support. Assert the rows, overview totals, timeline and active facet counts for that interval. Assert `Spans / min` against the seeded span count and actual resolved interval duration, accounting for the normal display formatting.
4. Drive reset with a superseded support read still pending and release replies out of order. Assert the restored range's rows, totals, rate, timeline and facets. A superseded success or refusal must not replace the winning range's results.

The observations belong at rendered browser output and recorded production traffic. Shared hook tests may supplement these assertions. Correct the inaccurate rate exemption in the existing execution record and attach the new assertion locations and execution result without rewriting historical results.

**Evidence — PASS.** Tested revision `821e085e9`; no production change was needed. Fixture: `identity_ui_e2e.rs::seed_board` (line 958) ingests, through public OTLP `/v1/traces`, one root span per seeded record, each its own trace, every 30 s back from the seed instant. Spans are named `<service>-NNN`, and `status_code` alternates OK and ERROR (`board-a` 70, `board-b` 3). Browser: `board.integration.test.ts` `07 traces:` (line 379), using `overview()` (line 363), `facetCounts()` (line 370) and `holding().refuse` (line 182). Observations by step:
1. With `facets=status_code` over the default hour, the page shows `Spans / min` = `1.167` (70/60 via `fmtNumber`), `≈70 traces`, axis labels spanning 60 min, Status `error ≈35`/`ok ≈35`, and 50 rows.
2. After a drag with `/observe/support` held, the narrowed list shows exactly the seeded IDs inside the URL's `[from, to)`, between 1 and 69 of them. `Reading overview…` is shown. The Overview region is absent, no `≈70 traces`/`≈35` remains, and the rail has no counts.
3. After its replies are released, `Spans / min` equals `fmtNumber(inside / ((to − from) / 60 000))`, the detail is `≈inside traces`, the axis labels are the four evenly spaced UTC `HH:MM` of `[from, to)`, and the Status counts equal the seeded odd/even split inside.
4. A second drag stays held; Reset then holds its own reads. The reset replies are released first, then the superseded brush's, one as a success and one as a 403 problem. The hour's rate, `≈70 traces`, 60-min axis, Status counts and `alpha-000, alpha-001` rows remain, and no alert appears.
Result: passed [R3-J1] and [R3-J2]. Limit: the two superseded reads are aborted by `useBoard`, so Playwright's late fulfil reaches an abandoned request; the assertion proves neither becomes visible output. The R2 rate exemption is corrected in place in the R2 task.

## FIND-REACT-MIGRATION-17 — Isolate tenant identity in the browser transition

**Diagnosed gap.** The current browser test changes tenant and resolved relative window together and holds all source support before it can display. Its assertions can pass if a real route accidentally omits tenant from its scope. The equal-window hook test constructs its own tenant scope and cannot detect that caller error.

**Owner and correction boundary.** Amend the existing workspace transition case in `app/lib/board.integration.test.ts`. Preserve the two authorized real workspaces and their distinct data, actual Verify/Observe route consumers, browser history transition and request holds. Use exactly equal absolute bounds and equivalent filter/population selections across tenants, so tenant identity is the distinguishing request scope input.

**Closure scenario.**

1. On each of Verify and Observe, let the source workspace's support and active facets settle. Assert its distinct visible charts/counts/Verifier labels before changing workspace.
2. Start another source read that can complete after departure. Move in the same document to the destination with identical absolute bounds and population selections, holding destination support and facets.
3. As destination list data commits, assert that its support is loading and that source charts, counts and labels are absent. Verify destination requests actually start despite equal non-tenant inputs.
4. Release the superseded source success and refusal variants. Assert neither can become destination output or an error. Then settle destination support/facets and assert their distinct values. Preserve Back/Forward coverage at this boundary.

Keep a settled source result in the scenario, and keep time bounds identical through the transition. That makes the browser assertions protect the actual tenant key supplied by the route, alongside the existing hook tests.

**Evidence — PASS.** Tested revision `821e085e9`; no production change was needed. Browser: `board.integration.test.ts` `17:` (line 241) replaces the relative-window case. Both boards use one absolute `from`/`to` (seed − 1 h to seed + 1 min) and identical facet selections for `board-a` (source) and `board-b` (destination). Logs opens `severity_text,service_name` and adds `event_name,exception_type`; Verify opens `verifier_card_uid` and adds `subject_name,service_name`. Observations by step:
1. Source A settles: Logs `alpha 70`, `ERROR 35`, `INFO 35`; Verify `alpha-verifier@1.0.0 70`.
2. A opens two more facets in the same document, and both reads are held. The page then moves by history to B's URL, identical except for the workspace.
3. B's list commits with its own record. B's held requests all target `/t/board-b/`, and each held A request's path and query, apart from the workspace, appears among B's requests. B therefore started its own reads despite equal non-tenant inputs. `Reading timeline(s)…` is shown, the rail has no counts, and `main` has no `alpha`.
4. A's late replies are released, one as a success and one as a 403 refusal. The rail stays empty, no alert appears, and there is no `alpha`. B then settles to `beta 3`, `WARN 2`, `ERROR 1`, `not set 3` or `beta-verifier@1.0.0 3`, `beta-prompt 3`, `not set 3`. Back restores A's counts without `beta`, and Forward restores B's without `alpha`.
A route that dropped the tenant from its scope would compute equal scopes, start no B reads and show A's counts, failing step 3. Result: passed [R3-J1] and [R3-J2].

## Verification and hand-back

Use the existing `mise run test:board:ui` runner. For iteration, `WYRD_UI_BOARD_FILTER` can select the existing `07:` and `17:` cases. Run those focused cases through the emitted BFF, real Wyrd/Postgres and recording proxy. Run `mise run ui:check` for UI/test changes and the owning Rust formatting/lint checks for seed edits. Preserve all existing scenario assertions. Carry valid prior execution evidence for unchanged cases.

Record the assertion locations, exact command and filter, result and immutable tested revision. Identify public fixture inputs and expected visible outputs. If a focused case fails, record the trace-backed diagnosis and any production correction at its shared owner, then rerun the same case. A passing test with tenant and time range changing together leaves 17 open. A passing Logs/Verify test without the actual Traces rate leaves 07 open.

This task adds no UI controls, new product semantics, release work or broad journey-suite obligation. Further root-cause implementation work depends on a demonstrated failure of the required behavior.

**Commands.** [R3-J1] `WYRD_UI_BOARD_FILTER='07 traces|17:' mise run test:board:ui`: 2 passed, 11 skipped. [R3-J2] `mise run test:board:ui` at `821e085e9`: `identity_ui_e2e::board_ui_journey` passed 13 of 13 (234 s), preserving every R2 case. Before passing, the focused run failed twice on test mechanics, with no production defect: the rail selector missed `LiveFacetRail`, and the Verify label is version-qualified (`alpha-verifier@1.0.0`) because two versions share the name. [U1] `mise run ui:check`: 16 files, 80 tests passed. Seed checks: `rustfmt --edition 2024 --check` and `cargo clippy --locked -p wyrd-server --test integration --all-features -- -D warnings` are clean, and `git diff --check` is clean. Changed files: `identity_ui_e2e.rs` and `board.integration.test.ts`, plus this record and the R2 correction. No UI control, product semantics or production code changed.
