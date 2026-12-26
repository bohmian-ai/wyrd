#!/usr/bin/env python3
"""In-process declaration validation and routing self-tests for select-ci.py.

Loads locked `cargo metadata`, `mise.toml`, and workflow YAML once per process
so selector declarations, consumer closures, reviewed test-only and fixture
routes, combinations, and fail-closed fallbacks verify quickly without
repository-wide source scans.
"""

from __future__ import annotations

import copy
import importlib.util
import json
import os
import re
import subprocess
import sys
import tempfile
import tomllib
from collections import deque
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import yaml

SCRIPTS_DIR = Path(__file__).resolve().parent.parent
REPO_ROOT = SCRIPTS_DIR.parent.parent
sys.path.insert(0, str(SCRIPTS_DIR))
sys.dont_write_bytecode = True

_spec = importlib.util.spec_from_file_location("select_ci", SCRIPTS_DIR / "select-ci.py")
assert _spec is not None and _spec.loader is not None
select_ci = importlib.util.module_from_spec(_spec)
sys.modules["select_ci"] = select_ci
_spec.loader.exec_module(select_ci)

BASE_SHA = "1" * 40
HEAD_SHA = "2" * 40
MERGE_SHA = "3" * 40
CANDIDATE = {"base_sha": BASE_SHA, "head_sha": HEAD_SHA, "tested_sha": MERGE_SHA}
ALT_CANDIDATE = {"base_sha": "a" * 40, "head_sha": "b" * 40, "tested_sha": "c" * 40}

# Independently pinned owned Bifrost advice references (never derived from select_ci constants).
PINNED_BIFROST_ADVICE_REFERENCES: tuple[str, ...] = (
    ".agents/skills/wyrd-advise/references/olap-serving.md",
    ".agents/skills/wyrd-advise/references/iceberg.md",
    ".agents/skills/wyrd-advise/references/datafusion.md",
    ".agents/skills/wyrd-advise/references/arrow-analytical-interop.md",
    ".agents/skills/wyrd-advise/references/analytical-operations-reliability.md",
)

# Pinned first-parent file sets of #290 (78cce543a) and #291 (17a1551a5).
PR_290_COMMIT = "78cce543a"
PR_290_PATHS: tuple[str, ...] = (
    ".agents/skills/wyrd-deliver/SKILL.md",
    ".agents/skills/wyrd-implement/SKILL.md",
    ".agents/skills/wyrd-plan/SKILL.md",
    ".agents/skills/wyrd-task-review/SKILL.md",
    "architecture/bifrost-design.md",
    "architecture/wyrd-design.md",
    "architecture/wyrd-security-posture.md",
    "changes/spec-driven-development.md",
)
PR_291_COMMIT = "17a1551a5"
PR_291_PATHS: tuple[str, ...] = (
    "changes/active/ci-recovery/review.md",
    "changes/active/ci-recovery/tasks/TASK-009-nightly-and-recovery-exit.md",
    "changes/initiatives/test-gate-runtime/design.md",
    "changes/initiatives/test-gate-runtime/roadmap.md",
)


@dataclass(frozen=True)
class LoadedRepo:
    """Single-load snapshot of workspace metadata, mise tasks, and workflow YAML."""

    root: str
    metadata: dict[str, Any]
    workspace: Any
    tasks: dict[str, Any]
    shards: dict[str, list[str]]
    family_rules: dict[str, tuple[tuple[str, ...], tuple[str, ...], tuple[str, ...]]]
    bifrost_inner_lanes: list[str]
    workflow_commands: dict[str, list[str]]
    workflows: dict[str, dict[str, Any]]


def load_repo() -> LoadedRepo:
    """Load locked metadata, mise.toml, and workflow YAML once."""
    root = str(REPO_ROOT)
    metadata = select_ci.read_metadata(root)
    workspace = select_ci.Workspace(metadata)
    with (REPO_ROOT / "mise.toml").open("rb") as handle:
        tasks = tomllib.load(handle)["tasks"]
    shards = select_ci.gate_shards(root, tasks=tasks)
    workflows = {}
    for wf_name in ("lints-test.yml", "nightly.yml"):
        with (REPO_ROOT / ".github" / "workflows" / wf_name).open(encoding="utf-8") as handle:
            workflows[wf_name] = yaml.safe_load(handle)
    return LoadedRepo(
        root=root,
        metadata=metadata,
        workspace=workspace,
        tasks=tasks,
        shards=shards,
        family_rules=select_ci._load_family_rules(root),
        bifrost_inner_lanes=select_ci._load_bifrost_inner_lanes(root),
        workflow_commands=select_ci._load_workflow_job_commands(root),
        workflows=workflows,
    )


def plan_for(
    repo: LoadedRepo,
    paths: Sequence[str],
    *,
    event: str = "pull_request",
    root: str | None = None,
    metadata: dict[str, Any] | None = None,
    candidate: dict[str, str] | None = None,
) -> tuple[Any, dict[str, str], Any, dict[str, list[Any]]]:
    """Run select(), ci_jobs()/gate_jobs(), and build_plan() in-process."""
    effective_root = repo.root if root is None else root
    ws = repo.workspace if metadata is None else None
    sel, outputs = select_ci.select(
        list(paths),
        effective_root,
        metadata=metadata,
        workspace=ws,
    )
    full_gate = bool(sel.full_gate_reason)
    bifrost_only = bool(outputs.get("bifrost_only")) and not full_gate
    planned_ci = (
        select_ci.gate_jobs(effective_root, shards=repo.shards)
        if full_gate
        else select_ci.ci_jobs(sel, outputs, effective_root, shards=repo.shards)
    )
    plan, matrices = select_ci.build_plan(
        sel,
        outputs,
        planned_ci,
        root=effective_root,
        event=event,
        full_gate=full_gate,
        bifrost_only=bifrost_only,
        candidate=CANDIDATE if candidate is None else candidate,
        run_id=42,
        plan_attempt=1,
        tasks=repo.tasks,
        family_rules=repo.family_rules,
        bifrost_inner_lanes=repo.bifrost_inner_lanes,
        workflow_commands=repo.workflow_commands,
    )
    return sel, outputs, plan, matrices


def maybe_git_first_parent_diff(root: str, sha: str) -> tuple[str, ...] | None:
    """Return first-parent changed paths when `sha` and `sha^1` exist locally."""
    check = subprocess.run(
        ["git", "rev-parse", "--verify", "--quiet", f"{sha}^1^{{commit}}"],
        cwd=root,
        capture_output=True,
        text=True,
    )
    if check.returncode != 0:
        return None
    diff = subprocess.run(
        ["git", "diff", "--no-renames", "--name-only", f"{sha}^1", sha],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    )
    return tuple(line.strip() for line in diff.stdout.splitlines() if line.strip())


def effective_obligations(plan: Any, matrices: Mapping[str, list[Any]]) -> dict[str, Any]:
    """Return full effective CI obligations independent of SHAs and report text."""
    return {
        "full_gate": plan.full_gate,
        "bifrost_only": plan.bifrost_only,
        "accounted_empty": plan.accounted_empty,
        "changed_packages": plan.selection.changed_packages,
        "rust_packages": plan.selection.rust_packages,
        "lanes": plan.selection.lanes,
        "targets": plan.selection.targets,
        "features": plan.selection.features,
        "filters": plan.selection.filters,
        "matrices": {key: list(val) for key, val in matrices.items()},
        "jobs": [job.effective_spec() for job in plan.jobs],
    }


def independent_closure(
    metadata: Mapping[str, Any], seed_packages: Sequence[str]
) -> tuple[set[str], set[str]]:
    """Derive normal/build transitive consumers and direct dev consumers from raw metadata."""
    members = set(metadata["workspace_members"])
    pkgs = {pkg["name"]: pkg for pkg in metadata["packages"] if pkg["id"] in members}
    reverse_shipped: dict[str, set[str]] = {name: set() for name in pkgs}
    reverse_dev: dict[str, set[str]] = {name: set() for name in pkgs}
    for name, pkg in pkgs.items():
        for dep in pkg["dependencies"]:
            dep_name = dep["name"]
            if dep_name in pkgs and dep_name != name:
                if dep.get("kind") == "dev":
                    reverse_dev[dep_name].add(name)
                else:
                    reverse_shipped[dep_name].add(name)

    shipped: set[str] = set(seed_packages)
    queue: deque[str] = deque(seed_packages)
    while queue:
        cur = queue.popleft()
        for consumer in reverse_shipped[cur]:
            if consumer not in shipped:
                shipped.add(consumer)
                queue.append(consumer)
    affected = set(shipped)
    for pkg_name in shipped:
        affected.update(reverse_dev[pkg_name])
    return affected, shipped


