#!/usr/bin/env python3
"""Self-tests for case evidence: recording runner output and comparing identities.

The interruption tests run the real runners. `mise run check:ci-selection`
supplies pytest, nextest builds a crate without dependencies, and Vitest is
installed from the UI lockfile beside a copy of the UI's own configuration.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
from collections.abc import Callable, Mapping
from dataclasses import replace
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent.parent
REPOSITORY = SCRIPTS.parent.parent
UI = "crates/wyrd/wyrd-server/wyrd-ui"
sys.path.insert(0, str(SCRIPTS))
sys.dont_write_bytecode = True

from ci_cases import Baseline, CaseId, LaneReport, compare

# Stands in for mise. The `rust` lane prints what nextest prints in Actions; the
# pytest, nextest and vitest lanes run the real runner over SUITE, twice each.
# The nextest lane hides its first run, as the installed-CLI journeys do, and
# redirects its second, as test:rust-sdk:journey does. The cancelled lane ends as
# a cancelled job does, with ci_report.py killed too.
FAKE_MISE = r"""#!/usr/bin/env bash
case "$2" in
  rust)
    printf '\033[32;1m        PASS\033[0m [   0.012s] (  1/3) wyrd-client cards::reads\n'
    echo '        FAIL [  10.437s] (  2/3) wyrd-testing::scribe usage::reconciles'
    echo '     TIMEOUT [ 900.000s] (  3/3) wyrd-testing::scribe usage::hangs'
    echo '        FAIL [  10.437s] (  2/3) wyrd-testing::scribe usage::reconciles'
    exit 100 ;;
  redirected)
    mkdir -p .dev/ci-logs
    echo '        PASS [   1.000s] (1/1) wyrd-ai::integration rum::ingests' > .dev/ci-logs/journeys.log ;;
  nextest)
    mkdir -p .dev/ci-logs && log="$PWD/.dev/ci-logs/journeys.log" && cd "$SUITE" || exit 1
    cargo nextest run -E 'test(=a_hidden)' > /dev/null 2>&1 || exit 1
    cargo nextest run --test-threads 1 -E 'not test(/hidden|unselected/)' > "$log" 2>&1 ;;
  cancelled)
    cd "$SUITE" || exit 1
    cargo nextest run --test-threads 1 -E 'not test(/hidden|unselected/)' > /dev/null 2>&1
    kill -9 $PPID ;;
  vitest)
    cd "$SUITE" || exit 1
    pnpm exec vitest run --reporter=json --outputFile=report.json tests/outcomes
    pnpm exec vitest run --reporter=json --outputFile=report.json -t '^probe (first|kills|never)' tests/killed ;;
  unreadable-log)
    mkdir -p .dev/ci-logs/journeys.log
    exit 3 ;;
  unrecordable)
    rm -r .dev/ci-cases
    echo '        PASS [   1.000s] (1/1) wyrd-ai rum::ingests' ;;
  pytest)
    cd "$SUITE" && "$PYTEST_PYTHON" -m pytest -q test_first.py; first=$?
    "$PYTEST_PYTHON" -m pytest -q test_second.py; exit $first ;;
esac
"""

FIRST = """
import pytest

@pytest.mark.parametrize("value", [1, 2])
def test_value(value):
    assert value == 1

def test_skipped():
    pytest.skip("no service")

@pytest.fixture
def broken():
    raise RuntimeError("setup")

def test_setup(broken):
    pass
"""
SECOND = """
import os

def test_runs():
    pass

def test_kills_the_runner():
    os._exit(9)

def test_never_reached():
    pass
