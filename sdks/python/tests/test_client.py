import json
from datetime import datetime, timedelta, timezone
from email.utils import format_datetime
from urllib.parse import parse_qs, urlsplit

import httpx
import pytest
import respx
from openfeature.evaluation_context import EvaluationContext
from openfeature.exception import (
    ErrorCode,
    FlagNotFoundError,
    GeneralError,
    InvalidContextError,
    ParseError,
)

from flagship import FLAGSHIP_DEFAULT_BASE_URL, FlagshipClient

ENDPOINT_REGEX = r".*/evaluate.*"


def _ok(value: object = True) -> httpx.Response:
    return httpx.Response(
        200,
        json={
            "flagKey": "k",
            "value": value,
            "variant": "on",
            "reason": "TARGETING_MATCH",
        },
    )


def _client(**overrides: object) -> FlagshipClient:
    return FlagshipClient(app_id="app-123", account_id="acct-456", **overrides)  # type: ignore[arg-type]


# --- construction -----------------------------------------------------------


def test_constructor_requires_app_id_or_endpoint() -> None:
    with pytest.raises(ValueError, match='"app_id" or "endpoint"'):
        FlagshipClient()


def test_constructor_rejects_both_app_id_and_endpoint() -> None:
    with pytest.raises(ValueError, match="not both"):
        FlagshipClient(app_id="a", account_id="b", endpoint="https://x/y")


def test_constructor_rejects_app_id_without_account_id() -> None:
    with pytest.raises(ValueError, match='"account_id"'):
        FlagshipClient(app_id="a")


def test_constructor_rejects_invalid_endpoint() -> None:
    with pytest.raises(ValueError, match="invalid endpoint URL"):
        FlagshipClient(endpoint="not-a-url")


def test_constructor_builds_default_endpoint() -> None:
    c = _client()
    assert c.endpoint == (f"{FLAGSHIP_DEFAULT_BASE_URL}/client/v4/accounts/acct-456/flagship/apps/app-123/evaluate")


def test_constructor_url_encodes_segments() -> None:
    c = FlagshipClient(app_id="my app", account_id="a/b")
    assert "accounts/a%2Fb/flagship/apps/my%20app/evaluate" in c.endpoint


def test_constructor_strips_trailing_slashes_on_base_url() -> None:
    c = FlagshipClient(app_id="a", account_id="b", base_url="https://example.com///")
    assert c.endpoint.startswith("https://example.com/client/v4/")


# --- evaluate ---------------------------------------------------------------


@respx.mock
def test_evaluate_serialises_context_into_query() -> None:
    route = respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=_ok())
    _client().evaluate(
        "dark-mode",
        EvaluationContext(targeting_key="u1", attributes={"plan": "premium"}),
    )
    q = parse_qs(urlsplit(str(route.calls[0].request.url)).query)
    assert q["flagKey"] == ["dark-mode"]
    assert q["targetingKey"] == ["u1"]
    assert q["plan"] == ["premium"]


@respx.mock
def test_evaluate_returns_response_dataclass() -> None:
    respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=_ok(True))
    result = _client().evaluate("k")
    assert result.flag_key == "k"
    assert result.value is True
    assert result.variant == "on"
    assert result.reason == "TARGETING_MATCH"


@respx.mock
def test_evaluate_404_raises_flag_not_found() -> None:
    respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=httpx.Response(404))
    with pytest.raises(FlagNotFoundError):
        _client().evaluate("k")


@respx.mock
def test_evaluate_400_raises_general() -> None:
    respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=httpx.Response(400))
    with pytest.raises(GeneralError):
        _client().evaluate("k")


@respx.mock
def test_evaluate_500_raises_general() -> None:
    respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=httpx.Response(500))
    with pytest.raises(GeneralError):
        _client().evaluate("k")


@respx.mock
def test_evaluate_invalid_json_raises_parse_error() -> None:
    respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=httpx.Response(200, text="not json{"))
    with pytest.raises(ParseError):
        _client().evaluate("k")


@respx.mock
def test_evaluate_missing_fields_raises_parse_error() -> None:
    respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=httpx.Response(200, json={"flagKey": "k"}))
    with pytest.raises(ParseError):
        _client().evaluate("k")


@respx.mock
def test_evaluate_network_error_raises_general() -> None:
    respx.get(url__regex=ENDPOINT_REGEX).mock(side_effect=httpx.ConnectError("x"))
    with pytest.raises(GeneralError):
        _client().evaluate("k")


