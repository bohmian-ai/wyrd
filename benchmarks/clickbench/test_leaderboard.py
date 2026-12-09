"""Tests for benchmarks/clickbench/leaderboard.py (Journey 3.1 / REQ-010)."""

from __future__ import annotations

import importlib.util
import json
import math
import re
import subprocess
import sys
from pathlib import Path
from types import ModuleType
from typing import Any

import pytest

LEADERBOARD_PATH = Path(__file__).resolve().with_name("leaderboard.py")
SHIFT_S = 0.010


def _load_leaderboard() -> ModuleType:
    spec = importlib.util.spec_from_file_location("clickbench_leaderboard", LEADERBOARD_PATH)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def _make_record(
    system: str,
    result: list[list[Any]],
    *,
    machine: str = "c6a.4xlarge",
    tuned: str = "no",
    category: str = "production",
    date: str = "2026-01-01",
    load_time: float = 50.0,
    data_size: int = 7 * 1024**3,
    cluster_size: int = 1,
) -> dict[str, Any]:
    return {
        "system": system,
        "category": category,
        "tuned": tuned,
        "date": date,
        "machine": machine,
        "cluster_size": cluster_size,
        "load_time": load_time,
        "data_size": data_size,
        "result": result,
        "source": "fixture",
    }


def _acceptance_3_1_records() -> list[dict[str, Any]]:
    base_a = [[0.050, 0.010, 0.010] for _ in range(42)]
    base_b = [[0.250, 0.010, 0.010] for _ in range(42)]
    base_c = [[0.100, 0.010, 0.010] for _ in range(42)]

    rec_a = _make_record("SystemA", [*base_a, [0.050, 0.0, 0.012]], load_time=40.0)
    rec_b = _make_record("SystemB", [*base_b, [0.250, 0.010, 0.015]], load_time=45.0)
    rec_c = _make_record("SystemC", [*base_c, [0.100, 0.010, None]], load_time=35.0)
    return [rec_a, rec_b, rec_c]


def _write_leaderboard_js(path: Path, records: list[dict[str, Any]]) -> Path:
    path.write_text(f"var data = {json.dumps(records)};\n", encoding="utf-8")
    return path


def _run_cli(fixture_js: Path, cli_args: list[str]) -> subprocess.CompletedProcess[str]:
    """Run leaderboard.py main() in a real subprocess pointing at a local file:// fixture."""
    bootstrap = (
        "import importlib.util, sys; "
        f"spec = importlib.util.spec_from_file_location('leaderboard', {str(LEADERBOARD_PATH)!r}); "
        "mod = importlib.util.module_from_spec(spec); "
        "sys.modules['leaderboard'] = mod; "
        "spec.loader.exec_module(mod); "
        f"mod.LEADERBOARD_URL = {fixture_js.as_uri()!r}; "
        f"sys.argv = [{str(LEADERBOARD_PATH)!r}, *{cli_args!r}]; "
        "sys.exit(mod.main())"
    )
    return subprocess.run(
        [sys.executable, "-c", bootstrap],
        capture_output=True,
        text=True,
        check=False,
    )


def _assert_displayed_score_close(score_text: str, expected: float) -> None:
    """Assert displayed score matches expected within half a unit in the last displayed place."""
    value = float(score_text)
    decimals = len(score_text.split(".")[1]) if "." in score_text else 0
    tolerance = 0.5 * (10.0 ** (-decimals)) + 1e-9
    assert abs(value - expected) <= tolerance, (
        f"displayed score {score_text} ({value}) differs from expected {expected:.8f} "
        f"by more than display precision ±{tolerance:.8f}"
    )


