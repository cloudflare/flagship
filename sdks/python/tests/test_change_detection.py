"""Access modes, polling, and the stream fallback of the static-context provider."""

import itertools
import json
import logging
import threading
import time
from collections.abc import Callable, Iterator
from datetime import datetime, timezone
from typing import Any

import httpx
import pytest
import respx
from openfeature import api
from openfeature.evaluation_context import EvaluationContext
from openfeature.event import ProviderEvent
from openfeature.exception import ErrorCode, FlagNotFoundError, GeneralError, ProviderNotReadyError
from openfeature.provider import ProviderStatus

import flagship.client_provider as client_provider_module
from flagship import ChangeDetectionStatus, FlagshipClientProvider, TelemetryEvent, TelemetryHook

BASE = "https://api.example.com"
APP = f"{BASE}/client/v4/accounts/acct/flagship/apps/app"
AUTH_BULK = f"{APP}/ofrep/v1/evaluate/flags"
PUBLIC_BULK = f"{APP}/public/ofrep/v1/evaluate/flags"
PROXY = "https://shop.example.com/api/flagship"
PROXY_BULK = f"{PROXY}/ofrep/v1/evaluate/flags"
STREAM = "https://events.example.com/stream"
STREAMS = [{"type": "sse", "url": f"{STREAM}?ticket=t"}]

READY = ProviderEvent.PROVIDER_READY
STALE = ProviderEvent.PROVIDER_STALE
ERROR = ProviderEvent.PROVIDER_ERROR
CHANGED = ProviderEvent.PROVIDER_CONFIGURATION_CHANGED

PUBLIC_MODE_LOG = "No credentials configured"
NOT_PUBLIC = "Flag not found, or not public. This provider has no credentials, so it can only evaluate public flags."


def flag(key: str, value: Any, reason: str = "STATIC") -> dict[str, Any]:
    return {"key": key, "value": value, "variant": "v", "reason": reason}


def bulk(
    flags: list[dict[str, Any]], version: str = "v1", etag: str = '"e1"', streams: list[Any] | None = None
) -> httpx.Response:
    body: dict[str, Any] = {"flags": flags, "metadata": {"version": version}}
    if streams is not None:
        body["eventStreams"] = streams
    return httpx.Response(200, json=body, headers={"etag": etag})


def wait_for(predicate: Callable[[], bool], timeout: float = 5.0) -> None:
    deadline = time.monotonic() + timeout
    while not predicate():
        if time.monotonic() > deadline:
            raise AssertionError("condition not met")
        time.sleep(0.005)


def quiet(seconds: float = 0.15) -> None:
    """Give background threads time to do something they should not do."""
    time.sleep(seconds)


class Clock:
    """Stands in for the poll timer: records every requested wait and ends it on ``tick``."""

    def __init__(self, provider: FlagshipClientProvider) -> None:
        self.waits: list[float | None] = []
        self._ticks = threading.Semaphore(0)
        provider._poll_wait = self.wait  # type: ignore[method-assign]

    def wait(self, wake: threading.Event, delay: float | None) -> bool:
        self.waits.append(delay)
        while not wake.is_set():
            if delay is not None and self._ticks.acquire(timeout=0.005):
                return False
            if delay is None:
                time.sleep(0.005)
        return True

    def tick(self) -> None:
        """Let the pending wait run out, as if its full delay had passed."""
        self._ticks.release()

    @property
    def timed(self) -> list[float]:
        return [delay for delay in self.waits if delay is not None]


class Stream(httpx.SyncByteStream):
    """An event stream that sends ``events`` and then stays open, or ends when ``hold`` is false."""

    def __init__(self, events: list[dict[str, Any]] | None = None, hold: bool = True) -> None:
        self.events = events or []
        self.hold = hold
        self.closed = threading.Event()

    def __iter__(self) -> Iterator[bytes]:
        yield b": connected\n\n"
        for event in self.events:
            yield f"data: {json.dumps(event)}\n\n".encode()
        if self.hold:
            self.closed.wait(10)

    def close(self) -> None:
        self.closed.set()


def open_stream(events: list[dict[str, Any]] | None = None, hold: bool = True) -> httpx.Response:
    return httpx.Response(200, headers={"content-type": "text/event-stream"}, stream=Stream(events, hold))


def record(provider: FlagshipClientProvider) -> list[tuple[ProviderEvent, Any]]:
    seen: list[tuple[ProviderEvent, Any]] = []
    provider.attach(lambda _provider, kind, details: seen.append((kind, details)))
    return seen


def kinds(seen: list[tuple[ProviderEvent, Any]]) -> list[ProviderEvent]:
    return [kind for kind, _ in seen]


def messages(caplog: pytest.LogCaptureFixture, level: int, containing: str) -> list[str]:
    return [
        record.getMessage()
        for record in caplog.records
        if record.name == "flagship" and record.levelno == level and containing in record.getMessage()
    ]


def public_provider(**options: Any) -> FlagshipClientProvider:
    """A provider without credentials, with the opt-in stream fallback on."""
    options.setdefault("stream_fallback", "polling")
    return FlagshipClientProvider(app_id="app", account_id="acct", base_url=BASE, retries=0, **options)


def auth_provider(**options: Any) -> FlagshipClientProvider:
    """A provider with credentials, with the opt-in stream fallback on."""
    options.setdefault("stream_fallback", "polling")
    return FlagshipClientProvider(
        app_id="app", account_id="acct", base_url=BASE, auth_token="token", retries=0, **options
    )


@pytest.fixture(autouse=True)
def fast_reconnects(monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture) -> None:
    monkeypatch.setattr(client_provider_module, "_RECONNECT_DELAY", 0.01)
    caplog.set_level(logging.DEBUG, logger="flagship")


# ── Access mode ──────────────────────────────────────────────────────────────


@respx.mock
def test_no_credentials_uses_the_public_endpoint_without_authorization(caplog: pytest.LogCaptureFixture) -> None:
    route = respx.post(PUBLIC_BULK).mock(return_value=bulk([flag("f", True)], streams=STREAMS))
    stream = respx.get(f"{STREAM}?ticket=t").mock(side_effect=lambda _request: open_stream())
    provider = public_provider(headers={"X-Client": "docs"})
    clock = Clock(provider)
    try:
        provider.initialize(EvaluationContext(targeting_key="user-1"))
        clock.tick()
        wait_for(lambda: route.call_count == 2)
        for call in route.calls:
            assert "authorization" not in call.request.headers
            assert "flagship-event-stream" not in call.request.headers
            assert call.request.headers["x-client"] == "docs"
        assert provider.resolve_boolean_details("f", False).value is True
        # Streams need credentials, so even an advertised one is never opened.
        assert stream.call_count == 0
    finally:
        provider.shutdown()
    logged = messages(caplog, logging.INFO, PUBLIC_MODE_LOG)
    assert logged == [
        "[Flagship] No credentials configured: evaluating public flags only, and polling for changes every 30 s "
        "instead of streaming. Pass auth_token to evaluate every flag and stream changes."
    ]
    assert provider.change_detection.access == "public"


@pytest.mark.parametrize(
    "credentials",
    [
        {"auth_token": "token"},
        {"headers": {"authorization": "Bearer token"}},
        {"headers_factory": lambda: {"Authorization": "Bearer token"}},
    ],
    ids=["auth_token", "authorization_header", "headers_factory"],
)
@respx.mock
def test_credentials_select_the_authenticated_endpoint(
    credentials: dict[str, Any], caplog: pytest.LogCaptureFixture
) -> None:
    route = respx.post(AUTH_BULK).mock(return_value=bulk([flag("f", True)]))
    provider = FlagshipClientProvider(
        app_id="app", account_id="acct", base_url=BASE, change_detection="none", **credentials
    )
    provider.initialize(EvaluationContext())
    assert route.calls[0].request.headers["authorization"] == "Bearer token"
    assert provider.change_detection.access == "authenticated"
    assert not messages(caplog, logging.INFO, PUBLIC_MODE_LOG)


def test_headers_factory_counts_as_credentials_without_being_called() -> None:
    def factory() -> dict[str, str]:
        raise AssertionError("the factory must not be called to decide the access mode")

    provider = FlagshipClientProvider(app_id="app", account_id="acct", headers_factory=factory)
    assert provider.change_detection.access == "authenticated"
    assert "/public/" not in (provider._client.bulk_endpoint or "")


def test_headers_without_authorization_are_not_credentials() -> None:
    provider = FlagshipClientProvider(app_id="app", account_id="acct", headers={"X-Client": "docs"})
    assert provider.change_detection.access == "public"
    assert provider._client.bulk_endpoint == (
        "https://api.cloudflare.com/client/v4/accounts/acct/flagship/apps/app/public/ofrep/v1/evaluate/flags"
    )
    assert provider._client.endpoint.endswith("/apps/app/public/evaluate")


@pytest.mark.parametrize(
    ("options", "url"),
    [
        ({"ofrep_base_url": PROXY}, PROXY_BULK),
        ({"ofrep_base_url": PROXY, "auth_token": "token"}, PROXY_BULK),
        ({"endpoint": f"{PROXY}/evaluate"}, PROXY_BULK),
        ({"ofrep_base_url": f"{APP}/public"}, PUBLIC_BULK),
    ],
    ids=["ofrep_base_url", "ofrep_base_url_with_token", "endpoint", "public_base_url"],
)
@respx.mock
def test_explicit_urls_are_used_as_given_and_report_proxied(
    options: dict[str, Any], url: str, caplog: pytest.LogCaptureFixture
) -> None:
    route = respx.post(url).mock(return_value=bulk([flag("f", True)]))
    provider = FlagshipClientProvider(change_detection="none", **options)
    provider.initialize(EvaluationContext())
    assert route.call_count == 1
    assert provider.change_detection.access == "proxied"
    assert not messages(caplog, logging.INFO, PUBLIC_MODE_LOG)