def assert_full_gate_with_sdks_and_images(plan: Any, label: str) -> None:
    """Assert `plan` is an unfiltered full gate covering all shards, SDKs, UI, and images."""
    assert plan.full_gate is True, f"{label}: expected full_gate=True"
    assert plan.bifrost_only is False, f"{label}: expected bifrost_only=False"
    assert plan.selection.rust_packages == (), f"{label}: full gate must not filter rust_packages"
    names = {job.name for job in plan.jobs}
    required = {
        "ci (gate:checks)",
        "ci (gate:rust:families)",
        "ci (gate:rust:gateway)",
        "ci (gate:rust:bifrost)",
        "ci (gate:rust:journeys)",
        "ci (gate:storage)",
        "ci (gate:python)",
        "ci (gate:typescript)",
        "rust client (macos-15)",
        "typescript (macos-15)",
        "python (macos-15 / py3.13)",
        "python (ubuntu-24.04 / py3.14)",
        "ui",
        "image (ubuntu-24.04)",
        "image (ubuntu-24.04-arm)",
        "rocky bundle (amd64)",
        "image (rocky-9-amd64)",
    }
    assert names == required, f"{label}: unexpected full gate jobs {sorted(names)}"


def test_declaration_validation_and_mutation_proofs(repo: LoadedRepo) -> None:
    # Retired package must be absent from both identity package sets.
    assert "wyrd-auth-check" not in select_ci.IDENTITY_PACKAGES
    assert "wyrd-auth-check" not in select_ci.SPA_IDENTITY_PACKAGES

    # Live selector declarations must validate cleanly against locked metadata, mise.toml, workflows.
    errors = select_ci.validate_declarations(
        repo.metadata, repo.tasks, repo.workflows, repo.root
    )
    assert errors == [], f"selector declarations failed validation: {errors}"

    # Mutation (a): reintroducing retired package wyrd-auth-check fails naming the package and set.
    bad_sets = {
        **select_ci.DECLARED_PACKAGE_SETS,
        "IDENTITY_PACKAGES": {*select_ci.IDENTITY_PACKAGES, "wyrd-auth-check"},
    }
    errs = select_ci.validate_declarations(
        repo.metadata, repo.tasks, repo.workflows, repo.root, package_sets=bad_sets
    )
    assert any("wyrd-auth-check" in e and "IDENTITY_PACKAGES" in e for e in errs), errs

    # Mutation (b): missing Cargo target and wrong target root each fail naming the target.
    bad_meta_target = copy.deepcopy(repo.metadata)
    wt_pkg = next(p for p in bad_meta_target["packages"] if p["name"] == "wyrd-testing")
    wt_pkg["targets"] = [t for t in wt_pkg["targets"] if t["name"] != "server_registry"]
    errs = select_ci.validate_declarations(
        bad_meta_target, repo.tasks, repo.workflows, repo.root
    )
    assert any("wyrd-testing::server_registry" in e for e in errs), errs

    bad_meta_root = copy.deepcopy(repo.metadata)
    wt_pkg2 = next(p for p in bad_meta_root["packages"] if p["name"] == "wyrd-testing")
    for target in wt_pkg2["targets"]:
        if target["name"] == "server_platform":
            target["src_path"] = str(REPO_ROOT / "crates/wyrd/wyrd-testing/tests/moved/main.rs")
    errs = select_ci.validate_declarations(
        bad_meta_root, repo.tasks, repo.workflows, repo.root
    )
    assert any("wyrd-testing::server_platform" in e and "root mismatch" in e for e in errs), errs

    # Mutation (c): unavailable required feature (explicit target + family/Bifrost runner)
    # and undeclared Cargo target `required-features` each fail naming the feature.
    bad_meta_feat = copy.deepcopy(repo.metadata)
    wt_pkg3 = next(p for p in bad_meta_feat["packages"] if p["name"] == "wyrd-testing")
    wt_pkg3["features"].pop("storage-emulator")
    errs = select_ci.validate_declarations(
        bad_meta_feat, repo.tasks, repo.workflows, repo.root
    )
    assert any("storage-emulator" in e and "wyrd-testing" in e for e in errs), errs

    bad_meta_oracle_feat = copy.deepcopy(repo.metadata)
    oracle_pkg = next(p for p in bad_meta_oracle_feat["packages"] if p["name"] == "bifrost-oracle")
    oracle_pkg["features"].pop("test-support")
    errs = select_ci.validate_declarations(
        bad_meta_oracle_feat, repo.tasks, repo.workflows, repo.root
    )
    assert any("test-support" in e and "bifrost-oracle" in e for e in errs), errs

    bad_meta_req_feat = copy.deepcopy(repo.metadata)
    wt_pkg4 = next(p for p in bad_meta_req_feat["packages"] if p["name"] == "wyrd-testing")
    for target in wt_pkg4["targets"]:
        if target["name"] == "server_registry":
            target["required-features"] = ["bench"]
    errs = select_ci.validate_declarations(
        bad_meta_req_feat, repo.tasks, repo.workflows, repo.root
    )
    assert any("bench" in e and "server_registry" in e for e in errs), errs

    # Mutation (d): unresolved mise lane (direct selector lane or gate shard member)
    # fails naming the lane.
    bad_tasks = dict(repo.tasks)
    bad_tasks.pop("test:board:ui")
    errs = select_ci.validate_declarations(
        repo.metadata, bad_tasks, repo.workflows, repo.root
    )
    assert any("test:board:ui" in e for e in errs), errs

    bad_member_tasks = dict(repo.tasks)
    bad_member_tasks.pop("py:test:testing")
    errs = select_ci.validate_declarations(
        repo.metadata, bad_member_tasks, repo.workflows, repo.root
    )
    assert any("py:test:testing" in e and "gate:python" in e for e in errs), errs

    # Mutation (e): unresolved workflow consumer (missing role, undeclared output, or
    # unemitted `steps.filter.outputs.<name>` mapping) fails naming it.
    bad_wfs_role = copy.deepcopy(repo.workflows)
    bad_wfs_role["lints-test.yml"]["jobs"].pop("image-rocky")
    errs = select_ci.validate_declarations(
        repo.metadata, repo.tasks, bad_wfs_role, repo.root
    )
    assert any("image-rocky" in e for e in errs), errs

    bad_wfs_out = copy.deepcopy(repo.workflows)
    bad_wfs_out["lints-test.yml"]["jobs"]["changes"]["outputs"]["phantom_flag"] = (
        "${{ steps.filter.outputs.phantom_flag }}"
    )
    errs = select_ci.validate_declarations(
        repo.metadata, repo.tasks, bad_wfs_out, repo.root
    )
    assert any("phantom_flag" in e for e in errs), errs

    bad_wfs_step_map = copy.deepcopy(repo.workflows)
    bad_wfs_step_map["lints-test.yml"]["jobs"]["changes"]["outputs"]["rust_packages"] = (
        "${{ steps.filter.outputs.phantom_flag }}"
    )
    errs = select_ci.validate_declarations(
        repo.metadata, repo.tasks, bad_wfs_step_map, repo.root
    )
    assert any("phantom_flag" in e and "rust_packages" in e for e in errs), errs