@respx.mock
def test_evaluate_timeout_raises_general() -> None:
    respx.get(url__regex=ENDPOINT_REGEX).mock(side_effect=httpx.ReadTimeout("x"))
    with pytest.raises(GeneralError, match="timeout"):
        _client().evaluate("k")


@respx.mock
def test_evaluate_sends_structured_context_as_json_post() -> None:
    route = respx.post(url__regex=ENDPOINT_REGEX).mock(return_value=_ok())
    context = {
        "profile": {"account": {"plan": "enterprise"}},
        "tags": ["beta", 42, True, None],
    }

    _client().evaluate("k", EvaluationContext(targeting_key="u1", attributes=context))

    assert json.loads(route.calls[0].request.content) == {
        "flagKey": "k",
        "context": {"targetingKey": "u1", **context},
    }


@respx.mock
def test_evaluate_invalid_context_raises_before_fetch() -> None:
    route = respx.post(url__regex=ENDPOINT_REGEX).mock(return_value=_ok())
    profile: dict[str, object] = {}
    profile["self"] = profile
    with pytest.raises(InvalidContextError):
        _client().evaluate("k", EvaluationContext(attributes={"profile": profile}))
    assert route.call_count == 0


# --- auth -------------------------------------------------------------------


@respx.mock
def test_auth_token_sets_bearer_header() -> None:
    route = respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=_ok())
    _client(auth_token="secret").evaluate("k")
    assert route.calls[0].request.headers["authorization"] == "Bearer secret"


@respx.mock
def test_headers_factory_is_invoked_per_request() -> None:
    route = respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=_ok())
    calls: list[int] = []

    def factory() -> dict[str, str]:
        calls.append(1)
        return {"X-Custom": "value"}

    c = _client(headers_factory=factory)
    c.evaluate("k")
    c.evaluate("k")
    assert route.calls[0].request.headers["x-custom"] == "value"
    assert len(calls) == 2


@respx.mock
def test_headers_factory_merged_with_auth_token() -> None:
    route = respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=_ok())
    _client(auth_token="secret", headers_factory=lambda: {"X-Custom": "value"}).evaluate("k")
    headers = route.calls[0].request.headers
    assert headers["authorization"] == "Bearer secret"
    assert headers["x-custom"] == "value"


@respx.mock
def test_headers_factory_overrides_auth_token() -> None:
    route = respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=_ok())
    _client(
        auth_token="secret",
        headers_factory=lambda: {"Authorization": "Basic abc"},
    ).evaluate("k")
    assert route.calls[0].request.headers["authorization"] == "Basic abc"


# --- async ------------------------------------------------------------------


@respx.mock
async def test_async_evaluate_returns_response() -> None:
    respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=_ok(True))
    c = _client()
    result = await c.evaluate_async("k")
    assert result.value is True
    await c.aclose()


@respx.mock
async def test_async_evaluate_sends_structured_context_as_json_post() -> None:
    route = respx.post(url__regex=ENDPOINT_REGEX).mock(return_value=_ok(True))
    c = _client()

    await c.evaluate_async("k", EvaluationContext(attributes={"tags": ["beta", "internal"]}))

    assert json.loads(route.calls[0].request.content) == {
        "flagKey": "k",
        "context": {"tags": ["beta", "internal"]},
    }
    await c.aclose()


@respx.mock
async def test_async_evaluate_raises_flag_not_found() -> None:
    respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=httpx.Response(404))
    c = _client()
    with pytest.raises(FlagNotFoundError):
        await c.evaluate_async("k")


# --- retry ------------------------------------------------------------------


@respx.mock
def test_retries_on_transient_error(monkeypatch: pytest.MonkeyPatch) -> None:
    """Transient 500 should be retried; second call succeeds."""
    monkeypatch.setattr("time.sleep", lambda _: None)
    route = respx.get(url__regex=ENDPOINT_REGEX).mock(side_effect=[httpx.Response(500), _ok()])
    result = _client(retries=1, retry_delay=0).evaluate("k")
    assert result.value is True
    assert route.call_count == 2


