---
id: TASK-016
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [WF-1, WF-2, ADM-1, STORE-1, AC-4, AC-5]
depends_on: [TASK-012]
---

# Configure and test a destination

Expose 012’s scoped operations and destination records through the existing workspace administration surface. Extend `OperatorConnectionControl` and the existing connection and provider paths. Keep credentials with the connection owner. Supply one management path and provider fixture to 017.

**[Focused proof](README.md#focused-checks)** — Focus `server_platform/pg_operator_connection_routes` and Board. Reuse encrypted connection and attachment cases. Compare actual provider requests, separate Bifrost test records and configuration readback.

## Acceptance

1. **ADM-1, WF-1** — Create, page, inspect, edit and disable destinations with independent connection and destination scopes. Require write and use on attachment. Reject cross-workspace references and in-use removal. Return only authorized, redacted configuration.

2. **WF-2, ADM-1** — From browser and HTTP, invoke the unchanged saved target with invoke alone. Test new and edited drafts with workspace write and invoke plus use of the selected connection. Verify the actual target. Remove each grant and exercise the wrong scopes in AC-4. Denials, disabled targets, incompatible providers, disallowed origins and rate excess make zero provider calls.

3. **WF-2** — Confirm the target and real-page warning. Check synthetic content, Slack confirmation, PagerDuty acceptance and unknown timeout without resend. No implicit save, credential disclosure, binding or execution.

## Implementation and verification evidence

**Status: IMPLEMENTED** on `task/platform-console/TASK-016-destinations`, base `deb0346c3`. No migration was added: the change reuses the destination tables TASK-012 landed.

### What was built

- **Management.** `OperatorConnectionControl` owns create, page, read, edit, disable and delete at `/v1/tenants/{tenantKey}/destinations`. Creating, and any edit that selects another connection, also needs `connections:use` on that connection. A referenced destination answers `WYRD_DESTINATION_409_IN_USE`; a stale edit answers `WYRD_DESTINATION_409_CONFLICT`.
- **Test send.** `POST /destination-tests` takes a `saved` or a `draft` target. The existing `OperatorDelivery` and credential opener send it, so tests and reactions share one provider path. It sends one fixed `[Wyrd test]` message and never the stored template. An unanswered send within 10 seconds is `unknown` and is not repeated.
- **Record.** Each send stages one row in the new Bifrost built-in `bifrost.system.destination_tests` through the Scribe outbox, without waiting. It is separate from dispatch history, and direct SQL is refused to everyone but the System principal. Startup reconciliation adds the table to existing workspaces.
- **Browser.** Settings › Integrations opens Notifications, following study option C.
- **For TASK-017.** `WyrdTestServerBuilder::with_provider_endpoints_for_test` is the provider fixture, and `OperatorConnectionControl` is the one management path.

Surfaces are HTTP and browser only, because the acceptance names only those. No CLI, MCP or SDK surface was added.

### Acceptance

| # | Evidence |
|---|---|
| 1 | `destinations_are_managed_with_separate_connection_authority`: write without use, use of another connection, a scoped reader, a foreign workspace, a stale revision, in-use removal while active and disabled, and the audited decisions of a refused create. |
| 2 | `saved_and_draft_tests_need_exactly_their_grants`: invoke alone sends the saved target. For both a new and an edited draft, each of the three grants is removed, then write and invoke are limited to the saved destination, and use to another connection. The provider receives nothing for any of them. `refused_targets_and_rate_excess_reach_no_provider` covers changed, disabled and incompatible targets and the rate limit. `a_disallowed_origin_receives_no_request` covers the address policy. |
| 3 | `test_results_report_only_what_the_provider_answered`: exact PagerDuty event, Slack refusal, provider error, and one request for a timed-out test. The grants journey also reads back unchanged configuration and zero bindings, executions and dispatches. The Board case confirms the target and page warning, the kept draft, and the exact requests the provider received. |

Read cost: one destination page is one statement at 1 and 50 rows (`destination_pages_are_one_read_at_any_size`), read in order from the tenant name key without a sort or scan (`destination_reads_use_the_tenant_name_key`). Opening the page sends one destination request; connections are read only when an editor opens.

### Limits

- The test limit of 10 per minute per workspace is counted in each process, so N replicas allow N times as many. A shared count would need a migration.
- The study's "← Integrations" link is left out until an Integrations entry page exists. Last outcome, history and "Used by" belong to TASK-017.

### Commands

All passed on the final tree.

```bash
mise run fmt
mise exec -- cargo clippy --locked -p wyrd-spec -p wyrd-sql -p bifrost-storage -p bifrost-oracle -p wyrd-server-outbox -p wyrd-server-http -p wyrd-server-platform -p wyrd-server-verification -p wyrd-server -p wyrd-testing --lib --test server_platform --test server_transport --test server -- -D warnings
mise run dev:journey -- server_platform 'test(pg_operator_connection_routes)'   # 11 passed
mise run dev:journey -- server_verification 'test(pg_operator_delivery)'        # 15 passed, shared delivery path
mise run dev:test -- wyrd-server 'test(spa)'                                    # 6 passed
mise run ui:check                                                               # 109 passed
mise run codegen:check
WYRD_UI_BOARD_FILTER='Notifications manages destinations|Settings security studies|Workspace shell' \
  flock /tmp/wyrd-identity-providers.lock mise run test:board:ui                # 3 passed
```

Two more `cargo nextest` selections ran under `scripts/postgres/with-test-postgres.sh`:

- 104 library tests: `bifrost-storage` tables and catalog, `wyrd-server-bifrost` config, `wyrd-server-analytics` expiration, `wyrd-server-verification` operators, and every `destination` test.
- 32 journeys: `pg_openapi_contract`, `new_and_existing_tenants_receive_every_builtin` and `system_and_dynamic_tables_share_attribution`.

An earlier 93-test library selection also covered `wyrd-spec` errors, the Scribe outbox and `system_only_tables_admit_only_the_system_principal`. It had one failure, an invalid connection name in a new test fixture, which was corrected and passes in the 104.

`docs:generate` refreshed the error reference. The rest of `docs:check` was not run.
