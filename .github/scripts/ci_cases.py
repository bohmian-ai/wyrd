#!/usr/bin/env python3
"""Record the test cases a CI lane ran and compare them with expected identities.

Usage: ci_cases.py compare <expected.json> <reports-dir> [<environment>...]

`ci_report.py lanes` writes one JSON Lines file per lane through LaneRecorder:
the lane's job identity, its start, each case, and its exit code. A lane that
was never reached has only the identity; one that was killed has no exit code.
Cases are appended as they happen, so every invocation on a worker is kept.

Each runner reports what it collected before it runs a test, so an interrupted
run still shows the cases it never reached. case_reporters/ holds the plugin for
pytest and the reporter for Vitest. Nextest writes its own run record, which also
covers runs whose output the lane hides; outcomes come from its output too,
because a killed nextest leaves none in the record.

`compare` reads the reports of one run (`gh run download <run-id> -p 'cases-*'`)
and exits 1 unless every required lane and every expected case passed in its
environment. Naming environments limits the comparison to them, as for nightly.
It is a review aid, not a gate: no workflow calls it.
"""

from __future__ import annotations

import json
import os
import re
import shutil
import struct
import subprocess
import sys
import time
from collections import Counter
from collections.abc import Iterable, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from threading import Lock, Thread
from typing import IO

ANSI = re.compile(r"\x1b\[[0-9;]*m")
# `PASS [ 1.2s] (3/9) wyrd-testing::server module::case`; a library has no `::target`.
NEXTEST = re.compile(r"\b([A-Z][A-Z-]+) +\[ *[\d.]+s\] +\( *\d+/\d+\) +(\S+) (\S+)$")
# Makes nextest keep a record of each run; the file it is read from is per lane.
NEXTEST_CONFIG = "[experimental]\nrecord = true\n[record]\nenabled = true\n"
# Stands for a test file until its cases are known, and for one that failed to load.
FILE_CASE = "<collection>"
# When a case has several records the last of these wins, so a failure is never
# hidden and a case skipped by one invocation but run by another counts as run.
OUTCOMES = ("collected", "skipped", "passed", "failed")
SHOWN = {"collected": "unreached"}


def text(raw: Mapping[str, object], key: str) -> str:
    """Read a required string field."""
    value = raw.get(key)
    if not isinstance(value, str) or not value:
        raise ValueError(f"field {key} is not a non-empty string: {value!r}")
    return value


def integer(raw: Mapping[str, object], key: str) -> int:
    """Read a required integer field; a boolean is not one."""
    value = raw.get(key)
    if isinstance(value, bool) or not isinstance(value, int):
        raise ValueError(f"field {key} is not an integer: {value!r}")
    return value


def mapping(value: object, what: str) -> dict[str, object]:
    """Require a JSON object."""
    if not isinstance(value, dict):
        raise ValueError(f"{what} is not an object: {value!r}")
    return {str(key): item for key, item in value.items()}


def strings(value: object, what: str) -> list[str]:
    """Require a JSON list of strings."""
    if not isinstance(value, list) or not all(isinstance(item, str) for item in value):
        raise ValueError(f"{what} is not a list of strings: {value!r}")
    return [str(item) for item in value]


def zstd(data: bytes) -> bytes:
    """Decompress as much of `data` as a killed writer left intact."""
    # ponytail: the zstd command ships with the runner images; use compression.zstd from Python 3.14.
    return subprocess.run(["zstd", "-dcq"], input=data, capture_output=True, check=False).stdout


def nextest_selected(run: Path) -> list[tuple[str, str]]:
    """Return the (binary id, case) pairs a nextest run selected, from its run record.

    The list is the first file of the archive. It is read directly because the
    archive has no directory until the run ends, so zipfile rejects a killed one.
    """
    archive = (run / "store.zip").read_bytes()
    signature, *_, size, _, name_length, extra_length = struct.unpack_from("<4s5H3L2H", archive)
    extra = 30 + name_length
    if signature != b"PK\3\4" or archive[30:extra] != b"meta/test-list.json":
        raise ValueError(f"{run} does not start with its test list")
    if size == 0xFFFFFFFF:
        (size,) = struct.unpack_from("<Q", archive, extra + 12)
    data = extra + extra_length
    listed = mapping(json.loads(zstd(archive[data : data + size])), "test list")
    return [
        (binary, name)
        for binary, suite in mapping(listed.get("rust-suites"), "rust-suites").items()
        for name, case in mapping(mapping(suite, binary).get("testcases"), binary).items()
        if mapping(mapping(case, name).get("filter-match"), name).get("status") == "matches"
    ]


