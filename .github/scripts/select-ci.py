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
each running its space-separated `lanes` in order and restoring the Rust cache
named by `cache`. The complete gate runs one job per `gate:*` shard listed in
mise.toml, so every lane runs exactly once; a partial run groups its selected
lanes into the same shards, so its jobs run in parallel as the gate's do. The
RUNS_ON shards share one job, marked `runs_on`, on a RunsOn runner. `save`
marks the first job of each cache, which refreshes it from main.
"""

import json
import os
import re
import subprocess
import sys
import tomllib
from collections import deque
from pathlib import Path

_SCRIPTS_DIR = os.path.dirname(os.path.abspath(__file__))
if _SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, _SCRIPTS_DIR)

from verify_required_jobs import PLAN_SCHEMA_VERSION, plan_digest

# Global paths configure every lane at once.
GLOBAL = re.compile(
    r"^(Cargo\.toml|Cargo\.lock|rust-toolchain\.toml|deny\.toml|mise\.toml|\.github/)"
)
# Paths that select no verification of their own.
UNVERIFIED = re.compile(r"^(changes/|architecture/|\.agents/skills/wyrd-advise/references/|[^/]+\.md$)")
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
    r"^(sdks/wyrd-sdk-ts/|examples/(package\.json|tsconfig\.json|[^/]+/[^/]+\.(ts|ya?ml)$))"
)
# Non-package inputs of the environment-owning journeys; package changes reach
# them through the closure.
STORAGE = re.compile(
    r"^crates/wyrd/(wyrd-storage/docker/"
    r"|wyrd-testing/tests/server_registry/storage_e2e\.rs$)"
)
IDENTITY = re.compile(r"^(docker-compose\.yml|tests/fixtures/identity/)")
# Paths owned by the Bifrost capability gate. A change made only of these runs
# verify:bifrost; Bifrost plus other Rust takes the complete gate.
BIFROST_ONLY = re.compile(
    r"^(architecture/bifrost-design\.md"
    r"|\.agents/skills/wyrd-advise/references/(olap-serving|iceberg|datafusion|arrow-analytical-interop|analytical-operations-reliability)\.md"
    r"|crates/vala/bifrost-(storage|ingest|forge|execution|oracle)/"
    r"|crates/shared/wyrd-client/src/bifrost/"
    r"|crates/vala/vala-sql/(src/(queries|row_types)/(forge|oracle|file_list|maintenance|scribe)"
    r"|tests/(oracle_admission|pg_(file_list|forge|maintenance|olap|oracle|stream)))"
    r"|crates/wyrd/wyrd-testing/(src/bifrost/|tests/bifrost/)"
    r"|crates/wyrd/wyrd-server-(outbox|bifrost)/"
    r"|crates/wyrd/wyrd-server-analytics/src/(bifrost|query)/"
    r"|crates/wyrd/wyrd-server/src/grpc/(query|scribe_tail)\.rs"
    r"|crates/wyrd/wyrd-testing/tests/server_transport/(pg_grpc_ingest_smoke|pg_grpc_smoke|pg_merge_http_protected|pg_router_smoke)\.rs"
    r"|crates/wyrd/wyrd-mcp/(src/bifrost/|tests/bifrost/)"
    r"|crates/wyrd-spec/src/vala/(api|assignment_authority|error|ids|managed_columns)\.rs"
    r"|sdks/wyrd-sdk-python/(python/wyrd/bifrost/|tests/typecheck/bifrost_contracts\.py|tests/integration/(bifrost/|test_query_bifrost\.py))"
    r"|sdks/wyrd-sdk-ts/wyrd/(tests/unit/bifrost-query\.test\.ts|tests/integration/query-bifrost\.test\.ts))"
)
# The Bifrost paths whose generated contracts, wyrd-spec tests, or SDK static
# checks verify:bifrost does not run. They take the ordinary selection as well.
BIFROST_CONTRACT = re.compile(r"^(crates/wyrd-spec/|sdks/)")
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
    "wyrd-auth-check",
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
    "wyrd-auth-check",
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
# cache: Clippy's check-only artifacts.
SHARD_CACHE = {"gate:checks": "clippy"}
# Shards whose GitHub-hosted runner lost communication. They run in this order
# in one RunsOn job, sharing one checkout and target directory and one cache of
# the test and napi --target trees they build.
RUNS_ON = ("gate:typescript", "gate:rust:journeys")
RUNS_ON_CACHE = "journeys-typescript"


def gate_shards(root):
    """Return each `gate:*` shard and its lanes, in mise.toml's gate order."""
    with open(os.path.join(root, "mise.toml"), "rb") as manifest:
        tasks = tomllib.load(manifest)["tasks"]
    return {shard: tasks[shard]["depends"] for shard in tasks["gate"]["depends"]}


