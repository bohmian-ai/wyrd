#!/usr/bin/env python3
"""Self-tests for .github/scripts/verify-required-jobs.sh and verify_required_jobs.py.

Covers plan validation, role/matrix/partition reconciliation, pagination and
Actions API infrastructure failures, Rocky bundle -> image coupling, and
partial-rerun continuity (modeled on real run 51716181998).
"""

from __future__ import annotations

import json
import os
import stat
import subprocess
import sys
import tempfile
from collections.abc import Callable, Mapping, Sequence
from pathlib import Path
from typing import Any

SCRIPTS = Path(__file__).resolve().parent.parent
VERIFY_SH = SCRIPTS / "verify-required-jobs.sh"
sys.path.insert(0, str(SCRIPTS))
sys.dont_write_bytecode = True

from ci_plan import (
    PLAN_SCHEMA_VERSION,
    WORKFLOW_ROLES,
    CandidateRef,
    CiPlan,
    PlannedJob,
    PlanValidationError,
    SelectionSummary,
    compute_plan_digest,
)
from ci_report import JobRecord, RunRecord
from verify_required_jobs import VerificationError, verify_required_jobs

REPO_ROOT = SCRIPTS.parent.parent
BASE_SHA = "1" * 40
HEAD_SHA = "2" * 40
MERGE_SHA = "3" * 40
AMBIENT_CI_ENV_KEYS = frozenset(
    {
        "GITHUB_EVENT_NAME",
        "GITHUB_SHA",
        "GITHUB_RUN_ID",
        "GITHUB_RUN_ATTEMPT",
        "GITHUB_STEP_SUMMARY",
        "WYRD_EVENT_NAME",
        "WYRD_CHANGE_BASE",
        "WYRD_CHANGE_HEAD",
        "WYRD_MERGE_SHA",
        "WYRD_TESTED_SHA",
        "WYRD_CHANGED_FILES",
        "WYRD_PLAN_FILE",
        "WYRD_CARGO_METADATA",
    }
)


def make_job_spec(
    role: str,
    name: str,
    *,
    matrix: dict[str, Any] | None = None,
    partition: str | None = None,
    lanes: Sequence[str] = ("check",),
    packages: Sequence[str] = (),
    targets: Sequence[str] = (),
    features: Sequence[str] = (),
    filters: Sequence[str] = (),
    environment: str = "ubuntu-24.04",
    needs: Sequence[str] = (),
) -> PlannedJob:
    return PlannedJob(
        role=role,
        name=name,
        matrix={} if matrix is None else dict(matrix),
        partition=partition,
        lanes=tuple(lanes),
        packages=tuple(packages),
        targets=tuple(targets),
        features=tuple(features),
        filters=tuple(filters),
        environment=environment,
        needs=tuple(needs),
    )


def make_plan(
    jobs: Sequence[PlannedJob],
    *,
    event: str = "pull_request",
    run_id: int | None = 51716181998,
    plan_attempt: int = 1,
    base_sha: str = BASE_SHA,
    head_sha: str = HEAD_SHA,
    tested_sha: str = MERGE_SHA,
    full_gate: bool = False,
    full_gate_reason: str = "",
    bifrost_only: bool = False,
    accounted_empty: bool | None = None,
    changed_packages: Sequence[str] = (),
    rust_packages: Sequence[str] = (),
    lanes: Sequence[str] = (),
    targets: Sequence[str] = (),
    features: Sequence[str] = (),
    filters: Sequence[str] = (),
) -> dict[str, Any]:
    return CiPlan.create(
        event=event,
        run_id=run_id,
        plan_attempt=plan_attempt,
        candidate=CandidateRef(base_sha=base_sha, head_sha=head_sha, tested_sha=tested_sha),
        full_gate=full_gate,
        full_gate_reason=full_gate_reason,
        bifrost_only=bifrost_only,
        accounted_empty=accounted_empty,
        selection=SelectionSummary(
            changed_packages=tuple(changed_packages),
            rust_packages=tuple(rust_packages),
            lanes=tuple(lanes),
            targets=tuple(targets),
            features=tuple(features),
            filters=tuple(filters),
        ),
        jobs=jobs,
    ).to_dict()


def make_raw_plan(
    jobs: Sequence[PlannedJob],
    *,
    event: str = "pull_request",
    run_id: int | None = 51716181998,
    plan_attempt: int = 1,
    base_sha: str = BASE_SHA,
    head_sha: str = HEAD_SHA,
    tested_sha: str = MERGE_SHA,
    full_gate: bool = False,
    full_gate_reason: str = "",
    bifrost_only: bool = False,
    accounted_empty: bool = False,
    changed_packages: Sequence[str] = (),
    rust_packages: Sequence[str] = (),
    lanes: Sequence[str] = (),
    targets: Sequence[str] = (),
    features: Sequence[str] = (),
    filters: Sequence[str] = (),
) -> dict[str, Any]:
    """Build a raw plan dictionary with a valid digest for negative invariant tests."""
    raw: dict[str, Any] = {
        "version": PLAN_SCHEMA_VERSION,
        "event": event,
        "run_id": run_id,
        "plan_attempt": plan_attempt,
        "candidate": CandidateRef(base_sha=base_sha, head_sha=head_sha, tested_sha=tested_sha).to_dict(),
        "full_gate": full_gate,
        "full_gate_reason": full_gate_reason,
        "bifrost_only": bifrost_only,
        "accounted_empty": accounted_empty,
        "selection": SelectionSummary(
            changed_packages=tuple(changed_packages),
            rust_packages=tuple(rust_packages),
            lanes=tuple(lanes),
            targets=tuple(targets),
            features=tuple(features),
            filters=tuple(filters),
        ).to_dict(),
        "jobs": [job.to_dict() for job in jobs],
    }
    raw["plan_digest"] = compute_plan_digest(raw)
    return raw


def run_real_selector(
    paths: Sequence[str],
    *,
    event: str,
    run_id: int,
    plan_attempt: int = 1,
    base_sha: str = BASE_SHA,
    head_sha: str = HEAD_SHA,
    merge_sha: str = MERGE_SHA,
    plan_file: Path,
) -> tuple[dict[str, Any], dict[str, str]]:
    """Run real detect-changes.sh -> select-ci.py in an isolated environment."""
    changed = plan_file.parent / "changed.txt"
    outputs = plan_file.parent / "outputs.txt"
    plan_file.parent.mkdir(parents=True, exist_ok=True)
    changed.write_text("\n".join(paths) + ("\n" if paths else ""), encoding="utf-8")
    env = {k: v for k, v in os.environ.items() if k not in AMBIENT_CI_ENV_KEYS}
    env.update(
        {
            "WYRD_CHANGED_FILES": str(changed),
            "WYRD_EVENT_NAME": event,
            "WYRD_CHANGE_BASE": base_sha,
            "WYRD_CHANGE_HEAD": head_sha,
            "WYRD_MERGE_SHA": merge_sha if event == "pull_request" else "",
            "GITHUB_RUN_ID": str(run_id),
            "GITHUB_RUN_ATTEMPT": str(plan_attempt),
            "GITHUB_OUTPUT": str(outputs),
            "WYRD_PLAN_FILE": str(plan_file),
        }
    )
    subprocess.run(
        ["bash", str(SCRIPTS / "detect-changes.sh")],
        cwd=REPO_ROOT,
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        text=True,
        check=True,
    )
    parsed_outputs = dict(
        line.split("=", 1) for line in outputs.read_text(encoding="utf-8").splitlines() if "=" in line
    )
    plan = json.loads(plan_file.read_text(encoding="utf-8"))
    assert parsed_outputs["ci_plan"] == json.dumps(plan, separators=(",", ":"))
    return plan, parsed_outputs


def at(minute: int) -> str:
    return f"2026-12-25T{5 + minute // 60:02}:{minute % 60:02}:00Z"


def api_run(
    *,
    run_id: int = 51716181998,
    event: str = "pull_request",
    head_sha: str = HEAD_SHA,
    run_attempt: int = 1,
    status: str = "in_progress",
    conclusion: str | None = None,
) -> dict[str, Any]:
    return {
        "id": run_id,
        "name": "lints-test",
        "event": event,
        "html_url": f"https://github.com/bohmian-ai/wyrd/actions/runs/{run_id}",
        "head_sha": head_sha,
        "run_attempt": run_attempt,
        "status": status,
        "conclusion": conclusion,
        "created_at": at(0),
        "updated_at": at(30),
    }


def api_job(
    name: str,
    *,
    job_id: int,
    run_id: int = 51716181998,
    head_sha: str = HEAD_SHA,
    attempt: int = 1,
    status: str = "completed",
    conclusion: str | None = "success",
    created: int = 1,
    started: int | None = 2,
    completed: int | None = 10,
) -> dict[str, Any]:
    return {
        "id": job_id,
        "run_id": run_id,
        "name": name,
        "head_sha": head_sha,
        "html_url": f"https://github.com/bohmian-ai/wyrd/actions/runs/{run_id}/job/{job_id}",
        "run_attempt": attempt,
        "status": status,
        "conclusion": conclusion,
        "runner_name": f"runner-{job_id}",
        "created_at": at(created),
        "started_at": None if started is None else at(started),
        "completed_at": None if completed is None else at(completed),
        "steps": [],
    }


def write_retained_plan(plans_dir: Path, attempt: int, plan: Mapping[str, Any]) -> None:
    target = plans_dir / f"ci-plan-attempt-{attempt}"
    target.mkdir(parents=True, exist_ok=True)
    (target / "plan.json").write_text(json.dumps(plan), encoding="utf-8")


def default_needs(plan: Mapping[str, Any], **overrides: str) -> dict[str, str]:
    planned_roles = {job["role"] for job in plan["jobs"]}
    needs = {"changes": "success"}
    for role in WORKFLOW_ROLES:
        needs[role] = "success" if role in planned_roles else "skipped"
    needs.update(overrides)
    return needs