def test_shipped_consumers_resolve_before_bifrost_shortcuts_and_isolate_cli_dev_edges(
    repo: LoadedRepo,
) -> None:
    # Independently derive wyrd-server-outbox closure from raw metadata and compare.
    expected_affected, expected_shipped = independent_closure(
        repo.metadata, ["wyrd-server-outbox"]
    )
    assert "wyrd-server" in expected_shipped
    assert "wyrd-cli" in expected_affected and "wyrd-cli" not in expected_shipped

    sel, outputs, plan, matrices = plan_for(
        repo, ["crates/wyrd/wyrd-server-outbox/src/lib.rs"]
    )
    assert plan.full_gate is False
    assert plan.bifrost_only is False
    assert set(outputs["rust_packages"].split()) == expected_affected
    assert "verify:bifrost" in sel.lanes
    assert "test:bifrost:gate" not in sel.lanes, "verify:bifrost must not duplicate test:bifrost:gate"

    jobs_by_name = {job.name: job for job in plan.jobs}
    required_jobs = {
        "ci (checks)",
        "ci (rust:families)",
        "ci (rust:gateway)",
        "ci (rust:journeys)",
        "ci (storage)",
        "ci (python)",
        "ci (typescript)",
        "ci (verify:bifrost)",
        "docs",
        "rust client (ubuntu-24.04)",
        "rust client (macos-15)",
        "typescript (ubuntu-24.04)",
        "typescript (macos-15)",
        "python (ubuntu-24.04 / py3.13)",
        "python (macos-15 / py3.13)",
        "python (ubuntu-24.04 / py3.14)",
        "image (ubuntu-24.04)",
        "image (ubuntu-24.04-arm)",
        "rocky bundle (amd64)",
        "image (rocky-9-amd64)",
    }
    assert required_jobs <= set(jobs_by_name), sorted(required_jobs - set(jobs_by_name))
    assert "ci (rust:bifrost)" not in jobs_by_name
    assert matrices["image_debian"] == ["ubuntu-24.04", "ubuntu-24.04-arm"]
    assert jobs_by_name["image (rocky-9-amd64)"].needs == ("build-rocky-bundle",)

    # Other shipped Bifrost crates and contracts also resolve downstream consumers without duplicating test:bifrost:gate.
    for path in (
        "crates/vala/bifrost-forge/src/forge/worker.rs",
        "crates/vala/bifrost-oracle/src/lib.rs",
        "crates/wyrd/wyrd-server-bifrost/src/oracle/peer_service.rs",
    ):
        s_sel, _, s_plan, _ = plan_for(repo, [path])
        s_names = {job.name for job in s_plan.jobs}
        assert s_plan.full_gate is False and s_plan.bifrost_only is False, path
        assert "verify:bifrost" in s_sel.lanes and "test:bifrost:gate" not in s_sel.lanes, path
        assert {"ci (verify:bifrost)", "ci (rust:families)", "image (ubuntu-24.04)", "image (ubuntu-24.04-arm)", "rocky bundle (amd64)", "image (rocky-9-amd64)"} <= s_names, path

    # Bifrost contract & SDK inputs retain ordinary contract/SDK checks alongside verify:bifrost.
    spec_sel, _, spec_plan, _ = plan_for(repo, ["crates/wyrd-spec/src/vala/error.rs"])
    assert spec_plan.full_gate is False and spec_plan.bifrost_only is False
    assert {"verify:bifrost", "codegen:check", "test:wyrd"} <= set(spec_sel.lanes)
    assert "test:bifrost:gate" not in spec_sel.lanes
    assert {"ui", "docs", "image (ubuntu-24.04)", "image (rocky-9-amd64)"} <= {j.name for j in spec_plan.jobs}

    # Direct CLI dev edge (wyrd-testing/src/lib.rs) tests wyrd-cli without propagating or selecting images.
    wt_affected, wt_shipped = independent_closure(repo.metadata, ["wyrd-testing"])
    assert "wyrd-cli" in wt_affected and "wyrd-cli" not in wt_shipped
    assert "wyrd-server" not in wt_affected
    wt_sel, wt_out, wt_plan, wt_matrices = plan_for(repo, ["crates/wyrd/wyrd-testing/src/lib.rs"])
    assert wt_plan.full_gate is False
    assert "wyrd-cli" in wt_out["rust_packages"].split()
    assert "wyrd-server" not in wt_out["rust_packages"].split()
    assert "test:local-dev:journey" in wt_sel.lanes
    assert any("test:quickstarts" in job.lanes for job in wt_plan.jobs)
    assert not wt_sel.flags.get("package_server")
    assert not wt_sel.flags.get("package_server_debian")
    assert not wt_sel.flags.get("package_server_rocky")
    assert wt_matrices["image_debian"] == []
    assert not ({j.role for j in wt_plan.jobs} & {"image", "build-rocky-bundle", "image-rocky"})

    # Shipped wyrd-cli and platform-specific image inputs still package the right platforms.
    _, _, cli_plan, _ = plan_for(repo, ["crates/wyrd/wyrd-cli/src/init.rs"])
    assert {"image (ubuntu-24.04)", "image (ubuntu-24.04-arm)", "rocky bundle (amd64)", "image (rocky-9-amd64)"} <= {j.name for j in cli_plan.jobs}
    _, _, deb_plan, _ = plan_for(repo, ["docker/official/debian/Dockerfile"])
    assert {j.name for j in deb_plan.jobs} == {"image (ubuntu-24.04)", "image (ubuntu-24.04-arm)"}
    _, _, rocky_plan, _ = plan_for(repo, ["docker/official/rocky/Dockerfile"])
    assert {j.name for j in rocky_plan.jobs} == {"rocky bundle (amd64)", "image (rocky-9-amd64)"}


