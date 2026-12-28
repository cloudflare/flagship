"""Local evaluation engine — shared vectors and Python/JS parity helpers."""

from __future__ import annotations

import json
import math
from pathlib import Path
from typing import Any

import pytest

from flagship._evaluate import (
    FlagConfigError,
    _parse_iso_ms,
    evaluate_flag,
    js_number,
    js_str,
    murmurhash3,
)

_CASES_PATH = Path(__file__).resolve().parents[3] / "spec" / "local-evaluation" / "cases.json"
_SUITE = json.loads(_CASES_PATH.read_text(encoding="utf-8"))


# --- js_str / js_number parity ----------------------------------------------


@pytest.mark.parametrize(
    ("value", "expected"),
    [
        (True, "true"),
        (False, "false"),
        (1, "1"),
        (0, "0"),
        (-0.0, "0"),
        (0.0, "0"),
        (1.0, "1"),
        (1.5, "1.5"),
        (1e21, "1e+21"),
        (1e-7, "1e-7"),
        (1e-6, "0.000001"),
        (1e20, "100000000000000000000"),
        (float("inf"), "Infinity"),
        (float("-inf"), "-Infinity"),
        (float("nan"), "NaN"),
        ("hello", "hello"),
    ],
)
def test_js_str(value: object, expected: str) -> None:
    assert js_str(value) == expected


@pytest.mark.parametrize(
    ("value", "expected"),
    [
        (True, 1.0),
        (False, 0.0),
        (42, 42.0),
        (1.5, 1.5),
        ("", float("nan")),
        ("   ", float("nan")),
        ("\t\n", float("nan")),
        ("0x10", 16.0),
        ("0o10", 8.0),
        ("0b10", 2.0),
        ("Infinity", float("inf")),
        ("-Infinity", float("-inf")),
        ("inf", float("nan")),
        ("nan", float("nan")),
        ("1_000", float("nan")),
        ("  42  ", 42.0),
        ("not-a-number", float("nan")),
    ],
)
def test_js_number(value: object, expected: float) -> None:
    got = js_number(value)
    if math.isnan(expected):
        assert math.isnan(got)
    else:
        assert got == expected


def test_js_str_bool_not_int() -> None:
    """bool is a subclass of int — must not stringify as '1'/'0'."""
    assert js_str(True) == "true"
    assert js_str(False) == "false"
    # equals via js_str forms: True != 1
    assert js_str(True) != js_str(1)


def test_murmur_lone_surrogate() -> None:
    """Lone surrogates must hash as U+FFFD bytes (EF BF BD), matching TextEncoder."""
    lone = "\ud800"
    # TextEncoder encodes lone surrogates as the replacement character.
    expected = murmurhash3("\ufffd", 0)
    assert murmurhash3(lone, 0) == expected


# --- shared vectors ---------------------------------------------------------


@pytest.mark.parametrize(
    "case",
    _SUITE["cases"],
    ids=[c["name"] for c in _SUITE["cases"]],
)
def test_shared_vector(case: dict) -> None:  # type: ignore[type-arg]
    flag_def = case["definitions"]["flags"][case["flagKey"]]
    expected = case["expected"]

    if "error" in expected:
        with pytest.raises(FlagConfigError):
            evaluate_flag(flag_def, case["context"], case["accountId"], now=case.get("now"))
        return

    if "reasonOneOf" in expected:
        result = evaluate_flag(flag_def, case["context"], case["accountId"], now=case.get("now"))
        assert result["reason"] in expected["reasonOneOf"]
        return

    result = evaluate_flag(flag_def, case["context"], case["accountId"], now=case.get("now"))
    assert result["value"] == expected["value"]
    assert result["variant"] == expected["variant"]
    assert result["reason"] == expected["reason"]


@pytest.mark.parametrize(
    "case",
    _SUITE["murmur"],
    ids=[m["name"] for m in _SUITE["murmur"]],
)
def test_murmur_vectors(case: dict) -> None:  # type: ignore[type-arg]
    assert murmurhash3(case["input"], case["seed"]) == case["expected"]


