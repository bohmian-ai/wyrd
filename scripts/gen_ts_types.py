"""Generate the TypeScript SDK's wire-contract types from `wyrd-spec`.

The Rust `wyrd-spec` types are the single source. `mise run codegen:regen`
pipes the transient contract bundle printed by
`cargo run -p wyrd-spec --example gen_schemas --features server -- contracts`
into this script, which keeps the Card envelopes the SDK types
(`SUPPORTED_KINDS`), the wire roots the SDK exposes (`WIRE_ROOTS`), and every
definition those reach, and writes one TypeScript module. It is a generated
output: `mise run codegen:check` regenerates it and fails on drift.

Schemas are lowered to a small intermediate form first. Inline object schemas
(tagged-union variants, nested properties) are hoisted into named types, and
an object with shared properties plus `oneOf` variants becomes one merged
object per variant. A schema that admits any JSON value lowers to `JsonValue`;
any other construct the lowering does not understand stops generation with a
diagnostic naming its owner instead of silently widening a known contract.
"""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TS_OUT = ROOT / "sdks/wyrd-sdk-ts/wyrd/src/card-types.ts"

# Card kinds whose envelopes are typed; every other kind stays untyped until
# it is implemented and tested.
SUPPORTED_KINDS = [
    "Data",
    "Model",
    "Artifact",
    "Experiment",
    "Prompt",
    "Agent",
    "Mcp",
    "Service",
    "Audit",
    "Verifier",
    "Trigger",
    "Operator",
    "Repository",
    "Requirement",
    "RequirementSet",
]