def run_verify_cli(
    needs: Mapping[str, str],
    *,
    plan: Mapping[str, Any] | str | None,
    plans_dir: Path | None,
    run_payload: Mapping[str, Any] | None = None,
    pages_payload: list[dict[str, Any]] | None = None,
    fake_gh_script: str | None = None,
    extra_env: Mapping[str, str] | None = None,
    cwd: Path | None = None,
) -> subprocess.CompletedProcess[str]:
    with tempfile.TemporaryDirectory() as tmp:
        tmp_path = Path(tmp)
        env = {
            "PATH": os.environ["PATH"],
            "GITHUB_RUN_ID": "51716181998",
            "GITHUB_RUN_ATTEMPT": "1",
            "WYRD_EVENT_NAME": "pull_request",
            "GITHUB_SHA": MERGE_SHA,
            "CI_HEAD_SHA": HEAD_SHA,
        }
        if plan is not None:
            env["CI_PLAN"] = plan if isinstance(plan, str) else json.dumps(plan)
        if plans_dir is not None:
            env["CI_PLANS_DIR"] = str(plans_dir)
        if fake_gh_script is not None:
            gh_bin = tmp_path / "gh"
            gh_bin.write_text(fake_gh_script, encoding="utf-8")
            gh_bin.chmod(gh_bin.stat().st_mode | stat.S_IEXEC)
            env["PATH"] = f"{tmp_path}{os.pathsep}{env['PATH']}"
        else:
            if run_payload is not None:
                run_file = tmp_path / "run.json"
                run_file.write_text(json.dumps(run_payload), encoding="utf-8")
                env["CI_ACTIONS_RUN_FILE"] = str(run_file)
            if pages_payload is not None:
                pages_file = tmp_path / "pages.json"
                pages_file.write_text(json.dumps(pages_payload), encoding="utf-8")
                env["CI_ACTIONS_JOBS_PAGES_FILE"] = str(pages_file)
        if extra_env:
            env.update(extra_env)
        args = [f"{role}={result}" for role, result in needs.items()]
        return subprocess.run(
            ["bash", str(VERIFY_SH), *args],
            cwd=cwd or REPO_ROOT,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )


def test_valid_accounted_empty_plan_passes() -> None:
    # Drive the real select-ci.py output for an accounted empty planning-only change.
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        plan_file = root / "plans" / "ci-plan-attempt-1" / "plan.json"
        plan, _ = run_real_selector(
            ["changes/active/example/spec.md", "README.md"],
            event="pull_request",
            run_id=51823364912,
            plan_file=plan_file,
        )
        assert plan["accounted_empty"] is True
        assert plan["jobs"] == []

        pages = [
            {
                "total_count": 2,
                "jobs": [
                    api_job("detect changes", job_id=10, run_id=51823364912),
                    api_job(
                        "ci (${{ matrix.job.name }})",
                        job_id=11,
                        run_id=51823364912,
                        conclusion="skipped",
                    ),
                ],
            }
        ]
        result = run_verify_cli(
            default_needs(plan),
            plan=plan,
            plans_dir=root / "plans",
            run_payload=api_run(run_id=51823364912),
            pages_payload=pages,
            extra_env={"GITHUB_RUN_ID": "51823364912"},
        )
        assert result.returncode == 0, result.stderr
        assert "accounted empty CI plan" in result.stdout


def test_failed_detection_and_missing_or_malformed_plans_fail() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        plans_dir = Path(tmp) / "plans"
        empty_plan = make_plan([])
        write_retained_plan(plans_dir, 1, empty_plan)

        # Failed detection stops immediately naming detect changes.
        res = run_verify_cli(default_needs(empty_plan, changes="failure"), plan="", plans_dir=plans_dir)
        assert res.returncode != 0 and "detect changes did not succeed" in res.stderr, res.stderr

        # Missing plan fails.
        res = run_verify_cli(default_needs(empty_plan), plan="", plans_dir=plans_dir)
        assert res.returncode != 0 and "CI plan is missing" in res.stderr, res.stderr

        # Malformed JSON fails.
        res = run_verify_cli(default_needs(empty_plan), plan="{not-json", plans_dir=plans_dir)
        assert res.returncode != 0 and "malformed JSON" in res.stderr, res.stderr

        # Tampered digest fails.
        tampered = dict(empty_plan)
        tampered["plan_digest"] = "0" * 64
        res = run_verify_cli(default_needs(empty_plan), plan=tampered, plans_dir=plans_dir)
        assert res.returncode != 0 and "plan_digest mismatch" in res.stderr, res.stderr

        # Unaccounted empty plan fails (and CiPlan.create itself rejects it).
        unaccounted = make_raw_plan([], accounted_empty=False)
        res = run_verify_cli(default_needs(unaccounted), plan=unaccounted, plans_dir=plans_dir)
        assert res.returncode != 0 and "accounted_empty=true" in res.stderr, res.stderr

        # Full gate with zero jobs fails.
        bad_full = make_raw_plan([], full_gate=True, accounted_empty=False)
        res = run_verify_cli(default_needs(bad_full), plan=bad_full, plans_dir=plans_dir)
        assert res.returncode != 0 and "full_gate plan cannot contain zero jobs" in res.stderr, res.stderr

        # Direct construction enforces the same invariants and freezes matrix copies.
        source_matrix = {"job": "checks"}
        job = PlannedJob(role="ci", name="ci (checks)", matrix=source_matrix, lanes=("check",))
        source_matrix["job"] = "mutated"
        assert job.matrix["job"] == "checks"
        try:
            job.matrix["job"] = "other"  # type: ignore[index]
            raise AssertionError("PlannedJob.matrix must be immutable")
        except TypeError:
            pass
        try:
            CiPlan.create(
                event="pull_request",
                run_id=51716181998,
                plan_attempt=1,
                candidate=CandidateRef(BASE_SHA, HEAD_SHA, MERGE_SHA),
                full_gate=False,
                accounted_empty=True,
                selection=SelectionSummary(lanes=("test:wyrd",)),
                jobs=(),
            )
            raise AssertionError("CiPlan.create must reject contradictory empty plan")
        except PlanValidationError as error:
            assert "accounted_empty=true" in str(error), error


def test_required_role_and_child_status_failures_name_offending_identity() -> None:
    jobs = [
        make_job_spec("ci", "ci (checks)", matrix={"job": "checks"}, lanes=["check", "check:deps"]),
        make_job_spec("docs", "docs", lanes=["docs:check"]),
        make_job_spec("ui", "ui", lanes=["ui:check"]),
    ]
    plan = make_plan(jobs)
    with tempfile.TemporaryDirectory() as tmp:
        plans_dir = Path(tmp) / "plans"
        write_retained_plan(plans_dir, 1, plan)
        base_pages = [
            {
                "total_count": 4,
                "jobs": [
                    api_job("detect changes", job_id=1),
                    api_job("ci (checks)", job_id=2),
                    api_job("docs", job_id=3),
                    api_job("ui", job_id=4),
                ],
            }
        ]

        # Required non-matrix and matrix roles skipped, failed, cancelled, or missing fail.
        for role, bad_state in (
            ("docs", "skipped"),
            ("ci", "skipped"),
            ("ui", "failure"),
            ("docs", "cancelled"),
            ("ci", ""),
        ):
            res = run_verify_cli(
                default_needs(plan, **{role: bad_state}),
                plan=plan,
                plans_dir=plans_dir,
                run_payload=api_run(),
                pages_payload=base_pages,
            )
            assert res.returncode != 0, f"expected failure for {role}={bad_state}"
            assert role in res.stderr, res.stderr

        # Unselected role must be skipped.
        res = run_verify_cli(
            default_needs(plan, python="success"),
            plan=plan,
            plans_dir=plans_dir,
            run_payload=api_run(),
            pages_payload=base_pages,
        )
        assert res.returncode != 0 and "unselected role 'python'" in res.stderr, res.stderr

        # Unfinished, cancelled, and skipped child records behind green role fail naming the child.
        for status, conclusion, expected_word in (
            ("in_progress", None, "unfinished"),
            ("completed", "cancelled", "cancelled"),
            ("completed", "skipped", "skipped"),
            ("completed", "failure", "failure"),
        ):
            pages = [
                {
                    "total_count": 4,
                    "jobs": [
                        api_job("detect changes", job_id=1),
                        api_job("ci (checks)", job_id=2, status=status, conclusion=conclusion),
                        api_job("docs", job_id=3),
                        api_job("ui", job_id=4),
                    ],
                }
            ]
            res = run_verify_cli(
                default_needs(plan),
                plan=plan,
                plans_dir=plans_dir,
                run_payload=api_run(),
                pages_payload=pages,
            )
            assert res.returncode != 0
            assert "ci (checks)" in res.stderr and expected_word in res.stderr, res.stderr

        # Cancelled run cannot supply CI proof even if jobs look green.
        res = run_verify_cli(
            default_needs(plan),
            plan=plan,
            plans_dir=plans_dir,
            run_payload=api_run(status="completed", conclusion="cancelled"),
            pages_payload=base_pages,
        )
        assert res.returncode != 0 and "cancelled" in res.stderr, res.stderr


