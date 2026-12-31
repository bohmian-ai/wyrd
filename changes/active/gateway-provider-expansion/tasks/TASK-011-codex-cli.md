---
id: TASK-011
kind: implementation
status: complete
spec: SPEC-gateway-provider-expansion
spec_revision: 1
requirements: [REQ-008, REQ-009, REQ-010]
depends_on: [TASK-010]
---

# Preserve typed namespaces in Codex Responses

[Phase 7](../design/notes.md#delivery-plan) · [Spec](../spec.md) · [Shared delivery rules](TASK-001-streamed-tools.md#shared-delivery-rules)

TASK-010 supplies the common
[session proof](TASK-010-claude-code.md#common-session-proof-for-phase-7).
Keep the native route distinct. Extend Skald openai_responses, accounting
and affected Python tool projections, gateway native checks and the
existing Responses consumer. Avoid a second serialization on the hot path.
No hosted search, model alias, proxy compaction trigger or client patch.

## Acceptance

1. With Codex CLI 0.180.0 use the Wyrd custom HTTP provider, qualified
   openai/gpt-5.4 and top-level web_search = "disabled". Verify search is
   absent at ingress, not silently removed by Wyrd. Observe nested function
   definitions, names and schemas intact at the receiver alongside ordinary
   functions. Check safe accounting of namespace contents and typed SDK
   projections. Retain the qualified model metadata warning if unresolved.
   *Evidence:* the lane compares every body Codex sent with the body the
   supplier received: identical apart from the model ID, holding only
   functions and the three namespaces, whose eight members keep their names
   and object schemas. Wyrd refuses hosted search, so its absence is the
   client's. The lane prints Codex's metadata warning and the docs publish it.
   Accounting reads namespaces in place (`openai_responses_accounts_for_namespace_contents`).
   Catalog pricing treated any namespace as hosted search and left the call
   unpriced; `only_namespaces_of_functions_are_free_of_hosted_surcharges`
   pins the correction. A Prompt round trip pins the Python projections.
2. Exercise a namespaced function and matching result through native
   Responses separately from ordinary exec_command. Detect crossed namespace
   or call identity. Reject malformed shapes without flattening or granting
   new hosted capabilities. Withhold unsupported execution claims.
   *Evidence:* `test_namespaced_function_result_reaches_its_own_call` has the
   official SDK answer an ordinary `lookup` and a `crm` `lookup`. Results
   return in reverse order and each reaches its own call. The supplier refuses
   a dropped namespace, a swapped one and an unknown call ID. Malformed
   namespaces, hosted search inside or beside one, and nested namespaces get
   HTTP 400 with no dispatch. A Skald Agent keeps namespace and name apart up
   to dispatch and refuses every namespaced call:
   `namespaced_call_never_runs_an_ordinary_tool` attaches ordinary tools named
   `crm.lookup` and `lookup`, and neither runs. The docs say Codex was never
   made to run a namespaced tool.
3. Complete the common session through Responses, including the actual
   tool result and client-initiated summary after the configured threshold,
   ordinary continuation and direct cancellation. Check replayed history
   without relying on provider-side state or an optional metadata lookup.
   *Evidence:* exactly four supplier requests: read, client summary, copy and
   answer. Each has `store: false`, no previous response and one recorded row
   with exact usage and cost. The interrupted client exits 1, after which the
   lane observes upstream EOF, one request, one `cancelled` row, one staged
   record and released concurrency. strace shows no other destination.

## Verification

Run dev:test on wyrd-skald-spec and wyrd-skald-providers for wire and
accounting. Use py:setup and affected py:test:unit projection tests,
the Python OpenAI Responses journey and TASK-010’s new
test:gateway:coding-clients lane selecting Codex. Verify generated
contracts and published configuration. Reuse the common session harness,
not another client's evidence. Coordinate fixture edits with TASK-012.
The [experiment](../design/experiments.md#codex-cli-01800) exercised only
ordinary function execution despite carrying namespaces.

Apply shared file and Clippy caps, open baseline and evidence rules.

## Execution record

Code at 0b3819d24d, merged with `main` at f737621c43. All results exit 0.

- `test:principals:integration`, the whole aggregate, 184 tests on 0b3819d24d,
  including `pg_openapi_contract` 30
- `test:gateway:coding-clients` for `codex`, `claude` and `antigravity`, which
  share one lane, on the content of 0b3819d24d
- `test_gateway_openai_client.py` under repository Postgres, 26 tests holding
  both the TASK-001 and the TASK-011 cases
- `dev:test` over all of `wyrd-skald-spec` 120, `wyrd-skald-providers` 70,
  `wyrd-skald-agent` 20, `wyrd-gateway` 119 and `wyrd-spec` 848, the
  `wyrd-skald-agent` integration target 146, `vala-verify-agent` 58, and the
  `wyrd-spec` gateway contract tests with the `server` feature 2
- `py:test:unit` 730, `py:lints`, `py:typecheck`
- `lint:wyrd-sdk-python`, and Clippy with warnings denied on the affected
  crates and the `server_verification` target
- `fmt:check`, `lint:workspace:governance`, `check:deps`, `codegen:check`,
  `docs:check`, `git diff --check`

Results not marked otherwise ran on 63f8b5a6da. The only later code change is
the version check in `scripts/server/test-coding-clients.py`.

Baseline: no base run. The final candidate has no failure to compare. The
design experiment records the base refusing each namespace.

Round 1 repairs:

- A namespaced call read as `crm.lookup` could run an ordinary tool of that
  name. `ToolCallView` and the Agent now carry the namespace separately. The
  regression test fails when dispatch compares the joined name.
- The Responses Python views moved to `sdks/wyrd-sdk-python/src/prompt/`. The
  Python API and stubs are unchanged. Registration attaches
  `openai_responses()` to the two classes that stay in `skald-prompt`.
- Responses items, function calls, tools and every moved view have rustdoc.

Round 2 repair, rustdoc only, at 26f46697e0: the Responses request view's
field is documented and the item `kind` doc names `compaction`. `fmt:check`,
`lint:wyrd-sdk-python`, `lint:workspace:governance` and
`git diff --check origin/main HEAD` exit 0. The behavioral results above still
apply, as no code or test changed.

Corrections beyond the named owners, each needed by this contract:

- Codex reaches github.com, api.github.com, chatgpt.com and ab.chatgpt.com by
  default. The lane sets, and the docs publish, `features.plugins = false` and
  `analytics.enabled = false`.
- The served OpenAPI dropped `type` beside a `$ref`, which would have hidden
  the shared function declaration's discriminator. Fixed in the converter.
- Edited Rust files opt in to the Clippy size lints, so accounting, compaction
  and the Agent run loop were split. The run loop's tool execution is now
  `loop_runtime/tool_dispatch.rs`. Behavior is unchanged except for refusing
  namespaced calls.
- `pg_hosted_compaction.rs` was already over the line cap. Its two response
  builders now share an envelope, so the new field does not grow it.
- The lane's version check compares everything a CLI prints up to its version,
  because Codex prints `codex-cli 0.180.0`.

Limits: the supplier is controlled, never live OpenAI. Only headless
`codex exec` is proven, and only on Linux with strace. Namespaces hold
functions alone; custom tools inside one are refused. No Python path yields a
`ProviderResponse`, so its re-attached accessor is checked only for presence.
