#!/usr/bin/env python3
"""Select CI verification lanes and release packages for a set of changed files.

Usage: select-ci.py <changed-files>
       select-ci.py --gate    (only the complete gate's ci_jobs)

Each changed path is owned by a workspace package (longest manifest-directory
prefix) or classified by path. Changed packages expand to their consumer
closure: normal and build edges propagate transitively, while a dev-dependency
edge adds the dependent's tests without propagating further, because a test
dependency never reaches the dependent's own consumers. Target- and
feature-specific edges are included unconditionally.

Outputs are appended to $GITHUB_OUTPUT as name=value lines, and the reason for
every selection is printed (and appended to $GITHUB_STEP_SUMMARY when set). Any
path or package the selector cannot place, or any failure to read the
workspace graph, selects the complete gate rather than a smaller plan.
WYRD_CARGO_METADATA names a prepared `cargo metadata` document for self-tests.

`ci_jobs` is the JSON matrix of the Linux `ci` job: one entry per parallel job,
each running its space-separated `lanes` in order on `ubuntu-24.04` and
restoring the Rust cache named by `cache`. The complete gate runs one job per
`gate:*` shard listed in mise.toml, so every lane runs exactly once; a partial
run groups its selected lanes into the same shards, so its jobs run in parallel
as the gate's do. `save` marks the first job of each cache, which refreshes it
from main.
"""

import ast
import json
import os
import re
import shlex
import subprocess
import sys
import tomllib
from collections import deque
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

_SCRIPTS_DIR = os.path.dirname(os.path.abspath(__file__))
if _SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, _SCRIPTS_DIR)

from ci_plan import WORKFLOW_ROLES, CandidateRef, CiPlan, PlannedJob, SelectionSummary

# Global paths configure every lane at once.
GLOBAL = re.compile(
    r"^(Cargo\.toml|Cargo\.lock|rust-toolchain\.toml|deny\.toml|mise\.toml|docker-compose\.yml|\.github/)"
)
# Paths with no product consumer that add no verification jobs once positive
# ownership rules have been checked.
NEUTRAL = re.compile(
    r"^(changes/.+\.(md|csv|json|jsonl|txt|ya?ml)$"
    r"|[^/]+\.md$"
    r"|architecture/.+\.md$"
    r"|\.agents/skills/[^/]+/SKILL\.md$"
    r"|\.agents/skills/[^/]+/references/.+\.md$"
    r"|\.agents/skills/[^/]+/agents/openai\.yaml$)"
)
# The docs diagram test reads the wyrd-spec contract bundle, and the error
# reference is generated from every `#[wyrd_error]` under crate and SDK `src/`
# trees (docs/scripts/generate_api_docs.py), so those sources are docs inputs
# as well as Rust packages.
DOCS = re.compile(
    r"^(docs/|openapi\.yaml|crates/wyrd-spec/(src|examples)/|examples/"
    r"|(crates|sdks)/.+/src/.+\.rs$)"
)
# UI covers the SPA application, brand tokens, tests, and generated token targets.
# Shipped SPA inputs are compiled into wyrd-server at build time, so they also
# select browser journeys and server packaging.
UI = re.compile(
    r"^(crates/wyrd/wyrd-server/wyrd-ui/|docs/src/styles/wyrd-tokens\.css$)"
)
UI_SHIPPED = re.compile(
    r"^crates/wyrd/wyrd-server/wyrd-ui/"
    r"(spa/|brand/|package\.json$|pnpm-lock\.yaml$|vite\.config\.ts$|tsconfig\.json$)"
)
UI_GENERATED_CONTRACTS = re.compile(
    r"^crates/wyrd/wyrd-server/wyrd-ui/spa/generated/contracts\.ts$"
)
UI_TOKENS = re.compile(
    r"^(crates/wyrd/wyrd-server/wyrd-ui/brand/|docs/src/styles/wyrd-tokens\.css$)"
)
CODEGEN_SCRIPTS = re.compile(r"^scripts/(gen_ts_types|test_gen_ts_types)\.py$")
BUNDLE_SCRIPTS = re.compile(r"^scripts/build\.sh$")
IMAGE_DEBIAN = re.compile(r"^docker/official/debian/")
IMAGE_ROCKY = re.compile(r"^docker/official/rocky/")
IMAGE_SHARED = re.compile(
    r"^(docker/official/extras/"
    r"|scripts/server/(startup-common|test-startup-(dev|prod|identity))\.sh$"
    r"|\.dockerignore$)"
)
# A docs example (examples/<guide>/) is run by every SDK's journeys, so its
# Card files select both language lanes as well as its program.
PYTHON = re.compile(r"^(sdks/wyrd-sdk-python/|examples/(python/|[^/]+/[^/]+\.(py|ya?ml)$))")
TYPESCRIPT = re.compile(
    r"^(sdks/wyrd-sdk-ts/|examples/(package\.json|tsconfig\.json|(quickstarts/)?[^/]+/[^/]+\.(ts|ya?ml)$))"
)
# The console's Getting started page embeds these files in wyrd-server and offers
# them for download, so they are shipped SPA inputs as well as examples.
QUICKSTART = re.compile(
    r"^(examples/(quickstarts/|setup-check/[^/]+\.ya?ml$)"
    r"|sdks/wyrd-sdk-python/tests/integration/test_quickstarts\.py$)"
)
# Non-package inputs of the environment-owning journeys; package changes reach
# them through the closure.
STORAGE = re.compile(r"^crates/wyrd/wyrd-storage/docker/")
BIFROST_DOC_INPUTS: tuple[str, ...] = (
    "architecture/bifrost-design.md",
    ".agents/skills/wyrd-advise/references/olap-serving.md",
    ".agents/skills/wyrd-advise/references/iceberg.md",
    ".agents/skills/wyrd-advise/references/datafusion.md",
    ".agents/skills/wyrd-advise/references/arrow-analytical-interop.md",
    ".agents/skills/wyrd-advise/references/analytical-operations-reliability.md",
)
# Shipped and documentation inputs owned by the Bifrost capability gate.
# Workspace consumers are resolved before deciding whether verify:bifrost alone
# covers every obligation; Bifrost plus other Rust takes the complete gate.
BIFROST_ONLY = re.compile(
    r"^(architecture/bifrost-design\.md$"
    r"|\.agents/skills/wyrd-advise/references/(olap-serving|iceberg|datafusion|arrow-analytical-interop|analytical-operations-reliability)\.md$"
    r"|crates/vala/bifrost-(storage|ingest|forge|execution|oracle)/(?!tests/)"
    r"|crates/shared/wyrd-client/src/bifrost/"
    r"|crates/vala/vala-sql/src/(queries|row_types)/(forge|oracle|file_list|maintenance|scribe)"
    r"|crates/wyrd/wyrd-testing/src/bifrost/"
    r"|crates/wyrd/wyrd-server-(outbox|bifrost)/(?!tests/)"
    r"|crates/wyrd/wyrd-server-analytics/src/(bifrost|query)/"
    r"|crates/wyrd/wyrd-server/src/grpc/(query|scribe_tail)\.rs$"
    r"|crates/wyrd/wyrd-mcp/src/bifrost/"
    r"|crates/wyrd-spec/src/vala/(api|assignment_authority|error|ids|managed_columns)\.rs$"
    r"|sdks/wyrd-sdk-python/(python/wyrd/bifrost/|tests/typecheck/bifrost_contracts\.py$|tests/integration/(bifrost/|test_query_bifrost\.py$))"
    r"|sdks/wyrd-sdk-ts/wyrd/(tests/unit/bifrost-query\.test\.ts$|tests/integration/query-bifrost\.test\.ts$))"
)
# Trees whose every file must be owned by a workspace package.
PACKAGE_TREES = re.compile(
    r"^(crates/|sdks/[^/]+/(src|native|native-testing)/|examples/)"
)

# Packages outside the four Rust families; each has a dedicated owning lane.
LANGUAGE_PACKAGES = {
    "wyrd-sdk-python",
    "wyrd-sdk-ts",
    "wyrd-sdk-ts-testing",
    "wyrd-rust-examples",
}
# Packages whose ignored Bifrost journeys test:bifrost:gate runs.
BIFROST_JOURNEY = {"bifrost-oracle", "wyrd-client", "wyrd-testing", "wyrd-mcp"}
# Packages whose ignored gateway journeys test:gateway:gate runs.
GATEWAY_JOURNEY = {"wyrd-testing", "wyrd-cli", "wyrd-mcp", "wyrd-ai"}
# Packages whose real-Vault Transit check test:kms:vault runs.
KMS_VAULT = {"wyrd-kms", "wyrd-vault"}
STORAGE_PACKAGES = {"wyrd-storage", "wyrd-server", "wyrd-sql"}
# The identity journeys drive the server, the CLI, and every SDK's saved login.
IDENTITY_PACKAGES = {
    "wyrd-auth",
    "wyrd-auth-issue",
    "wyrd-auth-oidc",
    "wyrd-auth-verify",
    "wyrd-client",
    "wyrd-server",
    "wyrd-testing",
    "wyrd-cli",
    "wyrd-ai",
    "wyrd-sdk-python",
    "wyrd-sdk-ts",
    "wyrd-sdk-ts-testing",
}
# Server/auth packages whose changes require the SPA identity browser suite
# alongside the protocol/SDK identity journey. SDK-only changes run
# `test:identity:journey` without indirectly triggering the SPA identity suite.
SPA_IDENTITY_PACKAGES = {
    "wyrd-auth",
    "wyrd-auth-issue",
    "wyrd-auth-oidc",
    "wyrd-auth-verify",
    "wyrd-server",
    "wyrd-testing",
}
CODEGEN_PACKAGES = {"wyrd-spec", "wyrd-client", "wyrd-sdk-python"}
RUST_CLIENT_PACKAGES = {"wyrd-client", "wyrd-ai"}
# The Rust SDK package whose story journeys test:rust-sdk:journey runs.
RUST_SDK_JOURNEY = {"wyrd-ai"}
EXAMPLE_PACKAGES = {"wyrd-rust-examples", "wyrd-cli"}
# Packages referenced directly in selector rules and plan construction.
EXPLICIT_NAMED_PACKAGES = {
    "wyrd-cli",
    "wyrd-server",
    "wyrd-spec",
    "wyrd-testing",
    "wyrd-sdk-python",
    "wyrd-sdk-ts",
    "wyrd-sdk-ts-testing",
    "wyrd-rust-examples",
}


@dataclass(frozen=True)
class CargoTargetRef:
    """Declared Cargo package target validated against locked cargo metadata."""

    package: str
    target: str
    target_root: str
    required_features: tuple[str, ...] = ()


@dataclass(frozen=True)
class ExplicitRouteRule:
    """Reviewed test-only or shared-fixture route with explicit lane ownership."""

    name: str
    kind: str  # "test" or "fixture"
    paths: tuple[str, ...]
    targets: tuple[CargoTargetRef, ...] = ()
    lanes: tuple[str, ...] = ()
    flags: tuple[str, ...] = ()
    rust_packages: tuple[str, ...] = ()
    bifrost_only: bool = False
    rust_checks: bool = False

    def matches(self, path: str) -> bool:
        """Return whether `path` is explicitly listed by this reviewed rule."""
        return path in self.paths