"""

# A case that kills its runner first gives it time to report the case before.
CRATE = """
#[test] fn a_hidden() {}
#[test] fn b_passes() {}
#[test] fn c_kills_the_runner() {
    std::thread::sleep(std::time::Duration::from_secs(2));
    let runner = std::os::unix::process::parent_id().to_string();
    std::process::Command::new("kill").args(["-9", &runner]).status().unwrap();
}
#[test] fn d_never_reached() {}
#[test] fn e_unselected() {}
#[test] #[ignore] fn f_ignored() {}
"""
OUTCOMES = """
import { describe, expect, test } from 'vitest';
describe('format', () => {
  test('shows 5ms', () => {});
  test.skip('filters', () => {});
  test('opens', () => expect(1).toBe(2));
});
"""
KILLED = """
import { describe, test } from 'vitest';
describe('probe', () => {
  // Vitest holds back updates for 100 ms, so a faster case could be lost with the runner.
  test('first', () => new Promise((done) => setTimeout(done, 500)));
  test('kills the runner', async () => {
    await new Promise((done) => setTimeout(done, 2000));
    process.kill(process.ppid, 'SIGKILL');
    await new Promise((done) => setTimeout(done, 2000));
  });
  test('never reached', () => {});
  test('unselected', () => {});
});
"""


def record(
    *lanes: str, extra: Mapping[str, str] | None = None, blocked: bool = False
) -> tuple[int, str, dict[str, LaneReport]]:
    """Run lanes through ci_report.py; return its status, the summary, and the lane reports."""
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "mise").write_text(FAKE_MISE)
        (root / "mise").chmod(0o755)
        if blocked:
            # A file where the evidence directory belongs makes creating it fail.
            (root / ".dev").write_text("")
        settings = {
            "PATH": f"{root}{os.pathsep}{os.environ.get('PATH', os.defpath)}",
            "GITHUB_STEP_SUMMARY": str(root / "summary"),
            "GITHUB_RUN_ID": "77",
            "GITHUB_RUN_ATTEMPT": "2",
            "GITHUB_SHA": "merge-sha",
            "RUNNER_OS": "Linux",
            "RUNNER_ARCH": "X64",
            "CI_JOB_NAME": "ci (python)",
            "CI_JOB_ID": "55",
            **(extra or {}),
        }
        command = [sys.executable, str(SCRIPTS / "ci_report.py"), "lanes", *lanes]
        done = subprocess.run(command, cwd=root, env=settings, stdout=subprocess.DEVNULL, check=False)
        reports = [LaneReport.read(path) for path in root.glob(".dev/ci-cases/*")]
        return done.returncode, (root / "summary").read_text(), {report.lane: report for report in reports}


def tools() -> dict[str, str]:
    """Return the settings with which mise and rustup find the installed runners."""
    names = ("HOME", "CARGO_HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN")
    return {name: value for name in names if (value := os.environ.get(name))}


def outcomes(report: LaneReport) -> dict[str, str]:
    """Key a lane's outcomes by suite and case."""
    return {f"{case.suite()} {case.name}": outcome for case, outcome in report.cases.items()}


def test_runner_output_becomes_identities_and_keeps_the_exit_code() -> None:
    code, summary, lanes = record("redirected", "rust", "never")
    assert code == 100, code
    assert outcomes(lanes["rust"]) == {
        "rust wyrd-client lib cards::reads": "passed",
        "rust wyrd-testing scribe usage::reconciles": "failed",
        "rust wyrd-testing scribe usage::hangs": "failed",
    }
    assert outcomes(lanes["redirected"]) == {"rust wyrd-ai integration rum::ingests": "passed"}
    assert [lanes[name].status() for name in ("redirected", "rust", "never")] == [
        "passed",
        "failed (exit 100)",
        "unreached",
    ]
    rust = lanes["rust"]
    identity = (rust.job, rust.job_id, rust.environment, rust.run_id, rust.attempt, rust.sha)
    assert identity == ("ci (python)", "55", "Linux-X64", "77", 2, "merge-sha")
    assert "Cases in `rust`: 3 recorded; 2 failed, 1 passed, 0 skipped, 0 unreached" in summary, summary


def test_lost_recording_never_fails_the_lane() -> None:
    code, summary, lanes = record("unrecordable")
    assert code == 0 and not lanes and "| `unrecordable` | passed |" in summary, summary
    code, summary, lanes = record("never", "rust", blocked=True)
    assert code == 100 and not lanes, code
    assert "| `never` | passed |" in summary and "| `rust` | failed (exit 100) |" in summary, summary
    code, _, lanes = record("unreadable-log")
    assert code == 3 and lanes["unreadable-log"].status() == "failed (exit 3)", code


