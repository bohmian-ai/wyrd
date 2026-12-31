# Managed inference and billing

Status: finalized

[Finalized roadmap](../../../initiatives/gateway-access/roadmap.md) · [Customer acceptance and provider rights](../../../initiatives/gateway-access/design.md#customer-acceptance) · [Supplier setup](supplier-setup.md)

**Decision.** Extend the existing OSS billing and gateway usage owners.
[OSS owns the reusable machinery](../../../initiatives/gateway-access/design.md#oss-and-operator-ownership).
Operators supply versioned offer values and their external integrations.
Use supplier-approved shared capacity, a prepaid balance per workspace and
the existing in-memory admission path. Recover verified overages from future
purchases. Wyrd bears unverified costs. The [financial stops](#when-to-pause-managed-calls),
[SaaS offer](#configurable-fees) and [BYOK and managed traffic controls](#protecting-managed-calls-from-byok-traffic)
are approved. Set numeric traffic limits during [launch preparation](#commercial-launch-decisions).

## What the customer buys

A workspace administrator buys inference credits once. Authorized members
can use the entire contracted catalog through the existing Wyrd gateway with
their normal Wyrd login. They see the model, funding source and applicable
price before calling. They never open a supplier account. A member cannot
authorize a purchase merely by invoking a model.

Keep BYOK as the normal path wherever configured. A funded workspace with
no BYOK sees managed deployments automatically. Preserve explicit deployment
names, model permissions, pins and existing refusals. Never switch the payer
on a typo, revoked credential or exhausted BYOK quota. Start without
cross-payer fallback. Self-hosted installations without hosted billing
keep their existing behavior.

**First integrated result.** Use one approved OpenAI deployment to prove
purchase, access, settlement and recovery through existing owners. Choose
another existing supplier if it clears distribution rights first. Customer
sign-off requires every [contracted provider and operation](../../../initiatives/gateway-access/design.md#provider-coverage),
including Grok, DeepSeek, Mistral and Meta Muse. A successful first call
does not reduce that scope.

## What already exists

Today an administrator selects a hosted plan. Wyrd quotes terms, reserves a
workspace operation, calls the configured billing authority outside the
transaction and verifies its canonical record. Confirmation applies the
change once. A return from checkout or a signed notice triggers reconciliation.
In parallel, the gateway already reserves a maximum cost, prices actual
attempts and reports usage. The missing connection is a confirmed purchase
of spendable inference credits and a reliable debit for managed calls.

| Existing owner | Reuse | Extension |
|---|---|---|
| [Billing configuration](../../../../crates/wyrd/wyrd-server/src/config/billing.rs), [Subscriptions](../../../../crates/wyrd/wyrd-server-platform/src/tenant_policy/subscriptions.rs) and [operation storage](../../../../crates/wyrd/wyrd-sql/src/queries/subscriptions.rs) | Configured authority, commercial permissions, checkout, pinned terms, authenticated confirmation and restart reconciliation. | Add a distinct one-time credit purchase through this boundary. The existing authority request requires a plan. A top-up must leave the subscription, allowance and renewal date intact. |
| [Subscription contract](../../../../crates/wyrd-spec/src/subscription.rs) and [cycle charges](../../../../crates/wyrd/wyrd-gateway/src/charges.rs) | Exact amounts, receipts, tax ownership and correction principles. | Today's cycle bills base price and ingress excess. `CycleCredit` reduces an invoice. Neither represents a spendable balance. Keep purchased funds separate from monthly included usage. |
| [GatewayLedger](../../../../crates/wyrd/wyrd-server-gateway/src/ledger.rs), [GatewayUsage](../../../../crates/wyrd/wyrd-server-gateway/src/usage.rs) and [pricing](../../../../crates/wyrd/wyrd-gateway/src/pricing.rs) | Admission, token bounds, normalized usage, per-attempt valuation and stream settlement. | Pin an operator-controlled customer rate for managed attempts. Tenant prices and report-only budgets cannot redefine what Wyrd charges. Carry the payer through every attempt. |
| [Usage views](../../../../crates/wyrd/wyrd-server-gateway/src/service/usage_views.rs) and [workspace usage page](../../../../crates/wyrd/wyrd-server/wyrd-ui/spa/routes/tenant/UsagePage.tsx) | Existing usage navigation, time ranges, deployment breakdowns and access checks. | Show purchased, pending, spent and available amounts with freshness. Captured calls are optional. The financial total must survive capture being disabled. |

## Ownership and self-hosting

Follow [hosted subscription ownership](../../../../architecture/wyrd-design.md#hosted-subscriptions).
OSS owns the billing adapter interface and reference simulator, provider
credential handling and rotation, workspace grants, pooling, accounting,
financial controls and the administration APIs and UI. The server validates
terms, calculates pre-tax charges, authorizes calls and applies verified
payment outcomes. The same calculations serve quotes, checkout, receipts,
usage and corrections. No commercial rules live solely in the UI or adapter.

The operator supplies prices, agreement assignments, supplier access and
payment integration. Its adapter handles processor authentication, billing
details, payments, tax, invoice documents and refunds. The [simulator](../../../../crates/wyrd/wyrd-testing/src/billing.rs)
shows how the contract works. An independent operator must be able to
configure its own adapter without SaaS code or credentials. Verify live
adapter support in its sandbox before taking payments.

## Configurable fees

Extend the versioned [subscription catalog and plan contracts](../../../../crates/wyrd-spec/src/subscription.rs).
Today they price plans and ingress. Add managed inference terms to the
same pricing workflow. The operator assigns the applicable agreement.
For each term use its explicit negotiated value when present, otherwise
the workspace's effective tier value. Zero is a valid override. If a required
price cannot be resolved, withhold the offer. Never default a missing price
to zero or a SaaS value. Preserve
[quota overrides](../../../../architecture/wyrd-design.md#hosted-subscriptions)
as limits only. Tenant analytics prices, client inputs and quota edits
cannot change commercial terms.

| Configurable term | Where it applies | Approved SaaS launch value |
|---|---|---|
| Minimum credit purchase | Minimum face value accepted before fees and tax | $10 |
| Credit purchase rate | Percentage of credit face value | 5.5% |
| Minimum purchase fee | Floor on the fee for a single purchase | $0.80 |
| Managed model markup | Percentage applied to the published base model rate for managed usage | 0% |
| BYOK fee rate | Separate fee policy for customer-funded usage | 0% |

All SaaS tiers can buy credits manually at launch. Defer automatic
replenishment. Purchased credits never expire. On account closure, reconcile
pending usage and refund unused purchased credit. Apply each confirmed refund
or chargeback once and preserve the original payment history.

OSS ships no commercial prices or named tiers. For a fee-free agreement set
both purchase rate and floor to zero. BYOK is free on every SaaS tier and
independent of the prepaid balance. A nonzero
BYOK fee needs explicit agreed billing and collection terms before activation.
Do not infer a debit from a BYOK call or silently enable a fee for an existing
workspace.

**Quote.** Reject purchases below the minimum. Calculate the greater of the
fee floor and the credit amount times the purchase rate. Use exact decimals
and [round half up](../../../../crates/wyrd/wyrd-gateway/src/pricing.rs) once
to the currency's minor unit. Add the fee to the amount collected. Credit
the full face value to the workspace. At launch, $10 in credit
costs $10.80 before tax and $100 costs $105.50. The purchase fee never
applies again to individual calls.

**Price changes.** Refuse a stale quote before reservation and offer a
fresh one. Reserve the effective tier and agreement revisions, credit value,
currency, fee and pre-tax total together. Finish that purchase at the
reserved terms or let it expire. A new tier or agreement changes future
quotes. It cannot reprice paid credits, restart a subscription or erase debt.
Each inference call separately pins its effective model rate, including any
markup, at admission. Subsequent rate changes cannot alter that call.

## Scheduled model prices

**Requirement.** Every offered managed model and operation needs a complete,
verified price before launch. A missing required route blocks full-catalog
checkout. Customers see the applicable rates and next scheduled change
before use. They never supply pricing rules or calendars.

**Why the feed alone falls short.** [DeepSeek](https://api-docs.deepseek.com/quick_start/pricing/)
charges peak rates for Flash and V4 Pro on weekdays from 01:00 to 04:00 and
06:00 to 10:00 UTC, excluding Chinese public holidays. All other times are
off-peak. [Pydantic's provider data](https://github.com/pydantic/genai-prices/blob/main/prices/providers/deepseek.yml)
includes both windows but [cannot express all the exceptions](https://github.com/pydantic/genai-prices/issues/582).
Applying the windows daily would double the Flash rate during those hours
on weekends and holidays. [OpenRouter's provider contract](https://openrouter.ai/docs/guides/providers/integration)
supports base rates, UTC windows and weekday restrictions.

**Approved design.** Extend the [existing resolver](../../../../crates/wyrd/wyrd-gateway/src/pricing.rs)
and [background refresh](../../../../crates/wyrd/wyrd-server-gateway/src/catalog.rs).

1. OSS evaluates effective dates, base rates, UTC time windows, weekdays
   and dated exceptions. Include the start and exclude the end. The operator
   supplies versioned supplier terms and confirmed exception dates, with a
   validity period, for rules missing from the feed. Apply holiday exceptions
   before weekly peaks. Keep the same resolver for every supplier.
2. Validate each candidate schedule against the approved supplier terms and
   every supported billable unit, including cached input and output. Require
   one unambiguous result throughout the offer period. Reject gaps, conflicting
   rates, incomplete calendars and unsupported conditions. An explicitly
   approved complete schedule can cover a catalog gap. A catalog refresh
   alone cannot change the published customer offer.
3. Publish validated schedules atomically with the managed offer. Keep the
   previous verified revision while it remains valid. Alert the operator
   before expiry or on failed validation. Without a valid price, pause new
   managed calls on the affected route before dispatch and explain why.
   Preserve unrelated routes and existing BYOK governance.
4. At admission, use one server timestamp and the in-memory schedule for
   the reservation. Pin the rate, revision and applicable window through
   settlement. A stream admitted at 03:59 UTC on a regular Wednesday keeps
   peak rates after 04:00. A new call at 04:00 uses off-peak rates. Reconcile
   supplier timing differences separately without repricing the customer.
   No per-call fetch or wait for a catalog refresh.

## Provisioning and activation

**Built-in access.** Follow the [provider boundaries](../../../initiatives/gateway-access/design.md#provider-architecture)
and reuse existing operation checks. Spec 2 adds the OSS definitions for
[Grok, DeepSeek, Mistral and Meta Muse](../../../initiatives/gateway-access/design.md#provider-coverage).
This change (spec 3) publishes eligible managed deployments automatically
from the built-in definitions and the operator's approved supply. Customers need
no provider configuration, credentials or manual pricing. Reuse the cached
catalog for reference prices. Charge only the published managed rate pinned
at admission. A missing or unsupported rate must never become a free call.

**Share supplier capacity, grant access per workspace.** For approved
stateless operations, Wyrd sets up restricted inference credentials once per
supplier and environment. Signup creates no supplier resource. Confirming a
purchase grants authorized use of the prepared deployments entirely inside
Wyrd. See the [supplier setup guide](supplier-setup.md).

[CredentialAssignment](../../../../crates/wyrd/wyrd-gateway/src/snapshot.rs)
currently authorizes exactly one tenant. Keep that rule. Represent shared
capacity under operator control and give each workspace a revocable grant
binding the exact destination, model, operation, data policy, payer and rate.
A tenant cannot redirect a supplier credential or reuse it on another route.
Keep tenant-submitted [managed secrets](../../../../crates/wyrd-spec/src/gateway/credential.rs)
separate. Follow [stored-secret rules](../../../../architecture/wyrd-security-posture.md#stored-secrets)
and prepare credentials outside inference, with no per-call [Vault fetch](../../../../crates/wyrd/wyrd-gateway/src/credential.rs).

Check the request body as well as the route. Reject shared calls that create
or reference supplier-side state, including stored continuations, files,
batches and unisolated caches. Verify storage defaults and retention. Use a
dedicated scope when state or a contract requires it, or decline the operation.
Cap requests, tokens and spend for each workspace and the shared supplier
capacity so one workspace cannot consume the whole allowance.

**Cutover.** Existing workspaces stay on BYOK. Prepare the full authorized
set without exposing it. After confirmed funding, publish the coherent
grant, tariff, funding-source limits and access policy together through the
tenant snapshot. Configure the server-wide BYOK ceiling before activation.
A retry resumes activation without a second purchase. If activation fails
after payment, show the confirmed funds and pending access, block incomplete
routes and reconcile or refund. Withdrawal disables new managed admissions
without deleting BYOK or changing the payer on accepted calls.

## One purchase and one call

Illustrative USD amounts before tax using the [launch offer](#configurable-fees).

1. An administrator orders $100 of inference with a disclosed $5.50 fee. Pin
   workspace, actor, request identity, amount, fee, currency and terms before
   checkout. Only a matching $105.50 confirmation from the authority credits
   $100 once. A browser redirect cannot fund an account. Reconcile duplicate
   notices and interrupted commits through the existing operation lifecycle.
2. An authorized member selects a managed deployment. After normal permission,
   model and budget checks, hold the bounded maximum at the applicable managed
   rate. A $0.50 hold leaves $99.50 available and $0.50 pending. Refuse
   unpriced or unbounded work before dispatch. Do not use a stale tenant
   price, a disabled grant or a cheaper candidate's estimate.
3. Wyrd applies the pinned rate to provider-reported usage and calculates
   a $0.20 charge. Settle once and release $0.30. The balance is $99.80.
   Preserve exact amounts across sub-cent calls. Do not add a second fee
   or invoice the usage again at subscription renewal. Keep pending amounts visible until reconciled.
4. Keep [governance accounting](../../../../architecture/wyrd-design.md#gateway-pricing-and-status)
   for every chargeable supplier attempt. Charge customers only for verified
   service at the accepted rate. On interruption, charge only verified
   delivered usage at the pinned rate. A disconnect alone establishes
   neither the cost nor delivery.
   Wyrd absorbs failed retries and unprovable usage. Never convert a lost
   stream's full reservation into a customer debit. Keep a per-attempt usage record
   in Bifrost independent of optional capture. Match supplier request IDs
   when available. Shared supplier totals help reconcile overall costs but
   cannot justify charging a particular workspace.

## Credit enforcement and recovery

**One balance per workspace.** Extend [GatewayLedger](../../../../crates/wyrd/wyrd-server-gateway/src/ledger.rs)
and [GatewayUsage](../../../../crates/wyrd/wyrd-server-gateway/src/usage.rs).
Each server checks its latest view of the same balance and reserves the
maximum cost locally. Reuse background synchronization of absolute per-server
totals so retrying a write cannot double-charge. Separate temporary holds
from verified managed spend. Purchased credit survives monthly budget resets.
No per-server slices of customer credit and no new approval call during inference.

**Customer responsibility for verified overages.** Reject new managed calls
whose maximum charge exceeds the server's latest view of available credit
after holds. There is no intentional overdraft. The [existing quota contract](../../../../architecture/wyrd-design.md#gateway-quota-enforcement)
allows two servers to see the same last $1 and each authorize $0.80 before
they synchronize. If both calls settle at $0.80, charge $1.60 once in total.
Show −$0.60 and pause managed calls. A $10 credit purchase leaves $9.40.
Partial repayment leaves access paused until sufficient funds are available.
BYOK continues under its own policy.

Disclose the rule before purchase, show the amount owed and the usable
credit from a top-up before checkout, and notify the administrator on
exhaustion. Apply each verified debit and confirmed purchase once, even if
reports arrive out of order. Never charge a saved payment method without
authorization. No customer debit for a hold, an unverified estimate or a
shared supplier discrepancy.

[OpenAI](https://help.openai.com/en/articles/8264644-setting-up-and-managing-prepaid-api-billing)
and [Gemini](https://ai.google.dev/gemini-api/docs/billing#negative-balance)
both document delayed cutoff and deduction from the next purchase.
[OpenRouter](https://openrouter.ai/docs/api_reference/limits) documents
in-flight checks and a negative balance that must be cleared to resume.
Its exact in-flight limits are dynamic.

**After a crash.** Restore confirmed purchases and verified settlements.
Reconcile outstanding holds against surviving evidence. At SaaS launch,
release an unresolved hold after 24 hours of uncertainty. Disclose the
deadline and the evidence required for each operation. Restarting recovery
cannot extend the deadline. A hold alone can
never become a charge. [Unflushed records can be lost](../../../../architecture/operations/reliability-and-recovery.md#audit-history-failure-boundaries).
If an attempt cannot be verified, Wyrd bears the cost. Track possible loss
separately from confirmed loss. Do not count the same gap twice when later
supplier reports resolve it.

### When to pause managed calls

**Approved launch settings.** Configure these limits in the hosted
deployment. Keep commercial values outside the shared engine. Review after
one month using observed exposure, reconciliation time, collection rate
and interruptions to valid calls.

| Scope | Alert | Pause new managed calls | Resume |
|---|---|---|---|
| Workspace funds | Notify the administrator at exhaustion | Available credit is zero, negative or insufficient for the requested call | Automatically when holds settle or payment restores sufficient credit, subject to other active stops |
| Server accounting | — | Oldest pending spend update remains unwritten for 5 seconds | Writes catch up and recovery checks pass. Successful reads alone cannot clear this stop. |
| Workspace exposure | $2.50 | $5 | Operator clearance for that workspace |
| Provider pool exposure | $25 | $50 | Operator clearance for that pool |
| Total managed exposure | $50 | $100 | Operator clearance for managed inference across the deployment |

Alert operators at 50% of each exposure threshold. Pause at or above the
threshold. Count unpaid verified overages plus supplier costs that Wyrd
cannot substantiate or recover. Only dollars at risk count. Spending $100 of
prepaid credit on verified calls leaves exposure unchanged.
Use a conservative bound for uncertain costs. Exclude normal live holds.
Count each incident once per applicable scope. When a missing record becomes
a verified debit, replace its estimate. An unattributed discrepancy belongs
only to the affected pool and overall exposure. Never charge it to a tenant.

Carry outstanding exposure across restarts, top-ups and calendar boundaries.
Repayment reduces the debt. A payment alone cannot clear an investigation
stop. An authorized operator must reconcile or explicitly write off the
gap, verify that accounting is healthy and exposure is below the stop
threshold, and record clearance. Clearing one stop leaves others in force.
Managed stops do not block BYOK or override independent workspace restrictions.
Refuse unpriced or unbounded calls and account for
retries and fallbacks when estimating supplier exposure.

Persist stop decisions and recovery progress outside the failed process.
After an unclean restart, establish the last successful write and account
for the uncertain interval before serving managed traffic. Use per-call,
concurrency and spend-rate limits to estimate the maximum cost during that
gap. If the gap cannot be bounded, keep the affected scope paused. Treat
supplier spending limits as a backstop. Detection lag and active calls can
push losses above a stop threshold.

Sharing the balance avoids leaving funds idle on another server. It trades
exact simultaneous enforcement for simpler operations and
preserves [asynchronous recording](../../../../architecture/wyrd-design.md#recording-and-eventual-consistency).
Keep warm admission and settlement in memory, with no new PostgreSQL,
payment, remote secret or durable recording wait. Preserve [workspace recovery](../../../../architecture/operations/reliability-and-recovery.md#workspace-recovery-and-erasure).

## Protecting managed calls from BYOK traffic

**Decision.** Limit BYOK and managed traffic separately. A member who
exhausts BYOK concurrency gets a retryable HTTP 429. That member can still
explicitly call an authorized managed deployment if funds, managed limits
and shared policies allow it. Wyrd never retries a BYOK call on paid capacity.

Extend [gateway limits](../../../../crates/wyrd-spec/src/gateway/policy.rs)
and [in-memory admission](../../../../architecture/wyrd-design.md#gateway-quota-enforcement).
Today limits cover a workspace or principal and all calls, a deployment or a
model. The server derives the funding source from the authorized deployment
and keeps it through retries and settlement.

- Count requests per minute, tokens per minute and concurrent calls separately
  for BYOK and managed traffic in each workspace. Aggregate across members,
  keys and deployments so adding a key cannot increase the allowance.
  Operators set limits by tier. Existing explicit workspace-wide policies
  still cover both sources and can intentionally stop both.
- Only managed calls reserve Wyrd credits and use Wyrd's supplier quota.
  Apply contracted supplier limits across managed workspaces. Require permission
  to use a managed deployment even when the workspace has credit.
- Cap concurrent BYOK calls across workspaces on each gateway server to
  leave room for managed streams during a burst across many tenants. Hold
  concurrency until execution ends, including stream completion or cancellation.
  Reject excess calls before supplier dispatch without reserving credits.
  Keep the existing shared CPU and memory scheduling and approximate
  cross-server quotas. Credits buy usage without a throughput guarantee.

Size the local ceiling from simultaneous streams, stream duration, managed
latency and refusals at the contracted workload. A lower ceiling leaves more
room for managed calls but can reject BYOK while capacity sits idle. Avoid a
fixed percentage across deployments. [Cloudflare](https://developers.cloudflare.com/ai-gateway/reference/limits/)
excludes BYOK from its managed request limit. [LiteLLM](https://docs.litellm.ai/docs/proxy/rate_limits)
supports request and token limits plus per-key concurrency limits.

**Acceptance evidence.** Use SDK calls against a real Wyrd server. Hold
BYOK streams open across keys and deployments until one workspace hits its
limit. Separately fill the server limit across workspaces while each stays
below its own limit.
Verify the next BYOK request gets 429 with no upstream attempt or credit hold.
While saturated, complete authorized managed calls in the same workspace
and another workspace. Verify only those calls debit their respective
balances. Cancel a stream and verify BYOK admission recovers. Repeat with an
explicit all-traffic limit to prove neither source bypasses it.

## Acceptance evidence

- For every contracted route, compare the published rates and debits with
  independent supplier examples for each supported billing unit. For Flash
  and V4 Pro check both sides of each window, weekends, a weekday holiday,
  a date change and calendar expiry. Verify discovery, holds and settlement
  agree at the same instant. Replace the schedule during a stream and verify
  only new admissions see it. An incomplete refresh must preserve a valid
  revision. After expiry, verify zero upstream attempts and zero debits on
  the affected route while an independently priced route still works.
- Start a fresh workspace with no provider configuration. Fund it once,
  discover all four built-ins and call each through the real gateway.
  Verify the upstream destination, model, supplier price match and workspace
  debit. Test DeepSeek across a rate boundary with a stream in progress.
  A custom BYOK endpoint with the same name must retain its own credential,
  route and pricing. Verify no managed credential reaches it.
- Exercise the same OSS build with billing disabled, with the simulator
  and with an independently configured adapter. Confirm that setting prices
  alone never enables checkout. Compare the administrative API, UI, payment
  request and credited balance. No SaaS connection or private calculator
  is required for a self-hosted operator.
- Quote the same purchase on two tiers and a negotiated zero-fee agreement.
  Verify the minimum purchase, fee floor, percentage, half-cent rounding
  and refusal of incomplete terms. Change terms before reservation and after
  reservation. Only the first change invalidates the quote. Reconcile a
  duplicate notice under the original terms. Verify a changed markup prices
  only new managed calls and BYOK stays free at zero credit.
- Carry unused credit across renewal. Interrupt a stream and verify only
  delivered usage with evidence is billed. Check the unresolved hold just
  before and at 24 hours across a restart. Close the account and replay the
  refund confirmation. Verify one refund of the reconciled unused balance.
- Extend the [hosted journeys](../../../../crates/wyrd/wyrd-testing/tests/server_platform/platform_admin_e2e/tenant_policy/subscription.rs)
  with a real server, repository PostgreSQL and the existing billing simulator.
  Interrupt after payment and before commit, restart and replay. Verify one
  purchase, unchanged subscription dates and no grant on mismatch.
- Fund two workspaces on one provider credential. Check zero supplier
  provisioning calls during signup, funding and member addition. Revoke one
  grant and verify the other still works. Reject destination and price
  overrides and cross-workspace stored references before dispatch.
- With capture off, race two real SDK calls on separate replicas for the
  final $1. Verify both $0.80 attempts, a −$0.60 balance, refusal of the
  next managed call and $9.40 after a $10 top-up. Repeat with late and
  duplicate settlement across a budget period change. Verify the identical
  result and keep warm-path probes active.
- Interrupt streams repeatedly and crash after dispatch, before sync and
  after commit before acknowledgement. Block writes while reads succeed.
  Verify held funds recover, no unsupported debit appears, cumulative stops
  survive restarts and new funding, and BYOK continues. Verify controlled
  reopening and reconciliation of a supplier gap with no tenant identity.
  Test just below and at each alert and stop. A fully funded successful
  call must not count as loss. Prove a successful read cannot hide overdue
  writes. Cross two exposure thresholds, repay the debt and clear only
  one stop. The other must still prevent dispatch. Verify BYOK separately.
- Require the hosted adapter sandbox and live supplier evidence before
  commercial release. Missing prerequisites fail. Start with manual purchases.
  Defer automatic replenishment and cross-payer fallback.

## Commercial launch decisions

Before activating the approved offer, resolve these operational details.

| Area | Remaining work |
|---|---|
| Billing operations | Verify supplier costs, payment fees and expected losses against the launch offer. Document corrections and dispute handling. |
| Supplier and customer scope | Confirm exact models and operations across all required providers. Document [route locations and customer approval](supplier-setup.md#route-locations-and-approval) before launch. Confirm written distribution rights, usage exports and capacity for each supplier. |
| Capacity | Set tier limits for requests, tokens and concurrency by funding source, plus the per-server BYOK ceiling. Confirm per-call maximums and spend-rate limits against the contracted workload and supplier quotas. |
| Incident response | Assign alert recipients, outage coverage and authority to investigate and clear each financial stop. |

## Before specification approval

The existing architecture covers important parts of this design. Record
the following extensions at their owners before approving the spec.

- [Stored secrets](../../../../architecture/wyrd-security-posture.md#stored-secrets)
  covers protection of stored provider keys. Define who can operate shared
  supply and grant or revoke workspace access without transferring a secret
  or broadening a tenant credential's authority.
- [Hosted subscriptions](../../../../architecture/wyrd-design.md#hosted-subscriptions)
  covers checkout confirmation and replay. Distinguish one-time credit
  purchases, fees, balance corrections and verified negative balances from
  subscription renewal and allowance rules.
- [Gateway quotas](../../../../architecture/wyrd-design.md#gateway-quota-enforcement)
  and [pricing](../../../../architecture/wyrd-design.md#gateway-pricing-and-status)
  cover approximate admission, aggregates, analytics and budget prices.
  Define funding-source limits, supplier and customer rates, settlement and
  [recovery](../../../../architecture/operations/reliability-and-recovery.md#workspace-recovery-and-erasure)
  of confirmed balances and active stops. Preserve the existing loss boundary
  for unflushed usage. A restart must never silently clear a persisted stop.

The [compatibility roadmap](../../../initiatives/gateway-access/roadmap.md#p0-managed-access-and-compatibility)
has separate acceptance criteria. Include accurate prices and usage for
every enabled route from day one, even if optional cache controls or richer
discovery ship later. Design finalization grants no authority to implement,
purchase capacity or launch.