# Bundle roots, by Rust type name, whose wire contracts the SDK exposes. Each
# is emitted under its schema name with everything it reaches; `src/index.ts`
# re-exports them under their public SDK names.
WIRE_ROOTS = [
    # Registry.
    "ArtifactInventoryResponse",
    "CardDeclarationOutcome",
    "CardSummary",
    "ListCardsRequest",
    "ListCardsResponse",
    "CardInventoryResponse",
    "CardLookupRequest",
    "CardLookupResponse",
    "GetCardResponse",
    "RequirementSelection",
    "RequirementManifest",
    "RequirementHistoryRequest",
    "RequirementHistoryPage",
    "ProtectedVerifierSelection",
    "ProtectedExecutionRequest",
    "ProtectedExecutionReceipt",
    "ProtectedExecutionResult",
    "RelatedCardsRequest",
    "RelatedCardsResponse",
    "ListRepositoriesRequest",
    "ListRepositoriesResponse",
    "DeclarationReceipt",
    # Bifrost.
    "AlterTableRequest",
    "BifrostQueryRequest",
    "BifrostTableDescription",
    "CancelRunningQueryResponse",
    "ListTablesQuery",
    "QueryProfileHistoryEntry",
    "QueryTerminalFrame",
    "RunningQuerySummary",
    "SpanRecord",
    # Authentication and principals.
    "CreateServicePrincipalRequest",
    "CreateServicePrincipalResponse",
    "CredentialListQuery",
    "CredentialListResponse",
    "CurrentUserProfile",
    "IssuedCredential",
    "PrincipalChoicePage",
    "PrincipalChoiceQuery",
    "PrincipalPage",
    "PrincipalQuery",
    "RevokePrincipalRequest",
    # Scoped access administration.
    "AccessCounts",
    "AccessQuery",
    "AccessSummary",
    "CreateGroupRequest",
    "CreateRoleBindingRequest",
    "GroupList",
    "PutRoleRequest",
    "RoleBindingList",
    "RoleBindingQuery",
    "RoleList",
    "RoleQuery",
    "TokenAudience",
    # Gateway.
    "GatewayCapturePolicy",
    "GatewayCapturePolicyWrite",
    "GatewayControlsView",
    "GatewayDeploymentsView",
    "GatewayFallbackPolicy",
    "GatewayGovernancePatch",
    "GatewayGovernancePolicy",
    "GatewayModelPricing",
    "GatewayOverviewView",
    "GatewayPriceRetired",
    "GatewayPriceRetirement",
    "GatewayPriceVersionWrite",
    "GatewayPricingView",
    "GatewayStatusView",
    "GatewayViewQuery",
    "ProviderCredentialInventory",
    "ProviderCredentialView",
    "ProviderDeployment",
    # Verification and Operator connections.
    "CancelExecutionResponse",
    "CreateOperatorConnectionRequest",
    "DownloadInitResponse",
    "ExecutionPageQuery",
    "InvocationPage",
    "Publication",
    "PublicationPage",
    "PublicationSelector",
    "OperatorConnectionView",
    "GithubConnectResponse",
    "GithubConnectionView",
    "GithubPullRequestReviewRequest",
    "GithubPullRequestReviewResponse",
    "UsageQuery",
    "UsageReport",
    "TenantPolicyDocument",
    "TenantPolicyRevision",
    "PutTenantResourcesRequest",
    "TenantResourcesRevision",
    "UsagePricingDocument",
    "UsagePricingRevision",
    "UpdateOperatorConnectionRequest",
    "ExecutionPlan",
    "VerificationDetails",
    "VerificationExecutionState",
    "VerificationResult",
    "PublishEvidenceResponse",
    "ApprovalDecision",
    "ApprovalReceipt",
    # Experiment tracking.
    "ExperimentSource",
    "MetricHistoryQuery",
    "MetricPoint",
    "RunArtifact",
    "RunArtifactsQuery",
    "RunFile",
    "RunFilesQuery",
    "CardFilePreviewRequest",
    "CardFilePreview",
    "RunQuery",
    "RunRecord",
    "RunSummary",
    # Browser RUM.
    "RumApplication",
    "RumApplicationList",
    "RumApplicationPage",
    "RumExplorer",
    "RumExplorerQuery",
    "RumApplicationWrite",
    "RumBatch",
    "RumBatchReceipt",
    "RumErrorDetail",
    "RumErrorGroupList",
    "RumErrorOccurrenceList",
    "RumPageQuery",
    "RumPerformance",
    "RumRange",
    "RumSessionList",
    "RumSessionTimeline",
    "RumSourceArtifact",
    "RumSourceArtifactIdentity",
    "RumSourceArtifactList",
    # Saved analytics.
    "AnalyticsAsset",
    "AnalyticsAssetList",
    "AnalyticsAssetQuery",
    "AnalyticsAssetSummary",
    "AnalyticsExecution",
    "AnalyticsHome",
    "AssetAccessList",
    "AssetPageQuery",
    "AssetReferenceList",
    "AssetRevisionList",
    "CopyAnalyticsAssetRequest",
    "CreateAnalyticsAssetRequest",
    "DashboardExecution",
    "ExecuteAnalyticsRequest",
    "ExecuteDashboardDefinitionRequest",
    "ExecuteDashboardRequest",
    "GrantAssetAccessRequest",
    "ListAnalyticsAssetsQuery",
    "ListAssetAccessQuery",
    "SelectAnalyticsHomeRequest",
    "SetMaintainerRequest",
    "UpdateAnalyticsAssetRequest",
    # Code review findings.
    "ReviewInspection",
    "CodeReviewReport",
    "FindingTarget",
    "FindingAssessment",
    "FindingFeedbackQuery",
    "SaveFindingFeedbackRequest",
    "FindingFeedback",
    "FindingFeedbackPage",
]