def test_orders_infinity_via_js_number() -> None:
    flag_def = {
        "key": "inf",
        "enabled": True,
        "default_variation": "none",
        "variations": {"none": "none", "hit": "hit"},
        "rules": [
            {
                "conditions": [{"attribute": "v", "operator": "greater_than", "value": 1}],
                "serve_variation": "hit",
            }
        ],
    }
    result = evaluate_flag(flag_def, {"v": float("inf")}, "acct")
    assert result["reason"] == "TARGETING_MATCH"
    assert result["value"] == "hit"


def test_iso_date_accepts_any_fractional_second_length() -> None:
    """Date.parse accepts any number of fractional digits, not only 3 or 6.

    Go's RFC3339Nano trims trailing zeros (``.5Z``) and keeps nanoseconds
    (``.123456789Z``); these must still compare as dates on every supported
    Python version.
    """
    assert _parse_iso_ms("2024-06-01T12:00:00.5Z") == 1717243200500.0
    assert _parse_iso_ms("2024-06-01T12:00:00.25+02:00") == 1717236000250.0
    assert _parse_iso_ms("2024-06-01T12:00:00.12345Z") == 1717243200123.0
    assert _parse_iso_ms("2024-06-01T12:00:00.123456789Z") == 1717243200123.0

    flag_def = {
        "key": "iso",
        "enabled": True,
        "default_variation": "none",
        "variations": {"none": "none", "hit": "hit"},
        "rules": [
            {
                "conditions": [{"attribute": "seen", "operator": "greater_than", "value": "2024-01-01T00:00:00.5Z"}],
                "serve_variation": "hit",
            }
        ],
    }
    for seen in ("2024-06-01T12:00:00.5Z", "2024-06-01T12:00:00.1234567Z", "2024-06-01T12:00:00.123456789Z"):
        result = evaluate_flag(flag_def, {"seen": seen}, "acct")
        assert result["reason"] == "TARGETING_MATCH", seen


def test_iso_date_truncates_fractional_seconds_like_date_parse() -> None:
    """Date.parse keeps only 3 fractional digits (truncate, not round).

    Without flooring, Python's microsecond-preserving parse would treat
    ``.1236789Z`` as greater than ``.123Z``, diverging from the server.
    """
    assert _parse_iso_ms("2023-01-01T00:00:00.1236789Z") == _parse_iso_ms("2023-01-01T00:00:00.123Z")
    assert _parse_iso_ms("2023-01-01T00:00:00.123999Z") == _parse_iso_ms("2023-01-01T00:00:00.123Z")
    assert _parse_iso_ms("2023-01-01T00:00:00.1234Z") == _parse_iso_ms("2023-01-01T00:00:00.123Z")
    # Fewer than 3 digits still pad as Date.parse does (via the parsed value).
    assert _parse_iso_ms("2023-01-01T00:00:00.12Z") == 1672531200120.0

    flag_def = {
        "key": "iso",
        "enabled": True,
        "default_variation": "none",
        "variations": {"none": "none", "hit": "hit"},
        "rules": [
            {
                "conditions": [
                    {
                        "attribute": "t",
                        "operator": "greater_than",
                        "value": "2023-01-01T00:00:00.123Z",
                    }
                ],
                "serve_variation": "hit",
            }
        ],
    }
    # Sub-ms extra digits must NOT make the attribute greater than the target.
    result = evaluate_flag(flag_def, {"t": "2023-01-01T00:00:00.1236789Z"}, "acct")
    assert result["reason"] == "DEFAULT"
    assert result["value"] == "none"

    # A true later millisecond still matches.
    result = evaluate_flag(flag_def, {"t": "2023-01-01T00:00:00.124Z"}, "acct")
    assert result["reason"] == "TARGETING_MATCH"
    assert result["value"] == "hit"


# --- condition-level case_sensitive -----------------------------------------