def test_rocky_bundle_and_image_coupling() -> None:
    rocky_plan = make_plan(
        [
            make_job_spec(
                "build-rocky-bundle",
                "rocky bundle (amd64)",
                lanes=["build:rocky-bundle"],
                packages=["wyrd-server"],
                environment="rockylinux:9",
            ),
            make_job_spec(
                "image-rocky",
                "image (rocky-9-amd64)",
                lanes=["test:server:startup", "test:identity:ui:container"],
                packages=["wyrd-server"],
                environment="image (rocky-9-amd64)",
                needs=["build-rocky-bundle"],
            ),
        ]
    )
    with tempfile.TemporaryDirectory() as tmp:
        plans_dir = Path(tmp) / "plans"
        write_retained_plan(plans_dir, 1, rocky_plan)
        pages = [
            {
                "total_count": 3,
                "jobs": [
                    api_job("detect changes", job_id=1),
                    api_job("rocky bundle (amd64)", job_id=2),
                    api_job("image (rocky-9-amd64)", job_id=3),
                ],
            }
        ]
        # Failed bundle with skipped image fails naming build-rocky-bundle.
        res = run_verify_cli(
            default_needs(rocky_plan, **{"build-rocky-bundle": "failure", "image-rocky": "skipped"}),
            plan=rocky_plan,
            plans_dir=plans_dir,
            run_payload=api_run(),
            pages_payload=pages,
        )
        assert res.returncode != 0 and "build-rocky-bundle" in res.stderr, res.stderr

        # Succeeded bundle with skipped image fails naming image-rocky.
        res = run_verify_cli(
            default_needs(rocky_plan, **{"build-rocky-bundle": "success", "image-rocky": "skipped"}),
            plan=rocky_plan,
            plans_dir=plans_dir,
            run_payload=api_run(),
            pages_payload=pages,
        )
        assert res.returncode != 0 and "image-rocky" in res.stderr, res.stderr

        # Both selected Rocky jobs succeeded -> passes.
        res = run_verify_cli(
            default_needs(rocky_plan),
            plan=rocky_plan,
            plans_dir=plans_dir,
            run_payload=api_run(),
            pages_payload=pages,
        )
        assert res.returncode == 0, res.stderr

    # Unselected Rocky pair skipped passes alongside an unrelated selected role.
    docs_plan = make_plan([make_job_spec("docs", "docs", lanes=["docs:check"])])
    with tempfile.TemporaryDirectory() as tmp:
        plans_dir = Path(tmp) / "plans"
        write_retained_plan(plans_dir, 1, docs_plan)
        pages = [
            {
                "total_count": 2,
                "jobs": [
                    api_job("detect changes", job_id=1),
                    api_job("docs", job_id=2),
                ],
            }
        ]
        res = run_verify_cli(
            default_needs(docs_plan),
            plan=docs_plan,
            plans_dir=plans_dir,
            run_payload=api_run(),
            pages_payload=pages,
        )
        assert res.returncode == 0, res.stderr


def test_paginated_lookup_and_infrastructure_failures_via_gh_api() -> None:
    plan = make_plan(
        [
            make_job_spec("ci", "ci (checks)", matrix={"job": "checks"}),
            make_job_spec(
                "rust-client",
                "rust client (macos-15)",
                matrix={"os": "macos-15"},
                lanes=["test:wyrd-sdk", "test:wyrd-client"],
                environment="macos-15",
            ),
        ]
    )
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        plans_dir = root / "plans"
        write_retained_plan(plans_dir, 1, plan)
        run_json = json.dumps(api_run())
        page1 = {
            "total_count": 3,
            "jobs": [
                api_job("detect changes", job_id=1),
                api_job("ci (checks)", job_id=2),
            ],
        }
        page2 = {
            "total_count": 3,
            "jobs": [
                api_job("rust client (macos-15)", job_id=3),
            ],
        }
        # Complete 2-page listing with required child on page 2 passes through real ci_report.fetch_run_and_jobs.
        (root / "run.json").write_text(run_json, encoding="utf-8")
        (root / "pages.json").write_text(json.dumps([page1, page2]), encoding="utf-8")
        fake_gh = f"""#!/usr/bin/env bash
set -euo pipefail
if [[ "$*" == *"--paginate"*"--slurp"*"/jobs?filter=all&per_page=100"* ]]; then
  cat "{root}/pages.json"
else
  cat "{root}/run.json"
fi
"""
        res = run_verify_cli(default_needs(plan), plan=plan, plans_dir=plans_dir, fake_gh_script=fake_gh)
        assert res.returncode == 0, res.stderr

        # Truncated listing (page 2 dropped: 2 received < total_count 3) fails as infrastructure failure.
        (root / "pages.json").write_text(json.dumps([page1]), encoding="utf-8")
        res = run_verify_cli(default_needs(plan), plan=plan, plans_dir=plans_dir, fake_gh_script=fake_gh)
        assert res.returncode != 0
        assert "infrastructure failure" in res.stderr and "incomplete" in res.stderr, res.stderr

        # Duplicate job id across pages reducing distinct jobs below total_count fails as infrastructure failure.
        dup_page2 = {"total_count": 3, "jobs": [api_job("ci (checks)", job_id=2)]}
        (root / "pages.json").write_text(json.dumps([page1, dup_page2]), encoding="utf-8")
        res = run_verify_cli(default_needs(plan), plan=plan, plans_dir=plans_dir, fake_gh_script=fake_gh)
        assert res.returncode != 0
        assert "infrastructure failure" in res.stderr and "incomplete" in res.stderr, res.stderr

        # Unavailable Actions API (e.g. HTTP 403/500) fails explicitly as infrastructure failure.
        failing_gh = """#!/usr/bin/env bash
echo "gh: HTTP 403 Resource not accessible by integration" >&2
exit 1
"""
        res = run_verify_cli(default_needs(plan), plan=plan, plans_dir=plans_dir, fake_gh_script=failing_gh)
        assert res.returncode != 0
        assert "infrastructure failure" in res.stderr and "403" in res.stderr, res.stderr


def test_green_matrix_rejects_missing_duplicate_and_partition_gaps() -> None:
    # Matrix role reports success, but one child or partition is absent, duplicated, or failed.
    plan = make_plan(
        [
            make_job_spec(
                "ci",
                "ci (rust:families / p1)",
                matrix={"job": "rust:families"},
                partition="p1",
                lanes=["test:wyrd"],
            ),
            make_job_spec(
                "ci",
                "ci (rust:families / p2)",
                matrix={"job": "rust:families"},
                partition="p2",
                lanes=["test:wyrd"],
            ),
        ]
    )
    with tempfile.TemporaryDirectory() as tmp:
        plans_dir = Path(tmp) / "plans"
        write_retained_plan(plans_dir, 1, plan)

        # Missing partition p2 behind green ci role fails naming p2.
        missing_p2 = [
            {
                "total_count": 2,
                "jobs": [
                    api_job("detect changes", job_id=1),
                    api_job("ci (rust:families / p1)", job_id=2),
                ],
            }
        ]
        res = run_verify_cli(
            default_needs(plan),
            plan=plan,
            plans_dir=plans_dir,
            run_payload=api_run(),
            pages_payload=missing_p2,
        )
        assert res.returncode != 0
        assert "ci (rust:families / p2)" in res.stderr and "partition=p2" in res.stderr, res.stderr

        # Failed partition p2 behind green ci role fails naming p2.
        failed_p2 = [
            {
                "total_count": 3,
                "jobs": [
                    api_job("detect changes", job_id=1),
                    api_job("ci (rust:families / p1)", job_id=2),
                    api_job("ci (rust:families / p2)", job_id=3, conclusion="failure"),
                ],
            }
        ]
        res = run_verify_cli(
            default_needs(plan),
            plan=plan,
            plans_dir=plans_dir,
            run_payload=api_run(),
            pages_payload=failed_p2,
        )
        assert res.returncode != 0
        assert "partition=p2" in res.stderr and "failure" in res.stderr, res.stderr

        # Duplicate records for p1 in the same attempt fail as ambiguous/duplicate.
        dup_p1 = [
            {
                "total_count": 4,
                "jobs": [
                    api_job("detect changes", job_id=1),
                    api_job("ci (rust:families / p1)", job_id=2),
                    api_job("ci (rust:families / p1)", job_id=3),
                    api_job("ci (rust:families / p2)", job_id=4),
                ],
            }
        ]
        res = run_verify_cli(
            default_needs(plan),
            plan=plan,
            plans_dir=plans_dir,
            run_payload=api_run(),
            pages_payload=dup_p1,
        )
        assert res.returncode != 0
        assert "duplicate" in res.stderr and "partition=p1" in res.stderr, res.stderr

        # Both partitions completed cleanly -> passes.
        ok_pages = [
            {
                "total_count": 3,
                "jobs": [
                    api_job("detect changes", job_id=1),
                    api_job("ci (rust:families / p1)", job_id=2),
                    api_job("ci (rust:families / p2)", job_id=3),
                ],
            }
        ]
        res = run_verify_cli(
            default_needs(plan),
            plan=plan,
            plans_dir=plans_dir,
            run_payload=api_run(),
            pages_payload=ok_pages,
        )
        assert res.returncode == 0, res.stderr