def test_acceptance_3_1_computation_boundary() -> None:
    lb = _load_leaderboard()
    raw = _acceptance_3_1_records()

    entries = lb.parse_entries(raw, "c6a.4xlarge", "no", None)
    by_system = {e.system: e for e in entries}

    assert set(by_system) == {"SystemA", "SystemB"}, (
        f"SystemC with failed hot rep must be excluded; got {sorted(by_system)}"
    )

    entry_a = by_system["SystemA"]
    entry_b = by_system["SystemB"]

    assert entry_a.hots_s[42] == 0.0, f"A selected hot time must be 0.0, got {entry_a.hots_s[42]}"
    assert math.isclose(entry_a.hot_sum_s, 0.420, rel_tol=0.0, abs_tol=1e-12), (
        f"A raw hot sum must be 0.420 s (420 ms), got {entry_a.hot_sum_s}"
    )
    assert entry_b.hots_s[42] == 0.010
    assert math.isclose(entry_b.hot_sum_s, 0.430, rel_tol=0.0, abs_tol=1e-12)
    assert not math.isclose(entry_a.cold_sum_s, entry_b.cold_sum_s, abs_tol=1e-9)

    best_q = lb.best_per_query(entries)
    assert best_q[42] == 0.0, f"cohort best must preserve 0.0 without 1-ms floor, got {best_q[42]}"

    score_a = lb.ratio_score(entry_a.hots_s, best_q)
    score_b = lb.ratio_score(entry_b.hots_s, best_q)
    expected_b = 2.0 ** (1.0 / 43.0)

    assert math.isclose(score_a, 1.0, rel_tol=1e-12, abs_tol=1e-12), (
        f"A official shifted-ratio hot score must be 1.0, got {score_a}"
    )
    assert math.isclose(score_b, expected_b, rel_tol=1e-12, abs_tol=1e-12), (
        f"B official shifted-ratio hot score must be 2^(1/43)={expected_b:.12f}, got {score_b}"
    )


def test_acceptance_3_1_cli_invocation(tmp_path: Path) -> None:
    fixture_js = _write_leaderboard_js(tmp_path / "data.generated.js", _acceptance_3_1_records())
    proc = _run_cli(
        fixture_js,
        ["--machine", "c6a.4xlarge", "--proxy-machine", "", "--top", "5"],
    )
    assert proc.returncode == 0, f"CLI failed:\nstdout:\n{proc.stdout}\nstderr:\n{proc.stderr}"
    out = proc.stdout

    # Extract the first section's Top ClickBench Ratio Score block.
    section_match = re.search(
        r"=== c6a\.4xlarge \| TUNED=NO \| ALL CATEGORIES.*?(?=\n=== |\Z)",
        out,
        re.S,
    )
    assert section_match is not None, f"missing TUNED=NO ALL CATEGORIES section:\n{out}"
    section = section_match.group(0)

    ratio_block_match = re.search(
        r"Top \d+ ClickBench Ratio Score.*?(?=\n  Top \d+ Hot Query Sum)",
        section,
        re.S,
    )
    assert ratio_block_match is not None, f"missing Ratio Score block:\n{section}"
    ratio_block = ratio_block_match.group(0)

    rank_a = re.search(r"#1\s+(\d+\.\d+)x\b.*SystemA\b", ratio_block)
    rank_b = re.search(r"#2\s+(\d+\.\d+)x\b.*SystemB\b", ratio_block)
    assert rank_a is not None, f"SystemA must rank #1 in ratio score block:\n{ratio_block}"
    assert rank_b is not None, f"SystemB must rank #2 in ratio score block:\n{ratio_block}"
    assert "SystemC" not in ratio_block, f"SystemC must be excluded from leaders:\n{ratio_block}"

    _assert_displayed_score_close(rank_a.group(1), 1.0)
    _assert_displayed_score_close(rank_b.group(1), 2.0 ** (1.0 / 43.0))

    # SystemC exclusion must be disclosed in CLI output.
    assert re.search(r"exclud", out, re.I), f"CLI must disclose exclusions:\n{out}"
    assert "SystemC" in out, f"CLI must disclose excluded record SystemC:\n{out}"

    # Pinned official method/source, complete-43 eligibility, and cache policy disclosures.
    lower = out.lower()
    assert "benchmark.clickhouse.com" in lower or "clickhouse/clickbench" in lower, (
        f"CLI must disclose pinned official ClickBench method/source reference:\n{out}"
    )
    assert re.search(
        r"\(0\.010\s*\+\s*time\)\s*/\s*\(0\.010\s*\+\s*(cohort[- ])?best",
        lower,
    ), f"CLI must disclose official shifted-ratio formula (0.010 + time)/(0.010 + cohort-best):\n{out}"
    assert "43/43" in out and re.search(r"complete|all[- ]?43|eligib", lower), (
        f"CLI must disclose complete 43/43 eligibility:\n{out}"
    )
    assert re.search(r"final\s+select\b[^\n]*cach[^\n]*disabl", lower), (
        f"CLI must disclose final SELECT caching is disabled:\n{out}"
    )
    assert re.search(
        r"intermediate\s+reuse[^\n]*(distinct|separate|not|from)[^\n]*final[^\n]*result",
        lower,
    ), f"CLI must distinguish intermediate reuse from final result caching:\n{out}"