# Wire roots the SDK sends. Every definition reachable from one of these or
# from the Card envelope keeps input optionality; every other definition is
# only read from a response, so a field the server always serializes is required.
REQUEST_ROOTS = {
    "AccessQuery",
    "BifrostQueryRequest",
    "CardFilePreviewRequest",
    "CardLookupRequest",
    "RequirementSelection",
    "RequirementHistoryRequest",
    "ProtectedVerifierSelection",
    "ProtectedExecutionRequest",
    "CreateOperatorConnectionRequest",
    "CreateServicePrincipalRequest",
    "CredentialListQuery",
    "ExecutionPageQuery",
    "FindingFeedbackQuery",
    "GatewayCapturePolicyWrite",
    "GatewayFallbackPolicy",
    "GatewayGovernancePolicy",
    "ListCardsRequest",
    "ListRepositoriesRequest",
    "MetricHistoryQuery",
    "PrincipalQuery",
    "RelatedCardsRequest",
    "ProviderDeployment",
    "PublicationSelector",
    "RevokePrincipalRequest",
    "RoleQuery",
    "RunArtifactsQuery",
    "RunFilesQuery",
    "RunQuery",
    "SaveFindingFeedbackRequest",
    "UpdateOperatorConnectionRequest",
    "UsageQuery",
}

# Request roots that reach definitions a response also returns, such as
# `AlterTableRequest` reaching the `FieldSpec` a `BifrostTableDescription`
# returns. A definition only these roots reach keeps input optionality. A shared
# one whose modes differ keeps its output-mode node and gains an input-mode
# `<Name>Input` copy that the request side references, so a defaulted request
# field stays optional without loosening the response.
SPLIT_REQUEST_ROOTS = {
    "AlterTableRequest",
    "AssetPageQuery",
    "CopyAnalyticsAssetRequest",
    "CreateAnalyticsAssetRequest",
    "ExecuteAnalyticsRequest",
    "ExecuteDashboardDefinitionRequest",
    "ExecuteDashboardRequest",
    "GrantAssetAccessRequest",
    "ListAnalyticsAssetsQuery",
    "ListAssetAccessQuery",
    "PutTenantResourcesRequest",
    "SetMaintainerRequest",
    "TenantPolicyDocument",
    "UpdateAnalyticsAssetRequest",
    "UsagePricingDocument",
}

# Property extension carrying the schema of the value an omitted-when-`None`
# field holds whenever it is serialized (`wyrd_spec::schema::skipped_option`).
SERIALIZED = "x-wyrd-serialized"

HEADER = "Generated by `mise run codegen:regen` from `wyrd-spec` contract types. Do not edit."

# Any JSON value; what an opaque (`true` or keyword-free) schema admits.
JSON_VALUE = (
    "export type JsonValue =\n"
    "  | string\n"
    "  | number\n"
    "  | boolean\n"
    "  | null\n"
    "  | readonly JsonValue[]\n"
    "  | { readonly [key: string]: JsonValue };"
)

# Keywords that constrain a schema's shape. A schema without any of them is
# opaque JSON; annotations such as `description`, `default`, `format`, and
# numeric or length bounds refine a shape without changing its TypeScript type.
SHAPE_KEYWORDS = {
    "$ref",
    "additionalProperties",
    "allOf",
    "anyOf",
    "const",
    "enum",
    "items",
    "oneOf",
    "properties",
    "type",
}

# Intermediate type expressions:
#   ("ref", name) | ("prim", kind) | ("lit", value) | ("array", t) | ("map", t)
#   | ("union", [t, ...])
# Named nodes:
#   ("object", [(key, t, required, description)], description)
#   | ("alias", t, description)


def pascal(text: str) -> str:
    """Return `text` as a PascalCase identifier fragment."""
    return "".join(
        part[:1].upper() + part[1:] for part in re.split(r"[^0-9A-Za-z]+", text) if part
    )


