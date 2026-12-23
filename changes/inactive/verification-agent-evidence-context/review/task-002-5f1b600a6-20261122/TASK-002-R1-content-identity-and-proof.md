---
id: TASK-002-R1
kind: remediation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 9
requirements: [REQ-010, REQ-013]
original_task: ../../tasks/TASK-002-agent-tool-sources.md
review_base: 12c424aeb439ed209a5df845d7bf772ad8410486
review_candidate: 5f1b600a656332403d2a8639998e25a6105d8c71
review_spec_revision: 8
implementation_base: a7338de8c08ca55fe88c287f2ec573bb2e74a620
findings: [FIND-TASK-002-1, FIND-TASK-002-2, FIND-TASK-002-3, FIND-TASK-002-4, FIND-TASK-002-5, FIND-TASK-002-6, FIND-TASK-002-7, FIND-TASK-002-8]
---

# Preserve selected tool identity and complete evidence delivery

An Agent must receive all supported content from the selected, authorized tool,
continue with a valid call/result history, and expose exact provenance through
each shipped SDK. Correct the four verified behavior defects and public export
gap, then supply the missing language, retry/recovery and acceptance evidence.
The complete diagnoses, source locations and authority are retained once in
[findings-validation](findings-validation.md); this task references that record.

Implement from the merged TASK-003 baseline recorded above under approved spec
revision 9. That revision reconciles the two task lines without changing their
requirements. The original review candidate, revision 8 evidence and all nine
finding IDs remain historical review identities. Bind new verification results
to the remediation candidate.

On 2026-11-23 the maintainer removed required benchmark work from this remediation
and the change packet. FIND-TASK-002-9 is withdrawn from the actionable scope;
no benchmark execution, history comparison or extra performance measurement is
required. The original review remains historical evidence. Findings 1–8 retain
their correction scope and closure scenarios.

## Correction boundary

- **Content and continuation (FIND-1/3, REQ-013):** extend the existing shared
  ToolOutput/remote conversion and session history owners. Independent text must
  survive alongside structured cells and images; a continued provider request
  must retain the originating assistant call and matching result. Keep bounded
  delivery, journal capture, provider-native media, output digest/bytes and call
  identity in the existing pipeline.
- **Exact source selection (FIND-2/4, REQ-010/013):** combine compatible selections
  of the same explicit exact Mcp version at the existing selection/binding owner.
  Reuse existing collision detection for actual incompatible identities. At the
  existing external registration owner enforce the pinned UID before using a
  replacement connection or sending arguments. Keep tenant isolation, exact
  per-call grants/audit, availability checks and ordinary unbound lookup behavior.
- **Public projections (FIND-5/7, REQ-013 and mandatory item docs):** expose the
  required identity/source types through current shared-client and SDK public
  owners. Complete only the missing contract exports and three documented Rust
  items identified in validation. Keep generated definitions generator-owned.
- **Proof (FIND-6/8):** reuse existing language journeys, engine retry/recovery
  fixtures and registered MCP discovery. Evidence gaps do not
  authorize a production rewrite; change behavior only if focused proof exposes
  a defect.

The approved TASK-002 revision 8 decision, retained in revision 9, settles
per-attempt resolution. Align the stale
Agent architecture paragraph, original task revision/scenario wording and any
affected public documentation with it, preserving prior evidence and its disclosed
TDD history. This is bounded alignment, not another permission to choose recovery
semantics. No new material design decision is required.

## Observable closure scenarios

Implement and prove one scenario at a time, recording actual test names, precise
commands and RED/GREEN before production changes. Existing proof may be reused
where the assertion and dependency boundary still apply.