def nextest_finished(run: Path) -> list[tuple[str, str, str]]:
    """Return (binary id, case, outcome) for the results in a nextest run record."""
    finished: list[tuple[str, str, str]] = []
    for line in zstd((run / "run.log.zst").read_bytes()).split(b"\n")[:-1]:
        event = mapping(mapping(json.loads(line), "event").get("kind"), "event kind")
        if event.get("kind") != "test-finished":
            continue
        test = mapping(event.get("test-instance"), "test-instance")
        attempts = mapping(event.get("run-statuses"), "run-statuses").get("statuses")
        if not isinstance(attempts, list) or not attempts:
            raise ValueError(f"{run} has a finished case without a status")
        status = mapping(mapping(attempts[-1], "status").get("result"), "result")
        # A leaky or timed-out case says separately whether it passed.
        passed = status.get("result", status.get("status")) == "pass"
        finished.append((text(test, "binary-id"), text(test, "name"), "passed" if passed else "failed"))
    return finished


@dataclass(frozen=True, order=True)
class CaseId:
    """One case in one environment."""

    environment: str
    surface: str
    package: str
    target: str
    name: str

    def suite(self) -> str:
        """Name the target that owns this case."""
        return f"{self.surface} {self.package} {self.target}"


@dataclass(frozen=True)
class LaneReport:
    """The cases one attempt of a lane recorded, and how the lane ended."""

    lane: str
    environment: str
    job: str
    job_id: str
    run_id: str
    attempt: int
    sha: str
    started: bool
    exit_code: int | None
    cases: Mapping[CaseId, str]

    @classmethod
    def read(cls, path: Path) -> LaneReport:
        """Validate one lane file: its identity, one start, its cases, and at most one exit.

        Only a last line without its newline is dropped: a killed worker can cut
        it anywhere, even inside a character.
        """
        lines = path.read_bytes().split(b"\n")[:-1]
        records = [mapping(json.loads(line.decode("utf-8")), f"{path} record") for line in lines]
        if not records or records[0].get("type") != "lane":
            raise ValueError(f"{path} does not start with a lane record")
        head, started, exit_code = records[0], False, None
        cases: dict[CaseId, str] = {}
        for record in records[1:]:
            kind = text(record, "type")
            if exit_code is not None:
                raise ValueError(f"{path} has a {kind} record after its exit")
            if started == (kind == "start"):
                raise ValueError(f"{path} has a {kind} record {'after' if started else 'before'} its start")
            if kind == "start":
                started = True
            elif kind == "exit":
                exit_code = integer(record, "code")
            elif kind == "case":
                environment = text(head, "environment")
                if "python" in record:
                    environment += f"-py{text(record, 'python')}"
                case = CaseId(environment, *(text(record, key) for key in ("surface", "package", "target", "name")))
                outcome = text(record, "outcome")
                if outcome not in OUTCOMES:
                    raise ValueError(f"{path} has unknown outcome {outcome!r}")
                cases[case] = max(cases.get(case, outcome), outcome, key=OUTCOMES.index)
            else:
                raise ValueError(f"{path} has unknown record type {kind!r}")
        return cls(
            lane=text(head, "lane"),
            environment=text(head, "environment"),
            job=text(head, "job"),
            job_id=text(head, "job_id"),
            run_id=text(head, "run_id"),
            attempt=integer(head, "attempt"),
            sha=text(head, "sha"),
            started=started,
            exit_code=exit_code,
            # A file that loaded is known by its cases.
            cases={case: outcome for case, outcome in cases.items() if (case.name, outcome) != (FILE_CASE, "passed")},
        )

    def label(self) -> str:
        """Name the lane and the job attempt that ran it."""
        return f"{self.job}, `{self.lane}` (job {self.job_id}, attempt {self.attempt})"

    def status(self) -> str:
        """Describe how the lane ended."""
        if self.exit_code is None:
            return "started, no result recorded" if self.started else "unreached"
        return f"failed (exit {self.exit_code})" if self.exit_code else "passed"

    def summary(self) -> str:
        """Render the lane's case counts and name each case that did not pass."""
        counts = Counter(self.cases.values())
        totals = ", ".join(f"{counts[key]} {SHOWN.get(key, key)}" for key in reversed(OUTCOMES))
        lines = [f"Cases in `{self.lane}`: {len(self.cases)} recorded; {totals}", ""]
        rest = [
            f"- {SHOWN.get(outcome, outcome)}: `{case.suite()} {case.name}` ({case.environment})"
            for case, outcome in sorted(self.cases.items())
            if outcome != "passed"
        ]
        if rest:
            lines += ["<details><summary>Cases that did not pass</summary>", "", *rest, "", "</details>", ""]
        return "\n".join(lines) + "\n"