def test_quiet_pytest_records_parameters_skips_and_unreached_cases() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        suite = Path(tmp) / "suite"
        suite.mkdir()
        (suite / "pytest.ini").write_text("[pytest]\n")
        (suite / "test_first.py").write_text(FIRST)
        (suite / "test_second.py").write_text(SECOND)
        code, summary, lanes = record("pytest", extra={"SUITE": str(suite), "PYTEST_PYTHON": sys.executable})
    assert code == 1, code
    assert outcomes(lanes["pytest"]) == {
        "python suite test_first.py test_value[1]": "passed",
        "python suite test_first.py test_value[2]": "failed",
        "python suite test_first.py test_skipped": "skipped",
        "python suite test_first.py test_setup": "failed",
        "python suite test_second.py test_runs": "passed",
        "python suite test_second.py test_kills_the_runner": "collected",
        "python suite test_second.py test_never_reached": "collected",
    }
    assert {case.environment.rpartition("-")[0] for case in lanes["pytest"].cases} == {"Linux-X64"}
    assert "2 failed, 2 passed, 1 skipped, 2 unreached" in summary, summary
    assert "- unreached: `python suite test_second.py test_never_reached`" in summary, summary


def test_interrupted_nextest_run_shows_selected_cases_it_never_reached() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        crate = Path(tmp)
        (crate / "src").mkdir()
        (crate / "src/lib.rs").write_text(CRATE)
        (crate / "Cargo.toml").write_text('[package]\nname = "probe"\nedition = "2021"\n[workspace]\n')
        code, summary, lanes = record("nextest", extra={**tools(), "SUITE": tmp})
        _, _, cancelled = record("cancelled", extra={**tools(), "SUITE": tmp})
    assert code == 137, code
    # e_unselected and f_ignored were not selected, so they are absent.
    assert outcomes(lanes["nextest"]) == {
        "rust probe lib a_hidden": "passed",
        "rust probe lib b_passes": "passed",
        "rust probe lib c_kills_the_runner": "collected",
        "rust probe lib d_never_reached": "collected",
    }
    assert "- unreached: `rust probe lib d_never_reached`" in summary, summary
    assert cancelled["cancelled"].status() == "started, no result recorded"
    assert outcomes(cancelled["cancelled"]) == {
        f"rust probe lib {name}": "collected" for name in ("b_passes", "c_kills_the_runner", "d_never_reached")
    }


def test_interrupted_vitest_run_shows_selected_cases_it_never_reached() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        package = root / UI
        (package / "tests").mkdir(parents=True)
        shutil.copytree(SCRIPTS / "case_reporters", root / ".github/scripts/case_reporters")
        for name in ("package.json", "pnpm-lock.yaml", "pnpm-workspace.yaml", "vitest.config.ts"):
            shutil.copy(REPOSITORY / UI / name, package)
        (package / "tests/outcomes.test.ts").write_text(OUTCOMES)
        (package / "tests/outcomes-unloadable.test.ts").write_text("throw new Error('no');")
        (package / "tests/killed.test.ts").write_text(KILLED)
        install = ["pnpm", "install", "--frozen-lockfile", "--ignore-scripts", "--prefer-offline"]
        subprocess.run(install, cwd=package, check=True, stdout=subprocess.DEVNULL)
        code, summary, lanes = record("vitest", extra={**tools(), "SUITE": str(package)})
    assert code != 0, code
    # `unselected` does not match the second run's -t, so it is absent.
    assert outcomes(lanes["vitest"]) == {
        f"vitest {UI} tests/outcomes.test.ts format > shows 5ms": "passed",
        f"vitest {UI} tests/outcomes.test.ts format > filters": "skipped",
        f"vitest {UI} tests/outcomes.test.ts format > opens": "failed",
        f"vitest {UI} tests/outcomes-unloadable.test.ts <collection>": "failed",
        f"vitest {UI} tests/killed.test.ts probe > first": "passed",
        f"vitest {UI} tests/killed.test.ts probe > kills the runner": "collected",
        f"vitest {UI} tests/killed.test.ts probe > never reached": "collected",
    }
    assert f"- unreached: `vitest {UI} tests/killed.test.ts probe > never reached`" in summary, summary


LINUX, SPA = "Linux-X64", "ui"