class Lowering:
    """Lower JSON Schema definitions into named intermediate nodes."""

    def __init__(
        self, definitions: dict, inputs: set[str], copies: set[str] = frozenset()
    ) -> None:
        self.definitions = definitions
        self.inputs = inputs
        self.copies = copies
        self.copy_of: dict[str, str] = {}
        self.output = False
        self.nodes: dict[str, tuple] = {}
        self.pending: list[str] = []

    def require(self, name: str) -> str:
        """Queue a referenced definition for lowering and return its name.

        An input-mode reference to a definition in `copies` names its
        input-mode `<Name>Input` copy instead.
        """
        if name not in self.definitions:
            raise SystemExit(
                f"{name}: referenced definition is missing from the contract bundle"
            )
        if not self.output and name in self.copies:
            copy = f"{name}Input"
            if self.copy_of.setdefault(copy, name) != name or copy in self.definitions:
                raise SystemExit(f"{copy}: input copy collides with another definition")
            name = copy
        if name not in self.nodes and name not in self.pending:
            self.pending.append(name)
        return name

    def drain(self) -> None:
        """Lower every queued definition, including definitions they reach."""
        while self.pending:
            name = self.pending.pop()
            if name not in self.nodes:
                self.define(name, self.definitions[self.copy_of.get(name, name)])

    def fresh(self, name: str) -> str:
        """Return a hoisted-type name that collides with no definition."""
        candidate, index = name, 2
        while candidate in self.nodes or candidate in self.definitions:
            candidate, index = f"{name}{index}", index + 1
        return candidate

    def define(self, name: str, schema: dict) -> None:
        """Lower one schema into the named node `name`.

        A definition outside `inputs` is lowered in output mode: schemars
        writes `default` only for a field serde always serializes, so that
        field is required in what the server returns, and a field serde skips
        when `None` lowers its `SERIALIZED` schema, the value it holds when present.
        """
        self.output = name not in self.inputs and name not in self.copy_of
        description = schema.get("description")
        if self.is_object(schema) and not self.variants(schema):
            self.nodes[name] = ("object", [], description)
            self.nodes[name] = ("object", self.properties(name, schema), description)
        else:
            self.nodes[name] = ("alias", None, description)
            self.nodes[name] = ("alias", self.expr(name, schema), description)

    @staticmethod
    def variants(schema: dict) -> list:
        """Return a schema's `oneOf`/`anyOf` alternatives."""
        return schema.get("oneOf") or schema.get("anyOf") or []

    @staticmethod
    def is_object(schema: dict) -> bool:
        """Report whether a schema declares an object with named properties."""
        return "properties" in schema and schema.get("type", "object") == "object"

    def properties(self, owner: str, schema: dict, shared: dict | None = None) -> list:
        """Lower an object's properties, merging a union's `shared` properties."""
        shared = shared or {}
        extra = schema.get("additionalProperties", False)
        if extra not in (True, False):
            raise SystemExit(
                f"{owner}: object with both properties and typed additionalProperties"
            )
        base = self.referenced(schema)
        merged = {
            **shared.get("properties", {}),
            **base.get("properties", {}),
            **schema.get("properties", {}),
        }
        required = (
            set(schema.get("required", []))
            | set(base.get("required", []))
            | set(shared.get("required", []))
        )
        if self.output:
            required |= {
                key
                for key, value in merged.items()
                if isinstance(value, dict) and "default" in value
            }
        return [
            (
                key,
                self.expr(owner + pascal(key), self.serialized(value)),
                key in required,
                value.get("description") if isinstance(value, dict) else None,
            )
            for key, value in sorted(merged.items())
        ]

    def referenced(self, schema: dict) -> dict:
        """Return the object a `$ref` beside an object's own properties names.

        An internally tagged newtype variant is the tag property next to a
        `$ref` to the wrapped struct, whose properties the variant also has.
        """
        if "$ref" not in schema or "properties" not in schema:
            return {}
        return self.definitions[schema["$ref"].split("/")[-1]]

    def serialized(self, schema: dict | bool) -> dict | bool:
        """Return a property's schema as lowered in the current mode."""
        if self.output and isinstance(schema, dict) and SERIALIZED in schema:
            return schema[SERIALIZED]
        return schema

    def hoist(self, name: str, schema: dict, shared: dict | None = None) -> tuple:
        """Name one inline object schema and return a reference to it."""
        if "properties" not in schema:
            raise SystemExit(
                f"{name}: union variant sharing properties is not an inline object"
            )
        name = self.fresh(name)
        self.nodes[name] = ("object", [], schema.get("description"))
        self.nodes[name] = (
            "object",
            self.properties(name, schema, shared),
            schema.get("description"),
        )
        return ("ref", name)

    @staticmethod
    def tag(schema: dict) -> str | None:
        """Return the single-value `const` or `enum` tag that names a union variant."""
        for value in schema.get("properties", {}).values():
            if isinstance(value, dict) and "const" in value:
                return value["const"]
            if isinstance(value, dict) and len(value.get("enum", [])) == 1:
                return value["enum"][0]
        return None

    def expr(self, owner: str, schema: dict | bool) -> tuple:
        """Lower one schema position into a type expression.

        Raises `SystemExit` naming `owner` for a construct the lowering does
        not model, so an unsupported contract fails generation instead of
        widening to `JsonValue`.
        """
        if schema is True or (
            isinstance(schema, dict) and not SHAPE_KEYWORDS & schema.keys()
        ):
            return ("prim", "any")
        if not isinstance(schema, dict):
            raise SystemExit(f"{owner}: unsupported schema {schema!r}")
        if "$ref" in schema and not self.is_object(schema):
            return ("ref", self.require(schema["$ref"].split("/")[-1]))
        if "allOf" in schema:
            if len(schema["allOf"]) != 1:
                raise SystemExit(
                    f"{owner}: allOf with more than one member is not supported"
                )
            return self.expr(owner, schema["allOf"][0])
        variants = self.variants(schema)
        if variants:
            shared = schema if "properties" in schema else None
            members = []
            # Requirements select exactly one source, including for values
            # passed through variables. Keep existing union shapes unchanged
            # so consumers can continue narrowing them with `in`.
            exclusive = (
                owner == "Requirement"
                and shared is None
                and all(self.is_object(v) and v.get("additionalProperties") is False for v in variants)
                and all(self.tag(v) is None for v in variants)
            )
            variant_keys = set().union(*(set(v.get("properties", {})) for v in variants)) if exclusive else set()
            for index, variant in enumerate(variants, start=1):
                if shared is not None or self.is_object(variant):
                    keys = list(variant.get("properties", {}))
                    label = self.tag(variant) or (
                        keys[0] if len(keys) == 1 else f"Variant{index}"
                    )
                    member = self.hoist(owner + pascal(label), variant, shared)
                    if exclusive:
                        node = self.nodes[member[1]]
                        absent = variant_keys - set(variant.get("properties", {}))
                        self.nodes[member[1]] = (
                            node[0],
                            sorted(node[1] + [(key, ("prim", "never"), False, None) for key in absent]),
                            node[2],
                        )
                    members.append(member)
                else:
                    members.append(self.expr(f"{owner}Variant{index}", variant))
            return ("union", members)
        if "const" in schema:
            return ("lit", schema["const"])
        if "enum" in schema:
            return ("union", [("lit", value) for value in schema["enum"]])
        kinds = schema.get("type")
        if (
            kinds == "integer"
            and "minimum" in schema
            and schema["minimum"] == schema.get("maximum")
        ):
            return ("lit", schema["minimum"])
        if isinstance(kinds, list):
            return (
                "union",
                [self.expr(owner, {**schema, "type": kind}) for kind in kinds],
            )
        if kinds == "array":
            items = schema.get("items", True)
            if isinstance(items, list):
                raise SystemExit(f"{owner}: tuple-form array items are not supported")
            return ("array", self.expr(owner + "Item", items))
        if kinds == "object" or (kinds is None and "properties" in schema):
            if schema.get("properties"):
                return self.hoist(owner, schema)
            extra = schema.get("additionalProperties", True)
            if extra is False:
                raise SystemExit(
                    f"{owner}: closed object without properties is not supported"
                )
            return ("map", self.expr(owner + "Value", extra))
        if kinds in ("string", "integer", "number", "boolean", "null"):
            return ("prim", kinds)
        raise SystemExit(
            f"{owner}: unsupported schema {json.dumps(schema, sort_keys=True)}"
        )