1. **Replaced exact registration is refused** (FIND-4; REQ-010/013). Through the
   real registered MCP/hosted journey bind UID A, call once, then delete A and
   redeclare the same name/version at another permitted endpoint as UID B. The
   existing attempt sends no call to B, returns no B content, and records the
   refusal against A. A later binding resolves B and cannot inherit A's exact
   grant. Preserve normal same-attempt calls and the existing deletion-only case.
   - **Evidence (behavioral: PASS; TDD: PASS).** C_MCP
     `an_mcp_tool_source_refuses_a_replaced_registration` (`crates/wyrd/wyrd-mcp/tests/bifrost/mcp/verification.rs`).
     RED: after delete-and-redeclare the second call reached the replacement,
     served counts `(1, 1)` against the expected `(1, 0)`. GREEN after
     `ExternalMcp`'s exact Card read (`crates/wyrd/wyrd-server/src/mcp/external.rs`)
     refuses a UID that no longer holds the name and version. Asserts: nothing
     reaches B, no B content, the refusal is recorded against A, a later
     invocation binds B, and A's exact grant does not authorize B. Same-attempt
     calls and deletion-only stay in `an_mcp_tool_source_stays_pinned_and_revocable`.
2. **Supported mixed content stays complete** (FIND-1; REQ-013). The registered
   server returns distinct explanatory text, structured cells and an image.
   Inspect the real hosted provider request and retained journal/continuation:
   all supported parts survive without metadata-only image substitution. Preserve
   bounded-result handling, errors and digest/count semantics.
   - **Evidence (behavioral: PASS; TDD: PASS).** C_REMOTE
     `remote_results_keep_text_beside_structured_content_and_images`
     (`crates/wyrd/wyrd-server/src/verification/hosted/tools.rs`). RED: the
     output was the structured cells alone, not `{"text", "structured"}`. GREEN
     after `remote_output` keeps independent text beside the cells and images.
     Hosted proof: C_MCP `an_mcp_tool_source_calls_the_registered_server` reads
     the real provider request: `REMOTE_NOTE`, the cells and the image as
     image content. Continuation: scenario 3.
3. **Continued session has a valid exchange** (FIND-3; REQ-013). Complete one
   session run containing a tool result with cells/image, then continue it.
   Inspect the actual outgoing continued request: originating assistant call,
   matching result and native media remain in a valid provider grouping. A fake
   provider that accepts any request cannot alone establish closure. Use the
   current session/request-builder integration owner, not a new session engine.
   - **Evidence (behavioral: PASS; TDD: PASS for the continuation test,
     VIOLATED for the field).** C_SES
     `tool_media_survives_conversation_journal_and_session_continuation` and
     `a_tool_exchange_appends_as_one_turn_with_every_result`
     (`crates/skald/skald-agent/tests/integration/session_journal.rs`), plus the
     `SessionExchange` round trip in `session_conversion.rs`. RED: the continued
     request lacked the assistant call and the failed result `c2`. GREEN: the
     actual outgoing continued request holds the assistant call, each matching
     result and native media in one grouping. Whole lane
     `mise exec -- cargo nextest run --locked -p wyrd-skald-agent`: 134 passed.
     TDD violation: the `SessionTurn.exchange` field was added before the RED run.
   - **Behavior change.** A tool-calling turn is stored as one session turn
     holding the assistant call and every result, failed ones included, in one
     append, so a failed append never leaves a call without its results.
     `SessionTurn` gains `exchange`; `SessionExchange` is public.
   - **Diagnosis** (`tool_turn_appends_only_after_successful_tool_invocation`).
     Symptom: the pinned test failed once results were stored. Evidence: it
     asserted no append for a turn whose tool failed. Cause: that assertion and
     "every stored call has a stored result" cannot both hold. Fix site: the
     stale test, renamed `a_tool_exchange_appends_as_one_turn_with_every_result`.
     A read-only diagnostician confirmed cause and fix site before the edit.
