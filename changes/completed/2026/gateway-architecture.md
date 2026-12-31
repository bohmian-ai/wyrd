# Gateway architecture

**Completed** on 2026-12-30 for `SPEC-gateway-architecture` approved revision 3
at `main` `5357662e60` (PRs
[#356](https://github.com/bohmian-ai/wyrd/pull/356)–[#361](https://github.com/bohmian-ai/wyrd/pull/361),
range `f0c068ed87..5357662e60`). All six implementation slices
(`TASK-001`–`TASK-003` under revision 2 and `TASK-005`–`TASK-007` under
revision 3; `TASK-004` superseded) passed independent read-only Codex
`gpt-6.3-astra` medium review, and final `$wyrd-change-review` returned
**PASS** on `5357662e60` across `REQ-001`–`REQ-008`.

This change gives maintainers one repeatable, statically dispatched pattern for
integrating providers inside the existing crates while preserving public
routes, OpenAPI, caller behavior, security boundaries, and warm-call costs.
No new providers, operations, endpoints, SDK helpers, billing sources,
migrations, or crates were added.

## Landed changes

| Task | PR | Landed commit | Scope |
|---|---|---|---|
| `TASK-001` | [#356](https://github.com/bohmian-ai/wyrd/pull/356) | `e38584a731` | Direct `HttpProviderDispatch` in `GatewayEngine`, inline `CallPlan` fallback matching, test-only `Scripted` fixture |
| `TASK-002` | [#357](https://github.com/bohmian-ai/wyrd/pull/357) | `158b8f4f5a` | Protocol-owned stream/error/usage conversion, protocol-agnostic relay, shared Gemini/Vertex conversion |
| `TASK-003` | [#358](https://github.com/bohmian-ai/wyrd/pull/358) | `f8cbd72295` | Immutable `PreparedDeployment` at snapshot decode, composition-time retry policy, per-attempt credential resolution |
| `TASK-005` | [#359](https://github.com/bohmian-ai/wyrd/pull/359) | `ab5d68a05c` | Six provider bindings under `wyrd-gateway/src/providers/` wired into snapshot, routing, pricing, and HTTP dispatch |
| `TASK-007` | [#360](https://github.com/bohmian-ai/wyrd/pull/360) | `251a114783` | Server workflow splits (`routes/`, `pg_invocation_tests/`, `pg_administration_tests/`), byte-identical OpenAPI |
| `TASK-006` | [#361](https://github.com/bohmian-ai/wyrd/pull/361) | `5357662e60` | Four wire-format owners under `wyrd-gateway/src/protocols/`, `adapter/tests.rs` split, closed `Repeated` scripted enum |

## Gateway source layout

The existing crate boundaries remain unchanged
([ownership and interfaces](../../initiatives/gateway-access/design.md#ownership-and-interfaces)).
Inside [`crates/wyrd/wyrd-gateway/src/`](../../../crates/wyrd/wyrd-gateway/src/),
responsibilities are separated across three distinct directories:

- **`providers/`** (`mod.rs`, `openai.rs`, `anthropic.rs`, `gemini.rs`,
  `vertex.rs`, `jev.rs`, `compatible.rs`): binds destination, accepted
  authentication, pricing catalog identity, operation-to-protocol selection,
  Prompt compatibility, local variations (such as `Gemini::refuses`), and
  concrete Skald client construction.
- **`protocols/`** (`mod.rs`, `usage.rs`, `openai/`, `anthropic/`, `google/`,
  `jev/`): owns each wire format once — validation/checks, tool and schema
  representation, request encoding, buffered replies, errors, stream events,
  and usage normalization.
- **`adapter/`** (`mod.rs`, `http.rs`, `stream.rs`, `tests.rs`,
  `tests/capture.rs`): shared `check`, `prepare`, `complete`, direct HTTP
  dispatch, and bounded relay (framing, backpressure, cancellation, and one
  terminal `StreamEnd`).

## How to add a provider

Every provider follows one typed pattern (new built-ins require recompilation;
operators select compiled providers at runtime):

1. **Reuse an existing protocol:** add the binding under `providers/` mapping
   operations to an existing `Wire` variant (e.g. `compatible.rs` reuses
   OpenAI conversion with its own destination, auth, and independent pricing
   identity).
2. **Isolate a variation:** keep provider-only checks or routing differences
   in `providers/<name>.rs` (e.g. `Gemini::refuses`, Gemini Decisions vs
   Vertex refusal, Gemini API key vs Vertex project/location + bearer over
   shared `protocols/google/`). For a wire-format variation, select a distinct
   `Wire` variant (and match it in `complete` for buffered typed replies)
   without altering peer providers.
3. **Add a distinct protocol:** implement checks, encoding, replies, errors,
   events, and usage under `protocols/<format>/` behind the same adapter entry
   points (as Anthropic Messages, Google GenerateContent, and Jev SystemOne
   do) without adding supplier branches to admission, retries, the relay, or
   settlement.

## Decisions and lasting constraints

- **Static dispatch everywhere (REQ-005).** `GatewayEngine` owns concrete
  `HttpProviderDispatch` directly, `CallPlan` matches fallback scopes inline,
  and test-only `Scripted` dispatch uses a closed `Repeated` enum behind
  `test-support` (excluded from release server features, verified in
  `wyrd-server --release` with zero `ProviderDispatch`, `Scripted`,
  `async_trait`, or dispatch-future vtable relocations).
- **Prepared deployments without shared secrets (REQ-006, REQ-008).**
  `PreparedDeployment` parses compatible endpoints and custom auth header names
  once at snapshot decode and retains the admitted destination and price across
  snapshot replacement. Resolved BYOK credentials stay per-attempt; endpoints
  are screened on every attempt under
  [`architecture/wyrd-security-posture.md`](../../../architecture/wyrd-security-posture.md#outbound-credentials-and-ssrf-defense).
- **Single capability contract (REQ-004).**
  [`ProviderAdapter::serves` and `ProviderDeployment::serves`](../../../crates/wyrd-spec/src/gateway/deployment.rs)
  remain the sole source for discovery, validation, translation eligibility,
  and routing. `prepare` calls `check` so they cannot disagree.
- **Overflow safety on translated Chat usage.** When Anthropic or Google token
  totals overflow `u64`, translated Chat replies omit unrepresentable usage
  rather than panicking in debug or wrapping in release; normalized accounting
  already treats overflowing sums as unknown.
- **Module size ceiling (REQ-007).** All 82 Rust files across `wyrd-gateway`
  and `wyrd-server-gateway` are at or below 1,903 physical lines (ceiling
  2,500) with workspace lint inheritance intact.
- **Disclosed pre-existing rustdoc links.** Five broken intra-doc links in
  untouched `wyrd-server-gateway` files (`ingress.rs:124,126`,
  `invocation.rs:8,1135`, `snapshots.rs:221`) predate this change and remain
  for their owner.

## Maintainer checklist

For every provider binding, trace one supported operation and one refusal
through the code and tests:

1. Where do [`ProviderAdapter::serves` / `ProviderDeployment::serves`](../../../crates/wyrd-spec/src/gateway/deployment.rs),
   [`CallPlan`](../../../crates/wyrd/wyrd-gateway/src/routing.rs), and
   [`check`](../../../crates/wyrd/wyrd-gateway/src/adapter/mod.rs) restrict operations?
2. Which `protocols/` owner does each operation reuse or implement?
3. Where does supplier-specific behavior live (`providers/<name>.rs`)?
4. How does Skald apply the attempt credential and how does the protocol report usage?
5. Which integration tests prove compatibility and prevent an invalid send?

## Acceptance evidence

Verified on integrated `main` (`5357662e60`) with independent
`$wyrd-change-review` **PASS** (Codex `gpt-6.3-astra` medium):

| Check | Revision | Result |
|---|---|---:|
| `wyrd-gateway` + `wyrd-server-gateway --lib` (nextest discovery & Postgres run) | `5357662e60` | 204/204 passed (94 + 110, 0 ignored) |
| `mise run test:gateway:journey` — native Rust journeys | `5357662e60` | 26/26 passed |
| `mise run test:gateway:journey` — Vault rotation & fail-closed journeys | `5357662e60` | 2/2 passed |
| `mise run test:gateway:journey` — CLI & MCP surface journeys | `5357662e60` | 3 + 1 passed |
| `mise run test:gateway:journey` — Rust SDK (`wyrd-ai`) journeys | `5357662e60` | 55/55 passed |
| `mise run test:gateway:journey` — Python SDK journeys | `5357662e60` | 92/92 passed |
| `mise run test:gateway:journey` — TypeScript SDK journeys | `5357662e60` | 61/61 passed (5 files) |
| `lint:workspace:governance`, `check:deps`, release feature tree (`[]` on both gateway crates) | `5357662e60` | PASS |
| Physical file limits across all 82 Rust files (`wyrd-gateway` + `wyrd-server-gateway`) | `5357662e60` | Max 1,903 <= 2,500 |
| Reconciled `REQ-006` warm-call & endpoint cost deltas (`f0c068ed87..5357662e60`) | `5357662e60` | 0 regressions; warm SQL = 0; endpoint/header/retry/future costs reduced |
| Public OpenAPI (`gateway_router` 31 ops, `gateway_ingress_router` 22 ops, served `/openapi.json` 349 ops / 1,125 schemas) | `acaa180eb4` (`#360`) | Byte-identical |
| `wyrd-server --release` symbol & vtable relocation audit | `2b41e49f42` (`#359`) | Zero erased dispatch futures or test branches |

Permanent authorities:
[`architecture/wyrd-design.md`](../../../architecture/wyrd-design.md),
[`architecture/wyrd-security-posture.md`](../../../architecture/wyrd-security-posture.md),
and [`changes/initiatives/gateway-access/design.md`](../../initiatives/gateway-access/design.md#ownership-and-interfaces).