def _cond(
    attribute: str, operator: str, value: object, case_sensitive: object = None, *, set_flag: bool = False
) -> dict[str, Any]:
    condition: dict[str, Any] = {"attribute": attribute, "operator": operator, "value": value}
    if set_flag:
        condition["case_sensitive"] = case_sensitive
    return condition


def _flag(conditions: list[dict[str, Any]], **rule_extra: Any) -> dict[str, Any]:
    rule: dict[str, Any] = {"conditions": conditions, "serve_variation": "hit", **rule_extra}
    return {
        "key": "f",
        "enabled": True,
        "default_variation": "miss",
        "variations": {"hit": "hit", "miss": "miss"},
        "rules": [rule],
    }


def _variant(flag: dict[str, Any], context: dict[str, Any]) -> str:
    return evaluate_flag(flag, context, "acct")["variant"]


def _single(operator: str, target: object, **kwargs: Any) -> dict[str, Any]:
    return _flag([_cond("v", operator, target, **kwargs)])


@pytest.mark.parametrize(
    ("operator", "target", "hit_value", "miss_value"),
    [
        ("equals", "Pro", "pro", "free"),
        ("not_equals", "Pro", "free", "PRO"),
        ("contains", "Pro", "super-PRO-plan", "free"),
        ("starts_with", "Pro", "PROfessional", "free"),
        ("ends_with", "Pro", "super-PRO", "free"),
        ("in", ["Pro", "Team"], "TEAM", "free"),
        ("not_in", ["Pro", "Team"], "free", "TEAM"),
        ("has", "Pro", ["free", "PRO"], ["free"]),
        ("not_has", "Pro", ["free"], ["free", "PRO"]),
    ],
)
def test_case_sensitive_false_operators_in_nested_group(
    operator: str, target: object, hit_value: object, miss_value: object
) -> None:
    condition = {
        "logical_operator": "AND",
        "clauses": [
            {
                "logical_operator": "OR",
                "clauses": [
                    _cond("plan", operator, target, False, set_flag=True),
                    _cond("never", "equals", "x"),
                ],
            },
            _cond("region", "equals", "EU"),
        ],
    }
    flag = _flag([condition])
    assert _variant(flag, {"plan": hit_value, "region": "EU"}) == "hit"
    assert _variant(flag, {"plan": miss_value, "region": "EU"}) == "miss"
    # The sibling clause in the same AND group stays case-sensitive.
    assert _variant(flag, {"plan": hit_value, "region": "eu"}) == "miss"


@pytest.mark.parametrize("malformed", [0, 1, None, "false", "False", [], {}, 0.0])
def test_non_boolean_case_sensitive_stays_case_sensitive(malformed: object) -> None:
    """Only the boolean ``False`` opts out; ``0`` and other non-booleans must not."""
    assert _variant(_single("equals", "Pro", case_sensitive=malformed, set_flag=True), {"v": "pro"}) == "miss"
    assert _variant(_single("not_equals", "Pro", case_sensitive=malformed, set_flag=True), {"v": "pro"}) == "hit"


def test_case_sensitive_false_matches_case_insensitively() -> None:
    assert _variant(_single("equals", "Pro", case_sensitive=False, set_flag=True), {"v": "pro"}) == "hit"
    assert _variant(_single("equals", "Pro", case_sensitive=True, set_flag=True), {"v": "pro"}) == "miss"
    assert _variant(_single("equals", "Pro"), {"v": "pro"}) == "miss"


def test_rule_level_case_sensitive_is_ignored() -> None:
    for rule_level in (False, True):
        flag = _flag([_cond("v", "equals", "Pro")], case_sensitive=rule_level)
        assert _variant(flag, {"v": "pro"}) == "miss"
    # A condition-level value is still honoured even when the rule says otherwise.
    flag = _flag([_cond("v", "equals", "Pro", False, set_flag=True)], case_sensitive=True)
    assert _variant(flag, {"v": "pro"}) == "hit"


