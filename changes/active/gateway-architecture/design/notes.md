# Gateway architecture

Status: finalized

[Spec 1 of four planned P0 changes](../../../initiatives/gateway-access/roadmap.md#p0-managed-access-and-compatibility) · [Provider diagram](../../../initiatives/gateway-access/provider-architecture/implementation-diagram.svg) · [Source audit](../../../initiatives/gateway-access/gateway-audit.md)

## Outcome

Give maintainers one repeatable way to add any provider. They can reuse
an existing protocol, supply only the differences, or implement a distinct
wire format. All three use the same gateway execution and governance.
Demonstrate the pattern on current providers while preserving client
addresses, authentication, behavior and costs.

## How to add a provider

Start with the provider's identity and supported operations. For each
operation, choose the wire protocol, destination, authentication method,
model restrictions and pricing identity. Keep this mapping typed and
explicit. Two providers sharing a protocol can have different permissions,
credentials, prices and capabilities. One provider can use different
protocols for different operations.

| What the provider needs | What a maintainer supplies | What the gateway reuses |
|---|---|---|
| An existing protocol | The provider definition and its bindings to existing operations and protocol implementations. | Validation, request encoding, reply and stream decoding, error mapping and usage extraction. |
| A variation of an existing protocol | Only the differing rule or conversion, scoped to the affected provider and operation. | All unchanged protocol behavior. A restriction on one provider must leave its peers unaffected. |
| A distinct protocol | Its wire types and conversions for supported operations, including failures, usage and stream events where applicable. Connect them through the same typed adapter entry points. | The attempt loop, transport and relay mechanics where applicable, policy, accounting and evidence. |

Changes to typed definitions and exhaustive selection are expected. A
provider with a new wire format supplies its own conversion code. For existing
gateway semantics, adding it must not require supplier branches in
admission, retries, stream lifecycle or settlement. A genuinely new
operation, transport or billing unit needs its own behavior defined before
the gateway advertises it. No runtime plugin loader is required.

Prove reuse with Gemini and Vertex sharing GenerateContent. Trace their
different path and credential construction through Skald. Confirm the
Gemini Decisions operation stays scoped to Gemini. Prove distinct conversion
with Anthropic Messages and Google GenerateContent serving the same Chat
caller. These examples exercise the pattern on today's providers.

### Maintainer checklist

For each provider, trace one supported operation and one refusal through
the existing code and tests. A maintainer must be able to answer all five.

1. Where do the typed capability contract and deployment restrict operations?
2. Which protocol does each operation reuse or implement?
3. Where does behavior unique to this provider live?
4. How does Skald apply the credential, and how does the protocol report usage?
5. Which integration tests show compatibility and prevent an invalid send?

## One request through the gateway

Use the [stock OpenAI client journey](../../../../sdks/wyrd-sdk-python/tests/integration/gateway/test_gateway_openai_client.py).
It calls `anthropic/claude-sonnet-5` through `/v1/chat/completions` with
a 16-token output limit, first buffered and then streaming.

1. [GatewayInvocation](../../../../crates/wyrd/wyrd-server-gateway/src/invocation.rs)
   uses the tenant snapshot and [CallPlan](../../../../crates/wyrd/wyrd-gateway/src/routing.rs)
   to select eligible candidates. Preserve the existing permission checks,
   admission, policy, deadlines and deployment pins.
2. [GatewayEngine](../../../../crates/wyrd/wyrd-gateway/src/engine.rs)
   resolves the authorized credential for each attempted deployment.
   [HTTP dispatch](../../../../crates/wyrd/wyrd-gateway/src/adapter/http.rs)
   translates Chat into Messages. The controlled upstream sees one
   `/v1/messages` request per call with the deployment's `x-api-key`.
   The Wyrd login token stays at the server.
3. The SDK receives `hi` as a completion or as deltas with terminal usage.
   The fixture reports five input and three output tokens for each call.
   The server settles each call once and stages evidence asynchronously.
   Verify both attributed outcomes in `bifrost.gateway.calls`.
4. Add tools to the translated stream with no eligible fallback. The
   existing rejection must still reach the caller with zero upstream
   requests. [Spec 2](../../../initiatives/gateway-access/design.md#first-compatibility-journey)
   changes this behavior when it can complete the tool exchange.

## Module boundaries

Keep the [current crate owners](../../../initiatives/gateway-access/design.md#ownership-and-interfaces).
Reuse the typed provider and operation contracts in `wyrd-spec`. Skald
owns wire types, concrete clients, authentication mechanics and transport.
`wyrd-server-gateway` owns authorization, admission and settlement.

### Gateway source layout

Separate provider implementations from reusable protocols inside
`wyrd-gateway` in this change, before adding providers. The target layout
shows the Rust modules under the crate's source root.

```text
wyrd-gateway/src/
├── providers/
│   ├── openai/
│   ├── anthropic/
│   ├── gemini/
│   ├── vertex/
│   ├── jev/
│   └── compatible/
├── protocols/
│   ├── openai/
│   │   ├── request.rs
│   │   ├── response.rs
│   │   ├── stream.rs
│   │   └── usage.rs
│   ├── anthropic/
│   ├── google/
│   └── jev/
├── engine/
├── routing/
├── adapter/
├── credential/
├── pricing/
└── snapshot/
```

Keep `providers/`, `protocols/` and `adapter/` as distinct owners. Exact
filenames within each can vary. Small modules can remain single Rust files.
Use a typed binding for a provider that needs no special behavior. Avoid
empty wrappers, a parallel registry and a second capability table.

### Move responsibilities to their owners

| Current responsibility | Target in wyrd-gateway |
|---|---|
| Endpoint selection and authentication requirements in `HttpProviderDispatch::client` | `providers/` binds destination, accepted auth, pricing identity and restrictions. Skald applies the attempt credential and owns the concrete client. |
| Operation mapping in `Wire::of` and supplier choices in `check` | `providers/` selects a protocol per operation and owns local variations. Reuse the existing `wyrd-spec` capability contract. |
| Wire-specific checks, encoding, reply and error conversion, tool and schema representation, events and usage extraction in the adapter | `protocols/` owns each format once. Move the existing converters, including Jev SystemOne. Preserve the shared Google conversion. |
| Common `check`, `prepare`, `complete`, HTTP dispatch and bounded relay | `adapter/` delegates through typed choices and retains framing, cancellation, backpressure and one terminal signal. |
| Prepared deployment lifetime | `snapshot/` retains reusable non-secret configuration for the admitted deployment. Keep credential resolution at each authorized attempt. |

Move each responsibility with its consumers. Remove the old implementation
in the same change. Preserve direct dispatch, shared transport and one
attempt loop throughout. No second cache, provider trait hierarchy or
compatibility shim.

### How to verify the separation

Trace the same Chat input through Gemini and Vertex. Each provider selects
its own path and authentication, then both reuse one Google GenerateContent
conversion. Gemini alone can select Decisions. Trace Anthropic Chat through
the same adapter and engine to a separate Messages conversion. Send Chat
to a custom OpenAI-compatible endpoint and observe its configured path
and credential. It reuses OpenAI conversion without inheriting a built-in
credential or price. Reuse the existing adapter, onboarding and stock SDK
journeys. Inspect ownership as well as the upstream traffic and results.

A reviewer must be able to locate each provider's binding and each
protocol's conversion independently. If adding a provider-specific rule
requires editing the shared HTTP client selection logic beyond wiring the
typed choice, or a wire event requires changing the shared relay, the
separation is incomplete. Passing SDK journeys and splitting the four
oversized files alone cannot establish this structure.

### Shared execution and file limits

- Keep a provider's endpoint, supported authentication and restrictions
  together. Bind reusable, non-secret configuration when composing the
  server or preparing a snapshot. Reuse the Skald transport and endpoint
  policy. Move repeated endpoint parsing and reusable client setup out of
  attempts. Preserve invalid-endpoint refusals, credential rotation and
  existing BYOK resolution timing. Never share an authenticated client
  across tenants or retain an attempt's credential in shared state.
- Keep [adapter](../../../../crates/wyrd/wyrd-gateway/src/adapter/mod.rs)
  validation and preparation in agreement. Borrow native payloads where
  possible. Put Anthropic and Google event conversion beside their request
  and reply conversion. Keep framing, bounded buffering, backpressure,
  cancellation and terminal handling in the [shared relay](../../../../crates/wyrd/wyrd-gateway/src/adapter/stream.rs).
  No extra serialization pass or per-frame dispatch allocation.
- Split the [four oversized files](../../../initiatives/gateway-access/gateway-audit.md#files-to-decompose)
  by workflow inside the existing crates and test targets. Separate routes
  from registration and keep tests beside their owners. Preserve OpenAPI,
  Postgres test discovery, bounded-read assertions and cross-adapter tests.
  Bring each file within 2,500 lines, including new and renamed files.
  Inherit [workspace lints](../../../../Cargo.toml). The [Clippy configuration](../../../../clippy.toml)
  sets a 100-line function threshold, but the workspace permits
  `too_many_lines`. The file-size check is enforced separately.

## Direct dispatch and test support

Use static dispatch throughout gateway provider selection, routing and
execution, including scripted provider dispatch in tests. Compile provider
implementations into the binary. Adding a built-in requires recompilation.
Runtime deployment configuration selects among these implementations
without loading code or erasing the dispatch future.

[Production composition](../../../../crates/wyrd/wyrd-server-gateway/src/owner.rs)
always supplies `HttpProviderDispatch`. Store it directly in `GatewayEngine`.
Call its inherent `async fn dispatch` with the existing `ProviderAttempt`
and return the same `AttemptResult`. Remove `ProviderDispatch`, its re-export
and the `async_trait` expansion together. A concrete field alone would
leave a boxed dispatch future. Replace the borrowed `dyn Fn` in fallback
selection with direct scope matching. Preserve request override, model,
operation and global precedence, deduplication and cooldown behavior.

Keep one attempt loop. Reuse the [scripted fixtures](../../../../crates/wyrd/wyrd-server-gateway/src/pg_gateway_support.rs)
by moving only typed attempt actions and observations into gateway test
support. Retain replies, held calls, release signals, credential observations
and CPU admission probes. Server and database setup stays with its owners.
Use a closed test-only choice at the call site. Real HTTP journeys must
still select the production method.

A dependency does not inherit its caller's `cfg(test)`. Expose the scripted
choice to dependent tests through narrowly scoped test support, following
the [server feature](../../../../crates/wyrd/wyrd-server-gateway/Cargo.toml).
Verify the production feature set excludes both the fixture and its
selection branch. No runtime injection, second engine or compatibility shim.

## Integration and release

TASK-001 through TASK-003 merged under approved revision 2. Preserve
direct dispatch, shared conversion and prepared deployments. The
[merged source audit](../../../initiatives/gateway-access/gateway-audit.md#architecture-progress)
identifies the remaining ownership moves. The [approved revision 3](../spec.md)
retains every file limit and valid proof. The [remaining tasks](../tasks/TASK-005-provider-bindings.md)
replace TASK-004 and group each split with its owner.

Keep the current snapshot valid until a complete replacement is ready. In-flight calls retain their authorized
route and price. No migration, feature rollout switch or customer action
is required. A normal binary rollback preserves the same stored state.

Require both kinds of evidence before expanding gateway behavior.

- **Behavior.** Run the affected real SDK, server and repository Postgres
  journeys against controlled HTTP upstreams. Check native and translated
  traffic, errors, credentials, usage and audit attribution. Exercise
  [resilience](../../../../crates/wyrd/wyrd-testing/tests/gateway/resilience.rs)
  and [accounting](../../../../crates/wyrd/wyrd-testing/tests/gateway/usage.rs)
  through throttling, cancellation and stream interruption. Check the exact
  fallback sequence and observe every upstream attempt, including refusals
  that must produce no traffic. An extra
  attempt after visible output, a leaked credential, a held permit or a
  duplicate settlement fails acceptance. Keep deterministic failure tests
  in the gateway, platform and verification crates.
- **Structure and cost.** Inspect the release call path and feature set
  for indirect provider calls, erased dispatch futures and test code.
  Check [workspace governance and applicable Clippy gates](../../../../TESTING.md#which-lane-do-i-run).
  Preserve [in-memory admission](../../../../architecture/wyrd-design.md#gateway-quota-enforcement)
  and [asynchronous recording](../../../../architecture/wyrd-design.md#recording-and-eventual-consistency).
  No added warm-path waits, blocking work or locks across awaits.

A concrete future can retain more memory per concurrent call. Preserve
the existing outer handler size bound. If size becomes a problem, inspect
the concrete future before boxing a specific large value with its type
intact. The original dispatch boundary incurred an indirect call and
allocation per dispatched attempt. Throughput and memory improvements remain unmeasured.

## Exclusions

No new provider, capability, addressing rule, endpoint, SDK helper, funding
source, price policy, schema or storage change. Existing fallback remains
ordered. Load balancing and broader compatibility follow the roadmap.
No open design decisions remain for this change.
