"""Typed gateway administration payloads accepted and returned by ``Gateway``."""

from __future__ import annotations

from typing import TYPE_CHECKING, Literal, TypedDict

if TYPE_CHECKING:
    from typing_extensions import NotRequired

GatewayOperation = Literal[
    "chat_completions",
    "responses",
    "embeddings",
    "images",
    "audio",
    "batches",
    "system_one",
    "decisions",
]
"""``"system_one"`` is Jev's ``POST /v1/systemone`` question answering, served
only by the ``"jev"`` adapter; ``"decisions"`` is Google's
``POST /v1beta/decisions`` question answering, served only by the
``"gemini"`` adapter."""
ProviderCredentialState = Literal["active", "revoked"]
GatewayCaptureMode = Literal["disabled", "metadata", "payload"]
"""Call metadata is recorded under every mode; ``"disabled"`` and
``"metadata"`` capture no content, and ``"payload"`` adds the selected redacted
payload fields."""
GatewayPayloadField = Literal["request", "response"]
AccountingPeriod = Literal["calendar_day_utc", "calendar_month_utc"]
BudgetExhaustionAction = Literal["allow_and_report", "reject"]
"""What admission does once a budget is exhausted: ``"allow_and_report"``
admits the work and reports the budget; ``"reject"`` refuses new covered work."""
UnknownCostPolicy = Literal["reject", "allow_unpriced"]
"""Admission of a call whose cost cannot be bounded: ``"reject"`` refuses it;
``"allow_unpriced"`` admits it as unpriced unless a ``"reject"`` budget covers it."""


class ModelRef(TypedDict):
    """One exact model on one named deployment, addressed as ``<deployment>/<model>``.

    ``deployment`` is a lowercase Wyrd name (3 to 64 of ``a-z``, ``0-9``,
    ``_``, ``-``, starting with a letter). ``model`` is the provider's own
    identifier, 1 to 255 bytes without control characters, and may contain
    ``/``.
    """

    deployment: str
    model: str


class _EnvironmentBinding(TypedDict):
    binding: str


class EnvironmentCredentialSource(TypedDict):
    """Operator-configured environment variable or mounted-file binding.

    ``environment.binding`` names a binding the operator configured on the
    server; the value itself never leaves the server.
    """

    environment: _EnvironmentBinding


class _ExternalSecret(TypedDict):
    backend: str
    reference: str


class ExternalSecretCredentialSource(TypedDict):
    """Reference resolved from an operator-configured secret backend.

    ``external_secret.backend`` names the configured backend and
    ``external_secret.reference`` is its opaque reference, such as a Vault KV
    v2 ``<path>#<key>``.
    """

    external_secret: _ExternalSecret


ProviderCredentialSource = EnvironmentCredentialSource | ExternalSecretCredentialSource

ProviderCredentialSourceView = ProviderCredentialSource | Literal["managed_secret"]
"""Redacted source of a read credential.

A tenant-submitted managed secret projects to the bare discriminator. There is
no write counterpart: the SDK reads provider credentials and never mutates
one. Submitting, rotating, revoking, and deleting a credential are CLI and
scoped MCP paths, because a name-only revoke or delete cannot be told apart
from one aimed at a managed secret.
"""


class ProviderCredentialView(TypedDict):
    """Redacted provider credential; never carries secret material.

    ``state`` ``"revoked"`` is terminal. Timestamps are RFC 3339 UTC strings;
    ``rotated_at`` is the last active replacement and ``revoked_at`` the
    revocation, each ``None`` when it has not happened.
    """

    name: str
    provider: str
    source: ProviderCredentialSourceView
    state: ProviderCredentialState
    created_at: str
    updated_at: str
    rotated_at: str | None
    revoked_at: str | None


class _VertexLocation(TypedDict):
    project: str
    location: str


class VertexAdapter(TypedDict):
    """Google Vertex GenerateContent protocol.

    ``vertex.project`` and ``vertex.location`` (such as ``us-central1``) are
    each 1 to 128 ASCII alphanumerics, ``-``, or ``_``. A referenced credential
    must be for provider ``vertex``.
    """

    vertex: _VertexLocation


class _OpenAiCompatibleBase(TypedDict):
    base_url: str


