# Wyrd UI architecture before shipping

Status: finalized

## Problem

The authenticated console currently coordinates remote state through React
Router SSR loaders and route-specific reconciliation. Its TypeScript UI
package constructs analytical SQL, joins and pagination. New pages must
understand those mechanics, and other clients must reconstruct query behavior.
The UI has not shipped; compatibility paths are unnecessary.

## Desired outcome

An engineer filters Verify or Observe, opens an execution and its trace, and
returns to the same investigation. Rust supplies authorized, typed results;
the browser owns navigation and presentation. Sign-out and detected identity
changes clear the prior session's cached data and Recent entries.

## Agreed direction

- Move query construction for Verify, Observe, Execution, Trace, Gateway,
  Home, Experiments and built-in Service charts to typed Rust
  HTTP endpoints, with contracts in `wyrd-spec`. Follow Browser RUM's product
  projection precedent over the existing Bifrost query service and Oracle.
- Build a React SPA with Vite. TanStack Router owns navigation, validated URL
  state and code splitting. TanStack Query owns remote state.
- Remove the production Node BFF. Rust serves the static console and owns
  cookie selection, authentication, authorization, Origin enforcement,
  expiry and revocation. Node remains a development and build tool.
- Retain structured search and optional bounded WHERE predicates, validated
  during execution in Rust. Full SQL remains available in `/query` and
  explicitly authored dashboards.