4. **Compatible exact selections form a union** (FIND-2; REQ-010). Select the same
   explicit exact registration twice with disjoint narrowing, then overlapping
   narrowing. Each selected tool is offered once. Preserve genuine name/identity
   collision refusal. Prove pure selection and registered hosted consumption;
   this finding does not add mixed omitted/explicit-version composition rules.
   - **Evidence (behavioral: PASS; TDD: PASS for selection; the hosted journey
     passed on first run).** C_UNION
     `same_exact_mcp_source_selections_form_a_union`
     (`crates/wyrd-spec/src/card/agent.rs`). RED: `mcp source mlflow is selected
     more than once`. GREEN: disjoint and overlapping narrowing form one
     selection; a genuine collision is still refused. Hosted: C_MCP
     `an_mcp_tool_source_unions_one_exact_registration` with
     `fixtures/cards/verify_in_real_time/mlflow-union-agent.yaml`: each tool
     offered once, records on the one exact Card.
5. **SDK users author and inspect the capability** (FIND-5/6; REQ-010/013).
   Public Rust and TypeScript imports name the required source/identity types and
   consume typed external call records. Extend existing Python and TypeScript
   verifier journeys: public authoring → declaration/execution against
   WyrdTestServer plus repository Postgres → SDK details readback, checking exact
   UID/tool and Card version, with a bounded refusal case. Reuse the existing
   server mock/registration path; offline shape assertions are supplemental.
   - **Evidence (behavioral: PASS; TDD: NOT_APPLICABLE, the behavior already
     worked and the gap was exports and proof).** Rust: C_RS
     (`sdks/wyrd-sdk-rust/src/lib.rs`). TypeScript root types:
     `mise run ts:typecheck` over `tests/types/verification-data.test-d.ts`.
     Python journey C_PY
     `test_agent_calls_a_registered_mcp_server_by_its_exact_identity`
     (`sdks/wyrd-sdk-python/tests/integration/test_verifier_building_blocks.py`)
     and TypeScript journey C_TS `agent calls a registered mcp server by its
     exact identity` (`sdks/wyrd-sdk-ts/wyrd/tests/integration/verifier-building-blocks.test.ts`):
     public authoring, declaration and execution on WyrdTestServer with
     repository Postgres, details readback of exact UID, tool and Card version
     1.0.0; a grant on another tool is refused with zero `tools/call` reaching
     the server. Both passed.
6. **Later attempts rebind** (FIND-8; REQ-010). Bind unversioned v1, end the
   attempt through retry or interruption, change the eligible registration/catalog
   to v2, then drive the same execution's later attempt and recovered execution.
   Assert offered definitions and exact recorded identity reflect new resolution.
   Within one attempt retain the original binding. Do not add cross-attempt pin
   storage or new recovery guarantees.
   - **Evidence (behavioral: PASS; TDD: NOT_APPLICABLE, existing behavior,
     no production change).** C_MCP
     `an_mcp_tool_source_rebinds_on_a_later_attempt` (`crates/wyrd/wyrd-mcp/tests/bifrost/mcp/verification.rs`) with
     `fixtures/cards/verify_in_real_time/mlflow-retried.yaml` (one step,
     `retries: 1`). Retry: attempt 1 binds 1.0.0; 1.1.0 and a grown catalog
     arrive during its call; its next model turn still offers the first
     catalog; an undecodable reply ends it; attempt 2 of the same execution
     offers the grown catalog and records 1.1.0. Records:
     `[first@1.0.0, second@1.1.0]`. Recovery: a queued execution's worker is
     stopped inside attempt 1 after 1.2.0 is registered, its lease expires and
     a replica completes it; the recovered attempt records `third@1.2.0`.
   - **Limitation.** The stopped attempt settles no tool-call record, so its
     own binding is not read back; within-attempt retention is asserted on the
     retry path and in `an_mcp_tool_source_stays_pinned_and_revocable`.