ACCESS_OPTIONS: dict[str, dict[str, Any]] = {
    "public": {"app_id": "app", "account_id": "acct"},
    "authenticated": {"app_id": "app", "account_id": "acct", "auth_token": "token"},
    "proxied": {"ofrep_base_url": PROXY},
}


@pytest.mark.parametrize("access", list(ACCESS_OPTIONS))
def test_every_option_combination_constructs_in_every_access_mode(access: str) -> None:
    combinations = itertools.product(
        ("sse", "polling", "none"), ("polling", "none"), (None, 0, 1.0, 30.0), (None, 0, 1.0, 120.0)
    )
    for change_detection, stream_fallback, poll_interval, fallback_poll_interval in combinations:
        provider = FlagshipClientProvider(
            change_detection=change_detection,  # type: ignore[arg-type]
            stream_fallback=stream_fallback,  # type: ignore[arg-type]
            poll_interval=poll_interval,
            fallback_poll_interval=fallback_poll_interval,
            **ACCESS_OPTIONS[access],
        )
        assert provider.change_detection.access == access


def test_invalid_option_values_are_still_rejected() -> None:
    with pytest.raises(ValueError, match="change_detection"):
        FlagshipClientProvider(app_id="app", account_id="acct", change_detection="push")  # type: ignore[arg-type]
    with pytest.raises(ValueError, match="stream_fallback"):
        FlagshipClientProvider(app_id="app", account_id="acct", stream_fallback="sse")  # type: ignore[arg-type]
    with pytest.raises(ValueError, match="poll_interval"):
        FlagshipClientProvider(app_id="app", account_id="acct", poll_interval=-1)
    with pytest.raises(ValueError, match="fallback_poll_interval"):
        FlagshipClientProvider(app_id="app", account_id="acct", fallback_poll_interval=float("nan"))


def test_interval_defaults_and_the_five_second_minimum(caplog: pytest.LogCaptureFixture) -> None:
    assert public_provider()._interval() == 30.0
    assert auth_provider()._interval() == 60.0
    assert FlagshipClientProvider(ofrep_base_url=PROXY)._interval() == 60.0
    assert auth_provider(fallback_poll_interval=120.0)._interval() == 120.0
    assert auth_provider(change_detection="polling", poll_interval=45.0)._interval() == 45.0
    # Chosen polling without an interval uses the fallback's.
    assert auth_provider(change_detection="polling")._interval() == 60.0
    assert public_provider(change_detection="polling", fallback_poll_interval=20.0)._interval() == 20.0
    assert not messages(caplog, logging.WARNING, "minimum")

    low = auth_provider(change_detection="polling", poll_interval=1.0, fallback_poll_interval=0.5)
    assert low._interval() == 5.0 and low._fallback_poll_interval == 5.0
    assert messages(caplog, logging.WARNING, "minimum") == [
        '[Flagship] "poll_interval" of 1 s is below the 5 s minimum; using 5 s',
        '[Flagship] "fallback_poll_interval" of 0.5 s is below the 5 s minimum; using 5 s',
    ]


def test_poll_interval_is_ignored_without_change_detection_with_a_debug_log(caplog: pytest.LogCaptureFixture) -> None:
    provider = auth_provider(change_detection="none", poll_interval=30.0)
    assert not provider._polls_by_default()
    assert len(messages(caplog, logging.DEBUG, '"poll_interval" is ignored')) == 1


@pytest.mark.parametrize("token", [None, "token"])
@respx.mock
def test_the_stream_fallback_is_off_by_default(token: str | None) -> None:
    route = respx.post(AUTH_BULK if token else PUBLIC_BULK).mock(return_value=bulk([flag("f", True)]))
    provider = FlagshipClientProvider(app_id="app", account_id="acct", base_url=BASE, auth_token=token, retries=0)
    clock = Clock(provider)
    try:
        provider.initialize(EvaluationContext())
        quiet()
        assert route.call_count == 1 and clock.waits == []
        status = provider.change_detection
        reason = "no event stream advertised" if token else "no credentials"
        assert (status.mode, status.fallback, status.reason) == ("none", False, reason)
    finally:
        provider.shutdown()


@pytest.mark.parametrize("token", [None, "token"])
@pytest.mark.parametrize(
    ("options", "interval"),
    [
        ({"stream_fallback": "polling"}, None),
        ({"fallback_poll_interval": 20.0}, 20.0),
        ({"poll_interval": 20.0}, 20.0),
        ({"poll_interval": 20.0, "fallback_poll_interval": 40.0}, 40.0),
    ],
)
@respx.mock
def test_the_stream_fallback_or_an_interval_turns_polling_on(
    token: str | None, options: dict[str, Any], interval: float | None
) -> None:
    route = respx.post(AUTH_BULK if token else PUBLIC_BULK).mock(return_value=bulk([flag("f", True)]))
    provider = FlagshipClientProvider(
        app_id="app", account_id="acct", base_url=BASE, auth_token=token, retries=0, **options
    )
    expected = interval or (60.0 if token else 30.0)
    clock = Clock(provider)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: bool(clock.timed))
        assert expected * 0.9 <= clock.timed[-1] <= expected * 1.1
        assert (provider.change_detection.mode, provider.change_detection.fallback) == ("polling", True)
        clock.tick()
        wait_for(lambda: route.call_count == 2)
    finally:
        provider.shutdown()


def test_an_explicit_stream_fallback_none_wins_over_an_interval() -> None:
    provider = auth_provider(stream_fallback="none", poll_interval=20.0, fallback_poll_interval=20.0)
    assert not provider._polls_by_default()


# ── Case 1: no credentials ───────────────────────────────────────────────────


@respx.mock
def test_public_provider_polls_every_30s_with_jitter_and_reports_one_change() -> None:
    responses = iter(
        [
            bulk([flag("a", 1), flag("b", "x")]),
            httpx.Response(304),
            bulk([flag("a", 2), flag("b", "x")], version="v2", etag='"e2"'),
            httpx.Response(304),
        ]
    )
    route = respx.post(PUBLIC_BULK).mock(side_effect=lambda _request: next(responses))
    provider = public_provider()
    clock = Clock(provider)
    seen = record(provider)
    observed: list[int] = []
    provider.attach(
        lambda _provider, kind, details: (
            (observed.append(provider.resolve_integer_details("a", 0).value), seen.append((kind, details)))
            if kind == CHANGED
            else seen.append((kind, details))
        )
    )
    try:
        provider.initialize(EvaluationContext(targeting_key="user-1"))
        assert provider.change_detection == ChangeDetectionStatus(
            access="public",
            mode="polling",
            fallback=True,
            reason="no credentials",
            since=provider.change_detection.since,
        )
        for expected in (2, 3, 4):
            clock.tick()
            wait_for(lambda expected=expected: route.call_count == expected)
        wait_for(lambda: len(clock.timed) == 4)
        # Every wait is the 30 s interval with ±10% jitter, and they are not all identical.
        assert all(27.0 <= delay <= 33.0 for delay in clock.timed)
        assert len(set(clock.timed)) > 1
        assert "if-none-match" not in route.calls[0].request.headers
        assert route.calls[1].request.headers["if-none-match"] == '"e1"'
        assert route.calls[3].request.headers["if-none-match"] == '"e2"'
        assert json.loads(route.calls[2].request.content) == {"context": {"targetingKey": "user-1"}}
        # One event, after the cache was updated, naming only the flag that changed.
        assert kinds(seen) == [CHANGED]
        assert seen[0][1].flags_changed == ["a"]
        assert observed == [2]
    finally:
        provider.shutdown()


@respx.mock
def test_public_provider_with_stream_fallback_none_makes_no_background_requests(
    caplog: pytest.LogCaptureFixture,
) -> None:
    route = respx.post(PUBLIC_BULK).mock(return_value=bulk([flag("f", True)]))
    provider = public_provider(stream_fallback="none")
    clock = Clock(provider)
    try:
        provider.initialize(EvaluationContext())
        quiet()
        assert route.call_count == 1
        assert clock.waits == []
        assert not [thread for thread in provider._threads if thread.is_alive()]
        status = provider.change_detection
        assert (status.mode, status.fallback, status.reason) == ("none", False, "no credentials")
    finally:
        provider.shutdown()
    assert messages(caplog, logging.INFO, PUBLIC_MODE_LOG) == [
        "[Flagship] No credentials configured: evaluating public flags only, and not refreshing in the background. "
        "Pass auth_token to evaluate every flag and stream changes."
    ]


@respx.mock
def test_unchanged_poll_and_metadata_only_change_fire_nothing() -> None:
    responses = iter(
        [
            bulk([flag("f", True)]),
            httpx.Response(304),
            # Same evaluations under a new version and ETag: the cache moves on, no event.
            bulk([flag("f", True)], version="v2", etag='"e2"'),
            httpx.Response(304),
        ]
    )
    route = respx.post(PUBLIC_BULK).mock(side_effect=lambda _request: next(responses))
    provider = public_provider()
    clock = Clock(provider)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        for expected in (2, 3, 4):
            clock.tick()
            wait_for(lambda expected=expected: route.call_count == expected)
        wait_for(lambda: len(clock.timed) == 4)
        assert seen == []
        assert route.calls[3].request.headers["if-none-match"] == '"e2"'
    finally:
        provider.shutdown()