- Use the [approved type and color system](new_style/review.md#type-and-color)
  and [shell](new_style/shells/index.html). Inter, IBM Plex Mono, the 56px rail,
  208px initial sidebar, 48px header and 24px status bar define the console layout.
  Preserve Trace waterfall and graph behavior and dedicated sign-in compositions.
- Preserve `bifrost.query` and `verification.get_execution`.

### Surface decision

The maintainer agreed to HTTP endpoints plus UI consumption. Do not add
SDK methods, CLI commands or MCP tools automatically. HTTP already provides
headless access. Any additional projection needs a concrete caller journey.
The shared client transport change and administrator reset-code command
serve specific deployment and recovery journeys. Neither requires duplicating
the new product reads in every SDK.

Remove the [Node executor](../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/node.ts#L63),
its `wyrd-ai-ui/node` export and executor-only dependencies. The SPA uses
the shared tenant path builder and passes the Query cancellation signal
to browser fetch. Preserve refusal, cancellation and identity coverage
through the browser and authenticated HTTP journeys. The TypeScript SDK
remains available independently.

## End-to-end flow

Use TanStack Virtual for waterfall rows alongside Router and Query.
Validated URL state makes investigations shareable. Keep uncommitted edits
local. Derive the query key and request from the same committed inputs,
including identity and projection. Reset cursors on filter changes.

The URL names the tenant, investigation filters, time range and selected
record. A query function calls the same-origin typed Rust API with an abort
signal. Rust selects and verifies the session before dispatch to the
endpoint. The Rust owner authorizes the caller and population, validates
structured inputs and the optional predicate, executes canonical SQL through
the existing query service, and returns typed results and stable problems.
TanStack Query owns the remote result. Components render typed props.

Lists, charts and facets use the same authorized population and resolved
range. Preserve unfinished executions and distinguish lifecycle status from
recorded verdict. Cursors are bounded and tied to the query context. No
per-row reads, browser-side enumeration or inferred lineage replaces the
server projection. Execution detail continues to use delivered domain reads
where they already supply the required behavior.

Reuse the predicate parser in `query/floor.rs`, rather than calling the
standalone `validate_predicate` endpoint before each read. That endpoint
currently resolves table metadata; copying its whole service into the new
read would add unnecessary catalog work. Domain field allowlists and literal
binding belong beside the Rust query owners. Use the [predicate contract](#predicate-contract) and the field and resource bounds in each read contract.

### Agreed production runtime

The console serves signed-in developers in both self-hosted and SaaS
deployments. SEO carries no weight. Build the SPA with Node
and embed its versioned static files in `wyrd-server`, following
[OpenObserve](https://github.com/openobserve/openobserve/blob/main/src/web/src/lib.rs).
Official images run one server process without Node or bundled NGINX.
Rust listens directly for HTTP and gRPC. Hosted deployments terminate
TLS at the external gateway. Rust serves
the shell for known page routes and assets for both deployments. Existing
ingress can cache hashed assets. Keep API errors and callbacks out of the
SPA fallback. This choice is independent of the client router.

### Agreed TLS deployment options

Use loopback HTTP for local development. For a standalone VM, support
native TLS in Rust with operator-supplied certificates or an external
reverse proxy. For Kubernetes and SaaS, terminate public TLS at the gateway
or managed load balancer. Preserve [authenticated, encrypted upstream transport](../../../../architecture/operations/deployment-and-release.md#network-and-tls-boundaries).
Certificate issuance and renewal remain external. Rust loads certificates
at startup. Replace mounted credentials and restart the affected processes,
using rolling restarts where supported. A single native TLS instance can
briefly interrupt connections. Gateway certificate renewal alone requires
no Wyrd restart. Reuse existing loading facilities where applicable without
adding a certificate watcher. Keep Bifrost peer mTLS and its private
`wyrd-peer` identity independent of public and gateway-facing certificates.

### Agreed gateway-to-server security

For traffic crossing the network, the gateway verifies the backend's
identity and encrypts the connection. Use [Gateway API backend TLS](https://gateway-api.sigs.k8s.io/guides/user-guides/tls/)
or existing infrastructure that provides equivalent protection. A private
address alone does not protect bearer credentials after [TLS termination](https://www.rfc-editor.org/rfc/rfc6750.html#section-5.2).
Require neither a gateway client certificate nor a second layer of TLS
inside an already authenticated, encrypted transport. Keep tenant
authorization in Rust. No new gateway-specific certificate manager.

For a proxy and Wyrd on a single trusted host, allow a
loopback-only HTTP connection when the proxy is the sole public entry
point and local processes share the trust boundary. This exception does not
cover a Kubernetes Service, a Docker bridge or a private subnet.

With native TLS, Rust serves the SPA, HTTP API and native gRPC over one
HTTPS listener, normally public port 443. Negotiate HTTP/2 for gRPC and
dispatch gRPC requests by their protocol and content type. Ordinary HTTP
requests retain their existing route owners. Local loopback development
keeps HTTP on 8080 and gRPC on 50051. Behind a gateway, keep the two
upstream listeners private. Verify both HTTPS deployments with a browser
and an SDK using only the public URL and credentials.

### Agreed public browser origin

The operator sets `WYRD_PUBLIC_URL` at deployment time to the HTTPS
origin users visit. Local development defaults to `http://localhost:8080`.
Rust uses the configured origin for browser redirects, OAuth callbacks
and exact Origin checks. Forwarded headers cannot override it. Keep
trusted ingress configuration for client addresses. This follows
[OWASP's guidance](https://cheatsheetseries.owasp.org/cheatsheets/Cross-Site_Request_Forgery_Prevention_Cheat_Sheet.html).

With a custom domain, choose the hostname before provisioning and point
DNS at the gateway once its address is available. With a provider-assigned
HTTPS URL, obtain it first and set the environment value before enabling
sign-in. Reuse the same image in both deployments.

The installation guide should walk through local development, a self-hosted
custom domain, Kubernetes SaaS and a provider-assigned HTTPS URL. Show
when to set `WYRD_PUBLIC_URL`, how DNS and TLS connect the browser to
the gateway, and when to restart Wyrd after changing the setting.
Distinguish this server setting from the SDK's `WYRD_SERVER_URL`.

### Agreed SDK endpoint default

Both hosting models use one SDK package,
one HTTP base URL per deployment and a workspace credential. A developer
uses `WYRD_SERVER_URL=https://wyrd.example.com` and `WYRD_API_KEY` whether
the host serves one organization or many. Rust derives tenant and principal
from the credential at token exchange. Use the shared tenant paths below.
Browser workspace links do not become SDK base URLs.

Change [grpc_endpoint_for](../../../../crates/shared/wyrd-client/src/transport/config.rs#L25)
once for Rust, Python and TypeScript. With no gRPC override, derive the
HTTPS origin of the effective server URL, including a custom port when
present. Drop path, query and fragment. Plain HTTP retains port 50051.

| Server URL | Derived gRPC endpoint |
|---|---|
| `https://wyrd.example.com` | `https://wyrd.example.com` (443) |
| `https://wyrd.example.com:8443/base` | `https://wyrd.example.com:8443` |
| `http://localhost:8080` | `http://localhost:50051` |

Preserve [ClientConfig precedence](../../../../crates/shared/wyrd-client/src/config.rs#L158)
for explicit gRPC addresses. A constructor argument wins over saved
`[client].grpc_url`, then `WYRD_GRPC_URL`, then derivation. Existing HTTPS
deployments with a separate listener must configure its address explicitly.
Do not probe or retry an alternative port. SDK authentication stays unchanged.

Update the Rust, Python and TypeScript tests that currently expect HTTPS
to imply 50051, SDK reference text and the Bifrost connection guide. Check
default and custom HTTPS ports, HTTP and overrides at the shared owner.
Prove each SDK can append and query through the same public HTTPS origin
with only the server URL and credentials.

For hosted deployments,
recommend one public hostname on 443 with a gateway that supports native
gRPC over HTTP/2 and ordinary HTTPS together. Keep upstream ports 8080
and 50051. Verify streaming, trailers and cancellation through that gateway.
[Argo CD documents this pattern and controller limitations](https://argo-cd.readthedocs.io/en/stable/operator-manual/ingress/).
If the gateway needs separate hosts, use a gRPC hostname on 443.

### Agreed workspace and product API paths

Treat the tenant as the parent
of tenant-owned resources. Use a required TanStack Router path parameter
such as `/t/$tenantKey/verify` and one canonical API path for all callers,
for example `/v1/tenants/acme/cards`. Filters and cursors belong in search
parameters for GET lists. Complex typed search requests can keep a POST
body. Do not duplicate the resource under a browser-only prefix.
[Google AIP-132](https://google.aip.dev/132) describes this parent/collection
pattern. It is a design convention, not a universal tenancy standard.

[TanStack Router](https://tanstack.com/router/latest/docs/framework/react/guide/path-params)
types the page path. [Query keys](https://tanstack.com/query/latest/docs/framework/react/guides/query-keys)
include the resolved tenant, viewer and request inputs. Neither
library dictates the HTTP URL or selects a cookie. Rust checks the requested
tenant against authenticated authority. A path never grants access.

Replace existing tenant product paths in one pre-v1 cutover, including
OpenAPI, SDKs, CLI, the browser, documentation and real journeys.
Remove unscoped equivalents. Preserve authentication bootstrap, the separate
platform plane and the contracts of external protocols such as OTLP and
provider-compatible gateway calls. Use the router and generated API inventory to verify the cutover. Keep bootstrap, platform and protocol routes out of the tenant product rewrite.
For cookie calls Rust selects exactly one matching tenant cookie and verifies
the resolved tenant against the path. Reject mismatches without fallback.
Retain bearer precedence, exact Origin enforcement and separate enumeration.

#### Agreed SDK tenant discovery

[TokenResponse](../../../../crates/wyrd-spec/src/auth/token.rs#L113) currently
lacks the route key. Return the server-resolved tenant slug with successful
tenant token grants and refreshes. This is a Wyrd field on the
[OAuth token response](https://www.rfc-editor.org/rfc/rfc6749#section-5.1).
The shared client keeps it with the token and builds paths without another
request. Saved logins already carry the key. Reject conflicting selections.
A caller supplying only an already-issued access token skips token exchange.
Use the existing explicit tenant setting when present. Otherwise resolve
the key once through an authenticated identity read for that credential.
Share concurrent discovery in the client and discard the result on credential
or origin change. Failed discovery must never guess a tenant or inspect token
internals. Budget one HTTP request in one additional wave on this path only.
The read must work before a tenant path is known, for human and service
credentials within their existing audience. The existing
[`CurrentUserProfile`](../../../../crates/wyrd-spec/src/auth/tenant_principals.rs#L196)
is human-only. The authentication owner resolves the verified tenant ID
through the existing tenant directory. Allow one directory statement beyond
authentication and zero Bifrost reads. Explicit tenant selection and token
responses carrying the key add no discovery requests.

The common convention in the systems examined is explicit request scope.
The transport varies. [OpenObserve's router](https://github.com/openobserve/openobserve/blob/main/web/src/router/index.ts#L168)
reads `org_identifier` from the page URL. Its [search client](https://github.com/openobserve/openobserve/blob/main/web/src/services/search.ts#L88)
puts the organization in the [Rust API path](https://github.com/openobserve/openobserve/blob/main/src/api/http/src/handler/http/router/mod.rs#L2409).
[Sentry issues](https://docs.sentry.io/api/events/list-an-organizations-issues/)
also name the organization in the path. [PostHog queries](https://posthog.com/docs/api/queries)
name a project, a narrower scope. [Grafana's client](https://github.com/grafana/grafana/blob/main/public/app/core/services/backend_srv.ts#L304)
sends an organization header. Its [server](https://github.com/grafana/grafana/blob/main/pkg/services/authn/authnimpl/service.go#L498)
also accepts an [organization query parameter](https://github.com/grafana/grafana/blob/main/pkg/services/authn/authnimpl/service.go#L498).
These are routing precedents.
They do not establish identical session or cross-tab guarantees.

Keep the tenant in each tab's URL. Never switch a shared current
tenant on navigation. A login change for one tenant invalidates that tenant's
tabs, leaving tabs for other tenants alone. Test concurrent reads, downloads
and logout with distinct principals across two tabs and a mismatched cookie.

Inventory all current actions, callbacks, downloads and
server-only SDK calls before cutover. Follow the [deployment contract](../../../../architecture/operations/deployment-and-release.md#L320)
for official images, direct Rust listeners, release bundles and native startup.
Prove both deployment paths work without Node or bundled NGINX, including two
tenants in separate tabs, wrong selections, sign-out and restored deep links.

### Agreed HTTP caching and deployment updates

Follow [OpenObserve's static asset policy](https://github.com/openobserve/openobserve/blob/40aa20f7d9c2899461b9bd8ca9115968ac7f742a/src/web/src/ui.rs#L47-L58).
Serve the anonymous HTML shell on every page route with `Cache-Control: no-cache`
so browsers revalidate it. Serve content-hashed scripts, styles and fonts
with `public, max-age=31536000, immutable`. Keep session metadata and
authenticated API responses `private, no-store`. TanStack Query's in-memory
cache remains separate.

Use [Vite's preload error event](https://vite.dev/guide/build.html#load-error-handling)
when a lazy module fails to load. Offer reload at the current URL and
keep unsaved work available until the user chooses to reload. Avoid
automatic reload loops, version polling and service workers. Test an
open tab across a deployment with a missing chunk and an unsaved query.
Check that missing assets return 404 and deep links revalidate the shell.

### Agreed session startup

On cold entry, start one selected-tenant session read alongside the route
module download. Once identity is established, start independent page reads
in parallel. Navigation inside that live context reuses it. Page reads go straight
to Rust without a session metadata preflight. Rust authenticates every request. This
pays one initial browser dependency wave while avoiding repeated metadata
lookups and a custom combined bootstrap/page protocol. Measure cold startup
before introducing such a protocol.

[Sentry's SPA entry](https://github.com/getsentry/sentry/blob/master/static/app/index.tsx)
starts importing application code while awaiting its HTTP configuration.
[Auth0's React guidance](https://support.auth0.com/center/s/article/How-to-Automatically-Redirect-Unauthenticated-Users-with-the-Auth0-React-SDK)
checks the session at startup and gates protected routes.
[Grafana](https://github.com/grafana/grafana/blob/main/public/views/index.html#L290)
instead embeds the user in server-generated HTML. Wyrd's static shell favors
the separate request. Only identity-dependent work should wait for it, following
[TanStack's waterfall guidance](https://tanstack.com/query/latest/docs/framework/react/guides/request-waterfalls).
These examples establish precedent, not a measured Wyrd latency advantage.

### Agreed identity lifecycle following OpenObserve

Reuse [Rust session resolution](../../../../crates/wyrd/wyrd-auth/src/browser_sessions.rs#L297)
and existing authorization on every request. Keep the authenticated
parent route. Follow [OpenObserve's query defaults](https://github.com/openobserve/openobserve/blob/c534d9b44a/web/src/composables/query/queryClient.ts#L115-L130)
by disabling automatic refetch on focus and reconnect. No extra permission
probe, fingerprint or session generation. Live retains its refresh schedule.

On login, logout, tenant or viewer change, hide the prior view, cancel
pending reads, clear and discard the QueryClient and clear prior Recent
entries separately. Keep query results in memory only. A confirmed expired
session ends the local session. A resource refusal removes the affected
result and shows the denial without signing out. Preserve cross-tab session
change notifications and checks before revealing restored pages.

This decision supersedes the earlier generation and focus requirements.
A missed same-user login notification or a silent scope reduction can
leave older data visible. The current [session view](../../../../crates/wyrd-spec/src/auth/browser.rs#L391)
cannot distinguish those cases reliably. Rust checks access on the next
request. Immediate withdrawal of displayed results is not guaranteed.

### Agreed query freshness

Use TanStack Query's `staleTime` following [OpenObserve's tiers](https://github.com/openobserve/openobserve/blob/c534d9b44a/web/src/composables/query/cachePolicy.ts#L27-L40).
Active execution and job progress reads stay fresh for one minute.
Verify result searches, traces, spans, logs and metrics stay fresh for
five minutes. Dashboard definitions and settings stay fresh for one hour.
Immutable application configuration stays fresh for the session.
Reuse fresh cached results on return and refresh stale ones in the
background. Expiration alone does not trigger a request. Manual refresh
bypasses freshness and successful mutations invalidate affected queries.
Live mode retains its separate ten-second schedule.

### Agreed inactive cache retention

Use TanStack Query's native `gcTime` with the [five-minute default](https://tanstack.com/query/latest/docs/framework/react/guides/important-defaults)
for inactive analytical results, one hour for dashboard definitions and
settings, and the lifetime of the session client for immutable configuration.
An entry must still be in memory to reuse it. Session disposal overrides
all retention periods. Do not persist query results or add an eviction layer.

### Agreed request retries

Use TanStack Query's built-in backoff for at most two retries after a
transient read failure. Never automatically retry mutations, cancelled
requests, invalid queries, authentication failures or permission refusals.
Offer manual retry after transient failures exhaust the budget. Classify
typed searches by read semantics even when transported by POST. Count
retry attempts separately from successful-path read budgets.
[OpenObserve](https://github.com/openobserve/openobserve/blob/c534d9b44a/web/src/composables/query/queryClient.ts#L115-L131)
uses this retry count and disables mutation retries.

Carry cancellation through browser fetch and
the Rust query stream; dropping the existing query stream already owns Oracle
cancellation and cleanup (`src/query/service.rs`). Do not assume unmounting a
component alone cancels underlying work.

### Session cache precedents

[OpenObserve logout](https://github.com/openobserve/openobserve/blob/c534d9b44a/web/src/stores/index.ts#L463-L471)
[clears TanStack Query and persisted entries](https://github.com/openobserve/openobserve/blob/c534d9b44a/web/src/composables/query/queryClient.ts#L134-L181).
An organization switch preserves organization-keyed memory entries.
Wyrd requires full disposal on tenant change.
[Sentry uses TanStack React Query](https://github.com/getsentry/sentry/blob/834f970a1ffd133ad0ec3f37b0a00ef7712ca3b1/static/app/appQueryClient.tsx#L1-L17).
Its [default logout](https://github.com/getsentry/sentry/blob/834f970a1ffd133ad0ec3f37b0a00ef7712ca3b1/static/app/actionCreators/account.tsx#L52-L71)
ends the server session and navigates away, discarding the current page's
in-memory client. Neither reviewed path establishes detection of a silent
scope reduction or a missed same-user login in another tab.

## Agreed independent analytical reads

Verify and Observe use selective retrieval. Callers independently select
named time series and facet fields from definitions owned by Rust. Load
the page and visible charts in parallel. Request facet values and counts
when a filter opens. Cancel an unused in-flight facet read on collapse.
Batch selections that share filters and refresh together. Include the
requested selection in each TanStack Query cache key. Separate paginated
search, time series and aggregate statistics, and on-demand field values.
Reuse field values for autocomplete. Exact route counts follow domain needs.

[Sentry Explore tables](https://docs.sentry.io/api/explore/query-explore-events-in-table-format/)
and [time series](https://docs.sentry.io/api/explore/query-explore-events-in-timeseries-format/)
use separate operations. [OpenObserve field values](https://openobserve.ai/docs/reference/api/search/value/)
can return counts for several fields independently of paged search.
[OpenObserve's trace sidebar](https://github.com/openobserve/openobserve/blob/main/web/src/components/common/fieldPanel/useTracesFieldSource.ts#L423-L442)
starts fetching values on expansion and cancels the stream on collapse.
[Grafana's data source API](https://grafana.com/docs/grafana/latest/developer-resources/api-reference/http-api/api-legacy/data_source/)
can batch several queries in one request. These examples support independent
reads and selective batching. There is no standard endpoint count.

Keep the execution page and population summaries independently usable.
Start [parallel queries](https://tanstack.com/query/latest/docs/framework/react/guides/parallel-queries)
after session resolution. Share one Rust definition of the authorized
population, absolute window and predicate. The page key additionally includes
order, grouping and cursor. The summary covers charts and statistics
before pagination. Field values apply the facet rule below.
A page change reads rows alone. Opening
a facet requests only that facet. A slow or failed summary leaves matching
rows usable and reports unavailable sections. Never show stale counts under
new filters. This preserves the interaction described by
[the current Verify loader](../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/tenant-verify.tsx#L64).
Budget one authentication check per request. The two-request case
applies when every facet is closed.

### Verify read contract and budgets

Use typed POST bodies under the tenant route. Share absolute `from` and
`to`, structured filters and optional `where_sql`. Rust applies them to
one authorized record per execution, including unfinished executions.
Preserve the selected result identity and nullable verdict. Never
substitute a more recent result. Each operation validates independently.

- Search accepts grouping, sort, limit and opaque cursor. Return typed
  execution rows or groups and an optional continuation matching the
  [RUM page convention](../../../../crates/wyrd-spec/src/rum.rs#L877).
  Use the existing 50-row default and one extra row to detect continuation.
  Derive totals from the summary when available. No separate count query.
- Summary accepts requested series and returns the resolved interval,
  verdict counts and ranked Verifier counts with independent section
  errors. Resolve displayed Verifier UIDs in one server-side batch using
  the existing Card lookup owner. Unresolved UIDs remain unlinked.
- Values accepts requested fields and bounded value search and returns
  counts and continuation per field. Preserve section failures. The
  [default open fields](../../../../crates/wyrd/wyrd-server/wyrd-ui/app/lib/verify-host.ts#L17)
  are status and verdict. Batch them in one request.

| Interaction | HTTP requests | Browser waves | Bifrost statements |
|---|---:|---:|---:|
| Open Verify with both default facets | 3 | 1 | ≤5 |
| Open with facets closed | 2 | 1 | ≤3 |
| Page, sort or regroup with unchanged filters | 1 | 1 | ≤1 |
| Open one uncached facet | 1 | 1 | ≤1 |
| Close a facet | 0 | 0 | 0 |

Targets assume an established session and successful uncached reads.
Cold start adds one session request in a preceding wave. The five reads
are one page, two series and two facets, within the five-statement ceiling.
Count Bifrost statements and waves at 1 and 50 rows. Use StatementCapture
to verify zero additional warm catalog queries. Account separately for
authorization and optional batched Card label resolution. These are
design targets, not measurements of the new Rust endpoints.

### Observe, Execution and Trace contracts and budgets

[Backend read contracts](backend-reads.md) covers these three journeys,
including statement ceilings, dependency waves and the evidence needed
to confirm them. The existing loaders identify user needs and costs.
The new API does not reproduce their request boundaries.

### Agreed progressive execution detail

Open the exact execution with `verification.get_execution`. Render status,
verdict and requirements immediately. Fetch the Verifier definition once
identified and start independent visible reads in parallel. Read inputs,
outputs, drift evidence and the trace when selected. Load invocation
history on demand or for active progress. Honor deep links on first load.
Keep the inspected selection and viewport stable as evidence arrives.
Reuse the [existing operations](../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/execution.ts#L220)
and move remaining frontend SQL to typed Rust reads. No combined execution
endpoint is needed.

### Agreed execution and judgment links

Link to an execution by execution ID. When sharing a specific judgment,
also pin its `result_id` in the URL and query key. Return the selected
result ID from the existing Rust execution owner. Check current access
and verify the requested execution and result against [Bifrost's retained
selection](../../../../architecture/wyrd-design.md#L2754) before serving
status or details. A matching execution ID alone cannot establish that
a result was selected. Never substitute a newer or abandoned result.
Reuse existing IDs and storage. [Sentry's event API](https://docs.sentry.io/api/events/retrieve-an-issue-event/)
also distinguishes a specific event from a relative selection.

### Agreed execution polling

While the execution detail is visible, use TanStack Query's
`refetchInterval` to refresh `verification.get_execution` every five
seconds for queued and running work and every 30 seconds while waiting
for approval or evidence. Use the recorded execution state. Refresh
immediately after an approval or cancellation. Pause in hidden tabs and stop on
departure or a terminal outcome. Refresh only relevant visible progress
and retain manual refresh, the selected requirement, expanded sections
and graph position. [OpenObserve](https://github.com/openobserve/openobserve/blob/c534d9b44a/web/src/composables/useAlertForm.ts#L819)
uses a status-dependent interval for active training.

### Agreed execution actions

Preserve [Wyrd's approval and cancellation rules](../../../inactive/verification-workflow-ui/spec.md#L212)
through TanStack Query mutations. Disable duplicate submission while
pending. Show success only after server confirmation. Refresh affected
queries and preserve the recorded outcome if another action won the race.
If the response is lost, read back the exact approval occurrence or
execution. If readback fails, show the outcome as unknown. Never resubmit
automatically or transfer a decision to a newer occurrence.

### Logfire precedent for search and aggregates

[Logfire Live](https://pydantic.dev/docs/logfire/observe/live/) lets the
reader type the predicate after a fixed `SELECT * FROM records WHERE`.
It offers schema hints, autocomplete and clause suggestions. The timeline
counts matching spans. Separate visibility controls affect displayed rows
only. The [SQL reference](https://pydantic.dev/docs/logfire/reference/sql/)
describes DataFusion and JSON operators, but does not define a complete
Live predicate grammar. [Workbench](https://pydantic.dev/docs/logfire/observe/explore/)
and the [Query API](https://pydantic.dev/docs/logfire/manage/query-api/)
explicitly support full SQL. This evidence does not establish unrestricted
Live expressions or a particular private aggregation API.

For Wyrd, keep predicate authoring independent of aggregation selection.
The same applied WHERE and structured filters constrain lists and charts
before pagination. A caller choosing which series to fetch does not change
the matching population.

### Agreed multi-select facets

For Verify and Observe, combine selections within a field with OR and
across fields with AND. Apply the user's entire WHERE with AND. When
counting available values for one facet, omit only that field's structured
selection. Keep authorization, time range, all other fields and the full
WHERE, including predicates on the same field. This follows
[disjunctive faceting](https://www.algolia.com/doc/guides/managing-results/refine-results/faceting).
For example, selecting checkout and errors should still show payments
errors as an option.

For searchable facets, show the ten most frequent values initially.
Keep selections visible even when they fall outside the current results.
Debounce server-side value search by 300 ms, cancel superseded reads via
TanStack Query and page additional values with a cursor. Verify that a
late response cannot replace newer matches or clear a selection.
[OpenObserve's trace filters](https://github.com/openobserve/openobserve/blob/c534d9b44a/web/src/components/common/fieldPanel/useTracesFieldSource.ts#L445-L470)
support value search and incremental loading. The limits are Wyrd defaults.

### Agreed field controls

React defines the controls for known fields in TypeScript. Rust owns
the typed wire contracts and validates supported operations per field.
Fetch filter values and discover custom attributes at runtime through
authorized APIs. Predefined controls need no metadata request or generated
UI configuration. [Sentry Explore](https://github.com/getsentry/sentry/blob/master/static/app/views/explore/hooks/useTraceItemAttributes.tsx#L87-L180)
combines predefined fields with fetched attributes.

Render searchable multi-select facets for service, model,
operation, verdict and status, exact lookup for trace, span and execution
IDs, numeric ranges for duration, latency and token count, a time picker
for timestamps and WHERE expressions for JSON attributes. Never request
top values for identifiers or timestamps. [OpenObserve's trace fields](https://github.com/openobserve/openobserve/blob/c534d9b44a/web/src/components/common/fieldPanel/useTracesFieldSource.ts#L48-L56)
follow the same exclusion. Rust enforces the operations on every read.

### Agreed custom attribute discovery

When search opens, request authorized attribute names and observed types
for the current tenant, dataset and time range. Support name search and
suggest operators by type. Scope TanStack Query entries to the current
identity, dataset, window and search term. Clear suggestions on scope
changes. [Sentry's attribute queries](https://github.com/getsentry/sentry/blob/master/static/app/views/explore/utils/traceItemAttributeKeysOptions.tsx#L54-L86)
similarly include scope, time and name search. Suggestions are advisory.
Allow a manually entered expression even when discovery misses a key or
fails. Rust still authorizes and validates the expression during the read.

Preserve native [OpenTelemetry attribute types](https://opentelemetry.io/docs/specs/otel/common/).
When a key appears as both a number and a string, report both observed
types. Bifrost owns comparison and conversion semantics. The browser
must not coerce values or infer a single type from a sample. Verify that
typed search and equivalent Workbench expressions agree for mixed values.

### Agreed SQL editor

Lazy-load one Monaco integration. Verify and Observe use a compact WHERE
editor [stacked below the scope controls](notes.md#styling-review--2026-12-17).
It grows from one to four visible lines, then scrolls internally unless
the user expands it further. Workbench and authored dashboard queries use full SQL. Share
highlighting, completion, keyboard shortcuts and inline error presentation.
Only suggest syntax supported by the active surface. Rust validates the
submitted expression or query. Check that routes without editors do not
download Monaco and that the editor works with the deployed worker assets.
[OpenObserve](https://github.com/openobserve/openobserve/blob/c534d9b44a/web/src/components/QueryEditor.vue)
and [Grafana](https://github.com/grafana/grafana/blob/main/packages/grafana-ui/src/components/Monaco/CodeEditor.tsx)
both use Monaco.

### Agreed value autocomplete

When the cursor reaches a value position, reuse the authorized facet value
read and TanStack Query cache for eligible string attributes. Apply the
same bounds, debounce and cancellation rules. Suggest boolean literals
locally. Leave numbers and unique identifiers to manual entry. Do not
preload values or run the draft as a search. [OpenObserve](https://github.com/openobserve/openobserve/blob/c534d9b44a/web/src/composables/useSuggestions.ts#L208-L287)
combines cached and fetched values. [Sentry](https://github.com/getsentry/sentry/blob/master/static/app/views/explore/hooks/useGetTraceItemAttributeValues.tsx#L55-L107)
skips remote numeric and boolean suggestions.

### Predicate contract

Reuse [MAX_PREDICATE_BYTES](../../../../crates/wyrd-spec/src/vala/api.rs#L1041)
and the [Rust expression parser](../../../../crates/wyrd/wyrd-server/src/query/floor.rs#L252).
Check the raw UTF-8 length before trimming. Blank means no predicate.
Accept one boolean expression with parentheses, boolean logic, comparisons,
null and truth checks, literal IN lists, BETWEEN, LIKE and ILIKE. Extend
the existing validator for the agreed JSON access and scalar functions
below. Reject comments, supplied placeholders, statements, subqueries,
unknown fields and trailing syntax. Never trust editor validation.

Validate each typed request before analytical execution. Preserve
`WYRD_VALA_400_QUERY_INVALID_SQL` for malformed predicates and existing
authorization errors for access refusals. No validation round trip.
Test valid input at 8,192 bytes and refusal at 8,193, including multibyte
text. Verify rejected expressions issue zero analytical statements and
never fall back to unfiltered results.

### Agreed JSON attributes and scalar functions

[Logfire SQL](https://pydantic.dev/docs/logfire/reference/sql/) documents
`attributes->>'nested'->>'key'`, `ILIKE` and `array_has(tags, 'prod')`.
The last example tests a tag array. It does not establish support for
arbitrary JSON arrays in Live.

[OpenObserve flattens span attributes](https://openobserve.ai/docs/user-guide/account-administration/management/sensitive-data-redaction/)
into top-level fields. Its [SQL reference](https://openobserve.ai/docs/reference/sql-reference/)
shows `spath(field, 'nested.value')` for stringified JSON and predicates
using `str_match_ignore_case`, `re_match` and `re_not_match`.
The [trace API](https://openobserve.ai/docs/reference/api/traces/trace-search-api/)
takes a filter. Its [validator](https://github.com/openobserve/openobserve/blob/main/src/config/src/utils/sql/where_fragment.rs)
checks SQL syntax without enumerating functions. That does not establish
which functions execute on trace streams.

For Wyrd's structured span attributes, support literal key access
and nested paths on fields the reader may inspect. Distinguish the single
OpenTelemetry key `http.method` from two keys `http` and `method`.
Reuse Bifrost's existing allowlist for applicable scalar functions such
as `lower` and `regexp_like`. Keep one function policy. Rust validates
the bounded predicate, authorized domain fields, argument types and boolean
result during the read. Aggregates and window functions stay outside the
predicate. Test missing keys, nulls, type mismatches and denied fields
across rows, facets and counts.

### Agreed trace matching

Evaluate the predicate on each authorized span. All conjuncts must hold
on the same span, as in [Tempo's single spanset](https://grafana.com/docs/tempo/latest/traceql/construct-traceql-queries/).
Spans lists matching spans only. Traces lists each matching trace once
and summarizes all its available authorized spans. Trace detail shows
the full waterfall and highlights matches. Verify with two matches among
50 spans and a trace whose spans satisfy separate conjuncts only.

[OpenObserve](https://github.com/openobserve/openobserve/blob/c534d9b44a/src/api/search/src/traces/list/query.rs#L87-L119)
can widen the summary window for selected trace IDs in bulk.

Qualify spans by start time in the half-open interval `[from, to)`.
A span that only overlaps the window cannot qualify a trace on its own.
One matching span in range qualifies the trace even when its root started
earlier. Include available authorized spans outside the search window in
the summary and waterfall. Highlight only qualifying matches. Verify
that a span starting exactly at a shared boundary matches only the later
window.

### Agreed large trace handling

Replace the 10,000-span refusal with pages of up to 10,000 authorized
span summaries. Rust orders by start time and span ID and returns an
opaque continuation cursor. Follow [OpenObserve's paging pattern](https://github.com/openobserve/openobserve/blob/c534d9b44a/src/api/search/src/traces/details.rs#L44-L74)
and [explicit Load More interaction](https://github.com/openobserve/openobserve/blob/c534d9b44a/web/src/plugins/traces/TraceDetails.vue#L786-L815).
Use TanStack Query's `useInfiniteQuery` and TanStack Virtual for waterfall
rows. Preserve the waterfall and graph designs. Label partial views while
pages remain and never present loaded-page totals as whole-trace totals.
Keep loaded evidence visible if a later page fails. Verify tied start
times across the page boundary, no skipped or repeated spans on a stable
trace and correct links when children and parents arrive separately.

### Agreed span deep links

[OpenObserve](https://github.com/openobserve/openobserve/blob/c534d9b44a/web/src/plugins/traces/TraceDetails.vue#L3297-L3318)
checks the loaded span map and clears an absent selection. A partial
page cannot establish absence. [Sentry's experimental trace item API](https://docs.sentry.io/api/explore/retrieve-a-trace-item/)
supports individual retrieval by trace and span ID. This establishes
an API precedent, not a universal waterfall interaction.

For a URL selecting a span, reuse [Wyrd's exact lookup](../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts#L2157)
through its typed Rust projection alongside the first waterfall page.
Show authorized detail independently. Retain selection while subsequent
pages load and distinguish an unloaded row from an unsuccessful lookup.
Verify with a selected span on a later page and no intervening page reads.

### Agreed time zones

Default to browser local time, persist the viewer's local or UTC choice
and label the picker. Interpret calendar selections in the displayed zone
and resolve both boundaries independently to UTC instants. A local day
can span 23 or 25 hours. Send absolute bounds to Rust and keep them in
shared links. Use the same display preference for logs, traces, tables
and chart labels. Changing display zone alone preserves the applied
instants and fixed-duration buckets without a new Bifrost read.

Reuse [Bifrost's time column](../../../../architecture/bifrost-design.md#L124)
and [timestamp types](../../../../architecture/bifrost-design.md#L749).
Filter directly on the UTC time column with half-open bounds. Leave
naive wall-clock values and explicit writer-local fields intact. Test
equivalent offsets, daylight saving transitions and a shared range opened
in two zones. No storage change is needed.

### Agreed automatic chart intervals

Rust resolves the selected range to a human-readable interval targeting
approximately 120 buckets. Return the resolved interval with the series.
Use the same calculation across Verify and Observe so related charts
align. Recompute when the range changes, including zoom. The target is a
Wyrd default. [OpenObserve](https://github.com/openobserve/openobserve/blob/c534d9b44a/src/search/src/sql/visitor/histogram_interval.rs#L90-L119)
chooses intervals in Rust and [Elasticsearch](https://www.elastic.co/docs/reference/aggregations/search-aggregations-bucket-autodatehistogram-aggregation)
supports a target bucket count.

### Agreed chart zoom

On Verify and Observe, commit a horizontal drag on release as one new
absolute page range, following [Grafana](https://grafana.com/docs/grafana/latest/visualizations/dashboards/use-dashboards/).
Pause Live, preserve applied filters, reset pagination, update the picker
and URL and refresh rows, visible charts and open facets. Back restores
the prior window. Waterfall zoom remains local to the selected trace
and never changes the page range.

### Agreed empty buckets

For successful reads Rust returns zero for empty execution, span and error
counts. Return null for latency averages and percentiles without samples
and for rates without a denominator. Render null as a gap. A failed or
unavailable query shows an explicit error and never synthesizes zeros.
Verify that executions with no errors show zero errors and that no
executions yield no success rate.

### Agreed trace histogram

Count matching spans by start time, following [Logfire Live](https://pydantic.dev/docs/logfire/observe/live/).
Show distinct matching traces and matching spans across the full search
window in the results summary. A trace with matches in two buckets counts
once in the trace total. Each matching span contributes to its own bucket.
Spans fetched only for waterfall context contribute to neither count.

### Agreed Observe ordering

Traces and Spans default to newest start first and also support duration.
Logs default to newest timestamp first. Allow both directions on each
supported field and persist the selection in the URL. Rust orders the
entire matching population before pagination, breaking ties by stable ID.
[OpenObserve's trace sort](https://github.com/openobserve/openobserve/blob/c534d9b44a/src/api/search/src/traces/list/plan.rs#L240-L278)
provides the precedent for start time and duration.

### Agreed investigation links

TanStack Router search parameters carry applied investigation state,
including the WHERE expression, filters, range, ordering and selection.
Keep the tenant in the route. Reload and Back restore this state. Only
explicit Share creates a server-generated short link. Freeze the displayed
window as absolute UTC bounds so recipients investigate the same period.
Follow [OpenObserve's trace URL handling](https://github.com/openobserve/openobserve/blob/c534d9b44a/web/src/composables/useTraces.ts#L424-L445)
and [Share action](https://github.com/openobserve/openobserve/blob/c534d9b44a/web/src/components/common/ShareButton.vue#L244-L275).

The link identifies tenant-scoped investigation state. It carries no
credentials or result snapshot and grants no access. Rust authorizes
resolution and each data read for the recipient. Treat query text as
potentially sensitive in request logging. Verify a different viewer,
wrong tenant, expired link and a long encoded filter through ingress.
Do not silently drop filters or open an unfiltered view on failure.

Short links expire after 30 days by default, configurable per deployment,
following [OpenObserve's retention setting](https://github.com/openobserve/openobserve/blob/c534d9b44a/src/config/src/config/mod.rs#L3507-L3508).
Require authentication. Reject expired links at resolution even before
physical cleanup. Reuse Wyrd's background maintenance infrastructure for
automatic removal. The [auth maintenance worker](../../../../crates/wyrd/wyrd-server/src/components/auth/state.rs#L233)
is a scheduling precedent. Register a short-link maintenance worker with
the existing server lifecycle. Follow [OpenObserve's periodic batch cleanup](https://github.com/openobserve/openobserve/blob/40aa20f7d9c2899461b9bd8ca9115968ac7f742a/src/db/src/short_url.rs#L120-L162).
Delete expired metadata in bounded batches safely across replicas and
stop on server shutdown. No external scheduler is required.
Verify the default, a configured override and expiry before cleanup.

#### Agreed access to shared filters

[OpenObserve](https://github.com/openobserve/openobserve/blob/c534d9b44a/src/core/src/short_url.rs#L117-L119)
resolves links within an organization. [Grafana](https://grafana.com/docs/grafana/latest/developer-resources/api-reference/http-api/short_url/)
stores a relative application path. Wyrd's [saved analytics](../../../../architecture/wyrd-security-posture.md#saved-analytics-access)
separate definition visibility from permission to read results. A filter
can itself disclose a customer identifier even if the results are empty.

Authorize the target investigation in Rust before returning
its state. Share only internal routes. Reference saved assets by ID and
revision, preserving their existing access checks. Never inline a private
definition. Reauthorize data reads as the recipient. Explain at Share
that eligible recipients can see literal filter values. Verify that a
denied recipient receives no filter text. Do not introduce per-link grants.

#### Agreed short-link persistence

[OpenObserve](https://github.com/openobserve/openobserve/blob/c534d9b44a/src/infra/src/table/short_urls.rs#L33-L46)
and [Grafana](https://github.com/grafana/grafana/blob/main/pkg/services/shorturls/shorturlimpl/store.go)
use dedicated SQL records. Use one PostgreSQL table, `wyrd.short_links`,
owned by `wyrd-sql`, with forced RLS and a primary key of
`(data_tenant_id, link_id)`.
Store bounded navigation state and creation and expiry times. PostgreSQL
derives expiry from the configured duration. Only explicit Share writes.
Resolution checks expiry in the lookup. Reuse the [tenant connection](../../../../crates/wyrd/wyrd-sql/src/queries/analytics.rs)
and [bounded cleanup pattern](../../../../crates/wyrd/wyrd-sql/src/queries/storage/admin/idempotency.rs).
Keep expiring links separate from immutable saved analytics revisions.
This needs an approved migration before implementation. OpenObserve uses
its [configured metadata database](https://openobserve.ai/docs/administration/maintenance/storage-management/storage/).
Grafana similarly uses its [application database](https://grafana.com/docs/grafana/latest/setup-grafana/installation/).
PostgreSQL is already Wyrd's tenant metadata store.

Proposed migration scope: one table with tenant and opaque link IDs,
bounded typed investigation state, creation time and expiry. Include a
tenant-leading lookup key, forced RLS policies and an expiry access path
for bounded maintenance. No touch-on-read or sliding expiry. Reuse the
[server worker lifecycle](../../../../crates/wyrd/wyrd-server/src/boot/mod.rs#L1544)
for cleanup under the short-link owner. Keep the operator pool outside
handlers. Budget one insert per Share and one tenant-qualified lookup per
resolution, plus the applicable authorization checks. Ordinary navigation
performs zero link reads or writes. Test expiry before and after cleanup,
concurrent cleanup, tenant isolation and index use.

#### Agreed handling of long investigation URLs

The [existing predicate limit](../../../../crates/wyrd-spec/src/vala/api.rs#L1041)
allows 8,192 UTF-8 bytes before URL encoding. [HTTP](https://www.rfc-editor.org/rfc/rfc9110.html#section-4.1)
recommends supporting at least 8,000 URI bytes. [nginx](https://nginx.org/en/docs/http/ngx_http_core_module.html#large_client_header_buffers)
defaults to an 8 KiB request-line buffer. A valid predicate can therefore
run through POST but fail on reload before the SPA starts.

[OpenObserve Logs](https://github.com/openobserve/openobserve/blob/c534d9b44a/web/src/composables/useLogs/logsUtils.ts#L610-L615)
and [Traces](https://github.com/openobserve/openobserve/blob/c534d9b44a/web/src/composables/useTraces.ts#L424-L445)
encode the query in the URL. The [Share button](https://github.com/openobserve/openobserve/blob/c534d9b44a/web/src/components/common/ShareButton.vue#L224-L249)
requests a short link. Its [resolver](https://github.com/openobserve/openobserve/blob/c534d9b44a/web/src/views/ShortUrl.vue#L45-L77)
restores the long route in the browser. No length-triggered save was
found in those paths. Retain the Rust predicate limit for POST reads.
Keep Run independent of Share. Never require a save prompt or create a
short link automatically because of URL length. Test encoded Unicode, reload and Back
through ingress before deciding whether any deployment change is needed.

[Grafana Explore](https://grafana.com/docs/grafana/latest/visualizations/explore/get-started-with-explore/)
also encodes queries in search parameters and offers explicit short links.
[Kibana](https://www.elastic.co/docs/reference/kibana/advanced-settings)
optionally moves part of long URL state into session storage, making that
state browser-dependent. [TanStack Router](https://tanstack.com/router/latest/docs/guide/navigation)
supports both search parameters and fragments. The browser omits fragments
from HTTP requests. No common length-triggered switch to fragments emerged.
Keep one search parameter format. For shared investigations, keep the
short URL on reload and resolve the authorized state without redirecting
to an expanded URL. This protects shared links only. An unshared long
URL can still exceed the deployment's request-line limit.

### Agreed pagination consistency

Keep an absolute time range, applied filters, ordering and position when
paging or returning from detail. Use [opaque page tokens](https://google.aip.dev/158)
and [previous and next cursors](https://docs.sentry.io/api/pagination/).
Rust orders ties by stable record identity and binds the cursor to tenant,
range, normalized filters and order. Authorize each read. Preserve the
existing Live hold and Resume behavior.

A fixed time window still admits late evidence and changes in execution
status. Restoring a cached page can show the original rows, while a new read
can reflect those changes. [Elastic's pagination guide](https://www.elastic.co/docs/reference/elasticsearch/rest-apis/paginate-search-results)
distinguishes this from a point-in-time snapshot. Restore the investigation
without promising identical rows across reads. Exact execution
and historical result links still pin their identities.

Keep a rejected draft separate
from the applied filter and its results. An invalid deep link shows an error
without executing an analytical query or falling back to unfiltered data.

### Agreed Live refresh

[Grafana dashboards](https://grafana.com/docs/grafana/latest/visualizations/dashboards/use-dashboards/)
offer interval refresh. [Loki live tail](https://grafana.com/docs/grafana/latest/datasources/loki/query-editor/)
streams individual log entries over WebSockets. Verify and Observe boards
recompute a filtered page and aggregates together. Use [Query polling](https://tanstack.com/query/latest/docs/framework/react/guides/polling)
for these boards, retaining a 10-second interval while Live is
enabled. Resolve one window per refresh for all reads. Do not overlap cycles
or poll hidden tabs. Resume on the normal Live schedule. Preserve held
rows and new-arrival counts. A continuous log tail is a separate use case.

### Internal UI components

Keep `wyrd-ai-ui` private to the workspace. Remove public package exports,
release steps and compatibility commitments that exist solely for external
consumers. Keep internal imports and the build steps the console needs.
The dashboard host uses the panel loader type and the gallery renders
views. Neither requires a published npm package. Developers building their
own interfaces can use the HTTP API and existing SDKs.

[OpenObserve](https://github.com/openobserve/openobserve/blob/main/web/package.json)
marks its web app private. [Grafana](https://github.com/grafana/grafana/blob/main/packages/grafana-ui/package.json)
maintains a separate component package. Wyrd has no external UI library
to support in this release.

### MCP scope

Preserve the MCP server, its direct tools and discovery. Remove the
interactive App, its HTML bundle, executor, dedicated dependencies and
build steps during implementation. The console introduces no
MCP discovery operations for rendering views. Shared React components,
view documents and loaders remain available within the console.
[The separate App journey](../../../inactive/wyrd-ui-main-integration/spec.md#L2043)
is retired by the [replacement scope](../spec.md#approval-boundary) on approval.
[Sentry](https://github.com/getsentry/toolkit/blob/main/design/mcp-apps.md)
treats interactive views as optional enhancements.

## Authority reconciliation

The [specification](../spec.md#approval-boundary) defines the exact replacement
of earlier packet requirements on approval. Governing documents own the following.

| Owner | Scope |
| --- | --- |
| [Root rules](../../../../AGENTS.md) and [product design](../../../../architecture/wyrd-design.md#console-reads) | Ten Card kinds, typed product reads, public surfaces and transport. |
| [Activation](../../../../architecture/wyrd-design.md#binding-activation) and [delivery](../../../../architecture/wyrd-design.md#delivery) | Inline activation, reusable destinations, immutable dispatch targets and independent retries. |
| [Sessions](../../../../architecture/wyrd-security-posture.md#first-party-browser-sessions), [permissions](../../../../architecture/wyrd-security-posture.md#permission-model) and [secrets](../../../../architecture/wyrd-security-posture.md#stored-secrets) | Tenant selection, human entry, explicit execution grants and headless maintenance. |
| [Deployment](../../../../architecture/operations/deployment-and-release.md#network-and-tls-boundaries) | Embedded SPA, native and gateway transport, packaging and release checks. |
| [Bifrost](../../../../architecture/bifrost-design.md#ingress-accounting), [subscriptions](../../../../architecture/wyrd-design.md#hosted-subscriptions) and [recovery](../../../../architecture/operations/reliability-and-recovery.md#workspace-recovery-and-erasure) | Meter coverage, separation of capacity and settlement, recovery and backup boundaries. |
| [Console design](../../../../crates/wyrd/wyrd-server/wyrd-ui/brand/DESIGN.md) and [UI guidance](../../../../.agents/skills/wyrd-ui/SKILL.md) | Themes, composition, TanStack lifecycle and browser proof. |

## Evidence and observable proof

Server-owned SQL comes first, then the SPA transition. Prove identical
authorized populations across lists and charts, each facet's exclusion
of only its own structured selection, exact historical
selection, bounded pagination and expression refusal through real HTTP.
Move SQL correctness, pruning, EXPLAIN and statement-count tests to Rust.
Specify each endpoint’s HTTP requests, SQL/Bifrost statements and sequential waves. Verify the ceilings at two population sizes during implementation.

Browser journeys cover Back navigation, changed filters, late responses,
same-user relogin, tenant changes, sign-out, cross-tab changes and restored
pages. Compare the approved visuals in both modes at 1280 and 1440 pixels.
Measure cold startup and warm navigation; no latency claim is established yet.
Inventory new or moved external waits against sanctioned waits. Preserve
warm Oracle's lack of catalog statements and stage audit on the Scribe outbox.

Library references checked during this discussion:
[TanStack Router search parameters](https://tanstack.com/router/latest/docs/framework/react/guide/search-params),
[TanStack Query defaults](https://tanstack.com/query/latest/docs/framework/react/guides/important-defaults),
[query cancellation](https://tanstack.com/query/latest/docs/framework/react/guides/query-cancellation).

## Backend implementation boundaries

Source review confirms the Rust query path and identifies the following
gaps. The proposed endpoints have no runtime measurements yet.

- **Agreed SQL coverage.** The redesign also covers product queries
  in [Gateway](../../../../crates/wyrd/wyrd-server/wyrd-ui/app/lib/gateway.ts#L105),
  [Home](../../../../crates/wyrd/wyrd-server/wyrd-ui/app/lib/overview.ts#L93),
  [built-in Service charts](../../../../crates/wyrd/wyrd-server/wyrd-ui/app/lib/service-charts.ts#L66)
  and [Experiments](../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/experiment.ts#L88).
  [Product read contracts and budgets](product-reads.md) defines the
  operations, bounds and dependency waves for all four surfaces.
  Only Workbench and explicitly authored dashboard queries submit raw SQL.
- **Execution links.** [Status and details](../../../../crates/wyrd/wyrd-server/src/components/verification/service.rs#L293)
  accept execution ID alone. The [result](../../../../crates/wyrd-spec/src/verification/execution.rs#L601)
  omits the result ID. A pinned link needs an exact authorized selection
  and a returned identity the reader can verify. Never replace a missing
  historical result with the current one. [Queued completion](../../../../architecture/wyrd-design.md#L874)
  requires Scribe acknowledgement of all selected result rows. Direct
  inspection reports completion once records are visible. An absent result
  alone does not establish delayed publication or justify a new polling state.
- **Query ownership.** Reuse [authenticated query admission](../../../../crates/wyrd/wyrd-server/src/query/scheduled.rs#L67)
  for caller SQL projections and the verification owner for dedicated
  evidence. RUM illustrates typed reads but supplies its own authorized
  context. Preserve cancellation through collection. [The predicate parser](../../../../crates/wyrd/wyrd-server/src/query/floor.rs#L252)
  already checks raw length and rejects comments and placeholders. Its tests
  reject `lower(name)` today. Scope the grammar extension to authorized
  fields and use [Bifrost Variant semantics](../../../../architecture/bifrost-design.md#L1450)
  for nested keys. Prove invalid inputs stop before Oracle execution.
- **Budgets.** [StatementCapture](../../../../crates/wyrd/wyrd-testing/src/statements.rs#L1)
  observes SQLx within selected handler spans. Count Bifrost submissions
  separately and observe authentication outside those spans. The trace
  layout supports exact ID pruning. Measure the whole-history join for
  matching IDs before accepting its budget. A page limit bounds returned
  rows but cannot prove bounded file reads.
- **Tenant and transport.** [Middleware](../../../../crates/wyrd/wyrd-server/src/http/middleware/authenticate.rs#L80)
  currently rejects multiple cookies. Select by route before resolution,
  verify the resolved tenant and preserve explicit token precedence.
  For credential-only discovery the auth owner can use the verified
  caller ID for the tenant and [tenant_directory_entry](../../../../crates/wyrd/wyrd-sql/src/postgres.rs#L294)
  once, with one directory statement beyond authentication. Confirm operator
  pool availability and audience restrictions. Check cancellation from
  browser fetch through Rust to Oracle after dispatch.
- **Deployment.** Both images still configure loopback upstreams and trust
  the local proxy. Verify direct listeners, explicit gateway trust and the
  configured public origin for redirects and cookies after removal. The shared
  [gRPC URL owner](../../../../crates/shared/wyrd-client/src/transport/config.rs#L25)
  still forces port 50051. A local URLSearchParams round trip of an
  8,192-byte predicate (`name = '`, 2,727 copies of 界, two ASCII letters
  and a closing quote) produced 24,581 bytes including
  `/t/dev/observe?where=`. This only measures encoding. Exercise the actual
  router and gateway before promising reload at that size.

## Specification and implementation handoff

Carry the following obligations forward:

- Verify the agreed predicate limits and failure behavior at each owner.
- Specify the short-link migration and verify concurrent cleanup and long URL handling through ingress.
- Measure the agreed Bifrost ceilings during implementation and prove zero PostgreSQL analytical
  reads. Account for existing control-plane work separately.
- Verify tenant selection across all routes, credential-only tenant
  discovery and the deployment cutover against the owning authorities.

Ordinary internal module names remain implementation-owned.
The [specification](../spec.md) governs approval and handoff.