_WT = "crates/wyrd/wyrd-testing/tests"
_IMG_FLAGS = ("package_server", "package_server_debian", "package_server_rocky")

# Explicitly reviewed test-only and shared-fixture routes. Unlisted Rust test
# paths, unknown fixtures, and ambiguous or deleted inputs fail closed to the
# full gate rather than inheriting narrowing from a directory prefix.
EXPLICIT_ROUTE_RULES: tuple[ExplicitRouteRule, ...] = (
    ExplicitRouteRule(
        "server_registry pg_analytics test",
        "test",
        (f"{_WT}/server_registry/pg_analytics.rs",),
        targets=(CargoTargetRef("wyrd-testing", "server_registry", f"{_WT}/server_registry/main.rs"),),
        lanes=("test:wyrd",),
        rust_packages=("wyrd-testing",),
        rust_checks=True,
    ),
    ExplicitRouteRule(
        "server_platform identity_ui_e2e test",
        "test",
        (f"{_WT}/server_platform/identity_ui_e2e.rs",),
        targets=(CargoTargetRef("wyrd-testing", "server_platform", f"{_WT}/server_platform/main.rs"),),
        lanes=("test:wyrd", "test:board:ui", "test:identity:ui"),
        flags=_IMG_FLAGS,
        rust_packages=("wyrd-testing",),
        rust_checks=True,
    ),
    ExplicitRouteRule(
        "server_registry storage_e2e test",
        "test",
        (f"{_WT}/server_registry/storage_e2e.rs",),
        targets=(
            CargoTargetRef(
                "wyrd-testing", "server_registry", f"{_WT}/server_registry/main.rs", ("storage-emulator",)
            ),
        ),
        lanes=("test:storage:matrix",),
        flags=("storage",),
        rust_checks=True,
    ),
    ExplicitRouteRule(
        "server_transport startup_image_journey test",
        "test",
        (f"{_WT}/server_transport/startup_image_journey.rs",),
        targets=(CargoTargetRef("wyrd-testing", "server_transport", f"{_WT}/server_transport/main.rs"),),
        flags=_IMG_FLAGS,
        rust_checks=True,
    ),
    ExplicitRouteRule(
        "bifrost scribe write_read test",
        "test",
        (f"{_WT}/bifrost/scribe/write_read.rs",),
        targets=(CargoTargetRef("wyrd-testing", "scribe", f"{_WT}/bifrost/scribe/main.rs"),),
        lanes=("verify:bifrost",),
        bifrost_only=True,
    ),
    ExplicitRouteRule(
        "bifrost server_transport smoke tests",
        "test",
        (
            f"{_WT}/server_transport/pg_bifrost_bulk_load_journeys.rs",
            f"{_WT}/server_transport/pg_grpc_ingest_smoke.rs",
            f"{_WT}/server_transport/pg_grpc_smoke.rs",
            f"{_WT}/server_transport/pg_merge_http_protected.rs",
            f"{_WT}/server_transport/pg_router_smoke.rs",
            f"{_WT}/server_transport/pg_router_smoke/forge_passes.rs",
        ),
        targets=(CargoTargetRef("wyrd-testing", "server_transport", f"{_WT}/server_transport/main.rs"),),
        lanes=("verify:bifrost",),
        bifrost_only=True,
    ),
    ExplicitRouteRule(
        "identity provider fixtures",
        "fixture",
        (
            "tests/fixtures/identity/keycloak-realm.json",
            "tests/fixtures/identity/keycloak-realm-2.json",
            "tests/fixtures/identity/dex-config.yaml",
            "scripts/identity/with-identity-providers.sh",
        ),
        lanes=("test:identity:journey", "test:identity:ui", "test:board:ui"),
        flags=("identity", *_IMG_FLAGS),
    ),
    ExplicitRouteRule(
        "connect-github guide fixture",
        "fixture",
        ("docs/src/content/docs/operate/connect-github.mdx",),
        targets=(
            CargoTargetRef("wyrd-cli", "cli", "crates/wyrd/wyrd-cli/tests/cli.rs"),
            CargoTargetRef("wyrd-server", "wyrd_server", "crates/wyrd/wyrd-server/src/lib.rs"),
        ),
        lanes=("test:wyrd",),
        flags=("docs",),
        rust_packages=("wyrd-cli", "wyrd-server"),
        rust_checks=True,
    ),
    ExplicitRouteRule(
        "pre_tenant_mount_operations fixture",
        "fixture",
        (f"{_WT}/server_transport/pre_tenant_mount_operations.txt",),
        targets=(CargoTargetRef("wyrd-testing", "server_transport", f"{_WT}/server_transport/main.rs"),),
        lanes=("test:wyrd",),
        rust_packages=("wyrd-testing",),
        rust_checks=True,
    ),
)

DECLARED_PACKAGE_SETS: dict[str, set[str]] = {
    "LANGUAGE_PACKAGES": LANGUAGE_PACKAGES,
    "BIFROST_JOURNEY": BIFROST_JOURNEY,
    "GATEWAY_JOURNEY": GATEWAY_JOURNEY,
    "KMS_VAULT": KMS_VAULT,
    "STORAGE_PACKAGES": STORAGE_PACKAGES,
    "IDENTITY_PACKAGES": IDENTITY_PACKAGES,
    "SPA_IDENTITY_PACKAGES": SPA_IDENTITY_PACKAGES,
    "CODEGEN_PACKAGES": CODEGEN_PACKAGES,
    "RUST_CLIENT_PACKAGES": RUST_CLIENT_PACKAGES,
    "RUST_SDK_JOURNEY": RUST_SDK_JOURNEY,
    "EXAMPLE_PACKAGES": EXAMPLE_PACKAGES,
    "EXPLICIT_NAMED_PACKAGES": EXPLICIT_NAMED_PACKAGES,
}
DECLARED_PACKAGE_FEATURES: tuple[tuple[str, str], ...] = (
    ("bifrost-oracle", "test-support"),
    ("bifrost-oracle", "bench-support"),
    ("wyrd-server", "test-support"),
    ("wyrd-testing", "storage-emulator"),
)
DECLARED_MISE_LANES: tuple[str, ...] = (
    "check", "check:deps", "check:examples", "codegen:check", "docs:check", "ui:check",
    "verify:bifrost", "test:wyrd", "test:skald", "test:vala", "test:shared",
    "test:bifrost:gate", "test:gateway:gate", "test:kms:vault", "test:rust-sdk:journey",
    "test:local-dev:journey", "test:quickstarts", "test:examples", "test:storage:matrix",
    "test:identity:journey", "test:identity:ui", "test:board:ui",
    "test:identity:ui:container", "test:server:startup", "test:wyrd-sdk", "test:wyrd-client",
    "py:format:check", "py:lints", "py:typecheck", "py:test:unit", "py:test:tensorflow",
    "py:test:integration", "examples:python:datacard", "ts:napi:check", "ts:format:check",
    "ts:lints", "ts:typecheck", "ts:test:unit", "ts:test:integration",
)
OUTPUT_FLAGS: tuple[str, ...] = (
    "docs", "ui", "python", "typescript", "rust_client", "storage", "identity",
    *_IMG_FLAGS,
)
WORKFLOW_OUTPUT_KEYS: frozenset[str] = frozenset({
    "any", "full_gate", "full_gate_reason", "bifrost_only", "changed_packages",
    "rust_packages", "ci_lanes", "ci_jobs", "event_name", "change_base", "change_head",
    "tested_sha", "rust_client_matrix", "typescript_matrix", "python_matrix",
    "image_debian_matrix", "ci_plan", *OUTPUT_FLAGS,
})
# Each Rust test family is a directory tree; scripts/run-family-tests.sh
# uses the same prefixes.
FAMILY_DIRS = (
    ("crates/wyrd/", "wyrd"),
    ("crates/wyrd-spec/", "wyrd"),
    ("crates/skald/", "skald"),
    ("crates/vala/", "vala"),
    ("crates/shared/", "shared"),
    ("sdks/wyrd-sdk-rust/", "shared"),
)


def read_families(workspace):
    """Map each package to the Rust test family that owns its directory."""
    return {
        name: family
        for directory, name in workspace.dirs
        for prefix, family in FAMILY_DIRS
        if directory.startswith(prefix)
    }


# Gate shards whose builds differ from the shared Rust test graph keep their own
# cache: Clippy's check-only artifacts and TypeScript's napi --target tree.
SHARD_CACHE = {"gate:checks": "clippy", "gate:typescript": "napi"}


def gate_shards(root, *, tasks=None):
    """Return each `gate:*` shard and its lanes, in mise.toml's gate order."""
    if tasks is None:
        with open(os.path.join(root, "mise.toml"), "rb") as manifest:
            tasks = tomllib.load(manifest)["tasks"]
    return {shard: tasks[shard]["depends"] for shard in tasks["gate"]["depends"]}


def plan_jobs(groups):
    """Return the ci matrix for (shard, name, lanes) groups in gate order.

    Every group runs as its own parallel job on GitHub-hosted ubuntu-24.04. The
    first job of each cache saves it.
    """
    jobs = [
        {
            "name": name,
            "lanes": " ".join(lanes),
            "cache": SHARD_CACHE.get(shard, "test"),
        }
        for shard, name, lanes in groups
    ]
    for cache in dict.fromkeys(job["cache"] for job in jobs):
        next(job for job in jobs if job["cache"] == cache)["save"] = True
    return jobs


def gate_jobs(root, *, shards=None):
    """Return the complete gate's ci matrix: each `gate:*` shard as one lane."""
    resolved = gate_shards(root) if shards is None else shards
    return plan_jobs([(shard, shard, [shard]) for shard in resolved])


def ci_jobs(sel, outputs, root, *, shards=None):
    """Return the ci matrix for a change that does not take the complete gate.

    Selected lanes run in parallel jobs grouped as the gate shards group them,
    so a partial run never takes longer than the complete gate. A job is named
    after its shard without the `gate:` prefix and runs only its selected
    lanes; a lane no shard lists runs as its own job.
    """
    if outputs.get("bifrost_only"):
        return plan_jobs([("verify:bifrost", "bifrost", ["verify:bifrost"])])
    lanes = list(sel.lanes)
    if sel.flags.get("identity") and "test:identity:journey" not in lanes:
        lanes.append("test:identity:journey")
    if sel.flags.get("storage") and "test:storage:matrix" not in lanes:
        lanes.append("test:storage:matrix")
    if lanes or sel.flags.get("rust_checks"):
        lanes = [
            "check",
            "check:deps",
            *[lane for lane in lanes if lane not in ("check", "check:deps")],
        ]
    resolved = gate_shards(root) if shards is None else shards
    groups = []
    for shard, members in resolved.items():
        chosen = [lane for lane in members if lane in lanes]
        if chosen:
            groups.append((shard, shard.removeprefix("gate:"), chosen))
        lanes = [lane for lane in lanes if lane not in members]
    groups.extend((lane, lane, [lane]) for lane in lanes)
    return plan_jobs(groups)


class AmbiguousOwnershipError(ValueError):
    """Raised when multiple workspace packages claim the same path."""


