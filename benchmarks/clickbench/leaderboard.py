#!/usr/bin/env python3
"""Deterministically fetch and summarize the live official ClickBench leaderboard.

Pulls https://benchmark.clickhouse.com/data.generated.js and reports exact
top-N leaders for ClickBench Ratio Score, Hot Query Sum, Hot Geomean, Load Time,
and Data Size on the requested machine type (default: c6a.4xlarge, plus the
16-physical-core c8g.4xlarge proxy), for both tuned=no and tuned=yes.

Supports side-by-side comparison against a local Wyrd ClickBench result.json
and an optional local apples-to-apples ClickHouse baseline JSON measured on the
same host.
"""

from __future__ import annotations

import argparse
import json
import math
import re
import sys
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from typing import Any

LEADERBOARD_URL = "https://benchmark.clickhouse.com/data.generated.js"
PROD_CATEGORIES = frozenset({"elite", "production", "challenger"})
MIN_QUERY_S = 0.001  # ClickBench floors each query at 1 ms for geomean / ratio.


@dataclass(frozen=True)
class Entry:
    system: str
    category: str
    tuned: str
    date: str
    machine: str
    hot_sum_s: float
    hot_geomean_ms: float
    cold_sum_s: float
    load_time_s: float | None
    data_size_bytes: int | None
    hots_s: tuple[float, ...]
    source: str


def fetch_leaderboard(url: str, timeout: int) -> list[dict[str, Any]]:
    req = urllib.request.Request(url, headers={"User-Agent": "wyrd-clickbench-leaderboard/1.0"})
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        text = resp.read().decode("utf-8", errors="replace")
    match = re.search(r"=\s*(\[.*\])\s*;?\s*$", text, re.S)
    if not match:
        raise RuntimeError(f"Could not locate JSON array in {url}")
    return json.loads(match.group(1))


def geomean_ms(hots_s: list[float] | tuple[float, ...]) -> float:
    return math.exp(sum(math.log(max(x, MIN_QUERY_S)) for x in hots_s) / len(hots_s)) * 1000.0


def best_per_query(entries: list[Entry]) -> tuple[float, ...]:
    return tuple(
        min(max(e.hots_s[i], MIN_QUERY_S) for e in entries)
        for i in range(43)
    )


def ratio_score(hots_s: list[float] | tuple[float, ...], best_q: tuple[float, ...]) -> float:
    return math.exp(
        sum(math.log(max(hots_s[i], MIN_QUERY_S) / best_q[i]) for i in range(43)) / 43.0
    )


def parse_entries(
    raw: list[dict[str, Any]],
    machine: str,
    tuned: str,
    categories: frozenset[str] | None = None,
) -> list[Entry]:
    machine_lc = machine.lower()
    entries: list[Entry] = []
    for d in raw:
        if d.get("cluster_size", 1) != 1:
            continue
        if machine_lc not in (d.get("machine") or "").lower():
            continue
        if str(d.get("tuned")).lower() != tuned:
            continue
        cat = str(d.get("category") or "").lower()
        if categories is not None and cat not in categories:
            continue
        res = d.get("result") or []
        if len(res) != 43:
            continue
        hots: list[float] = []
        colds: list[float] = []
        valid = True
        for row in res:
            if not isinstance(row, list) or len(row) < 3:
                valid = False
                break
            hot_vals = [float(x) for x in row[1:] if isinstance(x, (int, float)) and x > 0]
            if not hot_vals:
                valid = False
                break
            hots.append(min(hot_vals))
            cold_val = row[0]
            colds.append(float(cold_val) if isinstance(cold_val, (int, float)) and cold_val > 0 else hot_vals[0])
        if not valid:
            continue
        hot_sum = sum(hots)
        load_t = d.get("load_time")
        size_b = d.get("data_size")
        entries.append(
            Entry(
                system=str(d.get("system") or "?"),
                category=cat or "unknown",
                tuned=tuned,
                date=str(d.get("date") or "?"),
                machine=str(d.get("machine") or "?"),
                hot_sum_s=hot_sum,
                hot_geomean_ms=geomean_ms(hots),
                cold_sum_s=sum(colds),
                load_time_s=float(load_t) if isinstance(load_t, (int, float)) and load_t > 0 else None,
                data_size_bytes=int(size_b) if isinstance(size_b, (int, float)) and size_b > 0 else None,
                hots_s=tuple(hots),
                source=str(d.get("source") or ""),
            )
        )
    return entries