@dataclass(frozen=True)
class Baseline:
    """Expected identities, the lanes that own them, and what is still unresolved."""

    base_sha: str
    cases: frozenset[CaseId]
    lanes: Mapping[str, tuple[str, ...]]
    unverified: tuple[str, ...]

    @classmethod
    def read(cls, path: Path) -> Baseline:
        """Validate {environment: {"surface package target": [case]}}, {environment: [lane]} and the base."""
        raw = mapping(json.loads(path.read_text(encoding="utf-8")), "baseline")
        cases: set[CaseId] = set()
        for environment, suites in mapping(raw.get("environments"), "environments").items():
            for suite, names in mapping(suites, environment).items():
                surface, package, target = suite.split(" ", 2)
                cases.update(CaseId(environment, surface, package, target, name) for name in strings(names, suite))
        if not cases:
            raise ValueError(f"{path} expects no cases")
        lanes = {key: tuple(strings(names, key)) for key, names in mapping(raw.get("lanes"), "lanes").items()}
        if not all(lanes.get(case.environment) for case in cases):
            raise ValueError(f"{path} has an environment without required lanes")
        unverified = tuple(strings(raw.get("unverified"), "unverified"))
        return cls(text(raw, "base_sha"), frozenset(cases), lanes, unverified)


class LaneRecorder:
    """Runs one lane, passing its output through while recording its cases."""

    def __init__(self, directory: Path, lane: str) -> None:
        """Write the lane's identity, so a lane that never starts is still visible."""

        def value(name: str) -> str:
            return os.environ.get(name) or "unknown"

        attempt = int(os.environ.get("GITHUB_RUN_ATTEMPT") or 1)
        name = re.sub(r"[^\w.-]", "_", f"{value('CI_JOB_ID')}-{attempt}-{lane}")
        self.path = directory.resolve() / f"{name}.jsonl"
        self.nextest = self.path.parent.with_name("ci-nextest") / name
        self.listed: set[Path] = set()
        self.lock = Lock()
        self.closed = False
        try:
            self.path.parent.mkdir(parents=True, exist_ok=True)
            self.path.unlink(missing_ok=True)
            shutil.rmtree(self.nextest, ignore_errors=True)
            self.nextest.mkdir(parents=True)
            (self.nextest / "user.toml").write_text(NEXTEST_CONFIG, encoding="utf-8")
        except OSError as error:
            print(f"cases of {lane} cannot be recorded: {error}", flush=True)
        self.write(
            type="lane",
            lane=lane,
            environment=os.environ.get("CI_ENVIRONMENT") or f"{value('RUNNER_OS')}-{value('RUNNER_ARCH')}",
            job=value("CI_JOB_NAME"),
            job_id=value("CI_JOB_ID"),
            run_id=value("GITHUB_RUN_ID"),
            attempt=attempt,
            sha=value("GITHUB_SHA"),
        )

    def write(self, **record: str | int) -> None:
        """Append one record in one write, as the test runners append to the same file.

        Nothing follows the exit record, although a service the lane left running
        can still print. A recording error must never stop or fail the lane, so it
        is only printed; the lost case then reads as unreached or not collected.
        """
        with self.lock:
            if self.closed:
                return
            self.closed = record["type"] == "exit"
            try:
                with self.path.open("ab", buffering=0) as report:
                    report.write(json.dumps(record, ensure_ascii=False).encode("utf-8") + b"\n")
            except OSError as error:
                print(f"case not recorded: {error}", flush=True)

    def rust_case(self, binary: str, name: str, outcome: str) -> None:
        """Record a nextest case; a library's binary id has no `::target`."""
        package, _, target = binary.partition("::")
        self.write(type="case", surface="rust", package=package, target=target or "lib", name=name, outcome=outcome)

    def observe(self, line: str) -> None:
        """Record the nextest case that a line of lane output reports, if any."""
        if found := NEXTEST.search(ANSI.sub("", line).rstrip()):
            self.rust_case(found[2], found[3], "passed" if found[1] in ("PASS", "LEAK") else "failed")

    def read_nextest(self, *, ended: bool) -> None:
        """Record the cases each nextest run selected and, once the lane ended, their results.

        A run's record can still be incomplete while the lane runs, so a failed
        read is retried and only reported at the end.
        """
        for run in sorted(self.nextest.glob("projects/*/records/runs/*/")):
            try:
                if run not in self.listed:
                    for binary, name in nextest_selected(run):
                        self.rust_case(binary, name, "collected")
                    self.listed.add(run)
                if ended:
                    for binary, name, outcome in nextest_finished(run):
                        self.rust_case(binary, name, outcome)
            except (OSError, ValueError, struct.error) as error:
                if ended:
                    print(f"nextest run {run.name} not fully recorded: {error}", flush=True)

    def copy(self, output: IO[bytes]) -> None:
        """Pass the lane's output through as it arrives, recording its cases."""
        for raw in output:
            sys.stdout.buffer.write(raw)
            sys.stdout.buffer.flush()
            self.observe(raw.decode("utf-8", "replace"))

    def run(self, command: Sequence[str]) -> int:
        """Run the lane and return its exit status, 128+n for signal n."""
        plugins = str(Path(__file__).resolve().parent / "case_reporters")
        environment = {
            **os.environ,
            "WYRD_CI_CASES_FILE": str(self.path),
            "PYTHONPATH": os.pathsep.join(filter(None, [plugins, os.environ.get("PYTHONPATH")])),
            "PYTEST_ADDOPTS": f"{os.environ.get('PYTEST_ADDOPTS', '')} -p ci_pytest_cases".strip(),
        }
        if (self.nextest / "user.toml").is_file():
            environment["NEXTEST_USER_CONFIG_FILE"] = str(self.nextest / "user.toml")
            environment["NEXTEST_STATE_DIR"] = str(self.nextest)
        self.write(type="start")
        started = time.time()
        process = subprocess.Popen(command, env=environment, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        assert process.stdout is not None
        copier = Thread(target=self.copy, args=(process.stdout,), daemon=True)
        copier.start()
        code: int | None = None
        try:
            while code is None:
                try:
                    code = process.wait(timeout=1)
                except subprocess.TimeoutExpired:
                    self.read_nextest(ended=False)
        except BaseException:
            process.kill()
            raise
        # A service the lane left running can hold the pipe open; do not wait for it.
        copier.join(timeout=30)
        # test:rust-sdk:journey redirects its nextest output to a log.
        try:
            for log in Path(".dev/ci-logs").glob("*.log"):
                if log.stat().st_mtime >= started:
                    for line in log.read_text(encoding="utf-8", errors="replace").splitlines():
                        self.observe(line)
        except OSError as error:
            print(f"redirected cases not recorded: {error}", flush=True)
        self.read_nextest(ended=True)
        shutil.rmtree(self.nextest, ignore_errors=True)
        code = code if code >= 0 else 128 - code
        self.write(type="exit", code=code)
        return code


def latest(reports: Iterable[LaneReport]) -> list[LaneReport]:
    """Keep each lane's newest attempt, once every report is known to belong to one run and commit."""
    ordered = sorted(reports, key=lambda report: report.attempt)
    if len({(report.run_id, report.sha) for report in ordered}) != 1:
        raise ValueError("expected lane reports of exactly one run and tested SHA")
    for report in ordered:
        # LaneRecorder writes `unknown` when the job did not pass its id.
        if not report.job_id.isdigit():
            raise ValueError(f"{report.label()} has no valid job id")
    kept: dict[tuple[str, str, str], LaneReport] = {}
    for report in ordered:
        key = (report.job, report.environment, report.lane)
        if key in kept and kept[key].attempt == report.attempt:
            raise ValueError(f"two reports of {report.label()}")
        kept[key] = report
    return list(kept.values())


def lane_gaps(baseline: Baseline, reports: Sequence[LaneReport], environments: Iterable[str]) -> list[str]:
    """Name each lane of these environments that is missing or did not exit 0.

    A Python version is part of a case's environment but not of its lane's.
    """
    runners = {environment: re.sub(r"-py[\d.]+$", "", environment) for environment in environments}
    gaps = [
        f"{report.label()}: {report.status()}"
        for report in reports
        if report.environment in runners.values() and report.exit_code != 0
    ]
    reported = {(report.environment, report.lane) for report in reports}
    gaps += [
        f"{environment}, `{lane}`: no report"
        for environment, runner in runners.items()
        for lane in baseline.lanes.get(environment, ())
        if (runner, lane) not in reported
    ]
    return gaps


def grouped(cases: Iterable[CaseId], expected: Counter[str]) -> list[str]:
    """List cases by suite, naming only the suite when all of its expected cases are listed."""
    suites: dict[str, list[str]] = {}
    for case in sorted(cases):
        suites.setdefault(case.suite(), []).append(case.name)
    lines: list[str] = []
    for suite, names in suites.items():
        if len(names) > 1 and len(names) == expected[suite]:
            lines.append(f"  - `{suite}`: all {len(names)} expected cases")
        else:
            lines += [f"  - `{suite}`: `{name}`" for name in names]
    return lines


def compare(baseline: Baseline, all_reports: Iterable[LaneReport], only: Sequence[str] = ()) -> tuple[bool, str]:
    """Return whether every required lane and expected case passed, and a Markdown account of the rest."""
    reports = latest(all_reports)
    actual: dict[CaseId, str] = {}
    for report in reports:
        for case, outcome in report.cases.items():
            actual[case] = max(actual.get(case, outcome), outcome, key=OUTCOMES.index)
    environments = sorted({case.environment for case in baseline.cases})
    if unknown := set(only) - set(environments):
        raise ValueError(f"no expected cases for {sorted(unknown)}; known: {environments}")

    columns = ["passed", "failed", "skipped", "unreached", "not collected"]
    table = ["| environment | expected | " + " | ".join(columns) + " | additional |", "| --- " * 8 + "|"]
    details: list[str] = []
    gaps = lane_gaps(baseline, reports, only or environments)
    complete = not baseline.unverified and not gaps
    for environment in only or environments:
        expected = {case for case in baseline.cases if case.environment == environment}
        found = {case: outcome for case, outcome in actual.items() if case.environment == environment}
        groups: dict[str, list[CaseId]] = {column: [] for column in columns}
        for case in expected:
            outcome = found.get(case, "not collected")
            groups[SHOWN.get(outcome, outcome)].append(case)
        additional = found.keys() - expected
        complete = complete and len(groups["passed"]) == len(expected)
        label = environment if found else f"{environment} **missing environment**"
        counts = [len(expected), *(len(group) for group in groups.values()), len(additional)]
        table.append("| " + " | ".join([label, *map(str, counts)]) + " |")
        suites = Counter(case.suite() for case in expected)
        for column in columns[1:]:
            if groups[column]:
                details += [f"- {environment} {column}:", *grouped(groups[column], suites)]
        if additional:
            details += [f"- {environment} additional:", *grouped(additional, Counter())]

    lines = [
        f"## Case comparison: {'complete' if complete else 'INCOMPLETE'}",
        "",
        f"- Run {reports[0].run_id}, tested SHA `{reports[0].sha}`; expected identities from `{baseline.base_sha}`",
        "- `unreached`: the runner collected the case but recorded no result. `not collected`: no report names it, "
        "because it was removed, renamed, unselected, or behind a lane listed below as not passed",
        "",
        *table,
    ]
    for title, items in (
        ("Lanes that did not pass", [f"- {gap}" for gap in gaps]),
        ("Unverified expectations", [f"- {item}" for item in baseline.unverified]),
        ("Cases", details),
    ):
        if items:
            lines += ["", f"### {title}", "", *items]
    return complete, "\n".join(lines) + "\n"


def main() -> None:
    """Compare a directory of lane reports with the expected identities."""
    if len(sys.argv) < 4 or sys.argv[1] != "compare":
        sys.exit(__doc__)
    reports = [LaneReport.read(path) for path in sorted(Path(sys.argv[3]).rglob("*.jsonl"))]
    complete, body = compare(Baseline.read(Path(sys.argv[2])), reports, sys.argv[4:])
    print(body, end="")
    sys.exit(0 if complete else 1)


if __name__ == "__main__":
    main()