@pytest.mark.parametrize(
    ("failure", "message"),
    [
        (httpx.Response(429, headers={"Retry-After": "7"}), "Rate limited; retrying in 7 s"),
        (
            httpx.Response(503, headers={"Retry-After": "7"}),
            "Public evaluation is disabled for this app; retrying in 7 s",
        ),
    ],
    ids=["429", "503_kill_switch"],
)
@respx.mock
def test_public_retry_after_is_stale_waits_and_recovers(failure: httpx.Response, message: str) -> None:
    responses = iter([bulk([flag("f", True)]), failure, httpx.Response(304), httpx.Response(304)])
    route = respx.post(PUBLIC_BULK).mock(side_effect=lambda _request: next(responses))
    # Retries are on, to show that a server-paced failure is never retried at once.
    provider = FlagshipClientProvider(
        app_id="app", account_id="acct", base_url=BASE, retries=3, retry_delay=0.0, stream_fallback="polling"
    )
    clock = Clock(provider)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        clock.tick()
        wait_for(lambda: kinds(seen) == [STALE])
        assert seen[0][1].message == message
        assert route.call_count == 2
        assert provider.resolve_boolean_details("f", False).value is True
        wait_for(lambda: len(clock.timed) == 2)
        # The next poll waits for Retry-After, not for the polling interval.
        assert 6.5 <= clock.timed[1] <= 7.0

        # The server's pause also applies to any other refresh until it runs out.
        provider._blocked_until = 0.0
        clock.tick()
        wait_for(lambda: kinds(seen) == [STALE, READY])
        assert route.call_count == 3
        wait_for(lambda: len(clock.timed) == 3)
        assert 27.0 <= clock.timed[2] <= 33.0
    finally:
        provider.shutdown()


@pytest.mark.parametrize("failure", [httpx.Response(503), httpx.ConnectError("down"), httpx.ReadTimeout("slow")])
@respx.mock
def test_public_transient_failures_are_stale_and_back_off_to_five_minutes(failure: Any) -> None:
    failing = True
    calls = itertools.count()

    def handler(_request: httpx.Request) -> httpx.Response:
        if next(calls) == 0:
            return bulk([flag("f", True)])
        if failing:
            if isinstance(failure, Exception):
                raise failure
            return failure
        return httpx.Response(304)

    route = respx.post(PUBLIC_BULK).mock(side_effect=handler)
    provider = public_provider()
    clock = Clock(provider)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        for expected in range(2, 8):
            clock.tick()
            wait_for(lambda expected=expected: route.call_count == expected)
        wait_for(lambda: len(clock.timed) == 7)
        assert kinds(seen) == [STALE]
        assert provider.resolve_boolean_details("f", False).value is True
        # Starts from the 30 s interval, doubles, and stops at 300 s; ±10% jitter throughout.
        for delay, expected in zip(clock.timed, (30, 30, 60, 120, 240, 300, 300), strict=True):
            assert expected * 0.9 <= delay <= expected * 1.1

        failing = False
        clock.tick()
        wait_for(lambda: kinds(seen) == [STALE, READY])
        wait_for(lambda: len(clock.timed) == 8)
        assert 27.0 <= clock.timed[7] <= 33.0
    finally:
        provider.shutdown()


@respx.mock
def test_app_without_public_flags_is_a_non_fatal_error_and_a_flag_made_public_is_picked_up() -> None:
    public = False

    def handler(_request: httpx.Request) -> httpx.Response:
        return bulk([flag("f", True)]) if public else httpx.Response(401)

    route = respx.post(PUBLIC_BULK).mock(side_effect=handler)
    provider = public_provider()
    clock = Clock(provider)
    seen = record(provider)
    try:
        with pytest.raises(GeneralError) as raised:
            provider.initialize(EvaluationContext())
        assert raised.value.error_message == (
            "This app has no public flags, or doesn't exist. Mark a flag public, check account_id and app_id, "
            "or pass auth_token to evaluate private flags."
        )
        assert raised.value.error_code == ErrorCode.GENERAL
        with pytest.raises(FlagNotFoundError) as missing:
            provider.resolve_boolean_details("f", False)
        assert missing.value.error_message == NOT_PUBLIC

        # Still polling, at five times the interval.
        clock.tick()
        wait_for(lambda: route.call_count == 2)
        wait_for(lambda: len(clock.timed) == 2)
        assert all(135.0 <= delay <= 165.0 for delay in clock.timed)
        assert seen == []

        public = True
        clock.tick()
        wait_for(lambda: kinds(seen) == [READY, CHANGED])
        assert seen[1][1].flags_changed == ["f"]
        assert provider.resolve_boolean_details("f", False).value is True
        wait_for(lambda: len(clock.timed) == 3)
        assert 27.0 <= clock.timed[2] <= 33.0
    finally:
        provider.shutdown()


@respx.mock
def test_app_without_public_flags_polls_no_faster_than_every_two_minutes() -> None:
    respx.post(PUBLIC_BULK).mock(return_value=httpx.Response(401))
    provider = public_provider(fallback_poll_interval=5.0)
    clock = Clock(provider)
    try:
        with pytest.raises(GeneralError):
            provider.initialize(EvaluationContext())
        wait_for(lambda: len(clock.timed) == 1)
        # Two minutes is a floor: jitter spreads the polls above it, never below.
        assert 120.0 <= clock.timed[0] <= 132.0
        provider._no_public_flags = True
        assert all(120.0 <= (provider._next_poll_delay() or 0.0) <= 132.0 for _ in range(500))
    finally:
        provider.shutdown()


@respx.mock
def test_openfeature_reports_error_not_fatal_for_an_app_without_public_flags() -> None:
    public = False
    respx.post(PUBLIC_BULK).mock(
        side_effect=lambda _request: bulk([flag("f", True)]) if public else httpx.Response(401)
    )
    provider = public_provider()
    clock = Clock(provider)
    client = api.get_client("no-public-flags")
    try:
        with pytest.raises(GeneralError):
            api.set_provider_and_wait(provider, "no-public-flags")
        assert client.get_provider_status() == ProviderStatus.ERROR
        details = client.get_boolean_details("f", False)
        assert (details.value, details.error_code, details.error_message) == (
            False,
            ErrorCode.FLAG_NOT_FOUND,
            NOT_PUBLIC,
        )
        public = True
        clock.tick()
        wait_for(lambda: client.get_provider_status() == ProviderStatus.READY)
        assert client.get_boolean_value("f", False) is True
    finally:
        api.clear_providers()


@respx.mock
def test_401_after_a_success_clears_the_cache_and_keeps_polling_slowly() -> None:
    state = "public"

    def handler(_request: httpx.Request) -> httpx.Response:
        return bulk([flag("f", True)]) if state == "public" else httpx.Response(401)

    route = respx.post(PUBLIC_BULK).mock(side_effect=handler)
    provider = public_provider()
    clock = Clock(provider)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        assert provider.resolve_boolean_details("f", False).value is True

        state = "private"
        clock.tick()
        wait_for(lambda: kinds(seen) == [ERROR])
        assert seen[0][1].message == "No public flags remain"
        assert seen[0][1].error_code != ErrorCode.PROVIDER_FATAL
        with pytest.raises(FlagNotFoundError, match="not public"):
            provider.resolve_boolean_details("f", False)
        wait_for(lambda: len(clock.timed) == 2)
        assert 135.0 <= clock.timed[1] <= 165.0

        # A second 401 changes nothing and reports nothing.
        clock.tick()
        wait_for(lambda: route.call_count == 3)
        assert "if-none-match" not in route.calls[2].request.headers
        assert kinds(seen) == [ERROR]

        state = "public"
        clock.tick()
        wait_for(lambda: kinds(seen) == [ERROR, READY, CHANGED])
        assert provider.resolve_boolean_details("f", False).value is True
    finally:
        provider.shutdown()


@respx.mock
def test_400_is_an_error_with_the_server_message_and_no_retry_until_the_context_changes() -> None:
    calls = itertools.count()

    def handler(request: httpx.Request) -> httpx.Response:
        context = json.loads(request.content)["context"]
        if context.get("targetingKey") == "bad" and next(calls) > 0:
            return httpx.Response(400, json={"errorCode": "INVALID_CONTEXT", "errorDetails": "plan must be a string"})
        return bulk([flag("f", True)])

    route = respx.post(PUBLIC_BULK).mock(side_effect=handler)
    provider = public_provider()
    clock = Clock(provider)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext(targeting_key="bad"))
        clock.tick()
        wait_for(lambda: kinds(seen) == [ERROR])
        assert seen[0][1].message == "plan must be a string"
        assert seen[0][1].error_code != ErrorCode.PROVIDER_FATAL
        # The timer is parked: nothing is scheduled.
        wait_for(lambda: clock.waits[-1] is None)
        quiet()
        assert route.call_count == 2

        provider.identify(EvaluationContext(targeting_key="good"))
        assert route.call_count == 3
        clock.tick()
        wait_for(lambda: route.call_count == 4)
        assert json.loads(route.calls[3].request.content) == {"context": {"targetingKey": "good"}}
    finally:
        provider.shutdown()


