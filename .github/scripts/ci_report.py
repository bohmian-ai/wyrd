#!/usr/bin/env python3
"""Run CI lanes and report where a workflow run's time and runner minutes went.

Usage: ci_report.py lanes <mise-task>...   run lanes in order, stop at a failure
       ci_report.py run <run-id>...        report runs from their Actions records

`lanes` keeps one block in $GITHUB_STEP_SUMMARY current as lanes start and
finish, so a failed or killed worker still shows what ran, for how long, and
which lanes were never reached. It exits with the failing lane's status.
Each lane's test cases go to .dev/ci-cases and the summary (see ci_cases.py).

`run` reads the run and all of its job attempts through `gh api` and prints
Markdown. A run that still has unfinished jobs is reported as partial; run it
again after completion for final elapsed time and cleanup. Anything the records
do not hold is printed as `unknown`. Each run is reported on its own under its
class (scoped PR, full PR, nightly, ...); classes are never summed.
"""

from __future__ import annotations

import json
import os
import re
import subprocess
import sys
import time
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path

from ci_cases import LaneRecorder, LaneReport

# First match wins. Cargo builds, service startup, and tests that share one step
# have no timestamps of their own, so such a step is `undivided`. An unlisted
# step lands in `other`, where a renamed step stays visible.
STEP_PHASES: list[tuple[str, str]] = [
    ("cleanup", r"Post |Complete |Stop containers"),
    ("checkout", r"Run actions/checkout@"),
    ("services", r"Initialize containers"),
    ("reporting", r"Print |Upload |Verify required jobs|Report "),
    (
        "tools",
        r"Set up |Install |Add wasm target|Run (\./\.github/actions/setup-"
        r"|astral-sh/setup-uv@|Swatinem/rust-cache@|runs-on/action@)",
    ),
    ("compile+link", r"Build Rocky server bundle"),
    ("tests", r"Typecheck and test the SPA|Token drift lock|Python format and lint"),
    (
        "undivided",
        r"Run lanes|Run isolated Postgres|Run Rust client|Run TypeScript SDK"
        r"|Python tests|TensorFlow Python tests|Python examples|Check docs|Build official",
    ),
]
PHASES: list[str] = [
    "checkout", "tools", "services", "compile+link", "tests", "undivided",
    "cleanup", "reporting", "other", "unattributed",
]  # fmt: skip
CARRIED_CLOCK_SKEW_SECONDS = 5.0


def text_field(raw: Mapping[str, object], key: str) -> str | None:
    """Read an optional string from an API object; absent, null, or empty is None."""
    value = raw.get(key)
    if value is None or value == "":
        return None
    if not isinstance(value, str):
        raise ValueError(f"Actions record field {key} is not a string: {value!r}")
    return value


def int_field(raw: Mapping[str, object], key: str) -> int | None:
    """Read an optional integer from an API object; absent or null is None."""
    value = raw.get(key)
    if value is None:
        return None
    # bool is a subclass of int, but `true` is never a valid id or attempt.
    if isinstance(value, bool) or not isinstance(value, int):
        raise ValueError(f"Actions record field {key} is not an integer: {value!r}")
    return value


def seconds(start: str | None, end: str | None) -> float | None:
    """Return the span between two API timestamps, or None if it is not known."""
    if not start or not end:
        return None
    span = (datetime.fromisoformat(end) - datetime.fromisoformat(start)).total_seconds()
    return span if span >= 0 else None


@dataclass(frozen=True)
class StepRecord:
    """One step of a job; a None field was absent from the API record."""

    name: str
    status: str | None
    conclusion: str | None
    started_at: str | None
    completed_at: str | None

    @classmethod
    def from_api(cls, raw: Mapping[str, object]) -> StepRecord:
        """Validate one entry of an API job's `steps`."""
        return cls(
            name=text_field(raw, "name") or "",
            status=text_field(raw, "status"),
            conclusion=text_field(raw, "conclusion"),
            started_at=text_field(raw, "started_at"),
            completed_at=text_field(raw, "completed_at"),
        )

    def phase(self) -> str:
        """Return the phase this step's time belongs to."""
        return next((phase for phase, names in STEP_PHASES if re.match(names, self.name)), "other")


