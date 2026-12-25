#!/usr/bin/env python3
"""Self-tests for .github/scripts/ci_report.py: lane records and run arithmetic."""

from __future__ import annotations

import os
import re
import subprocess
import sys
import tempfile
from collections.abc import Callable, Sequence
from pathlib import Path
from typing import Any, NamedTuple

SCRIPTS = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(SCRIPTS))
sys.dont_write_bytecode = True

from ci_report import (
    ActionsLookupError,
    JobRecord,
    RunRecord,
    classify,
    execution_identity,
    parse_jobs_pages,
    report,
    resolve_execution_origins,
)

# An object as the Actions API returns it, before ci_report validates it.
Payload = dict[str, Any]

# Stands in for mise: records each lane it is asked to run, then behaves by name.
FAKE_MISE = """#!/bin/sh
echo "$2" >> "$RAN"
case "$2" in
  fails) exit 3 ;;
  fails-tests) exit 100 ;;
  kills-worker) kill -9 $PPID ;;
  writes-summary) echo "lane's own note" >> "$GITHUB_STEP_SUMMARY" ;;
esac
"""


class LaneRun(NamedTuple):
    """The observable result of one `ci_report.py lanes` process."""

    code: int
    summary: str
    ran: list[str]
    errors: str


def run_lanes(*lanes: str, **extra: str) -> LaneRun:
    """Run lanes against the fake mise."""
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "mise").write_text(FAKE_MISE)
        (root / "mise").chmod(0o755)
        settings = {
            "PATH": f"{root}{os.pathsep}{os.defpath}",
            "RAN": str(root / "ran"),
            "GITHUB_STEP_SUMMARY": str(root / "summary"),
            "GITHUB_SERVER_URL": "https://github.com",
            "GITHUB_REPOSITORY": "o/r",
            "GITHUB_RUN_ID": "77",
            "GITHUB_RUN_ATTEMPT": "2",
            "GITHUB_WORKFLOW": "lints-test",
            "GITHUB_EVENT_NAME": "pull_request",
            "GITHUB_REF": "refs/pull/9/merge",
            "GITHUB_SHA": "merge-sha",
            "CI_JOB_NAME": "ci (gate:typescript+gate:rust:journeys)",
            **extra,
        }
        done = subprocess.run(
            [sys.executable, str(SCRIPTS / "ci_report.py"), "lanes", *lanes],
            cwd=root,
            env=settings,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )
        summary = (root / "summary").read_text() if (root / "summary").exists() else ""
        return LaneRun(done.returncode, summary, (root / "ran").read_text().split(), done.stderr)


def job(
    name: str,
    start: int | None,
    end: int | None,
    attempt: int = 1,
    created: int | None = None,
    steps: Sequence[tuple[str, int | None, int | None]] = (),
    **fields: object,
) -> Payload:
    """Build an API job; times are minutes after 10:00, or None when absent."""
    return {
        "name": name,
        "html_url": f"https://github.com/o/r/job/{name}",
        "run_attempt": attempt,
        "status": "completed",
        "conclusion": "success",
        "runner_name": f"runner-{name}-{start}",
        "created_at": at(start if created is None else created),
        "started_at": at(start),
        "completed_at": at(end),
        "steps": [
            {"name": step, "conclusion": "success", "started_at": at(a), "completed_at": at(b)}
            for step, a, b in steps
        ],
        **fields,
    }


def at(minute: int | None) -> str | None:
    """Return the API timestamp `minute` minutes after 10:00."""
    return None if minute is None else f"2026-12-24T{10 + minute // 60}:{minute % 60:02}:00Z"


def run(**fields: object) -> Payload:
    """Build an API run created at 10:00."""
    return {
        "id": 77,
        "name": "lints-test",
        "event": "pull_request",
        "status": "completed",
        "conclusion": "success",
        "head_sha": "head-sha",
        "html_url": "https://github.com/o/r/actions/runs/77",
        "run_attempt": 1,
        "created_at": at(0),
        **fields,
    }


def report_of(run_payload: Payload, job_payloads: Sequence[Payload]) -> str:
    """Report API payloads through the same parsing the command uses."""
    return report(RunRecord.from_api(run_payload), [JobRecord.from_api(raw) for raw in job_payloads])