def read_metadata(root):
    """Load the workspace graph without resolving registry dependencies."""
    override = os.environ.get("WYRD_CARGO_METADATA")
    if override:
        with open(override, encoding="utf-8") as handle:
            return json.load(handle)
    raw = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1", "--locked"],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    return json.loads(raw)


class Workspace:
    """The workspace packages, their directories, and reverse dependency edges."""

    def __init__(self, metadata):
        root = metadata["workspace_root"].rstrip("/") + "/"
        members = set(metadata["workspace_members"])
        packages = [p for p in metadata["packages"] if p["id"] in members]
        names = {p["name"] for p in packages}
        self.dirs = sorted(
            (
                (
                    (
                        os.path.dirname(p["manifest_path"]).removeprefix(root) + "/"
                        if os.path.dirname(p["manifest_path"]) != root.rstrip("/")
                        else ""
                    ),
                    p["name"],
                )
                for p in packages
            ),
            key=lambda item: len(item[0]),
            reverse=True,
        )
        # consumers[dep] = [(consumer, kind)]; kind is None for normal edges.
        self.consumers = {name: [] for name in names}
        for package in packages:
            for dep in package["dependencies"]:
                if dep["name"] in names and dep["name"] != package["name"]:
                    self.consumers[dep["name"]].append(
                        (package["name"], dep.get("kind"))
                    )

    def owner_with_dir(self, path: str) -> tuple[str | None, str | None]:
        """Return (directory, package) owning `path`, failing closed on overlap."""
        matches = [
            (directory, name)
            for directory, name in self.dirs
            if path.startswith(directory)
        ]
        if len(matches) > 1:
            owners = ", ".join(sorted(name for _, name in matches))
            raise AmbiguousOwnershipError(
                f"ambiguous package ownership for {path}: {owners}"
            )
        return matches[0] if matches else (None, None)

    def owner(self, path: str) -> str | None:
        """Return the sole workspace package owning `path`, or None."""
        return self.owner_with_dir(path)[1]

    def closure(self, changed):
        """Return {package: reason} for the changed packages and their consumers.

        The second result holds only the packages whose shipped bytes can
        change (normal and build edges), which drives release packaging.
        """
        reasons = {name: "changed" for name in changed}
        queue = deque(changed)
        while queue:
            dep = queue.popleft()
            for consumer, kind in self.consumers[dep]:
                if kind == "dev" or consumer in reasons:
                    continue
                reasons[consumer] = f"depends on {dep}"
                queue.append(consumer)
        shipped = set(reasons)
        for dep in shipped:
            for consumer, kind in self.consumers[dep]:
                if kind == "dev" and consumer not in reasons:
                    reasons[consumer] = f"tests depend on {dep}"
        return reasons, shipped


class Selection:
    """Accumulates selected lanes, flags, and the reason for each."""

    def __init__(self):
        self.lanes = []
        self.flags = {}
        self.notes = []
        self.full_gate_reason = ""
        self.family_packages = {}

    def lane(self, name, reason):
        if name not in self.lanes:
            self.lanes.append(name)
            self.notes.append(f"lane {name}: {reason}")

    def flag(self, name, reason):
        if not self.flags.get(name):
            self.flags[name] = True
            self.notes.append(f"{name}: {reason}")

    def full_gate(self, reason):
        if not self.full_gate_reason:
            self.full_gate_reason = reason
            self.notes.append(f"full gate: {reason}")


def _has_positive_non_package_owner(path: str) -> bool:
    """Return whether a non-package path has a positive CI owner."""
    return bool(
        GLOBAL.match(path)
        or DOCS.match(path)
        or UI.match(path)
        or CODEGEN_SCRIPTS.match(path)
        or BUNDLE_SCRIPTS.match(path)
        or IMAGE_DEBIAN.match(path)
        or IMAGE_ROCKY.match(path)
        or IMAGE_SHARED.match(path)
        or PYTHON.match(path)
        or TYPESCRIPT.match(path)
        or STORAGE.match(path)
        or BIFROST_ONLY.match(path)
    )


def select(
    paths: list[str],
    root: str,
    *,
    metadata: dict[str, Any] | None = None,
    workspace: Workspace | None = None,
) -> tuple[Selection, dict[str, str]]:
    """Classify paths and return (selection, outputs)."""
    sel = Selection()
    outputs = {"changed_packages": "", "rust_packages": ""}

    if not paths:
        return sel, outputs
    for path in paths:
        if GLOBAL.match(path):
            sel.full_gate(f"global input {path}")

    try:
        resolved_workspace = (
            workspace
            if workspace is not None
            else Workspace(read_metadata(root) if metadata is None else metadata)
        )
        families = read_families(resolved_workspace)
        by_family: dict[str, list[str]] = {}
        for pkg, family in sorted(families.items()):
            by_family.setdefault(family, []).append(pkg)
        sel.family_packages = {family: tuple(pkgs) for family, pkgs in by_family.items()}
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError) as error:
        sel.full_gate(f"cannot read the workspace graph: {error}")
        return sel, outputs

    closure_changed: dict[str, str] = {}
    changed_packages: set[str] = set()
    direct_rust_packages: set[str] = set()
    bifrost_paths: list[str] = []
    other_rust_paths: list[str] = []
    product_paths: list[str] = []

    for path in paths:
        if not path or _has_unsafe_path_chars(path):
            sel.full_gate(f"unsafe changed path {_display_path(path)}")
            product_paths.append(path)
            continue

        if UI.match(path):
            pkg_dir, package = None, None
        else:
            try:
                pkg_dir, package = resolved_workspace.owner_with_dir(path)
            except AmbiguousOwnershipError as error:
                sel.full_gate(str(error))
                product_paths.append(path)
                continue

        if package is None and PACKAGE_TREES.match(path) and not UI.match(path):
            sel.full_gate(f"{path} is not owned by a workspace package")
            product_paths.append(path)
            continue

        matched_rules = [rule for rule in EXPLICIT_ROUTE_RULES if rule.matches(path)]
        if len(matched_rules) > 1:
            names = ", ".join(rule.name for rule in matched_rules)
            sel.full_gate(f"ambiguous explicit route for {path}: {names}")
            product_paths.append(path)
            continue
        if len(matched_rules) == 1:
            product_paths.append(path)
            rule = matched_rules[0]
            if package is not None and rule.targets:
                declared_owners = {target_ref.package for target_ref in rule.targets}
                if package not in declared_owners:
                    sel.full_gate(
                        f"explicit route '{rule.name}' for {path} does not match workspace owner {package}"
                    )
                    continue
            if not (Path(root) / path).is_file():
                sel.full_gate(
                    f"deleted {rule.kind} input {path} cannot narrow without proven ownership"
                )
                continue
            for lane in rule.lanes:
                sel.lane(lane, f"{rule.name} ({path})")
            for flag in rule.flags:
                sel.flag(flag, f"{rule.name} ({path})")
            if rule.rust_checks:
                sel.flag("rust_checks", f"{rule.name} ({path})")
            direct_rust_packages.update(rule.rust_packages)
            if rule.kind == "test":
                for target_ref in rule.targets:
                    changed_packages.add(target_ref.package)
            if rule.bifrost_only:
                bifrost_paths.append(path)
            elif rule.kind == "test":
                other_rust_paths.append(path)
            continue

        if package is not None:
            product_paths.append(path)
            rel_in_pkg = path.removeprefix(pkg_dir or "")
            if rel_in_pkg.startswith("tests/") and not (
                PYTHON.match(path) or TYPESCRIPT.match(path)
            ):
                sel.full_gate(f"unclassified test path {path}")
                continue
            closure_changed.setdefault(package, path)
            changed_packages.add(package)
            if BIFROST_ONLY.match(path):
                bifrost_paths.append(path)
            else:
                other_rust_paths.append(path)
        elif _has_positive_non_package_owner(path):
            product_paths.append(path)
            if BIFROST_ONLY.match(path):
                bifrost_paths.append(path)
        elif NEUTRAL.match(path):
            sel.notes.append(f"neutral: {path}")
        else:
            product_paths.append(path)
            sel.full_gate(f"unclassified path {path}")

    if bifrost_paths and other_rust_paths:
        sel.full_gate(
            f"mixed Bifrost ({bifrost_paths[0]}) and other Rust ({other_rust_paths[0]})"
        )

    for path in product_paths:
        if DOCS.match(path):
            sel.flag("docs", f"docs input {path}")
        if UI.match(path):
            sel.flag("ui", f"UI input {path}")
            sel.lane("test:board:ui", f"browser board suite covers {path}")
            sel.lane("test:identity:ui", f"browser identity suite covers {path}")
        if QUICKSTART.match(path):
            sel.lane("test:quickstarts", f"published quickstart input {path}")
        if QUICKSTART.match(path) and path.startswith("examples/"):
            sel.flag("ui", f"Getting started embeds {path}")
            sel.lane("test:board:ui", f"Getting started embeds {path}")
        if UI_SHIPPED.match(path) or (QUICKSTART.match(path) and path.startswith("examples/")):
            sel.flag("package_server", f"embedded SPA input {path}")
            sel.flag("package_server_debian", f"embedded SPA input {path}")
            sel.flag("package_server_rocky", f"embedded SPA input {path}")
        if UI_GENERATED_CONTRACTS.match(path) or UI_TOKENS.match(path):
            sel.lane("codegen:check", f"generated UI contract/token input {path}")
        if CODEGEN_SCRIPTS.match(path):
            sel.lane("codegen:check", f"contract generator input {path}")
            sel.flag("docs", f"contract generator input {path}")
            sel.flag("typescript", f"contract generator input {path}")
            sel.lane("ts:napi:check", f"contract generator input {path}")
            sel.lane("ts:test:integration", f"contract generator input {path}")
            sel.flag("ui", f"contract generator input {path}")
            sel.lane("test:board:ui", f"contract generator input {path}")
            sel.lane("test:identity:ui", f"contract generator input {path}")
            sel.flag("package_server", f"contract generator input {path}")
            sel.flag("package_server_debian", f"contract generator input {path}")
            sel.flag("package_server_rocky", f"contract generator input {path}")
        if BUNDLE_SCRIPTS.match(path):
            closure_changed.setdefault("wyrd-cli", path)
            closure_changed.setdefault("wyrd-server", path)
            changed_packages.update(("wyrd-cli", "wyrd-server"))
            sel.lane("test:wyrd", f"server bundle script {path}")
            sel.lane("test:local-dev:journey", f"server bundle script {path}")
            sel.flag("package_server", f"server bundle script {path}")
            sel.flag("package_server_debian", f"server bundle script {path}")
            sel.flag("package_server_rocky", f"server bundle script {path}")
        if IMAGE_DEBIAN.match(path):
            sel.flag("package_server", f"Debian image input {path}")
            sel.flag("package_server_debian", f"Debian image input {path}")
        if IMAGE_ROCKY.match(path):
            sel.flag("package_server", f"Rocky image input {path}")
            sel.flag("package_server_rocky", f"Rocky image input {path}")
        if IMAGE_SHARED.match(path):
            sel.flag("package_server", f"shared image/startup input {path}")
            sel.flag("package_server_debian", f"shared image/startup input {path}")
            sel.flag("package_server_rocky", f"shared image/startup input {path}")
        if STORAGE.match(path):
            sel.flag("storage", f"storage journey input {path}")
            sel.lane("test:storage:matrix", f"storage journey input {path}")

    affected, shipped = resolved_workspace.closure(closure_changed)
    all_rust_packages = set(affected) | direct_rust_packages
    outputs["changed_packages"] = " ".join(sorted(changed_packages | set(closure_changed)))
    outputs["rust_packages"] = " ".join(sorted(all_rust_packages))
    for package, reason in sorted(affected.items()):
        sel.notes.append(
            f"package {package}: {reason}"
            + (f" ({closure_changed[package]})" if package in closure_changed else "")
        )
    for package in sorted(direct_rust_packages - set(affected)):
        sel.notes.append(f"package {package}: explicit test/fixture owner")

    for package in sorted(affected):
        family = families.get(package)
        if family:
            sel.lane(f"test:{family}", f"tests {package}")
        elif package not in LANGUAGE_PACKAGES:
            sel.full_gate(f"{package} has no owning test lane")

    python = [p for p in product_paths if PYTHON.match(p)]
    typescript = [p for p in product_paths if TYPESCRIPT.match(p)]
    if "wyrd-sdk-python" in affected or python:
        why = (
            "wyrd-sdk-python is affected"
            if "wyrd-sdk-python" in affected
            else f"Python input {python[0]}"
        )
        sel.flag("python", why)
        sel.lane("py:test:integration", why)
    if affected.keys() & {"wyrd-sdk-ts", "wyrd-sdk-ts-testing"} or typescript:
        why = (
            "the TypeScript addon is affected"
            if not typescript
            else f"TypeScript input {typescript[0]}"
        )
        sel.flag("typescript", why)
        sel.lane("ts:napi:check", why)
        sel.lane("ts:test:integration", why)
        sel.flag("identity", why)
    if typescript:
        sel.lane("ts:format:check", why)
        sel.lane("ts:lints", why)
    if hits := sorted(shipped & CODEGEN_PACKAGES) or typescript:
        sel.lane("codegen:check", f"generated contracts derive from {hits[0]}")
    if "wyrd-spec" in shipped:
        sel.flag("ui", "SPA browser contracts derive from wyrd-spec")
        sel.lane("test:board:ui", "SPA browser contracts derive from wyrd-spec")
        sel.lane("test:identity:ui", "SPA browser contracts derive from wyrd-spec")
    if "wyrd-cli" in affected:
        sel.lane("test:local-dev:journey", "wyrd-cli owns local-dev and installer flows")
        sel.lane("test:quickstarts", "the published quickstarts sign in with wyrd-cli")
    if "wyrd-cli" in shipped:
        sel.flag("package_server", "wyrd-cli owns server bundle verification")
        sel.flag("package_server_debian", "wyrd-cli owns server bundle verification")
        sel.flag("package_server_rocky", "wyrd-cli owns server bundle verification")
    if bifrost_paths:
        # verify:bifrost covers every test:bifrost:gate journey, so never duplicate it.
        sel.lane("verify:bifrost", f"Bifrost input {bifrost_paths[0]}")
    elif hits := sorted(affected.keys() & BIFROST_JOURNEY):
        sel.lane("test:bifrost:gate", f"Bifrost journeys exercise {hits[0]}")
    if hits := sorted(affected.keys() & GATEWAY_JOURNEY):
        sel.lane("test:gateway:gate", f"gateway journeys exercise {hits[0]}")
    if hits := sorted(affected.keys() & KMS_VAULT):
        sel.lane("test:kms:vault", f"the Vault Transit check exercises {hits[0]}")
    if hits := sorted(affected.keys() & RUST_SDK_JOURNEY):
        sel.lane("test:rust-sdk:journey", f"story journeys exercise {hits[0]}")
    if hits := sorted(affected.keys() & EXAMPLE_PACKAGES):
        sel.lane("check:examples", f"examples build {hits[0]}")
    if "wyrd-rust-examples" in affected:
        sel.lane("test:examples", "the docs examples' Rust journeys run wyrd-rust-examples")
    if hits := sorted(affected.keys() & RUST_CLIENT_PACKAGES):
        sel.flag("rust_client", f"{hits[0]} is affected")
    if hits := sorted(affected.keys() & STORAGE_PACKAGES):
        sel.flag("storage", f"{hits[0]} is on the storage server boundary")
    if hits := sorted(affected.keys() & IDENTITY_PACKAGES):
        sel.flag("identity", f"{hits[0]} is on the identity server boundary")
    if hits := sorted(affected.keys() & SPA_IDENTITY_PACKAGES):
        sel.lane("test:identity:ui", f"{hits[0]} is on the SPA identity boundary")

    if "wyrd-server" in shipped:
        sel.flag("package_server", "the server binary is affected")
        sel.flag("package_server_debian", "the server binary is affected")
        sel.flag("package_server_rocky", "the server binary is affected")

    if (
        bifrost_paths
        and not sel.full_gate_reason
        and not closure_changed
        and not sel.flags
        and sel.lanes == ["verify:bifrost"]
    ):
        sel.notes.append(
            "bifrost_only: verify:bifrost covers every obligation for this change"
        )
        outputs["bifrost_only"] = "true"
    return sel, outputs