class ActionsLookupError(RuntimeError):
    """Raised when the Actions API listing is unavailable, malformed, or incomplete."""


@dataclass(frozen=True)
class JobRecord:
    """One job attempt; a None field was absent from the API record."""

    name: str
    html_url: str
    run_attempt: int | None
    status: str | None
    conclusion: str | None
    runner_name: str | None
    created_at: str | None
    started_at: str | None
    completed_at: str | None
    steps: tuple[StepRecord, ...]
    id: int | None = None
    run_id: int | None = None
    head_sha: str | None = None

    @classmethod
    def from_api(cls, raw: Mapping[str, object]) -> JobRecord:
        """Validate one job object from the Actions API."""
        steps = raw.get("steps")
        if steps is None:
            steps = []
        if not isinstance(steps, list) or not all(isinstance(step, Mapping) for step in steps):
            raise ValueError(f"Actions record field steps is not a list of objects: {steps!r}")
        return cls(
            name=text_field(raw, "name") or "",
            html_url=text_field(raw, "html_url") or "",
            run_attempt=int_field(raw, "run_attempt"),
            status=text_field(raw, "status"),
            conclusion=text_field(raw, "conclusion"),
            runner_name=text_field(raw, "runner_name"),
            created_at=text_field(raw, "created_at"),
            started_at=text_field(raw, "started_at"),
            completed_at=text_field(raw, "completed_at"),
            steps=tuple(StepRecord.from_api(step) for step in steps),
            id=int_field(raw, "id"),
            run_id=int_field(raw, "run_id"),
            head_sha=text_field(raw, "head_sha"),
        )

    def never_ran(self) -> bool:
        """Whether the record shows that the job ended without ever holding a runner."""
        if self.runner_name or self.steps:
            return False
        if self.conclusion == "skipped":
            return True
        # A job cancelled while queued gets its creation time as its start.
        queued_only = self.started_at is not None and self.started_at == self.created_at
        return self.conclusion == "cancelled" and queued_only

    def occupied(self) -> float | None:
        """Return the seconds the job held a runner; None if unfinished or unrecorded."""
        if self.status != "completed":
            return None
        if self.never_ran():
            return 0
        return seconds(self.started_at, self.completed_at)

    def phases(self) -> dict[str, float | None]:
        """Split the job's time into queue and step phases; a None phase is unknown."""
        if self.never_ran():
            return {}
        phases: dict[str, float | None] = {"queue": seconds(self.created_at, self.started_at)}
        if not self.steps:
            return phases | dict.fromkeys(PHASES)
        held, known = self.occupied(), 0.0
        for step in self.steps:
            if step.conclusion == "skipped":
                continue
            phase = step.phase()
            spent = seconds(step.started_at, step.completed_at)
            known += spent or 0
            so_far = phases.get(phase, 0)
            phases[phase] = None if spent is None or so_far is None else so_far + spent
            if phase == "undivided":
                phases.update({"services": None, "compile+link": None, "tests": None})
        phases["unattributed"] = None if held is None else held - known
        return phases


@dataclass(frozen=True)
class RunRecord:
    """One workflow run; a None field was absent from the API record."""

    id: int
    name: str
    event: str
    html_url: str
    head_sha: str
    run_attempt: int | None
    status: str | None
    conclusion: str | None
    created_at: str | None
    updated_at: str | None

    @classmethod
    def from_api(cls, raw: Mapping[str, object]) -> RunRecord:
        """Validate one run object from the Actions API; only its id is required."""
        run_id = int_field(raw, "id")
        if run_id is None:
            raise ValueError("Actions run record has no id")
        return cls(
            id=run_id,
            name=text_field(raw, "name") or "unknown",
            event=text_field(raw, "event") or "unknown",
            html_url=text_field(raw, "html_url") or "",
            head_sha=text_field(raw, "head_sha") or "unknown",
            run_attempt=int_field(raw, "run_attempt"),
            status=text_field(raw, "status"),
            conclusion=text_field(raw, "conclusion"),
            created_at=text_field(raw, "created_at"),
            updated_at=text_field(raw, "updated_at"),
        )