def test_named_test_only_and_shared_fixture_routes(repo: LoadedRepo) -> None:
    origin_filter = "test(=pg_router_smoke::console_configured_origin)"
    transport_smoke_filter = (
        "test(/^(pg_bifrost_bulk_load_journeys|pg_grpc_ingest_smoke|pg_grpc_smoke"
        "|pg_merge_http_protected|pg_router_smoke)::/)"
    )

    # 1. pg_analytics.rs: owner checks + test:wyrd (wyrd-testing), no SDKs or images.
    _, out, plan, _ = plan_for(repo, ["crates/wyrd/wyrd-testing/tests/server_registry/pg_analytics.rs"])
    by_name = {j.name: j for j in plan.jobs}
    assert plan.full_gate is False and plan.bifrost_only is False
    assert set(by_name) == {"ci (checks)", "ci (rust:families)"}
    assert by_name["ci (checks)"].lanes == ("check", "check:deps")
    assert by_name["ci (rust:families)"].lanes == ("test:wyrd",)
    assert out["rust_packages"] == "wyrd-testing"
    assert by_name["ci (rust:families)"].packages == ("wyrd-testing",)

    # 2. identity_ui_e2e.rs: launcher_tests (test:wyrd), core board (test:board:ui),
    # provider board + identity/onboarding/usage (test:identity:ui with WYRD_UI_BOARD_SUITE=providers),
    # and container identity on Debian amd64/arm64 + Rocky bundle/image.
    _, out, plan, _ = plan_for(repo, ["crates/wyrd/wyrd-testing/tests/server_platform/identity_ui_e2e.rs"])
    by_name = {j.name: j for j in plan.jobs}
    assert plan.full_gate is False and plan.bifrost_only is False
    assert set(by_name) == {
        "ci (checks)",
        "ci (rust:families)",
        "ci (rust:journeys)",
        "image (ubuntu-24.04)",
        "image (ubuntu-24.04-arm)",
        "rocky bundle (amd64)",
        "image (rocky-9-amd64)",
    }
    assert by_name["ci (checks)"].lanes == ("check", "check:deps")
    assert by_name["ci (rust:families)"].lanes == ("test:wyrd",)
    assert out["rust_packages"] == "wyrd-testing"
    journeys = by_name["ci (rust:journeys)"]
    assert set(journeys.lanes) == {"test:identity:ui", "test:board:ui"}

    def assert_distinct_board_suites(tasks_map: Mapping[str, Any]) -> None:
        _, _, board_filters = select_ci.extract_lane_selection(
            ["test:board:ui"],
            tasks=dict(tasks_map),
            family_rules=repo.family_rules,
            bifrost_inner_lanes=repo.bifrost_inner_lanes,
            family_packages={},
            effective_rust_packages=set(),
            full_gate=False,
            root=repo.root,
        )
        assert "test(=identity_ui_e2e::board_ui_journey)" in board_filters, (
            f"test:board:ui missing default board_ui_journey: {board_filters}"
        )
        assert "WYRD_UI_BOARD_SUITE=providers" not in board_filters, (
            f"test:board:ui must not set WYRD_UI_BOARD_SUITE=providers: {board_filters}"
        )
        board_run = str(tasks_map["test:board:ui"].get("run", ""))
        board_env = tasks_map["test:board:ui"].get("env", {}) or {}
        assert board_env.get("WYRD_UI_BOARD_SUITE") != "providers", board_env
        assert "WYRD_UI_BOARD_SUITE=providers" not in board_run, (
            f"test:board:ui command body must not set WYRD_UI_BOARD_SUITE=providers: {board_run}"
        )
        assert any(
            "cargo nextest run" in line
            and "test(=identity_ui_e2e::board_ui_journey)" in line
            for line in board_run.splitlines()
        ), f"test:board:ui must run board_ui_journey on the default suite: {board_run}"

        _, _, identity_ui_filters = select_ci.extract_lane_selection(
            ["test:identity:ui"],
            tasks=dict(tasks_map),
            family_rules=repo.family_rules,
            bifrost_inner_lanes=repo.bifrost_inner_lanes,
            family_packages={},
            effective_rust_packages=set(),
            full_gate=False,
            root=repo.root,
        )
        assert "test(=identity_ui_e2e::board_ui_journey)" in identity_ui_filters, identity_ui_filters
        assert "WYRD_UI_BOARD_SUITE=providers" in identity_ui_filters, identity_ui_filters
        for case_name in ("production_ui_journey", "onboarding_ui_journey", "usage_ui_journey"):
            assert any(case_name in f for f in identity_ui_filters), (case_name, identity_ui_filters)

        # Verify `WYRD_UI_BOARD_SUITE=providers` is attached specifically to the
        # `board_ui_journey` invocation inside `test:identity:ui:suite`, not merely
        # present elsewhere in the lane.
        assert "test:identity:ui:inner" in str(tasks_map["test:identity:ui"].get("run", ""))
        assert "test:identity:ui:suite" in str(tasks_map["test:identity:ui:inner"].get("run", ""))
        suite_run = str(tasks_map["test:identity:ui:suite"].get("run", ""))
        assert any(
            "WYRD_UI_BOARD_SUITE=providers" in line
            and "cargo nextest run" in line
            and "test(=identity_ui_e2e::board_ui_journey)" in line
            for line in suite_run.splitlines()
        ), f"test:identity:ui:suite must attach WYRD_UI_BOARD_SUITE=providers to board_ui_journey: {suite_run}"
        assert any(
            "cargo nextest run" in line
            and "production_ui_journey" in line
            and "onboarding_ui_journey" in line
            and "usage_ui_journey" in line
            for line in suite_run.splitlines()
        ), f"test:identity:ui:suite must run production/onboarding/usage journeys: {suite_run}"

    assert_distinct_board_suites(repo.tasks)
    # Removing the default board command from test:board:ui must fail the independent suite check.
    mutated_tasks = copy.deepcopy(repo.tasks)
    mutated_tasks["test:board:ui"]["run"] = "true"
    try:
        assert_distinct_board_suites(mutated_tasks)
    except AssertionError as err:
        assert "board_ui_journey" in str(err), err
    else:
        raise AssertionError("removing default board command from test:board:ui must fail")

    # Exporting WYRD_UI_BOARD_SUITE=providers anywhere in test:board:ui must fail.
    mutated_board_export = copy.deepcopy(repo.tasks)
    mutated_board_export["test:board:ui"]["run"] = (
        "export WYRD_UI_BOARD_SUITE=providers\n" + str(mutated_board_export["test:board:ui"]["run"])
    )
    try:
        assert_distinct_board_suites(mutated_board_export)
    except AssertionError as err:
        assert "WYRD_UI_BOARD_SUITE=providers" in str(err), err
    else:
        raise AssertionError("exporting WYRD_UI_BOARD_SUITE=providers in test:board:ui must fail")

    # Moving WYRD_UI_BOARD_SUITE=providers onto the neighboring identity command must fail.
    mutated_suite = copy.deepcopy(repo.tasks)
    orig_suite_run = str(mutated_suite["test:identity:ui:suite"]["run"])
    moved_lines: list[str] = []
    for line in orig_suite_run.splitlines():
        if "production_ui_journey" in line:
            moved_lines.append("WYRD_UI_BOARD_SUITE=providers " + line)
        elif "board_ui_journey" in line:
            moved_lines.append(line.replace("WYRD_UI_BOARD_SUITE=providers ", ""))
        else:
            moved_lines.append(line)
    mutated_suite["test:identity:ui:suite"]["run"] = "\n".join(moved_lines)
    try:
        assert_distinct_board_suites(mutated_suite)
    except AssertionError as err:
        assert "WYRD_UI_BOARD_SUITE=providers" in str(err), err
    else:
        raise AssertionError("moving WYRD_UI_BOARD_SUITE=providers off board_ui_journey must fail")

    for img_name in ("image (ubuntu-24.04)", "image (ubuntu-24.04-arm)", "image (rocky-9-amd64)"):
        assert "test:identity:ui:container" in by_name[img_name].lanes
        assert "test(=identity_ui_e2e::production_ui_container_journey)" in by_name[img_name].filters

    # 3. storage_e2e.rs: common checks + test:storage:matrix with storage-emulator.
    _, _, plan, _ = plan_for(repo, ["crates/wyrd/wyrd-testing/tests/server_registry/storage_e2e.rs"])
    by_name = {j.name: j for j in plan.jobs}
    assert plan.full_gate is False and plan.bifrost_only is False
    assert set(by_name) == {"ci (checks)", "ci (storage)"}
    assert by_name["ci (checks)"].lanes == ("check", "check:deps")
    assert by_name["ci (storage)"].lanes == ("test:storage:matrix",)
    assert "storage-emulator" in by_name["ci (storage)"].features
    assert "--test server_registry" in by_name["ci (storage)"].targets
    storage_filters = " ".join(by_name["ci (storage)"].filters)
    for token in ("local_client_server_round_trip", "s3_multipart_e2e", "gcs_multipart_e2e", "azure_multipart_e2e"):
        assert token in storage_filters, storage_filters

    # 4. startup_image_journey.rs: common checks + Debian amd64/arm64 + Rocky bundle/image.
    _, _, plan, _ = plan_for(repo, ["crates/wyrd/wyrd-testing/tests/server_transport/startup_image_journey.rs"])
    by_name = {j.name: j for j in plan.jobs}
    assert plan.full_gate is False and plan.bifrost_only is False
    assert set(by_name) == {
        "ci (checks)",
        "image (ubuntu-24.04)",
        "image (ubuntu-24.04-arm)",
        "rocky bundle (amd64)",
        "image (rocky-9-amd64)",
    }
    assert by_name["ci (checks)"].lanes == ("check", "check:deps")
    for img_name in ("image (ubuntu-24.04)", "image (ubuntu-24.04-arm)", "image (rocky-9-amd64)"):
        assert "test:server:startup" in by_name[img_name].lanes
        assert "test(=startup_image_journey::startup_image_write)" in by_name[img_name].filters
        assert "test(=startup_image_journey::startup_image_verify)" in by_name[img_name].filters

    # 5 & 6. Self-contained Scribe write_read.rs, moved Bifrost server_transport smoke modules
    # (including reviewed submodule forge_passes.rs), and Bifrost docs/advice references.
    bifrost_only_inputs = (
        "crates/wyrd/wyrd-testing/tests/bifrost/scribe/write_read.rs",
        "crates/wyrd/wyrd-testing/tests/server_transport/pg_bifrost_bulk_load_journeys.rs",
        "crates/wyrd/wyrd-testing/tests/server_transport/pg_grpc_ingest_smoke.rs",
        "crates/wyrd/wyrd-testing/tests/server_transport/pg_grpc_smoke.rs",
        "crates/wyrd/wyrd-testing/tests/server_transport/pg_merge_http_protected.rs",
        "crates/wyrd/wyrd-testing/tests/server_transport/pg_router_smoke.rs",
        "crates/wyrd/wyrd-testing/tests/server_transport/pg_router_smoke/forge_passes.rs",
        "architecture/bifrost-design.md",
        ".agents/skills/wyrd-advise/references/olap-serving.md",
        ".agents/skills/wyrd-advise/references/iceberg.md",
        ".agents/skills/wyrd-advise/references/datafusion.md",
        ".agents/skills/wyrd-advise/references/arrow-analytical-interop.md",
        ".agents/skills/wyrd-advise/references/analytical-operations-reliability.md",
    )
    for path in bifrost_only_inputs:
        _, _, b_plan, _ = plan_for(repo, [path])
        assert b_plan.full_gate is False and b_plan.bifrost_only is True, path
        assert [j.name for j in b_plan.jobs] == ["ci (bifrost)"], path
        b_job = b_plan.jobs[0]
        assert b_job.lanes == ("verify:bifrost",), path
        assert transport_smoke_filter in b_job.filters, path
        assert origin_filter in b_job.filters, path
        assert "test:ingress:journey" not in b_job.lanes, path

    # 7a. Explicit shared identity fixtures and launcher reach all four identity environments.
    for path in (
        "tests/fixtures/identity/keycloak-realm.json",
        "tests/fixtures/identity/keycloak-realm-2.json",
        "tests/fixtures/identity/dex-config.yaml",
        "scripts/identity/with-identity-providers.sh",
    ):
        _, _, id_plan, _ = plan_for(repo, [path])
        id_by_name = {j.name: j for j in id_plan.jobs}
        assert id_plan.full_gate is False and id_plan.bifrost_only is False, path
        assert set(id_by_name) == {
            "ci (checks)",
            "ci (rust:journeys)",
            "image (ubuntu-24.04)",
            "image (ubuntu-24.04-arm)",
            "rocky bundle (amd64)",
            "image (rocky-9-amd64)",
        }, path
        assert id_by_name["ci (rust:journeys)"].lanes == (
            "test:identity:journey",
            "test:identity:ui",
            "test:board:ui",
        ), path

    # 7b. connect-github.mdx retains docs + wyrd-cli & wyrd-server test:wyrd without shipping images.
    _, out, plan, _ = plan_for(repo, ["docs/src/content/docs/operate/connect-github.mdx"])
    by_name = {j.name: j for j in plan.jobs}
    assert plan.full_gate is False
    assert set(by_name) == {"ci (checks)", "ci (rust:families)", "docs"}
    assert out["rust_packages"] == "wyrd-cli wyrd-server"
    assert by_name["ci (rust:families)"].lanes == ("test:wyrd",)

    # 7c. pre_tenant_mount_operations.txt reaches wyrd-testing test:wyrd without images or SDKs.
    _, out, plan, _ = plan_for(
        repo, ["crates/wyrd/wyrd-testing/tests/server_transport/pre_tenant_mount_operations.txt"]
    )
    by_name = {j.name: j for j in plan.jobs}
    assert plan.full_gate is False
    assert set(by_name) == {"ci (checks)", "ci (rust:families)"}
    assert out["rust_packages"] == "wyrd-testing"


