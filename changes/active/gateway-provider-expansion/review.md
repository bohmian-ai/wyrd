# Gateway provider expansion review

## Task readiness · 2026-12-31

**READY** for [approved revision 1](spec.md) at base `8f60b34b75`.
Independent Claude Code `claude-opus-5-6`, medium effort, read-only
[task review](../../../.agents/skills/wyrd-task-review/SKILL.md) of the working packet.

- **Charter compliance PASS** for TASK-001 through TASK-012.
- **Delivery readiness PASS** for the combined seven-phase plan.
  [Rollout order](tasks/TASK-001-streamed-tools.md#shared-delivery-rules)
  and direct implementation dependencies remain distinct.
- No open planning findings. All tasks remain proposed.

The planner checked each charter, inherited proof and verification scope.
The independent spec-and-task reader identified gaps in tool choice,
per-channel signed replay, provider setup and phase ordering. The planner
corrected those and rechecked all consumers of the shared rules.

A fresh review under the revised skills blocked on exact-model coverage
and the missing two-build cutover runner. TASK-003 now owns that lane
for TASK-003 through TASK-006. The planner also clarified the discovery
client and public HTTPS gate. Re-review covered all twelve tasks and
left only TASK-008 open. The final review verified the corrected schema,
image and reasoning cases against the [qualification rows](design/qualification.md)
and reused the eleven unchanged passes.

SHA-256 of the reviewed spec and concatenated task files in ID order

- Spec `c6efdea8dd516589a04a3f6ef9fb70e48b1372f12a5fd6711e620b731deecfe4`
- Tasks `20404fa71c2605a4672963372024528b9fb4ba2fcbd960153114f04eb5ea38cb`

Static planning evidence only. The cutover and coding-client lanes remain
to be built. Implementation baselines, candidate reviews, CI, integrated
journeys and live qualification remain open. No delivery or activation
is authorized by this verdict.

## TASK-001 · 2026-12-31 (Final PASS)

**PASS** at candidate `462a3a52b9249da49705cfac7a3c023055c1c7d5` (tested code `620fad39a0f07d09c80b5d5c67618ec66ed1b73d`) and merge-integration commit `cb5b17fffb10ad994dd665fc7e7e6cc7c6e96be9` (with `origin/main` `09caa89e43` / PR #364 TASK-010).
Independent Codex `gpt-6.3-astra`, medium effort, read-only `$wyrd-task-review` (with Astra 6.3 `high` `$5why` root-cause audit closing F1 into a single canonical borrowed validator in `protocols/openai/chat.rs`).

- **All findings closed:** F1 (single canonical borrowed `chat::history` validator, zero malformed-history escape to native fallback, strict object/role/content/refusal/argument/pairing checks), F2 (Anthropic stream block lifecycle in `protocols/anthropic/stream.rs`), F3 (canonical replayable argument validation, no `{}` substitution), F4 (terminal usage from `message_start`/`message_delta` only, consistent overflow/unknown usage), F5 (pre-allocated memory bound + incremental terminal frame emission), F6 (HTTP dispatch forced choice & unsupported checks), F7 (direct quota deltas, fail-closed unknown consumption, distinct fallback credentials/payer, interrupted fragment & elapsed deadline checks, fallback Bifrost usage), F8 (`claude-sonnet-4-6` exact fixture, error delivery, replay roles/leading text), Rustdoc, and PR #363 Governance.
- **Verified evidence on merged commit `cb5b17fffb`:** `dev:test -- wyrd-gateway 'all()'` (118/118), `dev:test -- wyrd-spec` (24/24), `dev:test -- wyrd-skald-spec` (11/11), combined Python OpenAI + native client journeys under Postgres (29/29), `test:ingress:journey` (reused from unchanged relay code `bf6e29f3d8`), Clippy `-D warnings`, `lint:workspace:governance` (base `09caa89e43bc`, 18 changed Rust files), `fmt:check`, `check:deps`, `codegen:check`, `py:lints`, `py:typecheck`, `git diff --check`.
- No open findings. Ready for PR and immediate merge.

## TASK-010 · 2026-12-31 (Round 4)

**PASS** at candidate `4bfcbf134dc4bfab736580c7590d0b717320349d` (code `0c2115ecb8`, Rust tested at `1d981202b3`, PR #363 merged at `e24e0bfc27`, base `ac4bfb164cc16717075818b78dcfbfdf299948ec`).
Independent Codex `gpt-6.3-astra`, medium effort, read-only `$wyrd-task-review`.

- **All findings closed:** F1 (PR #363 Governance with `wyrd-gateway` crate-root opt-in, 0 `#[allow]`), F2 (`strace -e abbrev=none -s 0` full-tree tracing, 17 unreadable trace rejections, TCP + `sendmmsg` bypass self-checks), F3 (all 6 observed betas + incoming/outgoing `anthropic-version`), F4 (`claude-sonnet-4-6` buffered/streamed model identity), Rustdoc.
- **Verified evidence:** `test:gateway:coding-clients claude`, `test:gateway:native:inner` (27/27), `wyrd-server-gateway --lib` (110/110), `wyrd-gateway` + `wyrd-skald-providers` `--lib` (169/169), `py:test:gateway:native:inner` (9/9), `test:ingress:journey`, `test:principals:integration`, Clippy `-D warnings`, `lint:workspace:governance` (base `95ac55b08122`), `fmt:check`, `check:deps`, `codegen:check`, `py:lints`, `py:typecheck`, `docs:check`, `git diff --check`.
- No open findings. Ready for PR and immediate merge.

## TASK-012 · 2026-12-31 (Round 2 PASS)

**PASS** at candidate `a67b18b32a2b26129bf0e111942a2446a456a8dc` (tested code `ff9c97e85d`, merged with `origin/main` `87de7954b3` at `29da06e196`).
Independent Codex `gpt-6.3-astra`, medium effort, read-only `$wyrd-task-review`.

- **All findings closed:** F1 (exact seeded value whole-line read check + complete carried summary in a single part), F2 (`binary()` requires exit 0 and exact first version token with 7-case self-check), trace-reader netlink/port-0/multi-URL updates (22 refusal fixtures), denied-only `play.googleapis.com` telemetry check, signed replay, cancellation EOF, and published Antigravity CLI 1.6.7 docs.
- **Verified evidence:** `mise run test:gateway:coding-clients antigravity` and `claude` (both exit 0), `docs:check`, `py:lints`, `ruff check`, `ruff format --check --config line-length=100`, `lint:workspace:governance` (0 changed Rust files), `git diff --check`.
- No open findings. Ready for PR and immediate merge.

## TASK-011 · 2026-12-31 (Round 3 PASS)

**PASS** at candidate `6a3dacfdd9a534f3546ccf87f9eab28ee4aece9d` (behavioral code `0b3819d24d`, doc fix `26f46697e0`, merged with `origin/main` `f737621c43` at `69a7e1b946`).
Independent Codex `gpt-6.3-astra`, medium effort, read-only `$wyrd-task-review`.

- **All findings closed:** F1 (structured `namespace` identity preserved through `skald-spec` -> `skald-agent` dispatch, whole-batch refusal before tool execution, dotted ordinary `crm.lookup` regression, `loop_runtime/tool_dispatch.rs` split clean), F2 (full `test:principals:integration` 184/184), F3 (Responses PyO3 views relocated into `sdks/wyrd-sdk-python/src/prompt/openai_responses.rs`), F4 (Rustdoc across `skald-spec`, `adapter.rs`, and `openai_responses.rs` including `PyOpenAiResponsesRequest.inner` and `compaction`), merge integration with TASK-001/TASK-012, PR #363 governance.
- **Verified evidence:** `test:principals:integration` (184/184), `test:gateway:coding-clients` (`codex`, `claude`, `antigravity` all exit 0), `test_gateway_openai_client.py` (26/26), `dev:test` (`skald-spec` 120, `skald-providers` 70, `skald-agent` 20+146, `wyrd-gateway` 119, `wyrd-spec` 848, `vala-verify-agent` 58), `py:test:unit` (730), `lint:wyrd-sdk-python`, Clippy `-D warnings`, `fmt:check`, `lint:workspace:governance`, `check:deps`, `codegen:check`, `py:lints`, `py:typecheck`, `docs:check`, `git diff --check`.
- No open findings. Ready for PR and immediate merge.

## TASK-002 · 2026-12-31 (Round 3 PASS)

**PASS** at candidate `193546f298cf2a1afaa03551c80ce00485b3d4e5` (tested code `d72028dce4`, merged with `origin/main` `63ef461d14` at `7998e01f56`).
Independent Codex `gpt-6.3-astra`, medium effort, read-only `$wyrd-task-review`.

- **All findings closed:** F1 (secret-free cold discovery separating metadata snapshot loading from managed secret preparation, 0 decrypts across 8 cold pages with granted + denied managed credentials), F2 (`require_seats` memory/cold-share bounds + 402 unpaid / admin access, concurrent LISTEN/NOTIFY invalidation across 8 callers, indexed EXPLAIN plans across authority + all snapshot & `gateway_policies` reads with 20,000 neighboring tenants, zero Bifrost `take_submissions()` with HTTP positive control), F3 (exact `ReferenceEstimate`, `workspace_private`, and `unknown` price disclosure), F4 (distinguishable policy vs override candidates + negative control), F5 (OpenAPI/docs/tests for 400 & 402 errors + native `jev-1.16.0` streaming refusal with zero upstream deliveries), single owners (`Wire::dialects`, `GatewayTenantSnapshot::inventory`), Rustdoc, PR #363 governance, and clean integration with TASK-011.
- **Verified evidence:** `wyrd-server-gateway --lib` (116/116), `wyrd-gateway` (123/123), `discovery::` HTTP journeys (6/6), `test_gateway_openai_client.py` (29/29 after `py:setup`), plus Round 1 `wyrd-spec` (25), `wyrd-sql` authority (2), gateway HTTP journeys (33), Vault (2), served contract + unpaid workspace (32), Jev (35), `test:principals:integration`, Clippy `-D warnings`, `docs:check`, `fmt:check`, `check:deps`, `codegen:check`, `py:lints`, `py:typecheck`, `lint:workspace:governance` (base `63ef461d1475`), `git diff --check`.
- No open findings. Ready for PR and immediate merge.

## TASK-007 · 2026-12-31 (Round 3 PASS)

**PASS** at candidate `1e5f5f94c5` (tested code `8728b5e77c`, base `08f60d687f35`).
Independent Codex `gpt-6.3-astra`, medium effort, read-only `$wyrd-task-review`.

- **All findings closed:** F1 (reversible `wyrd_id_` escaping preserving exact-format supplier IDs on call/result while omitting IDs for ID-less Google calls), F2 (`thought_signature` & `thoughtSignature` redaction at `capture.rs` verified on persisted request/response payloads across all 8 signed Python journeys), F3 (unified `Wire::malformed` rejection of `null`/non-string Google `finishReason` across both native and Chat streams, including malformed-then-`"STOP"` regressions), F4 (`openai 3.14.1` supplier error tests on both Gemini and Vertex, streamed and buffered), F5 (Rustdoc & PR #363 governance across 30 changed Rust files).
- **Verified evidence:** `wyrd-gateway` (131/131), `wyrd-skald-spec` (121), `wyrd-server-gateway --lib` (117), Rust gateway journeys (33), Python OpenAI + native client journeys (54), `test:ingress:journey`, Clippy `-D warnings`, `fmt:check`, `lint:workspace:governance` (base `08f60d687f35`), `py:lints`, `py:typecheck`, `git diff --check`; F1/F2/F3 mutation-verified.
- No open findings. Ready for PR and immediate merge.

## TASK-003 · 2026-12-31 (Round 3 PASS)

**PASS** at candidate `c2ebf93f1c` (tested code `017b2df068`, doc fix `6c2a39062f`, merged with `origin/main` `83719c25a0` at `87ba88f058`).
Independent Codex `gpt-6.3-astra`, medium effort, read-only `$wyrd-task-review`.

- **All findings closed:** F1 (independent commit-path binary provenance in `scripts/server/test-gateway-cutover.py` with binary-swap refusal self-checks), F2 (distinct cutover record paths preserving passing evidence across negative runs), F3 (REQ-010 rollback order: close traffic, drain in-flight calls, remove new configuration/unused credentials, then stop and roll back across script and operator docs), F4 (cancellation & retry Rustdoc on `service.rs::put_credential`, `prepare_credential`, and `service/views.rs::pricing_view`), reader decoding/write closure/generated contracts, TASK-007 merge integration, and PR #363 governance.
- **Verified evidence:** `wyrd-spec`, `wyrd-gateway`, `wyrd-server-gateway --lib`, Rust `identities::` PG journeys, two-build cold-cutover `mise run test:gateway:cutover` (`83719c25a0` → `017b2df068`, positive + swapped-binary & `--enabled deepseek` negative runs), `test:principals:integration`, `test_gateway_admin.py`, `codegen:check`, `docs:check`, Clippy `-D warnings`, `fmt:check`, `lint:workspace:governance` (base `83719c25a0`), `py:lints`, `py:typecheck`, `git diff --check`.
- No open findings. Ready for PR and immediate merge.

## TASK-009 · 2026-12-31 (Round 4 PASS)

**PASS** at candidate `ac083577db` (tested code `fee982d836`, merged with `origin/main` `25287f079e` at `b0972006ee`).
Independent Codex `gpt-6.3-astra`, medium effort, read-only `$wyrd-task-review` (with Astra 6.3 `high` `$5why` root-cause audit closing F1 across all 33 input variants and 16 tool variants of `openai 3.14.1`).

- **All findings closed:** F1 (semantic + scoped structural `responses::holds_state()` pinning all `reasoning`, `compaction`, program-caller, uploaded-file/store/container/mask/tunnel/skill references and `allowed_tools` definitions while keeping caller schemas/headers and stateless fallback portable; distinct-credential two-account throttle journey mutation-verified), F2 (buffered truncated/refused translated Responses return HTTP 200 with body and billed usage while recording failed attempt/call with no fallback), F3 (`test:ingress:journey`), strict-function rationale, Rustdoc, TASK-003/TASK-007 merge integration, and PR #363 governance.
- **Verified evidence:** `wyrd-gateway` (143/143), `wyrd-spec` (851), `test_gateway_openai_client.py` (47/47 — TASK-001, 002, 007, 009, 011 combined), `test:ingress:journey`, plus Round 1 33 Rust / 118 Python gateway journeys and `test:principals:integration`, `codegen:check`, `docs:check`, Clippy `-D warnings`, `fmt:check`, `lint:workspace:governance` (base `25287f079e`), `py:lints`, `py:typecheck`, `git diff --check`. Integrated DeepSeek/Grok storage checks remain deferred to `$wyrd-change-review` as planned.
- No open findings. Ready for PR and immediate merge.

## TASK-008 · 2026-12-31 (Final PASS)

**PASS** at candidate `e5a17f19d7` (Round 5 PASS against `25287f079e`) and merge-integration commit `67c2dd1c98` (merge `20d6d68ea6` with `origin/main` `bfa9cf2e49`, PR #371 TASK-009).
Independent Codex `gpt-6.3-astra`, medium effort, read-only `$wyrd-task-review` (with Astra 6.3 `high` `$5why` root-cause audit unifying usage decoding and normalization into one canonical operation-keyed `TokenCounts` owner).

- **All findings closed:** F1 (single schema walker refusing weakened Anthropic/Gemini schema constraints including `oneOf`, `anyOf`+`type`, and unsupported `format`, with zero fallback dispatch), F2 (distinct JSON mode, strict schema, strict function parameters, media, and reasoning effort on `gpt-5.4` Chat & Responses, plus incomplete/refused distinction and streamed schema coverage), F3 (single-owner `TokenCounts` + split OpenAI `Wire` variants + `present` deserializer for Google/Decisions totals + snapshot stream usage replacement + single-counted reasoning/cached/audio subsets in `ledger.rs` + exact full reservation assertions + unified TASK-009 Anthropic Responses usage), F4 (reconciled enum capitalization contract & `prompt_cache_key` discovery), Rustdoc, TASK-003/TASK-007/TASK-009 merge integration, and PR #363 governance.
- **Verified evidence on merged `20d6d68ea6`:** `wyrd-gateway` (157/157), `wyrd-spec` (851/851), `wyrd-skald-spec` (132/132), `wyrd-server-gateway --lib` (118/118), Python gateway/Decisions/admin journeys (107/107), `test:ingress:journey`, `test:principals:integration`, Clippy `-D warnings`, `lint:workspace:governance` (base `bfa9cf2e49`), `codegen:check`, `docs:check`, `fmt:check`, `py:lints`, `py:typecheck`, `git diff --check`.
- No open findings. Ready for PR and immediate merge.

## TASK-004 · 2027-01-01 (Round 3 PASS)

**PASS** at candidate `20795c1fb3` (final code `c59da12375`, merged with `origin/main` `cabaf3dcb9` at `67e1163248`).
Independent Codex `gpt-6.3-astra`, medium effort, read-only `$wyrd-task-review`.

- **All findings closed:** F1 (adopted TASK-008 operation-specific `TokenCounts` cleanly across Chat and Responses with zero regression to TASK-008/009), F2 (DeepSeek native `prompt_cache_hit_tokens`/`prompt_cache_miss_tokens` consistency validation and consistent retained `provider_usage` JSON omitting absent `cached_tokens` on both buffered and streamed paths), F3 (packaged installed `wyrd` binary via `WYRD_TEST_INSTALLED_CLI` and `scripts/check_ts_package.mjs` executing `--key-name`/`--key-env` DeepSeek setup, transactional refusals, and redacted readback), F4 (custom `deepseek` negotiated price, budget pin, payer, and non-admin grant preservation across bind and restart), F5 (explicit output bounds preserved at mock receiver for Chat & Responses), F6 (fresh `wyrd-cli` Clippy `-D warnings` and Rustdoc across all changed files), two-build cutover (`25287f079e` → `c59da12375`, `--enabled deepseek`), and PR #363 governance.
- **Verified evidence on `c59da12375`:** `wyrd-gateway` (163/163), DeepSeek Postgres journeys (`wyrd-testing`), packaged installed CLI journey (`test_installed_cli_gateway_setup` via `scripts/check_ts_package.mjs`), two-build cutover `25287f079e` → `c59da12375` (record SHA-256 `1f652dec...b8a1`), Clippy `-D warnings`, `fmt:check`, `py:format:check`, `py:lints`, `py:typecheck`, `lint:workspace:governance` (base `cabaf3dcb9`), `git diff --check`, plus reused Round 1/2 evidence (1,138 library tests, CLI gateway journeys, 87 Python gateway tests, `codegen:check`, `docs:check`).
- No open findings. Ready for PR and immediate merge.

## TASK-005 · 2027-01-01 (Round 3 PASS)

**PASS** at candidate `a9e88616e5` (final code `68b83a5ff4`, doc repair `3ceeaa8fa1`, base `2d5fbc8abd`).
Independent Codex `gpt-6.3-astra`, medium effort, read-only `$wyrd-task-review`.

- **All findings closed:** F1 (non-blank `encrypted_content` required for Grok stateless reasoning replay; summary-only and empty-string reasoning refused with zero upstream deliveries), F2 (eligible `openai/gpt-5.4` fallback tested both buffered and streamed: stored-state calls pin to `grok` and refuse with zero OpenAI traffic, while non-stateful incompatibilities skip Grok cleanly and route to eligible OpenAI per REQ-002 or refuse when only incompatible fallbacks exist), F3 (packaged installed CLI journey `test_installed_cli_gateway_setup` via `WYRD_TEST_INSTALLED_CLI` and `scripts/check_ts_package.mjs` covering Grok setup, refusals, redacted readback, and cleanup), F4 (async cancellation/partial-progress/retry Rustdoc on `wyrd-cli/src/init.rs::offer_gateway`, served OpenAPI write-enablement assertion in `pg_openapi_contract/gateway_admin.rs`, complete Grok CLI command and accurate fallback/pinning wording in `set-up-the-llm-gateway.mdx` & `llms-full.txt`), two-build cutover (`25287f079e` → `68b83a5ff4`, `--enabled deepseek,grok`), and PR #363 governance.
- **Verified evidence:** `wyrd-gateway` (168/168), `wyrd-cli` unit tests (78/78), `test_gateway_openai_client.py` (88/88), packaged installed CLI journey, `test:principals:integration`, two-build cutover `25287f079e` → `68b83a5ff4` (record SHA-256 `67bcbb64...98029`), Clippy `-D warnings`, `fmt:check`, `docs:check`, `py:format:check`, `py:lints`, `py:typecheck`, `lint:workspace:governance` (base `2d5fbc8abd`), `git diff --check`, plus reused Round 1 evidence (1,143 library tests, 40 Rust gateway journeys, 4 CLI gateway journeys, full `test:local-dev:journey`).
- No open findings. Ready for PR and immediate merge.

## TASK-006 · 2027-01-01 (Round 2 PASS)

**PASS** at candidate `a882a62232` (final merged code `284d9ed5ee`, merged with `origin/main` `173ff5397f` PR #374 TASK-005).
Independent Codex `gpt-6.3-astra`, medium effort, read-only `$wyrd-task-review`.

- **All findings closed:** F1 (shared Chat stream owner records `finish_reason: "error"` followed by `[DONE]` as `failed` with final usage preserved and zero replay/fallback across all Chat suppliers), F2 (independent Meta credential rotation across reload & restart and negotiated tenant price override while Mistral stays unchanged), F3 (Meta `stop` asserts HTTP 400 and `WYRD_GATEWAY_400_INVALID_REQUEST` with zero upstream dispatch), F4 (async cancellation/partial-progress/retry Rustdoc on `wyrd-cli/src/init.rs`, fixed production HTTPS URL ownership Rustdoc on `providers/mod.rs`, unified served OpenAPI assertions for all 4 write-enabled built-ins in `pg_openapi_contract/gateway_admin.rs`), clean merge with TASK-005 (`173ff5397f`) and deletion of unreachable empty read-only identity checks, absent written Meta authorization visibility and `wyrd init` exclusion, four-provider cold cutover (`25287f079e` → `284d9ed5ee`, `--enabled deepseek,grok,mistral,meta`), and PR #363 governance.
- **Verified evidence on merged `284d9ed5ee`:** Library tests (`wyrd-spec` + `wyrd-gateway` 1,026, `wyrd-server-gateway` 118, `wyrd-cli` 78), Rust journeys (`built_in` + `chat_suppliers` + `identities` 10, `resilience` 9, served OpenAPI 32, CLI gateway 6), Python (`test_gateway_openai_client.py` 104, `test_gateway_admin.py` 11, packaged installed CLI `test_installed_cli_gateway_setup` on rebuilt binaries), four-provider cutover `25287f079e` → `284d9ed5ee` (record SHA-256 `a026a923...1d47`), `test:principals:integration`, `codegen:check`, `docs:check`, `fmt:check`, Clippy `-D warnings`, `py:format:check`, `py:lints`, `py:typecheck`, `lint:workspace:governance` (base `173ff5397f`), `git diff --check`.
- No open findings. Ready for PR and immediate merge.

## Integrated Repair · 2027-01-01 (Round 2 PASS)

**PASS** at candidate `e6611f126b` (base `15091b4eb8`, following `$wyrd-change-review` Round 1 on `15091b4eb8`).
Independent Codex `gpt-6.3-astra`, medium effort, read-only `$wyrd-task-review`.

- **All integrated findings closed:** F1 (DeepSeek Responses now shares stored-reference classification in `protocols/openai/responses.rs` and requires nonblank `reasoning_text` for replayed reasoning, refusing indirect stored references like `prompt_cache_options.comparison_response_id`, nested `file_id`, and encrypted-only reasoning before dispatch with zero deliveries to DeepSeek or an eligible `openai/gpt-5.4` fallback, closing deferred TASK-009 item 4 cross-provider storage verification; Grok, OpenAI, and Anthropic behavior unchanged), F2 (complete integrated verification across all three coding clients `claude`/`codex`/`antigravity`, `test:gateway:journey`, `test:ingress:journey`, and four-provider cold cutover), F3 (REQ-010 2,500-line gateway ceiling verified — max 2,047 lines — and PR #363 workspace governance verified across both `15091b4eb8` and full-packet base `95ac55b081`, 119 changed Rust files).
- **Verified evidence:** `wyrd-gateway` unit tests (176/176 on `e6611f126b`), `test_gateway_openai_client.py` (106/106 on `e6611f126b`, mutation-verified red on pre-fix builds), four-provider cutover `25287f079e` → `e6611f126b` (record SHA-256 `b9f04494...759f`), Clippy `-D warnings`, `fmt:check`, `py:format:check`, `py:lints`, `py:typecheck`, `lint:workspace:governance` (bases `15091b4eb8` and `95ac55b081`), `git diff --check`, plus reused `840d82b0c0` integrated runs (`test:gateway:coding-clients` `claude`/`codex`/`antigravity` 3/3, `test:gateway:journey` 106 Rust / 197 Python / 61 TypeScript, `test:ingress:journey`).
- No open findings. Ready for PR and immediate merge.