@dataclass(frozen=True)
class LaneOutcome:
    """What is known about one lane: not reached, started, or finished."""

    name: str
    status: str = "unreached"
    duration: str = "-"

    @classmethod
    def started(cls, name: str) -> LaneOutcome:
        """Describe a lane that is running, or whose worker died under it."""
        return cls(name, "started, no result recorded", "unknown")

    @classmethod
    def finished(cls, name: str, code: int, spent: float) -> LaneOutcome:
        """Describe a lane that exited with `code` after `spent` seconds."""
        return cls(name, f"failed (exit {code})" if code else "passed", duration(spent))


def classify(workflow: str, event: str, jobs: Mapping[str, str | None]) -> str:
    """Name the class of a run from its workflow, event, and {job: conclusion}."""
    if workflow != "lints-test":
        return workflow
    kind = {"pull_request": "PR", "push": "main push"}.get(event, event)
    # select-ci.py keeps the `gate:` prefix only for complete-gate shards.
    if any(name.startswith("ci (gate:") for name in jobs):
        return f"full {kind}"
    # Without a shard the plan is known only from a scoped lane's job, or from a
    # `ci` matrix skipped because successful detection planned no lanes. A matrix
    # that was never expanded keeps its literal `${{ }}` name.
    if jobs.get("detect changes") == "success" and any(
        name.startswith("ci (") and ("${{" not in name or conclusion == "skipped")
        for name, conclusion in jobs.items()
    ):
        return f"scoped {kind}"
    return f"{kind} (scope unknown)"


def duration(span: float | None) -> str:
    """Format seconds, or `unknown` when there is no measurement."""
    if span is None:
        return "unknown"
    sign = "-" if span < 0 else ""
    minutes, rest = divmod(abs(round(span)), 60)
    return f"{sign}{minutes}m{rest:02}s"


def lane_block(lanes: Sequence[LaneOutcome]) -> str:
    """Render the identity of this job attempt and the state of its lanes."""

    def value(name: str) -> str:
        return os.environ.get(name) or "unknown"

    job, job_id, head = value("CI_JOB_NAME"), value("CI_JOB_ID"), value("CI_HEAD_SHA")
    run, attempt = value("GITHUB_RUN_ID"), value("GITHUB_RUN_ATTEMPT")
    url = f"{value('GITHUB_SERVER_URL')}/{value('GITHUB_REPOSITORY')}/actions/runs/{run}"
    event = value("GITHUB_EVENT_NAME")
    # A lane job starts only after detection succeeded.
    kind = classify(value("GITHUB_WORKFLOW"), event, {"detect changes": "success", job: "success"})
    cache = {"true": "exact hit", "false": "no exact hit (partial restore or miss)"}
    lines = [
        f"### Lanes: {job}",
        "",
        f"- Class: {kind}; event `{event}`; ref `{value('GITHUB_REF')}`",
        f"- Run [{run}]({url}), attempt [{attempt}]({url}/attempts/{attempt}), "
        + (f"job [{job_id}]({url}/job/{job_id})" if job_id != "unknown" else "job id unknown"),
        f"- Tested SHA `{value('GITHUB_SHA')}`" + (f"; PR head `{head}`" if head != "unknown" else ""),
        f"- Rust cache: {cache.get(value('CI_RUST_CACHE_HIT'), 'unknown')}",
        "",
        "| lane | status | duration |",
        "| --- | --- | --- |",
    ]
    lines += [f"| `{lane.name}` | {lane.status} | {lane.duration} |" for lane in lanes]
    return "\n".join(lines) + "\n\n"


