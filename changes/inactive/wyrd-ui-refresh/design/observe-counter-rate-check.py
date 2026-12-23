"""Compare candidate DataFusion SQL with the pinned OpenObserve rate function."""

import argparse
import json
import math
import re
import subprocess
import tempfile
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from pathlib import Path


@dataclass(frozen=True)
class Point:
    second: float
    value: int | float
    start: float = -1000
    series: int = 0


@dataclass(frozen=True)
class Case:
    name: str
    points: tuple[Point, ...]
    differs_from_openobserve: bool = False


BASE = datetime(2026, 11, 27, tzinfo=timezone.utc)
EVALUATIONS = (60, 120, 180)
WINDOW_SECONDS = 60
CASES = (
    Case("steady", (Point(0, 100), Point(30, 160), Point(60, 220))),
    Case("reset", (Point(0, 100), Point(30, 10), Point(60, 40))),
    Case("multiple_resets", (Point(0, 100), Point(15, 10), Point(30, 30), Point(45, 5), Point(60, 20))),
    Case("jitter", (Point(5, 100.0), Point(29, 148.0), Point(58, 206.0))),
    Case("fractional_seconds", (Point(10.125, 100.0), Point(40.875, 161.5))),
    Case("single_point", (Point(30, 100),)),
    Case("no_points", ()),
    Case("sparse_end", (Point(50, 100), Point(55, 110))),
    Case("sparse_start", (Point(5, 100), Point(10, 110))),
    Case("zero_clamp", (Point(30, 0), Point(60, 60))),
    Case("near_zero_clamp", (Point(30, 2), Point(60, 62))),
    Case("threshold_exact", (Point(11, 100.0), Point(21, 110.0))),
    Case("threshold_inside", (Point(10.999, 100.0), Point(20.999, 110.0))),
    Case("constant", (Point(0, 100), Point(60, 100))),
    Case("inclusive_edges", (Point(-1, 900), Point(0, 100), Point(60, 220), Point(61, 999))),
    Case("rolling", (Point(0, 100), Point(45, 190), Point(90, 280), Point(135, 370), Point(180, 460))),
    Case("varying_rolling", tuple(Point(second, value) for second, value in ((0,100), (30,160), (60,280), (90,460), (120,700), (150,1000), (180,1360)))),
    Case("reset_before_sum", (
        Point(0, 100, series=0), Point(60, 10, series=0),
        Point(0, 100, series=1), Point(60, 300, series=1),
    )),
    Case("start_changed_above_previous", (Point(0, 100), Point(30, 150, start=20), Point(60, 180, start=20)), True),
    Case("integer_above_2pow53", (Point(0, 9007199254740992), Point(60, 9007199254740993)), True),
)


def timestamp(second: float) -> str:
    return (BASE + timedelta(seconds=second)).isoformat()


def sql_text(value: str) -> str:
    return "'" + value.replace("'", "''") + "'"


def run_query(repo: Path, server: str, sql: str, directory: Path, name: str) -> list[dict]:
    path = directory / (name + ".sql")
    path.write_text(sql)
    result = subprocess.run(
        [str(repo / "target/debug/wyrd"), "query", "--server", server, "--file", str(path)],
        check=True, text=True, capture_output=True,
    )
    rows = [json.loads(line) for line in result.stdout.splitlines() if line.strip()]
    if rows and rows[-1].get("outcome"):
        terminal = rows.pop()
        if terminal["outcome"] != "success":
            raise AssertionError(terminal)
    return rows


