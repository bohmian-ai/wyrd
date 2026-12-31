# Gateway compatibility audit

Original baseline at `8a2f3264cd` on 2026-12-30. [Design](design.md#provider-architecture) · [Roadmap](roadmap.md)

This is a source and test inspection. A checked-in journey identifies the
behavior it exercises. It does not establish current live supplier support.
“Absent” refers to the public Wyrd inference gateway at this revision.

## Architecture progress

Source comparison against `origin/main` at `f8cbd72295`. The sections below
retain the pre-change baseline.

| State | Evidence and remaining work |
|---|---|
| Integrated · TASK-001 | `e38584a731` replaced the dispatcher trait and dynamic fallback predicate. Preserve concrete HTTP dispatch and typed test actions in one loop. |
| Integrated · TASK-002 | `158b8f4f5a` moved provider event conversion out of the relay. Gemini and Vertex share GenerateContent. Provider selection and wire conversion still share the adapter tree. |
| Integrated · TASK-003 | `f8cbd72295` shares [prepared deployments](../../../crates/wyrd/wyrd-gateway/src/snapshot.rs) with parsed compatible endpoints and header names. Preserve per-attempt credential resolution and screening. See the [review record](../../active/gateway-architecture/review.md). |
| Remaining | `HttpProviderDispatch::client` still selects supplier endpoints and auth. `Wire::of` and `check` still select provider behavior inside the adapter. Separate these from protocol conversion and common dispatch, and finish all four oversized file splits. |

Verify each remaining move against the
[ownership map](../../active/gateway-architecture/design/notes.md#move-responsibilities-to-their-owners)
and correlate each call with its route, credential and applied price.
The [structural checks](../../active/gateway-architecture/design/notes.md#how-to-verify-the-separation)
also require inspecting where a provider variation would be implemented.

## What to retain and what to add

| Area | Evidence in this revision | Remaining work |
|---|---|---|
| Provider access | [Deployments](../../../crates/wyrd-spec/src/gateway/deployment.rs) cover OpenAI, Anthropic, Gemini, Vertex, Jev and custom OpenAI-compatible endpoints. [A server test](../../../crates/wyrd/wyrd-server-gateway/src/pg_invocation_tests.rs) adds a compatible provider at runtime. | Add the four built-in identities, automatic managed access and qualified model lists. Generic pass-through proves neither automatic availability nor direct pricing. Azure OpenAI and Bedrock lack dedicated gateway support. |
| Discovery and capabilities | [ProviderAdapter::serves and ProviderDeployment::serves](../../../crates/wyrd-spec/src/gateway/deployment.rs) already define operations and deployment restrictions. [GatewayInvocation::models](../../../crates/wyrd/wyrd-server-gateway/src/invocation.rs) authorizes explicitly listed models. [GET /v1/models](../../../crates/wyrd/wyrd-server-gateway/src/routes.rs) returns their addresses. | Extend the same contract with verified model, dialect and option combinations. An omitted model allowlist permits calls without enumerating available models. Discovery still needs limits, payer and applicable price. |
| Chat, tools and schemas | [Anthropic](../../../crates/wyrd/wyrd-gateway/src/protocols/anthropic/mod.rs) and [Google](../../../crates/wyrd/wyrd-gateway/src/protocols/google/mod.rs) translate non-streaming function calls, results and selected JSON schemas. Google also translates JSON object mode. [Adapter tests](../../../crates/wyrd/wyrd-gateway/src/adapter/tests.rs) check both directions and ordinary translated streams. | The shared `streamable` check rejects tools on translated streams. Both translators reject strict function tools and `reasoning_effort`. Reporting reasoning tokens does not enable reasoning controls. Verify each added combination separately. |
| Native streams and Responses | [The relay](../../../crates/wyrd/wyrd-gateway/src/adapter/stream.rs) handles native events, terminal conditions, pressure, cancellation and usage. [Operations journeys](../../../crates/wyrd/wyrd-testing/tests/gateway/operations.rs) exercise Responses, audio, batches and Gemini Decisions. OpenAI protocol targets can receive Responses with tools. | Responses translation to other dialects is absent. Native pass-through of a tool definition does not prove a complete streamed tool exchange. Preserve provider-held state pins and batch replay safeguards. |
| Client workflows | Stock [OpenAI](../../../sdks/wyrd-sdk-python/tests/integration/gateway/test_gateway_openai_client.py), [Anthropic and Gemini](../../../sdks/wyrd-sdk-python/tests/integration/gateway/test_gateway_native_clients.py) clients have journeys. [Wyrd login authentication](../../../sdks/wyrd-sdk-python/tests/integration/gateway/test_client_http_auth.py) and static Wyrd keys already work. | Add the proposed Python constructors. End-to-end inference through coding CLIs remains unverified. MCP connectivity tests a different workflow. |
| Token counting and compaction | [Skald](../../../crates/skald/skald-providers/src/trait_.rs) has a conservative input estimate and [OpenAI compaction](../../../crates/skald/skald-providers/src/clients/openai.rs). The gateway already bounds usage for admission. | [Public ingress](../../../crates/wyrd/wyrd-server-gateway/src/ingress.rs) lacks native token-count and Responses compaction routes. A local estimate cannot stand in for an exact supplier count. Add only the client operations needed. |
| Prompt caching | Native same-dialect requests preserve provider fields. The [adapter](../../../crates/wyrd/wyrd-gateway/src/adapter/mod.rs) extracts cache reads and writes where reported. [Pricing](../../../crates/wyrd/wyrd-gateway/src/pricing.rs) handles subset rates. [Skald's local cache](../../../crates/skald/skald-cache/src/lib.rs) is separate. | The translators reject `prompt_cache_key`. Verify [provider controls, retention, isolation and charges](../../backlog/gateway-prompt-caching/spec.md). Semantic response reuse is absent. |
| Routing and capacity | [CallPlan](../../../crates/wyrd/wyrd-gateway/src/routing.rs) orders overrides and fallbacks, filters candidates and supports pins. [GatewayEngine](../../../crates/wyrd/wyrd-gateway/src/engine.rs) bounds retries and moves cooling targets last. [Resilience journeys](../../../crates/wyrd/wyrd-testing/tests/gateway/resilience.rs) cover pressure and tenant isolation. | Add funding-source limits and optional balancing of equivalent targets. Existing fallback does not distribute healthy traffic by capacity, price or latency. Preserve retry safety and deployment affinity. |
| Billing and governance | [Usage journeys](../../../crates/wyrd/wyrd-testing/tests/gateway/usage.rs), [pricing](../../../crates/wyrd/wyrd-gateway/src/pricing.rs) and [ledger](../../../crates/wyrd/wyrd-server-gateway/src/ledger.rs) cover usage, price versions, limits, budget reservations and settlement. [Managed secrets](../../../crates/wyrd/wyrd-gateway/src/managed.rs) protect tenant-supplied keys. | Extend these owners for supplier grants, credit purchases, verified debits, financial stops and [scheduled rates](../../active/managed-inference-billing/design/notes.md#scheduled-model-prices). Existing subscription and budget values are separate from prepaid funds. |
| Additional operations and policy | [Ingress](../../../crates/wyrd/wyrd-server-gateway/src/ingress.rs) already includes embeddings, image operations, speech, transcription, translation and batch files. Authorization, credential scrubbing, [capture](../../../crates/wyrd/wyrd-server-gateway/src/capture.rs) and telemetry already exist. | No public reranking, moderation, realtime or video routes found. General inline prompt and response guards, PII redaction and semantic routing are separate capabilities. |

## Dispatch cost per attempt

This describes the inspected revision. The [approved design](design.md#direct-provider-dispatch)
replaces its production dispatch boundary. [CallPlan](../../../crates/wyrd/wyrd-gateway/src/routing.rs)
also accepts a borrowed `dyn Fn` while matching fallback scopes. This is
separate from the async dispatcher and does not itself require a heap allocation.

The [production constructor](../../../crates/wyrd/wyrd-server-gateway/src/owner.rs)
always supplies `HttpProviderDispatch`. The other implementations exercise
controlled conditions. [Engine tests](../../../crates/wyrd/wyrd-gateway/src/engine.rs)
record attempts. [Server fixtures](../../../crates/wyrd/wyrd-server-gateway/src/pg_gateway_support.rs)
script replies, hold calls open and observe which credential reached dispatch.
[LaneProbe](../../../crates/wyrd/wyrd-server-gateway/src/pg_invocation_tests.rs)
checks CPU admission. [Platform](../../../crates/wyrd/wyrd-server-platform/src/pg_gateway_tests.rs)
and [verification](../../../crates/wyrd/wyrd-server-verification/src/pg_gateway_tests.rs)
tests also inject dispatchers across crate boundaries.

The engine stores the shared dispatcher once. Each attempt that reaches
`GatewayEngine::attempt` and resolves its credential calls through
`dyn ProviderDispatch`. The [async-trait macro](https://docs.rs/async-trait/0.1.92/async_trait/#explanation)
returns a boxed future with indirect polling. Changing only the field type
leaves that box in place. A second dispatched fallback repeats this cost.
The [stream relay](../../../crates/wyrd/wyrd-gateway/src/adapter/stream.rs)
handles subsequent frames independently.

Inlining the concrete future can increase the memory held by each concurrent
request. The [OpenAI route](../../../crates/wyrd/wyrd-server-gateway/src/routes.rs)
already boxes its outer invocation to bound handler size. This inspection
establishes the call path. It gives no throughput or memory measurements.

## Files to decompose

Physical lines including tests, measured at the revision above. These are
the four oversized Rust files in the two gateway crates. Split them inside
their existing crates and test targets. Keep fixtures private to the
smallest group of tests using them.

| Owner | Lines | Proposed split |
|---|---:|---|
| [Server invocation tests](../../../crates/wyrd/wyrd-server-gateway/src/pg_invocation_tests.rs) | 7,641 | Use the existing `pg_invocation_tests/` directory for admission and accounting, routing, batches, capture, resource pressure and lifecycle journeys. |
| [Adapter tests](../../../crates/wyrd/wyrd-gateway/src/adapter/tests.rs) | 4,967 | Separate native and translated calls, stream behavior, usage and capture, media, batches and specialized protocols. Keep cross-adapter agreement tests shared. |
| [Server routes](../../../crates/wyrd/wyrd-server-gateway/src/routes.rs) | 3,764 | Separate administration, inference and models, media, batch files and usage bounds. Move the bound tests with their owner. Preserve route registration, OpenAPI and error shapes. |
| [Administration tests](../../../crates/wyrd/wyrd-server-gateway/src/pg_administration_tests.rs) | 2,583 | Separate credential lifecycle, deployment and policy writes, and bounded reads. Retain the Postgres test selection and query-count checks. |

The [workspace check](../../../scripts/checks/workspace-governance.py)
measures each new or changed Rust file against the merge base. New files,
including renamed paths, must fit within 2,500 lines. Files already over
the ceiling cannot grow. Shrink each affected owner below the ceiling as
part of its decomposition. No broad reshuffle of unrelated Skald files.