def flatten(expr: tuple) -> list[tuple]:
    """Flatten nested unions into one de-duplicated member list."""
    if expr[0] != "union":
        return [expr]
    members: list[tuple] = []
    for member in expr[1]:
        for flat in flatten(member):
            if flat not in members:
                members.append(flat)
    return members


class TypeScript:
    """Render intermediate nodes as TypeScript declarations."""

    PRIMS = {
        "string": "string",
        "integer": "number",
        "number": "number",
        "boolean": "boolean",
        "null": "null",
        "never": "never",
        "any": "JsonValue",
    }

    def expr(self, expr: tuple) -> str:
        """Render one type expression."""
        tag = expr[0]
        if tag == "ref":
            return expr[1]
        if tag == "prim":
            return self.PRIMS[expr[1]]
        if tag == "lit":
            return json.dumps(expr[1])
        if tag == "array":
            inner = self.expr(expr[1])
            wrap = " | " in inner or inner.startswith("readonly ")
            return f"readonly ({inner})[]" if wrap else f"readonly {inner}[]"
        if tag == "map":
            return f"Readonly<Record<string, {self.expr(expr[1])}>>"
        return " | ".join(dict.fromkeys(self.expr(member) for member in flatten(expr)))

    @staticmethod
    def doc(description: str | None, indent: str) -> list[str]:
        """Render a JSDoc block."""
        if not description:
            return []
        lines = description.replace("*/", "*\\/").splitlines()
        return [
            f"{indent}/**",
            *[f"{indent} * {line}".rstrip() for line in lines],
            f"{indent} */",
        ]

    def render(self, nodes: dict[str, tuple]) -> str:
        """Render the complete TypeScript module."""
        out = [f"// {HEADER}", "", "/** Any value JSON can carry. */", JSON_VALUE, ""]
        for name in sorted(nodes):
            node = nodes[name]
            out.extend(self.doc(node[-1], ""))
            if node[0] == "alias":
                out.append(f"export type {name} = {self.expr(node[1])};")
            else:
                out.append(f"export interface {name} {{")
                for key, expr, required, description in node[1]:
                    out.extend(self.doc(description, "  "))
                    optional = "" if required else "?"
                    out.append(f"  readonly {key}{optional}: {self.expr(expr)};")
                out.append("}")
            out.append("")
        return "\n".join(out)


