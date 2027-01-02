from datetime import datetime, timezone
from enum import Enum, IntEnum

import pytest
from openfeature.evaluation_context import EvaluationContext
from openfeature.exception import InvalidContextError

from flagship.context import context_to_query_params, normalize_context


def test_primitives_are_serialised() -> None:
    ctx = EvaluationContext(
        targeting_key="u1",
        attributes={
            "name": "alice",
            "age": 30,
            "score": 1.5,
            "premium": True,
            "trial": False,
        },
    )
    params = context_to_query_params(ctx)
    assert params == {
        "targetingKey": "u1",
        "name": "alice",
        "age": "30",
        "score": "1.5",
        "premium": "true",
        "trial": "false",
    }


@pytest.mark.parametrize(
    ("value", "expected"),
    [
        (10.0, "10"),
        (-3.0, "-3"),
        (-0.0, "0"),
        (1.5, "1.5"),
        (1e16, "10000000000000000"),
        (1e21, "1e+21"),
        (1e-5, "0.00001"),
        (1e-7, "1e-7"),
    ],
)
def test_floats_use_javascript_formatting_in_queries(value: float, expected: str) -> None:
    ctx = EvaluationContext(attributes={"score": value})
    assert context_to_query_params(ctx) == {"score": expected}


class _Plan(str, Enum):
    PRO = "pro"


class _Level(IntEnum):
    GOLD = 3


class _Tier(int, Enum):
    TOP = 1


class _Score(float):
    def __repr__(self) -> str:
        return f"Score({float(self)})"


def test_scalar_subclasses_are_sent_as_their_underlying_value() -> None:
    ctx = EvaluationContext(
        attributes={"plan": _Plan.PRO, "level": _Level.GOLD, "tier": _Tier.TOP, "score": _Score(10.0)}
    )
    assert context_to_query_params(ctx) == {"plan": "pro", "level": "3", "tier": "1", "score": "10"}

    values = normalize_context(ctx).values
    assert values == {"plan": "pro", "level": 3, "tier": 1, "score": 10.0}
    assert [type(value) for value in values.values()] == [str, int, int, float]


def test_none_values_require_post_and_are_preserved() -> None:
    ctx = EvaluationContext(targeting_key=None, attributes={"a": None, "b": "x"})
    assert normalize_context(ctx).values == {"a": None, "b": "x"}
    assert normalize_context(ctx).requires_post is True


def test_datetime_is_serialised_as_iso() -> None:
    dt = datetime(2024, 1, 2, 3, 4, 5, tzinfo=timezone.utc)
    ctx = EvaluationContext(attributes={"signed_up": dt})
    assert context_to_query_params(ctx)["signed_up"] == dt.isoformat()


def test_nested_objects_arrays_and_dates_are_normalised() -> None:
    dt = datetime(2024, 1, 2, 3, 4, 5, tzinfo=timezone.utc)
    ctx = EvaluationContext(
        attributes={
            "profile": {"account": {"plan": "enterprise", "created_at": dt}},
            "tags": ["beta", 42, True, None],
        }
    )

    normalized = normalize_context(ctx)

    assert normalized.requires_post is True
    assert normalized.values == {
        "profile": {"account": {"plan": "enterprise", "created_at": dt.isoformat()}},
        "tags": ["beta", 42, True, None],
    }


def test_cyclic_context_raises_invalid_context() -> None:
    profile: dict[str, object] = {}
    profile["self"] = profile
    with pytest.raises(InvalidContextError):
        normalize_context(EvaluationContext(attributes={"profile": profile}))


def test_non_finite_context_number_raises_invalid_context() -> None:
    with pytest.raises(InvalidContextError):
        normalize_context(EvaluationContext(attributes={"score": float("nan")}))


def test_none_context_returns_empty() -> None:
    assert context_to_query_params(None) == {}


def test_zero_and_empty_string() -> None:
    ctx = EvaluationContext(attributes={"n": 0, "s": ""})
    assert context_to_query_params(ctx) == {"n": "0", "s": ""}
