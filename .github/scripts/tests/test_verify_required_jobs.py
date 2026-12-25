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

from ci_report import JobRecord, RunRecord
from verify_required_jobs import (
    PLAN_SCHEMA_VERSION,
    WORKFLOW_ROLES,
    VerificationError,
    plan_digest,
    verify_required_jobs,
)

REPO_ROOT = SCRIPTS.parent.parent
BASE_SHA = "1" * 40
HEAD_SHA = "2" * 40
MERGE_SHA = "3" * 40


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
) -> dict[str, Any]:
    return {
        "role": role,
        "name": name,
        "matrix": {} if matrix is None else dict(matrix),
        "partition": partition,
        "lanes": list(lanes),
        "packages": list(packages),
        "targets": list(targets),
        "features": list(features),
        "filters": list(filters),
        "environment": environment,
        "needs": list(needs),
    }


def make_plan(
    jobs: Sequence[dict[str, Any]],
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
    rust_packages: Sequence[str] = (),
) -> dict[str, Any]:
    plan: dict[str, Any] = {
        "version": PLAN_SCHEMA_VERSION,
        "event": event,
        "run_id": run_id,
        "plan_attempt": plan_attempt,
        "candidate": {
            "base_sha": base_sha,
            "head_sha": head_sha,
            "tested_sha": tested_sha,
        },
        "full_gate": full_gate,
        "full_gate_reason": full_gate_reason,
        "bifrost_only": bifrost_only,
        "accounted_empty": (not full_gate and len(jobs) == 0)
        if accounted_empty is None
        else accounted_empty,
        "selection": {
            "changed_packages": [],
            "rust_packages": list(rust_packages),
            "lanes": [],
            "targets": [],
            "features": [],
            "filters": [],
        },
        "jobs": list(jobs),
    }
    plan["plan_digest"] = plan_digest(plan)
    return plan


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
        changed = root / "changed.txt"
        changed.write_text("changes/active/example/spec.md\nREADME.md\n", encoding="utf-8")
        outputs = root / "outputs.txt"
        plan_file = root / "plans" / "ci-plan-attempt-1" / "plan.json"
        env = {
            **os.environ,
            "WYRD_CHANGED_FILES": str(changed),
            "WYRD_EVENT_NAME": "pull_request",
            "WYRD_CHANGE_BASE": BASE_SHA,
            "WYRD_CHANGE_HEAD": HEAD_SHA,
            "WYRD_MERGE_SHA": MERGE_SHA,
            "GITHUB_RUN_ID": "51823364912",
            "GITHUB_RUN_ATTEMPT": "1",
            "GITHUB_OUTPUT": str(outputs),
            "WYRD_PLAN_FILE": str(plan_file),
        }
        proc = subprocess.run(
            ["bash", str(SCRIPTS / "detect-changes.sh")],
            cwd=REPO_ROOT,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=True,
        )
        assert proc.returncode == 0
        plan = json.loads(plan_file.read_text(encoding="utf-8"))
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

        # Unaccounted empty plan fails.
        unaccounted = make_plan([], accounted_empty=False)
        res = run_verify_cli(default_needs(unaccounted), plan=unaccounted, plans_dir=plans_dir)
        assert res.returncode != 0 and "accounted_empty=true" in res.stderr, res.stderr

        # Full gate with zero jobs fails.
        bad_full = make_plan([], full_gate=True, accounted_empty=False)
        res = run_verify_cli(default_needs(bad_full), plan=bad_full, plans_dir=plans_dir)
        assert res.returncode != 0 and "full_gate plan cannot contain zero jobs" in res.stderr, res.stderr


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

        # Container jobs (e.g. rockylinux:9 running as root over a runner-owned
        # checkout) require safe.directory=${PWD}; also surface git stderr.
        work = Path(tmp) / "container-checkout"
        work.mkdir()
        bin_dir = Path(tmp) / "bin"
        bin_dir.mkdir()
        args_log = Path(tmp) / "git-args.txt"
        fake_git = bin_dir / "git"
        fake_git.write_text(
            "#!/usr/bin/env bash\n"
            f'printf "%s\\n" "$@" > "{args_log}"\n'
            'if [[ "$*" == *"safe.directory="* ]]; then\n'
            f'  echo "{MERGE_SHA}"\n'
            "  exit 0\n"
            "fi\n"
            'echo "fatal: detected dubious ownership" >&2\n'
            "exit 128\n",
            encoding="utf-8",
        )
        fake_git.chmod(0o755)
        checker = SCRIPTS / "verify-checkout.sh"
        ok_res = subprocess.run(
            ["bash", str(checker), MERGE_SHA],
            cwd=work,
            env={"PATH": f"{bin_dir}{os.pathsep}{os.environ.get('PATH', '')}"},
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )
        assert ok_res.returncode == 0, ok_res.stderr
        recorded_args = args_log.read_text(encoding="utf-8").splitlines()
        assert "-c" in recorded_args and f"safe.directory={work}" in recorded_args, recorded_args

        fail_res = subprocess.run(
            ["bash", str(checker), MERGE_SHA],
            cwd=work,
            env={"PATH": os.environ.get("PATH", "")},
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )
        assert fail_res.returncode == 1
        assert "unable to resolve HEAD commit" in fail_res.stderr
        assert "not a git repository" in fail_res.stderr.lower(), fail_res.stderr


if __name__ == "__main__":
    tests: dict[str, Callable[[], None]] = {
        name: fn for name, fn in globals().items() if name.startswith("test_")
    }
    for name, test in tests.items():
        test()
        print(f"OK  {name}")
    print(f"\nResults: {len(tests)} passed")
