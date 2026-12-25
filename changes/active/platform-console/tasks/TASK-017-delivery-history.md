---
id: TASK-017
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [WF-1, WF-2, ADM-1, DATA-1, AC-4, AC-5]
depends_on: [TASK-016, TASK-013]
---

# Retry a failed delivery and inspect history

Use 013’s binding selection, 016’s destination controls and 012’s snapshots and scheduler. Reuse 012’s `OperatorWorker` snapshot resolution and extend retained reads. Keep test sends and permission audit separate.

**[Focused proof](README.md#focused-checks)** — Focus `server_verification/pg_operator_delivery` and Board. Extend the existing rotated-credential case with the same provider receipts. Reuse 012’s worker checks. Cover the public edit, replica handoff and retained outcomes here.

## Acceptance

1. **WF-1** — Edit a single binding through the selected Card. Reload its new version and compare the effective override, sibling and prior version. Use an inherited default for the retry case.

2. **WF-2** — Trigger a scheduled partial failure. Edit destination and template, rotate credentials and retry on another replica. Compare dispatch IDs. Only the eligible failure uses the frozen target and text with current credentials. A new dispatch uses the edit.

3. **WF-2, ADM-1** — Through the public controls disable a destination between attempts. Verify a refused outcome and no further provider contact. Preserve eligible retry and deduplication behavior. Page actual outcomes and separate tests, batch latest for visible rows, select detail on demand and hide unauthorized siblings, provenance and provider bodies.

## Implementation and verification evidence

**Status: IMPLEMENTED** on `task/platform-console/TASK-017-delivery-history`, base `ee9979aaa`. No migration was added.

### What was built

- **Record.** The delivery worker stages one row per settled attempt in the new Bifrost built-in `bifrost.verification.deliveries`, through the Scribe outbox and without waiting. A row holds the frozen target, message source and channel, the outcome, a Wyrd reason code and any next attempt. It never holds a provider body. Direct SQL is refused to everyone but the System principal.
- **Reads.** `POST /destination-deliveries/latest`, `POST /destination-deliveries/search`, `GET /destination-deliveries/{dispatch_id}` and `POST /destination-tests/search`. Deliveries need `destinations:read` and `executions:read`. Both limits apply before rows are ranked, paged or returned.
- **References.** `POST /destination-references/search` lists the Card versions that keep a destination from being removed, and whether each sends its own message. It needs `destinations:read` on the destination and `cards:read`, whose scope limits the Cards listed. It reads the reference table TASK-012 landed, from PostgreSQL, because references are configuration.
- **Retry.** Retry stays automatic. The worker already kept the frozen target, resolved current credentials and refused a disabled destination with `destination_unavailable`. This change records those outcomes, including dispatches that spend their attempts or deadline. There is no manual retry control.
- **Browser.** Notifications has Destinations, Delivery history and Test sends. The directory shows each destination's latest outcome. Selecting a delivery reads its attempts, frozen and current target, message and readable siblings. Selecting a destination lists what uses it.

Surfaces are HTTP and browser only, because the acceptance names only those.

### Acceptance

| # | Evidence |
|---|---|
| 1 | Board `Registry edits one binding and keeps its sibling and prior version`: version 2 replaces one message. After a reload, each version shows its own override, the sibling keeps its schedule and default, and the comparison holds only the edited message. The retry cases use an inherited default. |
| 2 | `next_attempt_on_another_replica_uses_the_rotated_credential`: a scheduled partial failure, a public edit of channel and text, a rotation, then a retry on a second replica. The same dispatch ID sends the frozen channel and text with the new token, the delivered siblings are not sent again, and a later run uses the edit. Board `Deliveries retry the target they froze and stop at a disabled destination` repeats the edit and retry through the browser. |
| 3 | `disabled_destination_stops_its_retry_and_spares_the_sibling`: the disabled destination receives nothing more and its sibling still retries. `history_reads_cost_one_statement_and_show_only_readable_rows`: paging, foreign cursors, refusals, scoped readers, separate tests and no provider body. `destination_references_page_only_readable_cards`: 52 references paged once each, a reader of one Card seeing only that Card, and either grant alone refused. `ambiguous_pagerduty_retry_reuses_the_dedup_key` still passes. Board `Deliveries page outcomes, keep tests apart and hide unreadable rows` covers the same in the browser, and shows refused outcomes as unavailable, not as absent. |

### Read cost

| Probe | 1 row | 50 rows |
|---|---|---|
| Latest, history page and one delivery, each: Bifrost submissions | 1 | 1 |
| Same reads: PostgreSQL statements | baseline | identical |
| Test sends page, measured at 1 and 6 sends: Bifrost submissions / PostgreSQL statements | 1 / baseline | 1 / identical |
| Browser cold entry: product requests / session requests / waves | 3 / 1 / 2 | 3 / 1 / 2 |
| References of one destination, measured at 1 and 52: reference statements / all PostgreSQL statements | 1 / baseline | 1 / identical |
| Browser, choosing a destination: requests (its references) / waves | 1 / 1 | 1 / 1 |
| Browser, warm return: requests | 0 | 0 |
| Browser, opening history / next page / choosing a delivery: delivery requests | – | 1 / 1 / 1 |

The second wave is the latest-outcome batch, which names the rows the list returned. The test sets a ceiling of two waves and three requests at both sizes. It no longer compares wave counts, because an unrelated read can overlap both waves and make them count as one.

### Readings and limits

- Cards are immutable, so "edit a binding" is the next registered version with one message replaced. The test registers it through the public Card API; the console has no binding editor.
- The table is in the `verification` namespace, but tenant SQL cannot read it, because a row crosses two authorities.
- Each history request reads the tenant's System principal from PostgreSQL once, as query profiles do.
- Readers with both grants see a binding's override template.
- An attempt that crashed before settling, or was released at shutdown, has no row. HTTP reactions name no destination, so they need workspace-wide `destinations:read`.
- Test sends were measured at 6, not 50, because of the limit of 10 tests per minute.
- `destination_reads_seek_a_tenant_key` explains the references read over 20,000 references. It seeks `card_destination_references_by_destination` and reads Cards by key. That index holds no order, so the read sorts the one destination's references. Avoiding the sort needs an index the specification does not authorize.
- "Used by" names the Card whose binding must change, where the study names the Verifier. The stored reference identifies only the Card.
- Deleting a Card keeps its references, so a destination it used still cannot be removed, and "Used by" does not list the deleted Card. The delete behavior predates this task and is unchanged.
- The study's "← Integrations" link is still absent. The Test sends tab and the range filter are additions to the study.
- The sidebar already listed Integrations twice on the base, and both entries highlight on this page. It is unchanged here.

### Commands

All passed. The references read was added last. Lanes it does not touch were not repeated: the library selections, the SQL dispatch tests, and the built-in table and `--test server` checks. The operator delivery lane ran whole with that read in place, and its new journey was corrected and rerun alone.

```bash
mise run fmt
mise run codegen:check
mise run docs:check
mise run check:tenant-isolation
mise run ui:check                                                               # 145 passed
mise run dev:test -- bifrost-storage 'test(tables::)'                           # 70 passed
mise run dev:test -- wyrd-runtime 'test(permission::)'                          # 2 passed
mise run dev:test -- bifrost-oracle 'test(system_only_tables) | test(/gate::tests::.*(reserv|refus|public|internal)/)'   # 6 passed
mise run dev:journey -- server_verification 'test(pg_operator_delivery)'        # 17 passed; the added references journey passed alone
mise exec -- cargo clippy --locked -p wyrd-spec -p wyrd-sql -p wyrd-runtime -p bifrost-storage -p bifrost-oracle -p wyrd-server-outbox -p wyrd-server-auth -p wyrd-server-analytics -p wyrd-server-verification -p wyrd-testing --lib --test server_platform --test server_transport --test server_verification --test integration -- -D warnings
mise exec -- cargo clippy --locked -p wyrd-testing --test server -- -D warnings
flock /tmp/wyrd-identity-providers.lock env WYRD_UI_VISUAL_OUT_DIR=/tmp/t017/shots WYRD_UI_BOARD_FILTER='Deliveries|Registry edits one binding|Notifications' mise run test:board:ui   # 6 passed
```

Four `cargo nextest` selections ran under `scripts/postgres/with-test-postgres.sh`, after `db:migrate:all:inner`:

- 3 `wyrd-sql` integration tests matching `dispatch`.
- 1 `wyrd-sql` library test, `destination_reads_seek_a_tenant_key`.
- 32 journeys: `pg_openapi_contract`, `new_and_existing_tenants_receive_every_builtin` and `system_and_dynamic_tables_share_attribution`.
- 217 library tests of the touched server crates: verification operators and control, auth system reads, analytics collection and expiration, the Scribe outbox, Bifrost tables, catalog and config, and `wyrd-spec` destinations and errors.