def test_partial_rerun_reconciles_carried_successes_once_and_rejects_invalid_continuity() -> None:
    # Modeled on real partial rerun 51716181998:
    # attempt 1: detect changes (ok), ci (checks) (ok), ci (gate:rust:bifrost) (fail), docs (skipped)
    # attempt 2 ("Re-run failed jobs"): detect changes & ci (checks) carried with new ids and
    # original started_at/completed_at; ci (gate:rust:bifrost) runs fresh and succeeds.
    plan_v1 = make_plan(
        [
            make_job_spec("ci", "ci (checks)", matrix={"job": "checks"}, lanes=["check", "check:deps"]),
            make_job_spec(
                "ci",
                "ci (gate:rust:bifrost)",
                matrix={"job": "gate:rust:bifrost"},
                lanes=["gate:rust:bifrost"],
            ),
        ],
        plan_attempt=1,
    )
    attempt1_jobs = [
        api_job("detect changes", job_id=101, attempt=1, created=0, started=1, completed=2),
        api_job("ci (checks)", job_id=102, attempt=1, created=2, started=3, completed=12),
        api_job(
            "ci (gate:rust:bifrost)",
            job_id=103,
            attempt=1,
            created=2,
            started=3,
            completed=40,
            conclusion="failure",
        ),
        api_job("docs", job_id=104, attempt=1, created=2, started=2, completed=2, conclusion="skipped"),
    ]
    attempt2_jobs = [
        api_job("detect changes", job_id=201, attempt=2, created=45, started=1, completed=2),
        api_job("ci (checks)", job_id=202, attempt=2, created=45, started=3, completed=12),
        api_job("ci (gate:rust:bifrost)", job_id=203, attempt=2, created=45, started=47, completed=95),
        api_job("docs", job_id=204, attempt=2, created=45, started=2, completed=2, conclusion="skipped"),
    ]
    all_jobs = [JobRecord.from_api(raw) for raw in attempt1_jobs + attempt2_jobs]
    run_rec = RunRecord.from_api(api_run(run_attempt=2))

    with tempfile.TemporaryDirectory() as tmp:
        plans_dir = Path(tmp) / "plans"
        write_retained_plan(plans_dir, 1, plan_v1)

        # Valid partial rerun passes and counts each required job once.
        summary = verify_required_jobs(
            default_needs(plan_v1),
            plan_raw=json.dumps(plan_v1),
            plans_dir=plans_dir,
            run_record=run_rec,
            jobs=all_jobs,
            expected_run_id=51716181998,
            current_attempt=2,
            expected_event="pull_request",
            expected_tested_sha=MERGE_SHA,
            expected_head_sha=HEAD_SHA,
        )
        assert len(summary.verified_jobs) == 2
        by_name = {item.name: item for item in summary.verified_jobs}
        assert by_name["ci (checks)"].origin_attempt == 1 and by_name["ci (checks)"].carried is True
        assert (
            by_name["ci (gate:rust:bifrost)"].origin_attempt == 2
            and by_name["ci (gate:rust:bifrost)"].carried is False
        )

        # Newer failure beats older pass.
        regressed_jobs = [
            JobRecord.from_api(raw)
            for raw in [
                *attempt1_jobs,
                api_job("detect changes", job_id=201, attempt=2, created=45, started=1, completed=2),
                api_job(
                    "ci (checks)",
                    job_id=202,
                    attempt=2,
                    created=45,
                    started=46,
                    completed=55,
                    conclusion="failure",
                ),
                api_job("ci (gate:rust:bifrost)", job_id=203, attempt=2, created=45, started=47, completed=95),
            ]
        ]
        try:
            verify_required_jobs(
                default_needs(plan_v1),
                plan_raw=json.dumps(plan_v1),
                plans_dir=plans_dir,
                run_record=run_rec,
                jobs=regressed_jobs,
                expected_run_id=51716181998,
                current_attempt=2,
                expected_event="pull_request",
                expected_tested_sha=MERGE_SHA,
                expected_head_sha=HEAD_SHA,
            )
            raise AssertionError("newer failure must override earlier pass")
        except VerificationError as error:
            assert "ci (checks)" in str(error) and "failure" in str(error), error

        # Cross-run record rejected.
        foreign_jobs = [
            JobRecord.from_api(raw)
            for raw in [
                *attempt1_jobs,
                api_job("detect changes", job_id=201, attempt=2, created=45, started=1, completed=2),
                api_job("ci (checks)", job_id=202, attempt=2, created=45, started=3, completed=12, run_id=999999),
                api_job("ci (gate:rust:bifrost)", job_id=203, attempt=2, created=45, started=47, completed=95),
            ]
        ]
        try:
            verify_required_jobs(
                default_needs(plan_v1),
                plan_raw=json.dumps(plan_v1),
                plans_dir=plans_dir,
                run_record=run_rec,
                jobs=foreign_jobs,
                expected_run_id=51716181998,
                current_attempt=2,
                expected_event="pull_request",
                expected_tested_sha=MERGE_SHA,
                expected_head_sha=HEAD_SHA,
            )
            raise AssertionError("cross-run job record must fail")
        except VerificationError as error:
            assert "foreign job record" in str(error) and "999999" in str(error), error

        # Changed head_sha on a job rejected.
        wrong_sha_jobs = [
            JobRecord.from_api(raw)
            for raw in [
                *attempt1_jobs,
                api_job("detect changes", job_id=201, attempt=2, created=45, started=1, completed=2),
                api_job(
                    "ci (checks)",
                    job_id=202,
                    attempt=2,
                    created=45,
                    started=3,
                    completed=12,
                    head_sha="9" * 40,
                ),
                api_job("ci (gate:rust:bifrost)", job_id=203, attempt=2, created=45, started=47, completed=95),
            ]
        ]
        try:
            verify_required_jobs(
                default_needs(plan_v1),
                plan_raw=json.dumps(plan_v1),
                plans_dir=plans_dir,
                run_record=run_rec,
                jobs=wrong_sha_jobs,
                expected_run_id=51716181998,
                current_attempt=2,
                expected_event="pull_request",
                expected_tested_sha=MERGE_SHA,
                expected_head_sha=HEAD_SHA,
            )
            raise AssertionError("changed head_sha must fail")
        except VerificationError as error:
            assert "head_sha" in str(error), error

        # Same job name with changed effective selection (packages/filters) between attempts rejected.
        plan_v2 = make_plan(
            [
                make_job_spec(
                    "ci",
                    "ci (checks)",
                    matrix={"job": "checks"},
                    lanes=["check", "check:deps"],
                    packages=["wyrd-server"],
                    filters=["WYRD_TEST_PACKAGES=wyrd-server"],
                ),
                make_job_spec(
                    "ci",
                    "ci (gate:rust:bifrost)",
                    matrix={"job": "gate:rust:bifrost"},
                    lanes=["gate:rust:bifrost"],
                ),
            ],
            plan_attempt=2,
        )
        write_retained_plan(plans_dir, 2, plan_v2)
        rerun_detect_jobs = [
            JobRecord.from_api(raw)
            for raw in [
                *attempt1_jobs,
                api_job("detect changes", job_id=201, attempt=2, created=45, started=45, completed=46),
                api_job("ci (checks)", job_id=202, attempt=2, created=45, started=3, completed=12),
                api_job("ci (gate:rust:bifrost)", job_id=203, attempt=2, created=45, started=47, completed=95),
            ]
        ]
        try:
            verify_required_jobs(
                default_needs(plan_v2),
                plan_raw=json.dumps(plan_v2),
                plans_dir=plans_dir,
                run_record=run_rec,
                jobs=rerun_detect_jobs,
                expected_run_id=51716181998,
                current_attempt=2,
                expected_event="pull_request",
                expected_tested_sha=MERGE_SHA,
                expected_head_sha=HEAD_SHA,
            )
            raise AssertionError("changed selection for same job name must fail")
        except VerificationError as error:
            assert "effective selection" in str(error) and "ci (checks)" in str(error), error

        # Missing attempt-1 job record (only carried attempt-2 copies present) rejected.
        only_attempt2 = [JobRecord.from_api(raw) for raw in attempt2_jobs]
        try:
            verify_required_jobs(
                default_needs(plan_v1),
                plan_raw=json.dumps(plan_v1),
                plans_dir=plans_dir,
                run_record=run_rec,
                jobs=only_attempt2,
                expected_run_id=51716181998,
                current_attempt=2,
                expected_event="pull_request",
                expected_tested_sha=MERGE_SHA,
                expected_head_sha=HEAD_SHA,
            )
            raise AssertionError("missing attempt-1 evidence must fail")
        except VerificationError as error:
            assert "complete rerun is required" in str(error), error

        # Missing retained plan artifact for attempt 1 rejected requiring complete rerun.
        empty_plans_dir = Path(tmp) / "empty-plans"
        empty_plans_dir.mkdir()
        try:
            verify_required_jobs(
                default_needs(plan_v1),
                plan_raw=json.dumps(plan_v1),
                plans_dir=empty_plans_dir,
                run_record=run_rec,
                jobs=all_jobs,
                expected_run_id=51716181998,
                current_attempt=2,
                expected_event="pull_request",
                expected_tested_sha=MERGE_SHA,
                expected_head_sha=HEAD_SHA,
            )
            raise AssertionError("missing retained plan evidence must fail")
        except VerificationError as error:
            assert "missing retained plan evidence" in str(error) and "complete rerun" in str(error), error

        # Missing timestamps on multi-attempt run cannot establish continuity.
        untimed_jobs = [
            JobRecord.from_api(raw)
            for raw in [
                *attempt1_jobs,
                api_job("detect changes", job_id=201, attempt=2, created=45, started=1, completed=2),
                api_job("ci (checks)", job_id=202, attempt=2, created=45, started=None, completed=None),
                api_job("ci (gate:rust:bifrost)", job_id=203, attempt=2, created=45, started=47, completed=95),
            ]
        ]
        try:
            verify_required_jobs(
                default_needs(plan_v1),
                plan_raw=json.dumps(plan_v1),
                plans_dir=plans_dir,
                run_record=run_rec,
                jobs=untimed_jobs,
                expected_run_id=51716181998,
                current_attempt=2,
                expected_event="pull_request",
                expected_tested_sha=MERGE_SHA,
                expected_head_sha=HEAD_SHA,
            )
            raise AssertionError("missing timestamps on multi-attempt run must fail")
        except VerificationError as error:
            assert "complete rerun is required" in str(error), error

        # Changed tested_sha between plan and current workflow GITHUB_SHA is rejected.
        try:
            verify_required_jobs(
                default_needs(plan_v1),
                plan_raw=json.dumps(plan_v1),
                plans_dir=plans_dir,
                run_record=run_rec,
                jobs=all_jobs,
                expected_run_id=51716181998,
                current_attempt=2,
                expected_event="pull_request",
                expected_tested_sha="8" * 40,
                expected_head_sha=HEAD_SHA,
            )
            raise AssertionError("changed tested_sha must fail")
        except VerificationError as error:
            assert "tested_sha" in str(error), error


def test_complete_rerun_after_untimed_failed_or_cancelled_detect_passes() -> None:
    plan_v2 = make_plan(
        [make_job_spec("ci", "ci (checks)", matrix={"job": "checks"}, lanes=["check", "check:deps"])],
        plan_attempt=2,
    )
    run_rec = RunRecord.from_api(api_run(run_attempt=2))
    for attempt1_conclusion in ("failure", "cancelled"):
        with tempfile.TemporaryDirectory() as tmp:
            plans_dir = Path(tmp) / "plans"
            write_retained_plan(plans_dir, 2, plan_v2)
            jobs = [
                JobRecord.from_api(raw)
                for raw in [
                    api_job(
                        "detect changes",
                        job_id=101,
                        attempt=1,
                        created=0,
                        started=None,
                        completed=None,
                        conclusion=attempt1_conclusion,
                    ),
                    api_job("detect changes", job_id=201, attempt=2, created=10, started=11, completed=12),
                    api_job("ci (checks)", job_id=202, attempt=2, created=12, started=13, completed=20),
                ]
            ]
            summary = verify_required_jobs(
                default_needs(plan_v2),
                plan_raw=json.dumps(plan_v2),
                plans_dir=plans_dir,
                run_record=run_rec,
                jobs=jobs,
                expected_run_id=51716181998,
                current_attempt=2,
                expected_event="pull_request",
                expected_tested_sha=MERGE_SHA,
                expected_head_sha=HEAD_SHA,
            )
            assert len(summary.verified_jobs) == 1
            assert summary.verified_jobs[0].origin_attempt == 2
            assert summary.verified_jobs[0].carried is False


