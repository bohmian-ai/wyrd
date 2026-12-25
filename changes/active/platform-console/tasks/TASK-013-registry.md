---
id: TASK-013
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [REG-2, WF-1, Q-1, AC-3]
depends_on: [TASK-012]
---

# Inspect an exact Card and its bindings

Use 012’s inventory, version and binding reads in the shared Card view. Extend registry list, exact lookup and `card_file`. Reuse 004’s dashboard execution. Supply version selection and return navigation to 014, 017 and 018.

**[Focused proof](README.md#focused-checks)** — Board and affected `server_registry` reads. Reuse SDK seeds and existing file byte checks. Apply the [Service chart limits](../design/product-reads.md#service-charts).

## Acceptance

1. **REG-2** — Open a seeded Agent from Home or Registry. Follow its exact Verifier from Verify and execution despite a newer version. Check UID, metadata, relationships, deep links and Back.

2. **REG-2, WF-1** — Switch versions with multiple bindings. Compare selected activation, templates and overrides to the registered version. Clear stale selection. Inspect the assigned kind bodies against real source, variables, capabilities and Repository identity.

3. **REG-2** — Open a Model file and compare preview and download bytes and headers. Refuse binary preview, foreign UID and denied linked content under their own permissions.

4. **REG-2, Q-1** — Load pinned and fallback Service charts and enter scoped Verify. Deduplicate visible reads, limit concurrency to four, preserve successful siblings and avoid another Card hydration.

## Candidate evidence (base `deb0346c3`)

No migration. No new route on the server besides the SPA path `/t/{tenantKey}/cards/detail`. `POST …/analytics/dashboards/execute` gains one preset, `{"service": {"service_uid"}}`.

Journeys are in `tests/board.integration.test.ts`.

1. **Exact links** — `Registry exact Card links and version bindings`. Home's Verifier link lists 1.0.0, 2.0.0 and the prerelease; a recent registration opens its own version. Verify and the execution page both open Verifier 1.0.0 with 2.0.0 registered. UID, metadata, both relationship directions and Back are checked.
2. **Versions and bindings** — same journey. Two bindings on one Agent version show their schedule, destination and message override; version 2.0.0 shows its default. A version switch clears the selection, Back restores it, and a stale binding or a UID of another version is named. Data source, Mcp endpoint and requested scopes, Prompt variables and Repository identity are read from registered Cards. The Repository is registered against the GitHub App mock.
3. **Files** — `Registry file previews and downloads`. Preview text equals the stored bytes and does not execute; both downloads equal the stored bytes, with `nosniff` and `attachment`. A binary file shows no preview and the server's reason.
4. **Service charts** — `Registry Service charts and scoped Verify`. Declared charts with the starters, then with the saved family dashboard. One failing chart leaves its siblings. One execute request and no further Card read. Each executed chart opens its SQL and binds in Query. Both links open Verify with only this Service's result.

**Differences from the planned wording**

- A binary preview is refused inside a 200 response (`content: null` and a limitation), the contract `pg_browser_sessions` and `pg_experiment_tracking` already pin. The 400 in ledger row 114 belonged to the retired BFF endpoint; the row now states the current contract.
- A Card outside the caller's grants answers 404, as an absent one does. 403 is the answer for a caller with no Card permission. The ledger row said 403 for both.
- An Mcp Card declares requested scopes, not capabilities. The page shows those and infers nothing.
- A destination's default message has no HTTP read before TASK-016, so a binding without an override says it sends the destination's default.
- Verify by Service lists results run under that Service's own credential or an accepted binding. An administrator's direct execution carries no Service name.

**Read budget** — opening Charts is one HTTP request, at most four panel reads at a time, deduplicated by executed query. `pg_analytics::the_service_preset_runs_one_version_beside_its_family_or_starters` pins the Bifrost reads (5 and 29) at one Card lookup and one layout lookup each.

**Hot paths** — no wait on PostgreSQL, Scribe, object storage or Vault is added or moved.

**Checks** — `ui:check`; `ts:typecheck`; `codegen:check`; `fmt:check`; `git diff --check`; `dev:lint` for `wyrd-spec`, `wyrd-server-analytics`, `wyrd-server` and `wyrd-testing`; Clippy on the `server_platform` test target and the `gen_schemas` example; `dev:test` for the starter definitions; `dev:journey` for the affected `server_registry` cases; `test:board:ui` for the three Registry journeys and the Execution, Home and Verify journeys whose pages changed.

**Not clean** — Clippy on the `server_registry` test target reports two `needless_borrow` errors in `pg_card_declaration_route.rs` (lines 4687 and 4734). They are on the base commit and this task does not touch that file.

## Review closure

Round 1, on `ea4a0324d`.

| Finding | Correction | Proof |
|---|---|---|
| 1. Back lost the Service's Verification list | The list comes from the URL (`list=verification`, or an open binding), not component state. | `Registry Service charts and scoped Verify`: select a binding, open Components, then Back through the binding, the list without it, and Components |
| 2. Service charts had no Open in Query | Each panel with an executed query links its SQL and binds. Query has no input for the Service population, so the page says the opened SQL covers every Service the caller can read. | Same journey: URL SQL and binds equal the executed panel's, no execution on arrival, and Run query returns rows |
| 3. Download proof bypassed the browser | The stub is gone. The journey presses Download and reads the file Chromium saved. | `Registry file previews and downloads`: saved bytes, status, `nosniff` and `attachment` for the text and binary file |
| Ledger row 114 | Wording corrected to the current `CardFilePreview` contract. | Same journey: 200, null content, and the server's limitation on screen |

**Checks** — `ui:check`, `test:board:ui` with `WYRD_UI_BOARD_FILTER='Registry'` (3 of 3), and `git diff --check`.
