"""The Verification benchmark driver offers exactly the rate the controller names."""

from __future__ import annotations

import json
from concurrent.futures import ThreadPoolExecutor
from types import SimpleNamespace
from typing import Any

import pytest

from tests.benchmark_driver import Driver


@pytest.mark.parametrize("rate", [2_000, 4_000])
def test_paced_window_sends_every_slot_of_its_rate(rate: int) -> None:
    result = SimpleNamespace(verdict="passed", requirements=[], execution_id="execution")
    observe = SimpleNamespace(verify=lambda _verifier, _arrival: result)
    state: Any = SimpleNamespace(run=lambda _alias: SimpleNamespace(observe=observe))
    driver = Driver.__new__(Driver)
    driver.verifier = "bench-single-assert"
    driver.arrivals = [{}, {}]
    driver.states = [state] * 4

    with ThreadPoolExecutor(max_workers=4) as workers:
        driver.workers = workers
        calls = json.loads(driver.run(4, 0.1, rate))["calls"]

    due = sorted(call["due_ns"] for call in calls)
    assert due == [slot * 1_000_000_000 // rate for slot in range(rate // 10)]
