"""Public access mode of the HTTP client and the server provider, and the server provider's status."""

import json
import logging
import threading
import time
from collections.abc import Callable, Iterator
from typing import Any

import httpx
import pytest
import respx
from openfeature import api
from openfeature.evaluation_context import EvaluationContext
from openfeature.exception import ErrorCode, FlagNotFoundError, GeneralError, ProviderNotReadyError

import flagship.provider as provider_module
from flagship import FlagshipClient, FlagshipServerProvider, TelemetryEvent, TelemetryHook
from flagship.client import RateLimitedError, ServiceUnavailableError

BASE = "https://api.example.com"
APP = f"{BASE}/client/v4/accounts/acct/flagship/apps/app"
PUBLIC_EVALUATE = f"{APP}/public/evaluate"
PUBLIC_BULK = f"{APP}/public/ofrep/v1/evaluate/flags"
AUTH_EVALUATE = f"{APP}/evaluate"
AUTH_BULK = f"{APP}/ofrep/v1/evaluate/flags"
DEFINITIONS = f"{APP}/definitions"
STREAM = "https://events.example.com/stream?ticket=t"

NOT_PUBLIC = "Flag not found, or not public. This provider has no credentials, so it can only evaluate public flags."
PUBLIC_MODE_LOG = (
    "[Flagship] No credentials configured: evaluating public flags only. Pass auth_token to evaluate every flag."
)


def evaluation(key: str = "f", value: Any = True) -> httpx.Response:
    return httpx.Response(200, json={"flagKey": key, "value": value, "variant": "on", "reason": "TARGETING_MATCH"})


def wait_for(predicate: Callable[[], bool], timeout: float = 5.0) -> None:
    deadline = time.monotonic() + timeout
    while not predicate():
        if time.monotonic() > deadline:
            raise AssertionError("condition not met")
        time.sleep(0.005)


def messages(caplog: pytest.LogCaptureFixture, level: int) -> list[str]:
    return [record.getMessage() for record in caplog.records if record.name == "flagship" and record.levelno == level]


@pytest.fixture(autouse=True)
def capture_logs(caplog: pytest.LogCaptureFixture) -> None:
    caplog.set_level(logging.DEBUG, logger="flagship")


# ── FlagshipClient ───────────────────────────────────────────────────────────


def test_client_access_mode_is_derived_from_the_configuration() -> None:
    public = FlagshipClient(app_id="app", account_id="acct", base_url=BASE)
    assert public.access == "public"
    assert public.endpoint == PUBLIC_EVALUATE
    assert public.bulk_endpoint == PUBLIC_BULK
    # There is no public definitions route.
    assert public.definitions_endpoint is None
    with pytest.raises(ValueError, match="definitions endpoint is not configured"):
        public.fetch_definitions()

    for credentials in (
        {"auth_token": "token"},
        {"headers": {"AUTHORIZATION": "Bearer token"}},
        {"headers_factory": lambda: {"Authorization": "Bearer token"}},
    ):
        client = FlagshipClient(app_id="app", account_id="acct", base_url=BASE, **credentials)  # type: ignore[arg-type]
        assert client.access == "authenticated"
        assert (client.endpoint, client.bulk_endpoint, client.definitions_endpoint) == (
            AUTH_EVALUATE,
            AUTH_BULK,
            DEFINITIONS,
        )

    # An empty token is no credential, and neither is an unrelated header.
    assert FlagshipClient(app_id="app", account_id="acct", auth_token="").access == "public"
    assert FlagshipClient(app_id="app", account_id="acct", headers={"X-Client": "docs"}).access == "public"

    for options in ({}, {"auth_token": "token"}):
        proxied = FlagshipClient(endpoint="https://shop.example.com/flags/evaluate", **options)  # type: ignore[arg-type]
        assert proxied.access == "proxied"
        assert proxied.endpoint == "https://shop.example.com/flags/evaluate"
        assert proxied.definitions_endpoint == "https://shop.example.com/flags/definitions"


