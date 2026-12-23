# Which tests to delete

The maintainer confirms the gate already exceeds the hour. Proceed from assertion evidence. No baseline run is required. The maintainer agreed to the scope below subject to confirming equivalent surviving coverage. Keep disputed cases. No tests have been deleted.

The [expanded audit](reduction.md) lists 15 additional candidates separately from these 37. Filter the [ledger](reduction-candidates.csv) for `expanded` and `delete` to see each proposed survivor.

## Agreed scope subject to coverage review

**37 whole tests and three additional parameter rows.** The source scan covered all inventoried paths. The comparisons below are a reviewed shortlist, not an assertion that all other cases are necessary. Counts exclude fixture consolidations, duplicate lane executions and the conditional SQL cuts below.

| Area | Whole tests | Why |
|---|---:|---|
| [Server and HTTP](server-retirements.md) | 9 | Three redundant deployments, five gRPC smoke or owner duplicates and one extractor subset. Preserve tonic's server-feature coverage. |
| [Verification publication](verification-journeys.md#one-further-outright-retirement) | 1 | Identical helper, with one more refusal actor in the survivor. |
| [Bifrost and Vala](bifrost-retirements.md) | 5 | Two redundant database fixtures, one redundant guard lifetime test, one repeated helper and one test of literal values. |
| [SDKs](sdk-retirements.md) | 2 | Duplicate Bifrost credentials and equivalent lazy file construction. Also remove three redundant refund rows. |
| [UI and docs](other-retirements.md) | 3 | One weaker import scan and two ordered navigation subsets. |
| Trace and ID contracts below | 11 | Five repeated spellings, five ID cases and one self-checking fixture. |
| Shared client, Skald, tooling and SQL below | 6 | Two compile-only checks, two construction-only checks, one no-op and one file layout assertion. |

Start with the four server starts and two database fixtures. Then remove the redundant media lifetime fixture and the duplicate gRPC setup. Cheap unit deletions reduce review and maintenance costs. These cuts alone do not establish a sub-hour runtime. The installed CLI and 22 OpenAPI setups remain the larger consolidation opportunities. The updated [consolidation counts](journeys.md) exclude these deletions.

## Trace and ID cases

All retirements in this table are in [wyrd-spec/src/vala/trace/mod.rs](../../../../crates/wyrd-spec/src/vala/trace/mod.rs). The two ID modules import the same definitions. No wire format, parser branch or invalid input is being dropped.

| Retire | Surviving coverage |
|---|---|
| [345](../../../../crates/wyrd-spec/src/vala/trace/mod.rs#L345) `gen_ai_provider_name_matches_otel_spec`, 350 `gen_ai_system_instructions_uses_underscore_not_dot`, 355 `gen_ai_cache_token_keys_use_dot_subnamespace`, 367 `gen_ai_reasoning_output_tokens_key_matches_otel_spec`, 375 `server_and_error_keys_have_no_gen_ai_prefix` | [gen_ai_key_exact_strings_match_otel_spec](../../../../crates/wyrd-spec/src/vala/trace/mod.rs#L2229) checks every one of the eight literal pairs. Any spelling change fails it. |
| [122](../../../../crates/wyrd-spec/src/vala/trace/mod.rs#L122) `trace_id_round_trips_via_byte_array_deserialize_only` and [207](../../../../crates/wyrd-spec/src/vala/trace/mod.rs#L207) `span_id_round_trips_via_byte_array_deserialize_only` | [ids.rs:556–570](../../../../crates/wyrd-spec/src/vala/ids.rs#L556) has the same two byte arrays, JSON decode and exact lowercase hex serialization in the trace and span `*_deserializes_legacy_byte_array_and_serializes_hex` cases. Keep the zero-array refusals. |
| [130](../../../../crates/wyrd-spec/src/vala/trace/mod.rs#L130) `trace_id_deserialize_accepts_hex_string` and [215](../../../../crates/wyrd-spec/src/vala/trace/mod.rs#L215) `span_id_deserialize_accepts_hex_string` | `trace_id_serializes_as_hex_string` (113) and `span_id_serializes_as_hex_string` (198) assert the exact JSON literal before deserializing and comparing typed IDs. Keep the canonical `from_hex` tests at 63 and 150 for the corresponding hex output. |
| [292](../../../../crates/wyrd-spec/src/vala/trace/mod.rs#L292) `entity_uid_serde_round_trip` | [ids.rs:547](../../../../crates/wyrd-spec/src/vala/ids.rs#L547) checks the same constructor, quoted JSON and identity after decode. The only variation is an ordinary hyphenated identifier. Keep empty, maximum and overlength cases. |
| [590](../../../../crates/wyrd-spec/src/vala/trace/mod.rs#L590) `attribute_value_variant_count_matches_otel_anyvalue` | It enumerates seven handpicked values and counts them. Adding an eighth variant leaves the test green. Keep the actual scalar, bytes, array and map conversion tests at 445–528. This deletion removes no effective closed-set protection. |

## Other specific retirements

| Retire | Why |
|---|---|
| [client_error_has_only_expected_variants](../../../../crates/shared/wyrd-client/src/error.rs#L488) | Constructs three variants and discards them. A fourth passes. `client_error_code_accessor_reports_stable_codes` at 445 constructs all three and asserts the public codes. |
| [agent_construction::agent_with_run_config_preserves_config](../../../../crates/skald/skald-agent/tests/integration/agent_construction.rs#L127) | Only calls the builder. Keep [agent_fields::agent_with_run_config_preserves_config](../../../../crates/skald/skald-agent/tests/integration/agent_fields.rs#L108). Both pass a nondefault iteration limit. The survivor checks the entire stored config and catches a setter that silently discards it. |
| [agent_tool_is_object_safe](../../../../crates/skald/skald-tool/src/def.rs#L318) | [Registry fixtures and test_registry_register_and_resolve_round_trip](../../../../crates/skald/skald-tool/src/registry.rs#L106) already coerce a function tool to an Arc of the trait object, register, resolve and invoke it. Losing object safety fails compilation. |
| [test_tool_resolver_trait_is_object_safe](../../../../crates/skald/skald-tool/src/registry.rs#L247) | `test_tool_resolver_blanket_impl_on_reference_compiles_and_resolves` at 235 passes a real registry through the trait object and checks the resolved name. The discarded box exercises no distinct resolver behavior. |
| [inline_source_gate_skipped_when_test_utils_on](../../../../crates/wyrd-spec/tests/security_inline_gate.rs#L27) | Deliberate no-op that only takes the type name. Scope its import to the real feature-off case. Keep `inline_source_rejected_when_test_utils_off` and its dedicated check:deps invocation mandatory. A feature-on invocation must never be credited with proving feature-off rejection. |
| [vala-sql::queries_module_shape_matches_foundation_plan](../../../../crates/vala/vala-sql/src/lib.rs#L173) | Pins 12 paths and three source phrases including “future outbox path”. It can fail after a valid rename and pass with empty stubs. Compilation catches missing referenced modules. Keep executor and transaction restrictions at 206 and 231, tenant isolation checks and real SQL behavior. Leave the similarly named Wyrd SQL case separate because it also inspects the resolver boundary. |

## Cases to hold or consolidate

- **Three more SQL tests** in [the server review](server-retirements.md#three-sql-cases-with-stronger-database-proof) can go once the stronger database case fails explicitly on missing DSNs. Verify the actual duplicate and FK violations. Keep owner-role coverage if it has an independent requirement.
- Keep the Python Cards row in the generic eager-connect matrix. The standalone Cards case adds status and details. A special-case exclusion complicates the matrix to save a cheap row. The [SDK review](sdk-retirements.md) records the overlap. The three refund rows are independent deletions.
- Keep the three fixed key counts at 382–394 to protect cardinality. The sync tests check lengths against declared arrays. Updating the arrays and constants together would bypass a freeze. See the [Rust audit](rust.md).
- Keep distinct scheduled windows, refusal inputs, process lifetime and cross-language proofs. The OpenAPI checks share setup but protect different operations. Preserve all named assertions. For the gRPC timed transition, the live test currently discards join results. Preserve the post-tick timeout and panic guarantee before merging those cases.
- For verification, select the exact surviving tests and confirm their feature and fixture paths execute. Check that a broken observable fails the survivor and that former exact selectors still select real proof. Verify the revised warm gate and CI against the hour. No pre-change timing is a prerequisite.