@respx.mock
def test_structured_context_retries_with_the_same_body(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr("time.sleep", lambda _: None)
    route = respx.post(url__regex=ENDPOINT_REGEX).mock(side_effect=[httpx.Response(500), _ok()])

    _client(retries=1, retry_delay=0).evaluate("k", EvaluationContext(attributes={"tags": ["beta"]}))

    assert route.call_count == 2
    assert route.calls[0].request.content == route.calls[1].request.content


@respx.mock
def test_404_is_not_retried() -> None:
    """404 is terminal and must not be retried."""
    route = respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=httpx.Response(404))
    with pytest.raises(FlagNotFoundError):
        _client(retries=2, retry_delay=0).evaluate("k")
    assert route.call_count == 1


@respx.mock
def test_400_is_not_retried() -> None:
    """400 is terminal and must not be retried."""
    route = respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=httpx.Response(400))
    with pytest.raises(GeneralError):
        _client(retries=2, retry_delay=0).evaluate("k")
    assert route.call_count == 1


def test_retries_capped_at_max() -> None:
    c = FlagshipClient(app_id="a", account_id="b", retries=999)
    assert c.retries == 10


def test_retry_delay_capped_at_max() -> None:
    c = FlagshipClient(app_id="a", account_id="b", retry_delay=999.0)
    assert c.retry_delay == 30.0


# --- 429 with Retry-After ---------------------------------------------------

LIMIT_BODY = {"success": False, "error": "Account usage limit reached", "errorCode": "GENERAL", "code": 10057}


def _limited(retry_after: str | None, body: object = LIMIT_BODY) -> httpx.Response:
    headers = {} if retry_after is None else {"Retry-After": retry_after}
    return httpx.Response(429, json=body, headers=headers)


class _Clock:
    """Stands in for the client's monotonic clock and records retry sleeps."""

    def __init__(self, monkeypatch: pytest.MonkeyPatch) -> None:
        self.now = 1000.0
        self.sleeps: list[float] = []
        monkeypatch.setattr("flagship.client._now", lambda: self.now)
        monkeypatch.setattr("time.sleep", self.sleeps.append)


@respx.mock
def test_429_with_long_retry_after_is_not_retried(monkeypatch: pytest.MonkeyPatch) -> None:
    clock = _Clock(monkeypatch)
    route = respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=_limited("3600"))
    with pytest.raises(GeneralError) as exc_info:
        _client().evaluate("k")
    assert route.call_count == 1
    assert clock.sleeps == []
    assert exc_info.value.error_message == "10057: Account usage limit reached"
    assert exc_info.value.error_code == ErrorCode.GENERAL


@respx.mock
def test_429_with_short_retry_after_is_still_retried(monkeypatch: pytest.MonkeyPatch) -> None:
    clock = _Clock(monkeypatch)
    route = respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=_limited("1"))
    client = _client(retries=1, retry_delay=1.0)
    with pytest.raises(GeneralError) as exc_info:
        client.evaluate("k")
    with pytest.raises(GeneralError):
        client.evaluate("k")
    # Two attempts per call, and the second call was not skipped.
    assert route.call_count == 4
    assert clock.sleeps == [1.0, 1.0]
    assert exc_info.value.error_message == "HTTP 429: Too Many Requests"


@pytest.mark.parametrize(
    "retry_after",
    [None, "", "soon", "-5", "3600.5", "Mon, 31 Dec 2029 23:00:00", "Sun, 06 Nov 1994 08:49:37 GMT"],
    ids=["missing", "empty", "unparsable", "negative", "fractional", "date-without-gmt", "date-in-the-past"],
)
@respx.mock
def test_429_without_usable_retry_after_is_unchanged(monkeypatch: pytest.MonkeyPatch, retry_after: str | None) -> None:
    _Clock(monkeypatch)
    route = respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=_limited(retry_after))
    client = _client(retries=1, retry_delay=0)
    with pytest.raises(GeneralError) as exc_info:
        client.evaluate("k")
    with pytest.raises(GeneralError):
        client.evaluate("k")
    assert route.call_count == 4
    assert exc_info.value.error_message == "HTTP 429: Too Many Requests"


@respx.mock
def test_requests_are_skipped_until_retry_after_passes(monkeypatch: pytest.MonkeyPatch) -> None:
    clock = _Clock(monkeypatch)
    route = respx.get(url__regex=ENDPOINT_REGEX).mock(side_effect=[_limited("3600"), _ok()])
    client = _client()
    with pytest.raises(GeneralError):
        client.evaluate("k")

    clock.now += 3599
    with pytest.raises(GeneralError) as exc_info:
        client.evaluate("other", EvaluationContext(targeting_key="u1"))
    assert route.call_count == 1
    assert exc_info.value.error_message == "10057: Account usage limit reached"
    assert exc_info.value.error_code == ErrorCode.GENERAL

    clock.now += 1
    assert client.evaluate("k").value is True
    assert route.call_count == 2