def cells(text: str, first: str) -> list[str]:
    """Return the table row whose first cell is `first`, or its link."""
    for line in text.splitlines():
        row = [cell.strip() for cell in line.strip("|").split("|")]
        if row[0] == first or row[0].startswith(f"[{first}]("):
            return row[1:]
    raise AssertionError(f"no row {first} in:\n{text}")


def field(text: str, label: str) -> str:
    """Return the value of the report line that starts with `label`."""
    return next(line.split(": ", 1)[1] for line in text.splitlines() if line.startswith(f"- {label}"))


def test_unwritable_summary_never_changes_the_lane_result() -> None:
    # A directory cannot be read or written as the summary, even by root.
    with tempfile.TemporaryDirectory() as directory:
        done = run_lanes("passes", "fails-tests", "never", GITHUB_STEP_SUMMARY=directory)
    assert done.code == 100 and done.ran == ["passes", "fails-tests"], done
    assert "lane summary not written" in done.errors, done.errors


def test_every_lane_is_recorded_with_its_job_identity() -> None:
    code, summary, ran, _ = run_lanes(
        "writes-summary", "second", CI_JOB_ID="55", CI_RUST_CACHE_HIT="true", CI_HEAD_SHA="pr-head"
    )
    assert code == 0 and ran == ["writes-summary", "second"]
    for lane in ran:
        status, spent = cells(summary, f"`{lane}`")
        assert status == "passed" and re.fullmatch(r"\d+m\d\ds", spent), summary
    for identity in (
        "Class: full PR; event `pull_request`; ref `refs/pull/9/merge`",
        "actions/runs/77/attempts/2",
        "actions/runs/77/job/55",
        "Tested SHA `merge-sha`; PR head `pr-head`",
        "Rust cache: exact hit",
    ):
        assert identity in summary, f"missing {identity} in:\n{summary}"
    assert summary.count("### Lanes:") == 1 and "lane's own note" in summary, summary


def test_first_lane_failure_keeps_its_time_and_names_the_unreached_lane() -> None:
    code, summary, ran, _ = run_lanes("fails", "later")
    assert code == 3 and ran == ["fails"]
    status, spent = cells(summary, "`fails`")
    assert status == "failed (exit 3)" and re.fullmatch(r"\d+m\d\ds", spent), summary
    assert cells(summary, "`later`") == ["unreached", "-"], summary
    assert "Class: scoped PR;" in run_lanes("second", CI_JOB_NAME="ci (checks)")[1]
    assert "job id unknown" in summary and "Rust cache: unknown" in summary, summary


def test_killed_worker_leaves_the_running_lane_visible() -> None:
    code, summary, _, _ = run_lanes("kills-worker", "later")
    assert code != 0
    assert cells(summary, "`kills-worker`") == ["started, no result recorded", "unknown"], summary
    assert cells(summary, "`later`") == ["unreached", "-"], summary


def test_overlap_and_partial_rerun_arithmetic() -> None:
    first = [
        job("a", 5, 25, created=2),
        job("b", 5, 35, conclusion="failure"),
        job("docs", 5, 5, conclusion="skipped", runner_name=None),
    ]
    # The rerun of b runs 60-70; GitHub lists untouched a again under attempt 2.
    second = [job("a", 5, 25, attempt=2, created=58), job("b", 60, 70, attempt=2, created=58)]
    text = report_of(run(run_attempt=2), first + second)
    assert field(text, "Elapsed").startswith("70m00s"), text
    assert field(text, "Occupied runner-minutes") == "60.0", text
    assert cells(text, "queue")[0] == "5m00s", text
    rows = [line for line in text.splitlines() if line.startswith("| [")]
    assert len(rows) == 4, text
    assert cells(text, "docs")[1:4] == ["skipped", "-", "-"], text
    assert cells(text, "b")[1] == "failure", text


def test_phases_come_from_steps_and_mixed_steps_stay_unknown() -> None:
    steps = [
        ("Run actions/checkout@v7", 0, 1),
        ("Run ./.github/actions/setup-rust-ci", 1, 4),
        ("Run lanes", 4, 24),
        ("Post Run actions/checkout@v7", 24, 26),
    ]
    bundle = job("bundle", 0, 9, steps=[("Build Rocky server bundle", 0, 9)])
    text = report_of(run(), [job("lanes", 0, 27, steps=steps), bundle])
    assert cells(text, "checkout") == ["1m00s", "0"], text
    assert cells(text, "tools") == ["3m00s", "0"], text
    assert cells(text, "undivided") == ["20m00s", "0"], text
    assert cells(text, "cleanup") == ["2m00s", "0"], text
    assert cells(text, "unattributed") == ["1m00s", "0"], text
    assert cells(text, "compile+link") == ["9m00s", "1"], text
    assert cells(text, "tests") == ["unknown", "1"], text