def test_zero_and_sub_millisecond_times_without_1ms_floor() -> None:
    lb = _load_leaderboard()

    sub_ms = [0.0002] * 43
    assert math.isclose(lb.geomean_ms(sub_ms), 0.2, rel_tol=1e-9, abs_tol=1e-12), (
        f"raw geomean must not apply 1-ms floor to 0.0002 s; got {lb.geomean_ms(sub_ms)} ms"
    )

    mixed_sub_ms = [0.0002, *([0.010] * 42)]
    expected_mixed_ms = math.exp((math.log(0.0002) + 42 * math.log(0.010)) / 43.0) * 1000.0
    assert math.isclose(lb.geomean_ms(mixed_sub_ms), expected_mixed_ms, rel_tol=1e-9), (
        f"expected {expected_mixed_ms} ms without 1-ms floor, got {lb.geomean_ms(mixed_sub_ms)} ms"
    )

    with_zero = [0.0, *([0.010] * 42)]
    assert lb.geomean_ms(with_zero) == 0.0, (
        f"raw geomean with 0.0 s must be 0.0 ms (not 1-ms floored), got {lb.geomean_ms(with_zero)}"
    )

    best_sub = (0.0002,) * 43
    candidate = [0.001] * 43
    expected_ratio = (SHIFT_S + 0.001) / (SHIFT_S + 0.0002)
    actual_ratio = lb.ratio_score(candidate, best_sub)
    assert math.isclose(actual_ratio, expected_ratio, rel_tol=1e-12, abs_tol=1e-12), (
        f"expected shifted ratio {expected_ratio:.12f}, got {actual_ratio:.12f}"
    )


