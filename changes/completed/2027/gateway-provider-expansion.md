# Gateway provider expansion

**Completed** on 2027-01-01 for `SPEC-gateway-provider-expansion` approved
revision 1 at `main` `27b49cdeb8` (PRs
[#364](https://github.com/bohmian-ai/wyrd/pull/364)–[#376](https://github.com/bohmian-ai/wyrd/pull/376),
range `95ac55b081..27b49cdeb8`, built on the workspace governance ratchet in
[#363](https://github.com/bohmian-ai/wyrd/pull/363), `95ac55b081`). All 12
implementation slices (`TASK-001`–`TASK-012`) and the integrated repair passed
independent read-only Codex `gpt-6.3-astra` medium review, with `high` `$5why`
root-cause audits on `TASK-001`, `TASK-008` and `TASK-009`. Final
`$wyrd-change-review` returned **PASS** on `27b49cdeb8` across
`REQ-001`–`REQ-010`.

An application can now discover a permitted model that supports its whole
turn, stream a function call, run it locally and return the result through the
same client. Administrators can offer DeepSeek, Grok, Mistral and Meta Muse
with tenant credentials, and three stock coding CLIs work with only a Wyrd
key. No migrations, crates, hosted state or managed provisioning were added.

**Two release gates remain open.** All acceptance evidence comes from
controlled local receivers. See [open release gates](#open-release-gates)
before advertising or activating a supplier.

## Landed changes

| Task | PR | Landed commit | Scope |
|---|---|---|---|
| `TASK-010` | [#364](https://github.com/bohmian-ai/wyrd/pull/364) | `09caa89e43` | Claude Code native Messages: `beta=true` query, approved version and beta headers, traced coding-client lane |
| `TASK-001` | [#365](https://github.com/bohmian-ai/wyrd/pull/365) | `87de7954b3` | Streamed Anthropic tool turns from OpenAI Chat, one borrowed `chat::history` validator |
| `TASK-012` | [#366](https://github.com/bohmian-ai/wyrd/pull/366) | `f737621c43` | Antigravity CLI native Gemini journey and setup docs |
| `TASK-011` | [#367](https://github.com/bohmian-ai/wyrd/pull/367) | `63ef461d14` | Typed tool namespaces preserved through Codex Responses and Skald dispatch |
| `TASK-002` | [#368](https://github.com/bohmian-ai/wyrd/pull/368) | `08f60d687f` | `GET /v1/gateway/capabilities`, bounded discovery reads, Jev validation |
| `TASK-007` | [#369](https://github.com/bohmian-ai/wyrd/pull/369) | `83719c25a0` | Signed Google tool calls through stock Chat on Gemini and Vertex |
| `TASK-003` | [#370](https://github.com/bohmian-ai/wyrd/pull/370) | `25287f079e` | Readers for the four `builtin:` identities, two-build cold-cutover lane, upgrade and rollback docs |
| `TASK-009` | [#371](https://github.com/bohmian-ai/wyrd/pull/371) | `bfa9cf2e49` | Caller-replayed stateless Responses translated to Anthropic Messages |
| `TASK-008` | [#372](https://github.com/bohmian-ai/wyrd/pull/372) | `cabaf3dcb9` | Output constraints, media, reasoning effort, canonical `TokenCounts` usage |
| `TASK-004` | [#373](https://github.com/bohmian-ai/wyrd/pull/373) | `2d5fbc8abd` | DeepSeek Chat and Responses, `--key-name`/`--key-env` CLI setup, custom `deepseek` keys left alone |
| `TASK-005` | [#374](https://github.com/bohmian-ai/wyrd/pull/374) | `173ff5397f` | Grok Responses with explicit storage refusal |
| `TASK-006` | [#375](https://github.com/bohmian-ai/wyrd/pull/375) | `15091b4eb8` | Mistral and Meta Muse over shared Chat |
| Integrated repair | [#376](https://github.com/bohmian-ai/wyrd/pull/376) | `27b49cdeb8` | Shared stored-state and readable-reasoning rules on DeepSeek Responses |

## Qualified routes

Qualified against controlled receivers, not live suppliers. Model IDs are
exact: another member of the same family is not covered. Deployment prefixes
are examples.

| Address | Qualified operations | Boundary |
|---|---|---|
| `anthropic/claude-sonnet-4-6` | Native Messages, translated Chat, translated stateless Responses | Responses needs `store=false` and bounded output |
| `gemini/gemini-3.5-flash` | Native GenerateContent, translated Chat | Developer API key; signed history replayed unchanged |
| `vertex/gemini-3.5-flash` | Same as Gemini | Separate project, location and bearer |
| `openai/gpt-5.4` | Native Chat and Responses | Native stored state stays pinned to its deployment |
| `jev/jev-1.16.0` | SystemOne, constrained Chat questions | Buffered only |
| `deepseek/deepseek-flash` | Chat and stateless Responses | Refuses stored state; catalog cannot value its time-of-day price |
| `grok/grok-4.7` | Responses only | Caller must send `store=false`; no server-run tools |
| `mistral/mistral-large-4-0` | Chat only | Bound output with `max_tokens` |
| `meta/muse-spark-1.3` | Chat only | Refuses `stop`; [written authorization required](#open-release-gates) |

## Client acceptance

Each unmodified CLI held only a Wyrd key. Each journey covered a local read of
an unpredictable value, the matching upstream tool result, a context summary
through ordinary inference, continuation, a real file edit, and cancellation
that closed the upstream. Setup commands and limits live in the
[gateway guide](../../../docs/src/content/docs/connect/set-up-the-llm-gateway.mdx).

| Client | Route | Pinned settings |
|---|---|---|
| Claude Code 2.1.354 | Messages, `anthropic/claude-sonnet-4-6` | `ANTHROPIC_BASE_URL` is the Wyrd origin without `/v1`; Wyrd key in `ANTHROPIC_API_KEY` |
| Codex CLI 0.180.0 | HTTP Responses, `openai/gpt-5.4` | Custom provider with the Wyrd `/v1` base and `env_key`; top-level `web_search = "disabled"` |
| Antigravity CLI 1.6.7 | GenerateContent, `gemini/gemini-3.5-flash` | `modelProvider` is `gemini`, `GOOGLE_GEMINI_BASE_URL` is the Wyrd origin, selector `gemini-api://gemini/gemini-3.5-flash` |

A new client version requires requalification. Token counting and remote
compaction stay in [P1](../../initiatives/gateway-access/roadmap.md#p1-routing-and-broader-compatibility):
no pinned client needed either one.

## Decisions and lasting constraints

**One owner per rule.** The [source layout](../2026/gateway-architecture.md#gateway-source-layout)
is unchanged. Extend these owners instead of adding a parallel check:

| Rule | Owner |
|---|---|
| Token normalization and subsets counted once; contradictory or overflowing usage stays unknown | `TokenCounts` in [`protocols/usage.rs`](../../../crates/wyrd/wyrd-gateway/src/protocols/usage.rs) |
| Wire format and the dialects each operation accepts | `Wire` in [`protocols/mod.rs`](../../../crates/wyrd/wyrd-gateway/src/protocols/mod.rs) |
| Whether a Responses body is tied to one account (`holds_state()`) or needs stored content (`needs_stored()`, `needs_stored_beyond_text()`) | [`protocols/openai/responses.rs`](../../../crates/wyrd/wyrd-gateway/src/protocols/openai/responses.rs) |
| Supplier endpoint, auth, catalog identity and refusals | [`providers/`](../../../crates/wyrd/wyrd-gateway/src/providers/) |
| Discovery, derived from the same checks that route calls | [`capabilities.rs`](../../../crates/wyrd/wyrd-gateway/src/capabilities.rs) |
| Price selection and cost arithmetic | [`pricing.rs`](../../../crates/wyrd/wyrd-gateway/src/pricing.rs) |
| One-command credential and deployment setup through the existing atomic apply | [`wyrd-cli/src/gateway.rs`](../../../crates/wyrd/wyrd-cli/src/gateway.rs) |

**Storage differs by supplier.** Never fill in or drop a caller's storage
choice to make a request fit:

| Supplier | `store` | Replayed reasoning and stored state |
|---|---|---|
| OpenAI | Native behavior | Stored state and opaque reasoning pin the call to the requested deployment |
| DeepSeek | Omitted upstream when absent, null or `false`; otherwise refused | Needs nonblank `reasoning_text`; encrypted-only reasoning and stored references are refused |
| Grok | Must be explicitly `false`, and is sent, because xAI stores by default | Needs nonblank `encrypted_content`; stored references are refused |
| Anthropic (translated) | Must be explicitly `false` | Caller replays the whole conversation |

A request Grok cannot serve but that holds no provider state may use an
eligible configured fallback (`REQ-002`), under that supplier's storage rules.
A request that holds provider state never falls back. `store=false` is not a
zero-retention agreement.

- **Built-in identities cannot take over custom keys (`REQ-004`).**
  Credentials use the exact identities `builtin:deepseek`, `builtin:grok`,
  `builtin:mistral` and `builtin:meta`. The colon is outside the tenant name
  grammar, so an existing custom `deepseek` keeps its key, price, pins and
  payer.
- **Discovery never promises the unknown (`REQ-002`, `REQ-003`).** Unlisted
  combinations are unknown, not supported. Warm pages issue no SQL, and no
  page reads a supplier, Bifrost or a secret.
- **Constraints are kept or refused (`REQ-007`).** An unrepresentable schema
  keyword or control is refused before dispatch, without falling back to a
  model that would ignore it.
- **Google signatures belong to the caller (`REQ-006`).**
  `extra_content.google.thought_signature` returns unchanged on its own call.
  The gateway never fabricates, caches or records it.
- **DeepSeek cost is unknown by default.** An administrator must record a
  tenant price, or a policy that rejects unknown cost refuses the call.
- **Static dispatch and size limits (`REQ-010`).** Selection, routing and
  execution use concrete types only. Gateway Rust files stay within 2,500
  lines (largest 2,047). The #363 governance lint covers all 119 Rust files
  changed in this range.
- **Cold cutover, readers first.** Two releases must not serve one database:
  an older server that reads a new identity loses every gateway call in that
  tenant. Upgrade every replica before writing new provider configuration. To
  roll back, close traffic, drain calls, delete new deployments and then their
  credentials, and only then start the old release. Follow the
  [upgrade steps](../../../docs/src/content/docs/operate/deploy-wyrd-for-a-team.mdx).

## Open release gates

Completion does not close either gate:

1. **Live supplier qualification.** Dated live evidence is required before
   advertising live compatibility for any route or client above. Record the
   date, client build, supplier channel, model and returned revision,
   location, dialect, options, stream mode, terminal outcome, normalized usage
   and price. Withhold combinations without it.
2. **Written Meta authorization.** Required before any external Meta
   activation, including BYOK. Wyrd holds none and does not check for it.
   `wyrd init` excludes Meta for this reason.

Paid access remains with
[managed inference and billing](../../active/managed-inference-billing/design/notes.md).

## Known limitations

Both predate this change, sit in shared code and remain for their owners:

- `gateway_capabilities_filter_refuse_and_audit` in
  [`routes/models.rs`](../../../crates/wyrd/wyrd-server-gateway/src/routes/models.rs)
  fails intermittently on the order of its audit decisions.
- A native buffered Chat answer with `finish_reason: "error"`, or a native
  buffered Responses answer with status `incomplete`, is recorded as
  succeeded. Streamed answers and translated Responses record failure. The
  caller still receives the supplier's answer unchanged.

## Acceptance evidence

Each row names the revision it ran on. `27b49cdeb8` has the same code as
`e6611f126b`. That differs from `840d82b0c0` only in DeepSeek's reasoning
check, which the unit and OpenAI client rows cover.

| Check | Revision | Result |
|---|---|---:|
| `wyrd-gateway` unit tests | `e6611f126b` | 176/176 passed |
| `test_gateway_openai_client.py` | `e6611f126b` | 106/106 passed |
| `mise run test:gateway:cutover`, `25287f079e` → `e6611f126b`, all four providers enabled | `e6611f126b` | PASS, record SHA-256 `b9f04494...759f` |
| `mise run test:gateway:coding-clients` (`claude`, `codex`, `antigravity`) | `840d82b0c0` | 3/3 passed |
| `mise run test:gateway:journey` | `840d82b0c0` | 106 Rust, 197 Python, 61 TypeScript passed |
| `mise run test:ingress:journey` | `840d82b0c0` | PASS |
| Packaged CLI setup, `test_installed_cli_gateway_setup` | `284d9ed5ee` (`#375`) | PASS |
| `mise run test:principals:integration` | `284d9ed5ee` (`#375`) | PASS |
| `lint:workspace:governance` over `95ac55b081..27b49cdeb8` | `27b49cdeb8` | PASS, 119 Rust files |

Permanent authorities:
[`architecture/wyrd-design.md`](../../../architecture/wyrd-design.md#gateway-pricing-and-status),
[`architecture/wyrd-security-posture.md`](../../../architecture/wyrd-security-posture.md#outbound-credentials-and-ssrf-defense),
[`changes/initiatives/gateway-access/design.md`](../../initiatives/gateway-access/design.md#p0-provider-capabilities)
and the [deployment contract](../../../crates/wyrd-spec/src/gateway/deployment.rs).
