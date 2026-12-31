# Gateway access and provider coverage

Status: finalized

[P0 and P1 roadmap](roadmap.md) · Research checked 2026-12-30

## Initiative completion

The gateway access initiative owns all [P0](roadmap.md#p0-managed-access-and-compatibility)
and [P1](roadmap.md#p1-routing-and-broader-compatibility) outcomes. Priority
sets delivery order. Keep the initiative open until both groups have
integrated acceptance evidence. Customer sign-off is a separate milestone.
When a P0 client needs part of a P1 capability, deliver that part early
and reuse its evidence. The remaining P1 coverage stays required.

## Customer acceptance

**Required for contract signature.** BYOK remains the standard path. A
customer without provider credentials must be able to use **all providers**
through Wyrd with OpenRouter-style billing. Wyrd holds the supplier accounts.
The customer pays Wyrd for usage. No customer employee needs a supplier key.

For sign-off, cover every existing named gateway offering plus Grok, DeepSeek,
Mistral and Meta Muse. Agree a dated list of exact model IDs, operations and
regions across these providers. Include every contracted entry. A generic
compatible URL or a different model from the same family cannot establish
coverage. Record any required supply channel such as Bedrock explicitly.
No region has been selected. Document processing and storage locations for
each [managed route](../../active/managed-inference-billing/design/supplier-setup.md#route-locations-and-approval)
and obtain customer approval before launch.

**Acceptance.** Start with a workspace with no customer provider keys.
Fund it once, sign in as an authorized member and use each listed target
without further administrator setup. For every entry verify a live response,
served model, verified usage, rate and workspace debit. Reconcile shared
supplier totals across workspaces. A missing provider,
entitlement or model fails acceptance. No provider credential reaches the
customer. Repeat with a second workspace to verify independent permissions,
balances and visibility without provisioning additional supplier keys on
shared routes. Check that existing BYOK calls still work at zero Wyrd credit.

## OSS and operator ownership

**OSS owns the complete reusable gateway and billing workflow.** A self-hosted
operator can run the same offering by supplying its own terms, provider access
and compatible billing adapter. Wyrd SaaS is one operator of that workflow.
This is the target for the change. Prepaid inference is an extension of the
existing [pricing contracts](../../../architecture/wyrd-design.md#tenant-resource-policy-and-pricing)
and [hosted billing boundary](../../../architecture/wyrd-design.md#hosted-subscriptions).

| Owner | Responsibility |
|---|---|
| OSS | Typed contracts, validation, versioned tier and agreement pricing, fee calculation, checkout coordination, credits, holds, usage, reconciliation, financial stops, supplier credential management, shared capacity and tenant isolation. The server owns decisions. Administration APIs and UI expose them. OSS includes the billing adapter contract, simulator and integration examples. |
| SaaS or self-hosted operator | Plan names and values, negotiated terms and assignments, risk settings, supplier contracts, accounts and secrets. Connect the payment processor through the adapter for payment collection, tax, invoice documents and refunds. |

Keep one implementation of pricing, settlement, enforcement and recovery.
An operator can change fees by publishing pricing values without rebuilding
the server. A deployment with no billing authority keeps its existing
noncommercial behavior. Setting a price alone cannot activate checkout.

## Managed access and workspace credits

**Funded workspaces get automatic access to managed deployments.**
A workspace administrator accepts the terms and buys credits once. Wyrd
publishes managed targets to authorized principals using the existing
`<deployment>/<model>` convention. Existing names and explicit pins stay
intact. No tenant setup form for each supplier, no shared key in an SDK.

| Request | Who pays and what happens |
|---|---|
| Existing BYOK deployment | Use the workspace's credential. No managed inference debit. Keep ordinary policy and usage reporting. |
| No BYOK configured for the requested provider | Offer the Wyrd-managed target by default if eligible. Verify permission and funds before dispatch. Never reinterpret an unknown or misspelled deployment as consent to pay. |
| BYOK credential fails, is revoked or reaches a limit | Preserve the refusal. The initial release never switches payers. Any future change requires explicit workspace consent and must respect permissions, price limits and pins. |
| No usable credit, unknown price or unavailable managed grant | Refuse before spending. Give the caller a clear remediation. Leave unrelated BYOK deployments usable. |

[OpenRouter pricing](https://openrouter.ai/pricing) combines prepaid credits,
optional auto top-up, model rates and a purchase fee. Its [credit limits](https://openrouter.ai/docs/api_reference/limits)
account for concurrent in-flight spend. [BYOK fallback](https://openrouter.ai/docs/guides/overview/auth/byok)
can spend shared credits by default. Wyrd should require explicit consent to
switch payers because existing BYOK customers have no such expectation.

Use one prepaid balance per workspace across providers. Disclose the model
rate and [tier-specific fees](../../active/managed-inference-billing/design/notes.md#configurable-fees).
Pin purchase terms at checkout and model rates at admission. Keep supplier
cost, tenant governance and customer charges distinct. Extend the existing hosted billing and gateway usage owners.
Use the existing in-memory admission checks against the best available
workspace balance. Record holds separately from verified charges. Background
work reconciles usage without splitting credits between servers. Stop new
managed calls when usable funds run out. Disclose that already authorized
work may leave a negative balance. Deduct verified excess once from the next
credit purchase. Wyrd absorbs unverified costs. Also pause new managed
calls when accounting is stale or cumulative exposure reaches a workspace,
supplier or overall threshold. Delayed reporting and work already in flight
can push losses past a threshold. BYOK remains available under its own policy.

The [finalized change design](../../active/managed-inference-billing/design/notes.md)
owns settlement, [approved stop thresholds](../../active/managed-inference-billing/design/notes.md#when-to-pause-managed-calls) and provisioning.
The [approved SaaS offer](../../active/managed-inference-billing/design/notes.md#configurable-fees)
allows manual purchases on every tier and keeps BYOK free.

**Capacity.** Apply separate workspace limits for requests, tokens and
concurrent calls by funding source. Cap concurrent BYOK calls across
workspaces on each server. A BYOK burst can hit its own limit without using
managed quota or credits. Explicit shared policies still apply. Credits
carry no throughput guarantee. [Traffic limits and acceptance evidence](../../active/managed-inference-billing/design/notes.md#protecting-managed-calls-from-byok-traffic)
cover saturation within and across workspaces.

## Python client helpers

Proposed first experience, assuming the workspace exposes `openai-prod/gpt-4o`
as in the [setup example](../../../examples/gateway-setup/README.md).

```sh
uv add 'wyrd-ai[openai]'
export WYRD_SERVER_URL=https://wyrd.example.com
export WYRD_TENANT=acme
uv run wyrd auth login
```

```python
from wyrd import WyrdClient

wyrd = WyrdClient()
with wyrd.openai(max_retries=0) as client:
    answer = client.chat.completions.create(
        model="openai-prod/gpt-4o",
        messages=[{"role": "user", "content": "Say hello"}],
    )
    print(answer.choices[0].message.content)
```

Today the [official-client journeys](../../../sdks/wyrd-sdk-python/tests/integration/gateway/test_client_http_auth.py)
also supply a base URL, a placeholder key and an authenticated HTTP client.
Provider SDKs can resolve or require credentials before the HTTP hook runs.
A long-lived Wyrd API key in the provider key slot works for some callers, but
would force a signed-in developer to provision a second credential.

Move only that construction into the OSS Python package. Offer the same methods
on `WyrdClient` and `WyrdState`. Keep native return types, streaming, errors,
context managers and close semantics. Construct once and reuse across calls.

| Proposed extra | Sync | Async | Gateway wiring |
|---|---|---|---|
| `openai` | `.openai()` → `OpenAI` | `.async_openai()` → `AsyncOpenAI` | [OpenAI](https://github.com/openai/openai-python/blob/main/src/openai/_client.py) uses the resolved server URL plus `/v1` and the matching HTTP client. |
| `anthropic` | `.anthropic()` → `Anthropic` | `.async_anthropic()` → `AsyncAnthropic` | [Anthropic](https://github.com/anthropics/anthropic-sdk-python/blob/main/src/anthropic/_client.py) adds its own versioned route to the server URL. |
| `gemini` | `.gemini()` → `google.genai.Client` | `.gemini().aio` | Use the server URL and configure both [HTTP transports](https://github.com/googleapis/python-genai/blob/main/google/genai/types.py) on one [native client](https://github.com/googleapis/python-genai). |

- Each extra should install just that SDK plus the existing [gateway dependencies](../../../sdks/wyrd-sdk-python/pyproject.toml).
  Import lazily, name the missing extra on failure and keep the base install unchanged.
  Use public provider constructors and a nonsecret placeholder where required.
  Keep authored stubs precise. No network call at construction.
- Forward provider options such as timeout, retries and nonidentity headers,
  including compatible Gemini HTTP options. Reject conflicting credentials,
  destinations or replacement transports before sending. Bind authentication
  to the Wyrd origin, including redirects and native per-call URL overrides.
  Preserve the existing manual `http_auth` path for custom wiring.
- The [client](../../../sdks/wyrd-sdk-python/python/wyrd/client/__init__.pyi)
  resolves credentials in its existing order. On each request
  [HttpAuth](../../../sdks/wyrd-sdk-python/python/wyrd/client/_http_auth.py)
  strips vendor key headers and obtains the current Wyrd token. The
  [state binding](../../../sdks/wyrd-sdk-python/src/state/mod.rs) snapshots the
  Service, environment, active Agent or Service Run and trace before refresh.
  Reuse that binding and its underlying client without exposing another accessor.
- [GatewayInvocation](../../../crates/wyrd/wyrd-server-gateway/src/invocation.rs)
  authorizes the caller, resolves `openai-prod` and admits the attempt.
  [Provider dispatch](../../../crates/wyrd/wyrd-gateway/src/adapter/http.rs)
  sends `gpt-4o` with the deployment credential. The caller gets a native
  completion. With metadata capture enabled, the attributed call becomes
  visible in `bifrost.gateway.calls` asynchronously.

**Proof.** Test clean installs separately. Exercise all three real SDKs in
both modes through `WyrdTestServer` and repository PostgreSQL with controlled
provider receivers. Use an authorized [saved login](../../../sdks/wyrd-sdk-python/tests/integration/test_saved_user_auth.py)
without environment credentials, expire its access token and reuse the client.
Verify renewal, revocation refusal and no provider dispatch on denial. Check
concurrent states, streaming, trace precedence, exact Run attribution in Bifrost,
option forwarding and closure. Inspect both HTTP boundaries for misplaced
credentials. A conflicting identity or foreign destination must receive no
authenticated request. Reuse [auth unit coverage](../../../sdks/wyrd-sdk-python/tests/unit/client/test_http_auth.py)
for shared behavior. No server, wire, Rust SDK or TypeScript SDK change.

## Provider architecture

![Proposed Wyrd gateway showing provider modules, shared protocols, transport and settlement](provider-architecture/implementation-diagram.svg)

[Full-size diagram](provider-architecture/implementation-diagram.svg) · [Reading guide](provider-architecture/diagram-notes.md)

The [gateway architecture change](../../completed/2026/gateway-architecture.md)
applies this structure to the providers available today. The diagram also
shows the future providers in spec 2 and the commercial responsibilities
in spec 3. The first change adds no provider or paid access.

**Agreed direction.** Keep supplier-specific behavior isolated and share
protocol, transport, accounting and governance. The [source audit](gateway-audit.md)
identifies existing behavior to preserve. Use direct dispatch throughout
production routing and provider execution. Prove this path before expanding
compatibility.

**Existing path.** An OpenAI Chat request to an Anthropic deployment enters
[GatewayInvocation](../../../crates/wyrd/wyrd-server-gateway/src/invocation.rs).
[CallPlan](../../../crates/wyrd/wyrd-gateway/src/routing.rs) filters targets
by operation, model and representability. Only authorized and admitted
attempts reach the engine. The Anthropic adapter maps a supported tool
declaration to Messages and converts its result back to Chat. Today the
same request with streaming enabled fails the shared translator check.
That is where the first extension must preserve the call ID, partial
arguments and terminal usage across the two protocols.

### Ownership and interfaces

Keep the existing crate boundaries. Decompose their internals by responsibility
first. Extract a crate only when a real dependency boundary or independent
consumer requires it. A crate per supplier would repeat the same OpenAI wire
implementation and force unrelated changes across the workspace.

| Owner | Responsibility |
|---|---|
| [wyrd-spec](../../../crates/wyrd-spec/src/gateway/deployment.rs) | Preserve pure wire types, provider identity, operation support and deployment restrictions. Extend the existing capability contract for model options and combinations. Keep IO, prices and operator credentials out of capability declarations. |
| [skald-spec](../../../crates/skald/skald-spec/src/wire/mod.rs) and [skald-providers](../../../crates/skald/skald-providers/src/lib.rs) | Own provider wire types, authentication mechanics, concrete clients, transport, endpoint policy and SSE decoding. Keep Wyrd grants, tenant state and billing out of Skald. |
| [wyrd-gateway](../../../crates/wyrd/wyrd-gateway/src/lib.rs) | Bind a built-in identity to its approved destination, protocol, auth requirements, catalog identity and provider-specific restrictions. Own translation, routing, retry safety, normalized usage and rate selection. |
| [wyrd-server-gateway](../../../crates/wyrd/wyrd-server-gateway/src/owner.rs) | Compose shared resources, prepare snapshots, authorize principals, enforce policy, reserve and settle, and publish eligible targets. Reuse the [billing owners](../../active/managed-inference-billing/design/notes.md#what-already-exists) for commercial operations. |

The first gateway change establishes the
[provider and protocol source layout](../../completed/2026/gateway-architecture.md#gateway-source-layout)
inside `wyrd-gateway/src/`. Keep provider bindings and variations in
`providers/`, reusable wire conversions in `protocols/` and common dispatch
and relay mechanics in `adapter/`. Verify these boundaries on today's
providers before expansion. The oversized file splits are a separate
maintainability requirement.

**Provider versus protocol.** Use [one pattern for every provider](../../completed/2026/gateway-architecture.md#how-to-add-a-provider).
Give each built-in its own typed definition. For each operation reuse a
matching protocol, isolate a variation or implement a new protocol through
the same adapter interface. Keep provider-specific rules local. The pricing
engine evaluates schedules for all providers. Keep custom endpoints
separate from built-in credentials and prices.

**Static dispatch inside the provider path.** Compile provider implementations
into the binary. Adding a built-in requires recompilation. A deployment
selects a compiled implementation at runtime. No dynamic dispatch in gateway
provider selection, routing or execution, including test dispatch.
Prepare the provider identity
and its operation-to-protocol mapping with the deployment. Use exhaustive enums and concrete
methods for the closed set of protocols. Use borrowed request views for
validation and native forwarding. Translate only when the dialect changes.
Keep provider-specific event conversion beside request and response conversion.
Share the [bounded relay](../../../crates/wyrd/wyrd-gateway/src/adapter/stream.rs),
deadlines, cancellation, error scrubbing and settlement. A different wire
format for an existing operation uses the same lifecycle and governance.

Keep the [adapter entry points](../../../crates/wyrd/wyrd-gateway/src/adapter/mod.rs)
shared. Delegate wire validation, conversion, errors and usage to the
selected protocol. Keep `check` and `prepare` consistent. Follow the
[gateway source layout](../../completed/2026/gateway-architecture.md#gateway-source-layout)
and [maintainer checklist](../../completed/2026/gateway-architecture.md#maintainer-checklist)
for every supplier. Shared execution, transport, governance and accounting
must remain reusable without supplier branches.

### Direct provider dispatch

Use one attempt loop and one concrete HTTP dispatcher in production.
Keep the dispatch trait out of production and test fixtures.
The [architecture change](../../completed/2026/gateway-architecture.md#decisions-and-lasting-constraints)
owns the cutover and the proof for cross-crate tests. Runtime deployment
selection continues to use typed values. The [source audit](gateway-audit.md#dispatch-cost-per-attempt)
documents the former indirect calls and boxed future.

### Transport and capability checks

The [HTTP dispatcher](../../../crates/wyrd/wyrd-gateway/src/adapter/http.rs)
shares transport but assembles authenticated client values per attempt.
Move reusable client configuration and endpoint parsing out of each attempt.
Keep the resolved credential scoped to its authorized attempt. Never cache a
tenant's secret in a shared client. The [issued-token Vertex path](../../../crates/skald/skald-providers/src/auth/google_oauth.rs)
already avoids a second HTTP client.

**One effective capability decision.** Use one typed contract for discovery,
validation, translation eligibility and routing. Preserve current support
in the architecture change. During provider expansion extend `ProviderAdapter::serves`,
`ProviderDeployment::serves` and the [request checks](../../../crates/wyrd/wyrd-gateway/src/adapter/mod.rs).
Intersect protocol support, verified model features, deployment restrictions
and the caller's grants. Represent combinations such as streamed tools
explicitly. Two independent flags for streaming and tools cannot establish
that they work together. Discovery and candidate filtering use the same
facts. Validate the actual body and current permissions again before dispatch.
Keep price availability and funds as separate admission checks. No second
capability table in the UI, SDK or router.

### Safe decomposition

Complete [spec 1's behavior-preserving refactor](../../completed/2026/gateway-architecture.md)
before expanding provider behavior or managed access. Keep the existing
[translated stream refusal](#first-compatibility-journey) until spec 2 can
prove the entire tool exchange. Preserve the existing authorization,
[quota](../../../architecture/wyrd-design.md#gateway-quota-enforcement)
and recording boundaries throughout.

## Provider coverage

The [deployment contract](../../../crates/wyrd-spec/src/gateway/deployment.rs)
already supports OpenAI, Anthropic, Gemini, Vertex, Jev and
`openai_compatible`. It can narrow a deployment by model, operation and
access. The compatible adapter otherwise allows a broad operation set.
An upstream accepting one OpenAI request says little about its other routes.

**Ship Grok, DeepSeek, Mistral and Meta Muse as built-in providers.**
OSS supplies each provider's identity, official endpoint, authentication
method, supported operations and pricing lookup. Reuse the existing
OpenAI-compatible transport, streaming and usage handling for all four.
Wyrd resolves the approved models and rates automatically. No one has to
author a deployment document, enter a base URL or import a price list to
add these providers. A funded workspace can discover and call the approved
models immediately. BYOK users supply their own credentials when desired.

Keep provider identity separate from the wire protocol. Bind the credential
and catalog lookup to the actual supplier and approved destination. Preserve
existing custom `openai_compatible` endpoints and BYOK pins. Naming a custom
deployment `deepseek` cannot grant it a built-in credential, change its payer
or give it DeepSeek's catalog prices. If names collide, preserve the existing
address and expose a distinct managed address through discovery.

**Automatic reference pricing.** The [Pydantic feed Wyrd consumes](https://raw.githubusercontent.com/pydantic/genai-prices/main/prices/new_data/v2/data_slim.json)
includes direct prices for all four providers. The [current resolver](../../../crates/wyrd/wyrd-gateway/src/pricing.rs)
returns no catalog match for generic compatible deployments. Use the
following supplier identities with the [existing background catalog](../../../architecture/wyrd-design.md#gateway-pricing-and-status).

| Built-in provider | Pydantic provider ID | Example priced model checked 2026-12-30 |
|---|---|---|
| Grok | `x-ai` | `grok-4.7` |
| DeepSeek | `deepseek` | `deepseek-flash` |
| Mistral | `mistral` | `mistral-large-2512` |
| Meta Muse | `meta` | `muse-spark-1.3` |

**Require complete pricing for every offered operation.** A catalog match
alone establishes neither entitlement nor an accurate bill. For example,
the feed contains DeepSeek's time windows but omits weekend and holiday
exceptions. The [managed pricing design](../../active/managed-inference-billing/design/notes.md#scheduled-model-prices)
covers schedule validation, publishing and admission. Preserve tenant
pricing for governance and the operator's published rates for billing.

**First compatibility check.** In a fresh funded workspace, a caller selects
the built-in DeepSeek model and sends `deepseek/deepseek-flash` to
Wyrd's `/v1/chat/completions`. After authorization and admission the
[shared adapter](../../../crates/wyrd/wyrd-gateway/src/adapter/http.rs)
uses Wyrd's DeepSeek credential and sends `deepseek-flash` upstream.
The caller receives the response through Wyrd. The existing
[pass-through test](../../../crates/wyrd/wyrd-gateway/src/adapter/tests.rs)
checks model rewriting, credentials and usage against a controlled upstream.
Verify the [live route](https://api-docs.deepseek.com/api/create-chat-completion/)
and reconcile the charge before offering managed access. Run the same checks
for each new deployment. The examples below guide qualification without
limiting the customer catalog or hardcoding model names in OSS.

| Required coverage | First qualification and supplier checks |
|---|---|
| OpenAI, Anthropic | Prove actual managed Chat or Responses and native Messages. Confirm downstream rights under [OpenAI terms](https://openai.com/policies/services-agreement/) and obtain express approval for resale under [Anthropic D.4](https://www.anthropic.com/legal/commercial-terms). |
| Gemini and Vertex | Qualify native generation and streaming independently. Review [Google API restrictions](https://developers.google.com/terms), [Gemini terms](https://ai.google.dev/gemini-api/terms) and [Cloud resale restrictions](https://cloud.google.com/terms) for the selected channel. |
| Jev | Verify the [System One](https://docs.typesafe.ai/models) question contract, supplier authorization and billing units. Use the existing adapter. |
| Grok | Start with [Grok Responses](https://docs.grok.com/developers/quickstart) at `https://api.grok.com/v1`, for example `grok-prod/grok-4.7`. [Chat Completions is deprecated](https://docs.grok.com/developers/model-capabilities/text/best-practices). Verify text, streaming, usage and `store=false` on the wire because [storage defaults on](https://docs.grok.com/developers/rest-api-reference/inference/responses). That flag alone does not establish zero data retention. Defer stored continuations and billed server tools. |
| Meta Muse | Start with [Muse Spark Chat Completions](https://dev.meta.ai/docs/cookbook/quickstart-chat-completions) at `https://api.meta.ai/v1`, for example `meta-prod/muse-spark-1.3`. Verify streaming and rejection of unsupported parameters such as `stop`. Qualify [Responses](https://dev.meta.ai/docs/protocols/responses) separately. [Meta §10.1](https://dev.meta.ai/legal/terms-of-service) requires express written permission for third-party gateway access. Confirm the exact self-hosted or hosted use first. BYOK alone does not establish permission. |
| DeepSeek | Verify [Chat](https://api-docs.deepseek.com/api/create-chat-completion/) and [Responses](https://api-docs.deepseek.com/guides/responses_api/) including terminal events and cached usage. [Platform terms](https://cdn.deepseek.com/policies/en-US/deepseek-open-platform-terms-of-service.html) allow downstream integration and require key confidentiality. Confirm the proposed distribution model. |
| Mistral | Verify [Chat](https://docs.mistral.ai/inference/conversations/chat-completion), streaming, tools and usage. [Commercial terms §2](https://legal.mistral.ai/documents/Commercial%20Terms%20of%20Service.pdf) restrict key transfers and third-party access. Confirm applicable authorization. |

[Bedrock](https://docs.aws.amazon.com/bedrock/latest/userguide/inference-chat-completions.html)
and [Google Cloud's Muse offering](https://docs.cloud.google.com/gemini/platform/models/partner-models/meta)
are additional supply channels to evaluate. Verify exact models, endpoints,
downstream rights and data handling for each. Cloud availability alone does
not establish distribution rights.

First prove the public SDK → real gateway → controlled upstream flow, including
exact path, auth, model, completed stream, cancellation, usage, price, rate
limit, missing usage and bounded errors. Refuse unauthorized or unsupported
operations before dispatch. Preserve explicit upstream errors for unsupported
parameters the gateway cannot validate. Never silently drop a requested feature.
A local fixture proves Wyrd behavior only. Require dated provider evidence for
the exact model and operation before advertising live compatibility. No live
calls, capacity measurements or provider agreements are asserted here.

## What to match

**Compatibility assessment, 2026-12-30.** Measure compatibility by the
workflow a client can finish. A useful claim names the client and version,
request format, model, operation, supported options and whether the call
streams. Compare documented peer behavior with Wyrd's source and existing
journeys. Live interoperability remains to be proven.

**Shipped foundation.** [Gateway ingress](../../../crates/wyrd/wyrd-server-gateway/src/ingress.rs)
includes OpenAI Chat, Responses, embeddings, images, audio, batch files and
batches, Anthropic Messages, Gemini GenerateContent and Decisions, and Jev
SystemOne. [Stock clients](../../completed/2026/gateway-api-key-auth.md) can
authenticate with a Wyrd key. Keep existing permissions, [limits, budgets
and usage accounting](../../../architecture/wyrd-design.md#gateway-quota-enforcement),
[telemetry](../../../crates/wyrd/wyrd-server-gateway/src/telemetry.rs) and
per-attempt evidence. Managed access, scheduled prices and the four new
built-ins above are approved designs awaiting implementation.

| Client workflow | What works and where it breaks | Recommended scope |
|---|---|---|
| Find a model before sending data | [Wyrd's model list](../../../crates/wyrd/wyrd-server-gateway/src/routes.rs) filters addresses by permission. It cannot tell an agent whether tools stream, a schema is supported or the prompt fits. [OpenRouter](https://openrouter.ai/docs/guides/overview/models) publishes searchable parameters. | Project verified capabilities from the same deployment and model rules used for dispatch. Include protocol, modalities, context and output limits, streaming combinations, cache controls, price and payer. Preserve native list formats. Keep unknown combinations explicit. No live probes. |
| Switch SDK or upstream | [Wyrd translates](../../../crates/wyrd/wyrd-gateway/src/adapter/mod.rs) selected OpenAI Chat calls to Anthropic or Google. Responses is confined to OpenAI protocol targets. Native Messages and GenerateContent have limited destinations. [Bifrost](https://docs.getbifrost.ai/features/compat-plugin) offers additional conversions. | Verify tool results, strict structured output, reasoning options, multimodal inputs, finish reasons, errors and usage on each supported path. Expand stateless Responses translation where semantics match. Reject unrepresentable requests before dispatch. |
| Move an existing application | [Wyrd addresses](../../../crates/wyrd-spec/src/gateway/mod.rs) require `<deployment>/<model>`. Clients that hardcode bare model IDs or require auxiliary endpoints can fail even with a valid key. [Bifrost documents coding clients](https://docs.getbifrost.ai/cli-agents/overview) such as Claude Code and Codex CLI. | Prove stock SDK and CLI workflows with documented endpoint, credential and model settings. Check discovery, token counting, compaction, cancellation and provider-specific headers as each client needs them. Keep explicit Wyrd addresses. Any new addressing contract requires separate approval. |
| Stay available when a target is busy | [Planning](../../../crates/wyrd/wyrd-gateway/src/routing.rs) already supports ordered fallbacks. [Execution](../../../crates/wyrd/wyrd-gateway/src/engine.rs) handles cooldowns, deadlines and safe retries. [LiteLLM](https://docs.litellm.ai/docs/router/learn/concepts) balances deployments within model groups. [OpenRouter](https://openrouter.ai/docs/guides/routing/provider-selection) filters by parameters and data policy and ranks by price and performance. | Start with opt-in balancing across equivalent deployments of the same model. Filter by permission, payer, features, location, retention, capacity and price first. Preserve explicit pins, fallback precedence and retry limits. Show the selected route, fallback reason and cost without revealing unauthorized alternatives. |

### P0 provider capabilities

A caller should be able to select a target that can finish the entire turn.
Keep the existing model list and qualified addresses. Recommend a separate
Wyrd projection of the same authorized snapshot for richer discovery.
Decide its wire shape in the capability spec. For each visible target show
the model revision where known, request dialect, operation, input types,
limits, supported option combinations, payer and applicable rates. An open
allowlist does not enumerate models. Never infer support from a protocol
name, an absent restriction or another model in the same family.

Use [one effective capability decision](#transport-and-capability-checks)
for discovery, validation and every fallback candidate. Preserve valid
native passthrough. Advertise only verified combinations and reject a
translation that cannot preserve the requested behavior. A caller who saw
support before a grant or capability changed must receive a clear refusal
if no eligible route remains. Prove this with a revoked grant, an unsupported
option combination and an otherwise healthy fallback lacking that option.
Observe zero traffic to excluded targets.

### First compatibility journey

**Agreed first journey.** An application uses the stock OpenAI client to call
an authorized Anthropic deployment with a function tool, an output limit
and `stream=true`. Today the [Anthropic](../../../crates/wyrd/wyrd-gateway/src/protocols/anthropic/mod.rs)
and [Google](../../../crates/wyrd/wyrd-gateway/src/protocols/google/mod.rs)
Chat translators reject tools while streaming. Ordinary streaming and
non-streamed tools tested separately cannot establish this capability.

Extend the [existing SDK journey](../../../sdks/wyrd-sdk-python/tests/integration/gateway/test_gateway_openai_client.py).
Discover a permitted target, stream a tool name and fragmented arguments,
preserve the tool call ID, return the application’s tool result and finish
the next turn. Verify the upstream payloads, native SDK events, final usage
and a single settlement per billable call. Tool execution stays in the
application. Repeat against Gemini and Vertex before advertising support.

Force a refusal before dispatch, a provider throttle and an interrupted
stream after the first tool fragment. Observe every upstream attempt.
Prove no silent feature removal, cross-payer retry, replay of visible output
or duplicate debit. Publish support only for combinations that pass.
Keep existing native [Anthropic and Gemini journeys](../../../sdks/wyrd-sdk-python/tests/integration/gateway/test_gateway_native_clients.py)
working independently.

### P0 tool calling and client compatibility

- **Tool calls.** Build on existing buffered translation. Qualify tool choice,
  multiple calls, parallel calls and streamed argument fragments separately.
  Interleave two calls and verify each index, ID, name, arguments and result
  stay associated through the next turn. Reject unsupported combinations
  before sending data. A truncated argument must never appear complete.
- **Structured output and reasoning.** Distinguish JSON mode, schema-constrained
  output and strict function arguments. Preserve the requested constraints
  or refuse the translation. Prove valid output, unsupported schema keywords,
  refusal and truncation with a stock client. Map reasoning controls only
  where equivalent. Keep reported reasoning usage independent of those controls.
- **Stateless Responses.** Extend beyond OpenAI protocol targets one verified
  dialect at a time. Replay a client-supplied history with a tool result.
  Check ordered output items, streamed deltas, completion or error, and usage.
  Keep native stateful routes pinned. Refuse stored continuations and
  provider-hosted tools on routes without the required isolation or semantics.
- **Coding clients.** Qualify specific releases of Claude Code, Codex CLI and
  Antigravity CLI against the [pinned settings](../../active/gateway-provider-expansion/design/qualification.md#client-acceptance). Require a real inference turn,
  local tool execution, follow-up and cancellation. Record the model and
  auxiliary calls each client actually makes. Promote any required count
  or compaction operation from P1 for that journey. If a client requires bare
  IDs, obtain a separate addressing decision before claiming support.

### Broader gateway coverage

**P1 intelligent load balancing.** Extend the existing plan and attempt
loop. Keep ordered fallback as the default. Recommend opt-in distribution
within an explicitly configured set of equivalent deployments of the same
model revision. Preserve qualified addresses, explicit pins and existing
fallback precedence. Never infer equivalence from similar model names.

1. Apply grants, funding source, feature combinations, data location,
   retention rules and price constraints before ranking. Respect existing
   cooldowns, admission limits, deadlines and replay rules on every attempt.
2. Start with the lowest fraction of occupied capacity among healthy
   candidates with known limits. Break ties by configured order. Offer
   cost or latency preferences only with comparable rate dimensions or
   recent measurements for the same operation. Use the capacity policy
   when comparisons are incomplete. Retain configured order if capacity
   data is unavailable. Read local observations without probes
   or a new coordination wait. This distributes local load without promising
   a globally optimal route across replicas.
3. With controlled saturation, stale measurements, a throttle and recovery,
   verify the selected target, reason, price and attempts. A cheaper route
   with the wrong payer or region must receive no traffic. Keep [production
   admission priority](../../backlog/gateway-deployment-access-priority/spec.md)
   separate from choosing between eligible deployments.

**P1 context management.** Preserve the gateway’s existing admission bounds.
For exact counts use the target’s verified tokenizer or native operation
with the actual messages, tools and media. Compare against
the supplier on the same input. Refuse unsupported exact counts. Never bill
from an estimate. Expose compaction only on explicit request for a supported
target. Reuse the existing OpenAI client operation where applicable. Prove
the client can continue with the returned items, preserve tool references
and reject incompatible reuse of opaque state. Never silently truncate or
summarize a request to make it fit.

**P1 prompt controls, P0 charge accuracy.** Follow the [prompt caching
draft](../../backlog/gateway-prompt-caching/spec.md) for automatic prefixes,
inline breakpoints, cache keys and retention. Preserve native controls and
translate only equivalent options. Require verified workspace isolation on
managed routes. Default to the shortest approved retention and reject any
requested extension outside the route policy. Exclude a managed route if
its automatic caching violates that policy. A hit still goes through
authorization, limits and accounting.
From the first paid call, distinguish ordinary input, cache reads, cache
writes, output and any applicable storage charges. If reads are included
in total input, charge that subset once. Test a miss, write, hit, absent
counters and malformed usage in both buffered and streamed replies. Apply
the [managed settlement rules](../../active/managed-inference-billing/design/notes.md#credit-enforcement-and-recovery)
to unverifiable amounts. Never invent savings or reuse a prior answer.

**P1 providers and operations.** [LiteLLM](https://docs.litellm.ai/docs/providers/)
and [Bifrost](https://docs.getbifrost.ai/providers/supported-providers/overview)
include Azure OpenAI and Amazon Bedrock. Qualify identity, regional endpoint,
deployment or model addressing, quotas, usage and pricing for each. Verify
local OpenAI-compatible servers through the existing adapter before adding
a new integration. For [reranking and moderation](https://docs.litellm.ai/docs/supported_endpoints),
prove original document indices and relevance scores, or per-input decisions
and categories, plus permission, limits and usage for each operation.

**P1 inline controls.** [Kong AI Gateway](https://developer.konghq.com/ai-gateway/)
covers prompt and response guards and sensitive-data redaction. Keep an
explicit moderation call separate from mandatory enforcement. A blocked
prompt must never reach the supplier. A required output check must finish
before protected content reaches the caller. Recommend refusing streaming
up front if that guarantee cannot be met. Test split sensitive values,
policy failure and captured evidence for leaks. Any new blocking dependency
requires an explicit architecture decision.

**Deferred.** Realtime, video, additional provider-held state, [semantic
routing](https://developer.konghq.com/plugins/ai-proxy-advanced/) and
response reuse need separate workloads and acceptance criteria. Existing
native operations keep their current behavior. Shared managed state requires
proven ownership, isolation, lifecycle and charging.

## Upstream credential ownership

**Shared capacity is the default for approved stateless calls.** Wyrd
operates a small set of restricted credentials or workload identities per
supplier and environment. Each workspace receives permission to use selected
deployments. Signing up, adding members and purchasing credits require no
supplier account, project or key creation. Keep administration credentials
outside inference and all supplier secrets outside tenant control.

| Supply choice | When to use it |
|---|---|
| Shared Wyrd capacity | When authorized by the supplier and requests cannot access another workspace's state. Enforce independent grants and spending controls. Throttling or suspension can affect every workspace sharing the supplier. |
| Dedicated upstream scope | When required by supplier terms, a customer contract or access to provider-side state such as stored responses, files or batches. Verify isolation. Separate keys in one account may still see the same objects. Refuse unsupported operations. |
| Authorized distribution partner | Faster breadth. Additional cost and data processor. Require itemized usage and explicit distribution rights. [OpenRouter §7](https://openrouter.ai/terms) restricts resale and competing services. Its [enterprise terms](https://openrouter.ai/terms-of-service-enterprise) also restrict resale. A standard account cannot be assumed to cover Wyrd. |

[OpenRouter's management API](https://openrouter.ai/docs/guides/overview/auth/management-api-keys)
can issue customer-facing keys. Its public documentation does not establish
how many credentials it holds upstream. [OpenAI projects](https://help.openai.com/en/articles/9186755-managing-projects-in-the-api-platform),
[Anthropic workspaces](https://platform.claude.com/docs/en/manage-claude/workspaces)
and [Grok key permissions](https://docs.grok.com/developers/management-api-guide)
offer different controls. Check [Grok's bundled service terms](https://x.ai/legal/terms-of-service-enterprise)
and each supplier's regional, retention, abuse and billing obligations before activation.

## Operating managed inference

[Managed inference and billing](../../active/managed-inference-billing/design/notes.md)
is the first change with a finalized design. It distinguishes one-time supplier onboarding
from automatic access for each workspace. Provider automation varies. Preserve
one authorization path and keep management credentials outside inference.
Advance the full catalog only after verifying the first integrated purchase,
call and charge. Existing deployments keep their addresses and funding source.