@respx.mock
def test_400_at_initialization_raises_and_does_not_poll() -> None:
    route = respx.post(PUBLIC_BULK).mock(return_value=httpx.Response(400, json={"errorDetails": "bad context"}))
    provider = public_provider()
    clock = Clock(provider)
    with pytest.raises(GeneralError, match="bad context"):
        provider.initialize(EvaluationContext())
    quiet()
    assert route.call_count == 1 and clock.waits == []
    with pytest.raises(ProviderNotReadyError):
        provider.resolve_boolean_details("f", False)
    provider.shutdown()


@pytest.mark.parametrize("status", [401, 403, 404, 429, 500, 503])
@respx.mock
def test_public_mode_never_reports_fatal(status: int) -> None:
    responses = iter([bulk([flag("f", True)]), httpx.Response(status), bulk([flag("f", False)], etag='"e2"')])
    route = respx.post(PUBLIC_BULK).mock(side_effect=lambda _request: next(responses))
    provider = public_provider()
    clock = Clock(provider)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        clock.tick()
        wait_for(lambda: route.call_count == 2 and len(seen) == 1)
        assert seen[0][0] in (STALE, ERROR)
        assert seen[0][1].error_code != ErrorCode.PROVIDER_FATAL
        # Polling goes on and the provider recovers without a restart.
        clock.tick()
        wait_for(lambda: READY in kinds(seen) and CHANGED in kinds(seen))
        assert provider.resolve_boolean_details("f", True).value is False
    finally:
        provider.shutdown()


@respx.mock
def test_public_initialization_failure_keeps_polling_until_the_service_answers() -> None:
    responses = iter([httpx.Response(503, headers={"Retry-After": "9"}), bulk([flag("f", True)])])
    route = respx.post(PUBLIC_BULK).mock(side_effect=lambda _request: next(responses))
    provider = public_provider()
    clock = Clock(provider)
    seen = record(provider)
    try:
        with pytest.raises(GeneralError):
            provider.initialize(EvaluationContext())
        with pytest.raises(ProviderNotReadyError):
            provider.resolve_boolean_details("f", False)
        wait_for(lambda: len(clock.timed) == 1)
        assert 8.5 <= clock.timed[0] <= 9.0
        provider._blocked_until = 0.0
        clock.tick()
        wait_for(lambda: kinds(seen) == [READY, CHANGED])
        assert route.call_count == 2
        assert provider.resolve_boolean_details("f", False).value is True
    finally:
        provider.shutdown()


@respx.mock
def test_private_flag_resolves_to_the_default_with_flag_not_found_and_the_public_mode_message() -> None:
    respx.post(PUBLIC_BULK).mock(return_value=bulk([flag("public-flag", "on", reason="TARGETING_MATCH")]))
    provider = public_provider(change_detection="none")
    client = api.get_client("public-mode")
    try:
        api.set_provider_and_wait(provider, "public-mode")
        served = client.get_string_details("public-flag", "off")
        assert (served.value, served.reason, served.error_code) == ("on", "TARGETING_MATCH", None)
        private = client.get_string_details("private-flag", "fallback")
        assert (private.value, private.error_code, private.error_message) == (
            "fallback",
            ErrorCode.FLAG_NOT_FOUND,
            NOT_PUBLIC,
        )
    finally:
        api.clear_providers()


@respx.mock
def test_authenticated_missing_flag_keeps_its_own_message() -> None:
    respx.post(AUTH_BULK).mock(return_value=bulk([]))
    provider = auth_provider(change_detection="none")
    provider.initialize(EvaluationContext())
    with pytest.raises(FlagNotFoundError, match="was not returned by the bulk evaluation"):
        provider.resolve_boolean_details("missing", False)


# ── Case 2: fallback while streams are unavailable ───────────────────────────


@respx.mock
def test_no_event_streams_in_the_bulk_response_starts_authenticated_polling_at_once(
    caplog: pytest.LogCaptureFixture,
) -> None:
    responses = iter(
        [
            bulk([flag("private", 1), flag("public", 1)]),
            httpx.Response(304),
            bulk([flag("private", 2), flag("public", 2)], version="v2", etag='"e2"'),
        ]
    )
    route = respx.post(AUTH_BULK).mock(side_effect=lambda _request: next(responses))
    public = respx.post(PUBLIC_BULK).mock(return_value=bulk([]))
    provider = auth_provider()
    clock = Clock(provider)
    seen = record(provider)
    started = datetime.now(timezone.utc)
    try:
        provider.initialize(EvaluationContext())
        status = provider.change_detection
        assert (status.access, status.mode, status.fallback, status.reason) == (
            "authenticated",
            "polling",
            True,
            "no event stream advertised",
        )
        assert started <= status.since <= datetime.now(timezone.utc)
        for expected in (2, 3):
            clock.tick()
            wait_for(lambda expected=expected: route.call_count == expected)
        wait_for(lambda: len(clock.timed) == 3)
        # The authenticated default: 60 s with ±10% jitter.
        assert all(54.0 <= delay <= 66.0 for delay in clock.timed)
        for call in route.calls:
            assert call.request.headers["authorization"] == "Bearer token"
            # Every request, including each poll, asks for streams.
            assert call.request.headers["flagship-event-stream"] == "sse"
        assert route.calls[1].request.headers["if-none-match"] == '"e1"'
        assert kinds(seen) == [CHANGED]
        assert seen[0][1].flags_changed == ["private", "public"]
        assert public.call_count == 0
    finally:
        provider.shutdown()
    # One log when the fallback starts, none per poll.
    assert messages(caplog, logging.WARNING, "") == [
        "[Flagship] Real-time updates are unavailable (no event stream advertised). "
        "Polling every 60 s until they resume."
    ]


@respx.mock
def test_fallback_poll_interval_sets_the_fallback_cadence(caplog: pytest.LogCaptureFixture) -> None:
    respx.post(AUTH_BULK).mock(return_value=bulk([]))
    provider = auth_provider(fallback_poll_interval=120.0)
    clock = Clock(provider)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: len(clock.timed) == 1)
        assert 108.0 <= clock.timed[0] <= 132.0
    finally:
        provider.shutdown()
    assert "Polling every 120 s until they resume." in messages(caplog, logging.WARNING, "Real-time")[0]


def lost_at(provider: FlagshipClientProvider, stream: respx.Route) -> list[tuple[str, int]]:
    """Record the reason and the number of stream attempts made each time the stream is declared lost."""
    lost: list[tuple[str, int]] = []
    original = provider._stream_lost

    def spy(reason: str, epoch: int) -> None:
        # Record after the provider has acted, so a test that sees the entry also sees the new status.
        attempts = stream.call_count
        original(reason, epoch)
        lost.append((reason, attempts))

    provider._stream_lost = spy  # type: ignore[method-assign]
    return lost


@respx.mock
def test_stream_429_starts_the_fallback_on_the_first_refusal(caplog: pytest.LogCaptureFixture) -> None:
    route = respx.post(AUTH_BULK).mock(return_value=bulk([flag("f", True)], streams=STREAMS))
    stream = respx.get(f"{STREAM}?ticket=t").mock(return_value=httpx.Response(429))
    provider = auth_provider()
    clock = Clock(provider)
    lost = lost_at(provider, stream)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: bool(lost))
        assert lost[0] == ("stream capacity reached", 1)
        status = provider.change_detection
        assert (status.mode, status.fallback, status.reason) == ("polling", True, "stream capacity reached")
        wait_for(lambda: bool(clock.timed))
        assert 54.0 <= clock.timed[-1] <= 66.0
        before = route.call_count
        clock.tick()
        wait_for(lambda: route.call_count > before)
        # Polling keeps the cache current, so a missing stream is not a stale provider.
        assert STALE not in kinds(seen)
    finally:
        provider.shutdown()
    assert messages(caplog, logging.WARNING, "Real-time") == [
        "[Flagship] Real-time updates are unavailable (stream capacity reached). Polling every 60 s until they resume."
    ]


@pytest.mark.parametrize("failure", [httpx.Response(503), httpx.ConnectError("stream host down")])
@respx.mock
def test_stream_503_or_network_failure_starts_the_fallback_after_the_second_failure(failure: Any) -> None:
    def refuse(_request: httpx.Request) -> httpx.Response:
        if isinstance(failure, Exception):
            raise failure
        return failure

    respx.post(AUTH_BULK).mock(return_value=bulk([flag("f", True)], streams=STREAMS))
    stream = respx.get(f"{STREAM}?ticket=t").mock(side_effect=refuse)
    provider = auth_provider()
    clock = Clock(provider)
    lost = lost_at(provider, stream)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: bool(lost))
        assert lost[0] == ("stream unavailable", 2)
        assert provider.change_detection.fallback is True
        wait_for(lambda: bool(clock.timed))
        # Between polls the stream keeps being retried.
        wait_for(lambda: stream.call_count >= 4)
        # Later failures keep the first reason, and the status does not flap.
        assert {reason for reason, _ in lost} == {"stream unavailable"}
        status = provider.change_detection
        assert (status.mode, status.fallback, status.reason) == ("polling", True, "stream unavailable")
    finally:
        provider.shutdown()