def test_unfinished_run_is_partial() -> None:
    running = job("b", 5, None, status="in_progress", conclusion=None)
    text = report_of(run(status="in_progress", conclusion=None), [job("a", 5, 25), running])
    assert "(partial)" in text.splitlines()[0], text
    assert field(text, "Elapsed") == "unknown; 25m00s to the latest finish so far", text
    assert field(text, "Occupied runner-minutes").startswith("unknown; 20.0 so far (partial; 1 "), text


def test_missing_finish_leaves_totals_unknown() -> None:
    lost = job("lost", 5, None, conclusion="failure", steps=[("Run lanes", 6, None)])
    text = report_of(run(conclusion="failure"), [job("a", 5, 25), lost])
    assert "(complete)" in text.splitlines()[0], text
    assert field(text, "Elapsed") == "unknown", text
    assert field(text, "Occupied runner-minutes").startswith("unknown; 20.0 "), text
    assert cells(text, "undivided")[0] == "unknown", text


def test_missing_runner_metadata_never_hides_occupied_time() -> None:
    detect = job("detect changes", 0, 1)
    bare = job("b", 5, 25, created=2, runner_name=None)
    text = report_of(run(), [detect, bare])
    assert field(text, "Occupied runner-minutes") == "21.0", text
    # A rerun's copy of that job is still the same execution.
    text = report_of(run(run_attempt=2), [detect, bare, {**bare, "run_attempt": 2, "created_at": at(40)}])
    assert field(text, "Occupied runner-minutes") == "21.0", text

    unfinished = job("b", 5, None, created=2, runner_name=None, conclusion="failure")
    text = report_of(run(conclusion="failure"), [detect, unfinished])
    assert field(text, "Elapsed") == "unknown", text
    assert field(text, "Occupied runner-minutes") == "unknown; 1.0 in recorded jobs, 1 job(s) missing times", text


def test_omitted_or_null_fields_read_as_unknown() -> None:
    detect = job("detect changes", 0, 1)
    bare = job("b", 5, 25, created=2)
    del bare["runner_name"], bare["steps"]
    text = report_of(run(), [detect, bare])
    assert field(text, "Elapsed") == "25m00s", text
    assert field(text, "Occupied runner-minutes") == "21.0", text

    # Omitting or nulling any one field never fails, and a lost time never becomes a total.
    whole = job("b", 5, 25, created=2, steps=[("Run lanes", 5, 25)])
    for name in whole:
        omitted = {key: value for key, value in whole.items() if key != name}
        for record in (omitted, {**whole, name: None}):
            text = report_of(run(), [detect, record])
            known = field(text, "Occupied runner-minutes") == "21.0"
            assert known == (name not in ("status", "started_at", "completed_at")), f"without {name}:\n{text}"
    for name in whole["steps"][0]:
        omitted = {key: value for key, value in whole["steps"][0].items() if key != name}
        for step in (omitted, {**whole["steps"][0], name: None}):
            text = report_of(run(), [detect, {**whole, "steps": [step]}])
            assert field(text, "Occupied runner-minutes") == "21.0", text
            # An unnamed step stays visible; an untimed one is unknown.
            phase = "other" if name == "name" else "undivided"
            spent = "unknown" if name.endswith("_at") else "20m00s"
            assert cells(text, phase)[0] == spent, f"step without {name}:\n{text}"

    lost = {"name": "b", "status": "completed", "conclusion": "cancelled"}
    text = report_of(run(conclusion="cancelled"), [detect, lost])
    assert field(text, "Occupied runner-minutes").startswith("unknown; 1.0 "), text