def plan_jobs(groups):
    """Return the ci matrix for (shard, name, lanes) groups in gate order.

    Every group is its own job except the RUNS_ON groups, which merge into one
    job after the others. The first job of each cache saves it.
    """
    hosted = [group for group in groups if group[0] not in RUNS_ON]
    runs_on = sorted(
        (group for group in groups if group[0] in RUNS_ON),
        key=lambda group: RUNS_ON.index(group[0]),
    )
    jobs = [
        {
            "name": name,
            "lanes": " ".join(lanes),
            "cache": SHARD_CACHE.get(shard, "test"),
        }
        for shard, name, lanes in hosted
    ]
    if runs_on:
        jobs.append(
            {
                "name": "+".join(name for _, name, _ in runs_on),
                "lanes": " ".join(lane for *_, lanes in runs_on for lane in lanes),
                "cache": RUNS_ON_CACHE,
                "runs_on": True,
            }
        )
    for cache in dict.fromkeys(job["cache"] for job in jobs):
        next(job for job in jobs if job["cache"] == cache)["save"] = True
    return jobs


def gate_jobs(root):
    """Return the complete gate's ci matrix: each `gate:*` shard as one lane."""
    return plan_jobs([(shard, shard, [shard]) for shard in gate_shards(root)])


def ci_jobs(sel, outputs, root):
    """Return the ci matrix for a change that does not take the complete gate.

    Selected lanes run in parallel jobs grouped as the gate shards group them,
    so a partial run never takes longer than the complete gate. A job is named
    after its shard without the `gate:` prefix and runs only its selected
    lanes; a lane no shard lists runs as its own job.
    """
    if outputs.get("bifrost_only"):
        return plan_jobs([("verify:bifrost", "bifrost", ["verify:bifrost"])])
    lanes = list(sel.lanes)
    if lanes:
        lanes = ["check", "check:deps", *lanes]
    if sel.flags.get("identity"):
        lanes.append("test:identity:journey")
    if sel.flags.get("storage") and "test:storage:matrix" not in lanes:
        lanes.append("test:storage:matrix")
    groups = []
    for shard, members in gate_shards(root).items():
        chosen = [lane for lane in members if lane in lanes]
        if chosen:
            groups.append((shard, shard.removeprefix("gate:"), chosen))
        lanes = [lane for lane in lanes if lane not in members]
    groups.extend((lane, lane, [lane]) for lane in lanes)
    return plan_jobs(groups)


def read_metadata(root):
    """Load the workspace graph without resolving registry dependencies."""
    override = os.environ.get("WYRD_CARGO_METADATA")
    if override:
        return json.load(open(override, encoding="utf-8"))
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
                    os.path.dirname(p["manifest_path"]).removeprefix(root) + "/",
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

    def owner(self, path):
        """Return the package whose directory is the longest prefix of path."""
        return next(
            (name for directory, name in self.dirs if path.startswith(directory)), None
        )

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