@respx.mock
def test_failed_rediscovery_counts_towards_the_two_failures() -> None:
    responses = itertools.chain([bulk([flag("f", True)], streams=STREAMS)], itertools.repeat(httpx.Response(503)))
    respx.post(AUTH_BULK).mock(side_effect=lambda _request: next(responses))
    # The stream opens once and drops; after that the API cannot be reached to get a new ticket.
    stream = respx.get(f"{STREAM}?ticket=t").mock(side_effect=lambda _request: open_stream(hold=False))
    provider = auth_provider()
    Clock(provider)
    lost = lost_at(provider, stream)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: bool(lost))
        assert lost[0] == ("stream unavailable", 1)
        assert provider.change_detection.mode == "polling"
    finally:
        provider.shutdown()


@respx.mock
def test_fallback_poll_that_advertises_streams_connects_at_once_and_polling_stops(
    caplog: pytest.LogCaptureFixture,
) -> None:
    advertise = False

    def handler(_request: httpx.Request) -> httpx.Response:
        return bulk([flag("f", True)], streams=STREAMS if advertise else None)

    route = respx.post(AUTH_BULK).mock(side_effect=handler)
    stream = respx.get(f"{STREAM}?ticket=t").mock(side_effect=lambda _request: open_stream())
    provider = auth_provider()
    clock = Clock(provider)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        assert provider.change_detection.mode == "polling"
        lost_since = provider.change_detection.since
        clock.tick()
        wait_for(lambda: route.call_count == 2)
        assert stream.call_count == 0

        advertise = True
        clock.tick()
        wait_for(lambda: stream.call_count == 1)
        wait_for(lambda: provider.change_detection.mode == "stream")
        status = provider.change_detection
        assert (status.fallback, status.reason) == (False, None)
        assert status.since >= lost_since
        # The timer is parked, and no extra refetch follows the reconnect.
        wait_for(lambda: clock.waits[-1] is None)
        polled = route.call_count
        clock.tick()
        quiet()
        assert route.call_count == polled == 3
        assert seen == []
    finally:
        provider.shutdown()
    assert messages(caplog, logging.INFO, "Real-time") == ["[Flagship] Real-time updates resumed."]
    assert len(messages(caplog, logging.WARNING, "Real-time")) == 1


@respx.mock
def test_fallback_poll_hands_fresh_streams_to_a_session_that_is_waiting_to_retry(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    healthy = False
    tickets = itertools.count(1)

    def handler(_request: httpx.Request) -> httpx.Response:
        return bulk([flag("f", True)], streams=[{"type": "sse", "url": f"{STREAM}?ticket={next(tickets)}"}])

    route = respx.post(AUTH_BULK).mock(side_effect=handler)
    stream = respx.get(url__regex=rf"{STREAM}\?ticket=\d+").mock(
        side_effect=lambda _request: open_stream() if healthy else httpx.Response(503)
    )
    provider = auth_provider()
    clock = Clock(provider)
    lost = lost_at(provider, stream)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: bool(lost))
        # From here on the session's retry wait only ends when a poll hands it descriptors.
        session = provider._session
        assert session is not None
        parked = threading.Event()
        timed_wait = session._retry_now.wait

        def wait_for_an_offer(timeout: float | None = None) -> bool:
            parked.set()
            return timed_wait(30.0)

        monkeypatch.setattr(session._retry_now, "wait", wait_for_an_offer)
        wait_for(parked.is_set)
        wait_for(lambda: bool(clock.timed))
        attempts = stream.call_count
        polls = route.call_count
        healthy = True
        clock.tick()
        wait_for(lambda: stream.call_count == attempts + 1)
        wait_for(lambda: provider.change_detection.mode == "stream")
        # The poll's own descriptors were used: no separate rediscovery request was needed.
        assert route.call_count == polls + 1
        assert str(stream.calls[-1].request.url).endswith(f"ticket={route.call_count}")
    finally:
        provider.shutdown()
    assert messages(caplog, logging.INFO, "Real-time") == ["[Flagship] Real-time updates resumed."]


@respx.mock
def test_a_stream_that_drops_once_and_reconnects_at_once_never_starts_polling(
    caplog: pytest.LogCaptureFixture,
) -> None:
    route = respx.post(AUTH_BULK).mock(return_value=bulk([flag("f", True)], streams=STREAMS))
    attempts = itertools.count()
    # The first connection drops right away; the second stays open.
    stream = respx.get(f"{STREAM}?ticket=t").mock(side_effect=lambda _request: open_stream(hold=next(attempts) > 0))
    provider = auth_provider()
    clock = Clock(provider)
    lost = lost_at(provider, stream)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: stream.call_count == 2)
        wait_for(lambda: provider._session is not None and provider._session.connected)
        quiet()
        assert lost == []
        assert clock.timed == []
        # Initialization, then one rediscovery for the reconnect: no polls.
        assert route.call_count == 2
        status = provider.change_detection
        assert (status.mode, status.fallback, status.reason) == ("stream", False, None)
    finally:
        provider.shutdown()
    assert not messages(caplog, logging.WARNING, "Real-time")
    assert not messages(caplog, logging.INFO, "Real-time")


@respx.mock
def test_stream_fallback_none_waits_for_streams_without_polling(caplog: pytest.LogCaptureFixture) -> None:
    route = respx.post(AUTH_BULK).mock(return_value=bulk([flag("f", True)], streams=STREAMS))
    stream = respx.get(f"{STREAM}?ticket=t").mock(return_value=httpx.Response(503))
    provider = auth_provider(stream_fallback="none")
    clock = Clock(provider)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: stream.call_count >= 4)
        # As before: the provider is stale while the stream is down, and only reconnects are attempted.
        assert STALE in kinds(seen)
        assert clock.waits == []
        assert all(call.request.headers.get("if-none-match") is None for call in route.calls)
        status = provider.change_detection
        assert (status.mode, status.fallback, status.reason) == ("none", False, "stream unavailable")
    finally:
        provider.shutdown()
    assert messages(caplog, logging.WARNING, "Real-time") == [
        '[Flagship] Real-time updates are unavailable (stream unavailable). Not polling, because stream_fallback is "none".'
    ]


@respx.mock
def test_stream_fallback_none_without_advertised_streams_makes_no_background_requests() -> None:
    route = respx.post(AUTH_BULK).mock(return_value=bulk([flag("f", True)]))
    provider = auth_provider(stream_fallback="none")
    clock = Clock(provider)
    try:
        provider.initialize(EvaluationContext())
        quiet()
        assert route.call_count == 1 and clock.waits == []
        assert provider.change_detection.mode == "none"
    finally:
        provider.shutdown()


@pytest.mark.parametrize("status", [401, 403])
@respx.mock
def test_fallback_poll_401_or_403_is_fatal_with_credentials(status: int) -> None:
    responses = iter([bulk([flag("f", True)]), httpx.Response(status)])
    route = respx.post(AUTH_BULK).mock(side_effect=lambda _request: next(responses))
    provider = auth_provider()
    clock = Clock(provider)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        clock.tick()
        wait_for(lambda: kinds(seen) == [ERROR])
        assert seen[0][1].error_code == ErrorCode.PROVIDER_FATAL
        clock.tick()
        quiet()
        assert route.call_count == 2
        assert not [thread for thread in provider._threads if thread.is_alive()]
    finally:
        provider.shutdown()


@respx.mock
def test_fallback_poll_failures_are_stale_honour_retry_after_back_off_and_recover() -> None:
    responses = iter(
        [
            bulk([flag("f", True)]),
            httpx.Response(429, headers={"Retry-After": "12"}),
            httpx.Response(503, headers={"Retry-After": "4"}),
            httpx.Response(503),
            httpx.Response(304),
        ]
    )
    route = respx.post(AUTH_BULK).mock(side_effect=lambda _request: next(responses))
    provider = auth_provider()
    clock = Clock(provider)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        for expected in (2, 3, 4):
            clock.tick()
            wait_for(lambda expected=expected: route.call_count == expected)
            wait_for(lambda expected=expected: len(clock.timed) == expected)
            provider._blocked_until = 0.0
        assert kinds(seen) == [STALE]
        assert seen[0][1].message == "Rate limited; retrying in 12 s"
        assert 11.5 <= clock.timed[1] <= 12.0
        assert 3.5 <= clock.timed[2] <= 4.0
        # Third failure in a row, with no Retry-After: 60 s doubled twice.
        assert 216.0 <= clock.timed[3] <= 264.0
        clock.tick()
        wait_for(lambda: kinds(seen) == [STALE, READY])
        wait_for(lambda: len(clock.timed) == 5)
        assert 54.0 <= clock.timed[4] <= 66.0
    finally:
        provider.shutdown()


@respx.mock
def test_no_request_during_fallback_goes_to_the_public_endpoint() -> None:
    requests: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        requests.append(request)
        return bulk([flag("f", len(requests))], etag=f'"e{len(requests)}"', streams=STREAMS)

    respx.route(host="api.example.com").mock(side_effect=handler)
    stream = respx.get(f"{STREAM}?ticket=t").mock(return_value=httpx.Response(503))
    provider = auth_provider()
    clock = Clock(provider)
    lost = lost_at(provider, stream)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: bool(lost))
        for _ in range(3):
            before = len(requests)
            clock.tick()
            wait_for(lambda before=before: len(requests) > before)
        assert len(requests) >= 5
        for request in requests:
            assert str(request.url).split("?")[0] == AUTH_BULK
            assert request.headers["authorization"] == "Bearer token"
    finally:
        provider.shutdown()


# ── Case 3: polling instead of streams ───────────────────────────────────────