class OpenAiCompatibleAdapter(TypedDict):
    """Standard OpenAI-compatible routes under a tenant base URL.

    ``openai_compatible.base_url`` is an absolute URL. A referenced credential
    must not be for one of the reserved built-in providers.
    """

    openai_compatible: _OpenAiCompatibleBase


ProviderAdapter = (
    Literal["openai", "anthropic", "gemini", "jev", "deepseek", "grok", "mistral", "meta"]
    | VertexAdapter
    | OpenAiCompatibleAdapter
)
"""Upstream protocol family a deployment speaks.

``"openai"``, ``"anthropic"``, ``"gemini"``, and ``"jev"`` require a credential
for the provider of the same name. OpenAI-protocol adapters serve every operation except
``system_one`` and ``decisions``; the Anthropic and Vertex adapters serve
``chat_completions`` only, and the Gemini adapter serves ``chat_completions``
and ``decisions``, typed ``{"model", "input", "questions"}`` requests answered
by typed ``answers`` and Google's usage. The Jev adapter serves ``system_one``, typed
``{"model", "state", "questions"}`` requests answered by typed ``answers``, and
a ``chat_completions`` pass-through whose last user message is the JSON text of
``{"state", "questions"}`` and whose answer content is Jev's answer as JSON.
Jev calls carry no usage bound, so a rejecting budget or token limit refuses them.
The DeepSeek adapter needs a bearer credential for provider ``builtin:deepseek``
and serves ``chat_completions`` and stateless ``responses``: it refuses stored
responses, continuations and tools other than functions.
The Grok adapter needs a bearer credential for provider ``builtin:grok`` and
serves ``responses`` only: a request must say ``store: false``, because Grok stores
one that does not, and continuations, stored files and tools other than functions
are refused.
The Mistral and Meta adapters need a bearer credential for provider
``builtin:mistral`` or ``builtin:meta`` and serve ``chat_completions`` only. Meta
calls may not set ``stop``, and Meta's terms require its written authorization
for use through a gateway, also with your own key; Wyrd does not check for one.
"""


class _BearerAuth(TypedDict):
    credential: str


class BearerAuth(TypedDict):
    """``Authorization: Bearer <credential>``.

    ``bearer.credential`` names the tenant provider credential supplying the
    value.
    """

    bearer: _BearerAuth


class _ApiKeyHeaderAuth(TypedDict):
    header: str
    credential: str


class ApiKeyHeaderAuth(TypedDict):
    """A named API-key header carrying the credential.

    ``api_key_header.header`` is an HTTP field name, stored lowercase.
    Authorization, proxy, host, forwarding, connection, framing, cookie, and
    ``wyrd-`` headers are rejected. ``api_key_header.credential`` names the
    tenant provider credential supplying the value.
    """

    api_key_header: _ApiKeyHeaderAuth


ProviderAuth = Literal["none"] | BearerAuth | ApiKeyHeaderAuth
"""Authentication the gateway presents upstream; ``"none"`` sends none.

The caller's own Wyrd token is never forwarded.
"""


class ProviderDeployment(TypedDict):
    """Named provider deployment; the same shape is written and read.

    Callers address it as ``<name>/<model>``; ``name`` (a lowercase Wyrd name)
    selects exactly this adapter and credential binding. ``models`` is an
    optional allowlist of addressable models; absent, any model may be
    addressed. ``capabilities`` optionally narrows the operations ``adapter``
    serves. ``access`` is ``"open"`` (the default: any covering
    ``gateway:invoke`` grant) or ``"granted"`` (only a deployment- or
    model-scoped grant). A referenced credential must be active and for the
    adapter's provider. Unknown keys are rejected.
    """

    name: str
    adapter: ProviderAdapter
    auth: ProviderAuth
    models: NotRequired[list[str]]
    capabilities: NotRequired[list[GatewayOperation]]
    access: NotRequired[Literal["open", "granted"]]


class _OperationScope(TypedDict):
    operation: GatewayOperation


class OperationFallbackScope(TypedDict):
    """Calls for one operation."""

    operation: _OperationScope


class _ModelScope(TypedDict):
    model: ModelRef


class ModelFallbackScope(TypedDict):
    """Calls for one exact requested model."""

    model: _ModelScope


FallbackScope = Literal["global"] | OperationFallbackScope | ModelFallbackScope
"""Where one fallback rule applies; ``"global"`` covers every call without a
more specific rule."""


