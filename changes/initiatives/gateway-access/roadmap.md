# Gateway access roadmap

Status: finalized

Three goals drive this work. Make official Python clients easy to use with
Wyrd, broaden provider and client compatibility, and let a customer without
provider keys buy access to the complete agreed catalog. **Managed access
across that catalog is required for the customer to sign.** BYOK remains
the standard path for customers with keys.

**Completion requires all P0 and P1 outcomes.** Track both in this roadmap
through integrated verification. Customer acceptance and P0 delivery are
milestones within the [initiative](design.md#initiative-completion).

## P0 managed access and compatibility

Four P0 changes. Architecture passed integrated verification. Provider
expansion and managed inference can proceed in parallel. Python helpers
and supplier qualification remain independent.

| Spec | Outcome and acceptance | Design status |
|---|---|---|
| 1. [Gateway architecture](../../completed/2026/gateway-architecture.md) | Establish [one integration pattern for any provider](../../completed/2026/gateway-architecture.md#how-to-add-a-provider). Reuse protocols, isolate differences and support distinct wire formats through the same gateway. Split oversized modules and use direct dispatch while preserving behavior. | **Completed** on `5357662e60` (PRs #356–#361, `SPEC-gateway-architecture` revision 3). |
| 2. [Gateway provider expansion](../../active/gateway-provider-expansion/design/notes.md) | Ship Grok, DeepSeek, Mistral and Meta Muse alongside existing providers. Verify [discovery](design.md#p0-provider-capabilities), [streamed tool calls and results](design.md#first-compatibility-journey), [structured outputs, reasoning, stateless Responses and coding clients](design.md#p0-tool-calling-and-client-compatibility). | [Revision 1](../../active/gateway-provider-expansion/spec.md) is approved. Design and [CLI qualification plan](../../active/gateway-provider-expansion/design/coding-clients.md) finalized. [Experiments](../../active/gateway-provider-expansion/design/experiments.md) confirmed client-side compaction through existing routes. Production compatibility remains open. |
| 3. [Managed inference and billing](../../active/managed-inference-billing/design/notes.md) | Fund a workspace once. Grant access without provisioning keys at signup. Apply tier fees, scheduled prices, accurate cache charges, separate traffic limits, overage recovery and financial stops. | Finalized. Prove the first purchase, authorized call, debit and recovery on an existing provider. |
| 4. [Python SDK helpers](design.md#python-client-helpers) | Construct native sync and async OpenAI, Anthropic and Gemini clients from a login or attributed state. Keep dependencies optional and preserve provider options, authentication and renewal. | Scope agreed. Finalize the design independently using existing BYOK deployments. |

**Coding agents are required in P0 change 2.** Check the [pinned clients](../../active/gateway-provider-expansion/design/qualification.md#client-acceptance)
before freezing scope. Qualify Claude Code through Messages, Codex CLI
through Responses and Antigravity CLI through Gemini GenerateContent. For each, verify
a real local tool result in the next turn, cancellation and accounting.
Include any required count or compaction call in that journey.

**Where the changes meet.** Spec 2 owns built-in identity, supported
combinations, discovery and normalized usage. Spec 3 supplies the authorized
managed routes, payer and rates shown there, and charges verified usage.
Spec 4 uses the same gateway addresses and authentication on either funding
path. [OSS owns the machinery](design.md#oss-and-operator-ownership).
Operators supply terms, credentials and payment integrations. Preserve free
BYOK access with independent limits and no automatic payer switch.

**Customer acceptance** requires [every contracted model and operation](design.md#customer-acceptance)
across OpenAI, Anthropic, Gemini, Vertex, Jev and the four additions. Join
specs 2 and 3 in a funded workspace with no customer keys. Verify each route,
usage and debit, then prove isolation with a second workspace. One working
provider is an integration milestone. Start [supplier qualification](../../active/managed-inference-billing/design/supplier-setup.md#route-locations-and-approval)
in parallel, prioritizing Meta.

## P1 routing and broader compatibility

All six [P1 outcomes](design.md#broader-gateway-coverage) are required.
Plan the remaining coverage after P0, starting with context management
to reuse coding-client evidence. The order below is recommended. Group
changes by their acceptance boundaries when each design begins.

| Outcome | First proof | Dependency |
|---|---|---|
| Token counting, context management and compaction | Match a native count including tools and continue a compacted conversation without losing references. | Qualify each client operation and any state affinity. |
| Intelligent load balancing | Shift work between equivalent healthy deployments as load changes, then add cost or latency preferences. Verify recovery and explain the selection. | Capability filters, payer isolation, policy and price checks precede ranking. [Production priority](../../backlog/gateway-deployment-access-priority/spec.md) is a separate admission decision. |
| [Provider prompt caching](../../backlog/gateway-prompt-caching/spec.md) | Preserve supported cache controls, isolation and retention. Reconcile hits, misses and writes. | Extend P0 accounting. Keep omitted usage unknown. |
| Azure OpenAI and Amazon Bedrock | Invoke a permitted regional target and reconcile usage and cost. | Verify identity, location, quota and commercial access per route. |
| Reranking and moderation | Return ranked input references or per-input moderation results through authorized endpoints. | Define each operation's wire contract, limits and billable units. |
| Inline guards and redaction | Block or redact protected data before it crosses the relevant boundary, including streamed fragments. | Agree failure behavior and permitted latency before enabling enforcement. |

Defer realtime, video, expanded stateful APIs, semantic routing and response
reuse unless a contracted workflow requires them.

## Decisions by milestone

- **For spec 2**, agree exact model IDs, operations, dialects
  and required client versions. Keep qualified addresses and native lists.
  Decide how clients retrieve richer capabilities. Include any mandatory
  token or compaction call in that client's acceptance journey. Reconcile
  the [older provider draft](../../backlog/gateway-jev-deepseek-providers/spec.md) with shipped Jev support.
- **Before spec 3 approval**, record the [architecture extensions](../../active/managed-inference-billing/design/notes.md#before-specification-approval)
  for shared supplier access, credit purchases, funding-source limits,
  settlement and recovery of balances and stops. Existing fee, loss and
  recovery decisions stand.
- **Before P1 specs**, confirm which deployments may share traffic, the
  ranking policy, permitted cache retention and whether guarded streams
  must buffer or can be refused. Recommended defaults are in the
  [design](design.md#broader-gateway-coverage).
- **Before launch**, complete [commercial preparation](../../active/managed-inference-billing/design/notes.md#commercial-launch-decisions).
  Obtain supplier rights, verify usage exports, document each route's
  locations and obtain customer approval. Set workload limits, dispute
  handling and incident ownership. No region is assumed.

Roadmap finalization grants no implementation, purchasing or launch authority.