def validate_declarations(
    metadata: Mapping[str, Any],
    tasks: Mapping[str, Any],
    workflows: Mapping[str, Mapping[str, Any]],
    root: str | Path,
    *,
    package_sets: Mapping[str, set[str]] = DECLARED_PACKAGE_SETS,
    explicit_rules: Sequence[ExplicitRouteRule] = EXPLICIT_ROUTE_RULES,
    bifrost_doc_inputs: Sequence[str] = BIFROST_DOC_INPUTS,
    bifrost_only_pattern: re.Pattern[str] = BIFROST_ONLY,
    declared_features: Sequence[tuple[str, str]] = DECLARED_PACKAGE_FEATURES,
    declared_lanes: Sequence[str] = DECLARED_MISE_LANES,
    output_keys: frozenset[str] = WORKFLOW_OUTPUT_KEYS,
    workflow_roles: Sequence[str] = WORKFLOW_ROLES,
) -> list[str]:
    """Validate selector-owned package sets, Cargo targets, features, lanes, and workflows."""
    errors: list[str] = []
    repo_root = Path(root)
    ws_root = str(metadata["workspace_root"]).rstrip("/") + "/"
    members = set(metadata["workspace_members"])
    packages = {pkg["name"]: pkg for pkg in metadata["packages"] if pkg["id"] in members}

    for rel_path in bifrost_doc_inputs:
        if not (repo_root / rel_path).is_file():
            errors.append(f"owned Bifrost doc input '{rel_path}' does not exist")
        if not bifrost_only_pattern.match(rel_path):
            errors.append(f"owned Bifrost doc input '{rel_path}' is not matched by BIFROST_ONLY")

    for set_name, pkg_names in package_sets.items():
        for pkg_name in sorted(pkg_names):
            if pkg_name not in packages:
                errors.append(f"stale or unknown workspace package '{pkg_name}' in {set_name}")

    for pkg_name, feat in declared_features:
        pkg = packages.get(pkg_name)
        if pkg is None:
            errors.append(f"declared feature '{pkg_name}/{feat}' references unknown package '{pkg_name}'")
        elif feat not in pkg.get("features", {}):
            errors.append(f"declared required feature '{feat}' is unavailable on package '{pkg_name}'")

    for rule in explicit_rules:
        for rel_path in rule.paths:
            if not (repo_root / rel_path).is_file():
                errors.append(f"explicit route '{rule.name}' references missing path '{rel_path}'")
        for pkg_name in rule.rust_packages:
            if pkg_name not in packages:
                errors.append(f"explicit route '{rule.name}' references unknown package '{pkg_name}'")
        for lane in rule.lanes:
            if lane not in tasks:
                errors.append(f"explicit route '{rule.name}' references unresolved mise lane '{lane}'")
        for tref in rule.targets:
            pkg = packages.get(tref.package)
            if pkg is None:
                errors.append(f"explicit route '{rule.name}' target '{tref.target}' references unknown package '{tref.package}'")
                continue
            pkg_targets = {t["name"]: t for t in pkg.get("targets", ())}
            target_meta = pkg_targets.get(tref.target)
            if target_meta is None:
                errors.append(f"explicit route '{rule.name}' references missing Cargo target '{tref.package}::{tref.target}'")
            else:
                meta_root = str(target_meta["src_path"]).removeprefix(ws_root)
                if meta_root != tref.target_root:
                    errors.append(
                        f"explicit route '{rule.name}' target '{tref.package}::{tref.target}' root mismatch: "
                        f"declared '{tref.target_root}', metadata has '{meta_root}'"
                    )
                for meta_feat in target_meta.get("required-features", ()):
                    if meta_feat not in tref.required_features:
                        errors.append(
                            f"explicit route '{rule.name}' target '{tref.package}::{tref.target}' "
                            f"requires Cargo feature '{meta_feat}' not declared in selector"
                        )
            if not (repo_root / tref.target_root).is_file():
                errors.append(f"explicit route '{rule.name}' target root '{tref.target_root}' does not exist")
            for feat in tref.required_features:
                if feat not in pkg.get("features", {}):
                    errors.append(f"explicit route '{rule.name}' requires unavailable feature '{feat}' on '{tref.package}'")

    for lane in declared_lanes:
        if lane not in tasks:
            errors.append(f"unresolved mise lane '{lane}' declared by selector")
    if "gate" not in tasks:
        errors.append("unresolved mise task 'gate'")
    else:
        for shard in tasks["gate"].get("depends", ()):
            if shard not in tasks:
                errors.append(f"unresolved gate shard '{shard}' in mise.toml")
            else:
                for member in tasks[shard].get("depends", ()):
                    if member not in tasks:
                        errors.append(
                            f"unresolved gate shard member lane '{member}' referenced by '{shard}' in mise.toml"
                        )

    lints_wf = workflows.get("lints-test.yml")
    if not isinstance(lints_wf, Mapping) or "jobs" not in lints_wf:
        errors.append("workflow consumer 'lints-test.yml' is missing or has no jobs")
    else:
        jobs = lints_wf["jobs"]
        for role in workflow_roles:
            if role not in jobs:
                errors.append(f"workflow consumer 'lints-test.yml' is missing planned role job '{role}'")
        changes_outputs = jobs.get("changes", {}).get("outputs") or {}
        for out_key, out_expr in sorted(changes_outputs.items()):
            if out_key not in output_keys:
                errors.append(f"workflow 'lints-test.yml' declares changes output '{out_key}' not emitted by select-ci.py")
            for step_out in sorted(set(re.findall(r"steps\.filter\.outputs\.([A-Za-z0-9_]+)", str(out_expr)))):
                if step_out not in output_keys:
                    errors.append(
                        f"workflow 'lints-test.yml' changes output '{out_key}' maps "
                        f"steps.filter.outputs.{step_out} not emitted by select-ci.py"
                    )
        for ref in sorted(set(re.findall(r"needs\.changes\.outputs\.([A-Za-z0-9_]+)", json.dumps(jobs)))):
            if ref not in changes_outputs:
                errors.append(f"workflow 'lints-test.yml' references undeclared changes output '{ref}'")
            if ref not in output_keys:
                errors.append(f"workflow 'lints-test.yml' consumes output '{ref}' not emitted by select-ci.py")

    nightly_wf = workflows.get("nightly.yml")
    if not isinstance(nightly_wf, Mapping) or "jobs" not in nightly_wf:
        errors.append("workflow consumer 'nightly.yml' is missing or has no jobs")
    else:
        nightly_text = json.dumps(nightly_wf["jobs"])
        if "select-ci.py --gate" not in nightly_text:
            errors.append("workflow 'nightly.yml' does not invoke 'select-ci.py --gate'")
        if "outputs.ci_jobs" not in nightly_text:
            errors.append("workflow 'nightly.yml' does not consume 'ci_jobs' output")

    return errors