def test_push_event_reconciles_without_ci_head_sha() -> None:
    landed_sha = "4" * 40
    push_plan = make_plan(
        [make_job_spec("docs", "docs", lanes=["docs:check"])],
        event="push",
        run_id=60001,
        base_sha=BASE_SHA,
        head_sha=landed_sha,
        tested_sha=landed_sha,
    )
    with tempfile.TemporaryDirectory() as tmp:
        plans_dir = Path(tmp) / "plans"
        write_retained_plan(plans_dir, 1, push_plan)
        pages = [
            {
                "total_count": 2,
                "jobs": [
                    api_job("detect changes", job_id=1, run_id=60001, head_sha=landed_sha),
                    api_job("docs", job_id=2, run_id=60001, head_sha=landed_sha),
                ],
            }
        ]
        res = run_verify_cli(
            default_needs(push_plan),
            plan=push_plan,
            plans_dir=plans_dir,
            run_payload=api_run(run_id=60001, event="push", head_sha=landed_sha),
            pages_payload=pages,
            extra_env={
                "GITHUB_RUN_ID": "60001",
                "WYRD_EVENT_NAME": "push",
                "GITHUB_SHA": landed_sha,
                "CI_HEAD_SHA": "",
            },
        )
        assert res.returncode == 0, res.stderr


def test_checkout_verification_rejects_mismatched_head() -> None:
    plan = make_plan([])
    with tempfile.TemporaryDirectory() as tmp:
        plans_dir = Path(tmp) / "plans"
        write_retained_plan(plans_dir, 1, plan)
        pages = [{"total_count": 1, "jobs": [api_job("detect changes", job_id=1)]}]
        # REPO_ROOT HEAD does not equal synthetic MERGE_SHA ("3" * 40).
        res = run_verify_cli(
            default_needs(plan),
            plan=plan,
            plans_dir=plans_dir,
            run_payload=api_run(),
            pages_payload=pages,
            extra_env={"WYRD_VERIFY_CHECKOUT": "1"},
        )
        assert res.returncode != 0 and "checkout verification failed" in res.stderr, res.stderr


def test_checkout_verification_reports_git_error_outside_repository() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        result = subprocess.run(
            ["bash", str(SCRIPTS / "verify-checkout.sh"), MERGE_SHA],
            cwd=tmp,
            env={
                "PATH": os.environ.get("PATH", os.defpath),
                "LC_ALL": "C",
                "GIT_CEILING_DIRECTORIES": str(Path(tmp).resolve().parent),
            },
            capture_output=True,
            text=True,
        )
        assert result.returncode == 1, result.stderr
        assert "unable to resolve HEAD commit" in result.stderr
        assert "not a git repository" in result.stderr.lower(), result.stderr


def test_missing_or_invalid_run_attempt_fails_reconciliation() -> None:
    plan = make_plan([make_job_spec("docs", "docs", lanes=["docs:check"])])
    with tempfile.TemporaryDirectory() as tmp:
        plans_dir = Path(tmp) / "plans"
        write_retained_plan(plans_dir, 1, plan)
        good_pages = [
            {
                "total_count": 2,
                "jobs": [
                    api_job("detect changes", job_id=1),
                    api_job("docs", job_id=2),
                ],
            }
        ]

        # Omitted, null, 0, and negative run_attempt on RunRecord must fail.
        for bad_run in (
            {k: v for k, v in api_run().items() if k != "run_attempt"},
            {**api_run(), "run_attempt": None},
            {**api_run(), "run_attempt": 0},
            {**api_run(), "run_attempt": -1},
        ):
            res = run_verify_cli(
                default_needs(plan),
                plan=plan,
                plans_dir=plans_dir,
                run_payload=bad_run,
                pages_payload=good_pages,
            )
            assert res.returncode != 0 and "run_attempt" in res.stderr, res.stderr

        # Omitted, null, 0, and negative run_attempt on JobRecord must fail.
        base_docs = api_job("docs", job_id=2)
        for bad_job in (
            {k: v for k, v in base_docs.items() if k != "run_attempt"},
            {**base_docs, "run_attempt": None},
            {**base_docs, "run_attempt": 0},
            {**base_docs, "run_attempt": -2},
        ):
            pages = [{"total_count": 2, "jobs": [api_job("detect changes", job_id=1), bad_job]}]
            res = run_verify_cli(
                default_needs(plan),
                plan=plan,
                plans_dir=plans_dir,
                run_payload=api_run(),
                pages_payload=pages,
            )
            assert res.returncode != 0 and "run_attempt" in res.stderr, res.stderr


def test_job_absent_from_current_attempt_cannot_inherit_earlier_attempt() -> None:
    plan = make_plan(
        [
            make_job_spec("ci", "ci (checks)", matrix={"job": "checks"}, lanes=["check", "check:deps"]),
            make_job_spec("docs", "docs", lanes=["docs:check"]),
        ],
        plan_attempt=1,
    )
    run_rec = RunRecord.from_api(api_run(run_attempt=2))
    with tempfile.TemporaryDirectory() as tmp:
        plans_dir = Path(tmp) / "plans"
        write_retained_plan(plans_dir, 1, plan)

        # docs passed in attempt 1, but is absent from attempt 2 -> must fail.
        missing_docs_in_attempt2 = [
            JobRecord.from_api(raw)
            for raw in [
                api_job("detect changes", job_id=101, attempt=1, created=0, started=1, completed=2),
                api_job("ci (checks)", job_id=102, attempt=1, created=2, started=3, completed=10, conclusion="failure"),
                api_job("docs", job_id=103, attempt=1, created=2, started=3, completed=8),
                api_job("detect changes", job_id=201, attempt=2, created=20, started=1, completed=2),
                api_job("ci (checks)", job_id=202, attempt=2, created=20, started=21, completed=30),
            ]
        ]
        try:
            verify_required_jobs(
                default_needs(plan),
                plan_raw=json.dumps(plan),
                plans_dir=plans_dir,
                run_record=run_rec,
                jobs=missing_docs_in_attempt2,
                expected_run_id=51716181998,
                current_attempt=2,
                expected_event="pull_request",
                expected_tested_sha=MERGE_SHA,
                expected_head_sha=HEAD_SHA,
            )
            raise AssertionError("job absent from current attempt 2 must fail")
        except VerificationError as error:
            assert "docs" in str(error) and "attempt 2" in str(error), error

        # detect changes passed in attempt 1, but is absent from attempt 2 -> must fail.
        missing_detect_in_attempt2 = [
            JobRecord.from_api(raw)
            for raw in [
                api_job("detect changes", job_id=101, attempt=1, created=0, started=1, completed=2),
                api_job("ci (checks)", job_id=102, attempt=1, created=2, started=3, completed=10, conclusion="failure"),
                api_job("docs", job_id=103, attempt=1, created=2, started=3, completed=8),
                api_job("ci (checks)", job_id=202, attempt=2, created=20, started=21, completed=30),
                api_job("docs", job_id=203, attempt=2, created=20, started=3, completed=8),
            ]
        ]
        try:
            verify_required_jobs(
                default_needs(plan),
                plan_raw=json.dumps(plan),
                plans_dir=plans_dir,
                run_record=run_rec,
                jobs=missing_detect_in_attempt2,
                expected_run_id=51716181998,
                current_attempt=2,
                expected_event="pull_request",
                expected_tested_sha=MERGE_SHA,
                expected_head_sha=HEAD_SHA,
            )
            raise AssertionError("detect changes absent from current attempt 2 must fail")
        except VerificationError as error:
            assert "detect changes" in str(error) and "attempt 2" in str(error), error


def test_contradictory_empty_plans_are_rejected() -> None:
    contradictions: list[tuple[str, dict[str, Any]]] = [
        ("lanes", make_raw_plan([], accounted_empty=True, lanes=["test:wyrd"])),
        ("rust_packages", make_raw_plan([], accounted_empty=True, rust_packages=["wyrd-server"])),
        ("changed_packages", make_raw_plan([], accounted_empty=True, changed_packages=["wyrd-server"])),
        ("targets", make_raw_plan([], accounted_empty=True, targets=["--lib"])),
        ("features", make_raw_plan([], accounted_empty=True, features=["bifrost-oracle/test-support"])),
        ("filters", make_raw_plan([], accounted_empty=True, filters=["-m tensorflow"])),
        ("full_gate", make_raw_plan([], accounted_empty=True, full_gate=True)),
        ("bifrost_only", make_raw_plan([], accounted_empty=True, bifrost_only=True)),
        ("jobs", make_raw_plan([make_job_spec("docs", "docs", lanes=["docs:check"])], accounted_empty=True)),
    ]
    with tempfile.TemporaryDirectory() as tmp:
        plans_dir = Path(tmp) / "plans"
        plans_dir.mkdir()
        for label, bad_plan in contradictions:
            res = run_verify_cli(default_needs(bad_plan), plan=bad_plan, plans_dir=plans_dir)
            assert res.returncode != 0, f"contradictory empty plan ({label}) must fail"
            assert "accounted_empty=true" in res.stderr, f"{label}: {res.stderr}"


def test_carried_success_superseded_by_newer_failure_is_rejected() -> None:
    job_name = "ci (checks)"
    plan = make_plan([make_job_spec("ci", job_name, matrix={"job": "checks"})])
    with tempfile.TemporaryDirectory() as tmp:
        plans_dir = Path(tmp) / "plans"
        write_retained_plan(plans_dir, 1, plan)
        jobs = [
            JobRecord.from_api(api_job("detect changes", job_id=10, attempt=1, created=0, started=1, completed=2)),
            JobRecord.from_api(api_job(job_name, job_id=11, attempt=1, created=2, started=3, completed=10, conclusion="success")),
            JobRecord.from_api(api_job("detect changes", job_id=20, attempt=2, created=20, started=1, completed=2)),
            JobRecord.from_api(api_job(job_name, job_id=21, attempt=2, created=22, started=23, completed=30, conclusion="failure")),
            JobRecord.from_api(api_job("detect changes", job_id=30, attempt=3, created=40, started=1, completed=2)),
            # Attempt 3 carries attempt 1's older passing execution despite attempt 2's newer failure.
            JobRecord.from_api(api_job(job_name, job_id=31, attempt=3, created=42, started=3, completed=10, conclusion="success")),
        ]
        try:
            verify_required_jobs(
                default_needs(plan),
                plan_raw=json.dumps(plan),
                plans_dir=plans_dir,
                run_record=RunRecord.from_api(api_run(run_attempt=3)),
                jobs=jobs,
                expected_run_id=plan["run_id"],
                current_attempt=3,
                expected_event="pull_request",
                expected_tested_sha=MERGE_SHA,
                expected_head_sha=HEAD_SHA,
            )
            raise AssertionError("carried attempt-1 success superseded by attempt-2 failure must fail")
        except VerificationError as error:
            assert "superseded" in str(error) and "attempt 2" in str(error), error