def candidate_fixture_sql(template: str, cases: tuple[Case, ...], window_seconds: int, selected_names: tuple[str, ...] | None = None, point_rows_sql: str | None = None) -> str:
    rows = []
    for case in cases:
        for point in case.points:
            integer = str(point.value) if isinstance(point.value, int) else "NULL"
            rows.append(
                "(" + ", ".join((
                    sql_text(f"{case.name}.{point.series}"), sql_text(case.name),
                    f"TIMESTAMP '{timestamp(point.second)}'", f"TIMESTAMP '{timestamp(point.start)}'",
                    f"CAST({integer} AS DECIMAL(38, 0))", f"CAST({point.value!r} AS DOUBLE)",
                )) + ")"
            )
    fixture = (
        "\n  SELECT * FROM (VALUES\n    " + ",\n    ".join(rows)
        + ") AS fixture(series_id, service_name, time_unix_nano, start_time_unix_nano, i, v)\n"
        # Oracle requires a declared Bifrost source. This empty, schema-checked
        # branch keeps the fixture read-only; no telemetry is appended.
        + "  UNION ALL SELECT encode(series_id, 'hex'), service_name, time_unix_nano, start_time_unix_nano,\n"
        + "    CAST(int_value AS DECIMAL(38, 0)), coalesce(CAST(int_value AS DOUBLE), double_value)\n"
        + "  FROM bifrost.metrics.points WHERE false\n"
    )
    if point_rows_sql is not None:
        fixture = "\n  " + point_rows_sql + "\n  UNION ALL SELECT encode(series_id, 'hex'), service_name, time_unix_nano, start_time_unix_nano, CAST(int_value AS DECIMAL(38, 0)), coalesce(CAST(int_value AS DOUBLE), double_value) FROM bifrost.metrics.points WHERE false\n"
    start = template.index("points AS (") + len("points AS (")
    end = template.index("),\nsamples AS", start)
    sql = template[:start] + fixture + template[end:]
    names = selected_names if selected_names is not None else tuple(case.name for case in cases)
    selected = "selected_services(service_name) AS (\n  VALUES " + ", ".join("(" + sql_text(name) + ")" for name in names) + "\n)"
    sql = sql.replace("selected_services(service_name) AS (\n  VALUES ($9::text), ($10::text)\n)", selected)
    params = {
        1: sql_text(timestamp(EVALUATIONS[0])), 2: sql_text(timestamp(EVALUATIONS[-1])),
        3: "'60 seconds'", 4: sql_text(f"{window_seconds} seconds"), 5: "'fixture'", 6: "'1'", 7: "NULL", 8: "NULL", 9: "NULL", 10: "NULL",
    }
    return re.sub(r"\$(\d+)\b", lambda match: params[int(match[1])], sql)