@respx.mock
def test_public_client_never_sends_authorization_or_the_stream_discovery_header() -> None:
    single = respx.get(PUBLIC_EVALUATE).mock(return_value=evaluation())
    bulk = respx.post(PUBLIC_BULK).mock(
        return_value=httpx.Response(200, json={"flags": [], "metadata": {"version": "v1"}})
    )
    client = FlagshipClient(app_id="app", account_id="acct", base_url=BASE, headers={"X-Client": "docs"})
    client.evaluate("f", EvaluationContext(targeting_key="user-1"))
    client.fetch_bulk(EvaluationContext(), request_event_stream=True, if_none_match='"e1"')
    client.fetch_bulk_version(request_event_stream=True)
    for call in (*single.calls, *bulk.calls):
        assert "authorization" not in call.request.headers
        assert "flagship-event-stream" not in call.request.headers
        assert call.request.headers["x-client"] == "docs"
    assert bulk.calls[0].request.headers["if-none-match"] == '"e1"'
    assert single.calls[0].request.url.params["flagKey"] == "f"


@respx.mock
def test_bulk_503_with_retry_after_is_server_paced_and_503_without_is_retried() -> None:
    route = respx.post(AUTH_BULK).mock(
        side_effect=[
            httpx.Response(503, headers={"Retry-After": "30"}),
            httpx.Response(429),
            httpx.Response(503),
            httpx.Response(503),
        ]
    )
    client = FlagshipClient(app_id="app", account_id="acct", base_url=BASE, auth_token="t", retries=1, retry_delay=0.0)
    with pytest.raises(ServiceUnavailableError) as paced:
        client.fetch_bulk(EvaluationContext())
    assert paced.value.retry_after == 30.0 and route.call_count == 1
    with pytest.raises(RateLimitedError) as limited:
        client.fetch_bulk(EvaluationContext())
    assert limited.value.retry_after is None and route.call_count == 2
    with pytest.raises(GeneralError, match="HTTP 503"):
        client.fetch_bulk(EvaluationContext())
    assert route.call_count == 4


# ── FlagshipServerProvider without credentials ───────────────────────────────


def public_provider(**options: Any) -> FlagshipServerProvider:
    return FlagshipServerProvider(app_id="app", account_id="acct", base_url=BASE, **options)


@respx.mock
async def test_server_provider_without_credentials_evaluates_through_the_public_single_flag_endpoint(
    caplog: pytest.LogCaptureFixture,
) -> None:
    get = respx.get(PUBLIC_EVALUATE).mock(side_effect=lambda request: evaluation(request.url.params["flagKey"]))
    post = respx.post(PUBLIC_EVALUATE).mock(return_value=evaluation("nested"))
    provider = public_provider()
    provider.initialize(EvaluationContext())

    assert provider.resolve_boolean_details("sync", False, EvaluationContext(targeting_key="user-1")).value is True
    assert (await provider.resolve_boolean_details_async("async", False)).value is True
    # Structured context goes in a POST body, to the same public route.
    nested = EvaluationContext(targeting_key="user-1", attributes={"plan": {"tier": "pro"}})
    assert provider.resolve_boolean_details("nested", False, nested).value is True

    assert [call.request.url.params["flagKey"] for call in get.calls] == ["sync", "async"]
    assert json.loads(post.calls[0].request.content)["flagKey"] == "nested"
    for call in (*get.calls, *post.calls):
        assert "authorization" not in call.request.headers
    assert messages(caplog, logging.INFO) == [PUBLIC_MODE_LOG]
    status = provider.change_detection
    assert (status.access, status.mode, status.fallback, status.reason) == ("public", "none", False, "no credentials")
    await provider.shutdown_async()