def sdk_matrices(
    event: str,
    *,
    full_gate: bool,
    rust_client: bool,
    typescript: bool,
    python: bool,
) -> dict[str, list]:
    """Return direct SDK matrices for the route and event."""
    is_pr = event == "pull_request"
    os_list = ["macos-15"] if full_gate else ["ubuntu-24.04", "macos-15"]
    python_list = (
        [{"os": "macos-15", "python-version": "3.13"}]
        if full_gate
        else [
            {"os": "ubuntu-24.04", "python-version": "3.13"},
            {"os": "macos-15", "python-version": "3.13"},
        ]
    )
    if is_pr:
        python_list.append({"os": "ubuntu-24.04", "python-version": "3.14"})
    return {
        "rust_client": list(os_list) if (full_gate or rust_client) else [],
        "typescript": list(os_list) if (full_gate or typescript) else [],
        "python": python_list if (full_gate or python) else [],
    }


def _parse_optional_int(raw: str | None) -> int | None:
    if not raw:
        return None
    try:
        value = int(raw.strip())
    except ValueError:
        return None
    return value if value >= 1 else None


def _resolve_repo_file(root: str, relative: str) -> Path | None:
    """Locate a repository file under `root`, falling back to this script's repo root."""
    candidate = Path(root) / relative
    if candidate.is_file():
        return candidate
    fallback = Path(__file__).resolve().parents[2] / relative
    return fallback if fallback.is_file() else None


def _load_mise_tasks(root: str) -> dict[str, dict]:
    """Load `[tasks]` from `mise.toml` under `root`."""
    manifest_path = _resolve_repo_file(root, "mise.toml")
    if manifest_path is None:
        return {}
    with manifest_path.open("rb") as manifest:
        return tomllib.load(manifest).get("tasks", {})


def _substitute_shell_vars(
    body: str, *, args: list[str] | None = None, variables: dict[str, str] | None = None
) -> str:
    """Substitute unescaped positional (`$1`, `${1}`, `$@`) and named vars matching POSIX quoting."""
    pos_args = [] if args is None else args
    named = {} if variables is None else variables
    out: list[str] = []
    in_single = False
    in_double = False
    i = 0
    length = len(body)
    while i < length:
        ch = body[i]
        if in_single:
            out.append(ch)
            if ch == "'":
                in_single = False
            i += 1
            continue
        if ch == "\\":
            out.append(ch)
            if i + 1 < length:
                out.append(body[i + 1])
                i += 2
            else:
                i += 1
            continue
        if ch == "'" and not in_double:
            in_single = True
            out.append(ch)
            i += 1
            continue
        if ch == '"':
            if not in_double and args is not None:
                if body[i : i + 4] == '"$@"':
                    out.append(" ".join(shlex.quote(a) for a in pos_args))
                    i += 4
                    continue
                if body[i : i + 6] == '"${@}"':
                    out.append(" ".join(shlex.quote(a) for a in pos_args))
                    i += 6
                    continue
                if body[i : i + 4] == '"$*"':
                    joined = " ".join(pos_args).replace("\\", "\\\\").replace('"', '\\"').replace("$", "\\$")
                    out.append(f'"{joined}"')
                    i += 4
                    continue
                if body[i : i + 6] == '"${*}"':
                    joined = " ".join(pos_args).replace("\\", "\\\\").replace('"', '\\"').replace("$", "\\$")
                    out.append(f'"{joined}"')
                    i += 6
                    continue
            in_double = not in_double
            out.append(ch)
            i += 1
            continue
        if ch == "$":
            if args is not None:
                if body[i : i + 2] in ("$@", "$*") or body[i : i + 4] in ("${@}", "${*}"):
                    step = 4 if body[i + 1 : i + 2] == "{" else 2
                    if in_double:
                        joined = " ".join(pos_args).replace("\\", "\\\\").replace('"', '\\"').replace("$", "\\$")
                        out.append(joined)
                    else:
                        out.append(" ".join(shlex.quote(a) for a in pos_args))
                    i += step
                    continue
                pos_match = re.match(r"\$(?:\{([1-9][0-9]*)\}|([1-9]))", body[i:])
                if pos_match:
                    idx = int(pos_match.group(1) or pos_match.group(2))
                    val = pos_args[idx - 1] if idx <= len(pos_args) else ""
                    if in_double:
                        out.append(val.replace("\\", "\\\\").replace('"', '\\"').replace("$", "\\$"))
                    else:
                        out.append(shlex.quote(val))
                    i += pos_match.end()
                    continue
            if named:
                var_match = re.match(r"\$(?:\{([A-Za-z_][A-Za-z0-9_]*)\}|([A-Za-z_][A-Za-z0-9_]*))", body[i:])
                if var_match:
                    var_name = var_match.group(1) or var_match.group(2)
                    if var_name in named:
                        val = named[var_name]
                        if in_double:
                            out.append(val.replace("\\", "\\\\").replace('"', '\\"').replace("$", "\\$"))
                        else:
                            out.append(shlex.quote(val))
                        i += var_match.end()
                        continue
        out.append(ch)
        i += 1
    return "".join(out)


def _expand_shell_for_loops(script: str) -> str:
    """Expand simple `for var in items; do ... done` loops into concrete iterations."""
    loop_pattern = re.compile(
        r"^[ \t]*for[ \t]+([A-Za-z_][A-Za-z0-9_]*)[ \t]+in[ \t]+(.+?)(?:;[ \t]*do|\n[ \t]*do)[ \t]*\n(.*?)\n[ \t]*done[ \t]*$",
        re.MULTILINE | re.DOTALL,
    )

    def _expand(match: re.Match[str]) -> str:
        var_name, items_raw, body = match.group(1), match.group(2), match.group(3)
        parsed = _tokenize_shell_commands(items_raw)
        items = parsed[0] if parsed else []
        if not items:
            return match.group(0)
        return "\n".join(
            _substitute_shell_vars(body, variables={var_name: item}) for item in items
        )

    return loop_pattern.sub(_expand, script)


def _extract_command_substitutions(text: str) -> list[str]:
    """Return balanced `$(...)` inner shell snippets from unquoted or double-quoted text."""
    subs: list[str] = []
    in_single = False
    in_double = False
    i = 0
    length = len(text)
    while i < length:
        ch = text[i]
        if in_single:
            if ch == "'":
                in_single = False
            i += 1
            continue
        if ch == "\\":
            i += 2
            continue
        if ch == "'" and not in_double:
            in_single = True
            i += 1
            continue
        if ch == '"':
            in_double = not in_double
            i += 1
            continue
        if ch == "$" and i + 1 < length and text[i + 1] == "(":
            depth = 1
            start = i + 2
            j = start
            sub_single = False
            sub_double = False
            while j < length and depth > 0:
                c = text[j]
                if sub_single:
                    if c == "'":
                        sub_single = False
                    j += 1
                    continue
                if c == "\\":
                    j += 2
                    continue
                if c == "'" and not sub_double:
                    sub_single = True
                elif c == '"':
                    sub_double = not sub_double
                elif not sub_double:
                    if c == "(":
                        depth += 1
                    elif c == ")":
                        depth -= 1
                j += 1
            if depth == 0:
                subs.append(text[start : j - 1])
                i = j
                continue
        i += 1
    return subs


def _tokenize_shell_commands(script: str) -> list[list[str]]:
    """Tokenize a shell snippet into commands with quote- and escape-aware operator splitting."""
    cleaned = script.replace("\\\n", "")
    commands: list[list[str]] = []
    cur_cmd: list[str] = []
    buf: list[str] = []
    has_tok = False
    in_single = False
    in_double = False
    i = 0
    length = len(cleaned)

    def flush_tok() -> None:
        nonlocal has_tok
        if has_tok:
            cur_cmd.append("".join(buf))
            buf.clear()
            has_tok = False

    def flush_cmd() -> None:
        flush_tok()
        if cur_cmd:
            commands.append(list(cur_cmd))
            cur_cmd.clear()

    while i < length:
        ch = cleaned[i]
        if in_single:
            if ch == "'":
                in_single = False
            else:
                buf.append(ch)
            i += 1
            continue
        if in_double:
            if ch == '"':
                in_double = False
                i += 1
                continue
            if ch == "\\" and i + 1 < length:
                nxt = cleaned[i + 1]
                if nxt in ('"', "\\", "$", "`"):
                    buf.append(nxt)
                else:
                    buf.append(ch)
                    buf.append(nxt)
                i += 2
                continue
            buf.append(ch)
            i += 1
            continue

        # Unquoted context
        if ch == "\\" and i + 1 < length:
            buf.append(cleaned[i + 1])
            has_tok = True
            i += 2
            continue
        if ch == "'":
            in_single = True
            has_tok = True
            i += 1
            continue
        if ch == '"':
            in_double = True
            has_tok = True
            i += 1
            continue
        if ch == "#" and not has_tok:
            while i < length and cleaned[i] != "\n":
                i += 1
            continue
        if ch in (" ", "\t", "\r"):
            flush_tok()
            i += 1
            continue
        if ch in ("\n", ";", "(", ")"):
            flush_cmd()
            i += 1
            continue
        # Preserve `>&`, `<&`, `2>&1`, `&>`, `&>>` redirection operators without splitting on `&`.
        if ch in (">", "<") and i + 1 < length and cleaned[i + 1] == "&":
            buf.append(ch)
            buf.append("&")
            has_tok = True
            i += 2
            continue
        if ch == "&" and i + 1 < length and cleaned[i + 1] == ">":
            flush_tok()
            if i + 2 < length and cleaned[i + 2] == ">":
                cur_cmd.append("&>>")
                i += 3
            else:
                cur_cmd.append("&>")
                i += 2
            continue
        if ch in ("&", "|"):
            if i + 1 < length and cleaned[i + 1] == ch:
                flush_cmd()
                i += 2
                continue
            flush_cmd()
            i += 1
            continue
        buf.append(ch)
        has_tok = True
        i += 1

    flush_cmd()
    return commands