def openobserve_reference(openobserve: Path, directory: Path, cases: tuple[Case, ...], window_seconds: int) -> dict[tuple[str, int], float | None]:
    source = (openobserve / "src/config/src/meta/promql/value.rs").read_text()
    start = source.index("pub fn extrapolated_rate(")
    end = source.index("\npub fn labels_value", start)
    function = source[start:end]
    invocations = []
    for case in cases:
        for at in EVALUATIONS:
            for series in sorted({point.series for point in case.points} or {0}):
                samples = [point for point in case.points if point.series == series and at - window_seconds <= point.second <= at]
                literals = [
                    "Sample { timestamp: " + str(int(BASE.timestamp()) * 1_000_000 + round(point.second * 1_000_000))
                    + ", value: " + repr(float(point.value)) + " }" for point in samples
                ]
                label = f"{case.name}:{at}"
                evaluation = int((BASE + timedelta(seconds=at)).timestamp() * 1_000_000)
                invocations.append(
                    f'println!("{label} {{:?}}", extrapolated_rate(&[{", ".join(literals)}], {evaluation}, '
                    f'Duration::from_secs({window_seconds}), Duration::ZERO, ExtrapolationKind::Rate));'
                )
    rust = (
        "use std::time::Duration;\n"
        "pub struct Sample { timestamp: i64, value: f64 }\n"
        "pub enum ExtrapolationKind { Rate, Increase, Delta }\n"
        + function + "\nfn main() {\n" + "\n".join(invocations) + "\n}\n"
    )
    path = directory / "openobserve_rate.rs"
    path.write_text(rust)
    binary = directory / "openobserve_rate"
    subprocess.run(["rustc", "--edition=2024", str(path), "-o", str(binary)], check=True, capture_output=True, text=True)
    result = subprocess.run([str(binary)], check=True, capture_output=True, text=True)
    answers: dict[tuple[str, int], list[float]] = {}
    for line in result.stdout.splitlines():
        label, value = line.split(" ", 1)
        name, at = label.split(":")
        key = (name, int(at))
        answers.setdefault(key, [])
        if value != "None":
            answers[key].append(float(value.removeprefix("Some(").removesuffix(")")))
    return {key: sum(values) if values else None for key, values in answers.items()}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--openobserve", type=Path, required=True)
    parser.add_argument("--server", default="http://127.0.0.1:8080")
    args = parser.parse_args()
    design = Path(__file__).resolve().parent
    repo = design.parents[3]
    template = (design / "observe-counter-rate.sql").read_text()
    with tempfile.TemporaryDirectory(prefix="wyrd-counter-rate-") as temporary:
        directory = Path(temporary)
        slow_exports = (Case("sixty_second_exports", tuple(
            Point(second, 1000 + index * 120)
            for index, second in enumerate((-165, -105, -45, 15, 75, 135, 195))
        )),)
        checks = []
        for cases, window_seconds in ((CASES, WINDOW_SECONDS), (slow_exports, 240)):
            reference = openobserve_reference(args.openobserve, directory, cases, window_seconds)
            rows = run_query(repo, args.server, candidate_fixture_sql(template, cases, window_seconds), directory, "candidate")
            actual = {}
            for row in rows:
                at = int((datetime.fromisoformat(row["at"]).replace(tzinfo=timezone.utc) - BASE).total_seconds())
                actual[(row["service_name"], at)] = row["value"]
            for case in cases:
                for at in EVALUATIONS:
                    key = (case.name, at)
                    expected = reference[key]
                    received = actual.get(key)
                    if case.differs_from_openobserve and at == 60:
                        expected_wyrd = 3.0 if case.name == "start_changed_above_previous" else 1 / 60
                        if received is None or not math.isclose(received, expected_wyrd, rel_tol=1e-12, abs_tol=1e-12):
                            raise AssertionError((key, received, expected_wyrd))
                        if expected is not None and math.isclose(received, expected, rel_tol=1e-12, abs_tol=1e-12):
                            raise AssertionError((key, "expected documented Wyrd extension"))
                        checks.append({"case": case.name, "at": at, "window_seconds": window_seconds, "openobserve": expected, "wyrd": received, "result": "documented extension"})
                    else:
                        if expected is None:
                            if received is not None:
                                raise AssertionError((key, received, expected))
                        elif received is None or not math.isclose(received, expected, rel_tol=1e-12, abs_tol=1e-12):
                            raise AssertionError((key, received, expected))
                        checks.append({"case": case.name, "at": at, "window_seconds": window_seconds, "openobserve": expected, "wyrd": received, "result": "match"})
            for row in rows:
                if row["service_name"] == "varying_rolling":
                    if tuple(float(row[key]) for key in ("latest", "max", "mean")) != (11.0, 11.0, 7.0):
                        raise AssertionError(row)
            unexpected = set(actual) - set(reference)
            if unexpected:
                raise AssertionError(unexpected)
        group_template = (design / "observe-counter-rate-groups.sql").read_text()
        group_checks = []
        for size in (2, 50):
            groups = tuple(Case(f"group_{group:02d}", tuple(
                Point(index, 100 + group * index) for index in range(size)
            )) for group in range(50))
            point_rows_sql = (
                "SELECT concat('group_', lpad(CAST(g AS VARCHAR), 2, '0'), '.0') AS series_id, "
                "concat('group_', lpad(CAST(g AS VARCHAR), 2, '0')) AS service_name, "
                f"arrow_cast(CAST({int(BASE.timestamp()) * 1_000_000_000} AS BIGINT) + i * 1000000000, 'Timestamp(Nanosecond, None)') AS time_unix_nano, "
                f"TIMESTAMP '{timestamp(-1000)}' AS start_time_unix_nano, "
                "CAST(100 + g * i AS DECIMAL(38, 0)) AS i, CAST(100 + g * i AS DOUBLE) AS v "
                f"FROM (SELECT unnest(range(0, 50)) AS g) CROSS JOIN (SELECT unnest(range(0, {size})) AS i)"
            )
            selected_rows = run_query(repo, args.server, candidate_fixture_sql(group_template, groups, 60, point_rows_sql=point_rows_sql), directory, f"groups_{size}")
            expected_names = [f"group_{group:02d}" for group in range(49, 28, -1)]
            if [row["service_name"] for row in selected_rows] != expected_names:
                raise AssertionError(selected_rows)
            selected_names = tuple(row["service_name"] for row in selected_rows[:20])
            chart_rows = run_query(repo, args.server, candidate_fixture_sql(template, groups, 60, selected_names, point_rows_sql), directory, f"chart_{size}")
            if len(chart_rows) != 20 or {row["service_name"] for row in chart_rows} != set(selected_names):
                raise AssertionError(chart_rows)
            group_checks.append({"points_per_series": size, "available_groups": 50, "selection_rows": len(selected_rows), "plotted_groups": 20, "statements": 2})
        revision = subprocess.run(["git", "-C", str(args.openobserve), "rev-parse", "HEAD"], check=True, capture_output=True, text=True).stdout.strip()
        print(json.dumps({"openobserve_revision": revision, "checks": checks, "passed": len(checks), "group_checks": group_checks}, indent=2))


if __name__ == "__main__":
    main()
