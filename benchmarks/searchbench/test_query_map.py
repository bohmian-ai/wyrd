"""Check the offline SearchBench mapping independently of Oracle and the timing harness."""

import json
from pathlib import Path

import pytest

SOURCE = "4d41ae7cce022b42242a8d3acf25bb1efd581961b4697caee79d737f77a9ee33"
START_NS = 1_758_585_600_000_000_000
MINUTE_NS = 60_000_000_000

# Independent semantic labels for repeated predicates in the pinned adapter.
# Each tuple gives the lexical expression, one match and one near miss.
CASES = {
    1: (["has_token", "error"], "ERROR", "errors"),
    2: (["has_token", "payment"], "payment", "prepayment"),
    3: (["has_all_tokens", "failed", "order"], "order failed", "failed"),
    4: (
        ["has_all_tokens", "failed", "charge", "card", "cache"],
        "card cache charge failed",
        "card charge failed",
    ),
    5: (
        [
            "has_all_tokens",
            "failed",
            "send",
            "order",
            "confirmation",
            "email",
            "service",
            "expected",
            "post",
        ],
        "failed send order confirmation email service expected post",
        "failed send order confirmation email service expected",
    ),
    6: (["has_any_tokens", "error", "failed"], "failed", "fails"),
    7: (["has_any_tokens", "connection", "request", "conversion", "post"], "post", "posted"),
    8: (
        [
            "has_any_tokens",
            "payment",
            "exception",
            "refused",
            "send",
            "confirmation",
            "email",
            "expected",
            "deadline",
        ],
        "deadline",
        "deadlines",
    ),
    9: (
        ["has_any_tokens", 2, "error", "failed", "charge", "cache"],
        "cache charge",
        "charge charge",
    ),
    10: (["match_phrase", "place order"], "place_order", "order place"),
    11: (["match_phrase", "failed to place order"], "failed to place order", "failed place order"),
    12: (
        ["match_phrase", "post to email service expected 200 got 500"],
        "post to email service expected 200 got 500",
        "post to email service expected 500 got 200",
    ),
    13: (["match_proximity", "failed order", 0, 2], "failed a b order", "failed a b c order"),
    16: (["token_regex", "charg.*"], "charge", "recharge"),
    17: (["token_regex", "ord.*"], "order", "disorder"),
    18: (["token_regex", "conn.*"], "connection", "disconnection"),
    19: (["token_regex", "c.che"], "cache", "couche"),
    20: (["token_prefix", "conn"], "connect", "disconnect"),
    21: (["token_prefix", "charg"], "charge", "recharge"),
    22: (["token_fuzzy", "connection", 1], "konnection", "kxnnection"),
    23: (["token_fuzzy", "connection", 2], "kxnnection", "kxxnection"),
    25: (["token_like", "conn%"], "conn", "disconnect"),
    26: (["token_like", "%tion"], "action", "actions"),
    27: (["token_like", "%nnec%"], "connect", "convert"),
    31: (["has_token", "failed"], "failed", "failure"),
    33: (["has_token", "charge"], "charge", "charges"),
    34: (["has_token", "connection"], "connection", "connections"),
    64: (["has_any_tokens", "error", "failed", "charge"], "charge", "cache"),
    75: (["has_any_tokens", "connection", "request", "conversion"], "request", "post"),
    89: (["has_any_tokens", "connection", "request"], "connection", "conversion"),
    90: (["has_all_tokens", "charge", "request"], "request charge", "request"),
    91: (["has_token", "order"], "order", "ordering"),
}
CASES.update(
    {
        14: (["or", CASES[11][0], CASES[33][0]], "charge", "failed"),
        15: (["and", CASES[11][0], CASES[33][0]], "failed to place order charge", "charge"),
        24: (["and", CASES[23][0], CASES[20][0]], "kxnnection connor", "kxxnection connor"),
        28: (["and", CASES[1][0], ["not", ["has_token", "cache"]]], "error", "error cache"),
        29: (["and", CASES[6][0], ["not", CASES[33][0]]], "failed", "failed charge"),
    }
)
RECENT = [3, 64, 1, 11, 33, None, 16, 75]
PREDICATES = [
    *range(1, 30),
    1,
    31,
    8,
    33,
    34,
    2,
    *range(3, 13),
    18,
    21,
    22,
    23,
    25,
    14,
    28,
    33,
    6,
    33,
    3,
    6,
    16,
    22,
    6,
    1,
    3,
    11,
    64,
    1,
    31,
    6,
    *RECENT,
    *RECENT,
    31,
    6,
    11,
    16,
    3,
    89,
    90,
    91,
    21,
]