def run_lanes(names: Sequence[str]) -> int:
    """Run each lane with mise until one fails; return the exit status."""
    if "WYRD_TESTED_SHA" in os.environ:
        expected_sha = os.environ["WYRD_TESTED_SHA"].strip()
        checker = Path(__file__).resolve().parent / "verify-checkout.sh"
        check = subprocess.run(
            ["bash", str(checker), expected_sha],
            env={**os.environ, "WYRD_TESTED_SHA": expected_sha},
            check=False,
        )
        if check.returncode != 0:
            return check.returncode
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    lanes = [LaneOutcome(name) for name in names]
    recorders = [LaneRecorder(Path(".dev/ci-cases"), name) for name in names]
    published = ""

    def publish() -> None:
        # Lanes append to the same file, so replace only this block.
        nonlocal published
        if not summary:
            return
        block = lane_block(lanes)
        path = Path(summary)
        try:
            text = path.read_text(encoding="utf-8") if path.exists() else ""
            if published and published in text:
                text = text.replace(published, block, 1)
            else:
                text += block
            path.write_text(text, encoding="utf-8")
            published = block
        except (OSError, UnicodeError) as error:
            # The summary only describes the lanes; it never decides their result.
            print(f"lane summary not written: {error}", file=sys.stderr, flush=True)

    for index, name in enumerate(names):
        lanes[index] = LaneOutcome.started(name)
        publish()
        print(f"::group::mise run {name}", flush=True)
        started = time.monotonic()
        code = recorders[index].run(["mise", "run", name])
        print("::endgroup::", flush=True)
        lanes[index] = LaneOutcome.finished(name, code, time.monotonic() - started)
        publish()
        try:
            cases = LaneReport.read(recorders[index].path)
            if summary and cases.cases:
                with Path(summary).open("a", encoding="utf-8") as output:
                    output.write(cases.summary())
        except (OSError, ValueError) as error:
            print(f"cases of {name} are unknown: {error}", flush=True)
        if code:
            return code
    return 0


@dataclass(frozen=True)
class ResolvedExecution:
    """One job attempt linked to the earliest recorded attempt of its execution."""

    job: JobRecord
    origin: JobRecord

    @property
    def is_carried(self) -> bool:
        """Whether this record is a carried copy of an earlier attempt's execution."""
        return self.origin is not self.job


def execution_identity(job: JobRecord) -> tuple[str, str, str] | None:
    """Return the cross-attempt execution key `(name, started_at, completed_at)`.

    GitHub lists an untouched carried job again in a later attempt with a new
    id and `run_attempt` but identical `name`, `started_at`, and `completed_at`.
    Returns None when any component is absent so unmatched records stay distinct.
    """
    if job.name and job.started_at and job.completed_at:
        return (job.name, job.started_at, job.completed_at)
    return None


def resolve_execution_origins(jobs: Sequence[JobRecord]) -> list[ResolvedExecution]:
    """Map every job attempt to the earliest recorded attempt of its execution.

    Two records with the same non-empty `(name, started_at, completed_at)` belong
    to one execution; the earliest attempt is the origin and later duplicates are
    marked `is_carried=True`. Records missing any identity component cannot be
    matched and remain their own origin.
    """
    origins: dict[tuple[str, str, str], JobRecord] = {}
    resolved: list[ResolvedExecution] = []
    for job in sorted(jobs, key=lambda item: item.run_attempt or 1):
        key = execution_identity(job)
        if key is None:
            resolved.append(ResolvedExecution(job=job, origin=job))
            continue
        origin = origins.get(key)
        if origin is None:
            origins[key] = job
            resolved.append(ResolvedExecution(job=job, origin=job))
        else:
            resolved.append(ResolvedExecution(job=job, origin=origin))
    return resolved


def is_orphaned_carried_copy(
    entry: ResolvedExecution,
    *,
    skew_seconds: float = CARRIED_CLOCK_SKEW_SECONDS,
) -> bool:
    """Return True if an unmatched attempt>1 record appears to be a carried copy.

    When a rerun lists an untouched job whose original attempt record was omitted,
    GitHub retains the original `started_at` while assigning the rerun's later
    `created_at`.
    """
    job = entry.job
    if entry.is_carried or (job.run_attempt or 0) <= 1:
        return False
    if not job.started_at or not job.created_at:
        return False
    try:
        started_dt = datetime.fromisoformat(job.started_at)
        created_dt = datetime.fromisoformat(job.created_at)
    except ValueError:
        return False
    return (created_dt - started_dt).total_seconds() > skew_seconds


def executions(jobs: Sequence[JobRecord]) -> list[JobRecord]:
    """Drop the copies of untouched jobs that a partial rerun lists again.

    GitHub gives a copy a new id and attempt but keeps the original start and
    finish, so counting it would bill the same minutes twice. A job without a
    name, start, or finish cannot be matched to another, so it is always kept.
    """
    return [entry.job for entry in resolve_execution_origins(jobs) if not entry.is_carried]


