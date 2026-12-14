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
            evaluate_flag(flag_def, case["context"], case["accountId"])
        return

    if "reasonOneOf" in expected:
        result = evaluate_flag(flag_def, case["context"], case["accountId"])
        assert result["reason"] in expected["reasonOneOf"]
        return

    result = evaluate_flag(flag_def, case["context"], case["accountId"])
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


# --- rule-level case_sensitive ----------------------------------------------

_UNSET = object()


def _case_flag(condition: dict[str, Any], case_sensitive: object = _UNSET) -> dict[str, Any]:
    rule: dict[str, Any] = {"conditions": [condition], "serve_variation": "hit"}
    if case_sensitive is not _UNSET:
        rule["case_sensitive"] = case_sensitive
    return {
        "key": "f",
        "enabled": True,
        "default_variation": "miss",
        "variations": {"hit": "hit", "miss": "miss"},
        "rules": [rule],
    }


def _variant(flag: dict[str, Any], context: dict[str, Any]) -> str:
    return evaluate_flag(flag, context, "acct")["variant"]


def _plan_equals_pro() -> dict[str, Any]:
    return {"attribute": "plan", "operator": "equals", "value": "Pro"}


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
                    {"attribute": "plan", "operator": operator, "value": target},
                    {"attribute": "never", "operator": "equals", "value": "x"},
                ],
            },
            {"attribute": "region", "operator": "equals", "value": "EU"},
        ],
    }
    flag = _case_flag(condition, False)
    assert _variant(flag, {"plan": hit_value, "region": "EU"}) == "hit"
    assert _variant(flag, {"plan": miss_value, "region": "EU"}) == "miss"


@pytest.mark.parametrize("malformed", [0, 1, None, "false", "False", [], {}, 0.0])
def test_non_boolean_case_sensitive_stays_case_sensitive(malformed: object) -> None:
    """Only the boolean ``False`` opts out; ``0`` and other non-booleans must not."""
    assert _variant(_case_flag(_plan_equals_pro(), malformed), {"plan": "pro"}) == "miss"
    not_equals = {"attribute": "plan", "operator": "not_equals", "value": "Pro"}
    assert _variant(_case_flag(not_equals, malformed), {"plan": "pro"}) == "hit"


def test_case_sensitive_false_matches_case_insensitively() -> None:
    condition = _plan_equals_pro()
    assert _variant(_case_flag(condition, False), {"plan": "pro"}) == "hit"
    assert _variant(_case_flag(condition, True), {"plan": "pro"}) == "miss"
    assert _variant(_case_flag(condition), {"plan": "pro"}) == "miss"


def test_case_sensitive_false_does_not_case_fold() -> None:
    strasse = {"attribute": "plan", "operator": "equals", "value": "STRASSE"}
    assert _variant(_case_flag(strasse, False), {"plan": "straße"}) == "miss"
    umlaut = {"attribute": "plan", "operator": "equals", "value": "ÄBC"}
    assert _variant(_case_flag(umlaut, False), {"plan": "äbc"}) == "hit"