def test_unequal_hot_runs_and_failed_hot_run_exclusion(tmp_path: Path) -> None:
    lb = _load_leaderboard()

    valid_rows = [
        [0.500, 0.025, 0.008],
        [0.500, 0.007, 0.025],
        [0.500, 0.0, 0.012],
        [0.500, 0.012, 0.0],
        *([[0.500, 0.010, 0.015]] * 39),
    ]
    good = _make_record("GoodHot", valid_rows)

    def _with_bad_slot(name: str, bad_row: list[Any]) -> dict[str, Any]:
        rows = [*([[0.100, 0.010, 0.010]] * 42), bad_row]
        return _make_record(name, rows)

    bad_records = [
        _with_bad_slot("NullSecond", [0.100, None, 0.010]),
        _with_bad_slot("NullThird", [0.100, 0.010, None]),
        _with_bad_slot("NegSecond", [0.100, -0.001, 0.010]),
        _with_bad_slot("NegThird", [0.100, 0.010, -1.0]),
        _with_bad_slot("StringRep", [0.100, "error", 0.010]),
        _with_bad_slot("BoolRep", [0.100, True, 0.010]),
        _with_bad_slot("ShortRow", [0.100, 0.010]),
    ]

    entries = lb.parse_entries([good, *bad_records], "c6a.4xlarge", "no", None)
    assert [e.system for e in entries] == ["GoodHot"]
    assert entries[0].hots_s[:4] == (0.008, 0.007, 0.0, 0.0)

    # Local result parser must select min(2nd, 3rd), preserve 0.0, avoid 1-ms floor, and reject failed hot reps.
    good_local_zero = tmp_path / "good_local_zero.json"
    good_local_zero.write_text(
        json.dumps(
            {
                "system": "LocalZero",
                "result": [
                    [0.050, 0.012, 0.004],
                    [0.050, 0.012, 0.0],
                    *([[0.020, 0.0005, 0.0002]] * 41),
                ],
            }
        ),
        encoding="utf-8",
    )
    parsed_zero = lb.parse_local_result(good_local_zero)
    assert parsed_zero["hots"][0] == 0.004
    assert parsed_zero["hots"][1] == 0.0
    assert parsed_zero["hots"][2] == 0.0002
    assert math.isclose(
        parsed_zero["hot_sum_s"], 0.004 + 41 * 0.0002, rel_tol=0.0, abs_tol=1e-12
    )
    assert parsed_zero["hot_geomean_ms"] == 0.0

    good_local_subms = tmp_path / "good_local_subms.json"
    good_local_subms.write_text(
        json.dumps(
            {
                "system": "LocalSubMs",
                "result": [[0.020, 0.0005, 0.0002] for _ in range(43)],
            }
        ),
        encoding="utf-8",
    )
    parsed_subms = lb.parse_local_result(good_local_subms)
    assert math.isclose(parsed_subms["hot_sum_s"], 43 * 0.0002, rel_tol=0.0, abs_tol=1e-12)
    assert math.isclose(parsed_subms["hot_geomean_ms"], 0.2, rel_tol=1e-9, abs_tol=1e-12)

    for bad_name, bad_row in [
        ("bad_local_null.json", [0.1, 0.01, None]),
        ("bad_local_neg.json", [0.1, -0.001, 0.01]),
    ]:
        bad_local = tmp_path / bad_name
        bad_local.write_text(
            json.dumps(
                {
                    "system": "LocalBad",
                    "result": [*([[0.1, 0.01, 0.01]] * 42), bad_row],
                }
            ),
            encoding="utf-8",
        )
        with pytest.raises(ValueError):
            lb.parse_local_result(bad_local)


def test_cohort_change_updates_best_and_shifted_ratios() -> None:
    lb = _load_leaderboard()
    rec_a = _make_record("A", [[0.100, 0.010, 0.012] for _ in range(43)])
    rec_b = _make_record("B", [[0.100, 0.020, 0.025] for _ in range(43)])
    rec_fast = _make_record("Fast", [[0.100, 0.0, 0.005] for _ in range(43)])

    cohort_ab = lb.parse_entries([rec_a, rec_b], "c6a.4xlarge", "no", None)
    best_ab = lb.best_per_query(cohort_ab)
    by_ab = {e.system: e for e in cohort_ab}
    assert math.isclose(lb.ratio_score(by_ab["A"].hots_s, best_ab), 1.0, rel_tol=1e-12)
    assert math.isclose(
        lb.ratio_score(by_ab["B"].hots_s, best_ab),
        (SHIFT_S + 0.020) / (SHIFT_S + 0.010),
        rel_tol=1e-12,
    )

    cohort_abf = lb.parse_entries([rec_a, rec_b, rec_fast], "c6a.4xlarge", "no", None)
    best_abf = lb.best_per_query(cohort_abf)
    by_abf = {e.system: e for e in cohort_abf}
    assert best_abf == (0.0,) * 43
    assert math.isclose(lb.ratio_score(by_abf["Fast"].hots_s, best_abf), 1.0, rel_tol=1e-12)
    assert math.isclose(
        lb.ratio_score(by_abf["A"].hots_s, best_abf),
        (SHIFT_S + 0.010) / (SHIFT_S + 0.0),
        rel_tol=1e-12,
    )
    assert math.isclose(
        lb.ratio_score(by_abf["B"].hots_s, best_abf),
        (SHIFT_S + 0.020) / (SHIFT_S + 0.0),
        rel_tol=1e-12,
    )


