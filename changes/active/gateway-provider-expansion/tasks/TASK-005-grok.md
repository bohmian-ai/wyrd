---
id: TASK-005
kind: implementation
status: review
spec: SPEC-gateway-provider-expansion
spec_revision: 1
requirements: [REQ-002, REQ-004, REQ-005, REQ-009, REQ-010]
depends_on: [TASK-004]
---

# Offer Grok Responses with explicit storage refusal

[Phase 4](../design/notes.md#delivery-plan) · [Spec](../spec.md) · [Shared delivery rules](TASK-001-streamed-tools.md#shared-delivery-rules)

Reuse [TASK-004 binding proof](TASK-004-deepseek.md#binding-proof)
and its working setup path. Grok needs its own storage decision before
dispatch because omission can persist input. Bind in wyrd-spec gateway
and wyrd-gateway providers/ with the existing Responses protocol. No
deprecated Chat, new hosted tools or retention promises.

## Acceptance

1. Configure grok with builtin:grok. Discover grok-4.7 only for the
   qualified Responses combination. Exercise the common proof against
   api.grok.com/v1/responses with the x-ai catalog. Verify the actual
   upstream body contains store=false for buffered and streamed requests.
2. Omit store, request true, reference stored history, request paid
   server tools or send Chat. Inspect stable refusal and zero traffic to
   Grok or any incompatible fallback. Keep valid OpenAI storage semantics
   and DeepSeek omission behavior unchanged.
3. Check stored Grok values and rollback per TASK-004 binding proof.
   Keep external offers closed without dated supplier evidence.

## Verification

Run dev:test on wyrd-gateway provider and Responses cases. Use the
Python OpenAI lane and TASK-004 administration and discovery lanes for
Grok. Verify served schema changes via test:principals:integration. Reuse shared
price and credential negatives. Coordinate TASK-006 writes to adapter
matches, schema outputs and parameterized journeys. Neither provider
change requires the other's code.

Apply shared file and Clippy caps, open baseline and evidence rules.

## Execution record

Base: `2d5fbc8abde94517d2393f17e4b20b42b0fed2a0`. Pinned reader:
`25287f079e5e89c937bc017d795c652301a009ee`. Final code commit:
`3a091d760a6ad120b1476d60b395e1d17ac0d9d1`; the later commit changes this file only.

- **Design.** `grok` leaves the `wyrd-spec` list of read-only identities; `mistral`
  and `meta` stay on it. `providers/grok.rs` holds only the supplier's decisions.
  `responses::stateless`, moved out of the DeepSeek binding, now refuses stored
  continuation and hosted tools for both.
- **Item 1.** Grok serves Responses alone, at `https://api.grok.com/v1/responses`,
  pinned by a unit test beside the binding. Discovery vouches for `grok-4.7` only
  on stateless Responses. The TASK-004 journeys for identity, rotation, reload,
  revocation, a second tenant, pricing and zero credit moved from `deepseek.rs` to
  `built_in.rs` and run for both providers. The price catalog they use also lists
  `grok-4.7` under Google, at a price that is never charged.
  `test_openai_client_finishes_a_grok_tool_turn_that_is_never_stored` reads
  `store: false`, `max_output_tokens`, path, model and bearer at the receiver,
  buffered and streamed. The CLI journey puts Grok by flags and refuses the other
  built-in's credential.
- **Item 2.** `test_grok_refuses_what_it_cannot_honor_without_reaching_any_supplier`
  sends 14 refused Responses bodies, buffered and streamed, plus Chat and
  embeddings. Each has fallbacks that cannot carry it, and nothing is delivered.
  The same fallbacks then serve a valid call.
  `test_openai_storage_choices_still_reach_openai_as_written` covers OpenAI; the
  existing DeepSeek tests still require `store` to be omitted.
- **Item 3.** `mise run test:gateway:cutover 25287f079e 3a091d760a --enabled
  deepseek,grok` passed, with full commit IDs. The reader loaded stored Grok and
  DeepSeek rows and offered neither model; the rollback served its original
  traffic. Record:
  `target/cutover/record-25287f079e-3a091d760a-deepseek+grok-passed.json`, SHA-256
  `1a9790702b6d6d1b93169ee05cecd42353fdd501a26c194db75062e968473cc3`.
  External offers stay closed.

### Decisions to review

- `holds_state()` is not itself the refusal. It counts encrypted reasoning as
  state, and Grok returns that on every turn for the caller to replay, so using it
  would refuse ordinary tool turns. `needs_stored()` shares its implementation and
  leaves out content the body carries whole.
- `search_parameters` is refused too: it starts a paid search without a tool.
- A null `store` is refused like an absent one.
- `wyrd init` offers Grok when `XAI_API_KEY` is set, so `test:local-dev:journey` ran.
- The test server builder boxes its gateway endpoints. The added field had pushed
  two Oracle test futures to Clippy's size limit.

### Limits

- No live xAI key or network was used.
- xAI's guide shows a usage example with reasoning beside the output, not inside
  it. Wyrd treats such counts as unknown and keeps the reservation;
  `test_grok_usage_that_does_not_add_up_keeps_its_reservation` covers it. Which
  form the live API sends needs confirming.
- `grok-4.7` is a moving alias, and xAI states no maximum output for it.
- A buffered native Responses answer with status `incomplete` is recorded as
  `succeeded`, while a streamed one is `failed`. Shared code this change does not
  touch decides that, so it is left for separate repair.
- The installed-CLI test configures DeepSeek only. Grok by flags is covered by the
  in-repository CLI journey.

### Checks

On the final code commit:

| Check | Result |
|---|---|
| Library tests of `wyrd-spec`, `wyrd-gateway`, `wyrd-server-gateway`, with PG | 1,143 passed |
| Unit tests of `wyrd-cli` | 78 passed |
| Rust gateway journeys in `wyrd-testing`, except Vault | 40 passed |
| `test_gateway_openai_client.py`, `test_gateway_admin.py` | 95 passed |
| `test:principals:integration`, `test:local-dev:journey`, `test:gateway:cutover` | passed |
| Clippy `-D warnings`, all features and targets, of `wyrd-spec`, `wyrd-gateway`, `wyrd-server-gateway`, `wyrd-cli`, `wyrd-testing` | passed |
| `codegen:check`, `docs:check`, `fmt:check`, `py:format:check`, `py:lints`, `py:typecheck`, `lint:workspace:governance` | passed |
| `git diff --check 2d5fbc8abd HEAD` | clean |

CLI `gateway_server_journey` passed 4 tests before the final code commit, which
changed only a unit-test fixture in `grok.rs`.

### Baseline

No check failed on the candidate, so no base comparison was needed. TASK-004
records `gateway_capabilities_filter_refuse_and_audit` as intermittent on the
base; it passed here.