def test_changed_targets_features_or_filters_break_partial_rerun_continuity() -> None:
    base_family = make_job_spec(
        "ci",
        "ci (rust:families)",
        matrix={"job": "rust:families"},
        lanes=["test:wyrd", "test:vala"],
        packages=["bifrost-oracle", "wyrd-storage", "wyrd-testing"],
        targets=["--test server_transport"],
        features=["bifrost-oracle/test-support"],
        filters=[
            "not (package(wyrd-storage) and binary(integration) and test(/^(integration_(azurite|gcs|rustfs)::|handle_crud::(azure|gcs|s3)_)/))",
            "test(=pg_router_smoke::console_configured_origin)",
        ],
    )
    repair_job = make_job_spec("docs", "docs", lanes=["docs:check"])
    plan_v1 = make_plan([base_family, repair_job], plan_attempt=1)
    run_rec = RunRecord.from_api(api_run(run_attempt=2))
    jobs = [
        JobRecord.from_api(raw)
        for raw in [
            api_job("detect changes", job_id=101, attempt=1, created=0, started=1, completed=2),
            api_job("ci (rust:families)", job_id=102, attempt=1, created=2, started=3, completed=20),
            api_job("docs", job_id=103, attempt=1, created=2, started=3, completed=5, conclusion="failure"),
            api_job("detect changes", job_id=201, attempt=2, created=30, started=31, completed=32),
            api_job("ci (rust:families)", job_id=202, attempt=2, created=30, started=3, completed=20),
            api_job("docs", job_id=203, attempt=2, created=30, started=33, completed=35),
        ]
    ]

    mutations = [
        (
            "lost feature",
            make_job_spec(
                "ci",
                "ci (rust:families)",
                matrix={"job": "rust:families"},
                lanes=["test:wyrd", "test:vala"],
                packages=["bifrost-oracle", "wyrd-storage", "wyrd-testing"],
                targets=["--test server_transport"],
                features=[],
                filters=base_family.filters,
            ),
        ),
        (
            "lost target",
            make_job_spec(
                "ci",
                "ci (rust:families)",
                matrix={"job": "rust:families"},
                lanes=["test:wyrd", "test:vala"],
                packages=["bifrost-oracle", "wyrd-storage", "wyrd-testing"],
                targets=[],
                features=base_family.features,
                filters=base_family.filters,
            ),
        ),
        (
            "lost filter",
            make_job_spec(
                "ci",
                "ci (rust:families)",
                matrix={"job": "rust:families"},
                lanes=["test:wyrd", "test:vala"],
                packages=["bifrost-oracle", "wyrd-storage", "wyrd-testing"],
                targets=base_family.targets,
                features=base_family.features,
                filters=["test(=pg_router_smoke::console_configured_origin)"],
            ),
        ),
    ]

    with tempfile.TemporaryDirectory() as tmp:
        plans_dir = Path(tmp) / "plans"
        write_retained_plan(plans_dir, 1, plan_v1)
        for desc, mutated_family in mutations:
            plan_v2 = make_plan([mutated_family, repair_job], plan_attempt=2)
            write_retained_plan(plans_dir, 2, plan_v2)
            try:
                verify_required_jobs(
                    default_needs(plan_v2),
                    plan_raw=json.dumps(plan_v2),
                    plans_dir=plans_dir,
                    run_record=run_rec,
                    jobs=jobs,
                    expected_run_id=51716181998,
                    current_attempt=2,
                    expected_event="pull_request",
                    expected_tested_sha=MERGE_SHA,
                    expected_head_sha=HEAD_SHA,
                )
                raise AssertionError(f"mutated effective spec ({desc}) must fail continuity")
            except VerificationError as error:
                assert "effective selection" in str(error) and "ci (rust:families)" in str(error), (
                    f"{desc}: {error}"
                )


