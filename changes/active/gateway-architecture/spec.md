---
id: SPEC-gateway-architecture
revision: 2
status: approved
---

# Gateway architecture

[Finalized design](design/notes.md) · [Source audit](../../initiatives/gateway-access/gateway-audit.md) · [Provider diagram](../../initiatives/gateway-access/provider-architecture/implementation-diagram.svg) · [P0 roadmap](../../initiatives/gateway-access/roadmap.md#p0-managed-access-and-compatibility)

## Approval boundary

Give maintainers a [standard way to add any provider](design/notes.md#how-to-add-a-provider).
For each operation they can reuse a protocol, isolate a difference or
implement a new wire format. All three paths share the same gateway
execution and governance. Today the shared relay knows individual protocol
formats and the sole production dispatcher sits behind a test interface.
Public callers must see the same results and costs throughout the change.
The dispatch trait exported by the [unpublished gateway crate](../../../crates/wyrd/wyrd-gateway/Cargo.toml)
is internal to the workspace. Its consumers change together under REQ-008.

Approve direct provider dispatch, isolated protocol conversion and smaller
modules in the existing crates. A concrete future can retain more memory per
concurrent call. Removing an indirect call and its erased future establishes
a structural result. This change makes no throughput or memory savings claim.

This is the first of four P0 changes. It adds no providers, supported
combinations, addresses, endpoints, SDK helpers, funding sources, prices,
load balancing, schemas or storage. The diagram includes later changes.
Only current providers and operations are in scope.

## Caller guarantees

### REQ-001 — Existing SDK calls and refusals

For the same authenticated request, deployment and provider response,
preserve the public routes, OpenAPI, status, error shape, native payloads,
translated results, stream events, finish reasons and usage. Preserve
[caller context](../../../architecture/wyrd-design.md#stock-provider-sdk-context)
through every attempt. Unsupported translations still fail before sending
data to an incompatible provider.

**Proof.** Drive the [stock OpenAI client](../../../sdks/wyrd-sdk-python/tests/integration/gateway/test_gateway_openai_client.py)
through `WyrdTestServer` and repository Postgres to a controlled HTTP
upstream. Use the real dispatcher. In the existing Anthropic fixture,
buffered and streamed Chat calls each send one request to `/v1/messages`.
Both yield `hi` and account for five input and three output tokens per
call. Verify the SDK's terminal usage on the stream and both attributed
outcomes in `bifrost.gateway.calls` with recording available. Adding tools
to that stream with no eligible fallback must produce the existing refusal
and zero upstream requests. Retain Google translation, [native SDK](../../../sdks/wyrd-sdk-python/tests/integration/gateway/test_gateway_native_clients.py),
custom compatible endpoint, [Jev](../../../crates/wyrd/wyrd-gateway/src/adapter/tests.rs),
[media and batch](../../../crates/wyrd/wyrd-testing/tests/gateway/operations.rs)
coverage. Compare native bytes and terminal provider refusal status and body.

### REQ-002 — Authorized routing and retry safety

When a caller requests a deployment, preserve pins, the [request override](../../../architecture/wyrd-design.md#cross-service-delegation)
and the existing model, operation and global fallback precedence. Preserve
candidate deduplication, cooldown ordering, deadlines and retry eligibility.
Only authorized, admitted, representable attempts may reach the network.
Rotation must take effect under the existing credential resolution rules.
If endpoint policy or credential resolution fails, send nothing to that
target. Wyrd credentials and another tenant's provider key must never
reach the supplier on this call.

**Proof.** Observe all upstreams, including excluded targets, from request
start until tracked attempts and retries have drained, even after the
caller disconnects. Check paths, authentication and exact attempt order
under competing rules, a retryable throttle, a
terminal failure and a pin. Exercise two tenants and rotation. Verify
[engine failure cases](../../../crates/wyrd/wyrd-gateway/src/engine.rs)
and [server resilience](../../../crates/wyrd/wyrd-testing/tests/gateway/resilience.rs).
Fail on an unsafe retry, any replay after visible output or a dispatch
after cancellation has ended the call.

### REQ-003 — Resource lifetime and accounting

For success, refusal, deadline, cancellation or stream interruption,
preserve [admission and release](../../../architecture/wyrd-design.md#gateway-quota-enforcement),
[pricing](../../../architecture/wyrd-design.md#gateway-pricing-and-status),
per-attempt usage and one terminal settlement for each admitted call.
Preserve unknown usage, permission audits and [capture attribution and loss handling](../../../architecture/wyrd-design.md#principal-model).
A recording failure cannot block or change the result.

**Proof.** Compare [usage totals](../../../crates/wyrd/wyrd-testing/tests/gateway/usage.rs)
and [budget impact](../../../crates/wyrd/wyrd-server-gateway/src/ledger.rs)
independently of capture. Check these distinct failure modes.

- With recording available, verify a requested-model permission denial
  produces an audit, no provider traffic and no reservation. Check for
  one audit per actual [permission check](../../../crates/wyrd/wyrd-server-gateway/src/invocation.rs),
  including fallback checks.
- For a billed failure followed by success, count each covered attempt once.
  In the [deadline fixture](../../../crates/wyrd/wyrd-server-gateway/src/pg_invocation_tests.rs),
  a dispatched attempt times out without usage. Report unknown usage and
  cost while counting the reserved amount once against the budget.
- Cancel a pending call and interrupt a stream after one delivered frame.
  Observe upstream termination, one terminal outcome per call and capacity
  available to the next call. Under capture saturation count recording
  losses while preserving the answer and settlement. Delay background
  accounting and verify the caller can still receive the answer.

## Structural guarantees

### REQ-004 — Reusable provider integration

Within the [existing crate boundaries](../../initiatives/gateway-access/design.md#ownership-and-interfaces),
expose one typed integration pattern for all providers. Select the protocol
per operation. Keep provider identity, endpoint, authentication, capability
restrictions and pricing identity independent of the wire format.

For operations the gateway already supports, a maintainer can bind an
existing protocol without copying its implementation, isolate a variation
without changing peer behavior, or add a protocol through the same adapter
entry points. Each protocol owns its checks, request preparation, replies,
stream events where supported, and conversion of errors and usage into
the existing gateway results. Typed definitions and exhaustive selection
may change. Supplier-specific rules must stay out of admission, retry,
stream lifecycle and settlement. New gateway semantics remain out of scope.

**Proof.** Inspect the [adapter modules](../../../crates/wyrd/wyrd-gateway/src/adapter/mod.rs)
and [relay](../../../crates/wyrd/wyrd-gateway/src/adapter/stream.rs) alongside
the upstream and SDK observations in REQ-001. Demonstrate all three cases
on existing routes. No new provider is required.

- Gemini and Vertex use one GenerateContent conversion. Duplicated
  converters fail even if both emit correct bytes.
- Trace the same Chat input through that conversion to each Skald client.
  Verify that the project and location path and bearer authentication
  apply only to Vertex, while Gemini uses its own path and API key.
  Show where a provider-specific field conversion would live and which
  typed selection would call it without changing the shared codec or its
  other callers. Verify [Gemini Decisions](../../../crates/wyrd/wyrd-testing/tests/gateway/operations.rs)
  succeeds on Gemini and cannot reach Vertex through shared Google handling.
- Anthropic Messages and Google GenerateContent use independent converters
  behind the same Chat entry point. Trace both through the same attempt
  loop, bounded relay and settlement. Verify accepted and rejected inputs,
  buffered replies, event order, failure mapping and usage. Provider event
  decoding in the relay or the other protocol's converter fails acceptance.

### REQ-005 — Direct dispatch and deterministic tests

The [agreed dispatch boundary](design/notes.md#direct-dispatch-and-test-support)
is a structural requirement. In production, [CallPlan](../../../crates/wyrd/wyrd-gateway/src/routing.rs)
matches fallback scopes directly. [GatewayEngine](../../../crates/wyrd/wyrd-gateway/src/engine.rs)
owns `HttpProviderDispatch` directly and awaits its inherent async method
once per dispatched attempt using `ProviderAttempt` and `AttemptResult`.
Remove the `ProviderDispatch` trait, its export and implementations,
the erased dispatch future and the borrowed dynamic fallback predicate.
Use one attempt loop. Only test builds may select typed scripted actions
and observations at this boundary.

**Proof.** Inspect [server composition](../../../crates/wyrd/wyrd-server-gateway/src/owner.rs),
the release feature set and the path from planning through HTTP dispatch.
No provider trait object, indirect scope predicate, erased dispatch future,
scripted fixture or test selection branch may remain on that production
path. Exercise [cross-crate fixtures](../../initiatives/gateway-access/gateway-audit.md#dispatch-cost-per-attempt)
for held calls, releases, credential observations, failures and CPU admission
in gateway, platform and verification tests. Scripted replies cannot
substitute for the HTTP evidence in REQ-001.

### REQ-006 — Cost of a warm call

Prepare reusable client configuration and parsed endpoints at composition
or snapshot preparation so each attempt reuses the configuration for its
admitted deployment. Reuse the screened Skald transport and preserve
[endpoint policy](../../../architecture/wyrd-security-posture.md#outbound-credentials-and-ssrf-defense).
Resolve credentials at the existing attempt boundary. Keep them out of
shared client configuration. Preserve the outer OpenAI handler's existing
future size protection. A typed box remains possible for a demonstrated
size constraint.

**Proof.** From invocation through stream termination, inspect each attempt
for added waits, blocking operations, locks across awaits or extra payload
serialization. Allow zero dispatch allocations per frame. With a current
tenant snapshot, authority, price catalog and quota view, and a connected
listener, admission and settlement issue zero foreground SQL statements
per call. Check [statement capture](../../../crates/wyrd/wyrd-server-gateway/src/pg_invocation_tests.rs)
as well as the blocked-writer journey. Blocking writes alone misses reads.
Keep the [existing read-through and background accounting rules](../../../architecture/wyrd-design.md#gateway-quota-enforcement),
BYOK secret resolution and [asynchronous recording](../../../architecture/wyrd-design.md#recording-and-eventual-consistency).
Inspect transport construction, secret lifetime and frame processing.
For each affected endpoint, compare the pre-refactor and resulting call
paths against the existing request and statement counts. Require zero
additional HTTP requests, SQL or Bifrost statements or sequential read
waves for the same input, state and upstream outcomes. Retain the
[administration read checks](../../../crates/wyrd/wyrd-server-gateway/src/pg_administration_tests.rs)
and compare upstream delivery counts for inference.

### REQ-007 — Module size and coverage

Split the [four oversized owners](../../initiatives/gateway-access/gateway-audit.md#files-to-decompose)
by workflow within existing crates and test targets. These are
`wyrd-gateway/src/adapter/tests.rs` and the server gateway's `routes.rs`,
`pg_invocation_tests.rs` and `pg_administration_tests.rs`. Separate route
registration from handlers. Preserve Postgres test selection, bounded-read
assertions, adapter agreement coverage and workspace lint inheritance.

**Proof.** At completion, count physical lines including comments, blanks
and tests in each resulting Rust file, including retained originals and
renamed paths. The maximum is 2,500 lines per file under the [workspace
counting rule](../../../scripts/checks/workspace-governance.py). Passing the
merge-base ratchet alone can leave an old file oversized. Compare test
discovery, registered routes and generated public OpenAPI operations and
schemas before and after the split. Run the applicable
[governance, Clippy and journey gates](../../../TESTING.md#which-lane-do-i-run).

## Integration and activation

### REQ-008 — Buildable cutover

Each merge keeps deployed behavior and affected test targets working.
Change the dispatch contract, constructors, exports and dependent callers
together. No compatibility shim or second engine. Publish only complete
snapshot replacements. In-flight calls retain their authorized route
and price. Normal deployment activates the refactor. Rolling back the
binary requires no data migration, configuration switch or customer action.

**Proof.** Check production composition and all affected test consumers
at the cutover. Exercise snapshot replacement during an admitted call and
verify both destination and applied price for the held call and a new
call after the [replacement is installed](../../../crates/wyrd/wyrd-server-gateway/src/snapshots.rs).
The first retains the old pair and the second uses the new pair.
Require both behavioral and structural evidence before provider expansion.
Missing journey prerequisites fail explicitly.