@respx.mock
async def test_async_requests_are_skipped_until_retry_after_passes(monkeypatch: pytest.MonkeyPatch) -> None:
    clock = _Clock(monkeypatch)
    route = respx.get(url__regex=ENDPOINT_REGEX).mock(side_effect=[_limited("3600"), _ok()])
    client = _client()
    with pytest.raises(GeneralError) as exc_info:
        await client.evaluate_async("k")
    assert exc_info.value.error_message == "10057: Account usage limit reached"

    # The pause is shared by the sync and async APIs.
    with pytest.raises(GeneralError):
        client.evaluate("k")
    with pytest.raises(GeneralError):
        await client.evaluate_async("k")
    assert route.call_count == 1

    clock.now += 3600
    assert (await client.evaluate_async("k")).value is True
    assert route.call_count == 2


@pytest.mark.parametrize(
    ("body", "expected"),
    [
        (LIMIT_BODY, "10057: Account usage limit reached"),
        (
            {"error": "10057: Account usage limit reached", "errorCode": "GENERAL", "code": 10057},
            "10057: Account usage limit reached",
        ),
        ({"error": "Account usage limit reached", "errorCode": "GENERAL"}, "Account usage limit reached"),
        ({"errorDetails": "Account usage limit reached", "errorCode": "GENERAL"}, "Account usage limit reached"),
        ({"code": 10057}, "HTTP 429: Too Many Requests"),
        ("not an object", "HTTP 429: Too Many Requests"),
    ],
    ids=["code-prefix", "code-already-present", "no-code", "error-details", "no-message", "not-an-object"],
)
@respx.mock
def test_429_passes_server_message_through(monkeypatch: pytest.MonkeyPatch, body: object, expected: str) -> None:
    _Clock(monkeypatch)
    respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=_limited("3600", body))
    with pytest.raises(GeneralError) as exc_info:
        _client().evaluate("k")
    assert exc_info.value.error_message == expected


@respx.mock
def test_429_accepts_http_date_retry_after(monkeypatch: pytest.MonkeyPatch) -> None:
    clock = _Clock(monkeypatch)
    when = format_datetime(datetime.now(timezone.utc) + timedelta(hours=2), usegmt=True)
    route = respx.get(url__regex=ENDPOINT_REGEX).mock(side_effect=[_limited(when), _ok()])
    client = _client()
    with pytest.raises(GeneralError):
        client.evaluate("k")

    clock.now += 7190
    with pytest.raises(GeneralError):
        client.evaluate("k")
    assert route.call_count == 1

    clock.now += 10
    assert client.evaluate("k").value is True
    assert route.call_count == 2


@respx.mock
def test_429_retry_after_is_capped_at_24_hours(monkeypatch: pytest.MonkeyPatch) -> None:
    clock = _Clock(monkeypatch)
    route = respx.get(url__regex=ENDPOINT_REGEX).mock(side_effect=[_limited("99999999999"), _ok()])
    client = _client()
    with pytest.raises(GeneralError):
        client.evaluate("k")

    clock.now += 86400
    assert client.evaluate("k").value is True
    assert route.call_count == 2


@respx.mock
def test_other_status_with_retry_after_is_unchanged(monkeypatch: pytest.MonkeyPatch) -> None:
    _Clock(monkeypatch)
    route = respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=httpx.Response(503, headers={"Retry-After": "3600"}))
    client = _client(retries=1, retry_delay=0)
    with pytest.raises(GeneralError) as exc_info:
        client.evaluate("k")
    with pytest.raises(GeneralError):
        client.evaluate("k")
    assert route.call_count == 4
    assert exc_info.value.error_message == "HTTP 503: Service Unavailable"


@respx.mock
def test_limited_definitions_request_does_not_pause_evaluations(monkeypatch: pytest.MonkeyPatch) -> None:
    _Clock(monkeypatch)
    definitions = respx.get(url__regex=r".*/definitions").mock(return_value=_limited("3600"))
    evaluations = respx.get(url__regex=ENDPOINT_REGEX).mock(return_value=_ok())
    client = _client()
    with pytest.raises(GeneralError):
        client.fetch_definitions()
    assert definitions.call_count == 1
    assert client.evaluate("k").value is True
    assert evaluations.call_count == 1