def test_complete_43_filtering_and_filter_disclosure_cli(tmp_path: Path) -> None:
    valid_43 = [[0.100, 0.010, 0.011] for _ in range(43)]
    short_42 = [[0.100, 0.010, 0.011] for _ in range(42)]

    records = [
        _make_record("ProdGood", valid_43, category="production", tuned="no"),
        _make_record("ExpGood", valid_43, category="experimental", tuned="no"),
        _make_record("Short42", short_42, category="production", tuned="no"),
        _make_record("TunedGood", valid_43, category="production", tuned="yes"),
        _make_record("OtherHw", valid_43, machine="c8g.4xlarge", category="production", tuned="no"),
    ]
    fixture_js = _write_leaderboard_js(tmp_path / "cohort.js", records)
    proc = _run_cli(
        fixture_js,
        ["--machine", "c6a.4xlarge", "--proxy-machine", "", "--top", "5"],
    )
    assert proc.returncode == 0, f"CLI failed:\n{proc.stderr}"
    out = proc.stdout

    all_cat = re.search(
        r"=== c6a\.4xlarge \| TUNED=NO \| ALL CATEGORIES.*?(?=\n=== )", out, re.S
    )
    prod_cat = re.search(
        r"=== c6a\.4xlarge \| TUNED=NO \| ELITE / PRODUCTION / CHALLENGER.*?(?=\n=== )",
        out,
        re.S,
    )
    tuned_sec = re.search(
        r"=== c6a\.4xlarge \| TUNED=YES \| ALL CATEGORIES.*?(?=\n=== |\Z)", out, re.S
    )
    assert all_cat is not None and prod_cat is not None and tuned_sec is not None

    assert "ProdGood" in all_cat.group(0) and "ExpGood" in all_cat.group(0)
    assert "TunedGood" not in all_cat.group(0) and "OtherHw" not in all_cat.group(0)

    assert "ProdGood" in prod_cat.group(0)
    assert "ExpGood" not in prod_cat.group(0)

    assert "TunedGood" in tuned_sec.group(0)
    assert "ProdGood" not in tuned_sec.group(0)

    # Incomplete 42-slot entry must be excluded and disclosed.
    assert "Short42" in out and re.search(r"exclud", out, re.I), (
        f"incomplete 42-slot entry Short42 must be disclosed as excluded:\n{out}"
    )
    ratio_all = re.search(
        r"Top \d+ ClickBench Ratio Score.*?(?=\n  Top \d+ Hot Query Sum)",
        all_cat.group(0),
        re.S,
    )
    assert ratio_all is not None and "Short42" not in ratio_all.group(0)