def test_real_selector_to_verifier_round_trip_across_routes_and_events() -> None:
    storage_exclusion = (
        "not (package(wyrd-storage) and binary(integration) and "
        "test(/^(integration_(azurite|gcs|rustfs)::|handle_crud::(azure|gcs|s3)_)/))"
    )
    origin_filter = "test(=pg_router_smoke::console_configured_origin)"

    def jobs_by_name(plan: Mapping[str, Any]) -> dict[str, dict[str, Any]]:
        return {job["name"]: job for job in plan["jobs"]}

    for event in ("pull_request", "push"):
        tested_sha = MERGE_SHA if event == "pull_request" else HEAD_SHA
        extra_verify_env = {
            "WYRD_EVENT_NAME": event,
            "GITHUB_SHA": tested_sha,
            "CI_HEAD_SHA": HEAD_SHA if event == "pull_request" else "",
        }
        py_scoped_names = {
            "python (ubuntu-24.04 / py3.13)",
            "python (macos-15 / py3.13)",
            *(("python (ubuntu-24.04 / py3.14)",) if event == "pull_request" else ()),
        }
        py_full_names = {
            "python (macos-15 / py3.13)",
            *(("python (ubuntu-24.04 / py3.14)",) if event == "pull_request" else ()),
        }

        routes: list[tuple[str, list[str], Callable[[dict[str, Any]], None], str]] = [
            (
                "scoped-rust-client",
                ["crates/shared/wyrd-client/src/config.rs"],
                lambda p: (
                    assert_route_expectations(
                        p,
                        required_names={
                            "ci (checks)",
                            "ci (rust:families)",
                            "ci (rust:journeys)",
                            "ci (typescript)",
                            "rust client (ubuntu-24.04)",
                            "rust client (macos-15)",
                            "typescript (ubuntu-24.04)",
                            "typescript (macos-15)",
                            *py_scoped_names,
                            "docs",
                        },
                        env_checks={
                            "rust client (ubuntu-24.04)": "ubuntu-24.04",
                            "rust client (macos-15)": "macos-15",
                            "ci (rust:journeys)": "ubuntu-24.04",
                            "ci (typescript)": "ubuntu-24.04",
                        },
                        lane_checks={
                            "rust client (ubuntu-24.04)": ["test:wyrd-sdk", "test:wyrd-client"],
                            "docs": ["docs:check"],
                        },
                        target_checks={
                            "rust client (ubuntu-24.04)": ["--lib"],
                            "ci (rust:families)": ["--test server_transport"],
                            "docs": ["--example gen_schemas", "pnpm:test"],
                        },
                        filter_checks={"ci (rust:families)": [origin_filter]},
                    )
                ),
                "rust client (macos-15)",
            ),
            (
                "scoped-typescript",
                ["sdks/wyrd-sdk-ts/wyrd/src/index.ts"],
                lambda p: (
                    assert_route_expectations(
                        p,
                        exact_names={
                            "ci (checks)",
                            "ci (rust:journeys)",
                            "ci (typescript)",
                            "typescript (ubuntu-24.04)",
                            "typescript (macos-15)",
                        },
                        env_checks={
                            "typescript (ubuntu-24.04)": "ubuntu-24.04",
                            "typescript (macos-15)": "macos-15",
                            "ci (rust:journeys)": "ubuntu-24.04",
                            "ci (typescript)": "ubuntu-24.04",
                        },
                        target_checks={"typescript (ubuntu-24.04)": ["tsc", "tests/unit"]},
                    )
                ),
                "typescript (macos-15)",
            ),
            (
                "scoped-python",
                ["sdks/wyrd-sdk-python/python/wyrd/__init__.py"],
                lambda p: (
                    assert_route_expectations(
                        p,
                        exact_names={
                            "ci (checks)",
                            "ci (python)",
                            "ci (rust:journeys)",
                            *py_scoped_names,
                        },
                        env_checks={
                            "python (macos-15 / py3.13)": "macos-15 / py3.13",
                            "ci (rust:journeys)": "ubuntu-24.04",
                        },
                        lane_checks={"ci (rust:journeys)": ["test:identity:journey"]},
                        target_checks={
                            "python (ubuntu-24.04 / py3.13)": ["tests/unit"],
                            "python (macos-15 / py3.13)": ["tests/unit"],
                        },
                        filter_checks={
                            "python (ubuntu-24.04 / py3.13)": ["-m not tensorflow", "-m tensorflow"],
                            "python (macos-15 / py3.13)": ["-m not tensorflow", "-m tensorflow"],
                            "ci (rust:journeys)": ["-m identity"],
                        },
                    )
                ),
                "python (macos-15 / py3.13)",
            ),
            (
                "scoped-bifrost-scribe-test",
                ["crates/wyrd/wyrd-testing/tests/bifrost/scribe/write_read.rs"],
                lambda p: (
                    assert_route_expectations(
                        p,
                        exact_names={"ci (bifrost)"},
                        lane_checks={"ci (bifrost)": ["verify:bifrost"]},
                        target_checks={"ci (bifrost)": ["--test server_transport"]},
                        feature_checks={
                            "ci (bifrost)": [
                                "bifrost-oracle/test-support",
                                "bifrost-oracle/bench-support",
                                "wyrd-server/test-support",
                            ]
                        },
                        filter_checks={"ci (bifrost)": [origin_filter]},
                    )
                ),
                "ci (bifrost)",
            ),
            (
                "scoped-bifrost-oracle",
                ["crates/vala/bifrost-oracle/src/lib.rs"],
                lambda p: (
                    assert_route_expectations(
                        p,
                        required_names={
                            "ci (checks)",
                            "ci (rust:families)",
                            "ci (rust:gateway)",
                            "ci (rust:journeys)",
                            "ci (storage)",
                            "ci (python)",
                            "ci (typescript)",
                            "ci (verify:bifrost)",
                            "docs",
                            "image (ubuntu-24.04)",
                            "image (ubuntu-24.04-arm)",
                            "rocky bundle (amd64)",
                            "image (rocky-9-amd64)",
                            *py_scoped_names,
                        },
                        lane_checks={
                            "ci (verify:bifrost)": ["verify:bifrost"],
                            "docs": ["docs:check"],
                        },
                        target_checks={"ci (verify:bifrost)": ["--test server_transport"]},
                        feature_checks={
                            "ci (verify:bifrost)": [
                                "bifrost-oracle/test-support",
                                "bifrost-oracle/bench-support",
                                "wyrd-server/test-support",
                            ]
                        },
                        filter_checks={"ci (verify:bifrost)": [origin_filter]},
                    )
                ),
                "ci (verify:bifrost)",
            ),
            (
                "scoped-vala-and-storage-families",
                ["crates/wyrd/wyrd-storage/src/lib.rs"],
                lambda p: (
                    assert_route_expectations(
                        p,
                        required_names={
                            "ci (checks)",
                            "ci (rust:families)",
                            "ci (storage)",
                            "docs",
                        },
                        feature_checks={"ci (rust:families)": ["bifrost-oracle/test-support"]},
                        target_checks={"ci (rust:families)": ["--test server_transport"]},
                        filter_checks={"ci (rust:families)": [storage_exclusion, origin_filter]},
                    )
                ),
                "ci (rust:families)",
            ),
            (
                "scoped-wyrd-server",
                ["crates/wyrd/wyrd-server/src/state.rs"],
                lambda p: (
                    assert_route_expectations(
                        p,
                        required_names={
                            "ci (checks)",
                            "ci (rust:families)",
                            "image (ubuntu-24.04)",
                            "image (ubuntu-24.04-arm)",
                            "rocky bundle (amd64)",
                            "image (rocky-9-amd64)",
                            "docs",
                        },
                        target_checks={"ci (rust:families)": ["--test server_transport"]},
                        filter_checks={"ci (rust:families)": [origin_filter]},
                        absent_features={"ci (rust:families)": ["bifrost-oracle/test-support"]},
                        absent_filters={"ci (rust:families)": [storage_exclusion]},
                    )
                ),
                "image (ubuntu-24.04-arm)",
            ),
            (
                "full-gate",
                ["Cargo.lock"],
                lambda p: (
                    assert_route_expectations(
                        p,
                        exact_names={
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
                            *py_full_names,
                            "ui",
                            "image (ubuntu-24.04)",
                            "image (ubuntu-24.04-arm)",
                            "rocky bundle (amd64)",
                            "image (rocky-9-amd64)",
                        },
                        env_checks={
                            "ci (gate:rust:journeys)": "ubuntu-24.04",
                            "ci (gate:typescript)": "ubuntu-24.04",
                            "ui": "ubuntu-24.04",
                            "rocky bundle (amd64)": "rockylinux:9",
                        },
                        lane_checks={"ui": ["ui:check"]},
                        target_checks={
                            "ci (gate:rust:families)": ["--test server_transport"],
                            "ui": ["pnpm:check", "pnpm:test", "brand/gen-theme.mjs --check"],
                            "python (macos-15 / py3.13)": ["tests/unit"],
                            "image (ubuntu-24.04)": ["--test server_transport", "--test server_platform"],
                            "image (ubuntu-24.04-arm)": ["--test server_transport", "--test server_platform"],
                            "image (rocky-9-amd64)": ["--test server_transport", "--test server_platform"],
                            "rocky bundle (amd64)": ["scripts/build.sh bundle"],
                        },
                        feature_checks={"ci (gate:rust:families)": ["bifrost-oracle/test-support"]},
                        filter_checks={
                            "ci (gate:rust:families)": [storage_exclusion, origin_filter],
                            "python (macos-15 / py3.13)": ["-m not tensorflow", "-m tensorflow"],
                            "image (ubuntu-24.04)": [
                                "test(=startup_image_journey::startup_image_write)",
                                "test(=startup_image_journey::startup_image_verify)",
                                "test(=identity_ui_e2e::production_ui_container_journey)",
                            ],
                            "image (ubuntu-24.04-arm)": [
                                "test(=startup_image_journey::startup_image_write)",
                                "test(=startup_image_journey::startup_image_verify)",
                                "test(=identity_ui_e2e::production_ui_container_journey)",
                            ],
                            "image (rocky-9-amd64)": [
                                "test(=startup_image_journey::startup_image_write)",
                                "test(=startup_image_journey::startup_image_verify)",
                                "test(=identity_ui_e2e::production_ui_container_journey)",
                            ],
                        },
                        absent_filters={
                            "image (ubuntu-24.04)": ["test(=startup_image_journey::$1)"],
                            "image (ubuntu-24.04-arm)": ["test(=startup_image_journey::$1)"],
                            "image (rocky-9-amd64)": ["test(=startup_image_journey::$1)"],
                        },
                    )
                ),
                "ci (gate:rust:bifrost)",
            ),
        ]

        for idx, (label, paths, check_fn, missing_child) in enumerate(routes, start=1):
            run_id = (70000 if event == "pull_request" else 80000) + idx
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                plans_dir = root / "plans"
                plan, _ = run_real_selector(
                    paths,
                    event=event,
                    run_id=run_id,
                    plan_file=plans_dir / "ci-plan-attempt-1" / "plan.json",
                )
                check_fn(plan)
                assert plan["accounted_empty"] is False
                assert plan["selection"]["targets"], f"{event}/{label}: empty selection targets"

                job_records = [
                    api_job("detect changes", job_id=1, run_id=run_id, head_sha=HEAD_SHA),
                    *(
                        api_job(job["name"], job_id=10 + pos, run_id=run_id, head_sha=HEAD_SHA)
                        for pos, job in enumerate(plan["jobs"])
                    ),
                ]
                ok_res = run_verify_cli(
                    default_needs(plan),
                    plan=plan,
                    plans_dir=plans_dir,
                    run_payload=api_run(run_id=run_id, event=event, head_sha=HEAD_SHA),
                    pages_payload=[{"total_count": len(job_records), "jobs": job_records}],
                    extra_env={**extra_verify_env, "GITHUB_RUN_ID": str(run_id)},
                )
                assert ok_res.returncode == 0, f"{event}/{label}: {ok_res.stderr}"

                # Drop one required matrix child while keeping its role green -> must fail naming it.
                without_child = [rec for rec in job_records if rec["name"] != missing_child]
                assert len(without_child) == len(job_records) - 1, missing_child
                missing_res = run_verify_cli(
                    default_needs(plan),
                    plan=plan,
                    plans_dir=plans_dir,
                    run_payload=api_run(run_id=run_id, event=event, head_sha=HEAD_SHA),
                    pages_payload=[{"total_count": len(without_child), "jobs": without_child}],
                    extra_env={**extra_verify_env, "GITHUB_RUN_ID": str(run_id)},
                )
                assert missing_res.returncode != 0, f"{event}/{label}: missing {missing_child} passed"
                assert missing_child in missing_res.stderr, f"{event}/{label}: {missing_res.stderr}"

        # Real selector partial-rerun continuity failure:
        # Attempt 1 selected wyrd-server (no bifrost-oracle/test-support or wyrd-storage exclusion
        # in ci (rust:families)); attempt 2 selected wyrd-storage (adds both under the same name).
        run_id = 91000 if event == "pull_request" else 92000
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plans_dir = root / "plans"
            plan_a1, _ = run_real_selector(
                ["crates/wyrd/wyrd-server/src/state.rs"],
                event=event,
                run_id=run_id,
                plan_attempt=1,
                plan_file=plans_dir / "ci-plan-attempt-1" / "plan.json",
            )
            plan_a2, _ = run_real_selector(
                ["crates/wyrd/wyrd-storage/src/lib.rs"],
                event=event,
                run_id=run_id,
                plan_attempt=2,
                plan_file=plans_dir / "ci-plan-attempt-2" / "plan.json",
            )
            assert "ci (rust:families)" in jobs_by_name(plan_a1)
            assert "ci (rust:families)" in jobs_by_name(plan_a2)
            assert jobs_by_name(plan_a1)["ci (rust:families)"]["features"] != jobs_by_name(plan_a2)["ci (rust:families)"]["features"]
            assert jobs_by_name(plan_a1)["ci (rust:families)"]["filters"] != jobs_by_name(plan_a2)["ci (rust:families)"]["filters"]

            a1_records = [
                api_job("detect changes", job_id=100, run_id=run_id, head_sha=HEAD_SHA, attempt=1, created=0, started=1, completed=2),
                *(
                    api_job(
                        job["name"],
                        job_id=101 + pos,
                        run_id=run_id,
                        head_sha=HEAD_SHA,
                        attempt=1,
                        created=2,
                        started=3,
                        completed=15,
                    )
                    for pos, job in enumerate(plan_a1["jobs"])
                ),
            ]
            # Attempt 2 reruns detect changes and everything else fresh EXCEPT ci (rust:families),
            # which is carried from attempt 1 with attempt 1's started/completed timestamps.
            a2_records = [
                api_job("detect changes", job_id=200, run_id=run_id, head_sha=HEAD_SHA, attempt=2, created=30, started=31, completed=32),
                *(
                    api_job(
                        job["name"],
                        job_id=201 + pos,
                        run_id=run_id,
                        head_sha=HEAD_SHA,
                        attempt=2,
                        created=30,
                        started=3 if job["name"] == "ci (rust:families)" else 33,
                        completed=15 if job["name"] == "ci (rust:families)" else 45,
                    )
                    for pos, job in enumerate(plan_a2["jobs"])
                ),
            ]
            all_recs = a1_records + a2_records
            res = run_verify_cli(
                default_needs(plan_a2),
                plan=plan_a2,
                plans_dir=plans_dir,
                run_payload=api_run(run_id=run_id, event=event, head_sha=HEAD_SHA, run_attempt=2),
                pages_payload=[{"total_count": len(all_recs), "jobs": all_recs}],
                extra_env={
                    **extra_verify_env,
                    "GITHUB_RUN_ID": str(run_id),
                    "GITHUB_RUN_ATTEMPT": "2",
                },
            )
            assert res.returncode != 0, f"{event}: carried ci (rust:families) with changed filters/features must fail"
            assert "effective selection" in res.stderr and "ci (rust:families)" in res.stderr, res.stderr
            assert "complete rerun is required" in res.stderr, res.stderr