def top_unique(entries: list[Entry], key_fn: Any, n: int) -> list[Entry]:
    seen: set[str] = set()
    out: list[Entry] = []
    for entry in sorted(entries, key=lambda e: (key_fn(e), e.system, e.date)):
        if entry.system in seen:
            continue
        seen.add(entry.system)
        out.append(entry)
        if len(out) == n:
            break
    return out


def fmt_gib(nbytes: int | None) -> str:
    return f"{nbytes / (1024**3):6.2f} GiB" if nbytes else "     -    "


def fmt_load(secs: float | None) -> str:
    return f"{secs:6.1f} s" if secs is not None else "    -   "


def print_section(title: str, entries: list[Entry], top_n: int, min_load_s: float) -> None:
    print(f"\n=== {title} (n={len(entries)} valid 43/43 runs) ===")
    if not entries:
        print("  (no matching entries)")
        return

    best_q = best_per_query(entries)

    print(f"  Top {top_n} ClickBench Ratio Score (geomean vs cohort best per query):")
    for i, e in enumerate(top_unique(entries, lambda x: ratio_score(x.hots_s, best_q), top_n), 1):
        rs = ratio_score(e.hots_s, best_q)
        print(
            f"    #{i} {rs:5.2f}x  sum={e.hot_sum_s:6.2f} s  geo={e.hot_geomean_ms:5.1f} ms  "
            f"load={fmt_load(e.load_time_s)}  size={fmt_gib(e.data_size_bytes)}  "
            f"{e.system} [{e.category}, {e.date}]"
        )

    print(f"  Top {top_n} Hot Query Sum:")
    for i, e in enumerate(top_unique(entries, lambda x: x.hot_sum_s, top_n), 1):
        rs = ratio_score(e.hots_s, best_q)
        print(
            f"    #{i} {e.hot_sum_s:6.2f} s  geo={e.hot_geomean_ms:5.1f} ms  ratio={rs:4.2f}x  "
            f"load={fmt_load(e.load_time_s)}  size={fmt_gib(e.data_size_bytes)}  "
            f"{e.system} [{e.category}, {e.date}]"
        )

    print(f"  Top {top_n} Hot Geomean:")
    for i, e in enumerate(top_unique(entries, lambda x: x.hot_geomean_ms, top_n), 1):
        rs = ratio_score(e.hots_s, best_q)
        print(
            f"    #{i} {e.hot_geomean_ms:5.1f} ms  sum={e.hot_sum_s:6.2f} s  ratio={rs:4.2f}x  "
            f"load={fmt_load(e.load_time_s)}  size={fmt_gib(e.data_size_bytes)}  "
            f"{e.system} [{e.category}, {e.date}]"
        )

    with_load = [e for e in entries if e.load_time_s is not None and e.load_time_s >= min_load_s]
    print(f"  Top {top_n} Load Time (>= {min_load_s:g} s):")
    for i, e in enumerate(top_unique(with_load, lambda x: x.load_time_s, top_n), 1):
        print(
            f"    #{i} {fmt_load(e.load_time_s)}  sum={e.hot_sum_s:6.2f} s  "
            f"geo={e.hot_geomean_ms:5.1f} ms  size={fmt_gib(e.data_size_bytes)}  "
            f"{e.system} [{e.category}, {e.date}]"
        )

    with_size = [e for e in entries if e.data_size_bytes is not None]
    print(f"  Top {top_n} Data Size:")
    for i, e in enumerate(top_unique(with_size, lambda x: x.data_size_bytes, top_n), 1):
        print(
            f"    #{i} {fmt_gib(e.data_size_bytes)}  sum={e.hot_sum_s:6.2f} s  "
            f"geo={e.hot_geomean_ms:5.1f} ms  load={fmt_load(e.load_time_s)}  "
            f"{e.system} [{e.category}, {e.date}]"
        )