def _split_shell_commands(
    script: str, *, _functions: dict[str, str] | None = None
) -> list[list[str]]:
    """Split a shell snippet into tokenized commands, unwrapping `bash -lc`, loops, and functions."""
    functions: dict[str, str] = {} if _functions is None else dict(_functions)
    if _functions is None:
        func_pattern = re.compile(
            r"^([A-Za-z_][A-Za-z0-9_]*)\(\)\s*\{\n(.*?)\n\}\s*$",
            re.MULTILINE | re.DOTALL,
        )

        def _collect(match: re.Match[str]) -> str:
            name, body = match.group(1), match.group(2)
            if re.search(r"\$[1-9]|\$\{[1-9][0-9]*\}|\$[@*]|\$\{[@*]\}", body):
                functions[name] = body
                return ""
            return match.group(0)

        script = func_pattern.sub(_collect, script)

    script = _expand_shell_for_loops(script)
    sub_snippets = _extract_command_substitutions(script)
    commands = _tokenize_shell_commands(script)

    expanded: list[list[str]] = []
    for cmd in commands:
        # Strip leading `if` / `then` / `elif` / `!` keywords before matching function calls.
        head = 0
        while head < len(cmd) and cmd[head] in ("if", "then", "elif", "else", "do", "!"):
            head += 1
        effective = cmd[head:]
        if effective and effective[0] in functions:
            inlined = _substitute_shell_vars(functions[effective[0]], args=effective[1:])
            remaining = {k: v for k, v in functions.items() if k != effective[0]}
            expanded.extend(_split_shell_commands(inlined, _functions=remaining))
            continue
        expanded.append(cmd)
        for index, tok in enumerate(cmd):
            if (
                tok in ("-lc", "-c")
                and index > 0
                and cmd[index - 1] in ("bash", "sh")
                and index + 1 < len(cmd)
            ):
                expanded.extend(_split_shell_commands(cmd[index + 1], _functions=functions))
    for sub in sub_snippets:
        expanded.extend(_split_shell_commands(sub, _functions=functions))
    return expanded


def _add_unique(items: list[str], value: str) -> None:
    if value and value not in items:
        items.append(value)


def _extract_cargo_flags(
    tokens: list[str],
    start: int,
    targets: list[str],
    features: list[str],
    filters: list[str],
) -> None:
    """Extract target, feature, and test-filter flags from a Cargo argument vector."""
    index = start
    while index < len(tokens):
        arg = tokens[index]
        if arg == "--":
            break
        if arg in ("--lib", "--bins", "--tests", "--all-targets"):
            _add_unique(targets, arg)
        elif arg in ("--test", "--bin", "--example") and index + 1 < len(tokens):
            _add_unique(targets, f"{arg} {tokens[index + 1]}")
            index += 1
        elif arg.startswith(("--test=", "--bin=", "--example=")):
            flag, val = arg.split("=", 1)
            _add_unique(targets, f"{flag} {val}")
        elif arg in ("--all-features", "--no-default-features"):
            _add_unique(features, arg)
        elif arg in ("--features", "-F") and index + 1 < len(tokens):
            for feat in tokens[index + 1].split(","):
                _add_unique(features, feat.strip())
            index += 1
        elif arg.startswith("--features="):
            for feat in arg.split("=", 1)[1].split(","):
                _add_unique(features, feat.strip())
        elif arg in ("-E", "--filter-expr") and index + 1 < len(tokens):
            _add_unique(filters, tokens[index + 1])
            index += 1
        elif arg.startswith("--filter-expr="):
            _add_unique(filters, arg.split("=", 1)[1])
        elif arg.startswith("--run-ignored="):
            _add_unique(filters, arg)
        elif arg == "--run-ignored" and index + 1 < len(tokens):
            _add_unique(filters, f"--run-ignored={tokens[index + 1]}")
            index += 1
        index += 1


def _resolve_script_path(root: str, script_rel: str, task_dir: str = "") -> Path | None:
    """Resolve a repository script relative to `task_dir` (if set) or `root`."""
    if task_dir:
        candidate = _resolve_repo_file(root, os.path.join(task_dir, script_rel))
        if candidate is not None:
            return candidate
    return _resolve_repo_file(root, script_rel)


def _extract_python_pytest_args(script_path: Path) -> list[list[str]]:
    """Extract constant string argument lists passed to `pytest.main([...])` in a Python runner."""
    try:
        tree = ast.parse(script_path.read_text(encoding="utf-8"))
    except (OSError, SyntaxError, UnicodeDecodeError):
        return []
    invocations: list[list[str]] = []
    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        func = node.func
        is_pytest_main = (
            isinstance(func, ast.Attribute)
            and func.attr == "main"
            and isinstance(func.value, ast.Name)
            and func.value.id == "pytest"
        )
        if not is_pytest_main or not node.args:
            continue
        first_arg = node.args[0]
        if isinstance(first_arg, (ast.List, ast.Tuple)) and all(
            isinstance(elt, ast.Constant) and isinstance(elt.value, str) for elt in first_arg.elts
        ):
            invocations.append([elt.value for elt in first_arg.elts])  # type: ignore[union-attr]
    return invocations


_ENV_ASSIGN = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=")


def _extract_command_metadata(
    tokens: list[str],
    targets: list[str],
    features: list[str],
    filters: list[str],
    *,
    root: str,
    task_dir: str = "",
    seen_scripts: set[Path] | None = None,
) -> None:
    """Extract targets, features, and filters from the executable command head of `tokens`."""
    if seen_scripts is None:
        seen_scripts = set()

    # Advance past shell control keywords, leading VAR=val assignments, and transparent wrappers.
    index = 0
    while index < len(tokens):
        tok = tokens[index]
        if tok in ("if", "then", "elif", "else", "do", "!", "exec", "time", "sudo", "env"):
            index += 1
            continue
        if _ENV_ASSIGN.match(tok):
            if tok.startswith("WYRD_UI_BOARD_SUITE="):
                _add_unique(filters, tok)
            index += 1
            continue
        if tok == "uv" and index + 1 < len(tokens) and tokens[index + 1] == "run":
            index += 2
            while index < len(tokens) and tokens[index].startswith("-"):
                flag = tokens[index]
                index += 1
                if flag in ("--with", "--python", "--directory", "--project", "-p") and index < len(tokens):
                    index += 1
            continue
        if tok == "pnpm" and index + 1 < len(tokens):
            nxt = tokens[index + 1]
            if nxt == "exec":
                index += 2
                continue
            if nxt == "--dir" and index + 3 < len(tokens):
                index += 3
                continue
        break

    if index >= len(tokens):
        return

    tok = tokens[index]
    if tok == "cargo" and index + 1 < len(tokens):
        _extract_cargo_flags(tokens, index + 2, targets, features, filters)
        return
    if tok == "pytest" or (
        tok in ("python", "python3")
        and index + 2 < len(tokens)
        and tokens[index + 1] == "-m"
        and tokens[index + 2] == "pytest"
    ):
        pos = index + (3 if tok in ("python", "python3") else 1)
        while pos < len(tokens):
            arg = tokens[pos]
            if arg in ("-m", "-k") and pos + 1 < len(tokens):
                _add_unique(filters, f"{arg} {tokens[pos + 1]}")
                pos += 1
            elif not arg.startswith("-"):
                _add_unique(targets, arg)
            pos += 1
        return
    if tok == "vitest" and index + 1 < len(tokens) and tokens[index + 1] == "run":
        pos = index + 2
        while pos < len(tokens):
            arg = tokens[pos]
            if arg in ("--exclude", "-t") and pos + 1 < len(tokens):
                _add_unique(filters, f"{arg} {tokens[pos + 1]}")
                pos += 1
            elif not arg.startswith("-"):
                _add_unique(targets, arg)
            pos += 1
        return
    if tok == "tsc":
        proj = None
        pos = index + 1
        while pos < len(tokens):
            if tokens[pos] == "-p" and pos + 1 < len(tokens):
                proj = tokens[pos + 1]
                pos += 1
            pos += 1
        _add_unique(targets, f"tsc:{proj}" if proj else "tsc")
        return
    if tok == "biome" and index + 1 < len(tokens):
        _add_unique(targets, f"biome:{tokens[index + 1]}")
        return
    if tok == "ruff" and index + 1 < len(tokens):
        _add_unique(targets, f"ruff:{tokens[index + 1]}")
        return
    if tok == "ty" and index + 1 < len(tokens):
        _add_unique(targets, f"ty:{tokens[index + 1]}")
        return
    if tok == "pnpm" and index + 1 < len(tokens):
        nxt = tokens[index + 1]
        if nxt == "run" and index + 2 < len(tokens):
            _add_unique(targets, f"pnpm:{tokens[index + 2]}")
            return
        if nxt in ("test", "build", "check"):
            _add_unique(targets, f"pnpm:{nxt}")
            return
    if tok == "node" and index + 1 < len(tokens):
        pos = index + 1
        node_flags: list[str] = []
        while pos < len(tokens) and tokens[pos].startswith("-"):
            node_flags.append(tokens[pos])
            pos += 1
        if pos < len(tokens) and tokens[pos].endswith((".mjs", ".js", ".cjs")):
            script_args = [tokens[pos], *tokens[pos + 1 :]]
            prefix = " ".join(node_flags)
            entry = " ".join(script_args)
            _add_unique(targets, f"node {prefix} {entry}" if prefix else entry)
            return
    if tok in ("python", "python3") and index + 1 < len(tokens) and tokens[index + 1].endswith(".py"):
        script_rel = tokens[index + 1]
        script_path = _resolve_script_path(root, script_rel, task_dir)
        pytest_calls = _extract_python_pytest_args(script_path) if script_path is not None else []
        if pytest_calls:
            for args in pytest_calls:
                _extract_command_metadata(
                    ["pytest", *args],
                    targets,
                    features,
                    filters,
                    root=root,
                    task_dir=task_dir,
                    seen_scripts=seen_scripts,
                )
        else:
            _add_unique(targets, script_rel)
            # Capture forwarded Cargo feature/target flags (e.g. install_dev_extension.py --features testing).
            _extract_cargo_flags(tokens, index + 2, targets, features, filters)
        return
    if (tok == "bash" and index + 1 < len(tokens) and tokens[index + 1].endswith(".sh")) or (
        tok.endswith(".sh") and not tok.startswith(".github/scripts/")
    ):
        is_bash = tok == "bash"
        script_rel = tokens[index + 1] if is_bash else tok
        after_script = index + (2 if is_bash else 1)
        if "--" in tokens[after_script:]:
            dash_pos = tokens.index("--", after_script)
            if dash_pos + 1 < len(tokens):
                _extract_command_metadata(
                    tokens[dash_pos + 1 :],
                    targets,
                    features,
                    filters,
                    root=root,
                    task_dir=task_dir,
                    seen_scripts=seen_scripts,
                )
                return
        if script_rel.endswith(("run-family-tests.sh", "run-bifrost-tests.sh")):
            return
        if script_rel == "scripts/build.sh" and after_script < len(tokens) and not tokens[after_script].startswith("-"):
            _add_unique(targets, f"{script_rel} {tokens[after_script]}")
            return
        script_path = _resolve_script_path(root, script_rel, task_dir)
        before = (len(targets), len(features), len(filters))
        if script_path is not None and script_path not in seen_scripts:
            seen_scripts.add(script_path)
            for inner_cmd in _split_shell_commands(script_path.read_text(encoding="utf-8")):
                _extract_command_metadata(
                    inner_cmd,
                    targets,
                    features,
                    filters,
                    root=root,
                    task_dir=task_dir,
                    seen_scripts=seen_scripts,
                )
        if (len(targets), len(features), len(filters)) == before:
            _add_unique(targets, script_rel)
        return


