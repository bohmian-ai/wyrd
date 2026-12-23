# Wyrd Design

**Version:** v1

This document defines the Wyrd protocol. It is normative and stateless:
decision history and implementation progress live outside the architecture.

When this disagrees with generated contracts, examples, or the Rust code in
`crates/wyrd-spec`, **this file wins**. Downstream artifacts are brought up to
this version in a sync pass.

Current authority is not immutable design. An approved feature may replace a
decision here when the new design better serves the user workflow. Such a
change names the superseded decision and updates this document before or in the
same cohesive change as the contracts and implementation that depend on it.
Until that update lands, an unexplained disagreement is unresolved design
drift, not permission for code and documentation to diverge.

---

## Table of contents

- [Doctrine](#doctrine) — 21 design principles
- [Recording and eventual consistency](#recording-and-eventual-consistency) — asynchronous recording and explicit durability boundaries
- [Client model](#client-model) — language-agnostic protocol and first-class SDKs
- [Kind catalog](#kind-catalog) — 13 registrable kinds + External discriminator
- [Per-kind specs](#per-kind-specs) — field shapes per kind
  - [Data](#data) · [Model](#model) · [Artifact](#artifact) · [Experiment](#experiment)
  - [Prompt](#prompt) · [Agent](#agent) · [Mcp](#mcp)
  - [Service](#service) · [Audit](#audit)
  - [Verifier](#verifier) · [Bifrost](#bifrost) · [Browser RUM](#browser-rum) ·
    [Saved analytics](#saved-analytics)
  - [Trigger](#trigger) · [Operator](#operator)
- [Registry lifecycle](#registry-lifecycle) — composite declaration, card blob, idempotency
- [Bifrost design](./bifrost-design.md) — OLAP warehouse: tables, Scribe ingest, Oracle admission, Forge, public surface
- [Spec-file authoring](#spec-file-authoring) — `ref` / `path` / `inline`, pre-declaration matrix
- [Workspace config](#workspace-config-wyrdtoml) — `wyrd.toml` defaults and merge rules
- [Reference-direction quick reference](#reference-direction-quick-reference) — who refs whom
- [Worked directory layout](#worked-directory-layout) — example deployment tree
- [Decisions](#decisions) — protocol choices that constrain implementations

---

## Doctrine

Wyrd is open-source verification and assurance infrastructure for AI systems.
Its primary product outcome is verification: evaluating observed behavior
against declared expectations for exact, versioned system components. Assurance
is the confidence supported by durable evidence that makes those judgments
attributable, reproducible, governable, and auditable. Cards, observations,
lineage, audit, and analytical storage are the verification substrate,
not a passive integration or inventory product.

Wyrd does not become the user's application runtime, training framework,
workflow engine, arbitrary code executor, or cloud platform. User code owns
inference loops, training loops, app servers, agent processes, and deployment
mechanics; runtime results that persist become runs, observations, artifact
Cards, relationships, audit records, or status updates through service-owned
paths.

The verification loop:

```text
Cards and Specs declare the system
  -> verification bindings attach Verifiers
  -> Runs and Observations record measured behavior
  -> Verifiers produce judgments
  -> Bifrost, lineage, and audit preserve the evidence
  -> Operators react
```

| Term | Meaning |
|---|---|
| Verification | Evaluating observed behavior against declared criteria and producing a judgment. |
| Assurance | Confidence supported by durable verification evidence, provenance, and audit history. |
| Observation | A measured fact. An observation is evidence, not a judgment. |
| Verifier | A reusable, subject-less declaration that interprets observations and produces judgments. |

The core nouns are `Card` (a declared thing with identity, kind, version,
spec, relationships, and status), `Spec` (the kind-specific declared payload),
`Run` (one execution of declared behavior), and `Observation` (a measured
fact). A new concept first tries to fit as a Card kind, spec field,
relationship, run, or observation; add a noun only when those shapes cannot
express it honestly. Layers are not skipped: a Card kind specializes `Card`
and changes only its spec, services operate on the foundations (envelope,
metadata, `CardRef`, relationships, status, version), and surfaces expose
services.

1. **Cards are independent.** No card "owns" another. The
   deployment unit is a directory of card YAMLs applied together.
2. **One fact, one owning Kind.** If a field could live in two places, the
   doctrine has a gap. Surface it.
3. **Deployment composition declares verification bindings; Verifiers are subject-less.**
   `verified_by` on a Service component, Service, or standalone Agent binds a
   reusable Verifier Card to that exact owner version and subject occurrence.
   Runtime observations supply subject identity; the binding supplies the
   Verifier, Trigger activation, and optional failure Operators.
4. **Reactions are Operators; activation is Triggers.** Verifiers never
   inline reaction logic.
5. **Service composes deployment and subscription wiring, not monitor
   definitions.** Verifier/Trigger/Operator/Audit are peer cards, not
   Service components; component verification bindings point to those peers.
6. **Lineage is server-derived.** Derived from `*_refs`. Never authored. Never edited.
7. **Status is server-managed.** Authors never write `status:`.
8. **Every cross-card pointer is a `CardRef`.** No string-typed parents or
    path-typed lookups in the protocol. Co-location is expressed by the
    deployment directory, not by a path field on any card. The narrow exception
    is `Agent.tool_sources` MCP selection: a typed name/optional-version selector
    resolves once at invocation start and retains its exact Card identity; it is
    not an incomplete CardRef and does not weaken other reference slots.
9. **Sub-agency is a relationship, not a noun.** An Agent invoking another
    Agent is the sub-agent call. The callee is an `AgentCard`. The caller's
    prompt / runtime expresses the invocation. No `SubAgent` kind.
10. **Tools are runtime names, not cards.** `AgentSpec.tool_names: Vec<String>`
    resolves through the runtime tool registry. MCP servers auto-register
    their tools by name; host tools register themselves. `AgentSpec.tool_sources`
    selects whole trusted Wyrd or registered external MCP catalogs alongside
    optional `tool_names`. Selection grants no permission. No `Tool` kind.
11. **No event vocabulary on the wire.** Evidence comes from typed Verifier input slots;
    "activation" comes from the closed `TriggerSpec` activation. Free-form
    event-name strings are doctrine drift.
12. **Host config stays off Cards.** Permission modes,
    sandboxes, isolation, effort, and per-CLI compatibility are properties of
    the host that runs the Agent, not of the Agent contract.
13. **Verifiers are pure judgment producers.** A Verifier declares its evidence,
    preparation, and requirements. It does not carry
    scheduling and they do not carry dispatch. Scheduling lives on
    `Trigger.schedule`. Dispatch lives on `Operator`. There is no `Alert`
    kind — alerting is an Operator with a notification adapter.
14. **Heavy cards anchor lineage; light cards are spec-only.** Model, Data, and
    Experiment carry durable artifact bytes and MUST be pre-declared before
    anything else can point at them — they're the lineage anchors. Every other
    kind (Prompt, Agent, Verifier, Trigger, Operator, Mcp, Audit, Service)
    is spec-only: `wyrd declare file.yaml` reads
    and declares in one move. No separate storage step, no programmatic
    declaration prerequisite.
15. **Light cards may inline in place of a `CardRef`.** Wherever a spec slot
    permits an embedded child, it uses `InlineableRef<T>`. Inline definitions
    have no card identity, are not declared standalone, and cannot be
    referenced from outside their parent. To reuse a child, declare it as a
    card and reference it with `Ref::Ref(CardRef)`. Durable-only slots use
    `Ref`. One exception: declaration materializes a declared Agent's
    inline Prompt as its own Prompt Card named `<agent-name>-prompt` in the
    Agent's tenant, versioned on its own registry line, and persists the Agent
    with that Card's exact UID-bearing reference. Identical inline content in
    differently named Agents is never shared.
16. **Auth is the only authorization plane.** Emit is **not** a second
    plane: a deployed service's observation/ingest writes are ordinary
    Auth-plane routes, authorized by the same JWT and a
    `Permission { resource, action, scope }` like every other call. The legacy
    per-card **governance token is removed** — the JWT proves the principal and
    bounds its emittable **card scope** through its signed `card_access`. A
    token with a selected root (`workload_uid`) is `scoped`: the root plus the
    **observation-target** cards reachable through the transitive card-ref graph
    declared in that root's spec. A card
    enters the scope only if its kind is an observation target — a kind a client
    (`wyrd.observer`, Bifrost, drift samples) attributes records to: `Data`,
    `Model`, `Experiment`, `Prompt`, `Agent`, `Service`, `Mcp`, `Artifact`.
    `Verifier` and control-plane kinds (`Audit`, `Operator`, `Trigger`)
    may be referenced for governance or
    verification but never enter the emit scope. A Service root therefore
    includes declared `Service.components` and their reachable observation targets.
    Workload roots are Services only; Agents remain component subjects. Every token mint — including the re-exchange a machine performs
    when its access token expires — resolves the selected root's bounded graph
    to Card UIDs and signs that set. A rootless User, tenant administrator, or
    unrestricted Service is `any_registered`: it may attribute to any declared
    observation-target Card in its tenant, which ingest resolves against the
    tenant registry. A rootless family-restricted Service is `root_required`
    and may attribute to no Card until a root is selected.
    An observation may carry its subject `card_uid`; when present, the
    server authorizes it against that scope's mapped UIDs and stores it.
    Generic telemetry may omit it and retains the authenticated publisher through
    the managed `sub_principal_id`/`act_principal_id` pair. A separate emit credential was redundant — see "Observation
    identity — Card → Run → Observation".
    - **Auth** gates Wyrd API calls: `Permission { resource, action, scope }` on
      the handler, local signature verification and current cached account grants
      bounded by signed restrictions. Answers "is this
      principal allowed to hit this Wyrd route, and to reach this object?" This
      covers data-plane ingest (e.g. `bifrost_record:write`) exactly like any
      other route. Wyrd RBAC is the standard operation/object model: `resource`
      and `action` name the operation and the typed `PermissionScope` names the
      objects, so a static role grant over one Bifrost schema or table is still
      RBAC. The rejected legacy vocabulary was
      a free-form OAuth-style `Scope` *string*; a typed closed object scope
      inside `Permission` is the sanctioned model — see
      [Permission model](wyrd-security-posture.md#permission-model).
    Runtime identity is a `Principal { id: PrincipalId, kind: PrincipalKind,
    tenant_id, effective_permissions, credential_id, card_access,
    workload_uid }`. `PrincipalId`
    is a `Uuid` newtype; no string-prefix encoding (no `user:`, `sa:`,
    `agent:`) — discrimination lives on the kind. The closed wire set is
    `PrincipalKindTag`: `GlobalAdmin`, `TenantAdmin`, `User`, `Service`,
    `System`, serialized as `global_admin`, `tenant_admin`, `user`,
    `service`, `system`. Managed tenant accounts are User and Service; admin
    is role authority, not another assignable account type. Existing bootstrap
    and internal tags retain their separate lifecycle. A `GlobalAdmin` is a platform-plane principal
    and has no tenant,
    carried at runtime as `PlatformPrincipal { id, kind,
    effective_permissions, credential_id }`; a platform-plane human is a
    `User` with no tenant. Every tenant-plane principal has exactly one
    tenant and a Card-free `PrincipalKind`: `TenantAdmin`, `User`, `Service`,
    or the internal-only `System`. Agent is a Card kind only. A Card root is
    request execution context — the optional `workload_uid` and its
    `card_access` limit — never part of the account's identity, so one stable
    Service account runs every release of its workload and a tenant
    administrative or automation account needs no Card at all. `User` is
    the marker for human identity. `System` is a tenant-local server identity that attributes
    verification results and authorizes Verifier input reads in-process. It
    never appears in a token: no issuer mints one, every verifier rejects a
    `system` claim set, and it has no public credential, role, refresh,
    workload, delegation, or principal-management path. Platform authority
    is a grant held at platform scope, not a property of a kind, and neither
    plane's credential or token is accepted by the other. Gateway capture is a
    server-internal write, not a principal that authenticates: captured rows
    carry the verified pair the call ran under. Two existing boundaries,
    not a transport identity, protect that attribution: public Gate
    ingestion always stamps the verified token's pair and refuses supplied
    SUB/ACT columns, so only server-owned outbox writes (directly or over
    the mTLS peer capture RPC) send per-row pairs, which Scribe still
    validates as principal ids; and every outbox lane and batch is one
    tenant's slice, which Scribe checks against the authenticated tenant
    before binding the tenant's physical location. Different verified pairs
    may share one tenant's frame; tenants never do.
    `PLATFORM_AUDIT_PRINCIPAL` is the single no-verified-caller marker. It
    fills both `sub_principal_id` and `act_principal_id` on an audited
    decision with no verified identity and on a creation row no verified
    caller caused: SYSTEM bootstrap, startup built-in reconciliation,
    reserved audit-owner tables, the defining SQL backfill, and dev-fixture
    seeding. It is not SYSTEM and authorizes nothing. Tenant provisioning by
    an authenticated platform operator records that operator's platform pair
    on the tenant's SYSTEM principal and built-in tables, an explicit
    exception like platform audit; SYSTEM is never its own creator, and
    retries and reconciliation keep the first pair. A request refused before
    any principal resolves (no credential, a malformed bearer token, or one
    failing signature or claim verification) records no audit decision; the
    credential-exchange refusals audit records keep the sentinel pair when no
    identity is verified. `wyrd declare service.yaml` (or an Agent card)
    writes Card versions only; it creates no principal and returns no secret.
    An administrator creates the stable Service account and its first
    credential explicitly at `POST /v1/principals`. The caller uploads the key to the deploy
    environment's secret store (Vault, AWS Secrets Manager, GCP Secret
    Manager); deploy-time secret injection puts it into the pod as
    `WYRD_API_KEY`, optionally with `WYRD_WORKLOAD_UID` naming the exact
    release root. The SDK exchanges it at `POST /auth/token` for a short-lived
    JWT and re-exchanges the same durable key and root whenever that token expires or
    the server refuses it; a machine holds no refresh token. `/auth/token` derives `tenant_id` and
    `principal_id` from the verified API-key record — never from a
    client-supplied header. The JWT carries top-level `principal` (the subject;
    under delegation, the party being acted for) and an RFC 8693 `act` chain
    whose outermost layer is the current actor; a single delegated token
    carries both sides of an invoke. Service B obtains it with
    `WyrdClient::on_behalf_of(A token, audience)`, presenting A's token as
    `subject_token` and its own as `actor_token`; the signed ceiling retains the
    exact intersection of both authorities and inherited restrictions. Requests
    also require current subject and actor grants. If the existing scopes cannot represent the
    complete intersection, exchange is refused without issuing a token;
    permissions are never widened or silently dropped to make issuance work.
    On cross-service calls the SDK puts that delegated
    Wyrd JWT in the `X-Wyrd-Access-Token` header. The application's own
    `Authorization` header is never touched. `Wyrd-Caller-Identity` is
    rejected legacy — do not reintroduce. Both subject and actor identities
    are server-verified from one signed delegated JWT — no enforcement-point
    JWT, no SPIFFE/mTLS actor derivation. Delegated exchange consults no
    policy; it records `auth.token.exchange` as its audit permission.
19. **Reference slots use exactly `Ref` or `InlineableRef<T>`.** `Ref` carries
    durable identity or an authored `Path`; `InlineableRef<T>` additionally
    permits an inline child body. `Path` is loader-only. During composite
    declaration, the loader may rewrite an authored path to the
    declaration-only `Sibling { sibling: SiblingRef }` form so the server can
    distinguish a target submitted in the same request from an external Card
    referenced with `Ref(CardRef)`. A `SiblingRef` is `kind`, `name`, and an
    optional `version`: with a version it names that submitted target, without
    one the sole submission of that kind and name; several such submissions
    make the link ambiguous and it is refused
    (`WYRD_REGISTRY_422_UNRESOLVED_DEPENDENCY`). The server validates both
    forms and rewrites them to the target's full registered `Ref(CardRef)`,
    selected version and UID, before hashing, relationship derivation, blob
    persistence, or any read response. `Sibling` is not a
    durable reference form. The Agent MCP tool-source selector is the narrow
    invocation-time selection exception described in doctrine 8.
    The server, registry, and evaluator reject unresolved paths at their
    boundaries.

    `path` resolves to a typed declaration reference before send; only `ref`,
    declaration-only `sibling`, and `inline` cross a composite declaration
    wire. Heavy cards (Model, Data, Experiment, Artifact) accept `ref` only —
    `inline` is rejected because identity anchors lineage. Environment/stage is
    target-card metadata (`labels` /
    `annotations`), never identity. Card identity is tenant, kind, name, and
    version, and one server may hold development, staging, and production cards
    side by side under distinct names or versions.
    See [Reference forms](#reference-forms) for loader rules and the slot inventory.
20. **User journeys are the primary test contract.** A capability is not done
    until a real user/agent path proves it end-to-end — client → server →
    client, against a real server (`WyrdTestServer` + repository-managed
    Postgres), not a
    mock. The journey is the unit of correctness: for a data surface,
    instantiate → write → shutdown/flush → read; for an agent/MCP surface,
    discover → act → observe. Unit and integration tests support journeys by
    isolating a seam or a branch that is awkward to drive end-to-end; they never
    substitute for the journey. Each journey covers the happy path **and** the
    edge/negative flows a real caller actually hits — re-declare with a
    conflicting schema, an under-privileged token, a rejected query, a replayed
    batch. A bug that only appears when state crosses a module boundary is
    exactly what a journey catches and an isolated test misses. See AGENTS.md
    §11 for the tier definitions and gates.
21. **`verified_by` is the versioned verification subscription contract.**
    A Service component, Service, or standalone Agent declares typed
    `VerificationBinding` values. Each binding resolves one exact Verifier,
    optional Trigger activation, and zero or more failure Operators. The binding is
    static declaration and never a per-request routing table; changing it
    changes the containing Card spec. There is no separate publication or
    monitor-routing field, and clients never select a Verifier per
    observation.

## Recording and eventual consistency

Recording is asynchronous and eventually consistent by default. Execution does
not wait for recorded results, evidence, or audit events to become durable or
queryable. Verification and gateway calls stage their records on the process
Scribe outbox and continue; background writers batch and persist those records
in Bifrost. A successful execution response does not certify that its records
are already retained or visible to readers.

Background PostgreSQL writers and Scribe use batching and group commit.
Recording must not introduce a database write or a wait for downstream
acknowledgements into the execution path. Any operation that must wait for
durability must explicitly document that boundary in its owning architecture
contract. Existing boundaries include recoverable queued submission acceptance
and the Bifrost append acknowledgement. Queued execution also retains its claim
in background until terminal state and results are acknowledged; computation
does not retain its engine resources while waiting.

Eventual consistency does not excuse lost records. Recording paths retain their
bounded buffering, retry, overload handling, and loss accounting contracts.
Staging in process memory is not a durability acknowledgement; crash and
shutdown guarantees remain explicit in the owning recording contract. Audit
recording never blocks or fails the operation being audited.

## Client model

Wyrd is language-agnostic at the protocol boundary. The server owns durable
behavior, and its typed wire contracts are the source of truth. Any language
can implement a client by following those contracts; no SDK owns a separate
registry, lifecycle, validation, or storage model.

Rust, Python, and TypeScript are Wyrd's first-class client languages. Wyrd
maintains idiomatic SDKs, generated types, examples, and client → server →
client journeys for all three. Surface ergonomics may differ, but durable
nouns, fields, errors, permissions, side effects, and lifecycle semantics do
not. Go is not a first-class client language.

The public protocol remains open to every language. HTTP, MCP, generated
schemas, stable errors, and machine-readable documentation are sufficient to
implement a complete client without depending on Rust, Python, or TypeScript
internals.

`wyrd-client` is the one shared Rust client implementation and SDK-facing
surface. The first-class language packages live under `sdks/wyrd-sdk-rust`,
`sdks/wyrd-sdk-python`, and `sdks/wyrd-sdk-ts`; all three consume
`wyrd-client` rather than reaching through to server or domain implementation
crates. Language-specific code is limited to behavior earned by a
foreign-runtime boundary, such as Python async integration, Node loading,
generated declarations, or idiomatic local authoring helpers. It does not
duplicate transport or durable behavior.

Framework adapters follow the same rule. The Python ASGI middleware
(`wyrd.integrations.asgi`) starts and drains an already loaded `WyrdState`
with the application's lifespan and enters one Run per HTTP request or
WebSocket connection. It registers nothing, owns no writer, provider, or
credential, and creates no HTTP spans.

Existing Rust owner crates may retain their optional `python` features during
this integration. Only `wyrd-sdk-python` enables and aggregates those features;
the Rust and TypeScript SDKs do not. New or materially relocated Python logic
belongs in `wyrd-sdk-python`. Consolidating all existing Python logic there is
the target direction, not a reason for unrelated code movement during this
merge.

Every server-facing handle shares one construction vocabulary. Rust spells
it `connect()` for the ambient client and `connect_with(&client)` for a
supplied one; TypeScript has only `static async connect({ client? })` behind
a private constructor; Python has `connect(client=None)` beside an IO-free
constructor that connects once on the handle's first server operation.
`connect` is eager: it resolves the client and completes any credential
exchange that client requires before returning, while a supplied bearer or a
fresh cached token makes no request and no health probe is added. A handle
retains that one client, with its renewable token cache, for its lifetime.
Local loaders (`from_path` / `from_path_with`) are not connected handles and
stay lazy and offline. `WyrdState.declare` is the online constructor: with one
client it declares a Card file, pulls the declared graph, and returns a ready
state that keeps no files unless the caller names a bundle directory. Bifrost lists the caller's tables with `list_tables` /
`listTables`, which returns compact entries, and describes one table's schema
on demand.

Bifrost follows the same rule:

```text
Rust / Python / TypeScript SDK
  -> wyrd_client::Bifrost
  -> shared wyrd-client HTTP and gRPC transport
  -> wyrd-server public edge
  -> server-owned Scribe, Oracle, and Forge
```

Gate is the server dispatcher, not a deployment role or client type. Language
bindings wrap `wyrd_client::Bifrost`; they do not assemble independent query
and ingest clients or implement their own HTTP or gRPC transports.

Tenant usage follows the same rule. `GET /v1/usage`, the MCP read tool
`usage.read`, `wyrd_client::Usage` and its Python (`wyrd.usage.Usage`) and
TypeScript (`Usage`) projections, and Settings → Workspace → Usage all read one
server-owned `UsageReport`: exact accepted-ingress totals by UTC hour or day and
closed source, the meter version, accounting start, retained-from bound,
recording freshness and provisional status, the tenant's stored and
standalone object bytes now, and standalone storage accrued over the range,
both reported apart from ingress. The caller needs `usage:read`. No surface
regroups sources, infers compression, or owns a billing cap; mechanics are in
`architecture/bifrost-design.md` § Ingress accounting.

---

## Kind catalog

Wyrd registers 15 native Card kinds. `CardKind::External` is a non-registrable
discriminator used when reading foreign or unknown kind metadata. The foreign
payload remains opaque and source-specific; it is not a Wyrd Card. There is no
`ExternalSpec` and no External Card declaration path.

| Domain        | Kinds |
|---------------|-------|
| Data plane    | Data, Model, Artifact, Experiment |
| Agent plane   | Prompt, Agent, Mcp |
| Composition   | Service |
| Governance    | Audit, Requirement, RequirementSet |
| Observability | Verifier |
| Reaction      | Trigger, Operator |
| Source control| Repository |

`Tool` (a Skald runtime registry name), `SubAgent` (an Agent-to-Agent
relationship), `Skill`, and `Bifrost` (server state) are not Card kinds.

Every Card uses one envelope: `apiVersion: wyrd/v1`, `metadata`, `kind`,
`spec`, server-derived `relationships`, and server-managed `status`. There is
no outer `kind: Card` wrapper and no `spec.type` discriminator.
`relationships` holds the Card's outbound references only (`outbound`,
`outbound_refs`); the Cards referencing it are paged through `cards.related`
(see Related Cards), and a lookup's bounded `inbound_refs` preview.
`metadata.labels` are short indexed classification fields that humans,
agents, and inventory views filter on; `metadata.annotations` carry
longer descriptive context that travels with the Card but is not indexed.
`tags` are not part of the public metadata contract.

### Rejected shapes

- Compatibility aliases, legacy names, or route prefixes from predecessor
  projects, including governance tokens (`WYRD_GOV_TOKEN`,
  `wyrd.auth_governance_tokens`) and Delta transaction-log logic in Vala.
- One-off artifact reference wrappers or a second public shape for one
  concept.
- Authored lineage graphs that bypass `CardRef`s and derived relationships.
- Per-kind registration methods on Card objects, or per-kind shadow tables
  beside the single `wyrd.cards` table.
- Server-only fields in client contracts, or surface vocabulary that diverges
  from the spec.
- Live runtime objects in specs, untyped strings where Wyrd has a domain type,
  or runtime plugins where a closed enum is the real contract.
- Public event-shaped payloads where `card`, `run`, `observation`,
  `relationship`, `status`, or `audit` names the concept.
- Hidden side effects during local Card construction.

---

## Per-kind specs

Compact view. Field shape only; type details (`DataInterface`, `ModelInterface`,
`DriftProfile`, etc.) live in the OpenAPI contract.

### Data
Dataset declaration with typed interface and schema.
```yaml
spec:
  interface: DataInterface       # Pandas | Polars | Arrow | Parquet | Numpy | Torch | Sql | Jsonl | Image | Text | Huggingface | Custom
  schema: DataSchema
  card_refs: [CardRef]           # → Artifact
  splits: { SplitName: DataSplit }
  target_columns: [ColumnName]
  sql?: SqlLogic
  stats: DataStats
```

### Model
ML/LLM model declaration with framework interface and signature.
```yaml
spec:
  interface: ModelInterface      # Sklearn | Xgboost | Lightgbm | Catboost | Torch | TorchScript | Onnx | Huggingface | Custom
  task_type: TaskType            # BinaryClassification | MultiClassClassification | Regression | Generation | Embedding | Custom
  signature: ModelSignature
  sample_input?: SampleInput
  card_refs: [CardRef]           # → Artifact
```

### Artifact
Durable bytes record. Pointer to bytes, not the bytes themselves.
```yaml
spec:
  artifact_kind: string
  artifact_uris: [string]
  content_type?: string
  size_bytes?: u64
  integrity?: string             # digest
  schema_ref?: CardRef
  framework_adapter?: FrameworkAdapterRef
  external_uri?: string          # for upstream registries (MLflow, etc.)
  metadata: { string: NonSecretValue }
```

`wyrd artifact upload SOURCE --name N [--version V | --bump LEVEL]
[--artifact-kind K]`, `Cards.upload_artifact`, and TypeScript
`uploadArtifact` publish one regular file (at its basename) or every regular
file of a directory (at its relative path) unchanged through the ordinary
declaration lifecycle; symlinks, other non-regular sources, empty directories,
and a blank `artifact_kind` are refused, and version decisions stay with the
registry. Clients never parse or add files: upload publishes the originals
only, and a source changing during the upload fails it. Document extraction
is server-owned (`wyrd-extract`): verification reads uploaded originals
through the Citation Index described under Agents, tools, and workspaces.
`wyrd artifact files`, `list_artifacts`, and `listArtifacts` read the stored
inventory.

### Experiment
Run grouping for comparison and lineage.
```yaml
spec:
  description?: string
  experiment_type?: string
  target_refs: [CardRef]
  default_parameters: { string: ParameterValue }
  card_refs: [CardRef]
  details: { string: NonSecretValue }
```

An Experiment is a versioned comparison group; a tracking Run is one explicit
trial under its exact identity. Membership, metric summaries and best-Run queries
are derived from tracking history, never authored in the Experiment definition.
Changing parameters, Model or Data does not choose another group automatically.
The tracking client starts a fresh Run or explicitly resumes an unfinished one;
there is one active recording handle per Run and no ambient active-Run stack.
Sequential resume preserves identity, parameters, source and outputs. Run states
are running, finished, failed and killed; status is not a writer lease or liveness
claim. Terminal Runs refuse writes and resume. Abrupt client loss may leave running.

The shared Rust client owns bounded buffering, periodic delivery, portable
hardware sampling and transport. Python and TypeScript wrap it. Managed clean
exit stops sampling, drains recording and ends finished; application failure
attempts cleanup and ends failed while preserving the original error. Failed
final delivery cannot report successful completion. Rust completion is explicitly
awaited, never performed by blocking Drop. No public tracking flush is needed.
Local acceptance, server acceptance and analytical visibility remain distinct;
terminal status alone does not establish recording completeness. Parameter
reads keep their existing projection. The shared Rust SDK Run remembers typed
values: identical repeats are no-ops and changed values fail locally before
enqueueing. Plural refusal leaves its cache/queue unchanged; failed admission
does not remember unqueued data. Resume seeds from existing reads, retaining the
accepted visibility gap. This is not global enforcement across direct writes
or clients. Normal delivery retries retain existing identity
and do not duplicate observations. This does not introduce multi-writer admission or lease machinery.

Model/Data/Artifact helpers reuse existing Card declaration and byte publication.
Keep Card logging helpers, without role/context options, Run read fields or
filters. Registered references retain exact Card identity in run_cards. File and
plot references and native table references live in experiments.artifacts; native
table contents stay in their Bifrost table, while files retain ordinary Artifact
publication and readers. Parameters retain typed scalar/JSON values including
full signed-64-bit integers. Producing Repository/commit is independent of the
reviewing PR, with readable descriptors alongside exact identities.

log_table(data, name=..., schema=None, layout=None) appends queryable rows through
existing Bifrost catalog/Arrow ingestion. One destination per Experiment name and
logical output name is reused across versions/Runs. Rows retain validated
Experiment UID/name/version, managed Run ID and internal sequence. Identity Blooms
and existing optional layout validation remain. Register its reference even for
typed zero-row output. Artifact references retain record_ordinal within each
run_sequence for current-snapshot selection and history pagination. Incompatible definitions fail without silently altering/
forking tables. Existing batch retry identity and explicit partial failure remain;
no per-output accepted totals or Run table_outputs column is needed.

The six tracking-history tables are runs, parameters, metrics, hardware, artifacts
and run_cards. Highest Run sequence supplies current recorded metadata; revisions
are emitted for metadata/start/end changes. No expected counts, per-batch completion
marker or complete-only read projection is added. Existing Scribe ACK semantics
and the accepted gap to Scribe remain; reads use ordinary Bifrost visibility.
Client Run state remembers uploaded paths/references and checks ordinary reads
on sequential resume to avoid repeated unchanged uploads. This is not global
uniqueness across clients, crashes or incomplete visibility.

Reuse the existing Bifrost client and thin SDK projections; add only missing
exposure needed by consumers. Existing Experiment routes, upload/publication,
authorization, query and preview owners remain. No Experiment-specific PostgreSQL
logic, locks, ledger, upload record extension, receipt query, coverage cache or
read-visibility barrier is introduced. Existing lifecycle, typed input validation and retry checks remain. Delete the
PostgreSQL state and the parameter-conflict check it held; do not retain or
replace server enforcement; SDK checks remain local to the shared Run handle.
No allow-change override is added. Other approved schema cleanup and caller adaptations
remain. Recorded reads have no PostgreSQL result fallback. General row
update/delete is outside this change.

Optional portable hardware sampling keeps measurement meanings and honest
limitations. Simplified stored samples use Run/name/value/observed_at plus
sequence/ordinal ties. get_run supplies enabled state/limitations; charts use
existing authenticated Bifrost queries with optional name/observation bounds,
bounded pages and deterministic observed_at/sequence/ordinal ordering. Native
outputs use that same query machinery; no hardware-only endpoint or UI-owned
tracking stream is added. The Experiment UI uses existing bounded pagination,
loaded-data reuse, lazy previews, cancellation and refresh, without a mandatory
SQL-count/scan-audit project. The named thorrester/wyrd-ui-react integration
and agreed Experiment remediation are performed together in TASK-005A; new
Experiment pages use the merged React host and shared package in TASK-006. The
Svelte change mock is presentation reference, not a second production host.

### Prompt
A Prompt is authored once, in exactly one of two forms, and is stored,
hashed, returned, and hydrated in that form. Variables, media variables, and
the response type are derived, never authored. A Card read serves the compiled
variables as read-only `status.prompt: { variables, media_variables }`, so
clients display them without re-parsing the spec.
```yaml
# Portable form: compiled by the shared Skald compiler for its provider.
spec:
  provider: ProviderName           # openai | anthropic | google | vertex | jev | <custom>
  model: string
  system?: string
  messages: [{ role: user | assistant, content: string | [ContentBlock] }]
  settings?: PortableSettings      # temperature, top_p, max_output_tokens, top_k, stop_sequences, seed, presence_penalty, frequency_penalty, reasoning_effort (chat_completion only)
  response_format?: JsonSchema | verdict | { kind: verdict, data?: JsonSchema } | code_review
# Native form: one protocol body passed through unchanged.
spec:
  provider: ProviderName
  model: string
  format: chat_completion | responses | messages | generate_content | system_one | decisions
  body: { ... }                    # that protocol's request body, extension options preserved
  response_format?: verdict | { kind: verdict, data?: JsonSchema } | code_review
```

`response_format: verdict` (or `{kind: verdict}`) compiles the closed
Verdict schema generated from Wyrd's canonical `Verdict` type, projected onto
the subset OpenAI strict mode, Anthropic, and Gemini all accept: `oneOf`
becomes `anyOf`, a `const` alternation one `enum`, and `$ref` siblings,
`format`, and `minimum` are dropped, while typed decoding still enforces the
numeric ranges. `data` adds a required custom object with that schema, kept
exactly as authored. A named format lowers to non-strict OpenAI structured
output, because an authored `data` schema need not satisfy strict mode;
validation is Wyrd's either way. A `data` schema is JSON Schema
2020-12 (no other `$schema`) without a root `$id`; it is embedded as its own
resource so its local references resolve as they do standalone. The card keeps and hashes the
authored form, never the expanded provider settings. On a native body the
named format is lowered into that protocol's structured-output settings; a
body that also sets its own response settings, or a `system_one` or `decisions`
body, is refused. Skald owns the
compiler but no format names: Wyrd resolves `verdict` and `code_review` when
it compiles a Prompt, and an unresolved named format cannot render.

`response_format: code_review` compiles the closed standard code review
report: `format: code_review`, `version: 1`, a `summary`, `coverage`
(`complete` and `limitations`) and `findings`, each with a report-unique
`id`, `severity`, `confidence`, `title`, `explanation`, source `locations`
and `evidence` anchors (path, commit, inclusive line range) and an optional
`remediation` with an optional `suggested_edit`. It takes no `data`. The
report is ordinary step output: normal code may return the same envelope,
authored requirements judge it like any other output, and its severities
never decide a verdict. It is optional; GitHub delivery and authorized execution
inspection consume it. Inspection selects the same accepted successful final
outputs as delivery and never makes the report a new execution outcome or store.

`provider` names the Prompt's protocol family and the native destination; a
custom name is an OpenAI-compatible Chat provider. It never names a gateway
deployment: the Agent's `execution_route` chooses where the call executes.
An Agent's inline Prompt takes the same two forms and declares as the
Agent's own `<agent-name>-prompt` Prompt Card (doctrine 17).

Native decision Prompts use `provider: jev, format: system_one` with shared
`state` and keyed `questions`, or `provider: google, format: decisions` with
shared `input` and keyed `questions`. Existing placeholder/media binding renders
these typed native bodies. Text placeholders preserve strings verbatim and
serialize other JSON context as JSON text. Jev state remains a string. Google Decisions admits its native text,
Content and Content-array inputs, including media. These fixed-contract calls
execute once without streaming or a tool loop; unsupported generation settings
and incompatible providers are refused before invocation. The gateway's
`decisions` operation/capability serves `/v1/decisions` and forwards through
Google's existing auth and transport owners to `/v1beta/decisions`.

### Agent
Agent contract: prompt + tools + run config. Tool names resolve through the
runtime tool registry (host tools + MCP server registrations).
```yaml
spec:
  prompt: InlineableRef<Prompt>  # Ref (→ Prompt), authored Path, or inline Prompt
  execution_route: ExecutionRoute # required: {kind: native} | {kind: wyrd_gateway, deployment: <name>}
  tool_names: [string]
  tool_sources: [ToolSource] # {kind: wyrd, only?} | {kind: mcp, name, version?, only?}
  run_config: AgentRunConfigSpec # iteration, concurrency, session, timeout and context policy
  verified_by: [VerificationBinding]
```
Tool sources and explicit tool names form a deduplicated union; qualified-name
collisions fail. Exact-name narrowing is optional. Name-only MCP selection resolves
the tenant's latest Active version once as each attempt starts; explicit versions do
not retarget. An attempt keeps the exact source and discovered definitions for all
its calls; a later attempt, a recovered run or a new invocation resolves again.
Catalog selection never replaces source authorization. Hosted Wyrd tools bind the
same domain handlers as public MCP directly under accepted invocation context,
without self-HTTP, MCP framing or another login.

Selected tools are not exposed tools. A session with any selected built-in or
external tool shows the model exactly three fixed controls, `wyrd.search_tools`,
`wyrd.describe_tool` and `wyrd.tool` (provider names `wyrd_search_tools`,
`wyrd_describe_tool`, `wyrd_tool`), whose schemas and instructions never name or
embed the selection; a session selecting nothing has no tools. Search pages the
selection's IDs (built-in wire names, `<mcp card>.<tool>` for external tools),
summaries, source and effect; describe returns one selected tool's exact schemas.
`wyrd.tool {tool, arguments}` validates the arguments against that tool's schema
and runs it through the same session dispatch, so the call record names the
underlying tool, recipient and provider call ID, and `publish` keeps its replay
anchor. Each control request spends one tool-call allowance; an invocation is
not charged twice. Discovery grants nothing, the controls cannot invoke
themselves, and code execution reaches only the bridge's direct built-ins. Workspace tools remain scoped to
the invocation. External clients use Wyrd's authenticated public MCP; external
sources use the official MCP client with reused connection resources.

Agent context policy defaults to max_context_tokens=300000,
context_overflow=compact and compact_at_percent=90; authors may override the budget,
trigger or select stop. This is a policy cap, not provider-limit discovery. One
Skald accounting owner holds ContextUsage {input_tokens, reserved_output_tokens,
accounting_method: exact|conservative}, compares totals, reserves headroom and
recounts rebuilt requests. Adapters supply only model-specific input calculations
for the complete actual outgoing request, including tools, media and rendered
instructions. Invocation state and existing journal/observability owners retain
accounting; provider-reported usage remains actual consumption.

Prefer native compaction; otherwise make a bounded same-model summary call with
tools disabled. Preserve authoritative instructions, task, recent complete
exchanges, exact references and completed actions. Commit only validated fitting
continuation; do not split call/result groups, silently truncate or loop without
progress. At most one successful compaction serves a pending normal call, with
existing bounded transient retries. Stop/unsupported accounting/impossible input
fails explicitly. Compaction consumes existing allowances and deadlines, emits
before/after accounting and preserves pinned rereads without replaying completed
effects. Native state remains provider-bound; no separate compaction model or
per-provider accounting storage is introduced.

Every declared Agent persists `prompt` as an exact Prompt Card reference:
Path and Sibling forms resolve to the authored Prompt Card, and an inline body
declares as `<agent-name>-prompt` (doctrine 17). Hydrated state therefore
always contains the Agent's Prompt Card without a separate Service component;
a hydrated Agent's `prompt()` returns that Prompt Card, whose `ref` is its
exact identity, and `prompt_ref` / `promptRef` is the stored reference.
Generic state lookup (`state[alias]` / `get` in Python, `get` in Rust and
TypeScript) returns the kind-appropriate hydrated Card. A bundle whose Agent
Prompt has no declared identity is `WYRD_SDK_400_INVALID_STATE_BUNDLE`;
re-declare and pull it again.

`native` calls the Prompt's provider with the executing host's own provider
configuration; server-controlled execution refuses it. `wyrd_gateway` sends
every model call of the bounded tool loop to `<deployment>/<Prompt model>`
through the caller's tenant gateway, with ordinary authorization, capture,
and audit; the deployment is never derived from the Prompt provider. An
invocation may supply a whole replacement route for that invocation only;
it never changes the Card, its hash, or a concurrent invocation.

A structured-output Agent validates every proposed final answer against the
exact response schema its outgoing request sent, after rendering and
`before_model` hooks. An invalid answer (malformed JSON, a non-object, or a
schema violation) is answered with one bounded correction turn citing the
violated rules and schema fragments, and the loop continues: a repair spends
one iteration of `max_iterations`, shared with tool turns. An answer still
invalid on the last iteration ends the run with
`WYRD_AGENT_422_STRUCTURED_INVALID`, which is terminal and never retried; its
message and details carry at most ten schema locations, never reply values,
reply keys, or parser text. A provider refusal without an answer is never
repaired: it ends the run at once with the same code and a fixed diagnostic. The correction is conversation content, captured
under the run's sensitive capture policy, not error or log content.

### Mcp
External MCP connection registration; the remote server owns its tool schemas.
```yaml
spec:
  description?: string
  transport: http
  url: string
  scopes: [string]
  details: { string: NonSecretValue }
```
Card metadata owns name/version; no redundant server_name or per-tool Cards.
Operator server.toml registrations and runtime Mcp Card declarations feed the
same connection resolver. Runtime registration needs no restart. Identical exact
identity/content is a no-op; changed content conflicts under ordinary registry
rules. Use the official MCP SDK for Streamable HTTP, discovery, calls, pagination,
typed results and standard HTTP authorization, including discovery, client
identification/registration, token acquisition and refresh as applicable.
Unauthenticated servers work. No custom bearer/header protocol, credential-binding
schema or raw HTTP-operation mapping replaces MCP. Secrets remain in existing
secure tenant-bound owners, outside Cards and model arguments; never forward Wyrd
caller credentials. Outbound authorization and network policy belong to the
security posture. This registration does not spawn local stdio processes.

### Service
Runtime composition for deployment. **Components are runtime-aliased only.**
Verifier/Trigger/Operator/Audit are peer cards in the deployment
directory, not Service components.
```yaml
spec:
  description?: string
  components: [ServiceComponent] # { alias, ref | path, verified_by: [...] }
  entry_point?: string           # SDK AppState bootstrap module (e.g. `acme.copilot.app:app`).
                                 # Importing it materializes the service's locked card snapshot
                                 # at runtime. Wyrd doesn't import this; the deploy image does.
  verified_by: [VerificationBinding]
  charts?: [DeclaredChart]       # { name, title, visualization, query: inline } — versioned with
                                 # the Service; validated at registration, never executed there.
```

Identity is derived from the Service's `card_ref` and bound on first deploy
contact — no `service_account` field on the spec. See "Runtime identity".

### Runtime identity

#### Two administration planes

Administration is split in two, and an identity belongs to exactly one plane.
The **platform plane** operates the deployment — tenant lifecycle and recovery
of a tenant's administration — through tenantless principals in
`platform.principals`, reached only over `/platform/*` and only with a
platform credential or a session from the deployment's single platform-scope
OIDC connection. The **tenant plane** operates one tenant's resources through
principals under `wyrd.*` behind RLS. A platform principal is never implicitly
authorized over a tenant's resources, a tenant principal can never reach the
platform plane, and neither plane's credential or token is accepted by the
other.

Both planes write their authorization decisions to the one canonical audit
path: the in-memory Scribe outbox into `bifrost.system.audit_log`. Permissions
are blocking; audits are non-blocking: a decision is staged on the shared
Scribe outbox and never delays or fails the operation. A decision records the deciding principal's
stored kind and, when its token was minted from a credential, that
credential's non-secret id.

#### Principal model

Wyrd principals are UUID-backed runtime identities that exist independently of
any credential: issuing, rotating, revoking, or losing a credential never
creates, destroys, or alters a principal or its role grants. Gateway capture
is a server-internal write holding no token, role, or grant; Scribe stamps
each captured row with the verified pair the call ran under. Each `wyrd-server` process stages captures on its one
Scribe outbox, which submits in-process when Scribe runs in the pod
(`WYRD_TARGET`) and otherwise over the peer plane to a live, ready Scribe,
retrying Scribe backpressure. Every terminal call, including one policy refuses
after authentication, stages one non-content `bifrost.gateway.calls` row whatever the
capture policy says. A call recording metadata alone reserves no slot and never
waits: its row is staged unreserved and, when the outbox is full, shed and
counted lost under the tenant, and `GET /admin/gateway/status` reports the
replica's staged and lost counts. A standalone call that captures payload content reserves its outbox slot during
admission, before it is charged or dispatched; while the outbox is full,
admission backs off and retries until the call's deadline, and then refuses the
call with the retryable `WYRD_GATEWAY_429_CAPTURE_STAGING_FULL`. A reserved
capture is never shed. A verification-originated call does not wait for a
capture slot: its capture is staged unreserved and, when the outbox is full,
shed and counted lost. Provider/model admission, quota accounting and per-call
deadlines, including model response time, apply to both. Payload, storage, or deadline failures while the
capture is projected drop it with a counted reason without changing the
answered call. The same outbox submits Verifier results to the
three result tables, attributed to the pair the result was produced under —
the caller's verified pair for a realtime invocation, and the run's subject
with the tenant's `System` principal as actor for a queued run — which Scribe
stamps as `sub_principal_id` and `act_principal_id`; each row names the verified Card as `card_uid` and the
exact Verifier Card as `verifier_card_uid`; a result batch is never dropped for time and is retried under its
own batch id until Scribe acknowledges it. A queued run commits `completed`
only after Scribe acknowledges every row of its selected result; a result
Scribe drops retries the run from its accepted state with
`result_undelivered` within the attempt budget. Gate refuses every public write to
`bifrost.gateway.calls` and the three result tables.
Tenant principal kinds are `TenantAdmin`, `User`, and `Service`, plus the
internal credentialless `System` actor. Agent is a Card kind, not a principal
kind. A `Service` principal is a stable nonhuman account for Services, Agents,
CI, and automation: an administrator creates it explicitly once, the server
assigns its id, and it outlives every release. Registering or re-declaring a
Service or Agent Card creates Card versions only, never a principal, role
grant, or credential. Exact versions are request execution context, not
account identity.

A Service account carries one `workload_restriction`, a closed union:
`{"mode":"unrestricted"}` (the default) or
`{"mode":"family","kind":"Service","name":<card name>}`. A family
restriction limits Card-attributed emission to roots of that
family, and makes the account that family's unique scheduled runtime account
in the tenant; a second live account for the same family conflicts. Setting a
family restriction, at creation or later, additionally requires
tenant-administrative wildcard permission; a role name never proves it.
Restrictions grant no operation authority and do not filter unrelated
registry or table operations. Retain WorkloadRestriction and WorkloadFamily: the
family restriction answers which Service family the account may run as, while
CardPermissionScope answers which target family/version an operation grant may
reach. Neither supplies the other. The same principal and credential run every
release; the SDK supplies its exact workload_uid for attribution. A retained
authorization parent never replaces that root, its owning Card or subject/actor
identity.

| Operation | Surface | What it does |
|---|---|---|
| Create account | `POST /v1/principals`, `wyrd principal credential create-principal` | Atomically creates the account, its scoped role bindings, optional restriction, and first credential, returned once. |
| Replace restriction | `PUT /v1/principals/{principal_id}/workload-restriction`, `wyrd principal credential set-restriction` | Service only; idempotent for an unchanged value; atomically releases and acquires the family association. Id, roles, and credentials are unchanged. |
| Rotate credentials | `POST`/`GET`/`DELETE /v1/principals/{principal_id}/credentials[/{credential_id}]` | Issue, verify, deploy, then revoke the old key; overlap is allowed and releases never require rotation. |
| Register a release | `wyrd declare service.yaml` | Writes Card versions; no principal and no secret. |

#### Configured Service context

A WyrdState application loads a Service-rooted bundle. Workloads and account
family restrictions accept Service only; Agent Cards remain independently
registered components and verification subjects. There is no workload_kind.
The Service account authorizes a family; the bundle supplies an exact release.

Before its first Run/client/writer/telemetry use, state.configure accepts optional
service_name, service_version and deployment_environment. Omitted name/version
come from the loaded Service; explicit values must match it. Environment uses
explicit nonempty input, then nonempty WYRD_DEPLOYMENT_ENVIRONMENT, then null;
explicit empty input is invalid. First successful configure or implicit use
freezes the context, and every later configure conflicts, even after shutdown.
Loading/configuring remains offline and states do not mutate shared clients or
global telemetry resources. Startup injects the same context on all three
telemetry signals and native observations, including records outside a Run.

Root Runs select the Service subject; component Runs select the exact component
and binding occurrence without changing Service/version/environment. The server
resolves each validated subject UID to canonical kind/name/version and the root
UID to Service name/version. Gateway calls, direct/queued verification and
trusted delivery retain that accepted context independently of worker, Verifier
or model identity. Raw OTel labels are retained; owned promoted columns match
the registered Service. Environment is descriptive context, not permission.

Direct and queued verification capture one context
{service_name, service_version, deployment_environment} at acceptance. Queued
work stores it with the accepted execution; both paths write it unchanged to
the result and inputs rows. Nothing else reads it.

#### Telemetry setup ownership

Telemetry supports two setup paths:

- **Wyrd-managed telemetry.** Configure the loaded state once:
  `state.configure()` fixes its context and, by default, installs Wyrd's
  managed OpenTelemetry setup; `telemetry=False` (`{ telemetry: false }` in
  TypeScript) fixes the context only. When the optional OpenTelemetry packages
  are absent, a default `configure()` fails naming them. Rust configures
  through `WyrdState::configure` and installs with
  `wyrd_ai::otel::start_telemetry(&state)`, whose returned handle owns the
  pipeline. Wyrd supplies `service.name`, `service.version` and optional
  `deployment.environment.name` from the frozen state context to its managed
  OpenTelemetry setup, and exports with the state's validated workload context
  and existing authentication.
- **Application-managed telemetry.** The application owns its OpenTelemetry
  providers, resources and lifecycle. It supplies `service.name`,
  `service.version` and optional `deployment.environment.name` on its resources,
  and sends spans, logs and metrics through standard OTLP exporters to Wyrd's
  supported endpoints with supported authentication. This path does not require
  WyrdState, Wyrd's managed setup, or an exporter accepting a state. Wyrd
  does not copy private state configuration into an application-owned provider.

Both paths use the same ingest validation and table projection. An application
may supply the existing workload/subject/Run context where attribution is
wanted; the server validates UIDs, permissions and graph membership. Resource
names and versions never establish Card ownership, and owned promoted identity
columns remain canonical for validated UIDs. When an accepted request supplies
an environment, retain that value as before; without that context, promote the
resource environment with the existing typed stable-key-first fallback, including
on owned telemetry. Preserve raw resource attributes and leave absent environment
null. Environment remains descriptive and grants no permission.

Automatic startup must not silently reuse a provider bound to another state or
replace an application-owned provider. Refuse incompatible startup with existing
`WYRD_SDK_409_TELEMETRY_PROVIDER_EXISTS`; its remediation is to keep the existing
application-managed setup and use the second path. Wyrd never replaces or flushes
that provider. Native state/Run contexts may coexist without multiple ambient
defaults. No new exporter input, public state client accessor, exporter-specific
identity setting or provider pipeline is required.

#### Stock provider SDK context

Python state.http_auth and TypeScript state.httpAuth expose the existing HTTPX/
HTTPX2 and fetch authentication adapters bound to a configured WyrdState. These
are distinct from the existing plain WyrdClient adapters; no new public state
client accessor is needed. Provider clients are constructed once and obtain the
current state/Run snapshot before asynchronous credential refresh. Configured
Service/environment stay fixed; subject/Run come from the active Run, defaulting
to the Service subject outside one. Service/subject/Run context conflicts fail locally
before sending; explicit W3C context retains existing precedence.

The adapters replace placeholder vendor credentials with one current Wyrd bearer
and send x-wyrd-workload-uid, optional x-wyrd-deployment-environment,
wyrd-card-uid, optional wyrd-run-id and trace context. They never mutate a shared
provider client's defaults. Raw token/API-key credential-slot mode with explicit
headers remains supported. Both modes reach the same gateway admission:
validate UID membership before dispatch, derive Service/subject descriptors,
and freeze original context through attempts, streaming and outbox delivery.
Do not trust readable-name headers or cached previous-call context. Wyrd
credentials/context stay at the gateway; existing provider/W3C rules remain.
Provider Batch HTTP operations preserve request origin without new per-item
asynchronous attribution or deduplication machinery.

The normative examples and header contract are in
changes/active/service-identity-and-telemetry/supplements/auth-system.md,
Stock provider SDK context and approved examples. Physical defaults are unchanged.

#### API key → JWT flow

Deploy-time secret injection (Vault Agent, External Secrets Operator, AWS
Secrets Manager CSI driver, etc.) puts the API key into the pod as
`WYRD_API_KEY`. The SDK exchanges it at `POST /auth/token` for a short-lived
JWT (five minutes) and re-exchanges the same durable key when that token nears expiry
or is refused — a machine grant issues no refresh token, so the key in the
secret store is the only renewable authority and revoking it ends renewal.
Renewal authority is a human concern: only a tenant human login returns a
refresh token (a platform login is access-only), and only the public CLI client's refresh token rotates. `/auth/token`
derives `tenant_id` and `principal_id` from the verified API-key record;
no client-supplied tenant header is accepted. The exchange takes an optional
`workload_uid` naming the exact Service root the account runs as; it
selects context only and never changes the account, permissions, or tenant.
The JWT carries the account as the top-level `principal` claim
(`{id, kind, tenant_id}`, no Card), an explicit token-contract version,
validated issuer/audience/subject/time/token identity and credential/delegation
provenance. It carries no `permissions` or `roles`. Optional signed
`permission_ceiling` restricts current server-cached grants; it never grants
access. Ordinary human and unrestricted Service-key tokens add no ceiling;
restricted keys and delegation retain theirs. It also carries an optional `workload_uid`
root, and a required `card_access` limit: `any_registered` for a rootless
User, administrator, or unrestricted Service; `root_required` with the family
snapshot for a rootless family-restricted Service, which permits generic
authorized work but no Card-attributed work; or `scoped` with the exact Card
UID graph of the selected root (depth 16, at most 32 Cards). An unusable root
is refused, never ignored. For delegated tokens (token exchange) an RFC 8693
`act` chain names the actors, the outermost being the current one, each with
its own `workload_uid`. A delegated token's audience is `wyrd` or `bifrost`; a `bifrost`
token is accepted only on the Bifrost ingest and query surfaces.

OTLP is the one exception to exchange-first. A stock OpenTelemetry exporter
carries static headers and cannot renew a token, so the OTLP/HTTP and OTLP/gRPC
endpoints also accept the API key itself in an `x-wyrd-api-key` header. On
**every** such request, before any payload is decoded, the server verifies the
key exactly as the `/auth/token` API-key grant does and resolves the principal,
permissions, and tenant scope that grant's token would carry, without minting
or signing one; the request then runs under the same authorization, audit,
and limits as a bearer caller. A revoked key fails at its next export. `x-wyrd-access-token`
remains valid on OTLP, and no other route accepts `x-wyrd-api-key`. An exporter
is configured only with standard settings, for example
`OTEL_EXPORTER_OTLP_HEADERS=x-wyrd-api-key=<key>`. This stock-exporter path
requires no Wyrd SDK. Optional SDK exporter helpers configure the stock OTLP
exporters with the shared client's current access token on each export; they
reuse that client's credential resolution and refresh rather than introducing
another authentication implementation. Applications may attach those exporters
to their own OpenTelemetry providers. Framework instrumentation remains owned
by the application and framework; Wyrd never discovers or patches frameworks.
A state's managed setup installs one managed global provider; that state's
`flush` and `shutdown` force-flush it before draining the writer, still drain
when it fails, and report the failure as `WYRD_SDK_504_TELEMETRY_FLUSH_TIMEOUT`
or `WYRD_SDK_503_TELEMETRY_FLUSH_FAILED`. A state that never started Bifrost
has no writer to drain, so a telemetry-only program flushes without starting
it. An application-owned provider is never flushed by a state.

Env vars in deployed services:

| Env var | Required? | Source | Used for |
|---|---|---|---|
| `WYRD_API_KEY` | REQUIRED | Deploy environment's secret store (a credential of the stable Service account) | Exchanged at `POST /auth/token` for a short-lived JWT and re-exchanged by the SDK when that token expires or is refused; no refresh token is issued. The JWT names the account, never a Card. |
| `WYRD_WORKLOAD_UID` | OPTIONAL | Deployment config or the loaded WyrdState bundle | Exact Service root the client runs as, sent as the exchange's `workload_uid` and the `x-wyrd-workload-uid` request header. Selects context only. |
| `WYRD_DEPLOYMENT_ENVIRONMENT` | OPTIONAL | Deployment configuration | Default configured workload environment; explicit configure wins, absence remains null. Never authority. |
| `WYRD_SERVER_URL` | REQUIRED | Static config | Wyrd server HTTP base URL (default `http://localhost:8080`). Read by `ClientConfig::from_env`. |
| `WYRD_GRPC_URL` | OPTIONAL | Static config | Wyrd server gRPC endpoint (default `http://localhost:50051`). Read by `ClientConfig::from_env`. |

#### Human sign-in

Company SSO is optional per tenant. A tenant has at most one active OIDC
connection, administered through `/v1/identity/oidc/*`; Wyrd is an OpenID
Connect relying party of that provider (`openidconnect`) and the OAuth 2.0
authorization server for its own clients. The provider authenticates the
person; Wyrd resolves the tenant `User` by verified `(issuer, subject)`, maps
provider groups only to source-qualified scoped bindings in that tenant, and
issues Wyrd tokens. Local User/password login works without any IdP. Provider
tokens are never Wyrd authority. Operator-configured Google/GitHub social
providers sit beside the tenant company connection. Social login only resolves
a previously attached tenant-local identity; admission requires an addressed
invitation or enabled signup that creates a new tenant with its creator as admin.
Explicit fresh-proof linking attaches methods to the same User without merging
accounts. The [security posture](wyrd-security-posture.md#social-admission-account-linking-and-application-mail)
owns provider onboarding, purpose binding, signup, linking, company-SSO policy
and application-mail safeguards.

| Client | OAuth client | Grant | Session holder |
|---|---|---|---|
| Web app | First-party browser session, not a separate OAuth client | Rust-owned company OIDC/social login, local password login or API-key recovery under `/auth/browser` | Opaque HttpOnly session cookie; only its digest and bound authority persist in Postgres; fixed 12-hour absolute lifetime |
| CLI and SDKs | `wyrd-cli`, public | Device authorization (RFC 8628) | `credentials.toml`, owned by `wyrd-client`; refresh token rotates on every use |

CLI device approval accepts a human signed in through an allowed password, company
OIDC or social method and requires explicit user-code approval. Device approval
and its rotating
refresh family retain exactly one original authentication anchor: local User and
password revision, company OIDC connection ID and revision, or social provider
ID/revision and linked identity, plus CLI client binding.
Invalidated anchors refuse renewal without switching methods; local login creates
no synthetic provider connection. Unapproved device records carry no principal
or anchor; expiry, one-use, replay, polling and browser-origin controls remain.

Rust owns browser login transactions, callbacks, session creation, validation,
expiry and revocation. Node renders the UI and forwards its selected tenant
cookie to Rust; the platform console uses a separately scoped platform cookie.
It does not redeem an OAuth code, retain a refresh token/API key,
or encrypt a credential cookie. No UI-specific client secret, encryption key,
environment variable, secret provisioning step, session service or sticky
routing is required. Replicas resolve sessions through the existing Postgres.
The shared Rust client uses `oauth2` for CLI/SDK flows, so Rust, Python and
TypeScript share one implementation. The four OAuth form
endpoints (`POST /auth/token`, `/auth/platform/token`,
`/auth/device_authorization`, and `/auth/revoke`) take form bodies, refuse
with RFC 6749 §5.2 JSON, and are the one exception to `WyrdError`
problem+json; their successes keep their own standard shapes (RFC 6749 §5.1
tokens, the RFC 8628 §3.2 device response, an empty RFC 7009 revocation
`200`). First-party browser-session operations are not OAuth token endpoints:
`POST /auth/browser/login` begins a bound tenant provider login;
`POST /auth/browser/api-key` verifies a recovery key and establishes a session;
`GET /auth/browser/session` returns only live browser-safe session metadata,
optionally filtered by tenant route key; and `POST /auth/browser/logout`
revokes the selected session. They use typed Rust contracts and Wyrd errors.
The shared `GET /auth/callback` completes a bound company-provider login; browser
completion creates the session and redirects to the fixed tenant page, while
device and provider-test completions retain their own behavior. There is no
separate Node `/login/callback` OAuth-code exchange or UI refresh-token flow.
Operator social providers use provider-specific Rust callbacks and the same
transaction/session ownership.
Deployed Services and Agents keep their own API keys or workload assertions;
human SSO never replaces or disables them.

Local password sign-in is the provider-free human path. An administrator
holding User management and tenant administration creates a User directly
(`POST /v1/principals/users`: username, password and explicit role/scope
assignments; `wyrd principal user create`), provisions recipient-addressed
invitations with explicit role/scope
assignments (`POST
/v1/principals/users/invitations`, one 24-hour single-use link per recipient,
returned once for copying; `wyrd principal user invite`) and, for recovery, a reset code (`POST
/v1/principals/users/{principal_id}/password-reset`, 15 minutes). Reset codes
are delivered out of band and never appear in URLs. When the operator configures SMTP, Wyrd
also emails each link after the invitation commits and reports per-recipient
relay acceptance/failure; pending/resend/revoke handling follows the security
posture. Without SMTP, administrators deliver the copied links themselves. `POST
/auth/browser/password/signup` redeems an invitation into a tenant User with
a canonical tenant-local username; `/login`, `/change` and `/reset` verify,
replace or reset the password. Rust stores only an Argon2id verifier,
bounds failures per account and per source, and ends every local session of
the User on change or reset; reset never signs in. `wyrd-server setup`
requires a named tenant-local human admin (`--admin-username` and hidden password
prompt or `--admin-password-stdin`, optional unverified `--admin-email`) before
claiming the tenant. It reuses human-owner provisioning, retains its separate
automation/recovery credential result and returns login URL/username, never the
password. Completed reruns never reset a password or duplicate an admin;
interrupted operator-authorized recovery cannot activate ownerless. Provider-only Users initially have no password; adding one
requires fresh current-method proof. Accounts are never linked by email or username. There is
no OAuth password grant. Verified-email/password and Google/GitHub public signup,
when usable, reuse tenant provisioning with a human administrator instead of a
platform principal or bootstrap key. Passwords use one 15–128-character NFC
validator for setup, creation, invitation, change, reset and password-add, with
blocklist and Argon2id; permit paste/managers without composition or rotation rules.

Private defaults enable password but disable signup, with no SMTP/providers.
Local public signup requires signup/password enabled plus SMTP: email proof first,
then username/password and workspace confirmation. Public social creation also
requires a verified contact, from validated provider proof or a bound Wyrd email
challenge; returning login and invitation acceptance do not. Invitation possession
never verifies its recipient address. Local creation yields a verified contact and
password-anchored session; social creation need not add a password. Rust advertises
returning and acquisition methods separately and rechecks them at start/completion;
root/login/invitation/device pages offer only those advertised capabilities.

At root, verified-email workspace discovery is available with SMTP alongside direct
workspace URL/key entry and existing live-session enumeration. Generic requests
disclose nothing; browser-bound proof permits bounded deduplicated active login
links, never User IDs, sessions or membership authority. A minimal platform HMAC
email projection points to tenant-qualified Users/contact revisions; validate the
live tenant, User and current verified contact through their owners before revealing
a link. Stale/unavailable validation fails closed; projection lag may omit links.
Every workspace still requires its own allowed authentication. No global person
account or email-based linking is introduced.

A freshly authenticated User can separately verify/replace a recovery contact;
setup and invitation remain usable offline without it. With SMTP and password
allowed, a workspace + username reset request returns generic `202` for all
accounts and sends only to eligible existing password Users' verified contacts.
Codes are manual input, never URLs; expiry, one-use redemption and password-revision
invalidation remain. Reset never signs in, adds a password or bypasses company SSO;
notify on success and keep API keys unchanged. Without SMTP/contact use admin-issued
codes. Proofs are purpose/browser-bound; email proofs last fifteen minutes and
completion/discovery-read cookies five minutes. The security posture owns replay,
contact/projection RLS, enumeration resistance and bounded transient mail sends. Shared provider and SMTP setup is
operator administration; tenant admins manage company SSO and tenant login policy.

`GET /v1/principals/me` returns the calling User's safe profile: principal,
tenant, username, display name, the User's own email, authentication method and
effective permissions. It never returns another principal's email. Users
list, create and revoke their own keys through the existing
`/v1/principals/{principal_id}/credentials` routes under
`personal_credentials:read|write`; creation requires a human login in the last
five minutes, a name, a nonempty permission ceiling and an explicit expiry of
at most 365 days. The UI page `/t/{tenant}/settings/account` and the SDK
`Principals.me` / `list_credentials_page` projections use these routes; MCP
exposes own-key metadata and revoke but never issues a secret.

Browser session cookies contain only random identifiers. Records store their
digests, tenant/principal, absolute expiry/revocation and exactly one anchor,
not recoverable credentials: the exact company-connection revision of an SSO
session, social provider ID/revision and linked identity, the recovery-credential
reference of a recovery session, or the local User's password revision of a password session. Recovery logout revokes
only its browser session. Rust checks current authority on browser requests
against that anchor and current allowed-method policy. Social sessions require
an enabled exact provider revision and live identity; company SSO requires the
exact Active connection. Requiring company SSO also refuses password/social
browser sessions and CLI renewal; existing API-key and recovery policy remains.
Current grant and token-ceiling semantics remain unchanged. Login transactions
expire in five minutes and tenant sessions in twelve hours, with no sliding renewal. Protected tenant `/v1`
HTTP APIs accept exactly one selected browser cookie through the existing
principal/permission/audit boundary; ambiguous multiple session cookies are
refused. Only metadata enumeration accepts multiple tenant sessions. Other
protocol surfaces do not inherit cookie auth.
An explicit access-token header always takes the bearer path and never falls
back to a cookie after refusal. Cookie-authenticated mutations require exact
trusted Origin checks; provider callback correlation remains transaction-bound.
Production cookies are host-only, HttpOnly, Secure and SameSite=Lax, with the
existing loopback-development exception. No API key or OAuth token reaches
browser cookies, page data, URLs or JavaScript, with one exception: a
personal key the User just created is shown once from the authenticated,
no-store POST action result and is never in the initial page load, history,
storage, URLs, logs, telemetry, captures or cookies. Store failure is unavailable,
not anonymous success. Prior credential-bearing UI cookies require re-login;
no plaintext-cookie compatibility path is retained.

The human platform console is `/platform`, headed **Platform admin**; tenant
administrators remain **workspace admin**. Existing tenantless platform principals,
`PlatformLogin` and `PlatformLoginRequest` own platform SSO, restricted to
pre-registered operators pinned to issuer/subject. Installs without an IdP use
platform-user passwords under the shared 15-character minimum. The Rust
first-party browser-session owner supplies a distinct host-only Secure, HttpOnly,
SameSite=Lax platform cookie scoped to `/platform`, with 15-minute idle and
eight-hour absolute expiry. Platform and tenant sessions never cross planes.
Fresh same-operator re-authentication precedes destructive console actions;
platform MFA belongs to the IdP. Detailed anchors, invalidation, persistence and
freshness are owned by the
[security posture](wyrd-security-posture.md#platform-console-browser-sessions).
The global/bootstrap administrative key remains CLI/API break-glass and never
enters the browser or Node.

Same-origin hosting reserves exact `/platform` and `/platform/ui` plus its subtree
for SvelteKit console pages/actions. Other `/platform/*` paths remain Rust HTTP
APIs, including browser operations under `/platform/browser/*`. Nginx exact matches for `/platform` and `/platform/ui` and a `^~` prefix
for `/platform/ui/` take precedence over the existing API regex; no API is renamed, no
`admin` alias is introduced and no Accept-header routing is used. The Node BFF
forwards the platform cookie to Rust, which owns login/callback exchange,
re-authentication, session resolution and management authorization.

#### GitHub App association

A tenant connects to GitHub.com through its documented App installation and
OAuth flow, associating one installation of the deployment's GitHub App with the tenant; it creates no principal, Card or
binding. The association is the tenant's single
`wyrd.github_installations` slot, served at `/v1/integrations/github`
(read, connect, disconnect) with the browser `setup` and `callback`
redirects and the unauthenticated, signature-verified `webhook`. Association
happens only at the callback, after GitHub confirms the installation belongs
to this App, is not suspended and is reachable by the authorizing user; the
view returns the configured host and App, state, installation id and the
selected repositories that user could reach. Installation events suspend,
resume, narrow or release the slot. Work that needs a repository asks the
server for an installation token at the moment of use; repository access is
the conjunction of the association, the selection and GitHub's current
answer. Security controls are in
[GitHub App association](wyrd-security-posture.md#github-app-association).

#### Cross-service delegation

The API key is exchanged at `/auth/token`, or once at
`/auth/browser/api-key` for a revocable first-party browser recovery session.
Other API requests use their scoped access token or explicit browser-session
boundary, with one exception: public gateway ingress (the OpenAI-compatible,
Anthropic Messages,
and Gemini `GenerateContent` inference routes) accepts a `wyrd_sk_` key in its
existing credential headers for stock clients that hold only a static key. The
server exchanges it through the same API-key grant, reuses the minted token per
key hash for at most 60 seconds, and authorizes the call as that token's
principal. `/mcp`, `/v1` management, and Bifrost do not gain it. The JWT
— not the API key — is what travels on cross-service calls in the dedicated
`X-Wyrd-Access-Token: Bearer <jwt>` header. The JWT must be a **delegated**
Wyrd token: its top-level `principal` identifies the subject being acted
for, and its `act` chain identifies the actor(s) acting for it, the
outermost being the calling Service. Its signed `permission_ceiling` freezes the
exact intersection of actor/subject authority and inherited restrictions at
exchange; each request also checks current grants for every participant. The
`act` chain preserves attribution and identifies those constrained actors.
An exchange whose complete intersection cannot be represented by the existing
token scopes is refused before signing, without silent attenuation or new
authority. Mixed broad and explicit input grants alone are not a refusal:
the complete result must be unrepresentable. The application's own `Authorization` header belongs to
the application and is never read or written by the SDK or by Wyrd.
`Wyrd-Caller-Identity` is rejected legacy — do not reintroduce.

A public gateway ingress request may carry a per-request fallback in the
optional `wyrd-gateway-fallback` header: unpadded base64url over the JCS UTF-8
serialization of a `GatewayFallbackOverride`, at most 8 KiB encoded and 4 KiB
decoded. The ingress authenticates the caller before parsing the header,
refuses a repeated, malformed, oversized, empty, duplicated, or self-listing
value with `WYRD_GATEWAY_400_INVALID_REQUEST` naming `fallback` before any
dispatch, and consumes the header without forwarding it to a provider. Without
the header, tenant fallback policy applies unchanged.

```
POST /charge HTTP/1.1
Host: billing-svc.acme.svc.cluster.local
X-Wyrd-Access-Token: Bearer <delegated Wyrd JWT — principal=subject, act=actor chain>
Wyrd-Request-Id:     <UUIDv7>                     ← SDK adds; request correlator
Authorization: Bearer <app's own token>           ← app's own auth; Wyrd never reads
Content-Type: application/json

{ "amount": 100 }
```

#### Gateway quota enforcement

Gateway request, token, concurrency and spending-budget checks use a per-server
cache of tenant policy, refreshed shared usage and pending local reservations.
Each server reserves atomically against its local view before provider dispatch.
Admission and settlement run in process memory and never await PostgreSQL on a
held view. A tenant with no current shared view awaits one read-through load,
shared by its concurrent calls and bounded by the call's deadline, then is
admitted or denied as usual. The existing Gateway background lifecycle persists
shared usage as per-server aggregates (window counts, concurrency leases and one
absolute spend total per budget subject, target and period), never per-call
rows, and
refreshes shared state; a usage change another server commits is announced on
`LISTEN`/`NOTIFY` and reloads that tenant's view in the background. This
guarantee excludes explicit authentication/token exchanges and administration.

Enforcement across servers is approximate, including monetary budgets. A
configured quota is not a strict cluster-wide ceiling: delayed visibility and
loss of unflushed usage on abrupt process death can permit overshoot. Pending
usage is memory-owned; no crash-safe local ledger is required. Background writes
preserve tenant isolation and combine server contributions without losing local
pending reservations or double-counting retried/committed updates. Local
concurrency releases when execution ends, including stream completion.

A cache miss never refuses a valid request. A read-through load that storage
fails, or full pending-accounting state, refuses quota-covered work before
dispatch with retryable `503 WYRD_SERVER_503_SERVICE_UNAVAILABLE`. Unknown
policy is not assumed unrestricted. Buffers and background work remain bounded
under the existing Gateway lifecycle, and normal shutdown drains accepted work;
an expired shutdown deadline may lose unflushed usage.

These approximate quota rules never relax permission checks, tenant isolation,
credential handling, or the capture-slot reservation required before dispatch.

#### Gateway pricing and status

The server refreshes the genai-prices catalog in the background on
`[gateway.price_catalog]`'s interval (hourly by default), validates each
document, stores each content revision once, and activates the newest for
analytics on every replica; a replica that cannot reach the source adopts the
newest revision another stored. A failed refresh keeps the last-good revision
and its age. No request fetches a price.

Each call is valued twice from memory at admission. Analytics uses the tenant's
active pricing versions, which override the catalog, then the active catalog
revision; it fills `cost`, `currency` and `pricing_versions`. Enforcement uses
the same tenant versions, then the catalog revision `catalog_revision` the
governance policy pinned: a governance `PUT` with a budget or with
`unknown_cost: reject` pins the revision active at that moment and any other
policy pins none, so a catalog refresh never changes what an existing budget
charges until the policy is saved again. `budget_cost`, `budget_currency` and
`budget_pricing_versions` are set only when enforcement differs from
analytics. A call with no usable price keeps a null cost, never zero. Without one,
work a rejecting budget covers, or any work when `unknown_cost` is `reject`,
is refused before dispatch; a report-only budget admits it with an unknown
cost. Tiered rates
apply by input token count. A usage dimension no rate names leaves the call
unpriced, except a subset such as cached input, which its parent's rate
already charges; a subset with its own rate is charged at it and removed from
its parent, so nothing is counted twice.

Tenant price versions are immutable, append-only history. A price change is a
new version with its own effective time; the version in force is the latest
active one effective at or before admission, and each call keeps the version
and cost it was admitted under. A stored version's content (model, version,
currency, effective time, rates) is written once and never rewritten:
resending a version with identical content is accepted and writes nothing,
and resending it with different content is refused with
`WYRD_GATEWAY_409_RESOURCE_CONFLICT`. Eligibility is the separate `active`
column, not part of the stored entry; retiring a model's versions, omitting a
version from a governance `PUT`, or deleting governance sets only `active`.

`GET /admin/gateway/status` (also MCP `gateway.get_status`, `wyrd gateway status`
and each SDK) needs `gateway:read` and reports what this replica's enforcement
owners hold: catalog source, state (`current`, `stale` past two intervals, or
`unavailable`), revision and age; the pinned enforcement revision; the
analytics and enforcement price in force per model; one quota entry per limit
measure and budget with limit, consumption, remaining, reset, currency and the
refusal code a covered call meets (null for a budget that only reports),
always labelled approximate with its
refresh time; replica-local deployment cooldown; and recording counts.
Unknown values stay null. Status is not a strict cluster-wide total.

The administration screens read bounded views instead of status, each needing
`gateway:read` and costing a fixed number of flat SQL statements on one tenant
transaction plus facts this replica holds in memory; none loads the runtime
snapshot or opens a credential through KMS. Overview and credentials read one
statement; Deployments two (the deployment page with credential state, then the
policy row for fallback); Controls three (the policy row, the active pricing
currency, the page of deployment models); Pricing four (the policy row, the
active currency, the page of model identities, then one price batch for the
shown models and an opened model beyond them, skipped when empty) and a fifth
for the opened model's history. No view packs a page into SQL-built JSON.
`GET /admin/gateway/views/{overview,deployments,controls,pricing,credentials}`
page by name with `after` and `limit` (1–200, default 200) and answer `next`;
`pricing` also takes `model` for one model's version history, newest first,
paged by `before`; `credentials` also takes `name` to read just that
credential, so a key linked from a deployment beyond the first page still
shows. Controls carries governance without pricing. Section writes
need `gateway:write`: `PATCH /admin/gateway/governance-policy` replaces only the
named `limits`, `budgets` or `unknown_cost`; `POST /admin/gateway/model-prices`
adds one tenant version (the server names it and refuses a clashing start or a
second currency); `POST /admin/gateway/model-prices/retire` deactivates one
model's versions, which are retained. A full governance `PUT` writes pricing in
one set-based statement, so its cost does not grow with retained history.
`GET /principals/choices` (`service_accounts:write`) pages assignable principals
as id and label only, or resolves up to 200 `ids` in one batch, for subject
pickers. `bifrost.gateway.calls` carries `requested_deployment`, the requested
model's deployment as a Bloom-filtered scalar, so a deployment filter prunes
other deployments' files; a warehouse holding the older built-in schema is
rebuilt under the built-in schema rule.

A spending budget (`GatewayBudget`) names its `subject`, its `target`
(`all`, one deployment, or one model), its `period` and a positive amount;
at most one budget exists per subject, target and period. Every provider
attempt, including a chargeable failed or fallback attempt, counts against the
budgets whose target matches its actual deployment and model. An omitted
`on_exhaustion` is `allow_and_report`, which reports an exhausted budget
without refusing; only an explicit `reject` refuses new covered calls.
Admission checks each fallback candidate before dispatch: an exhausted
rejecting budget removes only the candidates it covers, and the call is
refused only when no candidate remains. An unpriced candidate's cost stays
unknown; it is admitted unless a rejecting budget covers it or `unknown_cost`
is `reject`, because a rejecting budget needs a bounded maximum cost. A
report-only budget's spend counts only the known cost of the attempts it
covers, so an unpriced attempt adds nothing to it and its cost stays
unknown on its call and attempt records. `unknown_cost` stays a separate setting.

#### Tenant resource policy and pricing

Wyrd carries generic, versioned resource-policy and pricing contracts
(`wyrd_spec::tenant_policy`). Core ships no plan names, prices or included
commercial allowances. Operators supply values through these contracts, and
enterprise billing owns agreements, invoices and payments.

- **Shared primitives** (`wyrd_spec::accounting`). `Decimal` is the one
  non-negative exact decimal carried as canonical text, used by Gateway prices
  and costs and by resource pricing. `AccountingPeriod` is `calendar_day_utc`
  or `calendar_month_utc`. `BudgetExhaustionAction` is `allow_and_report`
  (the default when omitted) or `reject`. Currencies reuse the Gateway
  `CurrencyCode`.
- **Tenant policy.** `TenantPolicyDocument` is
  `{"schema_version": "1", "spec": TenantPolicyV1}`, where `TenantPolicyV1`
  holds `resources` and the tenant's Gateway `gateway` governance. A
  `TenantPolicyRevision` pins one immutable server-minted
  `TenantPolicyRevisionId`, its tenant, its PostgreSQL-derived `effective_from`
  and the document. The document's schema version, the policy revision, the
  usage meter version and Gateway price versions are independent identities.
  An incompatible definition needs a new schema version.
- **Resources** (`TenantResourcePolicyV1`). Every field is optional:
  - `bifrost_ingress` (`IngressBudget`: period, positive bytes, action) limits
    accepted logical Bifrost data per UTC period.
  - `object_storage` (`StorageCapacityBudget`: positive bytes, action) limits
    current retained standalone-object bytes, with no period.
  - `default_retention` is an `ExpirationHorizon`; absent retains.
  - `retention` holds exact-table `TableRetentionRule`s, at most one per
    table. A horizon selects that duration, an explicit `null` retains, and a
    table without a rule inherits the default. Retention reaches only eligible
    Bifrost tables, under the existing expiration owner and its minimums. It
    never expires Cards or standalone Files.
  - `member_limit` is a positive tenant-member count enforced by the
    membership provisioning owner. It is not a byte counter.

  An absent budget is not configured. Budgets never reset when the policy
  changes. Operator rules use the same types, are stored apart from the tenant
  document under operator-only authority, and are evaluated alongside it. A
  tenant edit cannot relax them: the smaller member limit applies, and each
  budget is decided against both sources, the most severe answer winning.
  Operator retention is a ceiling. A tenant-owned table's effective horizon is
  the shorter of the tenant's choice and the operator's; a tenant retain does
  not lift an operator horizon, an operator rule with `null` lifts the
  operator default for that table, and table minimums still bind.
  Deployment-configured tables keep their declared horizon.
- **Resource pricing.** `UsagePricingDocument` is
  `{"schema_version": "1", "spec": UsagePricing}`, and each
  `UsagePricingRevision` has its own `UsagePricingRevisionId`. `UsagePricing`
  has a `currency`, a monthly `base_fee`, an optional `bifrost_ingress`
  (`IngressPricing`: `included_bytes` plus an overage `ByteRate`, an exact
  `amount` per explicit `per_bytes` denominator) and an optional
  `object_storage` (`StoragePricing`: `included_gib_month` and
  `overage_per_gib_month`). Zero amounts are valid. An absent category has no
  configured charge, and no pricing means no estimate. Included amounts never
  refuse work; only budgets do. One pricing revision applies to a whole UTC
  calendar month, and a change takes effect the next month without
  repricing or proration. A usage report of exactly one UTC calendar month
  carries a `UsageEstimate` under that month's revision: base, ingress,
  storage and total amounts as exact decimals at the Gateway cost precision
  (12 fractional digits, truncated). An unpriced category is zero; a charge
  whose usage is not completely measured is `null`, and so is the total.
- **Serving snapshot.** `TenantPolicySnapshot` (`schema_version` `"1"`) is
  derived, rebuildable state assembled on read from the tenant's effective
  policy revision and live PostgreSQL budget tables. It carries the effective
  policy revision, the meter version, and optional current-day ingress,
  current-month ingress and current-storage slots with their real source
  timestamps. It has no history, and a missing slot is unknown, never zero.

Documents decode with unknown fields refused. `TenantPolicyDocument::validate`
refuses an out-of-range horizon, a duplicated retention table, and any Gateway
governance violation, which it reports under `gateway.`. The server write
owner validates each retention table name with the Bifrost table-name owner
(`TableRef::parse_fqn`) and reports the offending
`resources.retention[i].table`.

Administration keeps each section with its existing owner. Tenant
administrators read the effective policy at `GET /v1/tenant/policy`
(`policy:read`) and replace their own budgets and member limit at
`PUT /v1/tenant/policy/resources` (`policy:write`) at an expected revision;
retention is written through the table expiration routes and Gateway
governance through the Gateway routes, each advancing the revision in the
same transaction that stores its section. Platform operators read and replace
the operator rules, retention ceilings included, at
`/platform/tenants/{tenant_id}/policy` and schedule pricing at
`/platform/tenants/{tenant_id}/pricing`. Every write, from any source, mints
one new effective revision; a stale expected revision is refused with 409 and
changes nothing.

Each replica caches tenants' effective rules and derived serving snapshot
lazily. A cache hit answers budget admission with no SQL; concurrent misses
share one bounded PostgreSQL read (`tenant_policy_entries`) that joins
`wyrd.tenant_policies` with live active-period per-server ingress sums from
`wyrd.tenant_ingress_budget_usage` (synced every 5–10s from each pod's
in-memory Scribe acceptance counter) and current reconciled standalone bytes
from `wyrd.tenant_storage_summary` (written solely by the hourly storage
reconciler), with zero Oracle queries. Committed policy updates or deletions,
storage summary updates, and ingress syncs that change a budgeted tenant's
synced bytes hint the tenant on `wyrd_tenant_policy` (unchanged ingress
heartbeats update freshness without emitting a hint). Each replica's listener
marks hinted cached tenants dirty; a bounded background pull re-reads dirty
tenants in batches (up to 256 every second) using the same single combined
query, and a 60-second fallback reconciliation marks every cached tenant dirty
so a dropped hint heals without reviving evicted entries or overwriting a newer
fill. Because budget admission reads cached rules and synced control-plane
totals, `reject` budgets are enforced eventually across replicas. Each slot
carries its real source timestamp (`updated_at` for ingress, `measured_at` for
storage), remains absent when unmeasured, and counts only inside its own period
and within its per-resource staleness TTL (5 minutes for `bifrost_ingress`, 2
hours for `object_storage`), after which an expired slot becomes unmeasured and
emits a staleness metric rather than enforcing stale values indefinitely.

#### Request correlator — `Wyrd-Request-Id`

A Wyrd-owned, request-scoped opaque ID that joins every hop of a logical
request for audit and replay. It identifies one logical request; W3C trace
context (below) orders behavior causally across requests and services.
The two are complementary and neither replaces the other: audit and replay
join on the request id, and the trace timeline follows `traceparent`.

Contract:

- Opaque UUIDv7 minted by Wyrd at first sighting.
- Propagated unchanged by Wyrd SDK middleware on outbound calls. Never
  mutated, never re-minted mid-request.
- Every Wyrd-emitted observation carries it as a label.
- Ancestry of any request (service1 → service2 → service3) is
  reconstructable by joining observations on this ID; per-hop caller
  identity comes from the verified `X-Wyrd-Access-Token` JWT at each
  call (top-level `principal` is the subject acted for, `act` chain is the
  actor path).

Storage, query, and CEL surfaces must preserve this correlator and may not
introduce a competing request identity.

#### Trace context — W3C `traceparent` and `tracestate`

Every Wyrd SDK sends the caller's active OpenTelemetry span as W3C
`traceparent`/`tracestate` on each HTTP and gRPC request, and its managed
telemetry setup installs the W3C trace-context propagator, so standard
instrumentation carries the same trace to the next service. A queued Bifrost
write records a `bifrost.enqueue` PRODUCER span in the caller's own tracer;
the server's `bifrost.gate.write` CONSUMER span links each batch's producers.

The server continues a valid inbound trace as the parent of its request span
(HTTP, gRPC, MCP, and the OpenAI-compatible gateway) and ignores a malformed
one. Verification, its agent checks, and their gateway calls stay in that
trace; deferred Verifier runs link to the request that enqueued them rather
than becoming its children.

Server spans export from one tracer provider to up to three destinations:

- The operator's configured trace backend (`WYRD_OTLP_ENDPOINT`) receives
  the server spans its own sampler samples: 1% of traces by default, or the
  validated `WYRD_OTLP_SAMPLE_RATIO` in `[0, 1]`, where `0` exports none and
  `1` exports all. Without an endpoint nothing is exported to an operator.
  No client-supplied field, including the inbound sampled flag, trace id,
  and `tracestate`, changes what the operator receives. The operator's span
  verbosity is `WYRD_TRACE_FILTER` (default `info`), separate from the log
  filter `WYRD_LOG`/`RUST_LOG`; neither filter nor the ratio can remove a
  tenant copy, because catalog spans and events at `info` or above always
  record. Logs are written whatever the sampling decision, so an error in
  an unsampled request is still logged inside its request span. At `info`
  a direct verification opens only the request span,
  `verification.execute`, the GenAI spans, `gateway.call`,
  `gateway.execute`, and `gateway.attempt`; its in-process phases
  (`verification.handle`, `verification.load`, `verification.engine`, the
  hosted workspace's `verification.workspace.open`, per-file
  `verification.workspace.stage`, and `verification.workspace.install`, and
  the gateway's authorize, route, admit, translate, account, and capture
  spans) are `debug` spans, whose timing the phase metrics already carry.
- A server span whose parent or one of whose links is a sampled client span
  also writes, with its catalog descendants, to the requesting tenant's
  `bifrost.traces.spans` on the process Scribe outbox, with the same trace,
  span, and parent ids. A continued request's spans therefore form one tree
  with the client's, and a queued write's `bifrost.gate.write` CONSUMER span,
  which reaches the server with its producers as links and no `traceparent`,
  reads back as a trace linked to them. A queued Verifier run stores its
  enqueuing span and that span's sampled flag with the execution, so every
  attempt, including a reclaimed one, starts a trace linked to it that is
  attributed to the enqueuing principal with SYSTEM as actor; a sampled
  caller's attempt, its catalog descendants, and its gateway calls' captured
  attempts read back from the enqueuing trace's timeline. The tenant copy carries only the
  behavior-span catalog — the request span, `verification.*`, the Agent
  loop's `invoke_agent` and `execute_tool`, one OpenTelemetry GenAI
  inference span per model call named after its `gen_ai.operation.name`
  (`chat`, `generate_content`, or `embeddings`), `gateway.*` except
  `gateway.attempt`, `bifrost.gate.*`, `bifrost.oracle.query`, and OTLP
  ingest — at `info` or above, and only spans
  whose ancestors up to the span that opened the copy are all catalog
  spans. A catalog span below `info`, recorded only at higher operator
  verbosity, is not copied: its copied children name its nearest copied
  ancestor as their parent, so the tenant copy is the same at every
  operator verbosity. It keeps only safe
  attributes (`wyrd.*`, `gen_ai.*`, and HTTP, RPC, and error semantic
  conventions); the tenant id is never a span attribute. The copy is
  non-blocking and never fails the request, and it works with or without an
  operator endpoint and at operator ratio `0`.
- With `WYRD_SELF_COLLECT_SERVER_TRACES=true`, the operator-sampled spans of
  request work whose names are in the registered server-operation catalog
  (`wyrd_spec::platform_telemetry::OPERATIONS`) are also written as safe
  platform diagnostics to the system owner's `bifrost.traces.spans`, with no
  external endpoint needed. Each record is rebuilt from the closed
  `DiagnosticPolicy` fields (opaque ids, timing, operation, subsystem, closed
  outcome, HTTP method and status, stable error code) and the writer's own
  `wyrd-server` service name, version, replica and role; nothing is copied from
  span attributes, events, links, status text, trace state or resource. Work
  inside `wyrd_telemetry::diagnostic_work`, which the diagnostic writer and
  reader open, is never projected. Platform administrators read these through
  `/platform/telemetry/traces/*` (`wyrd_client::Platform::search_traces` and
  `server_trace`); tenants never see them, and disabling collection or the
  operator ratio leaves the tenant copy unchanged.

Operator export uses the stock OpenTelemetry batch processor and its bounded,
non-blocking queue; a full queue drops spans rather than delaying requests.
The SDK logs one `BatchSpanProcessor.SpanDroppingStarted` warning at the
first drop and the exact lifetime `dropped_span_count` at orderly shutdown.
There is no live dropped-span count; filtering `opentelemetry_sdk` warnings
or abrupt termination removes these signals. Each export call that fails
increments `wyrd_trace_export_failed_batches_total`; a failed batch is not a
count of lost spans. Export failure, stall, or saturation never changes a
request's result or its tenant copy, whose loss is counted separately by the
Scribe outbox. Head sampling cannot promise a trace for every failing
request.

`Bifrost::trace_timeline` (and its Python and TypeScript projections) reads
one trace's spans from `bifrost.traces.spans`, plus traces linking directly to
it, in start-time order, scoped to the caller's tenant.

#### Observation identity — `Card → Run → Observation`

How Card-correlated telemetry ties to a Run and a Card, and how the server
resolves it. A Run is one client application invocation with one `run_id`;
each correlated row names its own exact subject Card. A telemetry row may omit
Card correlation; when supplied, the `(card_uid, run_id)` pair anchors it to
that subject and invocation. The server owns resolution of that identity.

**A principal is not a card.** A Service account runs as one selected root
Card (its `workload_uid`) per request context, but a Service card *nests components* — each a card in its own
right (e.g. Model A, Model B, a Prompt; `Service.components`). One
`state.run()` opens one invocation and one `run_id`, initially scoped to the
root Service Card. The first-class SDKs may select an initial hydrated Card
alias when opening the run, and `for_card(alias)` returns an immutable
Card-scoped view of that same invocation for multi-component work. Views for
different components share the `run_id` and the JWT, but each row carries its
view's exact subject `card_uid`. Switching Cards never requires a distinct Run
ID, and the request's root Card cannot say which card a correlated record
belongs to — the subject Card must be carried on that row. Generic telemetry
may omit a subject Card.

Run-scoped caller-table writes use `run.bifrost.write(row)` for the state's
shared active table, or `write_to(table, row)` (`writeTo` in TypeScript) for a
named `bifrost.datasets.<name>` destination without changing that binding.
Rust uses its normal method accessor. With no chosen startup table, a root
Service's sole declared table becomes active; no or multiple declarations
infer none. Describing the inferred table is a startup precondition: failure
prevents that state's entire Bifrost writer from starting, including fixed-table
observations, while ordinary verification and the server remain available.
The existing failed-start retry and closed-state rules apply. Missing active
selection returns `WYRD_VALA_412_NO_ACTIVE_TABLE`; scoped writes outside
`bifrost.datasets` return `WYRD_SDK_400_INVALID_OBSERVATION`.
The state projects Bifrost's existing table-switch operation. Every Run shares
the binding; callers needing distinct concurrent destinations use named writes.
Each admitted row retains its destination, exact subject Card UID and Run ID.
Switching retains prior table producers in the same shutdown drain. Write
return means buffered submission, not durable admission or complete row-schema
validation; successful state shutdown is the existing drain barrier. Fixed
system destinations, direct Bifrost operations and authorization are unchanged.

Python `Run` values are synchronous context managers for optional ambient span
correlation. Entering a scope best-effort attaches the selected Card UID and
run ID to Python OpenTelemetry context, annotates an active recording span,
and lets an idempotently installed span processor copy `wyrd.card_uid` and
`wyrd.run_id` onto spans created inside the scope. Exiting restores the prior
context. Missing or incompatible Python OpenTelemetry support and enrichment
failures are no-ops; they never fail application execution or explicit Wyrd
observation emission. Card lookup and authorization remain strict. The scope
does not create, end, flush, or persist a Run or span. Signal-specific log and
metric enrichment is not implied.

A view identifies itself by the alias it was opened with (`alias`; the root
Service view is `root`); the state returns the exact typed `CardRef` for an
alias. `run.observe.verify(verifier, inputs)` and
`run.observe.submit(verifier, inputs)` judge the view's subject: the client
resolves the named Verifier among those bound in `verified_by` to that subject
in the hydrated graph, validates named inputs against its slots, hashes
files, obtains plans for missing ones from `POST /v1/verification/evidence`
sends each missing body to its plan's target and completes it through
`POST /v1/cards/upload/{upload_id}/complete`, and calls
`POST /v1/verification/execute` (once, without replay, returning the typed
`VerificationResult`) or `POST /v1/verification/enqueue` (returning a
`VerificationExecution` handle). `submit` on a Window Verifier records its
samples through the drift observation path and returns `Recorded`. An unbound
name (`WYRD_SDK_404_UNKNOWN_VERIFIER`) or an input its slots refuse
(`WYRD_VERIFICATION_400_INPUT_INVALID`) fails locally before any network IO,
and a `failed` verdict is an ordinary return. `VerificationExecution.connect`
rebuilds a handle from an execution ID in any process. Binding inspection
remains a server HTTP and MCP surface, and verification history is
read with parameterized SQL through the Bifrost client.

Every accepted row carries authenticated publisher and request identity; Card
and Run correlation are optional per-row values:

| Value | Source | Grain | Means |
|---|---|---|---|
| `card_uid` | optional client assertion of the row's exact subject Card UID (the run view's selected Card); server authorizes it when present | per row | the optional Card-version anchor — *which* Card |
| `run_id` | optional client-generated value per `.run()`, shared by every Card-scoped view of that invocation; passed through opaquely | per row | the optional Run anchor — *which* execution |
| `sub_principal_id` | server-stamped from the verified JWT | per request | the subject — *for whom* the work was done; the party a delegated token acts for |
| `act_principal_id` | server-stamped from the verified JWT | per request | the actor — *who* emitted it; equals the subject for a direct publisher |
| `tenant_id` | server-stamped from the verified JWT | per request | the tenancy boundary |
| `wyrd_request_id` | the propagated `Wyrd-Request-Id` (minted at first sighting) | per request | the request spine — one request spans **many** runs and hops |

Resolution rule: **tenant, `sub_principal_id`, and `act_principal_id` come
from the token; a present
`card_uid` is client-asserted and server-authorized against the trusted signed
scope, or, for a principal bound to no Card, against the tenant registry;
absent Card correlation produces null `card_uid`;
`run_id` and `wyrd_request_id` pass through untouched.**

On OTLP input, canonical table projection reads these optional values from the
record-level attributes named exactly `wyrd.card_uid` and `wyrd.run_id`. The
final duplicate key wins, matching Wyrd's existing OTLP attribute lookup rule,
while every original attribute entry remains in the lossless payload.
`wyrd.card_uid` uses the `CardUid` text grammar and `wyrd.run_id` the existing
`RunId` text grammar.
Consequences, stated so they stop drifting:

- **`card_uid` and `run_id` are optional per-row columns on the observation payload, not
  request metadata.** A client-side queue batches records from different runs —
  and different cards — before it flushes, so one sealed batch (one
  `wyrd_batch_id`) freely mixes them. The producer is keyed by **table only**; it
  never splits a batch by card or run. The server therefore authorizes every
  present `card_uid` **per row** (every distinct asserted Card in the batch must
  be in the principal's scope),
  validates the client-generated UUIDv7 `wyrd_batch_id` request field (the
  idempotency key; it is not a row column), stamps request-scoped
  `wyrd_request_id` and `wyrd_ingested_at` — the PostgreSQL admission instant,
  read once per batch and never caller-supplied — and stamps one row-scoped
  `wyrd_row_id` (`FixedSizeBinary(16)`, UUIDv7, monotonic within a batch) per
  row at Scribe admission. Each table partitions on its
  one declared time column, `wyrd_ingested_at` unless the registration names
  another non-null timestamp column; any time value is accepted. Batch
  idempotency remains batch-level; `wyrd_row_id` is volatile and excluded from
  logical batch identity on retry.

- **`card_uid` is optional and authorized, not trusted.** Its absence is valid
  generic telemetry and produces null `card_uid`; the authenticated publisher
  remains available through non-null `sub_principal_id` and `act_principal_id`.
  When present, the server checks the asserted
  `card_uid` against the token's **card scope**. A rooted token's scope is its
  `workload_uid` root plus the
  **observation-target** cards reachable through the transitive card-ref graph
  declared in that root's spec. A card is in scope only if its kind is an
  observation target (`Data`, `Model`, `Experiment`, `Prompt`, `Agent`,
  `Service`, `Mcp`, `Artifact`); `Verifier` and
  control-plane kinds (`Audit`, `Operator`, `Trigger`) never enter the
  emit scope. Service cards contribute `Service.components`; other reachable
  specs contribute their declared card refs according to the shared card-ref
  extraction rules. A `card_uid` outside that set is rejected: a principal may
  not attribute records to a card outside its root's declared graph. The scope
  is the signed `card_access` claim minted into the JWT at `/auth/token`. Every
  token mint — a first exchange, a machine's re-exchange, or a human refresh
  rotation — resolves each bounded member against the tenant Card registry and
  signs its authoritative UID. Ingest uses that verified
  in-memory set and performs no Card-registry Postgres or cache lookup.
  A rootless `any_registered` token (User, tenant administrator, unrestricted
  Service) carries no bounded scope; its scope is every declared
  observation-target Card in its tenant. Gate looks the distinct `card_uid`
  values of each frame (at most 32) up in the tenant registry before dispatch
  and hands Scribe the declared observation-target UIDs as that frame's scope,
  so an undeclared or non-observation Card is refused exactly like a UID
  outside a signed scope. A rootless `root_required` token may attribute to no
  Card; native Bifrost accepts only the signed root and refuses a
  `x-wyrd-workload-uid` selector it cannot resolve, so such a client exchanges
  its credential with `workload_uid` first.
- **This is not the governance token.** `card_uid` is one field in the
  observation envelope, authorized by the existing JWT plus the principal's
  declared card-ref graph — not a separate per-card credential (doctrine #18).
  The token still proves the principal; it bounds a *set* of emittable cards,
  and the envelope selects one within it.
- **There is no run registry.** Runs are client-side execution records; the
  server never persists a run table and never resolves `run_id` back to a card
  — the card is the authorized `card_uid` on the row. `run_id` is an **opaque**
  correlation id, never a composite that encodes the card.
- **When present, `Card → Run → Observation` is the `(card_uid, run_id)` pair on
  the row;** generic telemetry remains attributable to its subject and actor, and the
  request spine is the `wyrd_request_id` label that joins many runs across hops.
- **The observation owns subject identity.** Under pub/sub (Doctrine #3, #21),
  the observation's `card_uid` IS its subject — no separate `subject_ref` on
  the envelope and no monitor-emits-about-a-different-card case. For a Service
  principal, the server validates the subject against the UIDs its signed scope
  maps from the locked Service version and its component Cards. Verification
  routing is resolved later from that subject's `verified_by` bindings;
  authorization still reduces to the one subject `card_uid` on the row.

### Audit
Immutable case file. Records the result of an investigation against the
provenance graph; never user-declared scope.

**Creation.** Audit cards are created on-demand only. An investigator —
human or agent — runs a provenance query, decides what is worth pinning,
and snapshots the result. Wyrd does not auto-create Audit cards in v1.

**Storage.** Light-card pattern (doctrine #16). The case file lives inline
on the Audit card itself — no separate `Artifact`, no separate chain
table. The card carries the investigation metadata, the query that
produced the chain, the lineage subgraph at snapshot time (cards + edges
by `card_ref`), and the criteria for re-fetching the relevant observations
from vala. Size is bounded by lineage depth, not by observation count.

**Replay.** The Audit Card's `spec` is the source of truth. The lineage
half is read inline from the card; the observation half is re-fetched by
running the inline criteria against vala's observation store.
`card_ref`s are version-locked (doctrine #8), so lineage anchors stay
valid as long as the registry retains the cited cards. Observation
retention policy must cover the requested replay window; creation fails with a
typed retention error when it cannot.

```yaml
spec:
  # Why this investigation exists
  purpose: AuditPurpose              # Incident | Compliance | Review | Adhoc
  description?: string               # free-form investigator notes

  # What is under investigation (indexed for search/listing)
  subject_refs: [CardRef]            # the cards this audit centers on

  # What was asked
  query: ProvenanceQuery             # structured, replayable

  # What was found, frozen at snapshot time
  lineage: LineageSubgraph           # cards + edges by card_ref (version-locked)
  observation_criteria: ObservationCriteria  # how to re-fetch from vala

  # What the investigator decided
  status?: AuditStatus               # Open | Mitigated | Resolved | FalsePositive | Suppressed
  findings?: string                  # narrative conclusion

  # Provenance of the audit itself — server-authored, not user-asserted
  investigator: Investigator         # Human(sub) | Agent(card_ref → Agent)
  snapshot_at: Timestamp             # server-stamped
  digest: string                     # canonical-form integrity hash

  details: { string: NonSecretValue }
```

`AuditPurpose` is a closed enum:

| Variant      | Use |
|--------------|-----|
| `Incident`   | Post-incident investigation. Why did the system behave this way? |
| `Compliance` | Evidence pin for a regulatory regime (SOC 2, SR 11-7, AI Act, etc.). |
| `Review`     | Routine review — quarterly, model-risk, change-board. |
| `Adhoc`      | Investigator-initiated; no formal frame. |

`AuditStatus` is a closed enum capturing disposition **at `snapshot_at`**,
not forever. When disposition changes (Open → Mitigated → Resolved), the
investigator writes a new Audit; the chain of Audits is the remediation
timeline.

| Variant         | Use |
|-----------------|-----|
| `Open`          | Confirmed concern, action pending. |
| `Mitigated`     | Compensating control in place; root cause not fixed. |
| `Resolved`      | Addressed — fixed, or review confirmed no issue. |
| `FalsePositive` | Investigation showed no real concern. |
| `Suppressed`    | Real concern; risk explicitly accepted. |

`Investigator` is a closed enum identifying who ran the investigation. The
server fills this from the calling principal; callers cannot self-assert
identity (the same posture as every server-derived `Principal`, doctrine #15).

| Variant   | Carries                           |
|-----------|-----------------------------------|
| `Human`   | `sub: string` (verified subject claim) |
| `Agent`   | `card_ref: CardRef` (→ Agent)     |

`ProvenanceQuery` is the structured, replayable question that produced the
lineage. Parametric, not a DSL — Wyrd has no graph DB and no query engine
to drive a DSL through, and the query is stored on every Audit card so it
must replay verbatim forever.

```yaml
ProvenanceQuery:
  roots: [CardRef]              # 1+ subjects, version-locked (doctrine #8)
  direction: TraversalDirection # Upstream | Downstream | Both
  depth?: u32                   # default 8, server-capped (e.g. 32)
```

`TraversalDirection` walks the `card_edges` derived index:

| Variant      | Walks                                  | Means |
|--------------|----------------------------------------|-------|
| `Upstream`   | `card_edges WHERE source ∈ frontier`   | What produced X / what X consumes. |
| `Downstream` | `card_edges WHERE target ∈ frontier`   | What consumes X / what depends on X. |
| `Both`       | union                                  | Full neighborhood. |

The query carries no `kinds` filter, by design:

- **No `kinds`.** Filtering would silently narrow the pinned subgraph,
  giving later readers a forensic false signal that the investigator
  considered only those kinds. Display filtering is a UI concern; the
  audit pins the whole neighborhood.

`roots` is a list because multi-version subjects are the common case for
incident windows: a Service that bumped from `1.0.0` to `1.1.0` mid-window
has two distinct version-locked roots, and an investigator pinning the
window needs both in one Audit.

`LineageSubgraph` is the frozen graph that `ProvenanceQuery` produces.
Nodes are cards (by reference, not inlined); edges are the typed
`card_ref` fields inside each card's spec that point at other cards. The
subgraph is the explicit topology at `snapshot_at` — readers don't
re-derive it from card specs.

```yaml
LineageSubgraph:
  nodes: [LineageNode]
  edges: [LineageEdge]

LineageNode:
  card_ref: CardRef           # version-locked identity (doctrine #8)
  kind: CardKind              # redundant with card_ref; lets readers filter without parsing
  attributes_digest: string   # JCS canonicalization (RFC 8785) + SHA-256 of the card

LineageEdge:
  source: CardRef             # the card that authored the reference
  target: CardRef             # the card being referenced
  edge_kind: EdgeKind         # semantic relation (closed enum)
  via: string                 # dot-notation path inside source spec, e.g. "spec.components[0].ref"
```

`EdgeKind` is a closed enum, derived directly from the typed `card_ref`
fields in the locked spec model. A new card kind that introduces new
typed refs is a versioned breaking change that adds variants.

| Variant           | Source-card fields                                                          |
|-------------------|-----------------------------------------------------------------------------|
| `Verification`    | `Service.components[].verified_by[].verifier`, `Service.verified_by[].verifier`, `Agent.verified_by[].verifier` |
| `Component`       | `Service.components[].ref`                                                  |
| `Artifact`        | `Data.card_refs[]`, `Model.card_refs[]`                                     |
| `Prompt`          | `Agent.prompt`                                                              |
| `Baseline`        | `Verifier.requirements[].check.signal.baseline_ref` and step requirements (drift) |
| `Trigger`         | `*.verified_by[].runs_on`                                                   |
| `Operator`        | `*.verified_by[].on_failure[]`                                              |
| `Hook`      | `Operator.pre_invoke`, `Operator.post_invoke`                     |

For `Service.components[].verified_by`, derived edges retain the exact
Verifier, Trigger, and Operator references and `Relationship.via` preserves
the component field path. The reusable component Card remains the observation
subject at runtime.

**Integrity.** Both `LineageNode.attributes_digest` and the Audit card's
own `digest` use the same recipe: **JCS canonicalization (RFC 8785) +
SHA-256**. JCS pins key ordering, number formatting, and whitespace so
two valid JSON serializations of the same record hash identically.
SHA-256 is FIPS 140-3 approved — the boring, auditor-friendly choice
that needs no defense in a SOC 2, SR 11-7, or AI Act review.

**`via` syntax.** Dot notation (`spec.components[0].ref`), not RFC 6901
JSON Pointer. Reasoning:

- Reads like the YAML the author wrote and the agent already sees.
- Grammar is tiny: `<key>`, `<key>.<key>`, `<key>[<index>]`. No quoting.
- Card spec field names are controlled snake_case identifiers — no
  ambiguity risk from user-supplied keys at any structural position
  where a `via` can point.
- LLM training-data weight strongly favours dot notation; agents reading
  audits parse it natively.

**Why edges aren't redundant with nodes.** Nodes carry `card_ref` only —
not the spec content. Without an explicit edge list a reader would have
to fetch every card from the registry and re-parse its spec to rebuild
the graph; that ties replay to live spec-parsing logic that drifts
across API versions. The edge list is the connectivity finding itself,
recorded once at snapshot time.

`ObservationCriteria` is the structured, replayable filter that the audit
hands to vala on creation **and on every replay** to re-materialize the
runtime evidence behind the lineage. Parametric, not a DSL — same posture
as `ProvenanceQuery`. Two required fields fix the floor (what + when);
four optional fields narrow.

```yaml
ObservationCriteria:
  subject_refs: [CardRef]                      # what observations are about (version-locked, doctrine #8)
  time_range: TimeRange                        # closed [from, to] — bounds the case file

  signals?: [Signal]                           # closed-enum filter; absent = all signals
  actors?: [ActorRef]                          # filter on verified emitting principal; absent = all
  request_ids?: [WyrdRequestId]                # pin to specific runtime hops; absent = no pin
  labels?: { string: string }                  # attribute equality filter (tenant, region, etc.)
```

The required pair gives every audit a deterministic minimum: **the
lifecycle axis** (`subject_refs`, doctrine #8) and **the time axis**
(`time_range`). Everything else narrows.

| Field         | Why it's optional                                                  |
|---------------|--------------------------------------------------------------------|
| `signals`     | Lets the audit pin to e.g. `Drift` only, or `Verification` only.   |
| `actors`      | Lets the audit pin to one service identity's emissions.            |
| `request_ids` | Lets the audit pin to specific runtime hops (doctrine #15) when the investigator already knows them. |
| `labels`      | Open-shape narrowing the registry doesn't model — tenant, region, deployment slice. |

Excluded fields, with reasoning matching `ProvenanceQuery`:

- **No `kinds`.** Implied by `subject_refs[i].kind`; an explicit filter
  would silently narrow replay and give later readers a forensic false
  signal.
- **No `limit` / `cursor`.** Replay must return the deterministic full
  set; pagination is a render-side concern at the API boundary.

**Replay determinism.** The same `ObservationCriteria` against the same
vala store at the same logical time returns the same observation set —
the property the audit's `digest` depends on. The deployment's qualified
retention policy must cover the window. If a referenced subject
is purged from the registry, the criteria still validates structurally
and vala returns whatever observations remain; the audit's `digest`
captures what *was* materialized at `snapshot_at`.

Multi-party attestations are not part of the v1 Audit wire contract. Values in
`details` are descriptive and never acquire approval or authorization meaning.

### Verifier

A subject-less, declarative verification: named evidence `inputs`, optional
preparation `steps`, `requirements` that each produce one verdict, and a
`decide` rule that combines them. `Verifier` is the only verification kind and
has no authored implementation discriminator; drift and agent judging are
check kinds, not Verifier kinds. Scheduling and failure reaction remain on the
binding's Trigger and Operators.
```yaml
spec:
  description?: string
  inputs: { <slot>: InputSlot }              # json | media | trace | samples
  steps?: [Step]                             # id, action, when?, depends_on?, retries?, timeout_seconds?, requirements?
  requirements?: [Requirement]               # id, statement or requirement, check
  requirement_bindings?: RequirementBindings # selected sets, rules and checks
  decide?: all | { pass_rate: { threshold } } # default all
  queue_only: bool                           # server-derived at registration; never authored
```

`queue_only` is derived when the Verifier registers and is stored with its
spec: `true` when a requirement judges a scheduled window, a step extracts a
pull request, a step or check Agent, inline or a referenced registered Agent,
declares the `publish` tool, a step is an `approval`, or a slot declares
`deferred: true`, else
`false`. A value an author sends is replaced, never honored. Every queued-only
form is derived here at registration; execution never re-infers it.

### Registered requirements

A Requirement declares a nonblank statement and optional title, description and
category. A RequirementSet pins a nonempty flat ordered list of Requirements.
Registration resolves local siblings and external references to server UIDs,
rejects conflicting versions, and removes repeated members in first occurrence
order. Sets have no checks. The Verifier can use an inline `statement` or a
`requirement` reference for each occurrence, with exactly one of the two.
`requirement_bindings` at either scope selects sets and direct rules and maps
each selected rule to one or more distinct check IDs. Inline occurrences keep
their order; mappings follow in authored order. IDs remain unique throughout
the Verifier. The stored spec retains the references and bindings; the engine
compiles a transient copy using the authorized pinned statements.

`POST /v1/cards/requirements/resolve` returns a version 1 manifest with the
resolved sets, first seen rules, all contributing sets and the direct flag.
Every supplied pin is checked before deduplication. Resolution is advisory:
registration and execution independently check all sources. A missing or hidden
member rejects the whole selection. Selection and expansion are bounded to
1,000 entries. `POST /v1/cards/requirements/history` pages actual invocations by
exact rule and optional subject. The index keys execution, check ID, item and
iteration, so repeated delivery cannot create a second occurrence. Readers need
current access to the rule, its sets, the Verifier and the execution subject.
Rule text is restored only after source authorization; the durable result stores
the source identity and configuration digest. Normal inline results are unchanged.

The optional isolated execution boundary is described in
[`protected-execution.md`](protected-execution.md).

| Slot | Evidence |
|---|---|
| `json` | JSON, optionally constrained by `schema` |
| `media` | One file pinned by SHA-256, with accepted `formats` and optional lower `max_bytes` |
| `trace` | A trace ID resolved through tenant-scoped trace reads |
| `samples` | Named `features` (or metric names) recorded for a scheduled window |

A `json` or `media` slot may declare `deferred: true` (default `false`; other
kinds refuse it): its value is not supplied when the execution starts but
published later for one connected repository's commit with
`POST /v1/verification/evidence/publish` (`repository` as `owner/name`,
`tags.commit`, `input`, `value`). References alone make a step or check a
consumer of the slot, so a consumer and its dependents wait while independent
steps run; there is no wait action, Trigger, or `depends_on` for it. Execution
inspection reports each direct pending consumer immediately in `input_waits`:
`{task_id, slots}`, with one entry per declared step or whole-Verifier requirement,
ordered by task ID and nonempty sorted unique missing-slot names. Attached checks
contribute to their owning step; indirect dependents are not input consumers.
This is pre-dispatch state and creates no invocation or fanout occurrence.
Independent work keeps the execution `running`; input waits do not determine run
status or verdict. The engine records the snapshot through the existing fenced
asynchronous state writer. Consuming accepted evidence removes its slots;
publication acceptance alone does not refresh a running engine's inputs. Recovery
recomputes the snapshot, terminal selection clears it, and terminal inspection
exposes no active waits. Definitions never determine recorded task waits.
Execution-state format 6 retains this list; formats 3–5 load it empty until
resumed scheduling. Upgrade by stopping old workers before format-6 writers
start; no mixed-version reader guarantee or SQL migration is implied. When no
runnable work remains the execution reports `waiting` with the slot names,
releases its workspace, Python, and model capacity, keeps its claim and lease
until Scribe acknowledges the parked revision, and only then releases its
queue row with the attempt refunded and
the original deadline kept. Publication is matched by tenant, repository,
commit, and input to every active binding of that repository and every
nonterminal execution of that commit whose Verifier declares the input as
deferred; each subscribed exact Verifier version accepts the evidence once,
and the publish answers only after every acceptance is durable. No subscriber
refuses `WYRD_VERIFICATION_409_EVIDENCE_UNMATCHED` and retains nothing;
identical content replays its receipt (`status: replayed`) and different
content for the same source refuses `WYRD_VERIFICATION_409_EVIDENCE_CONFLICT`.
Each publication makes its waiting consumers due through the existing queue,
replays included, and a parked claim rechecks accepted evidence at most a
minute later, so a lost wake is repaired. Evidence accepted before an
execution exists is read when it starts. Publishing never starts an execution
or reopens a settled one; supersession, revoked repository access
(`repository_access_lost`), and the deadline fence a parked execution, and
evidence that never arrives ends it `timed_out`, never passed. Publishing needs
`verifier:run` on a subscribing Verifier and its subject, the permission
`submit` checks; a subscriber the caller may not run is skipped, none refuses
the publish, and Git metadata grants nothing. The repository and commit come from the caller:
SDKs and `wyrd evidence publish` take an explicit argument, else
`WYRD_REPOSITORY` / `WYRD_COMMIT`, else the working directory's `.git`, and
detect no CI system.

Every declared slot uses the same omission rule: missing evidence makes checks
that need it inconclusive, never a passing absence assertion or an intentional
skip. Omission alone is not a request refusal; independent checks may still run.
Slot-level `required` is not accepted. JSON Schema's nested `required`, optional
object fields and nullable values remain valid; supplied null must satisfy its
schema and is distinct from evidence not supplied. An evaluated condition that
needs missing evidence makes dependent checks inconclusive. Conditions over
supplied evidence may still skip work; evaluation order and overall verdict
aggregation are unchanged.

| Action | Does |
|---|---|
| `extract` | Exactly one of `from` or `extractor`. `from` reads one `media` slot into the format-discriminated extraction JSON (PDF, PPTX, DOCX, XLSX, CSV, JSON, text/Markdown/HTML); text and structure only, no OCR or rendering. `extractor: pull_request` reads the accepted source of the pull request a queued `pull_request` execution was admitted for (see below) |
| `agent` | Calls an inline, file-authored, or declared Agent with `inputs` matching its Prompt placeholders, optionally over a bounded `workspace` with built-in tools |
| `code` | Runs sandboxed Python (`runtime: python`) from inline source or an exact Artifact, with a named `entrypoint` and bound `inputs`; returns JSON |
| `approval` | Asks a person to approve or reject, showing `message`; outputs the decision receipt (see below) |

| Check | Judges |
|---|---|
| `assert` | A typed comparison operator over `path`, or every element of an `each` selector |
| `policy` | A statically checked Boolean policy over one typed JSON input, compiled at registration |
| `trace` | Span existence, order, and attributes over a `trace` slot |
| `agent` | An Agent returning the closed Verdict schema `{outcome, reason, citations}` its Prompt declares, plus declared `data`; alternatively, an explicit `verdict_transform` converts a supported fixed native decision response to that Verdict. Tools and optional `workspace` remain subject to the selected provider contract |
| `code` | Sandboxed Python returning the same Verdict schema; an optional `response_format` on the check declares its `data` |
| `drift` | The existing PSI, SPC, or Custom decision over one `samples` slot, with full statistical detail |

**Policy checks.** A requirement with `kind: policy`, `language: cel`,
`on: inputs.transaction` and `source: "transaction.amount_cents <= transaction.limit_cents"`
binds the whole declared JSON slot under its own name. The application
authenticates its facts. Policy checks cannot read step outputs or another
check's judgment. A Verifier can require both this comparison and a separate
Agent's interpretation of a document. Existing skips, aggregation, direct
eligibility, lineage and asynchronous recording apply.

The typed language selects a compiler and evaluator inside vala-verify. CEL
is the sole language. Before a registration transaction, the server invokes
upstream parsing and macro expansion and Vala's static checks for the
versioned typed-JSON profile. Require a typed schema, sound field and
index access including presence guards on optional properties, compatible
operators and macros, bounded work and a Boolean result. Reject unsupported
constructs at registration. This proves no business rule true. Keep CEL out
of wyrd-spec and the SDKs. Preserve the authored Card unchanged.

Persist the verified typed program atomically with registration in
`wyrd.verifier_policy_artifacts` under forced tenant RLS. Bind its digest to
language, exact Card UID and requirement ID, input slot, source and canonical
schema digests, compiler, format and verification-rule versions. No evidence
values belong in that table. Load artifacts with the existing single
`wyrd.verification_target` lookup, validate before caching and invalidate on
update or deletion through target notifications. Missing, mismatched, corrupt
or incompatible programs refuse direct execution and queued admission with
`VerifierUnavailable`, even for a skipped check. Never recompile on recovery.
Charge shared programs through their last live owner. Warm target hits with
a connected listener cost zero SQL.

Compile, prepare and evaluate synchronously without blocking-pool dispatch
or CPU lanes. Execute the accepted program over borrowed JSON with isolated
per-call state, bounded temporary allocations and no IO or upfront input
conversion. Limit source to 64 KiB and expression depth to 64. Default to
100,000 evaluated steps and 10,000 comprehension iterations per check.
Meter collection work and observe interruption inside loops. True passes,
false fails. An admitted omission, unresolved expression error or local work
exhaustion is inconclusive. Evaluate schema-valid null as null. Ordinary CEL
Boolean error recovery cannot mask exhaustion, cancellation or deadline.
Execution interruption keeps its execution-level outcome. Report safe reasons
without custom policy data.

`verdict_transform` belongs only to Agent checks and is part of the versioned
Verifier. It explicitly selects question keys and declares Choice outcome
mapping, Noul probability thresholds/polarity, or a scalar Score comparison.
A flat, nonempty `all` combines unique selected questions from one invocation:
failure wins, then inconclusive, then pass. Every selected answer is validated;
an invalid selected answer follows the existing check-error path even when
another answer fails. Unselected answers do not affect the judgment. Skald owns
native decoding; Vala applies the policy in memory, without another model call
or IO. Generated reasons state the observed answer and policy, citations may be
empty, and confidence never implicitly overrides policy. Selected native
answers and aggregate question outcomes use the existing captured `actual`
field, context-capture controls, provenance and asynchronous result recording.
Omitting the transform preserves the direct-Verdict check contract.

An `approval` step (`action: {kind: approval, message}`) makes its Verifier
queued-only. Each time the step is reached, including each fanout item and
repeat iteration, the server records one pending occurrence with its own
`approval_id`; inspection lists every occurrence with its status. There is no
per-approval deadline: the occurrence parks the execution the way a deferred
slot does, and the execution's original deadline, supersession, or
cancellation expires it. `POST
/v1/verification/executions/{execution_id}/approvals/{approval_id}` with
`{decision: approved | rejected, reason?}` returns the receipt `{approval_id,
status, actor_id, decided_at, reason}` only after the decision is durable. The
first decision is final: the same actor, decision, and reason replay the
receipt, and anything else refuses
`WYRD_VERIFICATION_409_APPROVAL_NOT_PENDING`. Deciding requires
`verifier:approve` on the exact Verifier and read access to the retained
execution parent; approval authority does not grant that parent implicitly. The same `ExecutionId`
continues after the decision. A rejection is data: the step succeeds with the receipt (`status:
rejected`) as `steps.<id>.output`, and a requirement over it fails the verdict.

Actions read and compute; they never mutate external systems, declare Cards,
or dispatch Operators. References use `inputs.<slot>`, `steps.<id>.output`,
`steps.<id>.status`, `steps.<id>.requirements.<rid>.outcome|reason`, and
`requirement.id|statement`, with dotted fields and zero-based indexes; `[*]`
appears only in `each`. Step and requirement IDs are unique across the whole
Verifier and key results, route overrides, and fitted drift state. References
in actions and `when` create dependencies; declaration rejects cycles,
unknown references, checks that read another requirement's verdict, and
fields absent from a known output schema; code and `extractor: pull_request`
outputs have no client-known schema and resolve at execution. Independent steps run concurrently;
a step's requirements run before its dependents start.

An Agent workspace source may also name `steps.<id>.publications.<name>` or
`steps.<id>.publications`; no other position accepts them, and only an Agent
step publishes named content. A named member mounts what the step's
successful attempt published under that logical name at the destination: a
file, a directory with its empty directories, or JSON as a UTF-8 JSON file.
It never falls back to an earlier attempt; a step with no successful attempt
leaves the consumer's binding missing, and a missing name refuses the
consumer before it runs. A collection mounts once the step settles, whatever
its status, as `manifest.json` (`status`, `reason`, `speculation`, every
attempt's `invocations` record, and `entries` naming each admitted
publication, its kind, its mounted `path`, and its producer item, iteration,
and attempt) plus `content/<opaque invocation segment>/<name>`, so failed
attempts' accepted partial work stays readable and distinct. Mounted content
cites only its producer's original slots; a failed step's partial work and
the manifest cite none. Publications are queued-only: queued verification
retains Agent publications and engine extraction through its live run state and
background revision path, and a direct request for a `queue_only` Verifier is
refused `WYRD_VERIFICATION_422_INPUT_UNSUPPORTED` before any step runs. Standalone code
actions receive no publication tool.

Requirement outcomes are `passed`, `failed`, `inconclusive`, or
`not_applicable`. An intentional skip (false `when`) makes dependent
requirements `not_applicable`; a failed or timed-out step makes them
`inconclusive`, and failure wins when both apply. Provider, malformed-output,
infrastructure, and missing-evidence failures inside one check are
`inconclusive`, never `failed`. `decide` excludes only `not_applicable`;
with none applicable the verdict is `inconclusive`. `all` returns failed on
any failure, else inconclusive on any inconclusive, else passed. `pass_rate`
divides passes by all applicable requirements, inconclusive included.

A `trace` slot is judged over the whole trace: every retained span of that
exact trace ID the accepted caller's ordinary `bifrost.traces.spans` query
may read, whatever workload, Card, or time it carries, ordered by start time
then span ID with each span's own identity. There is no acceptance-relative
time window; the result stays owned by the execution's exact binding and
subject. Each attempt reads one trace once and every check naming it shares
that read. A trace over 10,000 spans, a refused query, or a timed-out read is
inconclusive, never truncated. A trace with no visible span has not landed:
`verify` judges it inconclusive at once, while a queued attempt before its
last ends `retrying` with `evidence_unavailable` under the queue's ordinary
three attempts and 30- then 60-second backoff, publishing nothing. The last
attempt judges it inconclusive and completes under the Verifier's own
`decide`. A completed result is final: spans landing later are judged only
by a new execution.

A check whose format declares `data` must return a matching non-null
object; without a declaration it must not return `data`. The server validates
the whole response against the exact declared schema and bounds `data` to
65,536 bytes of compact JSON and 16 nested containers. Invalid or oversized
output is `inconclusive` with no data, and the reason names the location or
limit, never the content. Accepted data is `RequirementResult.data` on whole
Verifier and step requirements, retained in the sensitive outcome. SDK
typed siblings (`verify_typed`, `wait_typed`, `status_typed`, and Rust
`wait_until_typed`) decode every present `data` as the caller's type after the
ordinary call; a mismatch is `WYRD_SDK_422_VERIFICATION_DATA_INVALID` naming the
requirement with the data root's empty `path` (a deeper path could hold a
returned dictionary key), and never reruns or changes the result.

A citation names an original input slot, a fixed workspace file's
`attachment_<n>` slot as the `fs.*` tools report it in `sources`, or the
engine-owned original source of a retained `pull_request` extraction. Its
`locator` is optional: absent means the whole original source; a supplied typed
locator is `page`, `slide`, `lines`, `json_pointer`, or page `region`. The
PR source identifies the accepted provider repository and pinned comparison/head
commits; JSON pointers resolve against that execution's retained extraction.
Its documented source slot is available to check authors without a caller input,
cannot collide with caller slots, and cannot be supplied or replaced by callers.
Workspace paths and derived outputs preserve reachability to their original
sources; `/work` scratch is never a source. Before an Agent check returning canonical
citations runs, a `verdict`-format Prompt's citation slots are narrowed on that
invocation's copy
to the bare slots its bound inputs and workspace reach, so the provider request
and the Agent's validation admit the same slots and a wrong or `inputs.`-prefixed
slot is repaired; with no reachable source the slots are left open. The Card
and concurrent invocations are unchanged.

The server validates every supplied citation against reachable pinned evidence.
Accepted references appear in `RequirementResult.citations`; structurally valid
references with an invalid source or location appear separately in host-derived
`rejected_citations`, each with its original `citation` and bounded `reason`,
under the existing sensitive-result capture and access rules. Omit that list
when empty. A whole-source reference needs no location extraction; a
document location and its quote are validated against the same Citation
Index output the workspace evidence view reads, so validation never parses a
document the index already holds. Never
silently discard a rejected reference or downgrade its invalid locator to a
whole-source reference. A reference establishes source/location existence, not
semantic support for a judgment.

A citation may carry a `quote`, the highlight: text copied exactly from the
cited location, or from the whole source when it has no locator. The server
accepts it only when it is non-empty, at most 1,000 characters, and occurs
exactly once in that text, with no trimming, case folding or normalization; a
line range is its lines joined by a newline, and a container pointer or a
region has no text to quote. An empty, over-long, unmatched or repeated supplied quote
rejects the citation like an invalid location. The accepted quote is recorded
on the citation under the evidence capture and access rules, so a reader can
show the highlight in the source; no offsets are stored.

Direct-Verdict Agent checks on Verifiers and steps declare
`citations_required` (default false), `citation_precision` (default `source`)
and `allow_uncited_inconclusive` (default false). Omit defaults on the wire.
Reject unknown precision and require `citations_required: true` for stronger precision
or the abstention option. Native verdict transforms retain empty citations and
refuse required citations. Code checks retain optional citation handling.

Optional checks preserve the judgment and classify accepted and rejected
references separately. Required checks need at least one accepted reference
and every supplied reference must validate at the requested precision.
`source` permits the whole reachable original. `location` also requires a
typed location finer than the whole source (a root JSON pointer is insufficient).
`passage` also requires a unique exact highlight of 1–1,000 Unicode scalars
at that location. Authenticity does not establish relevance. Independently
judged claims have separate requirements and cannot borrow citations.

Only the opt-in waives the count for a schema-valid Agent-authored
`inconclusive` with an empty citation array. Under the opt-in, mark accepted
authored inconclusives, cited or uncited, with server-owned
`RequirementDetail::Abstention` at settlement. Preserve validated data,
reason and citations in immediate and recorded results. This detail is
neither drift nor a skip. The result stays in the pass-rate denominator
without adding a pass. Never infer abstention from missing inputs, custom
fields, execution failures or rejected evidence. Uncorrected required
citation failures follow the existing inconclusive validation error path
with rejection diagnostics and no accepted judgment.

Malformed output and invalid declared data retain existing error behavior.
Temporary inability to validate evidence retains existing retryable, busy or
infrastructure handling; it is not a rejected reference. Existing per-invocation
slot narrowing and structured-output correction remain. A direct-Verdict Agent
check's schema-valid answer whose citations would be rejected, or which cites
nothing when the minimum count applies, is sent back inside the Agent's existing
iteration budget, exactly as a schema repair is: one correction turn lists every
refused citation by its index and reason and never repeats a reference, a quote
or evidence text. The last iteration's answer is never sent back; when the
budget ends, the latest schema-valid answer is classified as above. Whole-source and optional located references share
the canonical Verdict contract. Historical precise citations remain readable;
missing rejection metadata does not imply historical revalidation. An authored
requirement may demand particular evidence. Requirement aggregation, source
custody, access, recovery and asynchronous recording remain with their existing
owners. These rules do not add precise locators for archives or traces, change
image-region geometry checks, or add Agent input capabilities.

A direct named-Verdict Agent check with a workspace and declared fs.search or
fs.read uses an invocation-specific reference-selection response schema instead:
model-facing citation items are `{reference: string, quote: string | null}` for
references returned by its evidence-view tool calls, or the canonical slot,
locator and quote form naming an original source bound into the check's own
prompt, which no tool issues a reference for. A workspace file is cited only by
reference. Resolve these IDs to canonical Citation values using the selection rules below,
while the attempt's ToolSession is alive, before existing engine validation,
citations_required and aggregation. An unknown, foreign or expired ID is sent
back in the citation correction turn; one still unknown when the budget ends
is invalid model output on the existing check-error path even when citations
are optional, not a structurally valid canonical reference to classify as
rejected. Preserve custom data and the stored Card.
For passage checks, explain selection in the invocation-local schema and
include precision in its cache identity. Keep the exact displayed text with
the attempt's reference. A null quote selects that text. An explicit quote
must narrow it to a contiguous substring. Apply the same rule at correction
and settlement and validate independently against the pinned source.
Other levels retain the model's optional quote. Direct citations without IDs
must supply their own passage. Evidence search shows a whole short unit or
a contiguous match window with leading context. Reads split on UTF-8
boundaries. Both obey tool budgets and the 1,000-scalar passage limit.
Exact text from `artifacts.open` follows the same selection rules even
without a workspace. Oversized opened text requires explicit narrowing.
Never infer text from an image, container or projected cells. Reserve bytes
before retaining text and issuing IDs, refund undelivered results, bound
repeated selection before copying and release charges with the last owner.

Reference state is bounded, attempt-local and expires at teardown. Existing
interrupted/retry behavior gets fresh state, with no independently resumable
registry. Recorded results contain canonical original-source citations, never
these temporary IDs. Tool-free/code checks, native verdict transforms and general
Agent action output contracts retain their existing forms.

Verifiers judge one of two evidence modes, fixed at declaration; mixing them
is refused.

| Mode | Evidence | `verify` | `submit` |
|---|---|---|---|
| Run | `json`, `media`, `trace` | Executes now; returns `VerificationResult` within 60 s | Stages inputs and queues one execution; returns `VerificationExecution` |
| Window | `samples` with `drift` checks | Refused (`WYRD_VERIFICATION_422_INPUT_UNSUPPORTED`) | Records samples through the drift observation path; returns `Recorded` |

A Window Verifier requires a `schedule` binding. Declaration and binding do
not grant invocation authority.

A Verifier runs through a `verified_by` binding on a Service component,
Service, or standalone Agent, or through a caller's `verify`/`submit` on a
bound subject:
```yaml
verified_by:
  - verifier: Ref                            # → Verifier (exact version)
    runs_on?: InlineableRef<TriggerSpec>     # schedule or group_end; absent means caller-driven only
    on_failure: [InlineableRef<OperatorSpec>] # zero or more reactions; not on group_end
    on_verdict_change: [InlineableRef<OperatorSpec>] # group_end only
```

One binding is one subscription. Its subject is the containing Service,
standalone Agent, or Service component occurrence; the same Verifier, Trigger,
and Operator Cards may be reused by any number of bindings. Declaration
UID-pins every referenced Verifier, Trigger, and Operator, and rejects
unresolved, wrong-kind, unauthorized, and cross-tenant references, duplicate
bindings to the same Verifier version for one subject, `workflow` in
`on_failure`, and a schedule binding to a Verifier without `samples` slots.
A binding has no `inputs`: a scheduled execution judges every drift
requirement of the pinned Verifier from the samples recorded under each
`samples` slot's own `features`, and every `samples` slot is required. The runtime direction is fixed:

```text
verify ───────────────► execute inline ─► VerificationResult (no dispatch)
submit / schedule ─► queued execution ─► VerificationResult
  -> zero or more on_failure dispatches (failed verdict only)
```

Trigger decides when; the Verifier decides the verdict; the generic runner
creates dispatches; each Operator owns its own delivery. Only a `failed`
verdict of a queued execution dispatches; `inconclusive`, execution errors,
and `verify` never do, and a replayed submission creates no duplicate
dispatch.

**Grouped verification.** `verify` and `submit` take an optional caller
`group_id`; the server records it with the authenticated owner Service on input
and result rows without producer PostgreSQL IO. A group Verifier declares whole
source slots or requirement outcomes of other Verifiers bound on the same owner
occurrence (`verifiers.<name>.inputs.<slot>` or
`verifiers.<name>.requirements.<id>.outcome`). Declaration pins exact source
identities; tenant, owner, subject and Verifier identity scope every read.

A `group_end` Trigger declares one positive duration, `after`, at most 365 fixed
days. Standalone and inline Trigger writes reject larger durations before
declaration persists them; accepted durations are used exactly, with no silent
SQL shortening. After Scribe
acknowledges a matching source input or result, the existing background writer
upserts one PostgreSQL pending scheduling row per tenant, binding and group ID,
with due time computed as PostgreSQL statement time plus `after`. New activity
updates that due time; evidence stays in Bifrost. Request handlers add no SQL,
source lookup or explicit start/close operation. Continuous activity can postpone
execution indefinitely. No max-age override or permanent finality exists.

The scheduler polls due scheduling rows, not historical Bifrost groups. Ordinary
cron scheduling and group work use separate bounded loops under the existing
scheduler owner, each sleeping the runtime poll interval after a pass (default
one second), visiting at most 64 overdue tenants and handling at most 32 due items
per tenant. Group items are processed sequentially per process. Before claiming,
group preparation acquires a permit from the same existing process execution
capacity used by the runner (default 64). Full capacity leaves pending rows in
PostgreSQL; no new concurrency option or distributed quota is introduced.

A group item is claimed with `FOR UPDATE SKIP LOCKED`. While holding that
scheduling-row lock, one bounded Bifrost query selects the group's settled
history: the declared source inputs and results with `wyrd_ingested_at`
before the claimed row's PostgreSQL `due_at`, its exclusive range end. The
range start is the earliest selected admission time, equal to the end when
nothing is selected. Each run selects cumulative history of its `group_id`
and exact source scope through its own cutoff, never a disjoint next
interval, so later-visible earlier evidence and later results join the next
run. A new selection is a prepared candidate: the preparation transaction
writes nothing and rolls back, releasing the row lock, and the selection
itself — range, per-slot authored references, ordered source execution IDs
and selected result IDs — is staged as the execution's `group` input record
in Bifrost on capacity reserved before the claim. Only after Scribe
acknowledges that record does the batched queue writer, in one tenant
transaction, insert the ordinary execution holding only the selection's
content digest and delete the pending row while it still holds the
generation the candidate was selected from. The digest covers binding,
group, membership, selected results and order, never the cutoff; a
selection whose digest the binding and group already hold is settled during
preparation and consumes the pending row in that transaction, and a
conflicting admission returns the existing execution. Retryable runtime,
capacity, database and query failures retain pending and are traced. Genuine auth
or owner-activity rejection, including an inactive/retired owner, records one
terminal errored group execution and consumes pending atomically. Recording
failure rolls back and preserves pending. This pre-admission error runs no
Verifier/provider, asserts no accepted owner authority or snapshot, has no verdict/
result pointer and dispatches no Operator; actual identity and SYSTEM reporting
actor remain attributable. Every runnable execution keeps its accepted-authority
and input invariants. Missing issuer/SYSTEM/attribution infrastructure is retryable
Wyrd failure, not proof of rejected owner authority. Existing latest binding
execution status then execution readback exposes the terminal error; it is not a
new group-history API. Every activity upsert draws a fresh generation, so
activity acknowledged after a candidate's selection keeps the pending row,
and a row recreated after consumption starts a new one; that activity joins a
later snapshot. While a candidate awaits acknowledgement, the process skips
its group so it is not prepared twice. Release the preparation permit before
Verifier/provider execution. With no new activity, there is no pending row and no further Bifrost
read for that group. Distinct later snapshots may overlap earlier executions.

Source lists share execution ordering, with null for a missing outcome or an
absent selected value. A source result admitted after the cutoff is absent
from that run even when its input was selected. A visible result whose
execution's input or output is not visible is publication-incomplete: the
selection records nothing and the pending row remains for retry. More than five minutes past the current due time, by
PostgreSQL's `statement_timestamp()`, the scheduler instead records one terminal
`WYRD_VERIFICATION_409_SNAPSHOT_INCOMPLETE` group execution through the refusal
path and consumes the pending row in the same transaction: no accepted
authority, inputs, snapshot, evaluation, verdict, result or Operator dispatch.
The stored error message names the missing execution IDs; no persisted details
object exists. New matching source activity schedules the group again normally.
Physical identity duplicates count once; distinct executions remain distinct.
When an execution has multiple visible results, select the latest by ingest time,
then result ID. Grouping does not consult PostgreSQL submission acceptance or
settlement to decide which Bifrost rows participate. Consequently a staged
input later refused by the queue can participate. Ordinary source authorization
and pre-staging pressure refusal still apply.

The pending table contains scheduling metadata only, never source evidence,
readiness inventories or revision state. The execution row holds the
selection digest; the Bifrost input record holds the selection, which every
attempt and read resolves to the same values: source declarations from
`execution_inputs`, requirement outcomes from the selected results'
`execution_outputs`, and a group source's own values by resolving its
selection in turn. Every group execution has its own input record, so another
group can consume it. Ordinary queue claims and retries remain; no additional
group crash-recovery protocol exists. Query
admission/output/deadline bounds apply; failed or incomplete queries defer
execution without truncated inputs or synthetic source-ceiling verdicts.

Scribe acknowledgement schedules work but is not a query-completeness checkpoint.
A selection uses what is visible when read; `wyrd_ingested_at` is an admission
time, not a completeness watermark, and a later visibility change alone does
not schedule another execution. A process death between ACK and scheduling commit
can lose the notification; there is no repair/history scan. Background retries
can postpone expiration. Retention and outbox loss limit available evidence.
Runtime permits bound active work, not durable PostgreSQL backlog. These limits
are explicit; no visibility barrier, activity ledger, quota service or new WAL
is added.

Group bindings use `on_verdict_change` only. The first settled verdict is a
baseline; each subsequent different settled verdict creates existing Operator
dispatches transactionally. Comparison follows settlement order, including when
an older snapshot finishes later; there is no newest-revision adoption or
outstanding-execution gate. A short lock on the existing binding row covers only
completion, previous-verdict comparison and dispatch creation, never evaluation.
Completion replay creates no new transition. Delivery remains at least once.

`run_id` is the client's application invocation; one Run can have many
executions. `ExecutionId` is the server-issued identity of one exact Verifier
execution; scheduled executions have no `run_id`.

| Route | Contract |
|---|---|
| `POST /v1/verification/evidence` | Declare files by digest and length; receive an `upload_id` and shared upload plan for each one with no completed File record, under the tenant's `evidence/sha256/<digest>` namespace |
| `POST /v1/verification/execute` | Exact Verifier and subject, optional Run and `group_id`, named input declarations, optional route overrides → `200 VerificationResult` |
| `POST /v1/verification/enqueue` | The same Run evidence with `Idempotency-Key` → `202 { execution_id }` after durable admission |
| `GET /v1/verification/executions/{execution_id}` | Status, terminal error, result when visible, and a group execution's `group_id`, owner, and source selection once its input record is visible; a direct execution's completed status once its records are visible |
| `GET /v1/verification/executions/{execution_id}/invocations` | One page of a queued execution's invocation attempts; a direct execution has no history and is not found in insertion order — producer, progress, reason, speculation — with its status and history projection counts |
| `GET /v1/verification/executions/{execution_id}/publications` | One page of its publications' names, kinds, and producers, without content |
| `GET /v1/verification/executions/{execution_id}/publications/{step_id}/{name}` | One publication of the exact producer attempt with its JSON value or manifest |
| `POST /v1/verification/executions/{execution_id}/publications/{step_id}/{name}/download` | The shared download plan of a file publication's file or a directory publication's listed `path`. A cloud backend's plan is presigned; the local backend's points at `.../content` |
| `GET /v1/verification/executions/{execution_id}/publications/{step_id}/{name}/content` | The local backend's bytes of that same file, selected and authorized as its download plan is |
| `POST /v1/verification/executions/{execution_id}/cancel` | `{ execution_id, status }` after the cancellation fence commits; settled work keeps its status |
| `GET /v1/verification/executions/{execution_id}/details` | `200 VerificationDetails` once the execution's complete records are visible; otherwise `404 WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND`, including unknown, not-yet-recorded, and no-longer-readable executions; read on the retained execution parent with sensitive-content checks, audited as its own read |
| `GET /v1/verification/bindings/{binding_id}` | Readiness, cadence, `last_execution_id`, and a `group_end` binding's frozen settings and source bindings |

File contents never pass through Postgres or a verification request body; an
uploaded file does not become a Card. A File upload is a Card-less record in
the shared storage upload lifecycle: it plans with the same planner policy as
a Card file (single PUT, multipart, Azure block blob, or the local upload
capability), transfers through the same client, and is ready only once
`POST /v1/cards/upload/{upload_id}/complete` verifies its stored digest and
length and records a `file_upload` fact in `bifrost.storage.objects`. Each
upload session owns its own object, `evidence/sha256/<digest>/<upload_id>`,
so concurrent uploads of one File never revoke one another, and an abandoned
File session expires through the same storage sweeper as a Card upload. That
completion returns only after the fact is acknowledged; it is the one
completion guarantee for Card files and Files alike. Planning reuses a File
only when a completed, undeleted same-tenant `file_upload` fact matches its
digest and length; object presence, a Card file, or another tenant's record
never stands in for one. Verification reads a File from its recorded storage
location and re-checks its length and digest. Each execution resolves its File
and Artifact metadata once, at admission, and reuses it for every read; each
Artifact use still authorizes its own `card:read`. A File with no visible
completed record, or an unreadable inventory, is not ready: direct execution
answers `WYRD_SERVER_503_SERVICE_UNAVAILABLE`, and a queued attempt ends
`retrying` with `evidence_unavailable` under the queue's ordinary attempt
bounds, the last ending `errored`. Per-file and aggregate limits
(`WYRD_VERIFICATION_FILE_MAX_MIB`, `WYRD_VERIFICATION_FILES_MAX_MIB`) are
enforced at planning. `ArtifactRef` selects a declared Artifact under its own
authorization.
Accepted publications additionally carry the exact descriptor of their stored
object: its exact association is retained in the run state and its persisted
revisions from acceptance onward. Hosted publication mounts and inspection/download/content
use that association, not a new digest/size inventory lookup. Match descriptor tenant,
digest and length to the selected manifest and preserve shared
download/integrity/cleanup ownership. A server-produced publication file is put
through the storage owner's validated server-side object path (tenant path,
digest and length checks, exact `StoredObjectRef`) without an external
upload-session round trip; the engine does not wait for its inventory record,
which the storage owner persists in background. External client uploads keep the
completion contract above. This does not change ordinary
input-File discovery or authorize caller-supplied storage paths.


Execution reads — status, invocation and publication pages, publication
reads, download plans, and local publication content — check current read access
on the trusted retained parent with sensitive-content controls. Repository read
includes its member executions without separate Verifier read. Cancellation
requires its distinct `verifier:run` action; read alone never permits mutation.
An inaccessible, absent or other-tenant execution is not found. Pages default to 50 and hold at most 200 entries; a cursor fixes
its listing's insertion-sequence cut and is bound to the tenant, execution,
and listing, so a page neither skips nor repeats entries while the execution
progresses. Execution status reads its records through the tenant's SYSTEM
read authority granted only `execution_inputs`, `results`, and
`execution_outputs`; caller-visible results still enforce parent visibility.
Public Bifrost SQL keeps caller source authority and managed-row visibility.

Public invocation checks `verifier:run` against the selected Verifier's exact
Card UID. `PermissionScope::Card` names a Verifier family or exact validated
version; `All` covers every Verifier in the tenant for that operation. Permission is checked before execution and the
decision is audited. A binding does not replace the invocation permission.
The engine loads the executing Verifier's exact Agent and Prompt Cards under
the same audited `verifier:run`, never `cards:read`; a referenced definition
that is deleted, mismatched, or otherwise unreadable when its work starts ends
the execution errored with `capability_unavailable` instead of judging the
work, and its accepted state stays readable.
Planning and every follow-up operation on a File upload (part URL, local
transfer, completion, abort) stage bytes and select no Verifier, so they
require only operation-level `verifier:run` admission: any `verifier:run`
grant, exact or `All`, admits them, and the decision is audited the same way.
A follow-up operation derives its permission from the upload's persisted
owner, never the request: a Card upload requires `cards:write`, a File
upload `verifier:run`, and an upload of another tenant is not found.

Neither Run entry point writes Postgres on the request path. `verify` runs
inline and stages its pinned inputs and result on the process Scribe outbox.
`submit` stages its inputs; only after Scribe acknowledges them does the
batched request outbox insert the queued `wyrd.verifier_executions` row. A
server-owned `queue_execution` marker on the input record (false for
`verify`, true for `submit` and for scheduled and group executions) is the
only thing that activates queued work, so replaying input persistence never
re-executes `verify`. Scheduled and group executions follow the same
pipeline: the scheduler prepares the execution and its input without writing
the queue, stages the input, and on its acknowledgement the same batched
writer admits the execution, moving the expected schedule cursor or
consuming the selected pending group generation in that transaction. The batched writer
decides `Idempotency-Key` replay and conflict per tenant, subject, actor, and
key: a matching retry returns the same execution ID; a conflicting one settles
`errored` with `WYRD_REGISTRY_409_IDEMPOTENCY_CONFLICT`, never runs, leaves
the original unchanged, and is refused to its caller with that code.
`submit` answers only after the batched writer commits the queued row, so
`202` confirms recoverable admission: a response lost after that commit is
recovered by retrying under the same key, which returns the same execution.
Work lost before the commit, on abrupt process death or an unacknowledged
input, is never acknowledged; the caller receives
`WYRD_SERVER_503_SERVICE_UNAVAILABLE` or no answer and retries under its key.
Observable losses are counted, and nothing is silently resubmitted. Audit
acknowledgement is unchanged. `VerificationExecution.wait` polls with capped backoff, tolerates
not-found and delayed results within its deadline, and returns only a real
result, the terminal error, `WYRD_SDK_409_VERIFICATION_CANCELLED` for a cancelled
execution, or `WYRD_SDK_504_VERIFICATION_WAIT_TIMEOUT`.

Execution status includes the existing Operator `dispatches` projection:
dispatch ID, exact Operator, delivery status, and optional error. Delivery
statuses are `pending`, `running`, `retrying`, `delivered`, or `failed`;
delivery completion is independent of execution completion and never changes
the verdict. Reuse the existing Operator queue/worker and tenant-authorized
status assembly rather than a separate dispatch resource. Binding inspection
uses `last_execution_id` for its latest admitted execution, not an application
Run or an unaccepted staged submission.

MCP projects the HTTP contracts as the operations `verification.evidence`,
`verification.execute`, `verification.enqueue`,
`verification.get_execution`, and `verification.get_execution_details`, with
retained `verification.get_binding`. `verification.get_execution` is a direct
tool; the others are on-demand operations found with
`wyrd.search_operations`, inspected with `wyrd.describe_operation`, and called
through `wyrd.read` or `wyrd.write` with unchanged behavior and authorization.
The old `verification.start_run` and `verification.get_run` have no aliases.
Read operations remain discoverable; write scopes supplement domain authorization.

Execution status is `pending`, `running`, `retrying`, `completed`,
`cancelled`, `timed_out`, or `errored`, separate from the verdict. The runner
drains `wyrd.verifier_executions` in claim rounds. Each round considers every
tenant with claimable work, oldest first, and claims at most one execution
per tenant. The shared resources that already admit work bound it: the
Postgres pool, Oracle admission and memory, the Bifrost memory budget, and
verification-runtime capacity. Work refused by one of them returns to the
queue without consuming an attempt. The claim transaction also returns the
Verifier Card's status, its spec on a cache miss, and any fitted drift
baselines. Resolved targets are cached per process by tenant, Verifier,
subject, and mode (direct or queued) in one fixed 64 MiB least-recently-used
cache that is never shared across tenants. Direct verify checks direct
eligibility (`queue_only`) only on a direct miss and
caches only an admitted target under direct; a direct hit runs with no further
check, and a queued entry never answers a direct lookup. A Card or tenant
invalidation removes both modes.
A deleted Verifier terminates the execution `errored`.

One shared verification engine executes the declarative graph. Queued execution
prepares a live in-memory `RunState` for recovery checkpoints; direct verify
runs the same engine without that state or the checkpoint adapter.
Preparation (input validation, authorization, exact target
resolution including cold loads, and for queued work the batched claim, pinned
input/source/policy, original deadline and newest readable compatible
recovery) completes before the engine starts. Engine transitions (begin, forget,
settle, control, publication acceptance and replay, terminal selection and
failure) validate and mutate live memory and return at once; they never wait for
SQL, lease confirmation, outbox reservation or staging, or Scribe acknowledgement.
Model, tool, Python and validated file IO remain actual work under their limits.
Bifrost is the durable recovery source; PostgreSQL coordinates admission, claims,
lease renewal, cancellation and retry scheduling, not invocation results or
publication acceptance.

Only queued execution has recoverable state. Direct execution runs the same
engine without the checkpoint adapter: it creates no run state, checkpoint,
execution history or publication receipt, and stages exactly its
`execution_inputs` (`origin=direct`) and compact result (`execution_outputs`
then `results`) rows on two outbox slots reserved at admission. Those rows join
their destination's shared frames, so many direct results deliver as one batch
per table.

Each state change of a queued run marks it dirty. One background flush per execution
freezes at most one coalesced snapshot at a time as the next revision and writes
it as a `bifrost.verification.execution_events` row through the process Scribe
outbox. The batch id derives from execution and revision, so of competing writes
of one revision the first fenced is accepted and the other refused; a refused or
conflicting revision breaks the writer, the engine's next transition fails, and
existing retry handling applies. Revisions wait in background for a
reserved outbox slot and retry until accepted or the lease is lost. Complete versioned logical snapshots preserve pinned
declarations/evidence, settlements, attempts, original deadline/budgets, control
decisions, accepted publications/exact File descriptors and the selected final
outcome. No separate writer, recovery store, engine serialization, conversation
replay or archive handoff is introduced.

Direct verify returns its result and releases its resources independently of
persistence; the response does not certify that retained details exist. Its
status and details reads resolve through its published `direct` input record and
result, never through execution state. When queued computation ends, the engine and its workspace,
Python, model and block permits are dropped. The runner keeps the claim: its
claim-loop capacity permit, acquired before claiming, and its lease-renewal
registration stay held while it waits in background for Scribe to acknowledge the
revision holding the terminal decision and then the result rows, then completes
the claim through the token-fenced batched completion group commit. There is no
acknowledgement timeout and no pre-claim outbox reservation; full claim capacity
pauses new claims while running work finishes, and the direct lane stays
available. A cancelled, timed-out or errored decision is recorded the same way
before the fenced terminate. A result whose acknowledgement is dropped follows
the ordinary retry transition with `result_undelivered` within the attempt budget.
Lease loss or cancellation ends the old owner's waits and settlement and releases
its claim permit; previously submitted IO can still finish. A tenant without an
active SYSTEM principal terminates `errored` without a state record. No separate
finalizer or owed-delivery queue exists. Scheduled/group activation retains the
same queue path.

A crash loses live and unaccepted progress, including an unaccepted terminal
decision. Direct work never resumes. Queued redelivery recovers the newest
readable compatible revision from Bifrost with the same execution ID, input, source,
policy and original deadline, and may repeat later work, effects and spend; lost
spend is not reconstructed. A recovered terminal decision is delivered without
recomputation. If no checkpoint is readable, recovery starts from fresh state.
A newer accepted revision can temporarily be unreadable. Fixed revision batch
identities prevent overwriting it: a conflicting save makes the writer stale and
retries recovery, and settlement waits for its own saves to be acknowledged.
A failed recovery query defers preparation as unavailable. A snapshot that does not decode
as a supported `ExecutionState` format defers with `execution_state_incompatible`.
A revision the old owner froze just before takeover may still be accepted ahead
of the replacement's and is then inherited; this rare interval is accepted and no
PostgreSQL ownership table closes it. An attempt's execution failure is recorded
in the state with the execution's exact identity before the queue settles it, so
retained reads of it need neither the queue row nor the source Cards. A
cancellation or revocation settles the queue row, which coordinates live work and
writes no revision. After that commit its owner stages a `cancelled` `status`
event with the sanitized cancellation error and the execution's exact Verifier and
subject UIDs, and the execution's input record names its subject's kind and name,
so retained reads of work that never checkpointed need neither the queue row nor a
checkpoint. A running holder learns of the cancellation through
its lost token and records nothing more.

Queue leases renew on the PostgreSQL clock; expiry never revives an old lease.
The background lease-renewal owner sets each claim's local lost/cancelled token
from renewal ticks and from its `LISTEN` on `wyrd_verification_cancelled`, fed by
the cancellation trigger on `wyrd.verifier_executions`; the engine checks that
token and its deadline. External calls or buffered writes may still return late.
A queued execution's original deadline is its admission time (`created_at`) plus
the runtime execution timeout, computed by PostgreSQL in the claim statement; a
reclaim never replenishes it. The Verifier's `limits.timeout_seconds` also counts
from admission. Current defaults remain a ten-minute queue lease and five-minute
queued execution timeout.

Direct verify remains queue-free and fresh requests have distinct identities.
Disconnect stops new request work without creating background Agent execution or
a new resume API. Settled failures in accepted state remain settled.

Dedicated reads preserve existing wire/permission/cursor contracts using accepted
execution identities and exact File references. They do not switch from a PostgreSQL
payload owner to an archive. Group comparisons/dedup, binding summaries and
independent Operator/provider delivery retain their behavior while old execution-row
dependencies are removed. Existing storage/session and evidence retention owners
remain; no new cleanup protocol, tombstones or whole-group serialization is added.

A `VerificationResult` is the compact decision that direct execution, status,
wait, and typed reads return. It carries `execution_id`, optional `run_id`,
the exact `verifier` and `subject`, optional `deployment_environment`, and an
`outcome` of only `verdict` and `requirements` (`id`, `step`, `statement`,
`outcome`, `reason`, `actual`, `citations`, custom `data`, and `detail`).
Check configuration, provenance, steps, and evidence are absent, not null.
`VerificationDetails` is the explicit descriptive read of what one completed
execution ran: the same identity and judgments, each requirement's exact
authored `check`, `provenance`, and an Agent check's `tool_calls`, `steps`
(`id`, `status`, `output`, `attempts`, `duration_ms`, `reason`, `provenance`,
`tool_calls`), and pinned `evidence`. Checks decode as authored data: neither
the server's readback nor client decoding compiles, renders, or executes a
Prompt. SDKs expose it only as `Execution.details` and its typed sibling; no
other read requests it.
Provenance records code hash and runtime, extraction version, Agent and Prompt
versions, effective routes, drift baselines and windows, and input digests.
Tool-call records use the same typed tool identity as permission scope: a built-in
or an external tool's exact tenant-local Mcp Card UID and upstream tool name.
External records also retain the pinned exact Mcp Card reference, including
version and UID; a displayed qualified name alone is insufficient. Existing
arguments, recipient, delivered-output digest and byte count, and error semantics
apply to both, including refused calls delivering no source content. The existing
recording owner retains these records; external calls add no per-tool Cards or
separate recording pipeline. Rust, Python and TypeScript project this contract.
`bifrost.verification.results` is the canonical payload-free result summary,
`bifrost.verification.execution_outputs` holds each result's `requirements`
and `steps`, and `bifrost.verification.execution_inputs` holds each
execution's one input record: declarations for direct and submitted work, a
selector for group and schedule work, and queued activation context. One
reader assembles both projections from the three: verdict from the summary
and requirements from outputs by result ID; details add the outputs' checks,
provenance, and steps and the evidence from inputs by execution ID (a group's
resolved slot lists; an empty map for scheduled Drift). The compact result
drops those fields at the response, never in storage. PostgreSQL stores no input payload values. The recoverable
Bifrost state identifies the exact selected result; never choose
by result-row recency because abandoned deliveries may leave other rows. Existing
canonical verification data retains typed invocation/publication metadata, exact
private File associations, complete sanitized errors and replay identity. State
loading reconstructs logical progress rather than replaying engine instructions.
Unknown IDs are not found only after an authoritative read; unavailable required
sources cause retryable failure. Existing result payload meanings stay unchanged.

Completed details may include optional server-derived code-review inspection.
Reuse canonical report selection, trusted executed Verifier fanout metadata and
the retained-source validation shared with GitHub delivery. Reference the existing
selected output and retained source ranges rather than copying payloads. Report
selection is unique, no retained envelope, invalid, ambiguous or unavailable;
no retained envelope does not establish whether a report was authored. A missing
internal definition makes optional inspection unavailable without suppressing
otherwise readable generic details or requiring a definition grant. Older details
without the extension remain readable. Source commit/path/side/context offsets
stay exact; unavailable source does not hide a readable report. Inspection never
fetches live provider source, reruns verification or changes its verdict.

Finding feedback is separate mutable control data, not verification outcome
content. The verification service owns typed reads and conditional own-assessment
writes over HTTP only; no SDK, CLI or MCP surface carries feedback. Store one current
`correct`, `incorrect` or `not_actionable` assessment and optional plain-text note
(up to 2,000 Unicode scalar values) per subject principal and exact tenant/
execution/selected-result/report-producer/item/finding. Validate the target against
the selected valid retained report; unknown, invalid or ambiguous targets refuse
writes. Preserve subject/actor attribution and principal kind. Feedback never
changes the report, authored verdict or GitHub delivery and supplies no threads,
edit history, delete action or vote score.

`wyrd-sql` owns `wyrd.verification_finding_feedback`, introduced by the new migration
`20261125000000_verification_finding_feedback.sql`: tenant-qualified exact-target/
author uniqueness, assessment/note, attribution, revision and database timestamps,
with forced RLS. Store no copied source/report payload. Read under trusted-parent
and sensitive-content authority; writing also requires `executions:write` on that
parent and only updates the authenticated subject's assessment. After authorization,
a save matching the current assessment/note returns its current receipt with no
write, duplicate or revision increment, even with an old expected revision.
Different values require the current revision; stale edits conflict and preserve
newer feedback. The UI reads current state before another save. No idempotency
ledger or separate retry service is needed. Feedback survives queue cleanup and
author deactivation, remains attributable by ID and is retained until tenant
deletion. Unavailable report evidence cannot expose orphan feedback as finding
proof or allow new writes. No queue cascade or retention scheduler is introduced.

Dedicated execution reads check current caller grants on the trusted retained
authorization parent, plus explicit sensitive-content controls, without requiring
source Card retrieval or leftover queue rows. At acceptance, the parent is the
subject Card for ordinary verification, the Verifier for subjectless direct work,
and the Repository for PR work and all members. Once the queue row is gone, an
execution's accepted identity proves its parent; for work that never
checkpointed, its retained input record does, and its newest terminal `status`
event answers its status and cancellation error. A status event never authorizes on
its own. Exact and family identity survive
with inputs, outputs, events, results, evidence and approvals. Unknown/inaccessible
objects are indistinguishable; unprovable parents remain hidden even from admins.
Parent visibility governs reads/downloads/lists/search/counts before aggregation
or pagination, including SQL and peer reads. Opening another Card definition
requires its own grant. Parent identity never changes owning workload, exact
Verifier, subject or actor attribution. The server reads accepted/recovered execution
state and exact references; clients
do not choose a backend. Ordinary registry/principal control-plane reads retain
their owners. A publication file is stored by the storage owner's validated
server-side put, which opens no upload session; its object-inventory fact is
recorded in background, and accepted descriptor custody is in the run state from
acceptance onward. External File uploads keep their upload-session contract.

Every work record names who the work was for (`sub_principal_id`) and who
performed it (`act_principal_id`). A direct caller A records A/A and a
delegated caller B acting for A records A/B. A queued execution stores the
accepted frozen permission ceiling, identity and delegation, without credentials,
through the acknowledgment handoff and its row, and keeps them across claim, retry,
and restart. Downstream checks require current grants within that ceiling; later
grants cannot enlarge accepted authority, and principal revocation still cancels
unfinished work; caller submission never switches to binding-owner or SYSTEM
authority. A scheduled execution runs with its binding owner's accepted
authority. Wyrd performs model calls, tool calls, input reads, and result
writes as the tenant SYSTEM executor, recording the subject with SYSTEM as
actor; SYSTEM is never a subject and authorizes nothing extra. The runtime's
own reads that prepare an execution never depend on owner credentials. These
are scheduled Drift observation reads and a group's selection of its recorded
verification inputs, outputs, and results. They run as the tenant's credentialless,
role-free internal read principal, which holds `bifrost_query:read` only on
the tables that read needs, with owner and source filters in the statement.
The owner's activity and authority are checked before such work starts. Gateway spend
is charged to the subject.

#### Agents, tools, and workspaces

Agent owns Prompt, tools, run configuration, and `execution_route`;
server-hosted calls require `wyrd_gateway`. Overrides are keyed by step or
requirement ID and replace that call's route whole. Step and check Agents
follow the same tool rules; span data a judge reads live stays outside the
pinned snapshot. An Agent may declare a `workspace` mapping read-only `/inputs`
paths to evidence: an execution-scope reference such as `inputs.policy`, or
`{artifact: {card, path?}}`, which selects an exact inventory file, a
directory prefix matched on `/` boundaries, or the whole collection of an
Artifact Card that registration pins to an exact version and UID. Fixed
selections are part of the Verifier version, so execution input cannot
replace them and a newer Artifact version never retargets them; overlapping
destinations are refused at declaration, and a selection matching no file is
refused before any model call. Only selected files are staged, unparsed;
mounting and listing never extract a document;
each is a citable attachment slot counted with the other inputs. `/work` is
bounded scratch for that invocation only.

`extract` with `extractor: pull_request` is the one way an Agent reviews
pull request source. It reads only the queued execution's admitted pins and
its tenant's GitHub connection; a Verifier holding it is registered
`queue_only`, and an execution with no accepted pull request source is
refused before any acquisition. The extractor chooses the review baseline
from the pull request's execution history: the newest completed execution of
the same pull request under the exact same Verifier whose source was
extracted, recorded with its completion and independent of its verdict.
Without one, or when the pipeline reports that head rewritten or
unavailable, the review is full with `first_review`, `policy_changed`,
`history_rewritten` or `history_unavailable`. It calls the code-review
pipeline once for pinned evidence; Wyrd never clones, indexes or ranks the
repository. The output is ordinary step output whose shape the server owns:
`format`, the pinned `pr`, `review` (mode, `comparison_base`, `previous`
execution, `fallback_reason`, and the whole pull request as `full_pr`), the
active `changes` with exact before/after source or binary, unavailable or
excluded identity, and the library's selected `context` with its omissions,
budget and coverage, unchanged. Agents receive it only through declared
`inputs` and `workspace` JSON mounts; it is not a source checkout or implicit
input to other Agents. Dependents consume the live value without waiting for
persistence; only extraction held in an accepted revision is reused on
recovery, so the library's context lifetime never invalidates retained
evidence. An empty active change is evidence, never a pass, and missing
source, omissions and model input limits fail honestly through existing
step, requirement and model limits.

`AgentSpec.tool_names` selects server-owned built-ins: `cards.list`,
`cards.get`, `bifrost.list_tables`,
`bifrost.describe_table`, `bifrost.query`, `fs.list`, `fs.read`, `fs.search`,
`fs.extract`, `fs.write`, `code.run`, and `publish`. `fs.read` returns a UTF-8 file's actual lines
with `lines` locators and a resumable `next`, refusing directories and
non-UTF-8 files. `fs.search` returns one bounded hit per matching line across
visible inputs and scratch, in path order, skipping non-text files: a
case-insensitive literal by default, with `regex`, `case_sensitive`, a `path`
file or directory scope, and a filename `glob` (the basename, or the path
relative to the scope when it contains `/`); an invalid pattern or scope is
refused and a cut result says `truncated`. `fs.extract` takes one input
`path` and a new `/work` `output_path`, writes the server extractor's JSON
without overwriting, and returns `{output_path, sources, extractor_version}`.
`fs.write` creates or replaces one UTF-8 file under `/work`, creating safe
parents within the `/work` budget, and returns `{path, bytes}`; `/inputs`,
traversal, and link or file parents are refused. `publish` is step-only: it
snapshots one `/work` file or directory, or takes one JSON value (`null`
included), under a logical name unique within the step attempt, and returns
`{name, kind}` only after the execution state accepts it, keyed by the
provider tool call so a replayed call returns its original receipt. The host
supplies the producer step, item, iteration, and attempt; a final answer is
never a publication. An Agent that selects `fs.write`, `code.run`, or
`publish` gets private `/work` scratch without a declared input mount. The
Invoker resolves them before the first model call through the existing
`ToolResolver`/`ToolRegistry`; an unknown or repeated name fails, the
reading `fs.*` tools need a workspace or a scratch writer (`fs.write`,
`code.run`), and a workspace needs a tool that uses it. There is no arbitrary URL fetch
tool.
The catalog also exposes entity-owned tracking reads and Artifact inspection:
experiments.search_runs/get_run/get_metric_history/list_artifacts and
artifacts.list_files/download/open. Definition discovery stays with cards.list/get.
Artifact inventory is bounded and does not acquire originals. Download verifies a
selected original into safe invocation /work staging and returns the resulting
path plus exact source/digest; it never means visual inspection. Open consumes an
exact Artifact/file, admitted workspace path or invocation/tenant-bound external
file handle, returning bounded actual pixels, cells or text with source locations,
selection, continuation and limitations. It is not an arbitrary URL fetch tool.
Mounted, deferred-CI and discovered files share readers and custody. Modified
workspace bytes invalidate their original-source mapping. Preserve typed media
through provider conversion and journal/session continuation; JSON metadata or a
URL alone does not establish model-visible pixels. Permissions/resource budgets
apply at each source. Retain selected identities for rereads; unsupported formats,
vision and retention limits remain explicit. UI HTML preview is isolated and does
not imply Agent browser execution.

Every call first needs `{"resource":"tool","action":"invoke"}` with scope
`all` or `{ "tool": <exact name> }`, then the called capability's own
permission (for `bifrost.query`, read on every table it touches). Neither
grant implies the other, and neither is inferred from `verifier:run` or the
Agent declaration. Calls run under the execution's accepted authority; each
decision is audited non-blocking.

fs.search and fs.read additionally accept `view: file | evidence`, default
file. The file behavior above remains unchanged. Evidence view matches/reads
canonical source-unit text with bounded results, server-issued references and
original-source metadata. fs.list indicates view availability. A supported
`/inputs` document (PDF, PPTX, DOCX, XLSX, CSV, JSON, Markdown, text, HTML)
has an evidence view directly, with native Page, Slide, Lines or JsonPointer
locators, so an Agent searches, reads and cites it on its first tool turn with
no `fs.extract` preparation, from the model or from `code.run`. fs.extract keeps
its locked JSON output and registers an evidence view for that output path from
the canonical extractor units: PDF pages, PPTX slides and canonical JSON pointers
are not physical lines of the extracted JSON. Unsupported/unavailable views and
truncation/continuation are explicit; no match does not assert exhaustive access.

Views retain original provenance and are tied to exact content; mutation through
fs.write or code.run cannot issue new references from a stale derived view.
Existing issued references still name their pinned original source. Known source
lineage without exact reverse mapping permits only whole-source references;
ordinary scratch has no original-evidence authority. A selected value's view
cannot reveal unmounted content. Apply the same source/tool permissions, capture,
resource and deadline budgets. Reuse the workspace, extractor and original
location validator; no extra search-agent loop, search service, OCR, archive-member
locator or input capability is implied.

The process Citation Index owns document extraction for evidence views and
citation validation. It holds the canonical `ExtractOutput`, never a flattened
text copy, keyed by tenant, the SHA-256 the server computes over the acquired
bytes (never a client-declared upload digest), and the extractor version.
Lookup is per document, never per unit, match or citation: bounded process
memory, then one internal `wyrd-storage` object, then one extraction whose
output is written back. That storage lookup and write are the only storage
waits evidence views add; they add no public HTTP call or SQL/Bifrost
statement. Concurrent builds of one key coalesce. Extraction stays within
`HostedLimits`, and retained entries are charged to process memory and evicted
least recently used; a document too large to retain is still served within
those limits. A memory or storage failure is a busy or retryable
infrastructure outcome, never an invalid citation, and neither a refusal nor
a partial build is persisted. A hit grants nothing: source, tool and
selected-content authorization apply as on a miss, and equal bytes in another
tenant select another entry. Index objects are internal, never Artifact files,
inventory or an API.

Authorized immutable mounts may borrow already resident verified bytes
from staging, retaining exact object, size, digest and mount provenance.
A resident query performs no workspace reread or full-source rehash.
Otherwise keep the bounded staged read and hash without another download.
Search, read and grouped validation borrow canonical PDF pages and physical
source lines through wyrd-extract on the blocking worker. Preserve ordering,
line endings, continuations and original locations. Do not copy untouched
units or pin a document with a snippet. Retain charged owners through the
last reader including cancellation. Add no index, retention budget or IO
wait. Authorization and independent validation still apply on every use.

Inside an Agent's `code.run`, and nowhere else, Python may
`await call_tool(name, arguments)`: `name` is a declared dotted built-in
other than `code.run`, `fs.write`, and `publish`, `arguments` one JSON
object. The server resolves,
authorizes, executes, and records each nested call through the same path as
a model's direct call, under the same accepted authority; Python cannot
choose an identity, tenant, or credential. An unknown, undeclared, or
excluded target is `WYRD_AGENT_404_TOOL_NOT_IN_AGENT` and invalid or
oversized input is `WYRD_TOOL_422_INPUT`; neither dispatches or is recorded.
A tool failure raises a catchable `RuntimeError` carrying the compact
problem JSON; budget exhaustion, Busy, the deadline, and cancellation end
the program and cannot be caught. Values cross as lossless JSON. Authored
`code` actions and checks have no bridge.

One logical Agent invocation, across its authored retries, has one request
allowance (`WYRD_VERIFICATION_AGENT_TOOL_MAX_CALLS`, default 128) counting
direct calls, `code.run`, and nested requests, refused ones included, with no
refund; the request after the last fails with
`WYRD_VERIFICATION_422_TOOL_BUDGET_EXCEEDED`. Each attempt records the
invocation's spent count in the execution state as each request spends, and
a later attempt, after a capacity refusal or an interruption, resumes from
the latest persisted count; requests spent after it persisted may be spent
again after an interruption. Arguments are bounded by
`WYRD_VERIFICATION_TOOL_ARGUMENT_MAX_KIB` (default 64). The Agent's
`tool_concurrency_cap` (default 8) bounds active non-code calls of both
origins together; `code.run` holds no permit its children need. A suspended
program holds no `/work` lock: each Python write and each extraction
serializes on its own, extraction never overwrites, and both share one
`/work` write and scratch budget. Every call is recorded once, flat, in start
order, with tool, arguments, `recipient` (`model` for a direct call, which
includes the outer `code.run`, `code` for a nested one; absent historically
means `model`), output digest, and delivered byte count; a call that
returned nothing has no digest, zero bytes, and a safe error. Records
survive failed and inconclusive results and retries. Nested results reach
the model only through the program's own output.

`code` and `code.run` run in two per-process pools of reusable Python worker
processes hosting the Monty interpreter, one for direct and one for queued
work, with a fresh interpreter session per
operation: no Python globals, mounts, callbacks, output, accepted authority,
or allocator budget crosses operations or tenants. A worker returns to the
pool only after a completed program or a Python error and a confirmed reset;
a crash, cancellation, timeout, stopped tool session, or failed reset
discards it. Isolation is portable and identical on every supported platform:
the interpreter has no network, subprocess, host-package, or host-file
access; its allocator enforces the memory limit, which is not an
operating-system RSS limit; files are reachable only
through parent-serviced mounts; tool calls only through the parent's
mediated bridge, which is not network access from the worker; and the parent
enforces deadlines and reaps workers. The worker holds no credentials or
server state. Memory, file, archive, extraction, scratch, tool-result,
tool-argument, tool-request, and deadline limits are startup environment
settings; slot limits only lower them. They are per-operation ceilings, not
reserved capacity.

Hosted capacity follows the process resource plan, not fixed counts.
`wyrd-runtime` owns one workload manager over the process memory ledger and
the disposable-scratch ledger for the data-root filesystem, which Bifrost,
gateway request buffering, and hosted verification all charge, so no byte is
promised twice and an ownership transfer is not another charge. Gateway,
verification, and Bifrost share the managed budget with equal weights and no
fixed partitions or charged entitlements: below the admission target work
borrows unused capacity within its local ceilings; under contention each
demanding workload, then tenant, gets a soft share and work above its share
pauses; under persisting critical pressure the manager cancels one cancellable
operation from the workload furthest above its share, never acknowledged
durable work or mandatory settlement. The server composes the manager from the
Bifrost plan ([Admission and memory](bifrost-design.md#admission-and-memory));
Vala never imports server concepts, and `wyrd-spec` holds none of it. CPU is
shared the same way: one managed lane per effective CPU admits runnable Python
turns, substantial gateway encoding and decoding, Scribe CPU jobs, and Oracle
and Forge execution, least normalized service first. A lane is running work,
not an operation-lifetime permit: it is released before any IO, memory,
downstream, or provider wait, and admission is non-preemptive.

A Python operation charges what it actually retains, when it is materialized:
its code and globals, and the frames and media the parent holds. The worker's
own heap counts through bounded telemetry the worker reports every 100 ms;
there is no peak envelope, frame-copy multiplier, or reserved session charge,
and `WYRD_VERIFICATION_MONTY_MEMORY_MIB` stays a per-session allocator
ceiling, not a reservation. A refused new buffer is discarded and the
operation is Busy. There is no worker, workspace, or waiter count. A worker
keeps its last reported usage through idle, reset, and cancelled states,
because its allocator keeps freed pages, until a newer sample or its
confirmed exit; a worker whose telemetry is 500 ms stale takes no new work
until it is visible again. Under critical pressure idle workers are reaped to
return their usage. `WYRD_VERIFICATION_MONTY_MIN_WORKERS` (default 1) is each
pool's prewarming target, and warm workers count and are reaped like any idle
one. A program holds a CPU lane only while Python runs; suspended on a host
call, a nested tool call, or the `/work` writer, it releases the lane and
competes for one again when it resumes. Workspace
inputs charge scratch at their declared size and stream to disk with memory
charged per chunk, and each `/work` write charges scratch before it lands;
those charges are refused at once, never waited for.

A capacity refusal is Busy: the process, not the code, lacked capacity, so it
never becomes a verdict or reaches the program. A direct execution has one
deadline, `WYRD_VERIFICATION_TIMEOUT_MS` (default 60 s) after the request
arrives, lowered by the Verifier's `limits.timeout_seconds`, covering capacity waits, target lookup, staging, checkout,
execution, and resumption; nothing restarts it. Busy before that deadline
answers `WYRD_SERVER_503_SERVICE_UNAVAILABLE` with HTTP `Retry-After: 1` and
a `reason` detail; a wait the deadline ends answers
`WYRD_VERIFICATION_504_EXECUTION_TIMED_OUT`. HTTP and MCP return the same
problem document, and SDKs project it without replaying a direct call. A
queued execution refused capacity returns to the queue without spending an
attempt. Cancellation removes a waiter and stops mediated work; a cancelled
operation's worker usage stays counted until its killed worker is gone.
`POST /v1/verification/execute` and `POST /v1/verification/enqueue`, like
`POST /v1/query`, bypass the protected edge's in-flight limit
(`WYRD_HTTP_CONCURRENCY_LIMIT`, default 1,024) and pass their bodies
unbuffered, because hosted admission bounds them by bytes. Every other route
keeps that limit, and a buffered body is charged to process memory before it
is buffered, with the same 503 and `Retry-After: 1` on refusal.

Operational metrics use bounded labels only, never tenant or request:
`wyrd_verification_hosted_operations{state}` and
`wyrd_verification_hosted_bytes{state}` (`waiting`, `active`),
`wyrd_verification_hosted_refusals_total{reason}` (`memory`, `expired`),
`wyrd_verification_hosted_wait_seconds{outcome}` for queued waits,
`wyrd_verification_python_workers{state}` (`runnable`, `suspended`), and
`wyrd_verification_python_worker_events_total{event}` (`spawn`, `reset`,
`reap`). The hosted wait is the `verification.direct.capacity` benchmark
part, nested inside the Verifier's blocks so it never enters the server
overhead residual; benchmark collection records worker CPU, memory, and
churn apart from parent-only server CPU (`benchmarks/README.md`).

Direct `verify` and queued executions share one hosted capacity owner per
process: one Python sandbox pool, one runnable-turn bound of the effective
CPUs, and one model-call limit (`WYRD_VERIFICATION_MODEL_CALLS`), all
charged to the one process memory and scratch ledger only while in use, with
no fixed queued reservation. `WYRD_VERIFICATION_DIRECT_EXECUTIONS` and
`WYRD_VERIFICATION_QUEUED_EXECUTIONS` cap each mode's concurrent executions
and hold nothing idle. Direct admission refuses when
capacity is full; queued work waits, and a resumed or retried queued
execution is admitted again. A model call takes a permit before entering the
ordinary gateway path, whose tenant and subject limits, budgets, and
accounting still apply. Both modes run the one engine with the same
authority, evidence, billing, cancellation, and platform behavior. Postgres,
gateway, and provider capacity remain shared. A Verifier whose
registration-derived `queue_only` is true is refused by `verify`
before any step runs, never converted to a queued request. The queued
execution deadline is the original ceiling of everything a queued execution
waits for, including approval periods; waiting never resets it.

#### Drift checks
A `drift` check flattens the existing `DriftSpec` next to `on:
inputs.<samples slot>`. No scheduling, no dispatch: scheduling is a
`Trigger`; dispatch is an `Operator`.
```yaml
check:
  kind: drift
  on: inputs.<samples slot>
  method: DriftMethod            # Spc | Psi | Custom
  signal: DriftSignal            # how the measurement enters the check
  condition: DriftCondition      # when a sample is judged drifted
  profile: DriftProfile          # matching PSI, SPC, or Custom config
```

**`Agent`, `External`, and judge-score methods/signals are deliberately absent.**
They have no complete input, fitting, or scoring contract here.

`DriftSignal` is a closed enum:

| Variant         | Carries                                          | Use |
|-----------------|--------------------------------------------------|-----|
| `Distribution`  | `baseline_ref: CardRef` (→ Data), `features: [string]` | PSI / SPC over a baseline dataset |
| `Metric`        | `name: string`                                   | Named scalar from subject runtime (mae, p99_latency_ms, tokens_per_call, cost_per_run_usd) |

`DriftCondition` is a closed enum — one comparator vocabulary, no separate
"baselined" shape (baseline + delta resolves to `Outside { lower, upper }` at
authoring; the card stores resolved bounds):

| Variant         | Carries                          | Fires when |
|-----------------|----------------------------------|------------|
| `Statistical`   | —                                | The method's profile decides (PSI threshold, SPC X-bar/S limits) |
| `Above`         | `limit: f64`                     | Sample > `limit` |
| `Below`         | `limit: f64`                     | Sample < `limit` |
| `Outside`       | `lower: f64`, `upper: f64`       | Sample < `lower` or > `upper` |

Fitted state is owned by `vala-drift`, keyed by tenant, exact Verifier, and
requirement ID. Existing threshold, minimum-sample, baseline-readiness, and
insufficient-data rules apply; per-feature statistics, thresholds, counts,
flags, and window identity are in the requirement `detail`.

#### Code-review source cache

Code-review source preparation runs the independent `bohmian-code-review`
pipeline over Wyrd custody. Its immutable snapshot and context objects live in
the configured object store under `<tenant>/code-review/`, created only when
absent; its snapshot pointers, snapshot records and context records live in
`wyrd.code_review_snapshot_pointers`, `wyrd.code_review_snapshot_records` and
`wyrd.code_review_contexts`, scoped by tenant RLS, installation and numeric
repository id, with PostgreSQL-stamped lifetimes. No object bytes are stored in
PostgreSQL. The cache is a reusable acceleration, never evidence: a review's
accepted source, findings and verdict are retained by Bifrost, and cache
collection or expiry never removes them. Context expiry is enumerated across
tenants on the operator pool; each deletion runs on the owning tenant's
connection.

### Bifrost

Bifrost is Wyrd's public OLAP warehouse surface and the analytical substrate
used by Vala. It is server state, not a Card kind, deployment
role, or client-side runtime. Its physical analytical identity is
`(tenant, logical table)`; there are no shared physical analytical tables.

The complete Bifrost architecture—including Scribe ingestion and recovery,
Oracle admission and query execution, Forge publication and maintenance,
resource limits, WALs, tenancy, and audit acceptance—lives in
[`bifrost-design.md`](./bifrost-design.md), which is authoritative for the
subsystem.

The public client path is singular:

```text
Rust / Python / TypeScript SDK
  -> wyrd_client::Bifrost
  -> shared wyrd-client HTTP and gRPC transport
  -> wyrd-server public edge
  -> server-owned Scribe, Oracle, and Forge
```

`wyrd_client::Bifrost` owns table registration, listing and description,
buffered ingestion, query streaming and lifecycle operations over shared
authentication, HTTP, and gRPC. `QueryClient` and
`BifrostGrpcTransport` are facade implementation mechanics, not sibling public
clients. Gate is the server dispatcher; it is neither a client type nor a
deployment target.

Every Bifrost query, including a Verifier's query, uses the same query service
and published-plus-live source behavior. The request exposes no visibility,
freshness, or query-class choice. Oracle selects Interactive or Analytical
automatically from the one DataFusion physical plan. A successful query returns
each row its selected published and online live sources hold exactly once,
including rows published while it runs. A Scribe that cannot be listed yields a
degraded terminal; losing a Scribe whose capture was accepted fails the query,
even before its first row. `bifrost-design.md` owns the source-selection and failure details.

### Browser RUM

Browser RUM is customer-application execution evidence linked to a Service: a
browser's views, requests, errors, named actions, long tasks and Web Vitals,
stored per tenant and read beside that Service's server traces. It is not a
Card kind, a consent or policy engine, Session Replay, or direct public
browser ingestion.

```text
browser (wyrd-ai/browser) -> application's same-origin relay
  -> POST /v1/rum/applications/{name}/batches as the application's Service
  -> Postgres event claims + Scribe outbox -> bifrost.rum.events
  -> sessions, errors, performance reads -> HTTP and the Observe Browser view
```

- **Application.** A tenant RUM application (`wyrd.rum_applications`) names a
  Service family and its allowed environments. A batch's release must be an
  exact version of that Service. The browser cannot choose tenant, Service or
  authority; the relay's credential and the stored application do.
- **Collection.** `wyrd-ai/browser` is browser-safe: no native addon, Node API
  or `WyrdClient`. Applications configure signals, sampling, session policy,
  route and resource normalization, `beforeSend` filtering and redaction, and
  the origins that receive W3C `traceparent`; they may start stopped and wire
  their own consent through `start`, `stop` and `clear`. It never captures DOM
  text, form values, bodies, headers or cookies. Delivery is bounded and never
  blocks the page; diagnostics report queue, retries and drops.
- **Ingest.** Event and batch ids are UUIDv7 and stable across retries.
  Duplicate event ids within a single batch are rejected by request validation,
  and each valid batch stages directly to Scribe under a deterministic batch-id
  fence derived from `(application_id, batch_id)` with zero per-event PostgreSQL
  receipt writes, so a retried batch stores nothing twice and `wyrd_ingested_at`
  records the server-stamped ingestion time.
- **Source maps.** CI injects content-derived debug ids
  (`wyrd rum sourcemaps inject`) and uploads maps
  (`wyrd rum sourcemaps upload`) as private storage objects indexed in
  Postgres and recorded in the object inventory. Error reads resolve stacks by
  debug id or by release and minified path, never by fetching frame URLs; a
  late upload resolves earlier errors, and a deleted or expired map reports
  `unavailable`. Original frames need `rum_source:read`.
- **Reads.** Every read filters one application over a resolved absolute
  ingestion-time (`ingested_at`) range. Sessions, a session's timeline, error
  groups and an error's occurrences are pages of 50, reading 51, continued by
  opaque cursors bound to the application, range and selection. A session
  reports its latest event's release and environment and the first and last
  client time of its events in range, not the session's lifetime. Errors
  group exact stored type and message pairs with an approximate
  affected-session estimate; a selected error is exact, with its mapping.
  Performance runs seven statements, at most four at once, and answers once
  after all settle: approximate p75 over each measured view's latest vital
  sample, vital trends, and ten-row slow-page and slow-request previews, with
  a failed section named in `problems` beside the others. Only requested
  sections read events, and a failed application or permission check reads
  none. The lowest and highest session sampling rates are reported, since
  sampled data is not total traffic.
- **Surfaces.** HTTP under `/v1/rum` and the Observe Browser view own
  exploration reads; the `Rum` handle in `wyrd-client`, with Rust, Python and
  TypeScript projections, covers applications, ingest and source maps only.
  The CLI has the source-map commands. RUM has no MCP tools.
- **Retention.** No RUM-specific default: events follow tenant table
  expiration, and source artifacts follow the deployment's bucket lifecycle
  rule on the tenant's `rum/` prefix; an expired object reads as an
  `unavailable` mapping.

[`wyrd-security-posture.md`](./wyrd-security-posture.md#resource-and-retained-data-visibility)
owns the RUM permissions.

### Saved analytics

Saved queries, charts and dashboards are tenant resources, never Cards. Each
has a stable `AnalyticsAssetId` and immutable numbered revisions. A definition
holds SQL, typed parameter declarations, visualization settings and layout;
it never holds results, credentials or rendered output. `wyrd-spec::analytics`
owns the contract and its pure structural validation; the server
`Analytics` owner in `wyrd-server` owns persistence, authorization and
execution; HTTP `/v1/analytics/*`, `wyrd_client::Analytics` (Rust, Python,
TypeScript), the `wyrd analytics` CLI and the `analytics.*` MCP tools are its
projections.

- **Revisions.** A save names the `base_revision` it edited; a stale base is
  `WYRD_ANALYTICS_409_REVISION_CONFLICT` with `details.current_revision`, so
  the editor rereads and merges instead of overwriting.
- **Pins.** A chart's saved query and a dashboard's panels pin an exact
  revision. Revising a library asset never changes what already pins it.
  Archive refuses new placements (`WYRD_ANALYTICS_409_ASSET_ARCHIVED`) and
  keeps existing pins working. Copy makes a new asset from one readable
  revision, recording provenance.
- **Association.** An asset is private to its maintainer unless associated
  with a Service family, whose Card authority then governs it. A Service's
  own `spec.charts` are versioned with the Service and carry inline queries.
  Saving or revising an associated asset whose query cannot be restricted to
  a Service population (a table without population columns) is
  `WYRD_VALA_400_QUERY_POPULATION_UNSUPPORTED`; the check plans the query and
  runs nothing. Listing with `service_uid` reads a family's assets as viewed
  in that exact version, so a reader of the version alone sees them.
- **Access.** `GET /v1/analytics/assets/{id}/access` answers the maintainer,
  association and one page of at most 100 explicit grants in grant order;
  `next_cursor` passed as `after` reads the next page. A grant or revoke
  answers the first page after the change. Dependency checks read the
  recipient's own grants on the dependencies, never a displayed page.
- **Execution.** Every run reads through the ordinary Bifrost query service
  as the viewer, never the author. A Service-scoped run restricts every scan
  to its `ResolvedPopulation`
  ([Oracle](./bifrost-design.md#immutable-planning-and-source-authority)):
  `exact` for `selections.scope` (one Service version's UID and its directly
  declared component UIDs), or `family` for `family: true` with
  `selections.service` (that recorded `service_name` across versions).
  `family` beside `selections.scope` is `WYRD_SPEC_400_VALIDATION`. Each
  outcome's executed query names the population that ran.
  Result-schema drift is reported in the outcome and never edits the
  definition. The executor resolves the selected range once per execution
  and reaches SQL only through the query's typed `range_start`, `range_end`
  and `bucket` bindings; it adds no time predicate to any scan. Time and
  identity bounds are the statement's own: built-in and shared queries carry
  explicit predicates on each source's time column, and authored SQL is
  windowed only where it uses its range bindings. A dashboard runs at most
  24 panels, at most `MAX_CONCURRENT_PANEL_READS = 4` reads at once,
  deduplicating only reads identical in SQL, bindings and population within
  one request; nothing is cached across requests or viewers. Each panel carries its own outcome, so a
  refusal or failure never hides another panel. An unsaved definition
  (built-in or declared charts) runs the same way through
  `POST /v1/analytics/dashboards/execute`, so one page load is one request;
  further `batches` of 24 and, with `family: true`, the Service family's
  latest dashboard run in that same request under the same limit.
- **Reopen.** `GET /v1/analytics/assets/{id}/query` returns a query or chart
  with the query it runs, a saved reference resolved to its pinned revision in
  the same read; the pinned target is authorized and audited like a direct
  get, and a dashboard is `WYRD_ANALYTICS_400_INVALID_DEFINITION`.
- **History and references.** `GET /v1/analytics/assets/{id}/revisions` and
  `/references` answer pages of `COLLECTION_PAGE_SIZE = 50`, reading 51;
  `next_cursor` passed as `after` continues only that collection of that
  asset, and every page reauthorizes. Revisions are summaries, newest first,
  without definitions. References are the current revisions pinning the
  target, ordered by referencing asset id and pinned revision, with visibility
  applied before `LIMIT`; `hidden` counts the unreadable entries of the whole
  collection, whatever the page.
- **Home.** `GET|PUT|DELETE /v1/analytics/home`, projected by the Rust,
  Python and TypeScript `Analytics` clients only, read, set and clear one
  pointer per tenant and principal (`wyrd.analytics_home_selections`) to an
  ordinary dashboard. GET never writes and answers `dashboard: null` when
  nothing is selected; a selected dashboard that became unreadable is
  refused, never replaced by defaults, and an archived one still reads. PUT
  accepts only a readable, unassociated, unarchived dashboard. DELETE clears
  only the pointer. A saved empty dashboard stays empty.

Access rules live in
[the security posture](./wyrd-security-posture.md#saved-analytics-access).

### Coordination clock

The system evaluating a time predicate owns the timestamp used by that
predicate. PostgreSQL owns database coordination time: work availability,
schedule eligibility, claims, leases, heartbeats, retry/backoff eligibility,
worker deadlines, retention cutoffs, and ordering timestamps that affect those
decisions use `statement_timestamp()` in the owning SQL statement. Relative
deadlines are computed in SQL from a bound duration, and PostgreSQL returns a
verdict or remaining interval when Rust must react to a database deadline.
Rust does not bind its wall clock into coordination columns or compare a
PostgreSQL timestamp with `Utc::now()`.

Rust `Instant` owns in-process timeouts, sleeps, poll deadlines, and latency.
The producer owns domain and event facts such as observation time, execution
start/end, caller-declared expiry, and JWT `iat`/`exp`. Explicit future
scheduling remains representable, but a computed "next future" schedule uses a
PostgreSQL timestamp returned by the owning statement as its anchor. Wyrd adds
no clock abstraction, skew tolerance, synchronization setting, safety margin,
or permanent source checker for this rule; each shared coordination write path
is protected by a behavioral regression test.

### Trigger
Decides when a bound Verifier runs. A Trigger is one flattened, closed
activation; it names no Verifier, Operator, subject, threshold, pass-rate
criterion, or other verdict matcher. A verification binding's `runs_on`
supplies it inline or by reference; the same Trigger Card may serve any number
of bindings.
```yaml
spec:
  description?: string
  kind: schedule | group_end | pull_request  # closed activation discriminator
  cron: string                            # schedule only
  tz?: string                             # schedule only — IANA tz name, default UTC
  after: duration                         # group_end only — elapsed since the newest acknowledged source evidence
```

`group_end` binds only a Verifier with source inputs and judges each caller
group once it ends (see Grouped verification under Verifier).

`pull_request` carries no fields and is valid only on a Repository's
`verified_by`; any other subject refuses it. It is the closed activation for a
connected repository's pull requests, not an arbitrary provider event name.

For `schedule`, each due occurrence creates one
execution per active binding over that binding's subject window
`[previous boundary, due)`, filling each `samples` slot from its own
`features`. The scheduler freezes the window's observation `record_id`s for
the subject when it prepares the occurrence and records them, with the
window, as the execution's `schedule` input record; every requirement and
retry reads exactly that population, an empty window is a real empty
selector, and later observations never change a prepared run. Missed
occurrences are skipped, not backfilled. A Trigger never
fires on its own: nothing runs merely because a Trigger Card is declared,
and one schedule occurrence shared by two subjects creates two subject-scoped
executions, never one mixed-subject execution.

Queued-execution creation follows Scribe's acknowledgement and never delays
it. After the ack, the server puts one request per submission into an
in-process outbox. One writer drains it in multi-row inserts, several per
tenant at once, each deciding idempotent replay and conflict in its
transaction. Requests sharing an idempotency key are written in arrival
order, so a repeated request inserts nothing. The outbox is bounded, but each submission reserves
its slot before its inputs are staged, so the hand-off is never refused; a
`submit` that finds no room is refused with
`WYRD_VERIFICATION_429_STAGING_FULL` before anything is staged. The outbox
never drops a request because PostgreSQL is slow or down: a failed write
keeps its batch and retries with backoff. Verification owns this outbox; graceful shutdown keeps it
open through Bifrost's final Scribe flush, so a late acknowledgement still creates its row, and then
flushes it before its dependencies close. A hard kill loses
only unwritten requests, and every loss the process observes is counted and
logged.

For `pull_request`, the server admits from a signature-verified GitHub
`pull_request` delivery for a connected, selected repository. Opened,
reopened, ready-for-review, synchronize and base-changing edits are observed
and can admit; converted-to-draft and closed are observed and deactivate;
other edits, and every admitting event while the pull request is a draft, are
not. A binding activates on pull requests through an inline or a referenced
`pull_request` Trigger alike. The
server mints a narrowed installation token for the installation that routed
the delivery, takes a per-pull-request lock, then takes a PostgreSQL
observation time and reads the pull request's current state from GitHub
while holding it; the delivered payload never decides the source. A later
delivery of the same pull request waits on that lock, so its read is always
newer, including when the earlier decision writes nothing. The decision
commits only while the tenant's connection slot, locked after the read, is
still at the revision the token was minted under; access lost or replaced
meanwhile leaves the delivery retryable and admits nothing. An observation
older than the newest accepted one or the last deactivation is obsolete and
owes no work. Otherwise the
current base ref, head commit and head repository identify a generation, and
the selected Repository version's `pull_request` bindings, its declaring
principal and the Verifier and Trigger versions are frozen into one reserved
execution per binding before any hand-off. A newer generation cancels every
unfinished execution of the older one with `pull_request_superseded` and
fences its running leases, and a newer source the selected policy binds no
Verifier to does the same and deactivates the older generation, so it is
never replayed as current; close, draft conversion and loss of repository
access (repository removal, suspension, uninstall or disconnect) cancel with
`pull_request_closed`, `pull_request_draft` and `repository_access_lost`. Settled history keeps its pins, and a policy
re-declaration affects only later generations.

An authenticated Wyrd PR-wide fresh-review operation, available through HTTP,
the SDKs and explicitly write-scoped MCP, is the additional admission input.
It takes host, repository id, PR number and an idempotency key; tenant and caller
are authenticated. The caller needs current `cards:read`, `verifier:read` and `verifier:run` on
every selected member before acceptance. The same admission owner rechecks
connected access and current open, non-draft source under the per-PR lock and
connection fence. A distinct request creates a new generation at an unchanged
head under the selected policy, retaining the declaration's accountable
execution authority and existing refusal/supersession semantics. Caller-supplied
policy, membership, source or execution authority is not accepted. No selected
PR bindings means no fresh set. A retry of the same tenant/PR/key returns its
accepted generation and members across restart and later source/policy changes,
never reactivating obsolete work. Retained verification admission records hold
that identity; ordinary source-event replay remains unchanged. This operation
does not add GitHub Check rerequest hooks or a UI rerun control.

The reserved executions then follow the same Scribe hand-off and outbox as
`submit`, keyed by execution so a replay stages identical rows, and become
due only when the outbox commits them. A delivery is answered 2xx only after
every execution of its generation is due, or after durable obsolete or
refusal settlement establishes that no work is owed; a refusal settles as an
`errored` execution, and an unavailable authority store answers non-2xx. A
generation's exact source, selected policy and every member execution,
including terminal refusals that never become runnable, are recorded as one
`bifrost.github.pull_request_reviews` row per execution, staged after the
handoff's activations commit and never awaited, on a Scribe outbox lane no
other write shares, so PR history is never an admission, input, activation or
execution prerequisite. An interrupted handoff records
no rows until a replay completes it; neither an observed subset nor delayed
older records can define a complete or newer current set. The newest observed
generation is current. Verifier and Repository refs are frozen when bindings
resolve, so later Card edits never rename a settled member. A
redelivery of an accepted generation that is still current and not
deactivated re-stages the stored pins, never a newer policy; a newer source
is admitted under the selected policy instead, and a closed or draft pull
request admits nothing. A pull request read GitHub refuses or rate-limits is
unavailable, not absent. GitHub does not redeliver failed deliveries on its own, so the GitHub
owner scans the App's delivery log and asks GitHub to redeliver each delivery
without a 2xx attempt until a bounded number of redeliveries is logged;
replicas scanning at once may each ask, and shutdown abandons a scan still
waiting on GitHub. Reading a pull request's execution, or its progress and
publications, needs read on its retained Repository authorization parent,
without separate exact-Verifier read or GitHub configuration access. The trusted
parent survives in accepted records independently of the queue row; apply
sensitive-content checks before returning membership or counts.

A `pull_request` execution's results reach GitHub in the background once the
runner settles or parks it, and again for every current pull request
execution when the server starts. Delivery reads only the accepted state, its
selected result and the retained extraction; it never recomputes verification,
never waits on or changes the verdict, and owns no SQL table or column. Each
execution has one Check, named per binding, with `external_id` the execution
and `head_sha` the reviewed commit: `passed` concludes `success`, `failed` and
`errored` `failure`, `inconclusive` `action_required`, `cancelled` and
`timed_out` themselves; waiting evidence or approval is `in_progress` with an
explanation; waiting only creates the Check, never updates an existing one,
so a completed Check never returns to it. Of the execution's
accepted successful final step outputs (each fanout item, only a repeat's
final output, never a failed attempt or discarded speculation), none holding a
`code_review` envelope gives a summary-only Check, one renders, and more than
one, or a malformed one, is shown as `report_ambiguous` or `report_invalid`.
A rendered report, even one with no inline finding, adds one `COMMENT` review
on the reviewed commit carrying the execution marker. Every anchor must lie in
retained source: either side of a changed file or a selected context span. A
finding whose anchors do and whose location lies in a head-side hunk is inline,
with its suggested edit; other valid findings stay in the Check summary; a
finding with an anchor the retained source does not hold is listed there with
its reason, never moved. Without a retained extraction the report still
renders in the summary and its anchors are refused as unavailable. There are no Check annotations, approvals,
change requests, resolutions or source changes. GitHub REST has no idempotency
key, so each write looks up the Check by name, head and `external_id` and the
review by its marker before creating, also after an unanswered write; a rare
duplicate after a lost answer is accepted. Writes honor `Retry-After` and the
rate-limit reset in full and retry
a bounded number of times, and each is preceded by a check of current
repository access and pull request generation: a superseded or access-removed
execution is `skipped` and never written again. One outcome per accepted state
revision, and one more once the execution is cancelled, is retained in Bifrost
(see
[Storage format and Variant](./bifrost-design.md#storage-format-and-variant)); execution inspection over HTTP and
MCP serves it as `github_delivery`, `pending` until recorded, separate from the
verdict and under the execution's read authorization. Public cancellation
starts the cancelled delivery at once; a principal revocation's is delivered by
the next restart recovery.

Other external pushes are deliberately not an activation.

### Operator
A failure reaction. Performs exactly one action — a typed notification or a
generic HTTP call. Operator is a pure side-effect
template with no `pre_invoke` / `post_invoke` hooks and no subscription of its
own: it runs only as an `on_failure` or `on_verdict_change` entry of a
verification binding. A
referenced Operator Card and an inline `on_failure` mapping use the same
flattened `OperatorSpec` shape.
```yaml
spec:
  description?: string
  kind: notify | http             # flattened OperatorAction discriminator
  # ...variant fields below
  budget?: { max_wall_seconds?: u32, max_tool_calls?: u32 }
```

`OperatorAction` is a closed tagged union (snake_case `kind` discriminator):

| Variant    | Variant-specific carries                                                              | Server does                                                                   |
|------------|---------------------------------------------------------------------------------------|-------------------------------------------------------------------------------|
| `Notify`   | `channel: NotifyChannel` (closed tagged union — typed vendor shape)                  | Sends the notification through the vendor-specific adapter the server owns.   |
| `Http`     | `method`, `url`, `headers?`, `body?`, `auth?`, `timeout_seconds?`, `expect_status?` | Builds and sends the HTTP request.                                            |

**Dispatch.** Only a completed, binding-created Verifier run with a `failed`
verdict creates Operator work: one durable dispatch per configured
`on_failure` Operator. Passed, inconclusive, cancelled, timed-out, errored,
and direct analysis-only runs create none. A `group_end` binding instead
dispatches each `on_verdict_change` Operator once when a completed group
execution's verdict differs from the group's previous one, carrying the group and
the result it changed from. Each dispatch has its own status,
bounded retry, and terminal error; one failure never blocks siblings or
rewrites the result. There is no `Alert` resource, table, or alert router — a
Notify Operator *is* the alert.

`NotifyChannel` (v1 set; closed tagged union; additional channels are
protocol-versioned additions):

| Channel     | Carries                                                                            |
|-------------|------------------------------------------------------------------------------------|
| `Slack`     | `connection`, `channel_id`, `text` — `chat.postMessage` with the bot token; success is JSON `ok` |
| `PagerDuty` | `connection`, `route`, `severity`, `summary`, `dedup_key?` — one Events API v2 `trigger` event sent with the tenant connection's PagerDuty Global Integration key. The authored `route` travels as `payload.custom_details.wyrd_route` for the tenant to match in PagerDuty Service Routes; `payload.source` is the subject Card ref. The `dedup_key` is the rendered authored value or, by default, the dispatch ID, and stays the same across retries of one dispatch. PagerDuty owns service routing and escalation; Wyrd maps no escalation, provisions no per-team key, and does not treat Events API acceptance as proof that an incident or page was created |

`HttpMethod`: closed enum — `Get | Post | Put | Patch | Delete`.

`HttpAuth` (closed tagged union; absent means no credential):
- `Bearer { connection }`
- `Basic { connection }`
- `Header { name, connection }` (covers `X-API-Key`)

**Operator connections.** Cards never carry secret material; they name a
tenant connection by provider and name. Tenant administrators manage
connections through `/v1/operator-connections` (`operators:read` /
`operators:write`) and every SDK, CLI, and MCP projection. Wyrd stores each
secret itself in Postgres as one common `WyrdKms` envelope in
`secret_ciphertext`: a fresh data key per secret version, authenticated with
tenant, connection, provider, name, and secret version, wrapped by the
deployment's configured stored-secret backend (file, development memory, GCP
KMS, AWS KMS, or Vault Transit). The Operator owner keeps connection
authorization, persistence, reversible disable, and delivery checks; it owns no
key source, cipher, or provider client of its own. When the wrapping backend
cannot serve, connection create/update refuses; other surfaces keep working
and delivery retries with `credential_store_unavailable`. Delivery never
moves an envelope between wrapping keys; the platform stored-secret
maintenance pass does, fenced on the observed envelope. Responses, errors,
logs, and audit carry only redacted metadata, never key locations. Declaration
and every delivery attempt require an active connection whose provider — and,
for HTTP, auth scheme, header name, and origin of every effective URL —
match; a mismatch fails closed with one indistinguishable error. Rotation
takes effect on the next attempt with no Card revision.

**Delivery.** A generic Operator worker takes a global (16) and per-tenant (4)
permit, claims a due dispatch, re-checks authority, decrypts the latest
credential for that attempt only, and screens and pins every destination
address before a credential is attached; HTTP follows only same-origin
redirects and sends `Idempotency-Key: <dispatch_id>`. Each attempt is bounded
to 30 seconds; a dispatch gets three attempts with 30-second then two-minute
backoff (or a longer provider `Retry-After`) inside a five-minute deadline.
Connection failures, timeouts, credential-store outages, 408, 429, and 5xx
retry; missing or unauthorized credentials, invalid destinations or
templates, and other 4xx fail terminally. Delivery is at least once.

`HttpBody`: structured JSON (`JsonValue`). Any string leaf may contain
`{{...}}` placeholders the server interpolates at fire time. Same templating
applies to `Http.url` and to text fields in `NotifyChannel` variants.

Templating context is one bounded, immutable failure context derived from
the failed Verification Result: dispatch, execution, result, and binding IDs; the
exact Verifier and subject Card identities; the `failed` verdict; completion
time; a bounded result summary; and one count block for the failed execution's
Verifier's drift checks when it has any. It never
carries raw input context, media, feature rows, feature names, step output,
or secret material, and declaration rejects unknown template fields.
Exact field schema lives in OpenAPI.

| Applies to | Template fields |
|---|---|
| any | `dispatch_id`, `execution_id`, `result_id`, `binding_id`, `verifier_ref`, `verifier_card_uid`, `subject_ref`, `subject_uid`, `verdict`, `completed_at`, `summary` |
| Verifiers with a drift check | `drift.drifted_features`, `drift.total_features` |

The old verification `run_id` template field has no alias; `run_id` remains
reserved for the optional application Run and is not a template field.
Fields outside this table are rejected. Freeze the bounded generic result
summary and completion time with the existing failure context before delivery;
all retries retain that context. Adapt existing dispatch foreign keys, claim
joins, and deduplication to execution identity alongside this projection.

Counts render as base-10 digits and come from the same result as `summary`.
Multiple drift checks must not silently introduce an aggregate count meaning;
an ambiguous count projection requires an explicit semantic decision.
A binding refuses an attached Operator (inline or referenced) that uses
`drift.*` fields for a Verifier without a drift check, naming the binding
field path.

```yaml
# on_failure of a Verifier with a drift check
kind: notify
channel: { kind: slack, connection: ops-slack, channel_id: C0123456789,
           text: "{{drift.drifted_features}}/{{drift.total_features}} features drifted on {{subject_ref}} ({{verifier_ref}})" }
# on_failure of any Verifier
kind: notify
channel: { kind: slack, connection: ops-slack, channel_id: C0123456789,
           text: "{{verifier_ref}} failed on {{subject_ref}}: {{summary}}" }
```

### Repository
A connected source repository and its complete review policy. Identity is the
provider's stable repository ID on the deployment's configured host, verified
against the tenant's GitHub connection; the owner/name is a hint, never
authority.
```yaml
spec:
  provider?: github                       # closed; github when omitted
  host?: string                           # configured web host; set by the server, any other value refused
  repository_id?: string                  # positive decimal provider ID; resolved from the hint when omitted
  verified_by: [VerificationBinding]      # complete desired policy; runs_on, when present, is pull_request
```

`wyrd declare wyrd.toml` infers the Repository from the checkout's origin
remote (or `--repository <url>`) and the `[repository]` table (see Workspace
config). The server resolves the hint through the connection before
registration, so a registered Repository always carries `host` and
`repository_id`. A repository the connection does not currently cover is
refused with `WYRD_GITHUB_403_REPOSITORY_INACCESSIBLE`. The first
registration takes its Card name from the provider repository name; later
declarations keep that family through a provider rename, and declaring the
same `repository_id` under a second name is refused with
`WYRD_REGISTRY_409_REPOSITORY_IDENTITY_CONFLICT`.

Repository Card grants address tenant + kind + Card family name, or one exact
version UID. Family read includes current/future versions and retained reviews,
review sets, member executions and evidence, including for custom roles; it does
not require separate referenced-Verifier read or GitHub connection permission.
Starting fresh work, policy authoring and approvals require their own action
grants; approvals also require parent visibility. Opening a referenced Card's
definition requires independent read. Sensitive-content controls still apply.

The connected provider repository determines what Wyrd can fetch, not who can
read retained Wyrd data. Connection configuration pages, installation inventory
and UI/HTTP operations require admin or explicit GitHub-configuration permission
in Rust. That permission confers neither OIDC administration nor data read;
Repository grants confer no connection administration. Retained reads require no
GitHub request and survive disconnect; new PR work retains provider availability,
selected declaration authority and webhook checks.

`status.repository` projects the server-managed `full_name`, whether this
version is `selected`, the family's `selected_version`, and the
`selected_bindings` count that version declares. Adding repository
access never creates a Repository Card or bindings, and `verified_by: []`
selects no automatic reviews without disconnecting access.

---

## Registry lifecycle

How authored specs become durable cards. This section pins the wire
shape of composite declaration, the card blob state machine, and the
idempotency contract. Implementation lives in `wyrd_client::cards`; active change
specifications and task packets follow the repository specification-first
workflow and do not override this contract.

### Composite declaration

`POST /v1/cards` is a **composite** endpoint. One request may declare
one card or many, and the server derives the root from the DAG of
submissions.

```rust
struct DeclareCardRequest {
    submissions: Vec<CardSubmission>,
}

struct CardSubmission {
    api_version: ApiVersion,
    kind: CardKind,
    metadata: Metadata,
    spec: Value,                                       // kind-specific spec body
    artifacts: Vec<ArtifactManifestEntry>,             // heavy uploads; default empty
}

struct DeclareCardResponse {
    root: CardRef,                                     // server-derived, single no-in-degree node
    outcomes: Vec<CardDeclarationOutcome>,           // one per submission
    upload_plans: Vec<CardUploadPlan>,                // one per heavy submission (see §Heavy artifacts)
}
```

**Server-derived root.** Clients never nominate a root. The server
builds the DAG from typed `CardRef` edges (including `verified_by`),
topo-sorts, and picks the single node with no incoming edges. Multi-root
DAGs are an SDK bug and surface as `WYRD_INTERNAL_500` — not a stable
public error. Cycles surface as
`WYRD_REGISTRY_400_DEPENDENCY_CYCLE`.

**Wrapper structs are forbidden.** No `{card, dependencies[]}`, no
`{primary, dependencies}`, no `PlanCardRequest`. Submissions are a flat
`Vec<CardSubmission>`; edges live inside each `spec`.

**Composite transaction.** Per-node inserts run in one Postgres
transaction. Post-commit side effects (card blob write, presigned URL
mint) are best-effort with reconcile — see below.

### Repository selection

A Repository family has at most one selected version. Selection is not Card
`Active` state: an Active version may be unselected. A successful Repository
declaration selects its exact root version only after the whole graph and
every required artifact is ready, in the same commit that completes the
declaration; the receipt follows that commit. The declaration attempt records
its target and the selection it expected to replace, so a replay of the same
target reuses it, a race between distinct targets conflicts, and a delayed
completion never undoes a newer selection. A failed declaration, including an
exact pin whose content changed (`WYRD_REGISTRY_409_SPEC_DRIFT`) or an
unresolved registered reference (`WYRD_REGISTRY_422_UNRESOLVED_DEPENDENCY`),
keeps the previous selection. Declaring an old exact version again is a new
declaration and rolls the selection back to it. Unchanged content reuses the
existing version and keeps it selected.

### Card blob state

Every card carries two columns on `wyrd.cards`:

- `card_blob_uri: TEXT` — presence of a URI signals the fully-hydrated
  card envelope has been written to durable object storage.
- `blob_failed_at: TIMESTAMPTZ` — presence of a timestamp signals the
  most recent write attempt failed; this row is the reconcile key.

There is **no** `blob_status` enum column and no third state. Success
and failure are exclusive: reconcile writes `card_blob_uri` and clears
`blob_failed_at`; a failed write sets `blob_failed_at` and leaves
`card_blob_uri` NULL. A card reaches `Active` only when its blob is
written AND, for heavy cards, every declared artifact upload is
verified.

Reconcile sweep: pending rows past 24h since `blob_failed_at` are
retried up to 3 times with exponential backoff, then dead-lettered.
The dead letter is reconciliation lineage on the Card row, not a canonical
audit event: reconciliation evaluates no principal permission.

### Card listing

`ListCardsRequest.order` selects a listing's page order. `registration_asc`,
the default, pages the tenant's readable versions oldest registration first.
`version_desc` pages one family, named by `kind` and `name`
(`WYRD_SPEC_400_VALIDATION` otherwise), highest SemVer precedence first,
prerelease identifiers compared by SemVer rules and equal-precedence versions
by UID, from a stored precedence key, so a family's page reads its index
range whatever the family's size. Filters and readable scopes apply before
`LIMIT`; a page reads one row past `limit` for its cursor, and a cursor
continues only the order that issued it
(`WYRD_REGISTRY_400_INVALID_CARD_SPEC` otherwise).

### Card inventory

`GET /v1/cards/inventory` returns `CardInventoryResponse`: one count per
kind holding a readable version, and the newest registrations, newest
first. Counts come in a fixed display order: Verifier, Service, Agent,
Prompt, Model, Data, then any other kind by kind name; clients render that
order rather than re-sorting. It covers exactly the versions a Card listing returns to the same
caller under its `cards:read` grants: deleted versions are absent and
prereleases are present. Both are read in one PostgreSQL transaction in
the caller's tenant and are authorized and audited as
`card.read.inventory`; a caller without Card read is refused with
`WYRD_PERMISSION_403_DENIED_RBAC`, never given zero counts.

### Card lookup

`POST /v1/cards/lookup` takes `CardLookupRequest`: exact `refs` (kind,
name, version) and `uids`, at most 1000 together, with optional
`include_spec` and `include_inbound`. It returns `CardLookupResponse`:
each live Card the caller may read once, as a summary ordered by kind,
name and version, with its stored spec and its UID-bearing inbound refs
when asked. Inbound refs are the first 50 live Cards the caller may read
that point at the Card, by kind, name, version and UID; `more_inbound`
says more exist. A missing, deleted or unreadable Card is omitted rather
than refused, so a reader cannot tell them apart, and an unreadable Card
never appears among inbound refs. More than 1000 entries is
`WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE`. One SQL statement reads the
batch through the Card identity indexes in the caller's tenant; it is
authorized and audited as `card.read.lookup`. The MCP tool
`cards.lookup` is the same read.

### Related Cards

`POST /v1/cards/related` takes `RelatedCardsRequest`: one exact
`card_ref`, a `direction` (`inbound`, the Cards referencing it, or
`outbound`, the Cards it references), optional `kinds`, `include_spec`,
`include_inbound` and an opaque `cursor`. It returns
`RelatedCardsResponse`: one page of at most 50 live related Cards the
caller may read, each once, as lookup items ordered by kind, name, version
and UID, with `next_cursor` for the rest. An absent or unreadable
`card_ref` relates to nothing, so the page is empty. One SQL statement
builds the page in the caller's tenant as one keyset range of the edge
table: each edge stores both ends' kind, name, version and UID, so the
`kinds` filter and the cursor bound the range and a page reads its own rows,
with no sort over the Card's other edges. It is authorized and
audited as `card.read.related`. The MCP tool `cards.related` is the same
read.

A Card read (HTTP by-ref and by-UID, MCP `cards.get`, every SDK and CLI
get) never embeds the Cards that reference it: those are this paged
collection, `direction: inbound`. A read issues the same statements
whatever the number of referencing Cards.

### Repository listing

`GET /v1/cards/repositories` takes `ListRepositoriesRequest` query
parameters (`query`, `show`, `repository_id`, `reachable`, `limit` up to
200, default 50, and an opaque `cursor`). It returns
`ListRepositoriesResponse`: one row per Repository Card family, with its
version count, selected version, the version a row opens, the selected
version's binding count and readiness, joined to the tenant's GitHub
connection by provider repository id. Reachable repositories with no
Card follow, only when the caller may read the GitHub connection
(`undeclared_included`). Families sort by name, then undeclared rows by
`owner/name`; `total` counts every row before filters. One SQL statement
builds the page in the caller's tenant, authorized and audited as
`card.read.repositories`. The MCP tool `cards.repositories` is the same
read.

### Heavy artifacts

A submission whose `artifacts` manifest is non-empty MUST be the sole
submission in the request — enforced by
`WYRD_REGISTRY_400_HEAVY_ARTIFACT_NOT_SOLE_SUBMISSION`. Multiplexing
`/upload/init` across N heavy submissions in one composite request
complicates recovery for negligible authoring benefit, so v1 refuses
it. Presigned upload URLs are tenant-scoped, `PUT`-only,
single-artifact, and expire after 3600s.

PostgreSQL owns Card registry/declaration and upload coordination. Completed
object metadata is authoritative in `bifrost.storage.objects` (see the Bifrost
authority), including completion and deletion facts. A standalone completed File
bound to no Card is deleted through `DELETE /v1/storage/files/{upload_id}` under
an explicit `storage:delete` grant; a Card's files are deleted only with the
Card. Card file listing, hydration, previews and downloads, including workspace
Artifact files and baseline file reads, use that shared inventory after existing
Card/resource authorization. Registry identity/definition reads remain in
PostgreSQL; manifest/upload-state rows never substitute for stored-object facts.
Actual bytes use the existing authorized object-storage readers. Upload
coordination is internal server state and is not queried or displayed by the
Experiment UI. Activation re-verifies each declared upload and records it before
the Card turns `Active`. Each Card listing summary carries a Service Card's
`spec.description` as `description`, projected from the same row; every other
kind carries none.

### Idempotency

Idempotency is a client responsibility. The `Idempotency-Key` header is
required on `POST /v1/cards`. Missing header →
`WYRD_REGISTRY_400_IDEMPOTENCY_KEY_REQUIRED`.

Key derivation (client-side):

1. Canonicalize submissions by `(kind, name, version)`.
2. For each submission, compute `spec_hash` = BLAKE3 hex over JCS
   canonical bytes of the spec plus `artifact_manifest_hash` (BLAKE3
   over the manifest, empty if no artifacts).
3. `request_hash` = BLAKE3 hex over the concatenation of per-submission
   `(spec_hash || artifact_manifest_hash)` pairs in canonical order.
4. `Idempotency-Key` = BLAKE3 hex over `tenant_id || principal || request_hash`.

Server-side behavior:

- Same key, same `request_hash` → `IdempotentNoop` replay, returns the
  original outcomes with a re-minted plan, under the same upload, for every
  declared upload not yet completed. A declaration that failed after its
  commit, in upload initialization or inline completion, leaves its Cards
  Pending; this replay or the reconcile sweep finishes them.
- Same key, different `request_hash` →
  `WYRD_REGISTRY_409_IDEMPOTENCY_CONFLICT`.
- Key not seen → normal processing; key + hash stored on completion.

Idempotency state lives in `wyrd.card_declaration_operations` with a
24h TTL. Expired records outside the retry window surface as
`WYRD_REGISTRY_410_OPERATION_EXPIRED`.

### Error catalog

The public error catalog covering declaration is fixed and versioned.
Codes and semantics live in `crates/wyrd-spec/src/error.rs` behind the
`WyrdError` derive. Codes referenced above:
`WYRD_REGISTRY_400_DEPENDENCY_CYCLE`,
`WYRD_REGISTRY_400_HEAVY_ARTIFACT_NOT_SOLE_SUBMISSION`,
`WYRD_REGISTRY_400_IDEMPOTENCY_KEY_REQUIRED`,
`WYRD_REGISTRY_400_UNRESOLVED_PATH_REF`,
`WYRD_REGISTRY_400_UNRESOLVED_INLINE_REFERENCE`,
`WYRD_REGISTRY_409_IDEMPOTENCY_CONFLICT`,
`WYRD_REGISTRY_410_OPERATION_EXPIRED`,
`WYRD_REGISTRY_507_ARTIFACT_VERIFY_FAILED`,
`WYRD_SPEC_400_DUPLICATE_VERIFICATION_BINDING`,
`WYRD_SPEC_400_INVALID_VERIFIER_REF_KIND`,
`WYRD_SPEC_400_INVALID_BINDING_REF_KIND`,
`WYRD_SPEC_400_UNSUPPORTED_OPERATOR_ACTION`,
`WYRD_SPEC_400_TRIGGER_ACTIVATION_MISMATCH`,
`WYRD_INTERNAL_500`. The catalog is the source of truth for problem-json
serialization across HTTP, Python, TypeScript, MCP, and CLI surfaces.

---

## Spec-file authoring

Two complementary mechanisms — `wyrd declare file.yaml` reads + declares in
one move, and reference slots accept `Ref` or `InlineableRef<T>`. A path string is
loader-only authoring syntax projected to a Ref/Sibling before send; inline
is available only at `InlineableRef<T>` slots.

### In-memory authoring

`wyrd-client::authoring` builds the same Cards in code, in the Card YAML's own
vocabulary. Rust exposes it as `wyrd_ai::verify`, Python as `wyrd.verify`,
and TypeScript as the `verify` namespace of `wyrd-ai`; there is no separate
authoring module. Each named Card type takes its name and an optional
version: `new(name, None)` in Rust, `Kind(name)` in Python, and
`new Kind(name, { version })` in TypeScript, where `version` may be left out.
An omitted version is never invented by the client: the server selects it at
registration, exactly as for a YAML file that omits `metadata.version`. Each
sub-value (`Component`, `Binding`, `InputSlot`, `Step`, `Requirement`,
`Table`, `Action`, `Check`) takes the fields that identify it. Constructor arguments
are fixed: no later method edits them, so a different name, version, alias,
reference, id, action, check, or check operand means constructing another
value. Every `Action` constructor returns an `Action` and every `Check`
constructor, `each` and `agent` included, a `Check`. Every other method is
named for the YAML field it edits and takes that field's YAML value, with an
explicit distinction for incremental input operations: `Verifier.add_input`
declares evidence, while `Action.bind_input` and `Check.bind_input` bind existing
values to executable arguments (`addInput`/`bindInput` in TypeScript). Their
canonical `inputs` maps and whole-map setters retain their names. Rust accepts
bare JSON Schemas and Python accepts schema dictionaries or supported model
classes without a mandatory JSON-slot wrapper; a Python Verifier's `inputs`
may also be one Pydantic model class whose fields are its named slots.
A field typed with the SDK's trace marker (`wyrd.verify.Trace` in Python,
`verify.Trace(z.string())` in TypeScript, `wyrd_ai::verify::Trace` in Rust) declares a `trace`
slot, whether it is a model field or a mapping value, and carries the trace ID
string; every other field declares a `json` slot. The marker compiles to the
canonical `trace` slot, so the stored Card is unchanged. A Python Service
`Table`'s `schema` may be a model class whose field
order is the column order. Pydantic is the optional `wyrd-ai[pydantic]` extra.
Explicit canonical slot forms and distinct non-JSON slot constructors remain
available. Execution references stay strings such as `inputs.report.text`.
Fields accept their canonical typed values as well as canonical JSON: the
original Prompt (`openai_chat` in Rust, `Prompt.openai_chat` in Python,
`Prompt.openaiChat` in TypeScript) at an Agent's `prompt`, and in Python
`ComparisonOperator`, `ExecutionRoute`, and `AgentRunConfig`; the Prompt's
`ResponseFormat.verdict(data=...)` extends the canonical Verdict with typed
`data`. Authoring converts these to the canonical form and adds no independent
validation rules. A setter consumes the value and replaces its whole field, together
with everything that field referenced; an `add_*` method appends one entry in
place. A Service binds each Component's own Verifiers through
`Component::verified_by`; Model verification belongs on its Component.

Except for typed decision values, construction and editing do no domain
validation, file reads, or network IO, so incomplete values and forward references
are allowed. Typed decision-question and verdict-transform values validate their
fields and self-contained constraints at construction through their shared owners. The assembled graph's `validate()`
checks locally resolvable question selection, transform compatibility, Choice
coverage and duplicate selections; unresolved registered references are validated
authoritatively at registration. Cross-object checks do not run after each edit.
An attempted duplicate add is kept, not dropped, and refused when validated. A Card value
at a reference position contributes a sibling definition, captured by value,
whose sibling reference carries the Card's version only when it has one; an
exact `CardRef` stays an external reference. A local Artifact is referenced
as a sibling, published first, and then bound to its registered reference.
`CodeSource::file` records a path that each snapshot reads.

`validate()` and `CardDefinition::declaration` snapshot the graph, read its
code files, and decode each Card through the loader's own envelope decoding
(`wyrd_loader::parse_card_value`) and file-tree validation and ordering
(`wyrd_loader::declaration_input_from_cards`). Invalid code and its YAML
equivalent therefore refuse with the same `WYRD_LOADER_400_INVALID_ENVELOPE`
diagnostics and field paths, labelled `Kind/name@version` in place of a file.
Every call validates afresh; nothing caches a result. The declaration emits
one submission per distinct identity; definitions are compared as decoded, so
an omitted default and its explicit value are one submission, and two that
decode differently, or a local Artifact and a Card of its identity without
that source, refuse with `WYRD_SPEC_400_DUPLICATE_SUBMISSION`. Two explicit
versions of one kind and name are distinct submissions; a versionless sibling
that names several submissions is refused with a
`WYRD_REGISTRY_422_UNRESOLVED_DEPENDENCY` diagnostic. A local Artifact's own
references are captured and validated as any Card's. No local path reaches a
submission.

`Cards::declare` accepts a native `DeclarationInput`, a path, or an authored
Card; `WyrdState::declare(_with)` accept a path or an authored Card and pull
and hydrate the declared root. An authored Card is validated before anything
is published, then each local Artifact is published as its own sole
submission through `Cards::upload_artifact`, dependencies first, and the
graph is submitted through the same declaration saga as every other input. A
local Artifact declared as the root is its own publication, and its receipt
is the declaration's. There is no
rollback: a graph refused after publication, or a dropped future, leaves each
published Artifact registered for reuse by reference. Code-authored and
file-authored forms of one graph register identical content and identities,
with or without versions: the server binds each link to its target's
registered reference before hashing the parent, so a changed child gives its
versionless parents new versions through the existing version selection.

### Pre-declaration matrix (Rule 14)

| Kind | Must pre-declare? | Why |
|------|---------------------|-----|
| `Model`        | **Yes** | Carries weight artifacts; lineage anchor. |
| `Data`         | **Yes** | Carries dataset bytes; lineage anchor. |
| `Experiment`   | **Yes** | Carries run history. |
| `Artifact`     | **Yes** (typically derived from heavy cards) | Pointer to durable bytes. |
| `Prompt`       | Optional | Light. Inlineable as `InlineableRef<Prompt>` inside `Agent.prompt`; declaration materializes it as `<agent-name>-prompt`. |
| `Agent`        | Optional | Light. Spec-only; `wyrd declare` declares it. Verifier `agent` actions and checks take `InlineableRef<AgentSpec>`. |
| `Verifier`, `Trigger`, `Operator`, `Mcp`, `Audit`, `Service`, `Repository` | Optional | Light. Spec-only; `wyrd declare` declares each card as it's read. |

A single YAML file may contain many `---`-separated card documents — `wyrd
declare verification-suite.yaml` declares all of them in dependency order. The Agent
under test, its judge Agent, and the Verifier that judges it can all
ship in one file.

### Reference forms

`Ref` and `InlineableRef<T>` are untagged values. A CardRef mapping is an
external reference, a string is a loader-local path, and an inlineable slot may
contain its native child body directly. There is no additional keyed
`ref`/`path`/`inline` discriminator wrapper around a slot value.

```yaml
# Registered Prompt reference at Agent.prompt.
prompt: { kind: Prompt, name: triage, version: "1.0.0" }

# Local full Card envelope, resolved relative to the containing file.
prompt: ./prompts/triage.yaml

# Inline portable Prompt: registers as the Agent's `<agent-name>-prompt` Card.
prompt:
  provider: openai
  model: example-model
  messages: [{role: user, content: "Hello"}]
```

The owning spec may itself name a field `ref`; this does not introduce a
reference discriminator. Service components retain that field for every form:

```yaml
components:
  - alias: agent
    ref: { kind: Agent, name: support-triage, version: "1.0.0" }
  - alias: model
    ref: { kind: Model, name: churn-classifier, version: "1.0.0" }
  - alias: prompt
    ref: ./prompts/triage-system.yaml
```

`CardRef` carries `kind`, `name`, one `version`, and optional `uid`; never
labels, annotations, a version requirement, or `space`. Its canonical text is
`Kind/name@version[#uid]`. Card identity is tenant, kind, name, and version;
the tenant comes from the authenticated caller, never from the reference. A
`space` field or a `space/Kind/name@version` text is refused as a validation
error, not mapped. Local loading never declares. Declare
declares path-loaded Cards in the same composite request, projects paths to
Sibling references, and preserves external refs even at matching identities.
Inline bodies remain embedded, except a declared Agent's inline Prompt,
which declaration materializes as its own Prompt Card and replaces with that
Card's exact reference (doctrine 17). Only resolved Ref/Sibling and inline
bodies cross declaration; durable persistence contains no Path or Sibling.

### Reference-slot inventory

The same two reference types apply at **every** reference slot, light or
heavy. There is one canonical slot inventory, and the loader, diagnostics, and
relationship tests all project from it:

- `Service.components[].ref` (light and heavy targets)
- `Service.components[].verified_by`, `Agent.verified_by`,
  `Service.verified_by`, `Repository.verified_by` — each binding's `verifier`, `runs_on`, and
  `on_failure[]`
- `Agent.prompt`
- `RequirementSet.members`; Verifier and step `requirements[].requirement`;
  `requirement_bindings.requirement_sets[]`, `requirements[]`, and `checks[].requirement`
- Verifier refs: `agent` action and check `agent`, `code` Artifact `source`,
  and drift check `signal.baseline_ref`
- Heavy anchors: `Model`/`Data`/`Experiment` `*_refs`, `Artifact` refs

 A new reference-bearing field is added to this inventory in one place; it then
 participates in path rewrite and relationship derivation without a second
 edit. This is the single-source rule for reference slots.

### Path resolution rules (loader contract)

A path string is **client-side authoring sugar**, not a durable wire variant.
It targets a full Card envelope on disk; the loader reads it without declaring.
Apply submits it as an independent Card and rewrites the referring slot to an explicit
declaration reference. When the target is part of the same composite
submission, the declaration reference is `Sibling { sibling: SiblingRef }`,
carrying the target's version only when its file names one;
an authored external `ref: CardRef` remains `Ref(CardRef)`. This preserves
binding intent instead of inferring it from identity. The server validates
both forms and rewrites them to UID-bearing `Ref(CardRef)` before hashing,
relationship derivation, or durable persistence. The server, registry, and
`vala` never see a `path:` value or a durable `Sibling` value.

- Resolved **relative to the file containing the `path:` reference** — not
  CWD, not apply-root.
- Absolute paths are allowed but discouraged (breaks portability across
  machines and CI).
- The referenced file is a **full card envelope** — `kind` + `metadata`
  (`name`, optional `version`) + `spec`, plus `apiVersion`, which authored
  files may omit and which then defaults to `wyrd/v1`; the declaration wire
  always carries it explicitly. Declaration derives the
  child's identity from that `metadata`; an omitted version is selected by the
  server at registration, and the parent slot becomes a `ref:` to the
  registered child. This is what makes a `path:` target reusable and lineage-anchoring,
  unlike `inline:`.
- Path imports **are declared as independent cards**, in dependency order,
  ahead of the parent that references them. A heavy-card envelope reached by
  `path:` still follows the normal pre-declaration + blob-upload flow before
  the parent declares.
- Transitive: a `path:`-loaded envelope may itself contain `ref`/`path`/`inline`
  slots. The loader resolves transitively with a hard depth
  limit (≤8) to catch cycles.
- `ref`, `path`, and `inline` are mutually exclusive on any single slot. Any
  combination is a validation error.

This keeps the wire contract typed (`ref | inline`, with an explicit
declaration-only sibling projection where a composite write needs it), keeps
`path` resolution client-side, prevents filesystem-on-server, and gives authors
the file-splitting ergonomic they expect from JSON-Schema `$ref` / OpenAPI
external-file imports. Durable and read contracts remain the simpler direct
`ref` / `inline` forms.

---

## Workspace config (`wyrd.toml`)

Wyrd's wire contract identifies every card by `kind`, `name`, and one version
field, with an optional `uid`. Authors writing many cards in one bundle
still benefit from consistent metadata defaults. This section formalizes the
loader-side ergonomic without changing the wire identity shape.

### File and discovery

- Filename: `wyrd.toml`, at the apply-root of the bundle.
- Discovery: the CLI and SDK ancestor-walk from the working
  directory and use the first `wyrd.toml` found, **capped at the
  nearest `.git` ancestor or `$HOME`, whichever comes first**. The
  walk does not cross those boundaries even when no `wyrd.toml` is
  present. The cap mirrors the affordances Cargo (`.git`) and npm
  (package root) already give engineers and prevents a stray
  `wyrd.toml` outside the user's workspace from being silently
  loaded in CI runners, containers, or shared user homes.
- Explicit override: the CLI and SDK configuration contract exposes
  `wyrd --config <path>` and `WYRD_CONFIG`; both pass an exact file path to
  `WyrdConfig::load(Some(&path))`.
  Explicit relative paths are preserved as-given; the
  ancestor walk does not run.
- Absent file: not an error. The CLI/SDK operates with system
  defaults only.

### Schema

```toml
[defaults.labels]
team   = "churn-ml"
domain = "customer"

[defaults.annotations]
"acme.com/owner" = "data-platform"

# Per-kind override; PascalCase keys match CardKind serialization.
[kind.Model.annotations]
"acme.com/owner" = "ml-platform"
```

A checkout's `wyrd.toml` may also carry one `[repository]` table. Its
presence makes `wyrd declare wyrd.toml` declare an inferred Repository root
whose graph is only the listed Verifiers and their transitive references:

```toml
[repository.verified_by]
verifier = ["./review/code-review.yaml",
            { kind = "Verifier", name = "shared-check", version = "1.0.0" }]
runs_on  = { kind = "pull_request" }

# Overrides only; each is optional.
[repository.metadata]
name    = "web"          # Card name; inferred from the repository name
version = "0.1.0"        # exact pin or scope; the server assigns one when absent

[repository.spec]
repository_id = "42"     # provider ID; still verified by the connection
```

- `verifier` entries are local Verifier paths (relative to `wyrd.toml`) or
  exact registered references; each expands into one ordinary
  `VerificationBinding` sharing `runs_on`. The list is complete desired
  state, and `verifier = []` binds none.
- `[repository.metadata]` accepts `name`, `version`, `bump`, `labels`, and
  `annotations`; labels and annotations merge with `[defaults]` and
  `[kind.Repository]` like any Card's.
- `[repository.spec]` accepts `host` and `repository_id`. The origin remote
  of the enclosing `.git/config`, or `--repository <url>` outside a checkout,
  is a hint the server verifies; the loader never contacts the provider.
- `wyrd declare --check wyrd.toml` validates locally and reports
  `repository_identity`, `registered_references`, `authorization`, and
  `version_assignment` as deferred server checks.

- Defaultable fields: `labels`, `annotations`. `space` is not a field and
  is refused as an unknown key.
- **`name` is never defaultable.** Every card's identity must be
  authored. A `name` key under `[defaults]` or any `[kind.<X>]`
  deserializes to a typed error.
- **`version` is intentionally not defaultable in v1.** The register
  path treats a `None`, `Scope`, or `Pin` version as three distinct
  authored intents (auto-bump from latest, prefix-line bump, exact
  pin). Filling `metadata.version` from the loader would silently
  change which branch the server takes — a wire-shape violation
  even though the field itself remains in the payload. Therefore `version` is
  never read from `[defaults]`.
- **Per-kind table keys are PascalCase** matching
  `CardKind::wire_name()` — the same identifier appears identically
  in YAML (`kind: Model`), TOML (`[kind.Model]`), and Rust source.
  `[kind.External]` is reserved as a forward-compat catch-all on
  the wire and is **not** a valid override-table key here; using
  it raises `WYRD_CFG_400_SCHEMA_MISMATCH`.
- **Unknown tables and unknown keys are errors**
  (`#[serde(deny_unknown_fields)]`). A typo like `[default]`
  (missing `s`) surfaces at parse time, not as silent drop. The
  `deny_unknown_fields` posture means adding a top-level table requires a
  coordinated protocol/client release.

### Precedence (most specific wins)

1. Value explicit in the card YAML.
2. `[kind.<Kind>]` table value.
3. `[defaults]` table value.
4. System fallback: empty `labels` / `annotations`.

### Merge rules

- **Maps** (`labels`, `annotations`): per-key merge. For each key
  present in the config, insert into the card's map only if absent.
  Per-card values always win for their own keys; other config keys
  still apply.
- **`version`, `name`, `uid`, `bump`, `spec_hash`, `artifact_hash`
  are never touched** by the loader. The first three are author
  identity or intent; the last three
  are server-derived.

The wire payload still arrives at the server fully populated; the server never
reads `wyrd.toml`.

### No lockfile by design

Wyrd has no version-range resolution. Every `CardRef` is authored
exact (strict `MAJOR.MINOR.PATCH`, no `latest`, no comparators), so
there is nothing to "pin" that isn't already pinned at the source.
Adding a `wyrd.lock` would teach users a mental model that contradicts
the wire contract — they would expect `version: latest` to be
resolvable, and the honest answer is "no."

`wyrd.toml` has no `[dependencies]` table. Cross-tenant card import and
foreign-card content pinning are not supported workflows.

---

## Reference-direction quick reference

| Card    | Refs that authored on it             | Refs that point at it          |
|---------|--------------------------------------|--------------------------------|
| Data    | `card_refs`, `splits`                 | Verifier drift check `signal.baseline_ref`, `Experiment.target_refs` |
| Model   | `card_refs`                           | `Service.components.ref`, `Experiment.target_refs` |
| Agent   | `prompt`, `tool_names`, `tool_sources`, `verified_by` | `Service.components.ref`, Agent prompts (sub-agent calls), Verifier `agent` actions and checks |
| Mcp     | `url`, `transport`, `scopes` | `Service.components.ref` |
| Verifier| `agent` actions and checks, `code` Artifact sources, drift `signal.baseline_ref` | `*.verified_by[].verifier` |
| Audit   | `subject_refs`, `query` (roots), `lineage` (nodes), `investigator` (Agent variant) | — |
| Service | `components[].ref`, `components[].verified_by`, `verified_by` | — |
| Trigger | `schedule`, `group_end`, or `pull_request` activation | `*.verified_by[].runs_on` |
| Repository | `verified_by` | — |
| Operator| `action` (typed `channel` shape \| tenant connection) | `*.verified_by[].on_failure` |

`Service.components` accepts: Agent, Prompt, Model, Mcp. No
other kinds are runtime-aliased into a Service.

---

## Worked directory layout

A deployment is a folder. `wyrd declare <dir>` declares every card.

```
services/ops-copilot/
├── service.yaml                 # runtime composition only
├── agents/
│   ├── incident-triage.yaml
│   └── runbook-executor.yaml
├── prompts/
│   ├── triage.yaml
│   ├── runbook.yaml
│   ├── judge-agent.yaml
│   └── judge-prompt.yaml
├── observability/
│   ├── triage-verifier.yaml       # agent steps and checks
│   ├── runbook-verifier.yaml
│   ├── triage-drift.yaml
│   ├── runbook-drift.yaml
│   └── service-latency-drift.yaml
├── audits/
│   └── service-quarterly.yaml   # case file capturing a periodic service review
└── reactions/
    ├── pageroncall-operator.yaml
    └── latency-page-trigger.yaml
```

---

## Decisions

The following choices constrain every implementation:

- **One declarative Verifier.** A Verifier is inputs, steps, requirements,
  and decide; drift and agent judging are check kinds, not Verifier kinds.
  Evidence mode (Run or Window) follows from the slot and check types, so
  `verify` and `submit` route without an authored discriminator.