class FallbackRule(TypedDict):
    """Ordered fallback candidates for one scope.

    ``candidates`` is non-empty and duplicate-free; a model-scoped rule cannot
    list its own model.
    """

    scope: FallbackScope
    candidates: list[ModelRef]


class GatewayFallbackPolicy(TypedDict):
    """Tenant fallback policy: at most one rule per scope; rules never merge.

    The default policy has no rules.
    """

    rules: list[FallbackRule]


class _PrincipalRef(TypedDict):
    principal_id: str


class PrincipalSubject(TypedDict):
    """One principal."""

    principal: _PrincipalRef


class _RoleRef(TypedDict):
    role_name: str


class RoleSubject(TypedDict):
    """Every principal holding one role."""

    role: _RoleRef


GatewayLimitSubject = Literal["tenant"] | PrincipalSubject
"""Principal set a limit applies to; limits have no role subject."""
GatewayPolicySubject = Literal["tenant"] | PrincipalSubject | RoleSubject


class _DeploymentTargetRef(TypedDict):
    deployment: str


class DeploymentTarget(TypedDict):
    """Every model of one deployment."""

    deployment: _DeploymentTargetRef


class _ModelTargetRef(TypedDict):
    model: ModelRef


class ModelTarget(TypedDict):
    """One exact model."""

    model: _ModelTargetRef


GatewayPolicyTarget = Literal["all"] | DeploymentTarget | ModelTarget


class GatewayLimit(TypedDict):
    """Rate and concurrency limit for one subject and target.

    Each set value is a positive integer and ``None`` leaves that dimension
    unlimited; at least one must be set. At most one limit exists per subject
    and target.
    """

    subject: GatewayLimitSubject
    target: GatewayPolicyTarget
    requests_per_minute: int | None
    tokens_per_minute: int | None
    concurrent_calls: int | None


class GatewayBudget(TypedDict):
    """Spending budget for one subject, target, and period.

    ``amount`` is a positive decimal string such as ``"100.50"`` and
    ``currency`` an ISO-4217 code of three uppercase letters. Budgets and
    active pricing must share one currency; at most one budget exists per
    subject, target, and period. An omitted ``on_exhaustion`` reports without
    refusing; only ``"reject"`` refuses new covered calls.
    """

    subject: GatewayPolicySubject
    target: GatewayPolicyTarget
    period: AccountingPeriod
    amount: str
    currency: str
    on_exhaustion: NotRequired[BudgetExhaustionAction]


class GatewayPriceRate(TypedDict):
    """Price for one provider billing dimension.

    ``dimension`` (such as ``input_tokens``) and ``unit`` (such as
    ``1m_tokens``) are each 1 to 128 bytes; ``price`` is a non-negative
    decimal string per unit. ``min_input_tokens`` makes the rate tiered: of a
    dimension's rates, the one with the greatest threshold not above the
    call's ``input_tokens`` applies, and absent means zero.
    """

    dimension: str
    unit: str
    price: str
    min_input_tokens: NotRequired[int]


class GatewayModelPricing(TypedDict):
    """One immutable pricing version for a model.

    ``version`` is a 1 to 128 byte label whose content never changes: only
    ``active`` may differ on resubmission. ``effective_at`` is the RFC 3339
    admission time the entry applies from, ``active`` makes it eligible for
    newly admitted calls, and ``rates`` must be non-empty.
    """

    model: ModelRef
    version: str
    currency: str
    effective_at: str
    active: bool
    rates: list[GatewayPriceRate]


class GatewayGovernancePolicy(TypedDict):
    """Tenant limits, budgets, pricing, and unknown-cost admission.

    The default policy has no limits, budgets, or active pricing and
    ``unknown_cost`` ``"allow_unpriced"``. ``catalog_revision`` is
    server-managed: a policy with a budget or ``"reject"`` pins the price
    catalog revision active when it is stored, so enforcement changes only
    when the policy changes; a submitted value is ignored.
    """

    limits: list[GatewayLimit]
    budgets: list[GatewayBudget]
    pricing: list[GatewayModelPricing]
    unknown_cost: UnknownCostPolicy
    catalog_revision: NotRequired[str]