@pytest.mark.parametrize(
    ("make", "url", "authorized"),
    [(auth_provider, AUTH_BULK, True), (public_provider, PUBLIC_BULK, False)],
    ids=["with_credentials", "without_credentials"],
)
@respx.mock
def test_chosen_polling_uses_the_access_modes_endpoint_and_never_opens_a_stream(
    make: Callable[..., FlagshipClientProvider], url: str, authorized: bool, caplog: pytest.LogCaptureFixture
) -> None:
    responses = iter(
        [
            bulk([flag("f", 1)], streams=STREAMS),
            httpx.Response(304),
            bulk([flag("f", 2)], etag='"e2"', streams=STREAMS),
        ]
    )
    route = respx.post(url).mock(side_effect=lambda _request: next(responses))
    stream = respx.get(f"{STREAM}?ticket=t").mock(side_effect=lambda _request: open_stream())
    provider = make(change_detection="polling", poll_interval=40.0, stream_fallback="none")
    clock = Clock(provider)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        status = provider.change_detection
        assert (status.mode, status.fallback, status.reason) == ("polling", False, None)
        for expected in (2, 3):
            clock.tick()
            wait_for(lambda expected=expected: route.call_count == expected)
        wait_for(lambda: len(clock.timed) == 3)
        assert all(36.0 <= delay <= 44.0 for delay in clock.timed)
        assert kinds(seen) == [CHANGED]
        assert stream.call_count == 0 and provider._session is None
        for call in route.calls:
            assert ("authorization" in call.request.headers) is authorized
            assert "flagship-event-stream" not in call.request.headers
        assert route.calls[1].request.headers["if-none-match"] == '"e1"'
    finally:
        provider.shutdown()
    assert not messages(caplog, logging.WARNING, "")
    assert len(messages(caplog, logging.INFO, PUBLIC_MODE_LOG)) == (0 if authorized else 1)


@respx.mock
def test_change_detection_none_never_refreshes_in_the_background() -> None:
    route = respx.post(AUTH_BULK).mock(return_value=bulk([flag("f", 1)], streams=STREAMS))
    stream = respx.get(f"{STREAM}?ticket=t").mock(side_effect=lambda _request: open_stream())
    provider = auth_provider(change_detection="none", poll_interval=30.0, fallback_poll_interval=30.0)
    clock = Clock(provider)
    try:
        provider.initialize(EvaluationContext())
        quiet()
        assert route.call_count == 1 and stream.call_count == 0 and clock.waits == []
        status = provider.change_detection
        assert (status.mode, status.fallback, status.reason) == ("none", False, None)
    finally:
        provider.shutdown()


# ── Case 4: behind a backend proxy ───────────────────────────────────────────


@respx.mock
def test_proxied_provider_streams_and_refetches_through_the_proxy(caplog: pytest.LogCaptureFixture) -> None:
    requests: list[httpx.Request] = []

    def proxy(request: httpx.Request) -> httpx.Response:
        requests.append(request)
        if request.url.params.get("flagConfigEtag") == "v2":
            return bulk([flag("private", 2)], version="v2", etag='"e2"')
        return bulk([flag("private", 1)], streams=STREAMS)

    respx.post(PROXY_BULK).mock(side_effect=proxy)
    # The stream host is reached directly, not through the proxy.
    stream = respx.get(f"{STREAM}?ticket=t").mock(
        side_effect=lambda _request: open_stream([{"type": "refetchEvaluation", "etag": "v2"}])
    )
    provider = FlagshipClientProvider(ofrep_base_url=PROXY, retries=0, stream_fallback="polling")
    clock = Clock(provider)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: CHANGED in kinds(seen))
        assert provider.resolve_integer_details("private", 0).value == 2
        assert requests[0].headers["flagship-event-stream"] == "sse"
        assert "authorization" not in requests[0].headers
        assert stream.call_count == 1
        status = provider.change_detection
        assert (status.access, status.mode, status.fallback, status.reason) == ("proxied", "stream", False, None)
        assert clock.timed == []
    finally:
        provider.shutdown()
    assert not messages(caplog, logging.INFO, PUBLIC_MODE_LOG)
    assert not messages(caplog, logging.WARNING, "")


@respx.mock
def test_proxy_that_drops_the_stream_header_is_polled_and_warned_about_once(caplog: pytest.LogCaptureFixture) -> None:
    polls = itertools.count()

    def proxy(request: httpx.Request) -> httpx.Response:
        # The proxy forwards everything except the stream discovery header.
        if "if-none-match" not in request.headers:
            return bulk([flag("f", 1)])
        return bulk([flag("f", 2)], etag='"e2"') if next(polls) == 0 else httpx.Response(304)

    route = respx.post(PROXY_BULK).mock(side_effect=proxy)
    public = respx.post(PUBLIC_BULK).mock(return_value=bulk([]))
    provider = FlagshipClientProvider(ofrep_base_url=PROXY, retries=0, stream_fallback="polling")
    clock = Clock(provider)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        status = provider.change_detection
        assert (status.access, status.mode, status.fallback, status.reason) == (
            "proxied",
            "polling",
            True,
            "no event stream advertised",
        )
        for expected in (2, 3):
            clock.tick()
            wait_for(lambda expected=expected: route.call_count == expected)
        wait_for(lambda: len(clock.timed) == 3)
        assert all(54.0 <= delay <= 66.0 for delay in clock.timed)
        assert kinds(seen) == [CHANGED]
        # A new context starts over; the proxy is still not warned about twice.
        provider.identify(EvaluationContext(targeting_key="user-2"))
        assert public.call_count == 0
    finally:
        provider.shutdown()
    assert messages(caplog, logging.WARNING, "") == [
        "[Flagship] The response from ofrep_base_url advertised no event stream, so changes are polled every 60 s. "
        "If this is a proxy, forward the Flagship-Event-Stream and Origin headers and return the body unchanged."
    ]
    assert not messages(caplog, logging.INFO, PUBLIC_MODE_LOG)


@respx.mock
def test_proxied_provider_with_streams_blocked_polls_through_the_proxy() -> None:
    requests: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        requests.append(request)
        return bulk([flag("f", len(requests))], etag=f'"e{len(requests)}"', streams=STREAMS)

    respx.post(url__regex=r"https://(shop\.example\.com|api\.example\.com|api\.cloudflare\.com)/.*").mock(
        side_effect=handler
    )
    stream = respx.get(f"{STREAM}?ticket=t").mock(return_value=httpx.Response(429))
    provider = FlagshipClientProvider(endpoint=f"{PROXY}/evaluate", retries=0, stream_fallback="polling")
    clock = Clock(provider)
    lost = lost_at(provider, stream)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: bool(lost))
        before = len(requests)
        clock.tick()
        wait_for(lambda: len(requests) > before and CHANGED in kinds(seen))
        assert all(str(request.url).split("?")[0] == PROXY_BULK for request in requests)
        status = provider.change_detection
        assert (status.access, status.mode, status.fallback) == ("proxied", "polling", True)
    finally:
        provider.shutdown()


# ── Observability ────────────────────────────────────────────────────────────


def test_change_detection_is_read_only_and_reports_not_initialized_before_initialize() -> None:
    provider = auth_provider()
    status = provider.change_detection
    assert isinstance(status, ChangeDetectionStatus)
    # Nothing streams or polls yet, whatever the configuration.
    assert (status.access, status.mode, status.fallback, status.reason) == (
        "authenticated",
        "none",
        False,
        "not initialized",
    )
    assert public_provider().change_detection.reason == "not initialized"
    assert auth_provider(change_detection="polling").change_detection.mode == "none"
    assert status.since.tzinfo is not None
    with pytest.raises(AttributeError):
        provider.change_detection = status  # type: ignore[misc]
    with pytest.raises(AttributeError):
        status.mode = "polling"  # type: ignore[misc]


@respx.mock
def test_telemetry_hook_records_access_and_change_detection_mode() -> None:
    respx.post(PUBLIC_BULK).mock(return_value=bulk([flag("f", True)]))
    respx.post(AUTH_BULK).mock(return_value=bulk([flag("f", True)]))
    events: list[TelemetryEvent] = []
    hook = TelemetryHook(events.append)
    try:
        api.set_provider_and_wait(public_provider(), "telemetry-public")
        api.set_provider_and_wait(auth_provider(change_detection="none"), "telemetry-authenticated")
        for domain in ("telemetry-public", "telemetry-authenticated"):
            client = api.get_client(domain)
            client.add_hooks([hook])
            client.get_boolean_value("f", False)
            client.get_boolean_value("missing", False)
        assert [(event.type, event.access, event.change_detection_mode) for event in events] == [
            ("evaluation", "public", "polling"),
            ("error", "public", "polling"),
            ("evaluation", "authenticated", "none"),
            ("error", "authenticated", "none"),
        ]
    finally:
        api.clear_providers()


def test_telemetry_hook_accepts_an_explicit_provider_and_tolerates_other_providers() -> None:
    from openfeature.flag_evaluation import FlagEvaluationDetails, FlagType
    from openfeature.hook import HookContext

    context = HookContext(
        flag_key="f", flag_type=FlagType.BOOLEAN, default_value=False, evaluation_context=EvaluationContext()
    )
    events: list[TelemetryEvent] = []
    TelemetryHook(events.append, provider=public_provider(stream_fallback="none")).after(
        context, FlagEvaluationDetails(flag_key="f", value=True), {}
    )
    # The default provider reports no change-detection status.
    TelemetryHook(events.append).after(context, FlagEvaluationDetails(flag_key="f", value=True), {})
    assert [(event.access, event.change_detection_mode) for event in events] == [("public", "none"), (None, None)]


