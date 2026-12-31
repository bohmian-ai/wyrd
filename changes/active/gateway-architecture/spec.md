---
id: SPEC-gateway-architecture
revision: 3
status: approved
---

# Gateway architecture

[Finalized design](design/notes.md) · [Source audit](../../initiatives/gateway-access/gateway-audit.md) · [Provider diagram](../../initiatives/gateway-access/provider-architecture/implementation-diagram.svg) · [P0 roadmap](../../initiatives/gateway-access/roadmap.md#p0-managed-access-and-compatibility)

## Approval boundary

Approve the [source layout](design/notes.md#gateway-source-layout) and
ownership rules in REQ-004 for today's providers. A maintainer adding a
provider can reuse a protocol, isolate one variation or supply a distinct
format without changing shared execution or governance. Callers keep the
same behavior and costs.

[TASK-001 through TASK-003](review.md) merged under revision 2.
At `f8cbd72295` the gateway dispatches directly, shares Google conversion
and reuses prepared deployments. The [remaining work](../../initiatives/gateway-access/gateway-audit.md#architecture-progress)
separates supplier decisions and wire conversions from common dispatch
and splits four oversized files. Preserve the integrated work and reuse
valid evidence. The [revision 3 plan](tasks/TASK-005-provider-bindings.md) replaces TASK-004.

Adding a built-in requires recompilation. Operators select compiled providers
at runtime. A concrete future can retain more memory per concurrent call.
This change makes no throughput or memory savings claim.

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
  available to the next call. Reuse the [concurrency checks](../../../crates/wyrd/wyrd-server-gateway/src/pg_invocation_tests.rs)
  to confirm a competing call cannot dispatch while the limit is held.
  Under capture saturation count recording
  losses while preserving the answer and settlement. Delay background
  accounting and verify the caller can still receive the answer.

## Structural guarantees

### REQ-004 — Reusable provider integration

Within the [existing crates](../../initiatives/gateway-access/design.md#ownership-and-interfaces),
require three distinct directories under `crates/wyrd/wyrd-gateway/src/`.
The [layout](design/notes.md#gateway-source-layout) fixes responsibility.
Filenames within each directory can vary. A small binding can be a typed
value or a single file.

| Owner | Required result |
|---|---|
| `providers/` | OpenAI, Anthropic, Gemini, Vertex, Jev and custom OpenAI-compatible bindings each select the destination, accepted authentication, pricing identity, restrictions and protocol per operation. Keep each variation local to the affected provider and operation. |
| `protocols/` | OpenAI, Anthropic, Google and Jev SystemOne each own their wire checks, request, reply, error and usage conversion, including tool and schema representation and stream events where supported. Implement each format once. |
| `adapter/` | Shared `check`, `prepare`, `complete` and HTTP dispatch delegate to the typed selection. The bounded relay owns framing, backpressure, cancellation and one terminal signal. |

Use the [existing capability contract](../../../crates/wyrd-spec/src/gateway/deployment.rs)
for current discovery, deployment validation, translation eligibility and
routing. Preserve authorized model listing and deployment restrictions.
Check the actual request and current grants before sending. Validation and
preparation must agree on representability. No parallel registry or second
capability table. Skald owns wire types, concrete clients, credential
application and transport. The server retains authorization, admission
and settlement. Keep supplier rules out of these shared workflows and
the retry loop.

**Proof.** For each binding trace a supported operation and a refusal using
the [maintainer checklist](design/notes.md#maintainer-checklist) and existing
tests. Compare the [listed model addresses](../../../crates/wyrd/wyrd-server-gateway/src/invocation.rs)
for callers with different grants against explicitly listed, authorized
models. An omitted allowlist must not enumerate models. Verify that a
deployment restriction excludes an otherwise supported operation from
routing and that a rejected request cannot reach that target.
Inspect the [current selection sites](design/notes.md#move-responsibilities-to-their-owners)
and their replacements. Fail if supplier decisions remain in shared client
construction or adapter checks, or if a new wire event requires editing
the relay. Exhaustive typed wiring may change. Empty wrappers around the
old implementations fail even when SDK journeys pass.

Use REQ-001 traffic and results together with source inspection to prove
all three [integration patterns](design/notes.md#how-to-add-a-provider).

- Send Chat to a [custom compatible endpoint](../../../crates/wyrd/wyrd-testing/tests/gateway/compatible.rs). Verify its configured path
  and credential, reuse of OpenAI conversion and no inherited OpenAI
  [catalog price](../../../crates/wyrd/wyrd-gateway/src/pricing.rs) for the
  same model name. Check the existing Jev SystemOne route through its own
  converter.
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

Use [static dispatch](design/notes.md#direct-dispatch-and-test-support)
throughout gateway provider selection, routing and execution, including
scripted tests. Use exhaustive typed choices and concrete methods.
No dynamic dispatch, erased dispatch futures or runtime provider loading.

Preserve the integrated revision 2 dispatch boundary.
[CallPlan](../../../crates/wyrd/wyrd-gateway/src/routing.rs) matches fallback
scopes directly. [GatewayEngine](../../../crates/wyrd/wyrd-gateway/src/engine.rs)
owns `HttpProviderDispatch` directly and awaits its inherent async method
once per production attempt that reaches dispatch using `ProviderAttempt`
and `AttemptResult`. Only test builds may select typed scripted actions
and observations in the same attempt loop.

**Proof.** Inspect [server composition](../../../crates/wyrd/wyrd-server-gateway/src/owner.rs),
the release feature set and the path from planning through HTTP dispatch.
No provider trait object, indirect scope predicate, erased dispatch future,
scripted fixture or test selection branch may remain on that production
path. Inspect [scripted dispatch](../../../crates/wyrd/wyrd-gateway/src/scripted.rs)
for the same static selection and concrete futures. Exercise [cross-crate fixtures](../../initiatives/gateway-access/gateway-audit.md#dispatch-cost-per-attempt)
for held calls, releases, credential observations, failures and CPU admission
in gateway, platform and verification tests. Scripted replies cannot
substitute for the HTTP evidence in REQ-001.

### REQ-006 — Cost of a warm call

Bind provider identity and its typed operation-to-protocol mapping to the
[prepared deployment](../../../crates/wyrd/wyrd-gateway/src/snapshot.rs).
Reuse non-secret configuration, parsed endpoints and header names from
composition or snapshot preparation. Keep one snapshot owner and reuse
the Skald transport. Resolve credentials at each authorized attempt and
preserve [endpoint screening](../../../architecture/wyrd-security-posture.md#outbound-credentials-and-ssrf-defense)
on every attempt. Never share authenticated clients across tenants or
retain attempt secrets in reusable configuration. Borrow request views
for validation and native forwarding where possible. Translate only
when the dialect changes. Preserve the outer OpenAI handler's existing
future size protection. A typed box remains possible for a demonstrated
size constraint.

**Proof.** From invocation through stream termination, inspect each attempt
for added waits, blocking operations, locks across awaits or extra payload
serialization. Selecting or invoking a protocol for a stream frame must
allocate zero times per frame. This measures dispatch separately from
payload conversion and buffering. With a current
tenant snapshot, authority, price catalog and quota view, and a connected
listener, admission and settlement issue zero foreground SQL statements
per call. Check [statement capture](../../../crates/wyrd/wyrd-server-gateway/src/pg_invocation_tests.rs)
as well as the blocked-writer journey. Blocking writes alone misses reads.
Keep the [existing read-through and background accounting rules](../../../architecture/wyrd-design.md#gateway-quota-enforcement),
BYOK secret resolution and [asynchronous recording](../../../architecture/wyrd-design.md#recording-and-eventual-consistency).
Inspect transport construction, secret lifetime and frame processing.
For each affected endpoint compare request and statement counts against
`f0c068ed87` (before TASK-001). Reuse valid evidence through `f8cbd72295`
and check each subsequent change against its pinned base. Require zero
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
Move each responsibility with its consumers and remove the former
implementation in the same merge. No compatibility shim or second engine.
Publish only complete snapshot replacements. In-flight calls retain their authorized route
and price. Normal deployment activates the refactor. Rolling back the
binary requires no data migration, configuration switch or customer action.

**Proof.** Check production composition and all affected test consumers
at each cutover. Exercise snapshot replacement during an admitted call and
verify both destination and applied price for the held call and a new
call after the [replacement is installed](../../../crates/wyrd/wyrd-server-gateway/src/snapshots.rs).
Correlate each request with its own destination and price. The held
call retains the old pair and the next call uses the new pair.
Require behavioral, structural and cost evidence on the integrated gateway
before provider expansion or managed inference.
Missing journey prerequisites fail explicitly.