class GatewayCapturePolicyWrite(TypedDict):
    """Capture policy body for ``Gateway.put_capture_policy()``.

    ``payload_fields`` must be non-empty in ``"payload"`` mode and empty
    otherwise.
    """

    mode: GatewayCaptureMode
    payload_fields: list[GatewayPayloadField]


class GatewayCapturePolicy(TypedDict):
    """Effective capture policy and its content version.

    ``version`` starts at 1 and increases only when the effective content
    changes. The default policy is ``"disabled"`` at version 1.
    """

    mode: GatewayCaptureMode
    payload_fields: list[GatewayPayloadField]
    version: int


GatewayCatalogState = Literal["current", "stale", "unavailable"]
"""``"current"`` refreshed within two intervals, ``"stale"`` serves a last-good
revision older than that, ``"unavailable"`` has no validated revision."""
GatewayPriceSource = Literal["tenant", "catalog"]
GatewayQuotaMeasure = Literal[
    "requests_per_minute", "tokens_per_minute", "concurrent_calls", "spend"
]


class GatewayPriceCatalogStatus(TypedDict):
    """Source, revision, and age of the background price catalog.

    Timestamps are RFC 3339 strings; ``revision``, ``fetched_at``,
    ``last_attempt_at``, and ``last_error`` are ``None`` when unknown.
    ``last_error`` is a closed reason such as ``"fetch"`` or ``"invalid"``.
    """

    source: str
    state: GatewayCatalogState
    revision: str | None
    fetched_at: str | None
    last_attempt_at: str | None
    last_error: str | None
    refresh_interval_seconds: int


class GatewayPriceInForce(TypedDict):
    """The price one valuation uses for a model now.

    ``version`` is the tenant pricing version or ``catalog:<revision>``.
    """

    source: GatewayPriceSource
    version: str
    currency: str
    rates: list[GatewayPriceRate]


class GatewayModelPriceView(TypedDict):
    """Analytics and enforcement prices of one model; ``None`` is unpriced."""

    model: ModelRef
    analytics: GatewayPriceInForce | None
    enforcement: GatewayPriceInForce | None


class _LimitQuotaScope(TypedDict):
    subject: GatewayLimitSubject
    target: GatewayPolicyTarget


class _BudgetQuotaScope(TypedDict):
    subject: GatewayPolicySubject
    target: GatewayPolicyTarget
    period: AccountingPeriod


class LimitQuotaScope(TypedDict):
    """A rate or concurrency limit's quota."""

    limit: _LimitQuotaScope


class BudgetQuotaScope(TypedDict):
    """A spending budget's quota."""

    budget: _BudgetQuotaScope


GatewayQuotaScope = LimitQuotaScope | BudgetQuotaScope


class GatewayQuotaView(TypedDict):
    """Configured limit, consumption, remaining allowance, and reset of one quota.

    Quantities are decimal strings. ``consumed`` and ``remaining`` are ``None``
    when the answering server holds no usable view. Consumption is approximate
    across servers (``approximate`` is always true) and ``refreshed_at`` names
    when the view of other servers was refreshed. ``refusal_code`` is the
    stable error a covered call meets once the quota is exhausted, or ``None``
    for a budget that reports spend past its amount without refusing.
    """

    scope: GatewayQuotaScope
    measure: GatewayQuotaMeasure
    limit: str
    consumed: str | None
    remaining: str | None
    currency: str | None
    resets_at: str | None
    refusal_code: str | None
    refreshed_at: str | None
    approximate: bool


class GatewayDeploymentHealthView(TypedDict):
    """One deployment's cooldown on the answering server only."""

    deployment: str
    cooling_down: bool


class GatewayRecordingHealth(TypedDict):
    """The answering server's call metadata recording counts since it started."""

    staged: int
    dropped: int
    last_staged_at: str | None
    last_dropped_at: str | None
    last_drop_reason: str | None


class GatewayStatusView(TypedDict):
    """Tenant Gateway status as one server's enforcement owners hold it.

    Provider-side rate limits are not tenant quotas and are not reported.
    """

    catalog: GatewayPriceCatalogStatus
    enforcement_catalog_revision: str | None
    prices: list[GatewayModelPriceView]
    quotas: list[GatewayQuotaView]
    deployments: list[GatewayDeploymentHealthView]
    recording: GatewayRecordingHealth
