import time

import httpx
import pytest
import respx
from openfeature.evaluation_context import EvaluationContext
from openfeature.exception import FlagNotFoundError
from openfeature.flag_evaluation import Reason

from flagship import FlagshipServerProvider

ENDPOINT_REGEX = r".*/evaluate.*"


def _resp(value: object, *, reason: str = "TARGETING_MATCH", variant: str = "on") -> httpx.Response:
    return httpx.Response(200, json={"flagKey": "k", "value": value, "variant": variant, "reason": reason})


def _provider(**kwargs: object) -> FlagshipServerProvider:
    return FlagshipServerProvider(app_id="app-123", account_id="acct-456", **kwargs)  # type: ignore[arg-type]


def _ctx(user: str) -> EvaluationContext:
    return EvaluationContext(targeting_key=user)


@respx.mock
def test_caching_disabled_by_default() -> None:
    route = respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=_resp(True))
    provider = _provider()
    provider.resolve_boolean_details("k", False, _ctx("u1"))
    provider.resolve_boolean_details("k", False, _ctx("u1"))
    assert route.call_count == 2


@respx.mock
def test_cache_hit_serves_without_request_and_marks_cached() -> None:
    route = respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=_resp(True))
    provider = _provider(cache_ttl=60)
    first = provider.resolve_boolean_details("k", False, _ctx("u1"))
    second = provider.resolve_boolean_details("k", False, _ctx("u1"))
    assert route.call_count == 1
    assert first.reason == Reason.TARGETING_MATCH
    assert second.value is True
    assert second.variant == "on"
    assert second.reason == Reason.CACHED


@respx.mock
def test_separate_entry_per_context() -> None:
    route = respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=_resp(True))
    provider = _provider(cache_ttl=60)
    provider.resolve_boolean_details("k", False, _ctx("u1"))
    provider.resolve_boolean_details("k", False, _ctx("u2"))
    assert route.call_count == 2


@respx.mock
def test_equivalent_nested_objects_share_a_cache_entry() -> None:
    route = respx.post(url__regex=ENDPOINT_REGEX).mock(return_value=_resp(True))
    provider = _provider(cache_ttl=60)
    first = EvaluationContext(attributes={"profile": {"plan": "enterprise", "region": "us"}})
    second = EvaluationContext(attributes={"profile": {"region": "us", "plan": "enterprise"}})

    provider.resolve_boolean_details("k", False, first)
    result = provider.resolve_boolean_details("k", False, second)

    assert route.call_count == 1
    assert result.reason == Reason.CACHED


@respx.mock
def test_cache_expires_after_ttl() -> None:
    route = respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=_resp(True))
    provider = _provider(cache_ttl=0.05)
    provider.resolve_boolean_details("k", False, _ctx("u1"))
    time.sleep(0.1)
    provider.resolve_boolean_details("k", False, _ctx("u1"))
    assert route.call_count == 2


@respx.mock
def test_disabled_results_are_not_cached() -> None:
    route = respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=_resp(True, reason="DISABLED", variant=""))
    provider = _provider(cache_ttl=60)
    provider.resolve_boolean_details("k", False, _ctx("u1"))
    provider.resolve_boolean_details("k", False, _ctx("u1"))
    assert route.call_count == 2


@respx.mock
def test_errors_are_not_cached() -> None:
    route = respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=httpx.Response(404))
    provider = _provider(cache_ttl=60)
    for _ in range(2):
        with pytest.raises(FlagNotFoundError):
            provider.resolve_boolean_details("k", False, _ctx("u1"))
    assert route.call_count == 2


@respx.mock
def test_evicts_least_recently_used_beyond_max_size() -> None:
    route = respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=_resp(True))
    provider = _provider(cache_ttl=60, cache_max_size=1)
    provider.resolve_boolean_details("k", False, _ctx("u1"))
    provider.resolve_boolean_details("k", False, _ctx("u2"))
    provider.resolve_boolean_details("k", False, _ctx("u1"))
    assert route.call_count == 3


@respx.mock
def test_shutdown_clears_cache() -> None:
    respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=_resp(True))
    provider = _provider(cache_ttl=60)
    provider.resolve_boolean_details("k", False, _ctx("u1"))
    assert provider._cache is not None and len(provider._cache) == 1  # type: ignore[attr-defined]
    provider.shutdown()
    assert provider._cache is not None and len(provider._cache) == 0  # type: ignore[attr-defined]


@respx.mock
async def test_async_cache_hit() -> None:
    route = respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=_resp(True))
    provider = _provider(cache_ttl=60)
    await provider.resolve_boolean_details_async("k", False, _ctx("u1"))
    second = await provider.resolve_boolean_details_async("k", False, _ctx("u1"))
    assert route.call_count == 1
    assert second.reason == Reason.CACHED


@pytest.mark.parametrize("mode", ["sync", "async"])
@respx.mock
async def test_an_evaluation_that_started_before_an_invalidation_is_not_cached(mode: str) -> None:
    provider = _provider(cache_ttl=60)
    values = ["old", "new", "new"]

    def respond(_request: httpx.Request) -> httpx.Response:
        value = values.pop(0)
        if value == "old":
            # A configuration change is applied while this response is on its way.
            provider._clear_cache()
        return _resp(value)

    route = respx.get(url__regex=ENDPOINT_REGEX).mock(side_effect=respond)

    async def evaluate() -> tuple[object, object]:
        details = (
            provider.resolve_string_details("k", "", _ctx("u1"))
            if mode == "sync"
            else await provider.resolve_string_details_async("k", "", _ctx("u1"))
        )
        return details.value, details.reason

    assert (await evaluate())[0] == "old"
    assert await evaluate() == ("new", Reason.TARGETING_MATCH)
    assert await evaluate() == ("new", Reason.CACHED)
    assert route.call_count == 2