def test_run_fields_may_be_absent_but_not_malformed() -> None:
    whole = run()
    for name in whole.keys() - {"id"}:
        omitted = {key: value for key, value in whole.items() if key != name}
        for record in (omitted, {**whole, name: None}):
            text = report_of(record, [job("a", 5, 25)])
            assert field(text, "Elapsed").startswith("unknown") == (name in ("status", "created_at")), text
    malformed: list[Callable[[], object]] = [
        lambda: RunRecord.from_api({**whole, "id": None}),
        lambda: RunRecord.from_api({**whole, "created_at": 5}),
        lambda: RunRecord.from_api({**whole, "id": True}),
        lambda: RunRecord.from_api({**whole, "run_attempt": True}),
        lambda: JobRecord.from_api({**job("a", 5, 25), "run_attempt": False}),
    ]
    for steps in (False, {}, 0, "", "Run lanes", [None]):
        malformed.append(lambda steps=steps: JobRecord.from_api({**job("a", 5, 25), "steps": steps}))
    for parse in malformed:
        try:
            parse()
        except ValueError:
            continue
        raise AssertionError("a malformed record was accepted")


def test_unnamed_jobs_with_equal_times_are_counted_separately() -> None:
    nulled = {**job("a", 5, 25), "name": None}
    omitted = {key: value for key, value in nulled.items() if key != "name"}
    for unnamed in (nulled, omitted):
        for attempt in (1, 2):
            text = report_of(run(run_attempt=attempt), [unnamed, {**unnamed, "run_attempt": attempt}])
            assert field(text, "Occupied runner-minutes") == "40.0", text
            assert cells(text, "unknown")[1] == "success", text


def test_job_cancelled_in_the_queue_occupies_nothing() -> None:
    queued = job("b", 5, 9, created=5, runner_name=None, conclusion="cancelled")
    text = report_of(run(conclusion="cancelled"), [job("a", 0, 1), queued])
    assert field(text, "Occupied runner-minutes") == "1.0", text
    started = job("b", 5, 9, created=2, runner_name=None, conclusion="cancelled")
    text = report_of(run(conclusion="cancelled"), [job("a", 0, 1), started])
    assert field(text, "Occupied runner-minutes") == "5.0", text


def test_early_run_claims_neither_scope_nor_final_cost() -> None:
    text = report_of(run(status="in_progress", conclusion=None), [job("detect changes", 0, 1)])
    assert text.splitlines()[0] == "## Run timing: PR (scope unknown) (partial)", text
    assert field(text, "Occupied runner-minutes").startswith("unknown; 1.0 so far (partial; 0 "), text
    assert "measured, so far" in text, text


def test_run_classes_stay_distinct() -> None:
    full = {"detect changes": "success", "ci (gate:checks)": "success"}
    scoped = {"detect changes": "success", "ci (checks)": "success"}
    assert classify("lints-test", "pull_request", full) == "full PR"
    assert classify("lints-test", "pull_request", scoped) == "scoped PR"
    assert classify("lints-test", "push", full) == "full main push"
    assert classify("lints-test", "push", scoped) == "scoped main push"
    assert classify("lints-test", "pull_request", {"detect changes": "failure"}) == "PR (scope unknown)"
    unplanned = {"ci (${{ matrix.job.name }})": "skipped"}
    assert classify("lints-test", "pull_request", {"detect changes": "success", **unplanned}) == "scoped PR"
    assert classify("lints-test", "pull_request", {"detect changes": "failure", **unplanned}) == "PR (scope unknown)"
    assert classify("lints-test", "pull_request", unplanned) == "PR (scope unknown)"
    cancelled = {"detect changes": "success", "ci (${{ matrix.job.name }})": "cancelled"}
    assert classify("lints-test", "pull_request", cancelled) == "PR (scope unknown)"
    assert classify("nightly", "schedule", {"nightly gate:checks": "success"}) == "nightly"
    assert classify("nightly", "workflow_dispatch", {}) == "nightly"


def test_parse_jobs_pages_enforces_completeness_and_rejects_truncation() -> None:
    page1 = {"total_count": 3, "jobs": [{**job("a", 0, 5), "id": 10}, {**job("b", 0, 5), "id": 11}]}
    page2 = {"total_count": 3, "jobs": [{**job("c", 0, 5), "id": 12}]}
    parsed, total = parse_jobs_pages([page1, page2])
    assert total == 3 and [item.name for item in parsed] == ["a", "b", "c"]

    for bad_pages in (
        [],
        [page1],  # truncated: 2 < 3
        [page1, {"total_count": 3, "jobs": [{**job("b", 0, 5), "id": 11}]}],  # duplicate id hides 3rd job
        [{"jobs": []}],  # missing total_count
        [{"total_count": "3", "jobs": []}],  # non-int total_count
    ):
        try:
            parse_jobs_pages(bad_pages)
        except ActionsLookupError:
            continue
        raise AssertionError(f"malformed or incomplete pages accepted: {bad_pages!r}")