def parse_local_result(path: Path) -> dict[str, Any]:
    data = json.loads(path.read_text(encoding="utf-8"))
    res = data["result"]
    hots = [min(float(x) for x in r[1:] if x is not None) for r in res]
    colds = [float(r[0]) for r in res]
    load_s = float(data.get("load_time") or data.get("load_time_s") or 0.0)
    size_b = int(data.get("data_size") or data.get("active_parts_bytes") or 0)
    return {
        "system": str(data.get("system") or path.stem),
        "hots": hots,
        "colds": colds,
        "hot_sum_s": sum(hots),
        "hot_geomean_ms": geomean_ms(hots),
        "cold_sum_s": sum(colds),
        "load_time_s": load_s,
        "data_size_bytes": size_b,
        "wyrd": data.get("wyrd") or {},
    }


def print_comparison(
    local_path: Path,
    cohort: list[Entry],
    proxy_cohort: list[Entry],
    local_baseline_path: Path | None,
) -> None:
    wyrd = parse_local_result(local_path)
    hots = wyrd["hots"]
    wmeta = wyrd["wyrd"]
    print(
        f"\n=== Local Wyrd Result ({local_path}) ===\n"
        f"  Hot Sum: {wyrd['hot_sum_s']:.2f} s | Hot Geomean: {wyrd['hot_geomean_ms']:.1f} ms | "
        f"Cold Sum: {wyrd['cold_sum_s']:.2f} s | Load: {wyrd['load_time_s']:.2f} s | "
        f"Size: {fmt_gib(wyrd['data_size_bytes']).strip()} | "
        f"Pod: {wmeta.get('server_vcpus')}vCPU/{wmeta.get('server_memory_gib')}GiB"
    )

    if cohort:
        best_q = best_per_query(cohort)
        print(f"  Unscaled Ratio vs {cohort[0].machine} cohort best: {ratio_score(hots, best_q):.2f}x")
    if proxy_cohort:
        best_p = best_per_query(proxy_cohort)
        print(f"  Unscaled Ratio vs {proxy_cohort[0].machine} (16 physical cores) cohort best: {ratio_score(hots, best_p):.2f}x")

    if local_baseline_path:
        base = parse_local_result(local_baseline_path)
        bh = base["hots"]
        wins = sum(1 for w, b in zip(hots, bh) if w < b)
        print(
            f"\n=== Apples-to-Apples vs Local Baseline ({base['system']}, {local_baseline_path}) ===\n"
            f"  Hot Sum:     Wyrd {wyrd['hot_sum_s']:.2f} s vs {base['hot_sum_s']:.2f} s "
            f"({wyrd['hot_sum_s'] / base['hot_sum_s']:.2f}x, {wyrd['hot_sum_s'] - base['hot_sum_s']:+.2f} s)\n"
            f"  Hot Geomean: Wyrd {wyrd['hot_geomean_ms']:.1f} ms vs {base['hot_geomean_ms']:.1f} ms "
            f"({wyrd['hot_geomean_ms'] / base['hot_geomean_ms']:.2f}x)\n"
            f"  Data Size:   Wyrd {fmt_gib(wyrd['data_size_bytes']).strip()} vs {fmt_gib(base['data_size_bytes']).strip()} "
            f"({wyrd['data_size_bytes'] / max(base['data_size_bytes'], 1):.2f}x)\n"
            f"  Load Time:   Wyrd {wyrd['load_time_s']:.2f} s vs {base['load_time_s']:.2f} s\n"
            f"  Queries Won: {wins}/43"
        )
        # If ClickHouse is in the live cohort, show exact measured hardware scaling projection.
        ch_live = [e for e in cohort if e.system.lower() == "clickhouse"]
        if ch_live and "clickhouse" in base["system"].lower():
            ch_ref = min(ch_live, key=lambda e: e.hot_sum_s)
            sum_scale = ch_ref.hot_sum_s / base["hot_sum_s"]
            geo_scale = ch_ref.hot_geomean_ms / base["hot_geomean_ms"]
            print(
                f"  Measured Host Factor (vs ClickHouse on {ch_ref.machine}): "
                f"sum={sum_scale:.2f}x, geo={geo_scale:.2f}x\n"
                f"  Projected Wyrd on {ch_ref.machine}: "
                f"Hot Sum ~{wyrd['hot_sum_s'] * sum_scale:.2f} s | "
                f"Hot Geomean ~{wyrd['hot_geomean_ms'] * geo_scale:.1f} ms"
            )

        diffs = sorted(
            ((hots[i] - bh[i]) * 1000.0, i, hots[i] * 1000.0, bh[i] * 1000.0)
            for i in range(43)
        )
        print(f"\n  Top 10 Slowest Queries vs Local Baseline ({base['system']}):")
        print(f"    {'Query':<6} {'Wyrd(ms)':>9} {'Base(ms)':>9} {'Delta(ms)':>10} {'Ratio':>7}")
        for delta, qi, w_ms, b_ms in reversed(diffs[-10:]):
            print(f"    Q{qi:02d}    {w_ms:9.1f} {b_ms:9.1f} {delta:+10.1f} {w_ms / max(b_ms, 0.5):6.1f}x")

        ratios = sorted(
            (max(hots[i], MIN_QUERY_S) / max(bh[i], MIN_QUERY_S), i, hots[i] * 1000.0, bh[i] * 1000.0)
            for i in range(43)
        )
        print(f"\n  Top 10 Geomean Ratio Killers vs Local Baseline ({base['system']}):")
        print(f"    {'Query':<6} {'Wyrd(ms)':>9} {'Base(ms)':>9} {'Ratio':>7}")
        for r, qi, w_ms, b_ms in reversed(ratios[-10:]):
            print(f"    Q{qi:02d}    {w_ms:9.1f} {b_ms:9.1f} {r:6.1f}x")
        return

    if not cohort:
        return
    ref = top_unique(cohort, lambda x: x.hot_sum_s, 1)[0]
    diffs = sorted(
        ((hots[i] - ref.hots_s[i]) * 1000.0, i, hots[i] * 1000.0, ref.hots_s[i] * 1000.0)
        for i in range(43)
    )
    print(f"\n  Top 10 Slowest Queries vs #1 ({ref.system} on {ref.machine}, {ref.hot_sum_s:.2f} s):")
    print(f"    {'Query':<6} {'Wyrd(ms)':>9} {ref.system[:14]:>14} {'Delta(ms)':>10}")
    for delta, qi, w_ms, r_ms in reversed(diffs[-10:]):
        print(f"    Q{qi:02d}    {w_ms:9.1f} {r_ms:14.1f} {delta:+10.1f}")