def test_combinations_and_fail_closed_fallbacks(repo: LoadedRepo) -> None:
    # Multiple known test inputs combine cleanly.
    _, out, plan, _ = plan_for(
        repo,
        [
            "crates/wyrd/wyrd-testing/tests/server_registry/pg_analytics.rs",
            "crates/wyrd/wyrd-testing/tests/server_registry/storage_e2e.rs",
        ],
    )
    assert plan.full_gate is False
    assert {j.name for j in plan.jobs} == {"ci (checks)", "ci (rust:families)", "ci (storage)"}
    assert out["rust_packages"] == "wyrd-testing"

    # Shared fixture + test input combine across all consuming environments.
    _, out, plan, _ = plan_for(
        repo,
        [
            "docs/src/content/docs/operate/connect-github.mdx",
            "crates/wyrd/wyrd-testing/tests/server_transport/startup_image_journey.rs",
        ],
    )
    assert plan.full_gate is False
    assert {j.name for j in plan.jobs} == {
        "ci (checks)",
        "ci (rust:families)",
        "docs",
        "image (ubuntu-24.04)",
        "image (ubuntu-24.04-arm)",
        "rocky bundle (amd64)",
        "image (rocky-9-amd64)",
    }
    assert out["rust_packages"] == "wyrd-cli wyrd-server"

    # Test + shipped input yields full union across environments.
    _, out, plan, _ = plan_for(
        repo,
        [
            "crates/wyrd/wyrd-testing/tests/server_registry/storage_e2e.rs",
            "crates/wyrd/wyrd/src/lib.rs",
        ],
    )
    assert plan.full_gate is False
    assert {j.name for j in plan.jobs} == {"ci (checks)", "ci (rust:families)", "ci (storage)", "docs"}
    assert out["rust_packages"] == "wyrd"

    _, out, plan, _ = plan_for(
        repo,
        [
            "crates/wyrd/wyrd-testing/tests/server_registry/pg_analytics.rs",
            "crates/wyrd/wyrd-cli/src/init.rs",
        ],
    )
    assert plan.full_gate is False
    assert {"wyrd-testing", "wyrd-cli"} <= set(out["rust_packages"].split())
    assert {"ci (rust:families)", "ci (rust:journeys)", "image (ubuntu-24.04)", "image (rocky-9-amd64)"} <= {
        j.name for j in plan.jobs
    }

    # Mixed Bifrost + other Rust (including two explicit test-only files) selects full gate.
    _, _, plan, _ = plan_for(
        repo,
        [
            "crates/wyrd/wyrd-testing/tests/bifrost/scribe/write_read.rs",
            "crates/wyrd/wyrd-testing/tests/server_registry/pg_analytics.rs",
        ],
    )
    assert_full_gate_with_sdks_and_images(plan, "mixed scribe write_read + pg_analytics")

    # Global inputs, unclassified files under tests/ and crate tests/, and deleted paths fail closed.
    fail_closed_cases: tuple[tuple[str, list[str]], ...] = (
        ("global Cargo.lock", ["Cargo.lock"]),
        ("global docker-compose.yml", ["docker-compose.yml"]),
        ("unknown top-level tests file", ["tests/unknown.txt"]),
        ("unknown identity fixture", ["tests/fixtures/identity/unknown.sh"]),
        ("unclassified wyrd-testing registry test", ["crates/wyrd/wyrd-testing/tests/server_registry/pg_card_declaration_route.rs"]),
        ("unclassified wyrd-testing main root", ["crates/wyrd/wyrd-testing/tests/server_platform/main.rs"]),
        ("unclassified wyrd-testing bench target", ["crates/wyrd/wyrd-testing/tests/bifrost/scribe_bench/main.rs"]),
        ("unclassified wyrd-testing helper", ["crates/wyrd/wyrd-testing/tests/unknown_helper.rs"]),
        ("unclassified wyrd-cli test", ["crates/wyrd/wyrd-cli/tests/unknown.rs"]),
        ("unclassified wyrd-client test", ["crates/shared/wyrd-client/tests/integration/transport/http.rs"]),
        ("deleted crate path", ["crates/wyrd/wyrd-retired/src/lib.rs"]),
        ("deleted smoke submodule", ["crates/wyrd/wyrd-testing/tests/server_transport/pg_router_smoke/deleted_sub.rs"]),
    )
    for label, paths in fail_closed_cases:
        _, _, f_plan, _ = plan_for(repo, paths)
        assert_full_gate_with_sdks_and_images(f_plan, label)

    # Unreviewed submodule under pg_router_smoke/ fails closed even when present on disk.
    with tempfile.TemporaryDirectory() as tmp_root:
        new_helper = (
            Path(tmp_root)
            / "crates/wyrd/wyrd-testing/tests/server_transport/pg_router_smoke/new_helper.rs"
        )
        new_helper.parent.mkdir(parents=True, exist_ok=True)
        new_helper.write_text("// unreviewed helper\n", encoding="utf-8")
        sel, _, helper_plan, _ = plan_for(
            repo,
            ["crates/wyrd/wyrd-testing/tests/server_transport/pg_router_smoke/new_helper.rs"],
            root=tmp_root,
        )
        assert "unclassified test path" in sel.full_gate_reason, sel.full_gate_reason
        assert_full_gate_with_sdks_and_images(helper_plan, "unreviewed pg_router_smoke/new_helper.rs")

    # Removing wyrd-server-outbox from workspace metadata fails closed before BIFROST_ONLY matching.
    no_outbox_meta = copy.deepcopy(repo.metadata)
    outbox_ids = {p["id"] for p in no_outbox_meta["packages"] if p["name"] == "wyrd-server-outbox"}
    no_outbox_meta["workspace_members"] = [
        mid for mid in no_outbox_meta["workspace_members"] if mid not in outbox_ids
    ]
    sel, _, missing_outbox_plan, _ = plan_for(
        repo,
        ["crates/wyrd/wyrd-server-outbox/src/lib.rs"],
        metadata=no_outbox_meta,
    )
    assert "not owned by a workspace package" in sel.full_gate_reason, sel.full_gate_reason
    assert_full_gate_with_sdks_and_images(missing_outbox_plan, "wyrd-server-outbox absent from metadata")

    # Overlapping workspace package ownership on an explicit test path (pg_analytics.rs) fails closed.
    overlap_wt_meta = copy.deepcopy(repo.metadata)
    overlap_wt_meta["workspace_members"].append("overlap-wyrd-testing")
    overlap_wt_meta["packages"].append(
        {
            "id": "overlap-wyrd-testing",
            "name": "wyrd-testing-shadow",
            "manifest_path": f"{repo.root}/crates/wyrd/wyrd-testing/tests/Cargo.toml",
            "dependencies": [],
        }
    )
    sel, _, overlap_wt_plan, _ = plan_for(
        repo,
        ["crates/wyrd/wyrd-testing/tests/server_registry/pg_analytics.rs"],
        metadata=overlap_wt_meta,
    )
    assert "ambiguous package ownership" in sel.full_gate_reason, sel.full_gate_reason
    assert_full_gate_with_sdks_and_images(overlap_wt_plan, "overlapping ownership on pg_analytics.rs")

    # Deleted explicit test/fixture (absent on disk in root) fails closed to full gate.
    with tempfile.TemporaryDirectory() as empty_root:
        for deleted_path in (
            "crates/wyrd/wyrd-testing/tests/server_registry/pg_analytics.rs",
            "tests/fixtures/identity/dex-config.yaml",
        ):
            _, _, d_plan, _ = plan_for(repo, [deleted_path], root=empty_root)
            assert_full_gate_with_sdks_and_images(d_plan, f"deleted {deleted_path}")

    # Ambiguous package ownership (duplicate and nested/overlapping dirs) fails closed.
    for desc, pkgs in (
        (
            "duplicate package directory",
            [
                {"id": "a", "name": "pkg-a", "manifest_path": f"{repo.root}/crates/dup/Cargo.toml", "dependencies": []},
                {"id": "b", "name": "pkg-b", "manifest_path": f"{repo.root}/crates/dup/Cargo.toml", "dependencies": []},
            ],
        ),
        (
            "overlapping nested package directory",
            [
                {"id": "a", "name": "pkg-outer", "manifest_path": f"{repo.root}/crates/outer/Cargo.toml", "dependencies": []},
                {"id": "b", "name": "pkg-inner", "manifest_path": f"{repo.root}/crates/outer/inner/Cargo.toml", "dependencies": []},
            ],
        ),
    ):
        ambig_meta = {
            "workspace_root": repo.root,
            "workspace_members": ["a", "b"],
            "packages": pkgs,
        }
        target_file = (
            "crates/dup/src/lib.rs" if "duplicate" in desc else "crates/outer/inner/src/lib.rs"
        )
        sel, _, a_plan, _ = plan_for(repo, [target_file], metadata=ambig_meta)
        assert "ambiguous package ownership" in sel.full_gate_reason, sel.full_gate_reason
        assert_full_gate_with_sdks_and_images(a_plan, desc)

    # Unreadable metadata fails closed to full gate with all SDKs and images.
    old_override = os.environ.get("WYRD_CARGO_METADATA")
    try:
        os.environ["WYRD_CARGO_METADATA"] = "/nonexistent/wyrd-metadata.json"
        sel, outputs = select_ci.select(["crates/wyrd/wyrd/src/lib.rs"], repo.root)
        assert "cannot read the workspace graph" in sel.full_gate_reason
        u_plan, _ = select_ci.build_plan(
            sel,
            outputs,
            select_ci.gate_jobs(repo.root, shards=repo.shards),
            root=repo.root,
            event="pull_request",
            full_gate=True,
            bifrost_only=False,
            candidate=CANDIDATE,
            run_id=42,
            plan_attempt=1,
            tasks=repo.tasks,
            family_rules=repo.family_rules,
            bifrost_inner_lanes=repo.bifrost_inner_lanes,
            workflow_commands=repo.workflow_commands,
        )
        assert_full_gate_with_sdks_and_images(u_plan, "unreadable metadata")
    finally:
        if old_override is None:
            os.environ.pop("WYRD_CARGO_METADATA", None)
        else:
            os.environ["WYRD_CARGO_METADATA"] = old_override