def test_case_sensitive_is_per_condition_within_a_rule() -> None:
    flag = _flag(
        [
            _cond("plan", "equals", "Pro", False, set_flag=True),
            _cond("country", "equals", "US"),
        ]
    )
    assert _variant(flag, {"plan": "PRO", "country": "US"}) == "hit"
    assert _variant(flag, {"plan": "PRO", "country": "us"}) == "miss"
    assert _variant(flag, {"plan": "pro", "country": "US"}) == "hit"


def test_logical_group_case_sensitive_is_not_honoured() -> None:
    group = {"logical_operator": "OR", "case_sensitive": False, "clauses": [_cond("v", "equals", "Pro")]}
    assert _variant(_flag([group]), {"v": "PRO"}) == "miss"


def test_case_sensitive_false_compares_numbers_and_booleans_exactly() -> None:
    def hit(operator: str, target: object, value: object) -> bool:
        flag = _single(operator, target, case_sensitive=False, set_flag=True)
        return _variant(flag, {"v": value}) == "hit"

    assert not hit("equals", "TRUE", True)
    assert not hit("equals", True, "TRUE")
    assert hit("equals", True, True)
    assert not hit("equals", "1E+21", 1e21)
    assert hit("equals", "1e+21", 1e21)
    assert hit("not_equals", "TRUE", True)
    assert not hit("in", ["TRUE"], True)
    assert not hit("in", [True], "TRUE")
    assert not hit("in", [True, "x"], "TRUE")
    assert not hit("has", True, ["TRUE"])
    assert not hit("has", "TRUE", [True])
    # Non-string elements still compare exactly alongside case-insensitive string elements.
    assert hit("in", [1, "Pro"], "PRO")
    assert hit("in", [1, "Pro"], 1)
    assert hit("in", [1, "Pro"], "1")
    assert hit("has", "a", [1, "A"])


def test_case_sensitive_false_skips_null_and_non_scalar_entries() -> None:
    flag = _single("in", [None, "x"], case_sensitive=False, set_flag=True)
    assert _variant(flag, {"v": "NULL"}) == "miss"
    assert _variant(flag, {"v": "X"}) == "hit"
    flag = _single("has", "a", case_sensitive=False, set_flag=True)
    assert _variant(flag, {"v": [["A"], {"k": "A"}]}) == "miss"
    assert _variant(flag, {"v": [["A"], "A"]}) == "hit"


def test_ordering_operators_ignore_case_sensitive() -> None:
    cases = [
        ("greater_than", 5, 10),
        ("less_than", 5, 1),
        ("greater_than_or_equals", 5, 5),
        ("less_than_or_equals", 5, 5),
        ("greater_than", "a", "B"),
        ("greater_than", "b", "a"),
    ]
    for operator, target, value in cases:
        with_flag = _variant(_single(operator, target, case_sensitive=False, set_flag=True), {"v": value})
        assert with_flag == _variant(_single(operator, target), {"v": value})


def test_case_sensitive_does_not_change_rollout_bucketing() -> None:
    rollout = {"percentage": 50, "attribute": "user"}
    insensitive = _flag([_cond("tier", "equals", "a", False, set_flag=True)], rollout=rollout)
    sensitive = _flag([_cond("tier", "equals", "a")], rollout=rollout)
    variants = set()
    for i in range(50):
        context = {"tier": "a", "user": f"User-{i}-ABC"}
        result = _variant(insensitive, context)
        assert result == _variant(sensitive, context)
        variants.add(result)
    assert variants == {"hit", "miss"}


def test_case_sensitive_false_does_not_case_fold() -> None:
    strasse = _single("equals", "STRASSE", case_sensitive=False, set_flag=True)
    assert _variant(strasse, {"v": "straße"}) == "miss"
    umlaut = _single("equals", "ÄBC", case_sensitive=False, set_flag=True)
    assert _variant(umlaut, {"v": "äbc"}) == "hit"