def assert_route_expectations(
    plan: Mapping[str, Any],
    *,
    exact_names: set[str] | None = None,
    required_names: set[str] | None = None,
    env_checks: Mapping[str, str] = {},
    lane_checks: Mapping[str, Sequence[str]] = {},
    target_checks: Mapping[str, Sequence[str]] = {},
    feature_checks: Mapping[str, Sequence[str]] = {},
    filter_checks: Mapping[str, Sequence[str]] = {},
    absent_features: Mapping[str, Sequence[str]] = {},
    absent_filters: Mapping[str, Sequence[str]] = {},
) -> None:
    by_name = {job["name"]: job for job in plan["jobs"]}
    if exact_names is not None:
        assert set(by_name) == exact_names, f"expected {sorted(exact_names)}, got {sorted(by_name)}"
    if required_names is not None:
        missing = required_names - set(by_name)
        assert not missing, f"missing expected jobs {sorted(missing)} in {sorted(by_name)}"
    for name, expected_env in env_checks.items():
        assert by_name[name]["environment"] == expected_env, f"{name}: {by_name[name]['environment']}"
    for name, expected_lanes in lane_checks.items():
        for lane in expected_lanes:
            assert lane in by_name[name]["lanes"], f"{name} missing lane {lane}: {by_name[name]['lanes']}"
    for name, expected_targets in target_checks.items():
        for target in expected_targets:
            assert target in by_name[name]["targets"], (
                f"{name} missing target {target}: {by_name[name]['targets']}"
            )
    for name, expected_features in feature_checks.items():
        for feature in expected_features:
            assert feature in by_name[name]["features"], (
                f"{name} missing feature {feature}: {by_name[name]['features']}"
            )
    for name, expected_filters in filter_checks.items():
        for flt in expected_filters:
            assert flt in by_name[name]["filters"], (
                f"{name} missing filter {flt}: {by_name[name]['filters']}"
            )
    for name, unexpected_features in absent_features.items():
        for feature in unexpected_features:
            assert feature not in by_name[name]["features"], (
                f"{name} unexpectedly has feature {feature}: {by_name[name]['features']}"
            )
    for name, unexpected_filters in absent_filters.items():
        for flt in unexpected_filters:
            assert flt not in by_name[name]["filters"], (
                f"{name} unexpectedly has filter {flt}: {by_name[name]['filters']}"
            )


def test_shell_function_expansion_respects_quoting_escaping_and_chaining() -> None:
    import runpy

    selector = runpy.run_path(str(SCRIPTS / "select-ci.py"))
    split = selector["_split_shell_commands"]

    # Double-quoted `$1` expands for spaced AND compact (`&&`, `||`, `;`, `|`) chains.
    chained = (
        "sdk_phase() {\n"
        '  cargo nextest run -p wyrd-testing --test server_transport -E "test(=startup::$1)"\n'
        "}\n"
        "sdk_phase write&&sdk_phase verify;sdk_phase restart||sdk_phase fallback|cat\n"
    )
    cmds = split(chained)
    filters = [cmd[cmd.index("-E") + 1] for cmd in cmds if "-E" in cmd]
    assert filters == [
        "test(=startup::write)",
        "test(=startup::verify)",
        "test(=startup::restart)",
        "test(=startup::fallback)",
    ], filters

    # Adjacent suffixes match POSIX Bash (`${1}_suffix`, `$1suffix`, `$10`).
    adjacent = (
        "f() {\n"
        '  echo "${1}_suffix" "$1suffix" "$10"\n'
        "}\n"
        "f write\n"
    )
    assert split(adjacent) == [["echo", "write_suffix", "writesuffix", "write0"]], split(adjacent)

    # Quoted and escaped semicolons stay part of their arguments and do not split commands.
    quoted_semi = split('echo "value;" value\\; tail')
    assert quoted_semi == [["echo", "value;", "value;", "tail"]], quoted_semi

    # Compact `&` background separator splits invocations while `2>&1` redirection stays intact.
    bg_script = (
        "sdk_phase() {\n"
        '  echo "$1" 2>&1\n'
        "}\n"
        "sdk_phase write&sdk_phase verify\n"
        "wait\n"
    )
    assert split(bg_script) == [
        ["echo", "write", "2>&1"],
        ["echo", "verify", "2>&1"],
        ["wait"],
    ], split(bg_script)

    # Single-quoted `'$1'` and escaped `\$1` must NOT expand to the call-site argument.
    single_quoted = (
        "sdk_phase() {\n"
        "  cargo nextest run -E 'test(=startup::$1)'\n"
        "}\n"
        "sdk_phase write\n"
    )
    sq_cmds = split(single_quoted)
    sq_filters = [cmd[cmd.index("-E") + 1] for cmd in sq_cmds if "-E" in cmd]
    assert sq_filters == ["test(=startup::$1)"], sq_filters

    escaped = (
        "sdk_phase() {\n"
        '  cargo nextest run -E "test(=startup::\\$1)"\n'
        "}\n"
        "sdk_phase write\n"
    )
    esc_cmds = split(escaped)
    esc_filters = [cmd[cmd.index("-E") + 1] for cmd in esc_cmds if "-E" in cmd]
    assert esc_filters == ["test(=startup::$1)"], esc_filters

    # Compact chain digest sensitivity on real build_plan: write&&verify != write&&write.
    from unittest.mock import patch

    def make_full_plan() -> Any:
        return selector["build_plan"](
            selector["Selection"](),
            {"changed_packages": "", "rust_packages": ""},
            selector["gate_jobs"](str(REPO_ROOT)),
            root=str(REPO_ROOT),
            event="pull_request",
            full_gate=True,
            bifrost_only=False,
            candidate={"base_sha": BASE_SHA, "head_sha": HEAD_SHA, "tested_sha": MERGE_SHA},
            run_id=99,
            plan_attempt=1,
        )[0]

    base_plan = make_full_plan()
    orig_read = Path.read_text

    def with_compact(second_arg: str):
        def _read(path: Path, *args: Any, **kwargs: Any) -> str:
            text = orig_read(path, *args, **kwargs)
            if path.name == "test-startup-prod.sh":
                text = text.replace("\nsdk_phase startup_image_verify\n", "\n")
                text = text.replace(
                    "sdk_phase startup_image_write\n",
                    f"sdk_phase startup_image_write&&sdk_phase {second_arg}\n",
                )
            return text

        return _read

    with patch.object(Path, "read_text", with_compact("startup_image_verify")):
        compact_same = make_full_plan()
    with patch.object(Path, "read_text", with_compact("startup_image_write")):
        compact_diff = make_full_plan()
    assert compact_same.plan_digest == base_plan.plan_digest
    assert compact_diff.plan_digest != base_plan.plan_digest

    # gate:checks resolves `for features in '' cloud` cleanly and ignores diagnostic `echo` wording.
    checks_job = next(job for job in base_plan.jobs if job.name == "ci (gate:checks)")
    assert "cloud" in checks_job.features, checks_job.features
    assert "$features" not in checks_job.features, checks_job.features
    assert all("FAIL:" not in target for target in checks_job.targets), checks_job.targets

    def without_cloud(path: Path, *args: Any, **kwargs: Any) -> str:
        text = orig_read(path, *args, **kwargs)
        if path.name == "deps.sh":
            assert "for features in '' cloud; do" in text
            text = text.replace("for features in '' cloud; do", "for features in ''; do")
        return text

    def reworded_diag(path: Path, *args: Any, **kwargs: Any) -> str:
        text = orig_read(path, *args, **kwargs)
        if path.name == "deps.sh":
            assert "unknown extracted server crate" in text
            text = text.replace("unknown extracted server crate", "unregistered server crate")
        return text

    with patch.object(Path, "read_text", without_cloud):
        no_cloud_plan = make_full_plan()
    with patch.object(Path, "read_text", reworded_diag):
        reworded_plan = make_full_plan()
    assert no_cloud_plan.plan_digest != base_plan.plan_digest
    assert reworded_plan.plan_digest == base_plan.plan_digest

    # Python jobs retain extension build features (`testing`) and changing them changes plan_digest.
    import tomllib

    py_jobs = [job for job in base_plan.jobs if "python" in job.name]
    assert py_jobs and all("testing" in job.features for job in py_jobs), [
        (job.name, job.features) for job in py_jobs
    ]
    orig_toml_load = tomllib.load

    def swapped_py_feature(fh: Any) -> Any:
        data = orig_toml_load(fh)
        task = data["tasks"]["py:build:testing"]
        assert "--features testing" in task["run"]
        task["run"] = task["run"].replace("--features testing", "--features python")
        return data

    with patch.object(tomllib, "load", swapped_py_feature):
        py_mut_plan = make_full_plan()
    assert py_mut_plan.plan_digest != base_plan.plan_digest

    # Positional `"$@"` / `"${@}"` stay separate args; `"$*"` / `"${*}"` join into one arg;
    # named-only substitution preserves positional `$@` / `$*`.
    subst = selector["_substitute_shell_vars"]
    assert split('f() {\n  echo "$@"\n}\nf a b') == [["echo", "a", "b"]]
    assert split('f() {\n  echo "${@}"\n}\nf a b') == [["echo", "a", "b"]]
    assert split('f() {\n  echo "$*"\n}\nf a b') == [["echo", "a b"]]
    assert split('f() {\n  echo "${*}"\n}\nf a b') == [["echo", "a b"]]
    assert subst('cmd "$x" "$@" "$*"', variables={"x": "v"}) == 'cmd "v" "$@" "$*"'


if __name__ == "__main__":
    tests: dict[str, Callable[[], None]] = {
        name: fn for name, fn in globals().items() if name.startswith("test_")
    }
    for name, test in tests.items():
        test()
        print(f"OK  {name}")
    print(f"\nResults: {len(tests)} passed")