def report(run: RunRecord, all_jobs: Sequence[JobRecord]) -> str:
    """Render one run's elapsed time, runner minutes, phases, and jobs."""
    jobs = executions(all_jobs)
    partial = run.status != "completed" or any(job.status != "completed" for job in jobs)
    kind = classify(run.name, run.event, {job.name: job.conclusion for job in jobs})
    run_attempt = run.run_attempt or 1

    # ci complete needs every lints-test job and nightly requires all of its
    # own, so the last required finish is the last finish of any job that ran.
    ran = [job for job in jobs if not job.never_ran()]
    spans = [seconds(run.created_at, job.completed_at) for job in ran]
    latest = max((span for span in spans if span is not None), default=None)
    if partial:
        elapsed = f"unknown; {duration(latest)} to the latest finish so far"
    else:
        elapsed = duration(None if None in spans else latest)
    if run_attempt > 1:
        elapsed += " (includes the wait between attempts)"

    held = [job.occupied() for job in jobs]
    minutes = f"{sum(span or 0 for span in held) / 60:.1f}"
    missing = held.count(None)
    if partial:
        minutes = f"unknown; {minutes} so far (partial; {missing} job(s) unfinished or missing times)"
    elif missing or not jobs:
        minutes = f"unknown; {minutes} in recorded jobs, {missing} job(s) missing times"
    created = [job.created_at for job in jobs if job.created_at]
    first_job = min(created) if created and len(created) == len(jobs) else None
    merge_note = " (jobs test its merge commit; see each lane summary)" if run.event == "pull_request" else ""

    lines = [
        f"## Run timing: {kind} ({'partial' if partial else 'complete'})",
        "",
        f"- Run [{run.id}]({run.html_url}) `{run.name}`, event `{run.event}`, "
        f"attempts: {run_attempt}, result: {run.conclusion or 'pending'}",
        f"- Head SHA `{run.head_sha}`{merge_note}",
        f"- Elapsed, creation to last required finish: {elapsed}",
        f"- Occupied runner-minutes, all attempts, queue excluded: {minutes}",
        f"- Wait before the first job was created: {duration(seconds(run.created_at, first_job))}",
        "- Cache outcomes: unknown here (not in job records); each lane summary records its Rust cache",
        "- `undivided` is service startup, compilation, and tests inside one step; "
        "their separate times are unknown. `tools` includes cache restore and `cleanup` includes cache save",
    ]
    if partial:
        lines.append(f"- Final figures after completion: `python3 .github/scripts/ci_report.py run {run.id}`")

    splits = [job.phases() for job in jobs]
    lines += [
        "",
        f"| phase | measured, {'so far' if partial else 'all jobs'} | jobs with unknown time |",
        "| --- | --- | --- |",
    ]
    for phase in ["queue", *PHASES]:
        values = [split[phase] for split in splits if phase in split]
        known = [value for value in values if value is not None]
        total = duration(sum(known) if known or not values else None)
        lines.append(f"| {phase} | {total} | {values.count(None)} |")

    columns = ["job", "attempt", "result", "occupied", "queue", *PHASES]
    lines += ["", "| " + " | ".join(columns) + " |", "| --- " * len(columns) + "|"]
    for job, span, split in zip(jobs, held, splits):
        cells = [
            f"[{job.name or 'unknown'}]({job.html_url})",
            str(job.run_attempt or 1),
            job.conclusion or job.status or "unknown",
        ]
        cells.append("-" if job.never_ran() else duration(span))
        cells += [duration(split[phase]) if phase in split else "-" for phase in ["queue", *PHASES]]
        lines.append("| " + " | ".join(cells) + " |")
    return "\n".join(lines) + "\n"


