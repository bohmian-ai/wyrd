# Gateway provider expansion

Status: finalized

[Gateway access, P0 change 2](../../../initiatives/gateway-access/roadmap.md) · [Approved scope](../../../initiatives/gateway-access/design.md#provider-coverage) · [Completed architecture](../../../completed/2026/gateway-architecture.md) · [Qualification matrix and sources](qualification.md)

An application should be able to find an authorized model, ask for a tool,
execute it locally and finish the turn through its existing client. It should
know which combinations work before sending a prompt. Add Grok, DeepSeek,
Mistral and Meta Muse to that same governed path. Keep BYOK usable without
a Wyrd balance. The maintainer approved the scope, structure and delivery sequence.
The [CLI qualification design](coding-clients.md) is approved
within this change.

## First useful result

A stock OpenAI Python client lists models, selects
`anthropic/claude-sonnet-4-6` and sends Chat with a weather function,
`max_completion_tokens`, `stream=true` and usage requested. Today
[models](../../../../crates/wyrd/wyrd-server-gateway/src/routes/models.rs)
lists addresses only. [GatewayInvocation](../../../../crates/wyrd/wyrd-server-gateway/src/invocation.rs)
checks the caller and [CallPlan](../../../../crates/wyrd/wyrd-gateway/src/routing.rs)
checks candidates. The [shared Chat check](../../../../crates/wyrd/wyrd-gateway/src/protocols/openai/chat.rs)
refuses streamed tools before Anthropic sees a byte. The
[existing journey](../../../../sdks/wyrd-sdk-python/tests/integration/gateway/test_gateway_openai_client.py)
asserts that refusal.

For a qualified target, translate to Messages, relay indexed tool deltas
and finish with `tool_calls`. The application assembles and validates the
arguments, calls its function and sends the assistant call and matching
tool result back in a second Chat request. Anthropic receives the original
ID and result. The client receives the answer and terminal usage. Each call
settles once. Its attributed attempt evidence appears asynchronously in
`bifrost.gateway.calls`. Keep the pre-dispatch refusal test on a genuinely
unsupported combination. Two independent tests for tools and text streaming
cannot prove this exchange.

## Approved decisions

### Discovery and eligibility

Add **GET /v1/gateway/capabilities** on the authenticated Wyrd API with
the same caller and audited model invoke checks as `/v1/models`. Keep the
native list byte contract and qualified addresses. A separate HTTP read
lets an agent inspect combinations without changing stock SDK parsing or
requiring admin access. Document it in OpenAPI and the gateway guide.
No new discovery CLI, MCP, UI or SDK wrapper. Preserve existing administration
surfaces for the new adapter values. Require a scoped access token on this read through the standard HTTP
caller boundary. Keep raw key exchange at [the existing boundary](../../../../architecture/wyrd-design.md)
and leave stock clients on their existing ingress routes. This costs a
key-only agent one token exchange before its first rich lookup. Do not
inherit the raw-key middleware by mounting it in the inference router.

- Return `items` and optional `next_cursor`, ordered by deployment then
  model. Default 50, maximum 100. An optional exact `model` filter uses
  the qualified address. Missing and hidden entries both return an empty
  page. Reject malformed filters or cursors. Resume after the last visible
  key, reauthorize each page, promise no frozen view across edits. Expose
  no hidden totals, upstream locations, secret references or denied names.
- Enumerate only exact configured or explicitly provisioned targets.
  An unrestricted deployment supplies no list of names. An exact lookup
  may describe an allowed native target with unknown features. It never
  probes the supplier or confirms existence. Existing native passthrough
  remains valid. A price match or family name cannot qualify a model.
- Each item gives address, supplier, known revision, payer, applicable
  rate components with units, currency and revision, and capabilities
  grouped by input dialect and operation. Separate reference estimates
  from customer charges. BYOK incurs no Wyrd inference debit. Show unknown
  rates explicitly. No supplier terms, private budget or balance data.
- Include input modalities, context and output limits, cache controls,
  tool choices, parallelism, streaming, structured output and reasoning.
  Publish verified combinations as a set, with explicit known refusals.
  Unlisted means unknown. For example a streamed function may support
  automatic choice but lack strict arguments. Never infer their product.
  Discovery describes compatibility, never a capacity or price reservation.
- Extend [the deployment contract](../../../../crates/wyrd-spec/src/gateway/deployment.rs)
  once. Bind reviewed model facts to exact supplier, model revision where
  available, operation and dialect in the shipped capability data. Update
  through reviewed releases, independent of changing price data. No model
  literals in routing, client code or supplier switches in shared logic.
  Intersect with deployment restrictions and current grants. Recheck the
  actual request against every candidate, including overrides. Unknown
  never enables a new translation. Preserve existing valid calls.
- One HTTP request per page, no supplier or Bifrost reads, zero warm SQL
  and zero remote read waves with warm identity and snapshot. Reuse the
  existing coalesced snapshot miss and authority refresh paths once per
  missing resource. No row-dependent queries or secret resolution. At
  1 and 50 targets capture every statement, including denied targets.
  Verify cold reads against the existing indexed plans on large data,
  with EXPLAIN for affected reads. No new SQL or migration proposed.

### Translation and failure boundaries

Keep [the landed layout](../../../completed/2026/gateway-architecture.md#gateway-source-layout).
Use concrete compiled bindings in `providers/`, shared conversion under
`protocols/` and the existing bounded relay and dispatcher in `adapter/`.
Keep Skald responsible for wire types, auth mechanics and transport.
No new crate, registry, trait dispatch or boxed dispatch future, including
fixtures. Stay under 2,500 lines per Rust file. Preserve prepared snapshots,
borrowed checks, attempt-scoped secrets and the admitted price and endpoint.

1. **Tools.** Permit streamed tools only through a converter that can
   complete the return trip. Track each call by choice and block index
   for this stream only. Preserve IDs, names, argument order and result
   association. Never parse a fragment as a complete value. Respect
   existing buffer, deadline and cancellation limits. Reject malformed
   sequences, incomplete JSON, duplicate IDs and mismatched results.
   Preserve length and refusal outcomes. No successful tool finish on
   truncation, lost connection or missing terminal event. Pass complete
   Google arguments as one delta when that is what arrived.
2. **Structured output.** Qualify JSON mode, schema output and strict
   function parameters independently. Start translated schema support
   with closed objects, required scalar properties and string enums on
   Anthropic. Preserve stronger existing support. Reject unsupported
   constraints before dispatch. Never approximate strict guarantees with
   prompt instructions. Preserve refusal and incomplete output distinctly.
3. **Reasoning and media.** Preserve native effort, images and usage where
   qualified. No effort-to-budget guesses, silent image removal, new URL
   fetching or disclosure of private reasoning. Translate only documented
   equivalent controls. Keep usage independent of requested effort.
4. **Responses.** First translate OpenAI Responses to Anthropic Messages
   for explicit `store=false`, text instructions, ordered text history,
   function declarations, calls and results, with bounded output. Require
   complete caller replay. Preserve item and call IDs, event ordering,
   argument deltas, terminal status, errors and usage. Reject implicit
   storage, prior-response references, background work, hosted tools and
   unrepresentable items on this translation. Keep existing native state
   pinned. Avoid a lossy Responses → Chat → Messages conversion.
5. **Failures.** Preserve native error envelopes and stable field-specific
   errors. Scrub upstream details. Retain authorized ordered fallback,
   pins, cooldown, deadline and retry rules. Never downgrade a request,
   replay visible output, switch payer or retry an ambiguous side effect.
   A stale grant or incompatible fallback must yield zero traffic to that
   destination. Stop the upstream on disconnect and settle exactly once.

### Identity, cost and rollout

Use the existing gateway administration workflow to bind a BYOK key and
select a built-in and model. Derive destination, auth scheme and reference
catalog automatically. Extend [deployment put](../../../../crates/wyrd/wyrd-cli/src/gateway.rs)
with a built-in form taking deployment name, adapter, exact models,
credential name and a local environment variable name instead of a file.
Construct the existing composite apply request. Never put a secret in
argv. Preserve file mode, redaction and transactional refusal. Verify
through the installed CLI that a missing key or rejected deployment leaves
neither a partial credential nor a deployment. Never create grants on credential upload.
Spec 3 owns automatic funded provisioning and collision-free managed names.

**Avoid taking over custom credentials.** Today [custom adapters](../../../../crates/wyrd-spec/src/gateway/deployment.rs)
accept any nonreserved provider token. Reserving `deepseek` now would
invalidate a legitimate custom binding. Recommend four exact new credential
identities `builtin:deepseek`, `builtin:grok`, `builtin:mistral` and
`builtin:meta`. The colon lies outside [today's token grammar](../../../../crates/wyrd-spec/src/ids.rs).
Accept only those exact additional values at the gateway credential boundary.
Keep all other token validation, five existing built-ins and custom IDs
unchanged. Adapter names remain `deepseek`, `grok`, `mistral`, `meta`.
Identity must match in both directions. Reject a custom URL or alternate
auth scheme for these bindings. Preserve [tenant and provider binding](../../../../crates/wyrd/wyrd-sql/migrations/20260924000000_gateway_administration.sql)
through rotation, revocation and snapshot reload. No rewrite or alias.

Deploy readers everywhere before allowing writes of new values. Hold
activation during mixed versions. Verify an old custom `deepseek` key and
a new built-in side by side, including attempted cross-binding and the
actual destination and header for each. To roll back, stop new selections,
drain admitted attempts and remove new configuration through normal admin
operations before rolling back readers. Never reinterpret stored values.
Keep each capability and its supporting converter in the same release.

Follow [egress controls](../../../../architecture/wyrd-security-posture.md#outbound-credentials-and-ssrf-defense)
on every attempt. Preserve [quota and pricing](../../../../architecture/wyrd-design.md#gateway-quota-enforcement),
tenant overrides, pinned enforcement versus refreshed analytics and
[asynchronous recording](../../../../architecture/wyrd-design.md#recording-and-eventual-consistency).
No request-time price fetch, client rebuild, new blocking wait or per-call
database write. Stage audit and capture without waiting for persistence.

Normalize verified input, output, cache reads and writes, reasoning and
other chargeable units at the wire owner. Count included subsets once.
Missing, contradictory, malformed or overflowing counters remain unknown.
Preserve unknown-cost refusal versus report-only admission. Require complete
rates before offering a paid route. [Managed billing](../../managed-inference-billing/design/notes.md)
owns scheduled rates, funds, supplier agreements, recovery and debits.
BYOK tests establish usage and settlement, never a paid launch.

## Delivery plan

Deliver by direct task dependencies. Start TASK-001 and TASK-010
independently. TASK-002 follows TASK-001. TASK-003, TASK-007, TASK-008
and TASK-009 independently follow TASK-002. TASK-004 follows TASK-003.
TASK-005 and TASK-006 independently follow TASK-004. TASK-011 and
TASK-012 independently follow TASK-010. Start each eligible task as soon
as its prerequisites have merged and been verified on main. Run
independent work in isolated worktrees, staggering conflicting writes,
shared fixtures and packet edits. Preserve reader-before-writer rollout,
converter and capability co-delivery, and each writer’s compatibility
and rollback proof. Verify cross-provider and cross-client obligations on
the integrated change. Group numbers below organize outcomes only and
impose no additional delivery barriers.

| Order | Result and smallest decisive proof |
|---|---|
| 1 | Complete the Anthropic Chat journey above through the existing Python SDK test, real WyrdTestServer and repository Postgres. Inspect both upstream requests, client deltas and eventual usage. Interrupt after one fragment and detect any replay or duplicate settlement. |
| 2 | Expose the same decision through discovery. Page two callers with different grants, revoke one after listing, and capture all destinations including a healthy but incompatible fallback. Verify read budgets and existing native list behavior. |
| 3 | Deliver DeepSeek Chat and stateless Responses with the first new credential identity. Prove setup, reload, destination, both usage forms and price selection. |
| 4 | Add Grok, Mistral and Meta independently. Run the common buffered and streamed journey for each route plus its distinct refusal cases. |
| 5 | Complete the Google tool round trip independently on Gemini and Vertex. Interleave two tool calls at the conversion owner and return results in reverse order. Prove signatures survive. Exercise forced choice and refusal of unsupported parallel settings. |
| 6 | Qualify structured output, reasoning and media, then the translated Responses history. Compare native client results and received payloads. Exercise refusal, truncation and a failed terminal event. |
| 7 | Run each [pinned coding client](coding-clients.md) against its native route. Integrate scoped count or compaction only when required. Publish only the combinations supported by dated evidence. |

[Targeted experiments](experiments.md) resolved the endpoint question.
Keep exact counting and remote compaction in P1. Phase 5 must accept
the signed SDK replay shape. Phase 7 must preserve Messages beta pairs
and typed Responses namespaces with hosted search disabled. Repeat the
full journey against the integrated gateway. Supplier permission and pricing qualification can
proceed independently. Steps 3 and 5 share the eligibility contract but
do not depend on each other. Keep useful slices independently deployable.

Reuse the real gateway receiver and existing native journeys. Extend each
affected administration surface's journey for setup and readback. Test
shared malformed events, usage arithmetic and option checks once at their
owner. Include a pre-output throttle, an interrupted stream and a revoked
credential at their actual boundaries. Check every upstream attempt, exact
attribution and settlement, including cancellation. Missing prerequisites
fail explicitly. Keep generated contracts, focused checks and changed
Rustdoc under [repository policy](../../../../TESTING.md). No benchmarks.

## Approval boundary

The discovery read, credential identities and qualification matrix
are locked. Claude Code, Codex CLI and Antigravity CLI are required
in this packet. Gemini and Vertex provider coverage stays unchanged.
Before specification approval resolve any
new authentication or authority boundary and any client-required operation
outside existing contracts. A mandatory bare ID requires separate approval.
No broader routing, generic token API, prompt caching controls, hosted state,
new Python constructors, payment integration or provider expansion beyond
the matrix. The [older draft](../../../backlog/gateway-jev-deepseek-providers/spec.md)
contributes DeepSeek cases only. Jev already ships. Keep its SystemOne
and constrained Chat behavior intact. Retire the overlapping draft at
spec adoption. No change to native Prompt provider semantics.
