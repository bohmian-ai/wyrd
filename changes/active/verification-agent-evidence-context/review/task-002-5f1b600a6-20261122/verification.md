# Review execution evidence

Candidate `5f1b600a656332403d2a8639998e25a6105d8c71`; reviewed source unchanged.

## Media selectors

Command: `mise exec -- cargo nextest run --locked -p wyrd-skald-agent -E 'test(/tool_media_/)'`.

Nextest run `2983e867-9d18-403d-b085-5a835843ae74`: 2 passed, 132 skipped.

- `request_builder::tests::tool_media_reaches_each_provider_natively_linked_to_its_call`
- `session_journal::tool_media_survives_conversation_journal_and_session_continuation`

These results establish execution of the existing assertions, not coverage of
counterexamples absent from those tests. No new tests or source edits were made.

## Tool contracts

Command: `mise exec -- cargo nextest run --locked -p wyrd-spec --lib -E 'test(/tool_sources_round_trip_and_select_builtins/) | test(/external_tool_scope_covers_only_its_exact_card_and_tool/)'`.

Nextest run `2af8f026-0e8a-4813-ad6a-c99eebd998ec`: 2 passed, 798 skipped.

- `auth::permission_scope::tests::external_tool_scope_covers_only_its_exact_card_and_tool`
- `card::agent::agent_spec_tests::tool_sources_round_trip_and_select_builtins`