def _load_family_rules(root: str) -> dict[str, tuple[tuple[str, ...], tuple[str, ...], tuple[str, ...]]]:
    """Read package-conditional target/feature/filter rules from scripts/run-family-tests.sh."""
    script_path = _resolve_repo_file(root, "scripts/run-family-tests.sh")
    if script_path is None:
        return {}
    text = script_path.read_text(encoding="utf-8")
    rules: dict[str, tuple[tuple[str, ...], tuple[str, ...], tuple[str, ...]]] = {}
    pattern = re.compile(
        r'if\s+\[\[\s*" \$\{cargo_args\[\*\]\} "\s*==\s*\*" ([\w-]+) "\*\s*\]\];\s*then\n(.*?)\nfi',
        re.DOTALL,
    )
    for match in pattern.finditer(text):
        pkg = match.group(1)
        body = match.group(2)
        targets: list[str] = []
        features: list[str] = []
        filters: list[str] = []
        for array_match in re.finditer(r"cargo_args\+=\((.+)\)\s*$", body, re.MULTILINE):
            try:
                array_tokens = shlex.split(array_match.group(1).replace("\\\n", " "))
            except ValueError:
                continue
            _extract_cargo_flags(array_tokens, 0, targets, features, filters)
        for cmd in _split_shell_commands(body):
            _extract_command_metadata(cmd, targets, features, filters, root=root)
        rules[pkg] = (tuple(targets), tuple(features), tuple(filters))
    return rules


def _load_bifrost_inner_lanes(root: str) -> list[str]:
    """Read the default Bifrost test lanes executed by scripts/run-bifrost-tests.sh."""
    script_path = _resolve_repo_file(root, "scripts/run-bifrost-tests.sh")
    if script_path is None:
        return []
    text = script_path.read_text(encoding="utf-8")
    else_idx = text.find("\nelse\n")
    segment = text[else_idx:] if else_idx != -1 else text
    match = re.search(r"lanes=\((.*?)\)", segment, re.DOTALL)
    if not match:
        return []
    return [f"test:bifrost:{lane}:inner" for lane in match.group(1).split() if lane.strip()]


def _load_workflow_job_commands(root: str) -> dict[str, list[str]]:
    """Read direct step `run:` commands per job from `.github/workflows/lints-test.yml`."""
    workflow_path = _resolve_repo_file(root, ".github/workflows/lints-test.yml")
    if workflow_path is None:
        return {}
    lines = workflow_path.read_text(encoding="utf-8").splitlines()
    commands: dict[str, list[str]] = {}
    in_jobs = False
    current_job: str | None = None
    index = 0
    while index < len(lines):
        line = lines[index]
        if line == "jobs:":
            in_jobs = True
            index += 1
            continue
        if in_jobs and line and not line[0].isspace():
            break
        if in_jobs:
            job_match = re.match(r"^  ([a-z0-9-]+):\s*$", line)
            if job_match:
                current_job = job_match.group(1)
                commands.setdefault(current_job, [])
                index += 1
                continue
            run_match = re.match(r"^(\s+)(?:-\s+)?run:\s*(.*)$", line)
            if current_job and run_match:
                base_indent = len(run_match.group(1))
                inline = run_match.group(2).strip()
                if inline in ("|", "|-", ">", ">-"):
                    block: list[str] = []
                    index += 1
                    while index < len(lines):
                        sub = lines[index]
                        if not sub.strip():
                            block.append("")
                            index += 1
                            continue
                        sub_indent = len(sub) - len(sub.lstrip(" "))
                        if sub_indent <= base_indent:
                            break
                        block.append(sub[sub_indent:])
                        index += 1
                    commands[current_job].append("\n".join(block))
                    continue
                if inline:
                    commands[current_job].append(inline)
        index += 1
    return commands


def extract_lane_selection(
    lanes: list[str],
    *,
    tasks: dict[str, dict],
    family_rules: dict[str, tuple[tuple[str, ...], tuple[str, ...], tuple[str, ...]]],
    bifrost_inner_lanes: list[str],
    family_packages: dict[str, tuple[str, ...]],
    effective_rust_packages: set[str],
    full_gate: bool,
    root: str,
    workflow_commands: list[str] = (),
) -> tuple[tuple[str, ...], tuple[str, ...], tuple[str, ...]]:
    """Collect effective targets, features, and filters for `lanes` from owners."""
    visited: set[str] = set()
    pending = deque(lanes)
    targets: list[str] = []
    features: list[str] = []
    filters: list[str] = []

    while pending:
        name = pending.popleft()
        if name in visited or name not in tasks:
            continue
        visited.add(name)
        task = tasks[name]
        for dep in task.get("depends", []):
            if dep not in visited:
                pending.append(dep)
        task_dir = str(task.get("dir", ""))
        run = task.get("run", "")
        run_entries = run if isinstance(run, list) else ([run] if run else [])
        for entry in run_entries:
            entry_str = str(entry)
            for invoked in re.findall(r"\bmise\s+run\s+(?:--skip-deps\s+)?([\w:-]+)", entry_str):
                if invoked not in visited:
                    pending.append(invoked)
            for family_match in re.finditer(
                r"scripts/run-family-tests\.sh\s+(wyrd|skald|vala|shared)\b", entry_str
            ):
                family = family_match.group(1)
                members = family_packages.get(family, ())
                if full_gate or not effective_rust_packages:
                    active_pkgs = members if members else tuple(family_rules.keys())
                else:
                    active_pkgs = tuple(pkg for pkg in members if pkg in effective_rust_packages)
                for pkg in active_pkgs:
                    pkg_rule = family_rules.get(pkg)
                    if pkg_rule is None:
                        continue
                    for item in pkg_rule[0]:
                        _add_unique(targets, item)
                    for item in pkg_rule[1]:
                        _add_unique(features, item)
                    for item in pkg_rule[2]:
                        _add_unique(filters, item)
            if (
                "scripts/run-bifrost-tests.sh" in entry_str
                and "--prepare-only" not in entry_str
                and "--rust-only" not in entry_str
            ):
                for inner_lane in bifrost_inner_lanes:
                    if inner_lane not in visited:
                        pending.append(inner_lane)
            for cmd in _split_shell_commands(entry_str):
                _extract_command_metadata(
                    cmd,
                    targets,
                    features,
                    filters,
                    root=root,
                    task_dir=task_dir,
                )

    for entry_str in workflow_commands:
        for cmd in _split_shell_commands(entry_str):
            _extract_command_metadata(cmd, targets, features, filters, root=root)

    return tuple(targets), tuple(features), tuple(filters)


def build_plan(
    sel: Selection,
    outputs: dict[str, str],
    planned_ci_jobs: list[dict],
    *,
    root: str,
    event: str,
    full_gate: bool,
    bifrost_only: bool,
    candidate: dict[str, str],
    run_id: int | None,
    plan_attempt: int,
    tasks: dict[str, dict] | None = None,
    family_rules: dict[str, tuple[tuple[str, ...], tuple[str, ...], tuple[str, ...]]] | None = None,
    bifrost_inner_lanes: list[str] | None = None,
    workflow_commands: dict[str, list[str]] | None = None,
) -> tuple[CiPlan, dict[str, list]]:
    """Build the single effective CI plan and direct workflow matrices."""
    sdks = sdk_matrices(
        event,
        full_gate=full_gate,
        rust_client=bool(sel.flags.get("rust_client")),
        typescript=bool(sel.flags.get("typescript")),
        python=bool(sel.flags.get("python")),
    )
    debian_matrix = (
        ["ubuntu-24.04", "ubuntu-24.04-arm"]
        if (full_gate or bool(sel.flags.get("package_server_debian")))
        else []
    )
    rocky_selected = full_gate or bool(sel.flags.get("package_server_rocky"))
    docs_selected = (not full_gate) and bool(sel.flags.get("docs"))
    ui_selected = full_gate or bool(sel.flags.get("ui"))

    changed_packages = tuple(outputs["changed_packages"].split()) if outputs["changed_packages"] else ()
    rust_packages = (
        ()
        if full_gate
        else (tuple(outputs["rust_packages"].split()) if outputs["rust_packages"] else ())
    )
    effective_rust_set = set(rust_packages)

    tasks = _load_mise_tasks(root) if tasks is None else tasks
    family_rules = _load_family_rules(root) if family_rules is None else family_rules
    bifrost_inner_lanes = (
        _load_bifrost_inner_lanes(root)
        if bifrost_inner_lanes is None
        else bifrost_inner_lanes
    )
    workflow_commands = (
        _load_workflow_job_commands(root)
        if workflow_commands is None
        else workflow_commands
    )

    def _lane_meta(
        lanes: list[str], *, role: str | None = None
    ) -> tuple[tuple[str, ...], tuple[str, ...], tuple[str, ...]]:
        return extract_lane_selection(
            lanes,
            tasks=tasks,
            family_rules=family_rules,
            bifrost_inner_lanes=bifrost_inner_lanes,
            family_packages=sel.family_packages,
            effective_rust_packages=effective_rust_set,
            full_gate=full_gate,
            root=root,
            workflow_commands=workflow_commands.get(role, ()) if role else (),
        )

    jobs: list[PlannedJob] = []
    for job in planned_ci_jobs:
        job_lanes = job["lanes"].split()
        targets, features, filters = _lane_meta(job_lanes)
        jobs.append(
            PlannedJob(
                role="ci",
                name=f"ci ({job['name']})",
                matrix={"job": job["name"]},
                partition=None,
                lanes=tuple(job_lanes),
                packages=rust_packages,
                targets=targets,
                features=features,
                filters=filters,
                environment="ubuntu-24.04",
                needs=(),
            )
        )
    for os_name in sdks["rust_client"]:
        rc_lanes = ["test:wyrd-sdk", "test:wyrd-client"]
        targets, features, filters = _lane_meta(rc_lanes)
        jobs.append(
            PlannedJob(
                role="rust-client",
                name=f"rust client ({os_name})",
                matrix={"os": os_name},
                partition=None,
                lanes=tuple(rc_lanes),
                packages=("wyrd-ai", "wyrd-client"),
                targets=targets,
                features=features,
                filters=filters,
                environment=os_name,
                needs=(),
            )
        )
    for os_name in sdks["typescript"]:
        ts_lanes = ["ts:typecheck", "ts:test:unit"]
        targets, features, filters = _lane_meta(ts_lanes)
        jobs.append(
            PlannedJob(
                role="typescript",
                name=f"typescript ({os_name})",
                matrix={"os": os_name},
                partition=None,
                lanes=tuple(ts_lanes),
                packages=("wyrd-sdk-ts",),
                targets=targets,
                features=features,
                filters=filters,
                environment=os_name,
                needs=(),
            )
        )
    for entry in sdks["python"]:
        os_name = entry["os"]
        py_ver = entry["python-version"]
        py_lanes = ["py:format:check", "py:lints", "py:typecheck", "py:test:unit"]
        if py_ver == "3.13":
            py_lanes.append("py:test:tensorflow")
        if os_name == "ubuntu-24.04" and py_ver == "3.13":
            py_lanes.append("examples:python:datacard")
        targets, features, filters = _lane_meta(py_lanes)
        jobs.append(
            PlannedJob(
                role="python",
                name=f"python ({os_name} / py{py_ver})",
                matrix={"os": os_name, "python-version": py_ver},
                partition=None,
                lanes=tuple(py_lanes),
                packages=("wyrd-sdk-python",),
                targets=targets,
                features=features,
                filters=filters,
                environment=f"{os_name} / py{py_ver}",
                needs=(),
            )
        )
    if docs_selected:
        docs_lanes = ["docs:check"]
        targets, features, filters = _lane_meta(docs_lanes)
        jobs.append(
            PlannedJob(
                role="docs",
                name="docs",
                matrix={},
                partition=None,
                lanes=tuple(docs_lanes),
                packages=(),
                targets=targets,
                features=features,
                filters=filters,
                environment="ubuntu-24.04",
                needs=(),
            )
        )
    if ui_selected:
        ui_lanes = ["ui:check"]
        targets, features, filters = _lane_meta(ui_lanes, role="ui")
        jobs.append(
            PlannedJob(
                role="ui",
                name="ui",
                matrix={},
                partition=None,
                lanes=tuple(ui_lanes),
                packages=(),
                targets=targets,
                features=features,
                filters=filters,
                environment="ubuntu-24.04",
                needs=(),
            )
        )
    for os_name in debian_matrix:
        img_lanes = ["test:server:startup", "test:identity:ui:container"]
        targets, features, filters = _lane_meta(img_lanes)
        jobs.append(
            PlannedJob(
                role="image",
                name=f"image ({os_name})",
                matrix={"os": os_name},
                partition=None,
                lanes=tuple(img_lanes),
                packages=("wyrd-server",),
                targets=targets,
                features=features,
                filters=filters,
                environment=f"image ({os_name})",
                needs=(),
            )
        )
    if rocky_selected:
        rocky_bundle_lanes = ["build:rocky-bundle"]
        bundle_targets, bundle_features, bundle_filters = _lane_meta(
            rocky_bundle_lanes, role="build-rocky-bundle"
        )
        jobs.append(
            PlannedJob(
                role="build-rocky-bundle",
                name="rocky bundle (amd64)",
                matrix={},
                partition=None,
                lanes=tuple(rocky_bundle_lanes),
                packages=("wyrd-server",),
                targets=bundle_targets,
                features=bundle_features,
                filters=bundle_filters,
                environment="rockylinux:9",
                needs=(),
            )
        )
        rocky_lanes = ["test:server:startup", "test:identity:ui:container"]
        targets, features, filters = _lane_meta(rocky_lanes)
        jobs.append(
            PlannedJob(
                role="image-rocky",
                name="image (rocky-9-amd64)",
                matrix={},
                partition=None,
                lanes=tuple(rocky_lanes),
                packages=("wyrd-server",),
                targets=targets,
                features=features,
                filters=filters,
                environment="image (rocky-9-amd64)",
                needs=("build-rocky-bundle",),
            )
        )

    all_targets = tuple(dict.fromkeys(item for job in jobs for item in job.targets))
    all_features = tuple(dict.fromkeys(item for job in jobs for item in job.features))
    all_filters = tuple(dict.fromkeys(item for job in jobs for item in job.filters))

    plan = CiPlan.create(
        event=event,
        run_id=run_id,
        plan_attempt=plan_attempt,
        candidate=CandidateRef(
            base_sha=candidate["base_sha"],
            head_sha=candidate["head_sha"],
            tested_sha=candidate["tested_sha"],
        ),
        full_gate=full_gate,
        full_gate_reason=sel.full_gate_reason,
        bifrost_only=bifrost_only,
        selection=SelectionSummary(
            changed_packages=changed_packages,
            rust_packages=rust_packages,
            lanes=() if full_gate else tuple(sel.lanes),
            targets=all_targets,
            features=all_features,
            filters=all_filters,
        ),
        jobs=jobs,
    )
    matrices = {**sdks, "image_debian": debian_matrix}
    return plan, matrices


