"""Pytest plugin that appends collected cases and outcomes to $WYRD_CI_CASES_FILE.

`ci_cases.py` loads it into every pytest run of a CI lane. It writes as pytest
goes, so a killed run still shows which collected cases were never reached.
"""

from __future__ import annotations

import json
import os
import sys
from collections.abc import Iterable
from pathlib import Path

import pytest


class CaseRecorder:
    """Records the cases of one pytest session."""

    def __init__(self, report: Path, package: str) -> None:
        """Append to `report` under the project directory name `package`."""
        self.report = report
        self.package = package

    def write(self, outcomes: Iterable[tuple[str, str]]) -> None:
        """Append (node id, outcome) pairs; the node id keeps its parameters."""
        lines: list[str] = []
        for node, outcome in outcomes:
            target, _, name = node.partition("::")
            record = {
                "type": "case",
                "surface": "python",
                "package": self.package,
                "target": target or "session",
                "name": name or "<collection>",
                "outcome": outcome,
                "python": f"{sys.version_info.major}.{sys.version_info.minor}",
            }
            lines.append(json.dumps(record) + "\n")
        try:
            # One unbuffered write, because parallel tasks of a lane share the file.
            with self.report.open("ab", buffering=0) as output:
                output.write("".join(lines).encode("utf-8"))
        except OSError as error:
            # Recording must never fail the tests; a lost case reads as unreached.
            print(f"case not recorded: {error}", file=sys.stderr)

    def pytest_collection_finish(self, session: pytest.Session) -> None:
        """Record the cases left after marker and path selection."""
        self.write((item.nodeid, "collected") for item in session.items)

    def pytest_collectreport(self, report: pytest.CollectReport) -> None:
        """Record a module that failed to import, whose cases have no identity."""
        if report.failed:
            self.write([(report.nodeid, "failed")])

    def pytest_runtest_logreport(self, report: pytest.TestReport) -> None:
        """Record the call outcome and any setup or teardown failure or skip."""
        if report.when == "call" or not report.passed:
            self.write([(report.nodeid, report.outcome)])


def pytest_configure(config: pytest.Config) -> None:
    """Record only inside a CI lane."""
    if path := os.environ.get("WYRD_CI_CASES_FILE"):
        config.pluginmanager.register(CaseRecorder(Path(path), config.rootpath.name))