def test_lanes_reject_mismatched_tested_sha() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "mise").write_text(FAKE_MISE)
        (root / "mise").chmod(0o755)
        for bad_sha, expected_code in (("a" * 40, 1), ("", 2)):
            done = subprocess.run(
                [sys.executable, str(SCRIPTS / "ci_report.py"), "lanes", "passes"],
                cwd=root,
                env={
                    "PATH": f"{root}{os.pathsep}{os.defpath}",
                    "RAN": str(root / "ran"),
                    "WYRD_TESTED_SHA": bad_sha,
                },
                stdout=subprocess.DEVNULL,
                stderr=subprocess.PIPE,
                text=True,
                check=False,
            )
            assert done.returncode == expected_code, (
                f"expected exit {expected_code} for WYRD_TESTED_SHA={bad_sha!r}, got {done.returncode}"
            )
            assert "checkout verification failed" in done.stderr, done.stderr
            assert not (root / "ran").exists()

        # Matching checkout HEAD in a temporary Git repo passes and executes the lane.
        git_dir = root / "repo"
        git_dir.mkdir()
        subprocess.run(["git", "init", "-q"], cwd=git_dir, check=True)
        subprocess.run(
            ["git", "-c", "user.name=Test", "-c", "user.email=test@example.com", "commit", "-q", "--allow-empty", "-m", "init"],
            cwd=git_dir,
            check=True,
        )
        head_sha = subprocess.check_output(
            ["git", "rev-parse", "--verify", "HEAD^{commit}"],
            cwd=git_dir,
            text=True,
        ).strip()
        done = subprocess.run(
            [sys.executable, str(SCRIPTS / "ci_report.py"), "lanes", "passes"],
            cwd=git_dir,
            env={
                "PATH": f"{root}{os.pathsep}{os.defpath}",
                "RAN": str(root / "ran"),
                "WYRD_TESTED_SHA": head_sha,
            },
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )
        assert done.returncode == 0, done.stderr
        assert (root / "ran").read_text().split() == ["passes"]


def test_raw_run_attempt_and_execution_origin_resolution() -> None:
    omitted_job = {k: v for k, v in job("a", 5, 10).items() if k != "run_attempt"}
    assert JobRecord.from_api(omitted_job).run_attempt is None
    assert JobRecord.from_api({**job("a", 5, 10), "run_attempt": None}).run_attempt is None
    assert JobRecord.from_api({**job("a", 5, 10), "run_attempt": 0}).run_attempt == 0

    omitted_run = {k: v for k, v in run().items() if k != "run_attempt"}
    assert RunRecord.from_api(omitted_run).run_attempt is None
    assert RunRecord.from_api({**run(), "run_attempt": None}).run_attempt is None
    assert RunRecord.from_api({**run(), "run_attempt": 0}).run_attempt == 0

    attempt1 = JobRecord.from_api(job("ci (checks)", 5, 15, attempt=1, created=4))
    carried = JobRecord.from_api(job("ci (checks)", 5, 15, attempt=2, created=40))
    fresh = JobRecord.from_api(job("ci (checks)", 42, 50, attempt=3, created=41))
    assert execution_identity(attempt1) == ("ci (checks)", at(5), at(15))
    assert execution_identity(JobRecord.from_api(job("ci (checks)", 5, None, attempt=1))) is None

    resolved = resolve_execution_origins([carried, attempt1, fresh])
    assert [(e.job.run_attempt, e.origin.run_attempt, e.is_carried) for e in resolved] == [
        (1, 1, False),
        (2, 1, True),
        (3, 3, False),
    ]


if __name__ == "__main__":
    tests: dict[str, Callable[[], None]] = {name: test for name, test in globals().items() if name.startswith("test_")}
    for name, test in tests.items():
        test()
        print(f"OK  {name}")
    print(f"\nResults: {len(tests)} passed")