def _has_unsafe_path_chars(path: str) -> bool:
    """Return True if `path` contains ASCII control characters or surrogate-escaped non-UTF-8 bytes."""
    return any(
        ord(ch) < 32 or ord(ch) == 127 or 0xDC80 <= ord(ch) <= 0xDCFF
        for ch in path
    )


def _display_path(path: str) -> str:
    """Format a changed path safely for single-line logs, reasons, and summaries."""
    if not _has_unsafe_path_chars(path):
        return path
    parts: list[str] = []
    for ch in path:
        code = ord(ch)
        if ch == "\n":
            parts.append("\\n")
        elif ch == "\r":
            parts.append("\\r")
        elif ch == "\t":
            parts.append("\\t")
        elif code < 32 or code == 127:
            parts.append(f"\\x{code:02x}")
        elif 0xDC80 <= code <= 0xDCFF:
            parts.append(f"\\x{code - 0xDC00:02x}")
        else:
            parts.append(ch)
    return "".join(parts)


def _sanitize_output_value(value: str) -> str:
    """Ensure a GitHub Actions single-line output value contains no CR/LF or surrogate bytes."""
    return _display_path(str(value))


def read_changed_paths(changed_file: str, *, nul_delimited: bool = False) -> list[str]:
    """Read exact changed paths without stripping spaces or dropping whitespace-only filenames."""
    raw = Path(changed_file).read_bytes()
    if not raw:
        return []
    if nul_delimited:
        entries = raw.split(b"\0")
        if raw.endswith(b"\0"):
            entries = entries[:-1]
        return [entry.decode("utf-8", errors="surrogateescape") for entry in entries]
    paths: list[str] = []
    for line in raw.split(b"\n"):
        if line.endswith(b"\r"):
            line = line[:-1]
        if line == b"":
            continue
        paths.append(line.decode("utf-8", errors="surrogateescape"))
    return paths


def write_outputs(result):
    with open(
        os.environ.get("GITHUB_OUTPUT", "/dev/stdout"), "a", encoding="utf-8"
    ) as out:
        out.writelines(
            f"{name}={_sanitize_output_value(value)}\n" for name, value in result.items()
        )


def main():
    root = subprocess.run(
        ["git", "rev-parse", "--show-toplevel"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()
    args = sys.argv[1:]
    if args and args[0] == "--gate":
        write_outputs({"ci_jobs": json.dumps(gate_jobs(root), separators=(",", ":"))})
        return
    nul_delimited = False
    if args and args[0] == "--null":
        nul_delimited = True
        args = args[1:]
    paths = read_changed_paths(args[0], nul_delimited=nul_delimited)
    sel, outputs = select(paths, root)

    full_gate = bool(sel.full_gate_reason)
    bifrost_only = bool(outputs.get("bifrost_only")) and not full_gate
    event = os.environ.get("WYRD_EVENT_NAME") or os.environ.get("GITHUB_EVENT_NAME") or "pull_request"
    candidate = {
        "base_sha": os.environ.get("WYRD_CHANGE_BASE", ""),
        "head_sha": os.environ.get("WYRD_CHANGE_HEAD", ""),
        "tested_sha": os.environ.get("WYRD_TESTED_SHA") or os.environ.get("GITHUB_SHA", ""),
    }
    run_id = _parse_optional_int(os.environ.get("GITHUB_RUN_ID"))
    plan_attempt = _parse_optional_int(os.environ.get("GITHUB_RUN_ATTEMPT")) or 1
    planned_ci_jobs = gate_jobs(root) if full_gate else ci_jobs(sel, outputs, root)
    plan, matrices = build_plan(
        sel,
        outputs,
        planned_ci_jobs,
        root=root,
        event=event,
        full_gate=full_gate,
        bifrost_only=bifrost_only,
        candidate=candidate,
        run_id=run_id,
        plan_attempt=plan_attempt,
    )
    plan_json = plan.to_json()

    if plan_file := os.environ.get("WYRD_PLAN_FILE"):
        plan_path = Path(plan_file)
        plan_path.parent.mkdir(parents=True, exist_ok=True)
        plan_path.write_text(plan_json + "\n", encoding="utf-8")

    flags = OUTPUT_FLAGS
    result = {
        "any": str(bool(paths)).lower(),
        "full_gate": str(full_gate).lower(),
        "full_gate_reason": sel.full_gate_reason,
        "bifrost_only": str(bifrost_only).lower(),
        "changed_packages": outputs["changed_packages"],
        # The full gate runs every lane over every package itself; a package
        # filter would make its family lanes test only the affected closure.
        "rust_packages": "" if full_gate else outputs["rust_packages"],
        "ci_lanes": "" if full_gate else " ".join(sel.lanes),
        "ci_jobs": json.dumps(planned_ci_jobs, separators=(",", ":")),
        "event_name": event,
        "change_base": candidate["base_sha"],
        "change_head": candidate["head_sha"],
        "tested_sha": candidate["tested_sha"],
        "rust_client_matrix": json.dumps(matrices["rust_client"], separators=(",", ":")),
        "typescript_matrix": json.dumps(matrices["typescript"], separators=(",", ":")),
        "python_matrix": json.dumps(matrices["python"], separators=(",", ":")),
        "image_debian_matrix": json.dumps(matrices["image_debian"], separators=(",", ":")),
        "ci_plan": plan_json,
    }
    for name in flags:
        # Unknown impact selects every platform job and the complete package matrix.
        unknown = full_gate and (
            name.startswith("package_")
            or name in ("python", "typescript", "rust_client")
        )
        result[name] = str(unknown or bool(sel.flags.get(name))).lower()

    write_outputs(result)

    plan_lines = [
        f"- {job.role}: {job.name} "
        f"(env={job.environment}, lanes={' '.join(job.lanes) or '-'})"
        for job in plan.jobs
    ] or ["- (none; accounted empty plan)"]
    report = [
        "Candidate:",
        f"- event: {event}",
        f"- base_sha: {candidate['base_sha'] or 'unknown'}",
        f"- head_sha: {candidate['head_sha'] or 'unknown'}",
        f"- tested_sha: {candidate['tested_sha'] or 'unknown'}",
        f"- run_id: {run_id if run_id is not None else 'unknown'}",
        f"- plan_attempt: {plan_attempt}",
        "",
        "Changed files:",
        *(f"- {_display_path(p)}" for p in paths),
        "",
        "Selection:",
        *(f"- {_display_path(note)}" for note in sel.notes),
        "",
        f"Planned jobs ({len(plan.jobs)}, accounted_empty={str(plan.accounted_empty).lower()}, "
        f"digest={plan.plan_digest[:12]}):",
        *plan_lines,
        "",
        "Outputs:",
        *(
            f"- {name}={_sanitize_output_value(value)}"
            for name, value in result.items()
            if name != "ci_plan"
        ),
    ]
    print("\n".join(report))
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(summary, "a", encoding="utf-8") as out:
            out.write("### CI selection\n\n```text\n" + "\n".join(report) + "\n```\n")


if __name__ == "__main__":
    main()