def test_positive_ownership_before_neutral_exclusion_and_historical_prs(
    repo: LoadedRepo,
) -> None:
    # Verify all five independently pinned Bifrost advice references and
    # architecture/bifrost-design.md retain verify:bifrost alone, with neutral
    # records, and alongside other non-Rust product inputs like docs/src/index.mdx.
    owned_bifrost_docs = ("architecture/bifrost-design.md", *PINNED_BIFROST_ADVICE_REFERENCES)
    assert len(PINNED_BIFROST_ADVICE_REFERENCES) == 5
    for doc_path in owned_bifrost_docs:
        assert (Path(repo.root) / doc_path).is_file(), f"missing owned Bifrost doc {doc_path}"
        _, _, alone_plan, alone_matrices = plan_for(repo, [doc_path])
        assert alone_plan.full_gate is False and alone_plan.bifrost_only is True, doc_path
        assert alone_plan.accounted_empty is False, doc_path
        assert [j.name for j in alone_plan.jobs] == ["ci (bifrost)"], doc_path
        assert alone_plan.jobs[0].lanes == ("verify:bifrost",), doc_path

        # Adding neutral records preserves bifrost_only=True and identical obligations.
        _, _, with_neutral_plan, with_neutral_matrices = plan_for(
            repo,
            [
                doc_path,
                "changes/active/example/review.md",
                ".agents/skills/wyrd-implement/SKILL.md",
                "README.md",
            ],
            candidate=ALT_CANDIDATE,
        )
        assert effective_obligations(with_neutral_plan, with_neutral_matrices) == effective_obligations(
            alone_plan, alone_matrices
        ), doc_path

        # Combining with docs/src/index.mdx retains BOTH verify:bifrost AND docs.
        _, _, with_docs_plan, _ = plan_for(repo, [doc_path, "docs/src/index.mdx"])
        assert with_docs_plan.full_gate is False and with_docs_plan.bifrost_only is False, doc_path
        by_name = {j.name: j for j in with_docs_plan.jobs}
        assert set(by_name) == {"ci (checks)", "ci (verify:bifrost)", "docs"}, (doc_path, sorted(by_name))
        assert by_name["ci (verify:bifrost)"].lanes == ("verify:bifrost",), doc_path
        assert by_name["docs"].lanes == ("docs:check",), doc_path

        # Mixing an owned Bifrost doc with unrelated Rust fails closed to the full gate.
        _, _, mixed_plan, _ = plan_for(repo, [doc_path, "crates/wyrd/wyrd/src/lib.rs"])
        assert_full_gate_with_sdks_and_images(mixed_plan, f"mixed {doc_path} + wyrd/src/lib.rs")

    # Mutation proof: dropping any of the 5 advice references or bifrost-design.md
    # from BIFROST_ONLY fails both validation and routing assertions.
    original_pattern = select_ci.BIFROST_ONLY
    for dropped_path in owned_bifrost_docs:
        stripped = re.compile(rf"(?!{re.escape(dropped_path)}$){original_pattern.pattern}")
        val_errs = select_ci.validate_declarations(
            repo.metadata,
            repo.tasks,
            repo.workflows,
            repo.root,
            bifrost_only_pattern=stripped,
        )
        assert any(dropped_path in err for err in val_errs), (dropped_path, val_errs)
        try:
            select_ci.BIFROST_ONLY = stripped
            _, _, dropped_plan, _ = plan_for(repo, [dropped_path])
            assert dropped_plan.bifrost_only is False and dropped_plan.accounted_empty is True, (
                f"expected removing {dropped_path} from BIFROST_ONLY to lose verify:bifrost"
            )
        finally:
            select_ci.BIFROST_ONLY = original_pattern

    # Cross-check #290 and #291 pinned fixtures against Git when full history is present;
    # shallow single-commit checkouts still verify the pinned fixtures cleanly.
    git_290 = maybe_git_first_parent_diff(repo.root, PR_290_COMMIT)
    if git_290 is not None:
        assert git_290 == PR_290_PATHS, f"#290 diff mismatch: {git_290}"
    git_291 = maybe_git_first_parent_diff(repo.root, PR_291_COMMIT)
    if git_291 is not None:
        assert git_291 == PR_291_PATHS, f"#291 diff mismatch: {git_291}"

    # #290 includes architecture/bifrost-design.md alongside neutral skill/arch/changes docs.
    _, _, plan_290, _ = plan_for(repo, PR_290_PATHS)
    assert plan_290.full_gate is False
    assert plan_290.bifrost_only is True
    assert plan_290.accounted_empty is False
    assert [j.name for j in plan_290.jobs] == ["ci (bifrost)"]
    assert plan_290.jobs[0].lanes == ("verify:bifrost",)

    # #291 touches only delivery records -> explicit accounted_empty=True product plan.
    _, _, plan_291, matrices_291 = plan_for(repo, PR_291_PATHS)
    assert plan_291.full_gate is False
    assert plan_291.bifrost_only is False
    assert plan_291.accounted_empty is True
    assert plan_291.jobs == ()
    assert all(val == [] for val in matrices_291.values())

    # Every explicitly approved neutral category alone produces an accounted empty plan.
    neutral_only_cases: tuple[tuple[str, Sequence[str]], ...] = (
        ("delivery records (all allowed extensions)", (
            "changes/active/example/spec.md",
            "changes/active/example/metrics.csv",
            "changes/active/example/cases.json",
            "changes/active/example/events.jsonl",
            "changes/active/example/notes.txt",
            "changes/active/example/meta.yaml",
            "changes/active/example/meta.yml",
        )),
        ("ordinary root prose", ("README.md", "TESTING.md", "AGENTS.md")),
        ("ordinary architecture notes", ("architecture/wyrd-design.md", "architecture/operations/runbooks.md")),
        ("instruction-only skill edit", (".agents/skills/wyrd-implement/SKILL.md",)),
        ("unowned skill reference prose", (
            ".agents/skills/wyrd-advise/references/evaluation.md",
            ".agents/skills/wyrd-ui/references/wyrd-working-map.md",
        )),
        ("skill agent metadata", (".agents/skills/wyrd-implement/agents/openai.yaml",)),
    )
    for label, paths in neutral_only_cases:
        _, _, n_plan, n_matrices = plan_for(repo, paths)
        assert n_plan.full_gate is False, label
        assert n_plan.bifrost_only is False, label
        assert n_plan.accounted_empty is True, label
        assert n_plan.jobs == (), label
        assert all(val == [] for val in n_matrices.values()), label

    # Verify $GITHUB_STEP_SUMMARY keeps every changed path (including neutral ones) visible.
    with tempfile.TemporaryDirectory() as tmp:
        tmp_path = Path(tmp)
        meta_file = tmp_path / "metadata.json"
        meta_file.write_text(json.dumps(repo.metadata), encoding="utf-8")
        for label, paths, expect_token in (
            ("#290", PR_290_PATHS, "ci (bifrost)"),
            ("#291", PR_291_PATHS, "accounted_empty=true"),
        ):
            changed_file = tmp_path / f"{label}.changed"
            out_file = tmp_path / f"{label}.out"
            summary_file = tmp_path / f"{label}.summary"
            changed_file.write_text("\n".join(paths) + "\n", encoding="utf-8")
            env = {
                **os.environ,
                "WYRD_CARGO_METADATA": str(meta_file),
                "WYRD_EVENT_NAME": "pull_request",
                "WYRD_CHANGE_BASE": BASE_SHA,
                "WYRD_CHANGE_HEAD": HEAD_SHA,
                "WYRD_TESTED_SHA": MERGE_SHA,
                "GITHUB_OUTPUT": str(out_file),
                "GITHUB_STEP_SUMMARY": str(summary_file),
                "GITHUB_RUN_ID": "42",
                "GITHUB_RUN_ATTEMPT": "1",
            }
            subprocess.run(
                [sys.executable, str(SCRIPTS_DIR / "select-ci.py"), str(changed_file)],
                cwd=repo.root,
                env=env,
                check=True,
                stdout=subprocess.DEVNULL,
            )
            summary_text = summary_file.read_text(encoding="utf-8")
            for p in paths:
                assert f"- {p}" in summary_text, f"{label} summary missing path {p}"
            assert expect_token in summary_text, f"{label} summary missing {expect_token}"


