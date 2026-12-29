"""End-to-end tests via the OpenFeature API."""

import httpx
import respx
from openfeature import api
from openfeature.evaluation_context import EvaluationContext
from openfeature.exception import ErrorCode
from openfeature.flag_evaluation import Reason

from flagship import FlagshipServerProvider


def _resp(value: object) -> httpx.Response:
    return httpx.Response(
        200,
        json={
            "flagKey": "k",
            "value": value,
            "variant": "on",
            "reason": "TARGETING_MATCH",
        },
    )


@respx.mock
def test_set_provider_and_evaluate_boolean() -> None:
    respx.get(url__regex=r".*/evaluate.*").mock(return_value=_resp(True))
    api.set_provider(FlagshipServerProvider(app_id="a", account_id="b"))
    client = api.get_client()
    value = client.get_boolean_value("dark-mode", False, EvaluationContext(targeting_key="u1"))
    assert value is True


@respx.mock
def test_get_boolean_details_returns_metadata() -> None:
    respx.get(url__regex=r".*/evaluate.*").mock(return_value=_resp(True))
    api.set_provider(FlagshipServerProvider(app_id="a", account_id="b"))
    client = api.get_client()
    details = client.get_boolean_details("k", False, EvaluationContext(targeting_key="u1"))
    assert details.value is True
    assert details.variant == "on"
    assert details.error_code is None


@respx.mock
def test_flag_not_found_returns_default_via_api() -> None:
    """SDK catches FlagNotFoundError and returns default with error_code."""
    respx.get(url__regex=r".*/evaluate.*").mock(return_value=httpx.Response(404))
    api.set_provider(FlagshipServerProvider(app_id="a", account_id="b"))
    client = api.get_client()
    details = client.get_boolean_details("missing", False, EvaluationContext())
    assert details.value is False
    assert details.error_code is not None


@respx.mock
def test_usage_limit_returns_default_and_stops_sending_requests() -> None:
    """A 429 with a long Retry-After resolves to the default without a retry or further requests."""
    route = respx.get(url__regex=r".*/evaluate.*").mock(
        return_value=httpx.Response(
            429,
            headers={"Retry-After": "3600"},
            json={"success": False, "error": "Account usage limit reached", "errorCode": "GENERAL", "code": 10057},
        )
    )
    api.set_provider(FlagshipServerProvider(app_id="a", account_id="b"))
    client = api.get_client()

    first = client.get_boolean_details("k", True, EvaluationContext(targeting_key="u1"))
    second = client.get_string_details("other", "fallback", EvaluationContext(targeting_key="u2"))

    assert route.call_count == 1
    for details, default in ((first, True), (second, "fallback")):
        assert details.value == default
        assert details.reason == Reason.ERROR
        assert details.error_code == ErrorCode.GENERAL
        assert details.error_message == "10057: Account usage limit reached"