def case(name: str, environment: str = LINUX) -> CaseId:
    """Build a case of one suite."""
    return CaseId(environment, "rust", "wyrd-sql", "lib", name)


def lane(cases: Mapping[CaseId, str], environment: str = LINUX, code: int = 0) -> LaneReport:
    """Build a lane report; the default is a green lane."""
    return LaneReport("test:wyrd", environment, f"ci {environment}", "55", "77", 1, "sha", True, code, cases)


LANES = {LINUX: ("test:wyrd",), SPA: ("test:wyrd",)}
BASELINE = Baseline("base", frozenset({case("a"), case("b"), case("spa", SPA)}), LANES, ())
GREEN = [lane({case("a"): "passed", case("b"): "passed"}), lane({case("spa", SPA): "passed"}, SPA)]


def row(body: str, environment: str) -> list[str]:
    """Return an environment's counts, which follow its name in the table."""
    line = next(line for line in body.splitlines() if line.startswith(f"| {environment} "))
    return [cell.strip() for cell in line.strip("|").split("|")][1:]


def test_every_expected_case_passing_is_complete() -> None:
    complete, body = compare(BASELINE, GREEN)
    assert complete and row(body, LINUX) == ["2", "2", "0", "0", "0", "0", "0"], body


def test_equal_count_substitution_is_visible_under_green_lanes() -> None:
    complete, body = compare(BASELINE, [lane({case("a"): "passed", case("c"): "passed"}), GREEN[1]])
    assert not complete and "Lanes that did not pass" not in body, body
    assert row(body, LINUX) == ["2", "1", "0", "0", "0", "1", "1"], body
    assert "- Linux-X64 not collected:\n  - `rust wyrd-sql lib`: `b`" in body, body
    assert "- Linux-X64 additional:\n  - `rust wyrd-sql lib`: `c`" in body, body


def test_required_skip_and_unreached_case_are_distinct() -> None:
    complete, body = compare(BASELINE, [lane({case("a"): "skipped", case("b"): "collected"}), GREEN[1]])
    assert not complete and row(body, LINUX) == ["2", "0", "0", "1", "1", "0", "0"], body
    assert "- Linux-X64 skipped:\n  - `rust wyrd-sql lib`: `a`" in body, body
    assert "- Linux-X64 unreached:\n  - `rust wyrd-sql lib`: `b`" in body, body


def test_missing_environment_is_visible_and_can_be_scoped_out() -> None:
    complete, body = compare(BASELINE, GREEN[:1])
    assert not complete and row(body, "ui **missing environment**") == ["1", "0", "0", "0", "0", "1", "0"], body
    assert compare(BASELINE, GREEN[:1], [LINUX])[0]


def test_unverified_expectations_are_never_complete() -> None:
    complete, body = compare(replace(BASELINE, unverified=("rust wyrd-kms",)), GREEN)
    assert not complete and "### Unverified expectations\n\n- rust wyrd-kms" in body, body


def test_every_required_lane_must_exit_zero() -> None:
    label = "- ci Linux-X64, `test:wyrd` (job 55, attempt 1)"
    for code, status in ((None, "started, no result recorded"), (1, "failed (exit 1)")):
        complete, body = compare(BASELINE, [replace(GREEN[0], exit_code=code), GREEN[1]])
        assert not complete and row(body, LINUX) == ["2", "2", "0", "0", "0", "0", "0"], body
        assert f"### Lanes that did not pass\n\n{label}: {status}\n" in body, body


def test_required_lane_without_a_report_is_named() -> None:
    versioned = f"{LINUX}-py3.13"
    lanes = {**LANES, LINUX: ("test:wyrd", "gate:checks"), versioned: ("gate:python",)}
    baseline = replace(BASELINE, lanes=lanes, cases=BASELINE.cases | {case("py", versioned)})
    python = replace(lane({case("py", versioned): "passed"}), lane="gate:python")
    complete, body = compare(baseline, [*GREEN, python])
    assert not complete and "did not pass\n\n- Linux-X64, `gate:checks`: no report\n" in body, body
    assert compare(baseline, [*GREEN, python, replace(lane({}), lane="gate:checks")])[0]


