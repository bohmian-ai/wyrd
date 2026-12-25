---
id: TASK-024
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [ADM-4, DATA-1, PERF-2, AC-5]
depends_on: [TASK-023]
---

# Preserve Gateway calls when capture is saturated

Use 023’s controlled calls and the existing `GatewayInvocation`, ledger, capture and recorder. Remove the blocking reservation at its owner. Leave budget behavior unchanged.

**[Focused proof](README.md#focused-checks)** — Focus `wyrd-server-gateway/pg_invocation_tests` reserved and ordinary saturation cases plus the affected Board control. Compare provider dispatch, settled spend, actual Bifrost records and loss per workspace.

## Acceptance

1. **ADM-4** — Switch between metadata and directional payload capture. Verify prospective changes, explicit return to Metadata, redaction and field authorization both in storage and reads. Platform authority sees no customer content.

2. **ADM-4, PERF-2** — Hold reserved slots across normal and bound calls. Separately fill ordinary staging for successful and refused calls. Verify attributable drops, unchanged other tenant, dispatch and settlement, and resumed recording after drain. Capture adds no wait.

## Execution evidence (base `6e290899e`, code commit `31450cd4e` plus three review corrections)

A Gateway call no longer reserves or waits for recording space. Every capture mode stages its record after the answer, through the ordinary share of the Scribe outbox. A full share drops only the record and counts it against that workspace.

### What changed

- **Invocation.** Removed the capture reservation, its wait and its refusal. Normal, bound, metadata and payload calls now share one path. Budgets, limits and settlement code are unchanged.
- **Refusal code.** `WYRD_GATEWAY_429_CAPTURE_STAGING_FULL` is gone from the error catalog, generated clients and docs, because nothing can return it.
- **Outbox.** `stage_charged` moved from `Reservation` to `Outbox`. A streamed answer's memory is still charged once, and a dropped record returns it.
- **Shutdown accounting.** Abandoned items' bytes were subtracted twice when the outbox shut down at its deadline, which wrapped both byte counters. They now end at zero, pinned by `concurrent_shutdown_releases_reserved_losses_once`.
- **Binary content.** The finished record is admitted to the outbox first, without waiting or reserving. Only then does the call's own tracked task store its objects, still bounded by the call deadline. A shed record stores nothing. An admitted row is delivered once its objects settle, and loses its payload and references if they were not stored.
- **Slow storage.** A record keeps its request's outbox lane while it waits for objects, as the [security posture](../../../../architecture/wyrd-security-posture.md#audit-integrity-and-privacy) requires. A write waits at most 100 ms for them, then gives its writer back and is retried. Other lanes and workspaces keep flowing; later writes in the same workspace lane wait, and each waiting record can delay them until its call deadline plus one retry backoff.
- **Diagnostics.** Removed the `capture_slot` wait from Gateway telemetry and the capacity benchmark's metric list.
- **Console.** Controls → Capture is now an editor with its own draft, save and discard. Disabled and Metadata both show as Metadata only. Clearing both fields writes Metadata with no fields.

There is no migration. No hot-path wait was added; one was removed.

### Acceptance

| Criterion | Proof |
|---|---|
| 1. Switching, prospective effect, return to Metadata | Board `Gateway capture records exactly the chosen content of later calls` makes four real calls: with an unsaved Request choice, after saving Request, after saving Response, and after clearing both. The stored rows hold no content, request only, response only and no content. The three saves send exactly the expected bodies. Disabled opens as Metadata only, and an undone choice cannot be saved. |
| 1. A call in flight keeps the policy it was admitted with | `gateway_capture_policy_change_affects_only_later_admissions` |
| 1. Redaction | The same Board case sends a secret under `api_key`. The stored request holds the prompt and `[REDACTED]`, not the secret. `capture::tests::payload_capture_redacts_secrets_and_references_binary_content` covers both directions. |
| 1. Field authorization on reads | In the same Board case a viewer reads the outcome of all four calls and is refused their content. |
| 1. Platform authority | In the same Board case the platform operator's token is refused the content, the call metadata and the capture policy. |
| 2. Reserved slots held | `console_capture_pressure_preserves_dispatch_and_spend` holds every reservable slot while a normal and a bound payload call and a metadata call run. All three dispatch, settle $0.0018 in total and are recorded, with no loss. |
| 2. Ordinary staging full | `console_ordinary_capture_saturation` blocks the writer under a payload policy. A normal and a bound call still answer and settle, and an over-budget call still gets its budget refusal. Exactly three losses are counted for that workspace. The other workspace's counts and spend do not change. Recording resumes after the drain. |
| 2. Real Bifrost records under pressure and after recovery | Gateway journey `saturated_capture_loses_only_its_records_and_recovers` stops Scribe's log on a real server with the smallest outbox. Calls keep reaching the provider until the ordinary share fills and two records are lost. After recovery `bifrost.gateway.calls` holds exactly the calls whose records were kept plus a new one. The workspace status reports two losses, and the budget is charged for every call. |
| 2. Binary content under saturation | `shed_binary_capture_stores_no_object`: with the ordinary share full, the call answers, one loss is counted and no object exists. After space returns, the same content is stored with its row. |
| 2. Slow object storage | `waiting_captures_hold_back_no_other_lane` leaves more captures waiting for objects than there are writers. Records in every other lane are still written, no waiting call is recorded early, and once the objects are given up each call is recorded without references. `gateway_capture_work_ends_at_the_call_deadline` covers storage that never answers. |
| 2. Request affinity | `a_calls_writes_share_a_lane_and_calls_spread` checks that a capture waiting for its objects stays in its audit decision's lane. |
| 2. Memory of a captured stream | `captured_speech_stays_charged_until_its_capture_settles` and `outbox::tests::charged_items_are_taken_over_without_a_second_charge` |

Before this change the reserved-slot case returned `GatewayCaptureStagingFull` and never reached the provider, as recorded in [acceptance](../acceptance.md).

### Results

- `cargo nextest run --locked -p wyrd-runtime -p wyrd-server-gateway --lib --run-ignored=all` under `scripts/postgres/with-test-postgres.sh`, filtered to the outbox, capture and named PostgreSQL cases: 40 passed.
- `wyrd-server-verification` `pg_gateway_tests`, the bound-call consumer: 3 passed.
- `wyrd-capacity` Gateway diagnostics: 4 passed. `wyrd-server-gateway` telemetry with `--features bench`: 2 passed.
- `mise run test:board:ui` filtered to the capture case and `Gateway pages at every width and theme`: 2 passed.
- Clippy `-D warnings`, all features and targets, on `wyrd-runtime`, `wyrd-spec`, `wyrd-server-gateway`, `wyrd-server-verification`, `wyrd-capacity` and `wyrd-testing`: passed.
- `fmt:check`, `codegen:check`, `ui:check` (131 tests), `docs:test`, `docs:check:commands` and `docs:linkcheck`: passed.

After the verification, capacity and telemetry runs, only comment wrapping changed in the Rust sources.

After the third review correction, on the final code: all `wyrd-server-outbox` library tests and the Scribe `outbox_unit` cases passed, as did `fmt:check` and clippy on `wyrd-server-outbox` and `wyrd-testing`.

After the second review correction:

- `cargo nextest run --locked -p wyrd-runtime -p wyrd-server-outbox -p wyrd-server-gateway --lib --run-ignored=all` under `scripts/postgres/with-test-postgres.sh`, filtered to the outbox, all `wyrd-server-outbox` tests and the Gateway capture cases: 55 passed.
- `wyrd-testing` Scribe `outbox_unit` cases, `wyrd-server-verification` `pg_gateway_tests`, and the Gateway journeys for saturation, capture outage, capture accounting and captured speech: 39 passed.
- `fmt:check`, and clippy `-D warnings`, all features and targets, on `wyrd-runtime`, `wyrd-server-outbox`, `wyrd-server-gateway` and `wyrd-testing`: passed.

After the first review correction, and not repeated because the second changes no docs or TypeScript input:

- `docs:check` in full, including the build and accessibility check: passed.
- `ts:format:check`, `ts:lints`, `ts:typecheck` and `ts:napi:check`: passed. The format check first failed on `scheduled-drift-alerts-operator.test.ts`, which this task had not touched. The formatter's one line-wrap fix is included.

The corrections change no console code, so the Board cases were not repeated.

Not run: the full Board, SDK and workspace suites, and any benchmark.

VIS-1: the Capture section was photographed at 1440, 1280 and 390 pixels in light and dark, and the page was compared with the [approved study](../design/new_style/gateway-capture/review.md). It omits the Roles link, because that page arrives with TASK-019.