def reachable(definitions: dict, names: list[str]) -> set[str]:
    """Return `names` and every definition their schemas reference."""
    seen: set[str] = set()
    stack = list(names)
    while stack:
        name = stack.pop()
        if name in seen:
            continue
        seen.add(name)
        stack.extend(
            ref.split("/")[-1]
            for ref in re.findall(r'"\$ref": "([^"]+)"', json.dumps(definitions[name]))
        )
    return seen


def mode_sensitive(definitions: dict, names: set[str]) -> set[str]:
    """Return the `names` whose input- and output-mode lowerings differ.

    A definition differs when one of its object properties carries a `default`
    or a `SERIALIZED` schema, or when it references a definition that differs.
    """

    def direct(schema: object) -> bool:
        if isinstance(schema, list):
            return any(direct(item) for item in schema)
        if not isinstance(schema, dict):
            return False
        if any(
            isinstance(value, dict) and ("default" in value or SERIALIZED in value)
            for value in schema.get("properties", {}).values()
        ):
            return True
        return any(direct(value) for value in schema.values())

    differs = {name for name in names if direct(definitions[name])}
    grown = True
    while grown:
        grown = False
        for name in names - differs:
            if reachable(definitions, [name]) & differs:
                differs.add(name)
                grown = True
    return differs


def target(roots: dict, root: str) -> str:
    """Return the definition name a registered wire root refers to."""
    if root not in roots:
        raise SystemExit(
            f"{root}: wire root is not registered in gen_schemas `contracts`"
        )
    ref = roots[root].get("$ref")
    if ref is None:
        raise SystemExit(f"{root}: wire root schema is inline, not a named definition")
    return ref.split("/")[-1]