@pytest.mark.parametrize("status", [404, 401])
@respx.mock
async def test_server_provider_private_flag_is_flag_not_found_with_the_public_mode_message(status: int) -> None:
    route = respx.get(PUBLIC_EVALUATE).mock(return_value=httpx.Response(status, json={"errorDetails": "nope"}))
    provider = public_provider(retries=3, retry_delay=0.0)
    with pytest.raises(FlagNotFoundError) as sync_error:
        provider.resolve_string_details("private", "fallback")
    with pytest.raises(FlagNotFoundError) as async_error:
        await provider.resolve_string_details_async("private", "fallback")
    assert sync_error.value.error_message == async_error.value.error_message == NOT_PUBLIC
    # Neither answer is retried.
    assert route.call_count == 2

    client = api.get_client("server-public")
    try:
        api.set_provider_and_wait(provider, "server-public")
        details = client.get_string_details("private", "fallback")
        assert (details.value, details.error_code, details.error_message) == (
            "fallback",
            ErrorCode.FLAG_NOT_FOUND,
            NOT_PUBLIC,
        )
    finally:
        api.clear_providers()


@respx.mock
def test_server_provider_with_credentials_keeps_404_and_401_as_before() -> None:
    respx.get(AUTH_EVALUATE).mock(
        side_effect=[httpx.Response(404, json={"errorDetails": "no such flag"}), httpx.Response(401)]
    )
    provider = FlagshipServerProvider(app_id="app", account_id="acct", base_url=BASE, auth_token="token", retries=0)
    with pytest.raises(FlagNotFoundError, match="no such flag"):
        provider.resolve_boolean_details("missing", False)
    with pytest.raises(GeneralError, match="HTTP 401"):
        provider.resolve_boolean_details("f", False)
    assert provider.change_detection.access == "authenticated"


@respx.mock
def test_server_provider_without_credentials_ignores_configuration_events(caplog: pytest.LogCaptureFixture) -> None:
    bulk = respx.post(PUBLIC_BULK).mock(return_value=httpx.Response(200, json={"flags": [], "metadata": {}}))
    respx.get(PUBLIC_EVALUATE).mock(return_value=evaluation())
    provider = public_provider(configuration_events=True, cache_ttl=30.0)
    provider.initialize(EvaluationContext())
    time.sleep(0.1)
    # Nothing to subscribe to and nothing to poll: every evaluation asks the server.
    assert bulk.call_count == 0
    assert provider._event_thread is None and provider._refresh_thread is None
    assert provider.resolve_boolean_details("f", False).value is True
    assert provider.change_detection.mode == "none"
    assert '[Flagship] "configuration_events" needs credentials; ignoring it' in messages(caplog, logging.DEBUG)
    provider.shutdown()


@respx.mock
def test_server_provider_local_evaluation_without_credentials_fails_at_initialize_not_at_construction() -> None:
    definitions = respx.get(url__regex=r".*/definitions.*").mock(return_value=httpx.Response(200, json={"flags": {}}))
    provider = public_provider(local_evaluation=True, configuration_events=True)
    assert provider.change_detection.access == "public"
    with pytest.raises(GeneralError, match="local evaluation needs credentials"):
        provider.initialize(EvaluationContext())
    with pytest.raises(ProviderNotReadyError):
        provider.resolve_boolean_details("f", False)
    assert definitions.call_count == 0
    assert provider._refresh_thread is None and provider._event_thread is None
    provider.shutdown()


@pytest.mark.parametrize(
    ("options", "access"),
    [
        (
            {"app_id": "app", "account_id": "acct", "headers_factory": lambda: {"Authorization": "Bearer t"}},
            "authenticated",
        ),
        ({"endpoint": "https://shop.example.com/flags/evaluate"}, "proxied"),
        ({"endpoint": "https://shop.example.com/flags/evaluate", "auth_token": "token"}, "proxied"),
    ],
    ids=["headers_factory", "endpoint", "endpoint_with_token"],
)
def test_server_provider_access_with_credentials_or_an_endpoint(
    options: dict[str, Any], access: str, caplog: pytest.LogCaptureFixture
) -> None:
    provider = FlagshipServerProvider(**options)
    status = provider.change_detection
    assert (status.access, status.mode, status.fallback, status.reason) == (access, "none", False, None)
    assert "/public/" not in provider._client.endpoint
    assert not messages(caplog, logging.INFO)


# ── FlagshipServerProvider status with configuration events ──────────────────


class Stream(httpx.SyncByteStream):
    def __init__(self) -> None:
        self.closed = threading.Event()

    def __iter__(self) -> Iterator[bytes]:
        yield b": connected\n\n"
        self.closed.wait(10)

    def close(self) -> None:
        self.closed.set()