@respx.mock
def test_fallback_runs_on_the_real_timer_and_stops_when_a_stream_opens(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(client_provider_module, "_MIN_POLL_INTERVAL", 0.0)
    advertise = False

    def handler(_request: httpx.Request) -> httpx.Response:
        return bulk([flag("f", True)], streams=STREAMS if advertise else None)

    route = respx.post(AUTH_BULK).mock(side_effect=handler)
    stream = respx.get(f"{STREAM}?ticket=t").mock(side_effect=lambda _request: open_stream())
    provider = auth_provider(fallback_poll_interval=0.02)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: route.call_count >= 4)
        assert stream.call_count == 0
        advertise = True
        wait_for(lambda: provider.change_detection.mode == "stream")
        settled = route.call_count
        quiet(0.2)
        assert route.call_count == settled
        assert stream.call_count == 1
    finally:
        provider.shutdown()


# ── Long outages and unexpected errors ───────────────────────────────────────


@respx.mock
def test_backoff_stays_capped_however_many_refreshes_fail_in_a_row() -> None:
    respx.post(AUTH_BULK).mock(return_value=bulk([flag("f", True)]))
    provider = auth_provider(change_detection="polling", poll_interval=60.0)
    Clock(provider)
    try:
        provider.initialize(EvaluationContext())
        # Days of failures: the delay is still five minutes, not an overflow.
        for failures in (1, 2, 3, 1024, 1025, 100_000):
            provider._poll_failures = failures
            assert provider._backoff() == min(300.0, 60.0 * 2 ** min(failures - 1, 3))
            delay = provider._next_poll_delay()
            assert delay is not None and delay <= 330.0
    finally:
        provider.shutdown()


@respx.mock
def test_a_long_run_of_failed_polls_recovers_when_the_service_returns(monkeypatch: pytest.MonkeyPatch) -> None:
    healthy = True

    def handler(_request: httpx.Request) -> httpx.Response:
        return bulk([flag("f", True)]) if healthy else httpx.Response(500)

    route = respx.post(AUTH_BULK).mock(side_effect=handler)
    provider = auth_provider(change_detection="polling")
    clock = Clock(provider)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        healthy = False
        provider._poll_failures = 1024
        clock.tick()
        wait_for(lambda: route.call_count == 2)
        wait_for(lambda: kinds(seen) == [STALE])
        healthy = True
        clock.tick()
        wait_for(lambda: kinds(seen) == [STALE, READY])
        assert provider._poll_failures == 0
    finally:
        provider.shutdown()


@respx.mock
def test_an_unexpected_error_in_a_poll_does_not_end_polling(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    monkeypatch.setattr(client_provider_module, "_THREAD_ERROR_DELAY", 0.01)
    route = respx.post(AUTH_BULK).mock(return_value=bulk([flag("f", True)]))
    provider = auth_provider(change_detection="polling", logging=True)
    clock = Clock(provider)
    refresh = provider._refresh
    raised = threading.Event()

    def broken(*args: Any, **kwargs: Any) -> Any:
        if not raised.is_set():
            raised.set()
            raise RuntimeError("bug in a refresh")
        return refresh(*args, **kwargs)

    try:
        provider.initialize(EvaluationContext())
        monkeypatch.setattr(provider, "_refresh", broken)
        clock.tick()
        wait_for(raised.is_set)
        wait_for(lambda: len(clock.timed) == 2)
        clock.tick()
        wait_for(lambda: route.call_count == 2)
    finally:
        provider.shutdown()
    assert messages(caplog, logging.WARNING, "Unexpected error while polling: bug in a refresh")


@respx.mock
def test_an_unexpected_error_in_the_stream_session_does_not_end_reconnects(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(client_provider_module, "_THREAD_ERROR_DELAY", 0.01)
    respx.post(AUTH_BULK).mock(return_value=bulk([flag("f", True)], streams=STREAMS))
    stream = respx.get(f"{STREAM}?ticket=t").mock(side_effect=lambda _request: open_stream())
    listen = client_provider_module._StreamSession._listen
    raised = threading.Event()

    def broken(session: Any, urls: list[str]) -> str:
        if not raised.is_set():
            raised.set()
            raise RuntimeError("bug in the session")
        return listen(session, urls)

    monkeypatch.setattr(client_provider_module._StreamSession, "_listen", broken)
    provider = auth_provider()
    Clock(provider)
    try:
        provider.initialize(EvaluationContext())
        wait_for(raised.is_set)
        wait_for(lambda: stream.call_count == 1)
        wait_for(lambda: provider._session is not None and provider._session.connected)
    finally:
        provider.shutdown()


# ── A pending change event when streams go away ──────────────────────────────


@respx.mock
def test_fallback_poll_settles_a_change_event_left_pending_when_streams_stop_being_advertised() -> None:
    state = {"hint_answered": False}
    requests: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        requests.append(request)
        if len(requests) == 1:
            return bulk([flag("f", 1)], streams=STREAMS)
        if "flagConfigEtag" in request.url.params and not state["hint_answered"]:
            # The announced version cannot be confirmed yet.
            return httpx.Response(503)
        # The account no longer gets streams; the configuration has moved on to v3.
        return bulk([flag("f", 3)], version="v3", etag='"e3"')

    respx.post(AUTH_BULK).mock(side_effect=handler)
    # One change event, then the stream ends.
    respx.get(f"{STREAM}?ticket=t").mock(
        side_effect=lambda _request: open_stream([{"type": "refetchEvaluation", "etag": "v2"}], hold=False)
    )
    provider = auth_provider()
    clock = Clock(provider)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: provider.change_detection.reason == "no event stream advertised")
        wait_for(lambda: provider._session is None)
        assert STALE in kinds(seen) and READY not in kinds(seen)
        assert provider._pending_hint is not None
        assert provider.resolve_integer_details("f", 0).value == 3

        # A poll that still cannot confirm the change keeps the provider stale.
        wait_for(lambda: bool(clock.timed))
        before = len(requests)
        clock.tick()
        wait_for(lambda: len(requests) == before + 1)
        assert requests[-1].url.params["flagConfigEtag"] == "v2"
        wait_for(lambda: len(clock.timed) >= 2)
        assert READY not in kinds(seen) and provider._pending_hint is not None

        # Once the server answers, the hint is settled and the provider is ready again.
        state["hint_answered"] = True
        clock.tick()
        wait_for(lambda: READY in kinds(seen))
        assert provider._pending_hint is None
        before = len(requests)
        clock.tick()
        wait_for(lambda: len(requests) == before + 1)
        # Later polls are ordinary ones, and ask for streams again.
        assert "flagConfigEtag" not in requests[-1].url.params
        assert requests[-1].headers["flagship-event-stream"] == "sse"
    finally:
        provider.shutdown()


@respx.mock
def test_descriptors_offered_while_a_stream_is_connecting_or_open_are_never_used_later() -> None:
    tickets = itertools.count(1)
    streams: list[Stream] = []

    def handler(_request: httpx.Request) -> httpx.Response:
        return bulk([flag("f", True)], streams=[{"type": "sse", "url": f"{STREAM}?ticket={next(tickets)}"}])

    def connect(_request: httpx.Request) -> httpx.Response:
        streams.append(Stream())
        return httpx.Response(200, headers={"content-type": "text/event-stream"}, stream=streams[-1])

    route = respx.post(AUTH_BULK).mock(side_effect=handler)
    stream = respx.get(url__regex=rf"{STREAM}\?ticket=\d+").mock(side_effect=connect)
    provider = auth_provider()
    Clock(provider)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: provider._session is not None and provider._session.connected)
        session = provider._session
        assert session is not None
        # A poll that raced the connection hands over descriptors the session has no use for.
        session.offer([{"type": "sse", "url": f"{STREAM}?ticket=999"}])
        assert session._descriptors is None and not session._retry_now.is_set()

        streams[0].close()
        wait_for(lambda: stream.call_count == 2)
        # The reconnect rediscovered: one more bulk request, and its ticket was used.
        assert route.call_count == 2
        assert str(stream.calls[-1].request.url).endswith("ticket=2")
    finally:
        provider.shutdown()
        for held in streams:
            held.close()


# ── An explicit URL that points at the public routes ─────────────────────────


@respx.mock
def test_public_base_url_treats_401_as_no_public_flags_and_keeps_polling() -> None:
    public = {"flags": True}

    def handler(_request: httpx.Request) -> httpx.Response:
        return bulk([flag("f", True)]) if public["flags"] else httpx.Response(401)

    route = respx.post(PUBLIC_BULK).mock(side_effect=handler)
    provider = FlagshipClientProvider(ofrep_base_url=f"{APP}/public", retries=0, stream_fallback="polling")
    clock = Clock(provider)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        assert provider.change_detection.access == "proxied"
        wait_for(lambda: bool(clock.timed))
        public["flags"] = False
        clock.tick()
        wait_for(lambda: kinds(seen) == [ERROR])
        # Not fatal: the cache is cleared and the provider keeps polling, more slowly.
        assert seen[0][1].error_code == ErrorCode.GENERAL
        assert seen[0][1].message == "No public flags remain"
        with pytest.raises(FlagNotFoundError):
            provider.resolve_boolean_details("f", False)
        wait_for(lambda: len(clock.timed) == 2)
        assert 270.0 <= clock.timed[1] <= 330.0
        public["flags"] = True
        polls = route.call_count
        clock.tick()
        wait_for(lambda: route.call_count == polls + 1)
        wait_for(lambda: READY in kinds(seen))
        assert provider.resolve_boolean_details("f", False).value is True
    finally:
        provider.shutdown()


