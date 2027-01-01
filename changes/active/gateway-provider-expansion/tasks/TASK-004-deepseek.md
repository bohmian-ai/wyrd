---
id: TASK-004
kind: implementation
status: review
spec: SPEC-gateway-provider-expansion
spec_revision: 1
requirements: [REQ-002, REQ-004, REQ-005, REQ-009, REQ-010]
depends_on: [TASK-003]
---

# Configure and invoke DeepSeek without taking over custom keys

[Phase 3](../design/notes.md#delivery-plan) · [Spec](../spec.md) · [Shared delivery rules](TASK-001-streamed-tools.md#shared-delivery-rules)

TASK-003 provides read compatibility. Enable the first new identity
with its administration, routing, reference pricing and real consumer.
Extend wyrd-spec gateway credential and deployment owners, existing admin
and snapshot paths, wyrd-cli gateway deployment put, providers/ and the
OpenAI wire owner. Reuse Skald transport and pricing.rs. Coordinate adapter
enums, SDK projections, schemas and CLI setup with subsequent bindings.
Exclude managed provisioning, Prompt expansion and new storage.

## Acceptance

1. Through the installed CLI supply deployment, adapter, exact models,
   credential name and local environment variable name. Inspect redacted
   readback and atomic composite apply. Missing key or invalid deployment
   leaves prior state unchanged. No key in argv, address input, price
   import or implicit grant. Preserve file-based setup and existing SDK,
   CLI, HTTP and MCP administration journeys on affected surfaces.
2. Bind builtin:deepseek beside a custom deepseek credential. Reject crossed
   identities, alternative auth, URL overrides and arbitrary colon IDs.
   Check unchanged grants, prices, payer and pins on the custom target.
   Reload and rotate the key. Verify the intended destination receives
   only the new credential. After revocation verify no dispatch. A second
   tenant must never reach the first tenant's credentials.

3. Discover deepseek-flash and complete Chat and stateless Responses with
   returned functions via stock OpenAI. Assert the exact two REQ-005 paths.
   Omit upstream store for absent or false. Refuse true, stored continuation
   and unsupported operations before dispatch. Distinguish failed terminal
   events from success and verify cached versus ordinary usage.
4. Apply the [common binding proof](#binding-proof) to both DeepSeek
   routes. For shared accounting, refresh the catalog and observe changed
   analytics with unchanged pinned enforcement. Check rejecting versus
   report-only unknown prices and missing, contradictory, malformed and
   overflowing counts. Count included cache and reasoning subsets once.
   Reuse these owner checks for TASK-005 and TASK-006.
5. Prove the writer transition below with the TASK-003 tenant scenario.
   Preserve its results for unchanged common paths in phase 4.

## Binding proof

For each adapter use installed CLI setup and verify typed administration
and redacted readback. Reject mismatched bindings in both directions,
alternate auth, URL overrides, unsupported operations and initial Agent
Prompt selection. Inspect the
production HTTPS destination at the binding because loopback masks host
errors. For each route use the real client and receiver to observe bounded
buffered and streamed text, path, stripped prefix, supplier-only bearer,
native errors and terminal usage. Check discovery, correct supplier price,
tenant override precedence and successful zero-credit BYOK with no debit.

For each writer, verify its stored values on the pinned reader in isolation.
Allow only delivered suppliers. Exercise the non-overlap upgrade with zero
old readers and no traffic before starting writers. Verify all candidates
can read new data before traffic resumes. Stop selection, drain attempts
and remove new configuration before rollback. No production activation.

## Verification

Use dev:test on wyrd-spec and wyrd-gateway routing, pricing and protocol
checks, server PG snapshots and the Python OpenAI lane. Run the
TASK-003 cutover lane with the first enabled writer.
Use affected gateway administration and inference journeys, including
gateway_server_journey, installed CLI setup (test:local-dev:journey for
changed local setup), SDK and MCP cases selected from test:gateway:journey.
Check generated surfaces. Reuse unrelated auth and retry proof.

Apply shared file and Clippy caps, open baseline and evidence rules.

## Execution record

Base and pinned reader: `25287f079e5e89c937bc017d795c652301a009ee`. Final code
commit: `c2373c7a3742beb54e924b7b10ca82836962d8e0`; later commits change this file
only.

- **Design.** `deepseek` leaves the `wyrd-spec` list of read-only identities and
  gains a provider binding. Grok, Mistral and Meta stay on that list. Chat and
  Responses reuse the OpenAI wire owner; the binding holds only what DeepSeek
  would silently ignore: it withholds `store`, and refuses `store=true`, stored
  continuation and provider-run tools.
- **Item 1.** `wyrd gateway deployment put <name> --adapter ... --model ...
  --key-name ... --key-env ...` sends both documents as one composite
  apply. `built_in_deployment_is_put_without_a_document` covers redaction, a
  missing key and an invalid deployment leaving state unchanged, and rotation.
  Repeating the command writes only the credential. It refuses a differing
  deployment and points at `--file`, so stored access is never overwritten. The
  command needs `gateway:read`. Of two concurrent first creations, the last
  committed wins.
- **Item 2.** `built_in_and_custom_deepseek_stay_apart` covers both identities,
  crossed pairs, colon IDs, rotation, reload, revocation and a second tenant. It
  found that non-bearer authentication was accepted at write;
  `ProviderDeployment::validate` now refuses it.
- **Item 3.** `test_gateway_openai_client.py` finishes buffered and streamed tool
  turns on both routes with stock `openai`, and covers the exact paths, `store`,
  failed terminals, refusals without dispatch and native errors. A unit test
  beside the binding pins the production HTTPS destinations.
- **Item 4.** `deepseek_usage_is_costed_once_from_the_price_in_force` refreshes the
  catalog and checks changed analytics against pinned enforcement, tenant price
  precedence, and rejecting and report-only unknown prices.
  `deepseek_on_a_tenants_own_key_is_never_debited` covers zero credit. Usage owner
  tests cover missing, contradictory, malformed and overflowing counts.
- **Item 5.** `mise run test:gateway:cutover 25287f079e c2373c7a37 --enabled deepseek`
  passed. The writer stored and served DeepSeek; the reader then ran alone, read
  the stored rows and offered no new model; the writer returned to remove them;
  and the reader served its restored traffic. Record:
  `target/cutover/record-25287f079e-c2373c7a37-deepseek-passed.json`, SHA-256
  `044c041f1dea7254e0c2312729f6b243a0b2419a1712ded199447df70f673680`.
- **Price limitation.** The live reference catalog prices `deepseek-flash` by time
  of day, which Wyrd does not represent, so the model is unpriced until an
  administrator records a price. The guide says so. Price tests use a local
  catalog with one flat price.
- **Not proven here.** No live DeepSeek key or network was used.

### Structure changes forced by governance

Editing a file opts it into the function caps. `server.rs` in `wyrd-testing`
moved its composition steps to `server/compose.rs` and its gateway knobs to
`server/gateway.rs`. The two long tests in `pg_invocation_tests/ingress.rs` became
named steps, with the same 73 assertions and 86 expectations. One Skald batch
test moved its mock setup to a helper.

### Checks

| Check | Result |
|---|---|
| Library and binary tests of `wyrd-spec`, `wyrd-gateway`, `wyrd-skald-providers`, `wyrd-server-gateway`, `wyrd-testing`, `wyrd-cli`, with PG | 1,293 passed; see baseline |
| CLI `gateway_server_journey` | 4 passed |
| Rust gateway, Vault, MCP, Rust SDK journeys | 37, 2, 1, 55 passed |
| Python and TypeScript gateway journeys | 149, 61 passed |
| `test:local-dev:journey` | passed |
| `test:principals:integration` | passed |
| `check` (format, governance, workspace-hack, workspace Clippy) | passed |
| `check:deps`, `codegen:check`, `py:lints`, `py:typecheck`, `docs:check` | passed |
| `git diff --check origin/main HEAD` | clean |

The parts of `test:gateway:journey` ran separately, each on its own Postgres.
The Vault, MCP, SDK, local setup and principals lanes, the Rust gateway lane and
the workspace Clippy pass ran on `ad7745b0c3`. The final commit changes only two
CLI option names, their guide text and one doc comment, so those results are
reused. Everything else ran on the final commit or on content it does not change.

### Baseline

`gateway_capabilities_filter_refuse_and_audit` in `wyrd-server-gateway` fails
intermittently because audit decisions can arrive in another order. It failed 5 of
25 runs on the base and 2 of 10 here, with the same assertion and values. Its
file, this crate's production code and the outbox are unchanged, so it is left
for separate repair.