def select(paths: list[str], root: str) -> tuple[Selection, dict[str, str]]:
    """Classify paths and return (selection, outputs)."""
    sel = Selection()
    outputs = {"changed_packages": "", "rust_packages": ""}

    if not paths:
        return sel, outputs
    for path in paths:
        if GLOBAL.match(path):
            sel.full_gate(f"global input {path}")
    bifrost = [p for p in paths if BIFROST_ONLY.match(p)]
    bifrost_gate = bool(bifrost) and len(bifrost) == len(paths)
    contracts = [p for p in bifrost if BIFROST_CONTRACT.match(p)]
    bifrost_only = bifrost_gate and not contracts

    try:
        workspace = Workspace(read_metadata(root))
        families = read_families(workspace)
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError) as error:
        sel.full_gate(f"cannot read the workspace graph: {error}")
        return sel, outputs

    changed = {}
    for path in paths:
        package = None if UI.match(path) else workspace.owner(path)
        if package:
            changed.setdefault(package, path)
            if not BIFROST_ONLY.match(path) and bifrost:
                sel.full_gate(f"mixed Bifrost ({bifrost[0]}) and other Rust ({path})")
        elif PACKAGE_TREES.match(path) and not UI.match(path):
            sel.full_gate(f"{path} is not owned by a workspace package")
        elif not (
            GLOBAL.match(path)
            or UNVERIFIED.match(path)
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
            or IDENTITY.match(path)
            or BIFROST_ONLY.match(path)
        ):
            sel.full_gate(f"unclassified path {path}")

    for path in paths:
        if DOCS.match(path):
            sel.flag("docs", f"docs input {path}")
        if UI.match(path):
            sel.flag("ui", f"UI input {path}")
            sel.lane("test:board:ui", f"browser board suite covers {path}")
            sel.lane("test:identity:ui", f"browser identity suite covers {path}")
        if UI_SHIPPED.match(path):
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
            changed.setdefault("wyrd-cli", path)
            changed.setdefault("wyrd-server", path)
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
        if IDENTITY.match(path):
            sel.flag("identity", f"identity environment input {path}")
            sel.lane("test:identity:ui", f"identity environment input {path}")

    if bifrost_only:
        sel.notes.append(
            "bifrost_only: every path is owned by the Bifrost capability gate"
        )
        outputs["bifrost_only"] = "true"
        outputs["changed_packages"] = " ".join(sorted(changed))
        return sel, outputs

    affected, shipped = workspace.closure(changed)
    outputs["changed_packages"] = " ".join(sorted(changed))
    outputs["rust_packages"] = " ".join(sorted(affected))
    for package, reason in sorted(affected.items()):
        sel.notes.append(
            f"package {package}: {reason}"
            + (f" ({changed[package]})" if package in changed else "")
        )

    for package in sorted(affected):
        family = families.get(package)
        if family:
            sel.lane(f"test:{family}", f"tests {package}")
        elif package not in LANGUAGE_PACKAGES:
            sel.full_gate(f"{package} has no owning test lane")

    python = [p for p in paths if PYTHON.match(p)]
    typescript = [p for p in paths if TYPESCRIPT.match(p)]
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
        sel.flag("package_server", "wyrd-cli owns server bundle verification")
        sel.flag("package_server_debian", "wyrd-cli owns server bundle verification")
        sel.flag("package_server_rocky", "wyrd-cli owns server bundle verification")
    if bifrost_gate:
        # Its journeys include every test:bifrost:gate test.
        sel.lane("verify:bifrost", f"Bifrost contract input {contracts[0]}")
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
    return sel, outputs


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


def build_plan(
    sel: Selection,
    outputs: dict[str, str],
    planned_ci_jobs: list[dict],
    *,
    event: str,
    full_gate: bool,
    bifrost_only: bool,
    candidate: dict[str, str],
    run_id: int | None,
    plan_attempt: int,
) -> tuple[dict, dict[str, list]]:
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

    changed_packages = outputs["changed_packages"].split() if outputs["changed_packages"] else []
    rust_packages = [] if full_gate else (outputs["rust_packages"].split() if outputs["rust_packages"] else [])

    jobs: list[dict] = []
    for job in planned_ci_jobs:
        jobs.append(
            {
                "role": "ci",
                "name": f"ci ({job['name']})",
                "matrix": {"job": job["name"]},
                "partition": None,
                "lanes": job["lanes"].split(),
                "packages": list(rust_packages),
                "targets": [],
                "features": [],
                "filters": [],
                "environment": "runs-on-8cpu-linux-x64" if job.get("runs_on") else "ubuntu-24.04",
                "needs": [],
            }
        )
    for os_name in sdks["rust_client"]:
        jobs.append(
            {
                "role": "rust-client",
                "name": f"rust client ({os_name})",
                "matrix": {"os": os_name},
                "partition": None,
                "lanes": ["test:wyrd-sdk", "test:wyrd-client"],
                "packages": ["wyrd-ai", "wyrd-client"],
                "targets": [],
                "features": [],
                "filters": [],
                "environment": os_name,
                "needs": [],
            }
        )
    for os_name in sdks["typescript"]:
        jobs.append(
            {
                "role": "typescript",
                "name": f"typescript ({os_name})",
                "matrix": {"os": os_name},
                "partition": None,
                "lanes": ["ts:typecheck", "ts:test:unit"],
                "packages": ["wyrd-sdk-ts"],
                "targets": [],
                "features": [],
                "filters": [],
                "environment": os_name,
                "needs": [],
            }
        )
    for entry in sdks["python"]:
        os_name = entry["os"]
        py_ver = entry["python-version"]
        py_lanes = ["py:format:check", "py:lints", "py:typecheck", "py:test:unit"]
        if py_ver == "3.13":
            py_lanes.append("py:test:tensorflow")
        if os_name == "ubuntu-24.04" and py_ver == "3.13":
            py_lanes.append("examples:python:datacard")
        jobs.append(
            {
                "role": "python",
                "name": f"python ({os_name} / py{py_ver})",
                "matrix": {"os": os_name, "python-version": py_ver},
                "partition": None,
                "lanes": py_lanes,
                "packages": ["wyrd-sdk-python"],
                "targets": [],
                "features": [],
                "filters": [],
                "environment": f"{os_name} / py{py_ver}",
                "needs": [],
            }
        )
    if docs_selected:
        jobs.append(
            {
                "role": "docs",
                "name": "docs",
                "matrix": {},
                "partition": None,
                "lanes": ["docs:check"],
                "packages": [],
                "targets": [],
                "features": [],
                "filters": [],
                "environment": "ubuntu-24.04",
                "needs": [],
            }
        )
    if ui_selected:
        jobs.append(
            {
                "role": "ui",
                "name": "ui",
                "matrix": {},
                "partition": None,
                "lanes": ["ui:check"],
                "packages": [],
                "targets": [],
                "features": [],
                "filters": [],
                "environment": "ubuntu-24.04",
                "needs": [],
            }
        )
    for os_name in debian_matrix:
        jobs.append(
            {
                "role": "image",
                "name": f"image ({os_name})",
                "matrix": {"os": os_name},
                "partition": None,
                "lanes": ["test:server:startup", "test:identity:ui:container"],
                "packages": ["wyrd-server"],
                "targets": [],
                "features": [],
                "filters": [],
                "environment": f"image ({os_name})",
                "needs": [],
            }
        )
    if rocky_selected:
        jobs.append(
            {
                "role": "build-rocky-bundle",
                "name": "rocky bundle (amd64)",
                "matrix": {},
                "partition": None,
                "lanes": ["build:rocky-bundle"],
                "packages": ["wyrd-server"],
                "targets": [],
                "features": [],
                "filters": [],
                "environment": "rockylinux:9",
                "needs": [],
            }
        )
        jobs.append(
            {
                "role": "image-rocky",
                "name": "image (rocky-9-amd64)",
                "matrix": {},
                "partition": None,
                "lanes": ["test:server:startup", "test:identity:ui:container"],
                "packages": ["wyrd-server"],
                "targets": [],
                "features": [],
                "filters": [],
                "environment": "image (rocky-9-amd64)",
                "needs": ["build-rocky-bundle"],
            }
        )

    plan = {
        "version": PLAN_SCHEMA_VERSION,
        "event": event,
        "run_id": run_id,
        "plan_attempt": plan_attempt,
        "candidate": candidate,
        "full_gate": full_gate,
        "full_gate_reason": sel.full_gate_reason,
        "bifrost_only": bifrost_only,
        "accounted_empty": (not full_gate) and (len(jobs) == 0),
        "selection": {
            "changed_packages": changed_packages,
            "rust_packages": rust_packages,
            "lanes": [] if full_gate else list(sel.lanes),
            "targets": [],
            "features": [],
            "filters": [],
        },
        "jobs": jobs,
    }
    plan["plan_digest"] = plan_digest(plan)
    matrices = {**sdks, "image_debian": debian_matrix}
    return plan, matrices