def test_same_host_local_baseline_comparison_cli(tmp_path: Path) -> None:
    cohort_records = [
        _make_record(
            "ClickHouse",
            [[0.100, 0.010, 0.010] for _ in range(43)],
            load_time=60.0,
            data_size=8 * 1024**3,
        ),
    ]
    fixture_js = _write_leaderboard_js(tmp_path / "live.js", cohort_records)

    wyrd_json = tmp_path / "wyrd.json"
    wyrd_rows = [*([[0.020, 0.0005, 0.0002]] * 42), [0.020, 0.012, 0.0]]
    wyrd_json.write_text(
        json.dumps(
            {
                "system": "Wyrd",
                "load_time": 50.0,
                "data_size": 7 * 1024**3,
                "result": wyrd_rows,
                "wyrd": {"server_vcpus": 16, "server_memory_gib": 32},
            }
        ),
        encoding="utf-8",
    )

    base_json = tmp_path / "local_ch.json"
    base_json.write_text(
        json.dumps(
            {
                "system": "ClickHouse-local",
                "load_time": 55.0,
                "data_size": 8 * 1024**3,
                "result": [[0.040, 0.0006, 0.0003] for _ in range(43)],
            }
        ),
        encoding="utf-8",
    )

    proc = _run_cli(
        fixture_js,
        [
            "--machine",
            "c6a.4xlarge",
            "--proxy-machine",
            "",
            "--compare",
            str(wyrd_json),
            "--local-baseline",
            str(base_json),
        ],
    )
    assert proc.returncode == 0, f"CLI failed:\nstdout:\n{proc.stdout}\nstderr:\n{proc.stderr}"
    out = proc.stdout

    # Wyrd raw hot sum (42 * 0.0002 + 0.0 = 0.0084 s) and raw hot geomean (0.0 ms, no 1-ms floor).
    wyrd_sum_match = re.search(r"Hot Sum:\s*(\d+\.\d+)\s*s", out)
    assert wyrd_sum_match is not None, f"missing Hot Sum in comparison:\n{out}"
    _assert_displayed_score_close(wyrd_sum_match.group(1), 42 * 0.0002)

    geo_match = re.search(r"Hot Geomean:\s*(\d+\.\d+)\s*ms", out)
    assert geo_match is not None, f"missing Hot Geomean in comparison:\n{out}"
    _assert_displayed_score_close(geo_match.group(1), 0.0)

    # Local baseline selects 3rd rep (0.0003 s < 0.0006 s) -> 0.3 ms raw hot geomean (no 1-ms floor).
    base_geo_match = re.search(r"Hot Geomean:\s*Wyrd\s+\d+\.\d+\s*ms\s+vs\s+(\d+\.\d+)\s*ms", out)
    assert base_geo_match is not None, f"missing baseline Hot Geomean in comparison:\n{out}"
    _assert_displayed_score_close(base_geo_match.group(1), 0.3)

    # Shifted ratio vs cohort (42 slots at 0.0002 s, 1 slot at 0.0 s, cohort best 0.010 s).
    expected_wyrd_ratio = math.exp(
        (
            42 * math.log((SHIFT_S + 0.0002) / (SHIFT_S + 0.010))
            + math.log((SHIFT_S + 0.0) / (SHIFT_S + 0.010))
        )
        / 43.0
    )
    ratio_match = re.search(r"Ratio vs c6a\.4xlarge cohort best:\s*(\d+\.\d+)x", out)
    assert ratio_match is not None, f"missing cohort ratio in comparison:\n{out}"
    _assert_displayed_score_close(ratio_match.group(1), expected_wyrd_ratio)

    # Same-host baseline section present and cross-host scaling disclosed as projection.
    assert "Apples-to-Apples vs Local Baseline" in out
    assert "Queries Won: 43/43" in out
    assert re.search(r"projection", out, re.I), (
        f"CLI must disclose cross-host scaling is a projection:\n{out}"
    )

    # Without --local-baseline, CLI still succeeds and explicitly discloses unavailability.
    proc_no_base = _run_cli(
        fixture_js,
        [
            "--machine",
            "c6a.4xlarge",
            "--proxy-machine",
            "",
            "--compare",
            str(wyrd_json),
        ],
    )
    assert proc_no_base.returncode == 0, f"CLI failed without baseline:\n{proc_no_base.stderr}"
    assert re.search(
        r"(same-host|local)\s+baseline[^\n]*(not provided|not supplied|unavailable|none)",
        proc_no_base.stdout,
        re.I,
    ), f"CLI must explicitly disclose same-host local baseline unavailability:\n{proc_no_base.stdout}"