def main() -> int:
    parser = argparse.ArgumentParser(description="Fetch live official ClickBench leaderboard metrics.")
    parser.add_argument("--machine", default="c6a.4xlarge", help="Primary machine filter (default: c6a.4xlarge)")
    parser.add_argument("--proxy-machine", default="c8g.4xlarge", help="16-physical-core proxy machine (default: c8g.4xlarge; empty to skip)")
    parser.add_argument("--top", type=int, default=3, help="Top N systems per metric (default: 3)")
    parser.add_argument("--min-load", type=float, default=10.0, help="Min load_time_s to exclude Parquet pass-throughs (default: 10)")
    parser.add_argument("--compare", type=Path, help="Optional local Wyrd result.json to compare")
    parser.add_argument("--local-baseline", type=Path, help="Optional same-host baseline result.json (e.g. local ClickHouse)")
    parser.add_argument("--timeout", type=int, default=20, help="HTTP timeout in seconds")
    args = parser.parse_args()

    raw = fetch_leaderboard(LEADERBOARD_URL, args.timeout)
    print(f"Source: {LEADERBOARD_URL} ({len(raw)} total records, machine={args.machine})")

    untuned_all = parse_entries(raw, args.machine, "no", None)
    untuned_prod = parse_entries(raw, args.machine, "no", PROD_CATEGORIES)
    tuned_all = parse_entries(raw, args.machine, "yes", None)

    print_section(f"{args.machine} | TUNED=NO | ALL CATEGORIES", untuned_all, args.top, args.min_load)
    print_section(f"{args.machine} | TUNED=NO | ELITE / PRODUCTION / CHALLENGER", untuned_prod, args.top, args.min_load)
    print_section(f"{args.machine} | TUNED=YES | ALL CATEGORIES", tuned_all, args.top, args.min_load)

    proxy_all: list[Entry] = []
    if args.proxy_machine and args.proxy_machine.lower() != args.machine.lower():
        proxy_all = parse_entries(raw, args.proxy_machine, "no", None)
        print_section(f"{args.proxy_machine} (16-PHYSICAL-CORE PROXY) | TUNED=NO | ALL CATEGORIES", proxy_all, args.top, args.min_load)

    if args.compare:
        print_comparison(args.compare, untuned_all, proxy_all, args.local_baseline)
    return 0


if __name__ == "__main__":
    sys.exit(main())