def _check_operand(value: object) -> None:
    if isinstance(value, list):
        for item in value:
            _check_operand(item)
    elif value is not None and not isinstance(value, str):
        assert type(value) is int, "expected JSON integer"


def _check_rows(rows: list[dict]) -> None:
    assert len(rows) == len(PREDICATES) == 92
    by_id = {row["id"]: row for row in rows}
    assert set(by_id) == {f"Q{i:02}" for i in range(1, 93)}
    for i, predicate in enumerate(PREDICATES, 1):
        row = by_id[f"Q{i:02}"]
        for field in ("predicate", "min_severity", "window_ns", "limit"):
            _check_operand(row[field])
        assert row["predicate"] == (CASES[predicate][0] if predicate else None), row["id"]
        recent = 68 <= i <= 83
        key = i - 8 if 76 <= i <= 83 else i
        service = {
            31: "frontend",
            53: "payment",
            66: "frontend",
            68: "checkout",
            72: "payment",
            73: "cart",
            84: "frontend",
        }.get(key)
        assert row["service"] == service
        assert row["min_severity"] == (13 if key == 69 else None)
        minutes = 360 if key in (30, 31, 32, 53, 70, 71, 74) else 30 if recent else None
        assert row["window_ns"] == ([START_NS, START_NS + minutes * MINUTE_NS] if minutes else None)
        ranked = 33 <= i <= 53
        top_groups = i in (57, 58, 59, 67)
        assert row["limit"] == (100 if ranked or recent else 20 if top_groups else None)
        assert row["order"] == (
            "score_desc"
            if ranked
            else "time_desc"
            if 68 <= i <= 75
            else "count_desc"
            if top_groups or i in (54, 55, 66)
            else "minute_asc"
            if 61 <= i <= 64
            else None
        )
        if i >= 84:
            witness = [
                "payment",
                "payment",
                "payment",
                "frontend",
                "cart",
                "frontend",
                "frontend",
                "payment",
                "frontend",
            ][i - 84]
            assert row["witness_service"] == witness
        else:
            assert row["witness_service"] is None
        projection = (
            "count"
            if i <= 32
            else "ranked"
            if ranked
            else "severity_count"
            if i in (54, 55, 56, 66)
            else "scope_count"
            if 57 <= i <= 60
            else "minute_count"
            if 61 <= i <= 65
            else "severity_scope_count"
            if i == 67
            else "records"
            if recent
            else "distinct_trace_count"
        )
        assert row["projection"] == projection
        assert row["compare"] == (
            "ranked_ties"
            if ranked
            else "latest_ties"
            if 68 <= i <= 75
            else "eligible_multiset"
            if 76 <= i <= 83
            else "group_ties"
            if top_groups
            else "exact"
        )


def test_searchbench_query_map() -> None:
    path = Path(__file__).with_name("queries.json")
    assert path.is_file(), "missing SearchBench mapping artifact"
    mapping = json.loads(path.read_text(encoding="utf-8"))
    assert mapping["source_sha256"] == SOURCE
    _check_rows(mapping["queries"])


def test_incomplete_mapping_is_rejected() -> None:
    with pytest.raises(AssertionError):
        _check_rows([])


def test_coerced_operands_are_rejected() -> None:
    for expected, invalid in (
        (CASES[13][0], '["match_proximity", "failed order", false, 2]'),
        ([START_NS, START_NS + 30 * MINUTE_NS], "[1758585600000000001.0, 1758587399999999999.0]"),
    ):
        _check_operand(expected)
        actual = json.loads(invalid)
        assert actual == expected
        with pytest.raises(AssertionError, match="expected JSON integer"):
            _check_operand(actual)