@respx.mock
def test_server_provider_status_follows_the_stream_and_falls_back_to_the_definitions_timer(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    monkeypatch.setattr(provider_module, "_RECONNECT_DELAY", 0.01)
    healthy = False
    current: list[Stream] = []

    def definitions(request: httpx.Request) -> httpx.Response:
        body: dict[str, Any] = {"flags": {}, "metadata": {"version": "a" * 64}}
        if request.headers.get("flagship-event-stream") == "sse":
            body["eventStreams"] = [{"type": "sse", "url": STREAM}]
        return httpx.Response(200, json=body, headers={"etag": "a" * 64})

    def stream(_request: httpx.Request) -> httpx.Response:
        if not healthy:
            return httpx.Response(503)
        current.append(Stream())
        return httpx.Response(200, headers={"content-type": "text/event-stream"}, stream=current[-1])

    respx.get(url__regex=r".*/definitions.*").mock(side_effect=definitions)
    attempts = respx.get(STREAM).mock(side_effect=stream)
    provider = FlagshipServerProvider(
        app_id="app",
        account_id="acct",
        base_url=BASE,
        auth_token="token",
        local_evaluation=True,
        configuration_events=True,
        refresh_interval=45,
        retries=0,
    )
    try:
        provider.initialize(EvaluationContext())
        status = provider.change_detection
        assert (status.access, status.mode, status.fallback, status.reason) == (
            "authenticated",
            "polling",
            False,
            None,
        )
        wait_for(lambda: provider.change_detection.fallback)
        assert attempts.call_count >= 2
        status = provider.change_detection
        assert (status.mode, status.reason) == ("polling", "stream unavailable")
        lost_since = status.since

        healthy = True
        wait_for(lambda: provider.change_detection.mode == "stream")
        status = provider.change_detection
        assert (status.fallback, status.reason) == (False, None)
        assert status.since >= lost_since

        # One dropped connection that reconnects at once is not a fallback.
        current[-1].close()
        wait_for(lambda: len(current) == 2)
        assert provider.change_detection.mode == "stream"
    finally:
        provider.shutdown()
    assert messages(caplog, logging.WARNING) == [
        "[Flagship] Real-time updates are unavailable (stream unavailable). "
        "Refreshing definitions every 45 s until they resume."
    ]
    assert messages(caplog, logging.INFO) == ["[Flagship] Real-time updates resumed."]


@respx.mock
def test_telemetry_hook_records_the_server_providers_access_and_mode() -> None:
    respx.get(PUBLIC_EVALUATE).mock(return_value=evaluation())
    respx.get(AUTH_EVALUATE).mock(return_value=evaluation())
    events: list[TelemetryEvent] = []
    hook = TelemetryHook(events.append)
    try:
        api.set_provider_and_wait(public_provider(), "server-telemetry-public")
        api.set_provider_and_wait(
            FlagshipServerProvider(app_id="app", account_id="acct", base_url=BASE, auth_token="token"),
            "server-telemetry-authenticated",
        )
        for domain in ("server-telemetry-public", "server-telemetry-authenticated"):
            client = api.get_client(domain)
            client.add_hooks([hook])
            client.get_boolean_value("f", False)
        assert [(event.access, event.change_detection_mode) for event in events] == [
            ("public", "none"),
            ("authenticated", "none"),
        ]
    finally:
        api.clear_providers()


# ── Rate limits and the kill switch on the public single-flag route ──────────


@pytest.mark.parametrize(
    ("response", "error"),
    [
        (httpx.Response(429, headers={"Retry-After": "60"}), RateLimitedError),
        (httpx.Response(503, headers={"Retry-After": "60"}), ServiceUnavailableError),
    ],
    ids=["429", "503"],
)
@respx.mock
async def test_public_single_flag_evaluation_honours_retry_after_and_is_not_retried(
    response: httpx.Response, error: type[Exception]
) -> None:
    route = respx.get(PUBLIC_EVALUATE).mock(return_value=response)
    for asynchronous in (False, True):
        client = FlagshipClient(app_id="app", account_id="acct", base_url=BASE, retries=3, retry_delay=0.0)
        before = route.call_count
        with pytest.raises(error) as refused:
            await client.evaluate_async("f") if asynchronous else client.evaluate("f")
        assert refused.value.retry_after == 60.0  # type: ignore[attr-defined]
        # One request, despite three retries being allowed.
        assert route.call_count == before + 1
        # Until the Retry-After time, evaluations fail without asking the server.
        with pytest.raises(RateLimitedError, match="paused until the Retry-After time"):
            client.evaluate("f")
        with pytest.raises(RateLimitedError):
            await client.evaluate_async("f")
        assert route.call_count == before + 1
        # When the time has passed, requests resume.
        client._evaluate_blocked_until = 0.0
        route.mock(return_value=evaluation())
        assert client.evaluate("f").value is True
        route.mock(return_value=response)


@respx.mock
def test_public_single_flag_429_without_retry_after_is_not_retried_and_503_without_it_is() -> None:
    route = respx.get(PUBLIC_EVALUATE).mock(side_effect=[httpx.Response(429), httpx.Response(503), httpx.Response(503)])
    client = FlagshipClient(app_id="app", account_id="acct", base_url=BASE, retries=1, retry_delay=0.0)
    with pytest.raises(RateLimitedError) as limited:
        client.evaluate("f")
    assert limited.value.retry_after is None and route.call_count == 1
    # Nothing to wait for, so the next evaluation asks again; a bare 503 is retried as before.
    with pytest.raises(GeneralError, match="HTTP 503"):
        client.evaluate("f")
    assert route.call_count == 3


@respx.mock
def test_server_provider_reports_a_rate_limited_public_evaluation_as_an_error_default() -> None:
    route = respx.get(PUBLIC_EVALUATE).mock(return_value=httpx.Response(429, headers={"Retry-After": "30"}))
    api.set_provider_and_wait(public_provider(retries=2, retry_delay=0.0), "public-rate-limited")
    try:
        client = api.get_client("public-rate-limited")
        for _ in range(3):
            details = client.get_boolean_details("f", False)
            assert (details.value, details.error_code) == (False, ErrorCode.GENERAL)
        assert route.call_count == 1
    finally:
        api.clear_providers()


@respx.mock
def test_authenticated_single_flag_evaluation_keeps_retrying_server_errors() -> None:
    route = respx.get(AUTH_EVALUATE).mock(return_value=httpx.Response(429, headers={"Retry-After": "60"}))
    client = FlagshipClient(app_id="app", account_id="acct", base_url=BASE, auth_token="t", retries=1, retry_delay=0.0)
    with pytest.raises(GeneralError, match="HTTP 429"):
        client.evaluate("f")
    assert route.call_count == 2


# ── Server provider status across its lifecycle ──────────────────────────────


@respx.mock
def test_server_provider_local_evaluation_status_is_polling_only_between_initialize_and_shutdown() -> None:
    def reported(provider: FlagshipServerProvider) -> tuple[str, bool, str | None]:
        status = provider.change_detection
        return (status.mode, status.fallback, status.reason)

    route = respx.get(url__regex=r".*/definitions.*").mock(return_value=httpx.Response(503))
    provider = FlagshipServerProvider(
        app_id="app", account_id="acct", base_url=BASE, auth_token="token", local_evaluation=True, retries=0
    )
    assert reported(provider) == ("none", False, "not initialized")
    with pytest.raises(GeneralError):
        provider.initialize(EvaluationContext())
    assert reported(provider) == ("none", False, "not initialized")

    route.mock(return_value=httpx.Response(200, json={"flags": {}}, headers={"etag": "a" * 64}))
    provider.initialize(EvaluationContext())
    assert reported(provider) == ("polling", False, None)
    provider.shutdown()
    assert reported(provider) == ("none", False, "not initialized")

    # HTTP evaluation asks the server on every call, initialized or not.
    remote = FlagshipServerProvider(app_id="app", account_id="acct", base_url=BASE, auth_token="token")
    assert reported(remote) == ("none", False, None)