def envelope(
    lowering: Lowering,
    schema: dict,
    name: str,
    kind: tuple,
    spec: tuple,
    description: str,
) -> None:
    """Add one Card envelope node whose `kind` and `spec` are narrowed."""
    properties = schema["properties"]
    fields = []
    for key in sorted(properties):
        expr = {"kind": kind, "spec": spec}.get(key) or lowering.expr(
            name + pascal(key), properties[key]
        )
        fields.append(
            (key, expr, key in schema["required"], properties[key].get("description"))
        )
    lowering.nodes[name] = ("object", fields, description)


def lower(bundle: dict) -> dict[str, tuple]:
    """Lower the supported Card envelopes, the wire roots, and everything they reach.

    Each supported kind gets `Registered<Kind>Card` with its typed spec. Every
    other kind gets an envelope whose spec stays a JSON map, grouped as
    `RegisteredUntypedCard`, so `RegisteredCard` covers every envelope the registry can return while
    exposing typed specs only for the supported kinds.
    """
    definitions = bundle["$defs"]
    roots = bundle["roots"]
    requests = [target(roots, root) for root in sorted(REQUEST_ROOTS)]
    inputs = reachable(definitions, ["Card", *requests])
    split = reachable(
        definitions, [target(roots, root) for root in sorted(SPLIT_REQUEST_ROOTS)]
    )
    responses = reachable(
        definitions,
        [
            "Card",
            *(
                target(roots, root)
                for root in WIRE_ROOTS
                if root not in SPLIT_REQUEST_ROOTS
            ),
        ],
    )
    shared = (split & responses) - inputs
    lowering = Lowering(
        definitions, inputs | (split - responses), mode_sensitive(definitions, shared)
    )
    schema = definitions["Card"]
    names = []
    for kind in SUPPORTED_KINDS:
        name = f"Registered{kind}Card"
        spec = ("ref", lowering.require(f"{kind}Spec"))
        envelope(
            lowering,
            schema,
            name,
            ("lit", kind),
            spec,
            f"Registered `{kind}` Card envelope.",
        )
        names.append(("ref", name))
    deferred = [
        kind for kind in definitions["CardKind"]["enum"] if kind not in SUPPORTED_KINDS
    ]
    # One envelope per deferred kind keeps every `kind` a single literal, so
    # `card["kind"] == "Data"` narrows the `RegisteredCard` union in checkers
    # that only discriminate on single-literal tags.
    untyped = []
    for kind in deferred:
        name = f"Registered{kind}Card"
        envelope(
            lowering,
            schema,
            name,
            ("lit", kind),
            ("map", ("prim", "any")),
            f"Registered `{kind}` Card envelope; its spec is not typed yet.",
        )
        untyped.append(("ref", name))
    lowering.nodes["RegisteredUntypedCard"] = (
        "alias",
        ("union", untyped),
        "Registered Card envelope of a kind whose spec is not typed yet.",
    )
    names.append(("ref", "RegisteredUntypedCard"))
    lowering.nodes["TypedCardKind"] = (
        "alias",
        ("union", [("lit", kind) for kind in SUPPORTED_KINDS]),
        "Card kinds whose `spec` and `status` `cards.get` types.",
    )
    lowering.nodes["RegisteredCard"] = (
        "alias",
        ("union", names),
        "One registered Card envelope as `cards.get` returns it, discriminated by `kind`.",
    )
    for root in WIRE_ROOTS:
        lowering.require(target(roots, root))
    lowering.drain()
    return lowering.nodes


def main() -> None:
    """Write the generated TypeScript module from the bundle on stdin."""
    nodes = lower(json.load(sys.stdin))
    TS_OUT.write_text(TypeScript().render(nodes), encoding="utf-8")
    print(f"Wrote {len(nodes)} wire types to {TS_OUT}", file=sys.stderr)


if __name__ == "__main__":
    main()