7. **Mandatory docs are complete** (FIND-7). Add the three missing
   method rustdocs with conversion/comparison semantics; no runtime test is needed
   for documentation alone. Retain the sanctioned added/moved wait mapping.
   - **Evidence: rustdocs PASS.** The three
     `ToolId` conversion/comparison rustdocs are in
     `crates/wyrd-spec/src/card/agent.rs` (`mise run lints` clean). Wait
     mapping: this remediation adds or moves no PostgreSQL, Scribe, object
     storage or Vault wait. The replaced-registration check compares the UID of
     the row the existing exact read already returns; a tool-calling session
     turn is still one `append_session_turn`.

## Verification owners and runners

- Selection/permission contracts: wyrd-spec inline tests, existing
  `mise exec -- cargo nextest run --locked -p wyrd-spec --lib -E '<actual focused selectors>'`.
- Hosted registration/content/identity and retry/recovery: current wyrd-mcp
  journey module and engine integration owners, repository Postgres lifecycle
  from the original task's C6; select only actual focused tests. Use the canonical
  `scripts/postgres/with-test-postgres.sh` wrapper through mise with the owning
  migration task. Register/discover against the actual controlled MCP server.
- Session/provider assertions: existing skald-agent integration and request-builder
  tests via focused nextest selectors; server-independent protocol checks at this
  boundary complement the hosted journey.
- Language proof: existing Python and TypeScript verifier integration modules,
  using the setup/build/Postgres lifecycle in `py:test:integration` and
  `ts:test:integration`; run focused module/test selectors rather than complete
  journey suites. Implementers record actual selectors after naming assertions.
- Required affected checks: Rust fmt/lints, check:deps, codegen:check; Python
  format/lints/typecheck and public-import checks; TypeScript format/lints/types,
  public package/N-API checks.

Run Cargo-backed commands sequentially. Keep exact focused commands for every
new/named test and candidate-bound results in these closure entries. Broader
integrated journey suites and whole-change gate remain change-review work.

Commands (candidate `571d0e4c2`, re-run on it unless noted):

- C_UNION `mise exec -- cargo nextest run --locked -p wyrd-spec --lib -E 'test(=card::agent::agent_spec_tests::same_exact_mcp_source_selections_form_a_union) | test(=card::agent::agent_spec_tests::tool_sources_round_trip_and_select_builtins)'`
- C_REMOTE `mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=verification::hosted::tools::tests::remote_results_keep_text_beside_structured_content_and_images)'`
- C_SES `mise exec -- cargo nextest run --locked -p wyrd-skald-agent -E 'test(/tool_media_/)'`
- C_RS `mise exec -- cargo nextest run --locked -p wyrd-ai --lib -E 'test(=tests::sdk_root_names_tool_sources_and_external_tool_identity)'`
- C_MCP `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-mcp --test mcp -P journey --run-ignored=all --no-fail-fast -E 'test(/an_mcp_tool_source_/) | test(/^external::/)'"` (10 passed)
- C_PY `mise run py:setup && mise run build:server && mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_verifier_building_blocks.py -k test_agent_calls_a_registered_mcp_server_by_its_exact_identity"`
- C_TS `mise run ts:build && mise run ts:build:testing && mise run build:server && mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/verifier-building-blocks.test.ts -t 'agent calls a registered mcp server by its exact identity'"` (passed at `364a6a76f`; later commits change only a generated doc comment there)
- Checks, all exit 0: `mise run fmt`, `lints`, `check:deps`, `codegen:check`,
  `py:format`, `py:lints`, `py:typecheck`, `ts:format`, `ts:lints`,
  `ts:typecheck`, `ts:napi:check`, `git diff --check`.

## Preserved behavior and non-goals

Keep direct internal dispatch, standard external MCP transport/credentials,
accepted-authority lifetime, exact and All grant meanings, source revocation,
workspace isolation, typed media and async/non-blocking audit/recording ownership.
Do not add per-tool Cards, another permission resource, duplicate dispatch or
recording pipeline, arbitrary content kinds, external calls from code.run, or a
media-returning built-in solely for this remediation. Do not erase TDD violations,
manufacture historical RED, or change production solely to fill an evidence gap.