@respx.mock
def test_public_base_url_without_public_flags_at_initialize_is_not_fatal() -> None:
    responses = iter([httpx.Response(401), bulk([flag("f", True)])])
    route = respx.post(PUBLIC_BULK).mock(side_effect=lambda _request: next(responses))
    provider = FlagshipClientProvider(ofrep_base_url=f"{APP}/public", retries=0, stream_fallback="polling")
    clock = Clock(provider)
    seen = record(provider)
    try:
        with pytest.raises(GeneralError, match="no public flags"):
            provider.initialize(EvaluationContext())
        status = provider.change_detection
        assert (status.mode, status.fallback, status.reason) == ("polling", True, "no event stream advertised")
        wait_for(lambda: bool(clock.timed))
        clock.tick()
        wait_for(lambda: route.call_count == 2)
        wait_for(lambda: READY in kinds(seen))
        assert provider.resolve_boolean_details("f", False).value is True
    finally:
        provider.shutdown()


PUBLIC_URL = "https://flags.example.com/open"


@pytest.mark.parametrize(
    ("options", "url"),
    [
        ({"ofrep_base_url": PUBLIC_URL}, f"{PUBLIC_URL}/ofrep/v1/evaluate/flags"),
        ({"endpoint": f"{PUBLIC_URL}/evaluate"}, f"{PUBLIC_URL}/ofrep/v1/evaluate/flags"),
        ({"app_id": "app", "account_id": "acct", "base_url": BASE}, PUBLIC_BULK),
    ],
    ids=["ofrep_base_url", "endpoint", "app_id"],
)
@respx.mock
def test_public_option_uses_public_access_with_any_url(
    options: dict[str, Any], url: str, caplog: pytest.LogCaptureFixture
) -> None:
    answers = iter([bulk([flag("f", True)], streams=STREAMS), httpx.Response(401), bulk([flag("f", True)])])
    route = respx.post(url).mock(side_effect=lambda _request: next(answers))
    stream = respx.get(f"{STREAM}?ticket=t").mock(side_effect=lambda _request: open_stream())
    provider = FlagshipClientProvider(
        public=True,
        auth_token="token",
        headers={"Authorization": "Bearer token", "X-App": "demo"},
        headers_factory=lambda: {"authorization": "Bearer token"},
        retries=0,
        stream_fallback="polling",
        **options,
    )
    clock = Clock(provider)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        status = provider.change_detection
        assert (status.access, status.mode, status.reason) == ("public", "polling", "no credentials")
        assert provider.resolve_boolean_details("f", False).value is True
        wait_for(lambda: bool(clock.timed))
        assert 27.0 <= clock.timed[0] <= 33.0

        clock.tick()
        wait_for(lambda: kinds(seen) == [ERROR])
        assert seen[0][1].error_code == ErrorCode.GENERAL
        with pytest.raises(FlagNotFoundError):
            provider.resolve_boolean_details("f", False)

        clock.tick()
        wait_for(lambda: READY in kinds(seen))
        assert provider.resolve_boolean_details("f", False).value is True

        assert stream.call_count == 0 and route.call_count == 3
        for call in route.calls:
            assert "authorization" not in call.request.headers
            assert "flagship-event-stream" not in call.request.headers
            assert call.request.headers["x-app"] == "demo"
    finally:
        provider.shutdown()
    assert len(messages(caplog, logging.INFO, "Public access selected")) == 1
    assert len(messages(caplog, logging.WARNING, "Credentials are not sent")) == 1


@respx.mock
def test_a_proxy_that_answers_401_is_still_fatal() -> None:
    responses = iter([bulk([flag("f", True)]), httpx.Response(401)])
    respx.post(PROXY_BULK).mock(side_effect=lambda _request: next(responses))
    provider = FlagshipClientProvider(ofrep_base_url=PROXY, retries=0, stream_fallback="polling")
    clock = Clock(provider)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: bool(clock.timed))
        clock.tick()
        wait_for(lambda: kinds(seen) == [ERROR])
        assert seen[0][1].error_code == ErrorCode.PROVIDER_FATAL
    finally:
        provider.shutdown()


# ── Options and status ───────────────────────────────────────────────────────


def test_fallback_poll_interval_of_zero_means_unset(caplog: pytest.LogCaptureFixture) -> None:
    assert auth_provider(fallback_poll_interval=0)._interval() == 60.0
    assert public_provider(fallback_poll_interval=0)._interval() == 30.0
    assert auth_provider(change_detection="polling", poll_interval=0, fallback_poll_interval=0)._interval() == 60.0
    assert not messages(caplog, logging.WARNING, "minimum")


@respx.mock
def test_change_detection_status_follows_the_provider_lifecycle() -> None:
    def reported(provider: FlagshipClientProvider) -> tuple[str, bool, str | None]:
        status = provider.change_detection
        return (status.mode, status.fallback, status.reason)

    # A failed initialize leaves nothing running without polling, and polls with it.
    route = respx.post(AUTH_BULK).mock(return_value=httpx.Response(503))
    waiting = auth_provider(stream_fallback="none")
    with pytest.raises(GeneralError):
        waiting.initialize(EvaluationContext())
    assert reported(waiting) == ("none", False, "not initialized")
    waiting.shutdown()
    provider = auth_provider()
    Clock(provider)
    with pytest.raises(GeneralError):
        provider.initialize(EvaluationContext())
    assert reported(provider) == ("polling", True, "evaluation failed")

    # Streams are in use from the moment a response advertises them.
    route.mock(return_value=bulk([flag("f", True)], streams=STREAMS))
    respx.get(f"{STREAM}?ticket=t").mock(side_effect=lambda _request: open_stream())
    provider.initialize(EvaluationContext())
    assert reported(provider) == ("stream", False, None)
    provider.shutdown()
    assert reported(provider) == ("none", False, "not initialized")

    # Chosen polling, then credentials rejected by a poll: nothing refreshes any more.
    route.mock(return_value=bulk([flag("f", True)]))
    polling = auth_provider(change_detection="polling")
    clock = Clock(polling)
    seen = record(polling)
    try:
        polling.initialize(EvaluationContext())
        assert reported(polling) == ("polling", False, None)
        route.mock(return_value=httpx.Response(401))
        wait_for(lambda: bool(clock.timed))
        clock.tick()
        wait_for(lambda: kinds(seen) == [ERROR])
        assert reported(polling) == ("none", False, "authorization failed")
    finally:
        polling.shutdown()
    assert reported(polling) == ("none", False, "not initialized")


@respx.mock
def test_public_provider_status_is_polling_only_while_it_runs() -> None:
    respx.post(PUBLIC_BULK).mock(return_value=httpx.Response(503))
    provider = public_provider()
    Clock(provider)
    try:
        # Without credentials a failed initialize keeps polling, and says so.
        with pytest.raises(GeneralError):
            provider.initialize(EvaluationContext())
        status = provider.change_detection
        assert (status.mode, status.fallback, status.reason) == ("polling", True, "no credentials")
    finally:
        provider.shutdown()
    assert provider.change_detection.mode == "none"


def test_telemetry_hook_warns_once_when_it_cannot_look_up_the_provider(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    from openfeature.flag_evaluation import FlagEvaluationDetails, FlagType
    from openfeature.hook import HookContext

    import flagship.hooks.telemetry_hook as telemetry_module

    def unavailable(_domain: str | None = None) -> Any:
        raise RuntimeError("no such API")

    monkeypatch.setattr(telemetry_module, "_lookup_warned", False)
    monkeypatch.setattr(api, "get_client", unavailable)
    events: list[TelemetryEvent] = []
    hook = TelemetryHook(events.append)
    context = HookContext("f", FlagType.BOOLEAN, False, EvaluationContext())
    for _ in range(2):
        hook.after(context, FlagEvaluationDetails(flag_key="f", value=True), {})
    assert [(event.access, event.change_detection_mode) for event in events] == [(None, None), (None, None)]
    assert len(messages(caplog, logging.WARNING, "could not look up the provider")) == 1


@respx.mock
def test_a_stream_that_connects_while_the_provider_shuts_down_is_closed() -> None:
    respx.post(AUTH_BULK).mock(return_value=bulk([flag("f", True)], streams=STREAMS))
    connecting = threading.Event()
    release = threading.Event()
    streams: list[Stream] = []

    def connect(_request: httpx.Request) -> httpx.Response:
        connecting.set()
        release.wait(5)
        streams.append(Stream())
        return httpx.Response(200, headers={"content-type": "text/event-stream"}, stream=streams[-1])

    respx.get(f"{STREAM}?ticket=t").mock(side_effect=connect)
    provider = auth_provider()
    Clock(provider)
    provider.initialize(EvaluationContext())
    wait_for(connecting.is_set)
    # Shut down while the connection is still being made, then let it complete.
    threading.Timer(0.05, release.set).start()
    started = time.monotonic()
    provider.shutdown()
    assert time.monotonic() - started < 2.0
    wait_for(lambda: bool(streams) and streams[0].closed.is_set())
