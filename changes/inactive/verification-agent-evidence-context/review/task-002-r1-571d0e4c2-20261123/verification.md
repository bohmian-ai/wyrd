# Focused remediation review executions

Fixed candidate: `571d0e4c242d90896fa9c7c475152a149627cd34`.
Coordinator executes Cargo sequentially; reviewers inspect assertions separately.

## Provider/session content

`mise exec -- cargo nextest run --locked -p wyrd-skald-agent -E 'test(/tool_media_/) | test(=session_journal::a_tool_exchange_appends_as_one_turn_with_every_result)'`

Nextest `04350c86-db19-468a-b98d-3e278d542b46`: 3 passed, 131 skipped.

- `request_builder::tests::tool_media_reaches_each_provider_natively_linked_to_its_call`
- `session_journal::a_tool_exchange_appends_as_one_turn_with_every_result`
- `session_journal::tool_media_survives_conversation_journal_and_session_continuation`

Fresh passing assertions do not substitute for independent coverage/source review.
No benchmark run or performance claim; the maintainer waived benchmark work.

## Source selection contracts

`mise exec -- cargo nextest run --locked -p wyrd-spec --lib -E 'test(=card::agent::agent_spec_tests::same_exact_mcp_source_selections_form_a_union) | test(=card::agent::agent_spec_tests::tool_sources_round_trip_and_select_builtins)'`

Nextest `62a078de-11ac-4e68-b8b5-b3e22ca8f29a`: 2 passed, 804 skipped.

## Real hosted MCP journeys

`mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-mcp --test mcp -P journey --run-ignored=all --no-fail-fast -E 'test(=verification::pg_tests::an_mcp_tool_source_refuses_a_replaced_registration) | test(=verification::pg_tests::an_mcp_tool_source_calls_the_registered_server) | test(=verification::pg_tests::an_mcp_tool_source_unions_one_exact_registration) | test(=verification::pg_tests::an_mcp_tool_source_rebinds_on_a_later_attempt)'"`

Repository-managed Postgres lifecycle and migrations succeeded. Migration setup
run `76fe21b2-c7c4-4d03-8a99-df48a1b9abdb`: 1 passed, 139 skipped.

Journey run `b1be8ba2-2a33-4fe4-93fd-82495fd10412`: 4 passed, 59 skipped.

- `verification::pg_tests::an_mcp_tool_source_unions_one_exact_registration`
- `verification::pg_tests::an_mcp_tool_source_refuses_a_replaced_registration`
- `verification::pg_tests::an_mcp_tool_source_calls_the_registered_server`
- `verification::pg_tests::an_mcp_tool_source_rebinds_on_a_later_attempt`

No source edits were needed. The 9 focused capability tests and migration setup
test passed; broader supplied gate and language-journey evidence is assessed by
the independent reviewer rather than represented as freshly rerun here.