def test_parameterized_neutral_record_invariance_and_unknown_directory_fail_closed(
    repo: LoadedRepo,
) -> None:
    # Neutral additions, deletions (absent from disk), renames (old + new paths),
    # ordinary prose, skill instructions, unowned references, and agent metadata.
    neutral_perturbations: tuple[str, ...] = (
        "changes/active/ci-selection/review.md",
        "changes/active/ci-selection/tasks/TASK-003-merge-diff-and-records.md",
        "changes/completed/2026/ci-recovery.md",
        "changes/active/example/evidence.json",
        "changes/active/example/cases.jsonl",
        "changes/active/example/metrics.csv",
        "changes/active/example/notes.txt",
        "changes/active/example/meta.yaml",
        "changes/active/example/meta.yml",
        # Deleted neutral paths absent on disk must remain neutral, never fail closed.
        "changes/active/example/deleted-review.md",
        "changes/completed/2025/deleted-completion.md",
        "architecture/deleted-note.md",
        ".agents/skills/deleted-skill/SKILL.md",
        # Neutral rename pair (as emitted by --no-renames).
        "changes/active/example/old-task-record.md",
        "changes/completed/2026/renamed-completion-record.md",
        # Ordinary root prose, architecture notes, skill instructions, refs, agent metadata.
        "README.md",
        "architecture/wyrd-design.md",
        ".agents/skills/wyrd-deliver/SKILL.md",
        ".agents/skills/wyrd-advise/references/evaluation.md",
        ".agents/skills/wyrd-implement/agents/openai.yaml",
    )
    assert not (Path(repo.root) / "changes/active/example/deleted-review.md").exists()

    named_routes: tuple[tuple[str, tuple[str, ...]], ...] = (
        ("wyrd-server-outbox/src/lib.rs", ("crates/wyrd/wyrd-server-outbox/src/lib.rs",)),
        ("scribe/write_read.rs", ("crates/wyrd/wyrd-testing/tests/bifrost/scribe/write_read.rs",)),
        ("pg_analytics.rs", ("crates/wyrd/wyrd-testing/tests/server_registry/pg_analytics.rs",)),
        ("identity_ui_e2e.rs", ("crates/wyrd/wyrd-testing/tests/server_platform/identity_ui_e2e.rs",)),
        ("storage_e2e.rs", ("crates/wyrd/wyrd-testing/tests/server_registry/storage_e2e.rs",)),
        ("startup_image_journey.rs", ("crates/wyrd/wyrd-testing/tests/server_transport/startup_image_journey.rs",)),
        ("pg_router_smoke.rs", ("crates/wyrd/wyrd-testing/tests/server_transport/pg_router_smoke.rs",)),
        ("pg_bifrost_bulk_load_journeys.rs", ("crates/wyrd/wyrd-testing/tests/server_transport/pg_bifrost_bulk_load_journeys.rs",)),
        ("pg_grpc_ingest_smoke.rs", ("crates/wyrd/wyrd-testing/tests/server_transport/pg_grpc_ingest_smoke.rs",)),
        ("pg_grpc_smoke.rs", ("crates/wyrd/wyrd-testing/tests/server_transport/pg_grpc_smoke.rs",)),
        ("pg_merge_http_protected.rs", ("crates/wyrd/wyrd-testing/tests/server_transport/pg_merge_http_protected.rs",)),
        ("pg_router_smoke/forge_passes.rs", ("crates/wyrd/wyrd-testing/tests/server_transport/pg_router_smoke/forge_passes.rs",)),
        ("keycloak-realm.json", ("tests/fixtures/identity/keycloak-realm.json",)),
        ("keycloak-realm-2.json", ("tests/fixtures/identity/keycloak-realm-2.json",)),
        ("dex-config.yaml", ("tests/fixtures/identity/dex-config.yaml",)),
        ("with-identity-providers.sh", ("scripts/identity/with-identity-providers.sh",)),
        ("connect-github.mdx", ("docs/src/content/docs/operate/connect-github.mdx",)),
        ("pre_tenant_mount_operations.txt", ("crates/wyrd/wyrd-testing/tests/server_transport/pre_tenant_mount_operations.txt",)),
    )

    for label, route_paths in named_routes:
        _, _, base_plan, base_matrices = plan_for(repo, route_paths, candidate=CANDIDATE)
        _, _, perturbed_plan, perturbed_matrices = plan_for(
            repo,
            (*route_paths, *neutral_perturbations),
            candidate=ALT_CANDIDATE,
        )
        assert effective_obligations(perturbed_plan, perturbed_matrices) == effective_obligations(
            base_plan, base_matrices
        ), f"neutral perturbations altered effective obligations for {label}"

    # Unknown files under familiar neutral directories must fail closed to the full gate.
    unknown_directory_paths: tuple[str, ...] = (
        "changes/unknown.sh",
        "changes/active/example/helper.py",
        "changes/active/example/Makefile",
        "architecture/unknown.sh",
        "architecture/bifrost-design.md.sh",
        ".agents/skills/wyrd-advise/unknown.sh",
        ".agents/skills/wyrd-advise/references/unknown.py",
        ".agents/skills/wyrd-advise/references/iceberg.md.sh",
        ".agents/skills/wyrd-advise/agents/other.yaml",
        ".agents/skills/nested/sub/SKILL.md",
        "skills/unknown.md",
        "skills/wyrd-implement/SKILL.md",
    )
    for bad_path in unknown_directory_paths:
        sel, _, bad_plan, _ = plan_for(repo, [bad_path])
        assert "unclassified path" in sel.full_gate_reason, (bad_path, sel.full_gate_reason)
        assert_full_gate_with_sdks_and_images(bad_plan, bad_path)