def test_newest_attempt_counts_and_runs_never_mix() -> None:
    first = lane({case("a"): "failed", case("b"): "passed"}, code=100)
    assert compare(BASELINE, [replace(GREEN[0], attempt=2), first, GREEN[1]])[0]
    rerun = [replace(report, attempt=2) for report in GREEN]
    assert compare(BASELINE, [*GREEN, *rerun])[0]
    # Each conflicting report shares its lane with a newer attempt that would replace it.
    for other in (replace(GREEN[0], sha="other"), replace(GREEN[0], run_id="78")):
        rejects(lambda other=other: compare(BASELINE, [other, *rerun]))
    for job_id in ("", "unknown", "55x"):
        unidentified = replace(GREEN[0], job_id=job_id)
        rejects(lambda unidentified=unidentified: compare(BASELINE, [unidentified, *rerun]))
        rejects(lambda unidentified=unidentified: compare(BASELINE, [unidentified, GREEN[1]]))
    rejects(lambda: compare(BASELINE, [*GREEN, GREEN[0]]))
    rejects(lambda: compare(BASELINE, []))
    rejects(lambda: compare(BASELINE, GREEN, ["macOS-ARM64"]))


def rejects(action: Callable[[], object]) -> None:
    """Require a ValueError."""
    try:
        action()
    except ValueError:
        return
    raise AssertionError("accepted invalid input")


def test_only_a_cut_last_line_is_forgiven() -> None:
    lane = {"type": "lane", "lane": "l", "environment": "e", "job": "j", "job_id": "5"}
    head = {**lane, "run_id": "1", "attempt": 1, "sha": "s"}
    start, done = {"type": "start"}, {"type": "exit", "code": 0}
    good = {"type": "case", "surface": "s", "package": "p", "target": "t", "name": "n", "outcome": "passed"}
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "lane.jsonl"

        def read(*records: object, tail: bytes = b"") -> LaneReport:
            path.write_bytes("".join(json.dumps(item) + "\n" for item in records).encode() + tail)
            return LaneReport.read(path)

        assert read(head).status() == "unreached"
        assert read(head, start, good, done).status() == "passed"
        for tail in (b'{"type": "ca', '{"name": "é'.encode()[:-1], json.dumps(done).encode()):
            cut = read(head, start, good, tail=tail)
            assert len(cut.cases) == 1 and cut.status() == "started, no result recorded", tail
        for broken in (b'{"type": "ca', b'{"type": "start", "x": "\xc3"}'):
            rejects(lambda broken=broken: read(head, tail=broken + b"\n" + json.dumps(start).encode() + b"\n"))
        for bad in ({**good, "name": 3}, {**good, "outcome": "ok"}, {"type": "exit", "code": True}, [], {"type": "x"}):
            rejects(lambda bad=bad: read(head, start, bad))
        for order in ((), (start, good), (head, good), (head, done), (head, start, start), (head, start, head)):
            rejects(lambda order=order: read(*order))
        for after in (start, good, done):
            rejects(lambda after=after: read(head, start, done, after))
        for change in ({"attempt": "1"}, {"job_id": ""}, {"job_id": None}):
            rejects(lambda change=change: read({**head, **change}, start, done))


def test_malformed_baselines_are_rejected() -> None:
    good = {"base_sha": "b", "environments": {"e": {"s p t": ["n"]}}, "lanes": {"e": ["l"]}, "unverified": []}
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "expected.json"

        def read(key: str, value: object) -> Baseline:
            path.write_text(json.dumps({**good, key: value}))
            return Baseline.read(path)

        assert read("base_sha", "b").lanes == {"e": ("l",)}
        for environments in ({"e": {"s p t": "n"}}, {"e": []}, {"e": {"s p t": [1]}}, {}):
            rejects(lambda environments=environments: read("environments", environments))
        for lanes in ({}, {"e": []}, {"e": "l"}, None):
            rejects(lambda lanes=lanes: read("lanes", lanes))


if __name__ == "__main__":
    tests: dict[str, Callable[[], None]] = {name: test for name, test in globals().items() if name.startswith("test_")}
    for name, test in tests.items():
        test()
        print(f"OK  {name}")
    print(f"\nResults: {len(tests)} passed")