def write_outputs(result):
    with open(
        os.environ.get("GITHUB_OUTPUT", "/dev/stdout"), "a", encoding="utf-8"
    ) as out:
        out.writelines(f"{name}={value}\n" for name, value in result.items())


def main():
    root = subprocess.run(
        ["git", "rev-parse", "--show-toplevel"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()
    if sys.argv[1] == "--gate":
        write_outputs({"ci_jobs": json.dumps(gate_jobs(root), separators=(",", ":"))})
        return
    with open(sys.argv[1], encoding="utf-8") as changed_files:
        paths = [line.strip() for line in changed_files if line.strip()]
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
        event=event,
        full_gate=full_gate,
        bifrost_only=bifrost_only,
        candidate=candidate,
        run_id=run_id,
        plan_attempt=plan_attempt,
    )
    plan_json = json.dumps(plan, separators=(",", ":"))

    if plan_file := os.environ.get("WYRD_PLAN_FILE"):
        plan_path = Path(plan_file)
        plan_path.parent.mkdir(parents=True, exist_ok=True)
        plan_path.write_text(plan_json + "\n", encoding="utf-8")

    flags = [
        "docs",
        "ui",
        "python",
        "typescript",
        "rust_client",
        "storage",
        "identity",
        "package_server",
        "package_server_debian",
        "package_server_rocky",
    ]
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
        f"- {job['role']}: {job['name']} "
        f"(env={job['environment']}, lanes={' '.join(job['lanes']) or '-'})"
        for job in plan["jobs"]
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
        *(f"- {p}" for p in paths),
        "",
        "Selection:",
        *(f"- {note}" for note in sel.notes),
        "",
        f"Planned jobs ({len(plan['jobs'])}, accounted_empty={str(plan['accounted_empty']).lower()}, "
        f"digest={plan['plan_digest'][:12]}):",
        *plan_lines,
        "",
        "Outputs:",
        *(f"- {name}={value}" for name, value in result.items() if name != "ci_plan"),
    ]
    print("\n".join(report))
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(summary, "a", encoding="utf-8") as out:
            out.write("### CI selection\n\n```text\n" + "\n".join(report) + "\n```\n")


if __name__ == "__main__":
    main()