def test_exact_path_preservation_and_control_character_fail_closed(repo: LoadedRepo) -> None:
    """Exact Git paths (trailing spaces, whitespace-only, UTF-8, control chars, non-UTF-8) stay sound."""
    with tempfile.TemporaryDirectory() as tmp:
        tmp_path = Path(tmp)

        # NUL-delimited reading preserves trailing spaces, whitespace-only names, UTF-8,
        # embedded newlines, and non-UTF-8 bytes verbatim.
        nul_file = tmp_path / "changed.nul"
        nul_file.write_bytes(
            b"changes/active/x/review.md \0"
            b"   \0"
            + "changes/active/café/review.md".encode("utf-8")
            + b"\0"
            b"changes/active/x/review.md\n\0"
            b"evil\nfull_gate=false\0"
            b"changes/active/\xff/review.md\0"
        )
        parsed_nul = select_ci.read_changed_paths(str(nul_file), nul_delimited=True)
        assert parsed_nul == [
            "changes/active/x/review.md ",
            "   ",
            "changes/active/café/review.md",
            "changes/active/x/review.md\n",
            "evil\nfull_gate=false",
            b"changes/active/\xff/review.md".decode("utf-8", errors="surrogateescape"),
        ], parsed_nul

        # Newline-delimited fixtures preserve trailing spaces and whitespace-only lines
        # while dropping only truly empty lines.
        nl_file = tmp_path / "changed.txt"
        nl_file.write_bytes(b"changes/active/x/review.md \n   \n\nchanges/active/caf\xc3\xa9/review.md\r\n")
        parsed_nl = select_ci.read_changed_paths(str(nl_file), nul_delimited=False)
        assert parsed_nl == [
            "changes/active/x/review.md ",
            "   ",
            "changes/active/café/review.md",
        ], parsed_nl

        # Empty file yields empty list.
        empty_file = tmp_path / "empty"
        empty_file.write_bytes(b"")
        assert select_ci.read_changed_paths(str(empty_file), nul_delimited=True) == []
        assert select_ci.read_changed_paths(str(empty_file), nul_delimited=False) == []

        # Exact UTF-8 neutral record stays neutral (accounted empty).
        _, _, utf8_plan, utf8_matrices = plan_for(repo, ["changes/active/café/review.md"])
        assert utf8_plan.full_gate is False
        assert utf8_plan.accounted_empty is True
        assert utf8_plan.jobs == ()
        assert all(v == [] for v in utf8_matrices.values())

        # Trailing space, whitespace-only, embedded newline, and non-UTF-8 bytes each fail closed.
        for label, bad_path in (
            ("trailing space on neutral extension", "changes/active/x/review.md "),
            ("whitespace-only filename", "   "),
            ("trailing newline on neutral extension", "changes/active/x/review.md\n"),
            ("embedded newline output-injection attempt", "evil\nfull_gate=false"),
            ("non-UTF-8 path bytes", b"changes/active/\xff/review.md".decode("utf-8", errors="surrogateescape")),
        ):
            _, _, bad_plan, _ = plan_for(repo, [bad_path])
            assert_full_gate_with_sdks_and_images(bad_plan, label)

        # CLI end-to-end with --null ensures newline filename cannot inject GITHUB_OUTPUT lines.
        inject_nul = tmp_path / "inject.nul"
        inject_nul.write_bytes(b"evil\nfull_gate=false\0")
        out_file = tmp_path / "gh_output.txt"
        sum_file = tmp_path / "gh_summary.md"
        meta_file = tmp_path / "meta.json"
        meta_file.write_text(json.dumps(repo.metadata), encoding="utf-8")
        env = {
            k: v
            for k, v in os.environ.items()
            if not k.startswith(("GITHUB_", "WYRD_"))
        }
        env.update(
            {
                "WYRD_CARGO_METADATA": str(meta_file),
                "WYRD_EVENT_NAME": "pull_request",
                "WYRD_CHANGE_BASE": CANDIDATE["base_sha"],
                "WYRD_CHANGE_HEAD": CANDIDATE["head_sha"],
                "WYRD_TESTED_SHA": CANDIDATE["tested_sha"],
                "GITHUB_OUTPUT": str(out_file),
                "GITHUB_STEP_SUMMARY": str(sum_file),
                "GITHUB_RUN_ID": "404",
                "GITHUB_RUN_ATTEMPT": "1",
            }
        )
        proc = subprocess.run(
            [sys.executable, str(SCRIPTS_DIR / "select-ci.py"), "--null", str(inject_nul)],
            cwd=repo.root,
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        assert proc.returncode == 0, proc.stderr
        out_lines = out_file.read_text(encoding="utf-8").splitlines()
        assert "any=true" in out_lines, out_lines
        assert "full_gate=true" in out_lines, out_lines
        assert "full_gate=false" not in out_lines, out_lines
        assert any(line.startswith("full_gate_reason=") and "\\n" in line for line in out_lines), out_lines


if __name__ == "__main__":
    loaded = load_repo()
    tests: dict[str, Callable[[LoadedRepo], None]] = {
        name: fn for name, fn in globals().items() if name.startswith("test_")
    }
    for name, fn in tests.items():
        fn(loaded)
        print(f"OK  {name}")
    print(f"\nResults: {len(tests)} passed")