def parse_jobs_pages(pages: object) -> tuple[list[JobRecord], int]:
    """Validate paginated Actions job pages and verify count completeness.

    `pages` is a list of page objects as returned by `gh api --paginate --slurp`,
    each carrying `total_count` and `jobs`. Raises ActionsLookupError if any page
    is malformed, `total_count` is missing or invalid, or fewer jobs were
    received than `total_count` requires.
    """
    if not isinstance(pages, list) or not pages:
        raise ActionsLookupError("Actions job listing returned no pages")
    jobs: list[JobRecord] = []
    expected_counts: list[int] = []
    for index, page in enumerate(pages, start=1):
        if not isinstance(page, Mapping):
            raise ActionsLookupError(f"Actions job listing page {index} is not an object")
        try:
            total = int_field(page, "total_count")
        except ValueError as error:
            raise ActionsLookupError(
                f"Actions job listing page {index} has a malformed total_count: {error}"
            ) from error
        if total is None or total < 0:
            raise ActionsLookupError(f"Actions job listing page {index} is missing a valid total_count")
        raw_jobs = page.get("jobs")
        if not isinstance(raw_jobs, list) or not all(isinstance(item, Mapping) for item in raw_jobs):
            raise ActionsLookupError(f"Actions job listing page {index} has a malformed jobs list")
        expected_counts.append(total)
        for item in raw_jobs:
            try:
                jobs.append(JobRecord.from_api(item))
            except ValueError as error:
                raise ActionsLookupError(
                    f"Actions job listing page {index} has a malformed job: {error}"
                ) from error
    expected_total = max(expected_counts)
    if len(jobs) < expected_total:
        raise ActionsLookupError(
            f"Actions job listing is incomplete: received {len(jobs)} job(s), "
            f"expected at least {expected_total} across {len(pages)} page(s)"
        )
    ids = [job.id for job in jobs if job.id is not None]
    if len(ids) == len(jobs) and len(set(ids)) < expected_total:
        raise ActionsLookupError(
            f"Actions job listing is incomplete: received {len(set(ids))} distinct job id(s), "
            f"expected at least {expected_total} across {len(pages)} page(s)"
        )
    return jobs, expected_total


def fetch_run_and_jobs(run_id: str) -> tuple[RunRecord, list[JobRecord]]:
    """Read a run and every attempt of its jobs from the Actions API."""
    try:
        numeric_run_id = int(run_id)
    except (TypeError, ValueError) as error:
        raise ActionsLookupError(f"invalid run id {run_id!r}") from error

    def api(*args: str) -> str:
        try:
            proc = subprocess.run(
                ["gh", "api", *args],
                check=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
        except OSError as error:
            raise ActionsLookupError(f"failed to invoke gh api: {error}") from error
        except subprocess.CalledProcessError as error:
            detail = (error.stderr or error.stdout or "").strip()
            raise ActionsLookupError(
                f"gh api {' '.join(args)} failed (exit {error.returncode}): {detail}"
            ) from error
        return proc.stdout

    path = f"repos/{{owner}}/{{repo}}/actions/runs/{numeric_run_id}"
    try:
        raw_run = json.loads(api(path))
        if not isinstance(raw_run, Mapping):
            raise ActionsLookupError("Actions run record is not a JSON object")
        run_record = RunRecord.from_api(raw_run)
    except (json.JSONDecodeError, ValueError) as error:
        raise ActionsLookupError(f"malformed Actions run record: {error}") from error

    try:
        raw_pages = json.loads(api("--paginate", "--slurp", f"{path}/jobs?filter=all&per_page=100"))
    except json.JSONDecodeError as error:
        raise ActionsLookupError(f"malformed Actions jobs listing JSON: {error}") from error

    jobs, _ = parse_jobs_pages(raw_pages)
    return run_record, jobs


def fetch(run_id: str) -> tuple[RunRecord, list[JobRecord]]:
    """Read a run and every attempt of its jobs from the Actions API."""
    return fetch_run_and_jobs(run_id)


def main() -> None:
    """Dispatch to the lane runner or the run report."""
    if len(sys.argv) < 3 or sys.argv[1] not in ("lanes", "run"):
        sys.exit(__doc__)
    if sys.argv[1] == "lanes":
        sys.exit(run_lanes(sys.argv[2:]))
    print("\n".join(report(*fetch(run_id)) for run_id in sys.argv[2:]))


if __name__ == "__main__":
    main()
