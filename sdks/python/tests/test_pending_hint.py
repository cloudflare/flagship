"""A change event whose hinted refetch is answered with 503 is kept until the server confirms it."""

import json
import threading
import time
from collections.abc import Callable, Iterator
from typing import Any

import httpx
import pytest
import respx
from openfeature.evaluation_context import EvaluationContext
from openfeature.event import ProviderEvent
from openfeature.flag_evaluation import Reason

import flagship.client_provider as client_provider_module
import flagship.provider as provider_module
from flagship import FlagshipClientProvider, FlagshipServerProvider

ENDPOINT = "https://api.example.com/v1/acct/apps/app/evaluate"
BULK = "https://api.example.com/v1/acct/apps/app/ofrep/v1/evaluate/flags"
STREAM = "https://events.example.com/stream"
V1, V2, V3 = "a" * 64, "b" * 64, "c" * 64

READY = ProviderEvent.PROVIDER_READY
STALE = ProviderEvent.PROVIDER_STALE
CHANGED = ProviderEvent.PROVIDER_CONFIGURATION_CHANGED


def wait_for(predicate: Callable[[], bool], timeout: float = 5.0) -> None:
    deadline = time.monotonic() + timeout
    while not predicate():
        if time.monotonic() > deadline:
            raise AssertionError("condition not met")
        time.sleep(0.01)


def event(version: str) -> bytes:
    return f"data: {json.dumps({'type': 'refetchEvaluation', 'etag': version})}\n\n".encode()


class Stream(httpx.SyncByteStream):
    """An event stream that sends ``first``, then ``later`` once released, and stays open."""

    def __init__(self, first: list[bytes], later: list[bytes] | None = None, hold: bool = True) -> None:
        self.first = first
        self.later = later or []
        self.hold = hold
        self.release = threading.Event()
        self.closed = threading.Event()

    def __iter__(self) -> Iterator[bytes]:
        yield b": connected\n\n"
        yield from self.first
        if self.later:
            while not self.release.is_set() and not self.closed.is_set():
                time.sleep(0.01)
            if self.release.is_set():
                yield from self.later
        if self.hold:
            self.closed.wait(10)

    def close(self) -> None:
        self.closed.set()


def stream_response(stream: Stream) -> httpx.Response:
    return httpx.Response(200, headers={"content-type": "text/event-stream"}, stream=stream)


def record(provider: Any) -> list[ProviderEvent]:
    seen: list[ProviderEvent] = []
    provider.attach(lambda _provider, kind, _details: seen.append(kind))
    return seen


@pytest.fixture(autouse=True)
def fast_retries(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(client_provider_module, "_HINT_RETRY_DELAYS", (0.01,) * 5)
    monkeypatch.setattr(provider_module, "_EVENT_RETRY_DELAYS", (0.01,) * 5)
    monkeypatch.setattr(provider_module, "_PENDING_RETRY_INTERVAL", 0.05)


# ── Static-context (client) provider ─────────────────────────────────────────


def client_bulk(version: str, streams: bool = False) -> httpx.Response:
    body: dict[str, Any] = {
        "flags": [{"key": "f", "value": version, "variant": "v", "reason": "STATIC"}],
        "metadata": {"version": version},
    }
    if streams:
        body["eventStreams"] = [{"type": "sse", "url": f"{STREAM}?ticket=t"}]
    return httpx.Response(200, json=body, headers={"etag": f'"{version}"'})


@respx.mock
def test_client_keeps_hint_after_503_retries_run_out_and_applies_it_without_another_event() -> None:
    confirm = threading.Event()
    hinted: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        if request.url.params.get("flagConfigEtag") == V2:
            hinted.append(request)
            return client_bulk(V2) if confirm.is_set() else httpx.Response(503)
        return client_bulk(V1, streams=True)

    respx.post(BULK).mock(side_effect=handler)
    stream = respx.get(f"{STREAM}?ticket=t").mock(side_effect=lambda _request: stream_response(Stream([event(V2)])))
    provider = FlagshipClientProvider(endpoint=ENDPOINT, auth_token="t", retries=1, retry_delay=0.0)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        # Six attempts (two requests each) is where the bounded retries used to give up.
        wait_for(lambda: len(hinted) >= 16)
        assert seen == [STALE]
        assert provider.resolve_string_details("f", "").value == V1
        assert stream.call_count == 1

        confirm.set()
        wait_for(lambda: CHANGED in seen)
        assert provider.resolve_string_details("f", "").value == V2
        assert seen == [STALE, READY, CHANGED]
        assert stream.call_count == 1
        settled = len(hinted)
        time.sleep(0.15)
        assert len(hinted) == settled
    finally:
        provider.shutdown()


@respx.mock
def test_client_newer_event_supersedes_a_pending_hint() -> None:
    requested: list[str | None] = []

    def handler(request: httpx.Request) -> httpx.Response:
        version = request.url.params.get("flagConfigEtag")
        requested.append(version)
        if version == V2:
            return httpx.Response(503)
        return client_bulk(V3) if version == V3 else client_bulk(V1, streams=True)

    respx.post(BULK).mock(side_effect=handler)
    source = Stream([event(V2)], later=[event(V3)])
    respx.get(f"{STREAM}?ticket=t").mock(side_effect=lambda _request: stream_response(source))
    provider = FlagshipClientProvider(endpoint=ENDPOINT, auth_token="t", retries=0)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: requested.count(V2) >= 8)
        source.release.set()
        wait_for(lambda: CHANGED in seen)
        assert provider.resolve_string_details("f", "").value == V3
        assert seen == [STALE, READY, CHANGED]
        superseded = requested.count(V2)
        time.sleep(0.15)
        assert requested.count(V2) == superseded
    finally:
        provider.shutdown()


@respx.mock
def test_client_unhinted_rediscovery_does_not_pass_for_fresh_while_a_hint_is_pending() -> None:
    confirm = threading.Event()
    unhinted = 0

    def handler(request: httpx.Request) -> httpx.Response:
        nonlocal unhinted
        if request.url.params.get("flagConfigEtag") == V2:
            return client_bulk(V2) if confirm.is_set() else httpx.Response(503)
        unhinted += 1
        # The unhinted answer still lags behind the announced change.
        return client_bulk(V1, streams=True)

    respx.post(BULK).mock(side_effect=handler)
    # The stream announces the change and drops, so the provider rediscovers.
    stream = respx.get(f"{STREAM}?ticket=t").mock(
        side_effect=lambda _request: stream_response(
            Stream([event(V2)], hold=False) if stream.call_count <= 1 else Stream([])
        )
    )
    provider = FlagshipClientProvider(endpoint=ENDPOINT, auth_token="t", retries=0)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        # Wait for the stream that stays open: while it is down the provider is stale regardless.
        wait_for(lambda: unhinted >= 2 and provider._session is not None and provider._session.connected)
        wait_for(lambda: stream.call_count >= 3 and provider._session is not None and provider._session.connected)
        time.sleep(0.1)
        assert READY not in seen and CHANGED not in seen
        assert STALE in seen
        assert provider.resolve_string_details("f", "").value == V1

        confirm.set()
        wait_for(lambda: CHANGED in seen)
        assert provider.resolve_string_details("f", "").value == V2
        assert seen.index(READY) < seen.index(CHANGED)
    finally:
        provider.shutdown()


# ── Server provider, local evaluation ────────────────────────────────────────


def definitions(version: str, request: httpx.Request) -> httpx.Response:
    body: dict[str, Any] = {
        "flags": {
            "f": {
                "key": "f",
                "enabled": True,
                "default_variation": "only",
                "variations": {"only": version},
                "rules": [],
            }
        },
        "metadata": {"version": version},
    }
    if request.headers.get("flagship-event-stream") == "sse":
        body["eventStreams"] = [{"type": "sse", "url": f"{STREAM}?ticket=t"}]
    return httpx.Response(200, json=body, headers={"etag": version})


def local_provider(refresh_interval: float = 60) -> FlagshipServerProvider:
    return FlagshipServerProvider(
        endpoint=ENDPOINT,
        account_id="acct",
        auth_token="t",
        local_evaluation=True,
        configuration_events=True,
        refresh_interval=refresh_interval,
        retries=1,
        retry_delay=0.0,
    )


@respx.mock
def test_local_provider_keeps_hint_after_503_retries_run_out_and_polls_do_not_end_stale() -> None:
    confirm = threading.Event()
    hinted: list[httpx.Request] = []
    polls: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        if request.url.params.get("flagConfigEtag") == V2:
            hinted.append(request)
            return definitions(V2, request) if confirm.is_set() else httpx.Response(503)
        if request.headers.get("if-none-match"):
            polls.append(request)
            return httpx.Response(304)
        return definitions(V1, request)

    respx.get(url__regex=r".*/definitions.*").mock(side_effect=handler)
    stream = respx.get(f"{STREAM}?ticket=t").mock(side_effect=lambda _request: stream_response(Stream([event(V2)])))
    provider = local_provider(refresh_interval=0.05)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        # Five attempts (two requests each) exhaust the bounded retries; later ones are background retries.
        wait_for(lambda: len(hinted) >= 14)
        polled = len(polls)
        time.sleep(0.2)
        # Unhinted polls would get 304 from the lagging server and report READY with old flags.
        assert len(polls) == polled
        assert STALE in seen and READY not in seen and CHANGED not in seen
        assert provider.resolve_string_details("f", "").value == V1
        assert stream.call_count == 1

        confirm.set()
        wait_for(lambda: CHANGED in seen)
        assert provider.resolve_string_details("f", "").value == V2
        assert seen.index(READY) < seen.index(CHANGED)
        assert stream.call_count == 1
        wait_for(lambda: len(polls) > polled)
        settled = len(hinted)
        time.sleep(0.2)
        assert len(hinted) == settled
    finally:
        provider.shutdown()


@respx.mock
def test_local_provider_newer_event_supersedes_a_pending_hint() -> None:
    requested: list[str | None] = []

    def handler(request: httpx.Request) -> httpx.Response:
        version = request.url.params.get("flagConfigEtag")
        requested.append(version)
        if version == V2:
            return httpx.Response(503)
        return definitions(V3 if version == V3 else V1, request)

    respx.get(url__regex=r".*/definitions.*").mock(side_effect=handler)
    source = Stream([event(V2)], later=[event(V3)])
    respx.get(f"{STREAM}?ticket=t").mock(side_effect=lambda _request: stream_response(source))
    provider = local_provider()
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: requested.count(V2) >= 14)
        assert provider._pending_configuration_version == V2
        source.release.set()
        wait_for(lambda: CHANGED in seen)
        assert provider.resolve_string_details("f", "").value == V3
        assert provider._pending_configuration_version is None
        superseded = requested.count(V2)
        time.sleep(0.2)
        assert requested.count(V2) == superseded
    finally:
        provider.shutdown()


@respx.mock
def test_local_provider_reconnect_retries_the_pending_hint_instead_of_an_unhinted_catch_up() -> None:
    confirm = threading.Event()
    unhinted_after_event = 0
    announced = threading.Event()

    def handler(request: httpx.Request) -> httpx.Response:
        nonlocal unhinted_after_event
        if request.url.params.get("flagConfigEtag") == V2:
            announced.set()
            return definitions(V2, request) if confirm.is_set() else httpx.Response(503)
        if announced.is_set() and request.headers.get("flagship-event-stream") != "sse":
            unhinted_after_event += 1
        return definitions(V1, request)

    respx.get(url__regex=r".*/definitions.*").mock(side_effect=handler)
    stream = respx.get(f"{STREAM}?ticket=t").mock(
        side_effect=lambda _request: stream_response(
            Stream([event(V2)], hold=False) if stream.call_count <= 1 else Stream([])
        )
    )
    provider = local_provider()
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: stream.call_count >= 2, timeout=8)
        time.sleep(0.2)
        assert unhinted_after_event == 0
        assert STALE in seen and READY not in seen and CHANGED not in seen
        assert provider.resolve_string_details("f", "").value == V1

        confirm.set()
        wait_for(lambda: CHANGED in seen)
        assert provider.resolve_string_details("f", "").value == V2
    finally:
        provider.shutdown()


# ── Server provider, HTTP evaluation with a response cache ───────────────────


@respx.mock
async def test_remote_provider_drops_cached_values_and_retries_the_hint_for_sync_and_async_evaluation() -> None:
    confirm = threading.Event()
    hinted: list[httpx.Request] = []
    value = V1

    def bulk(request: httpx.Request) -> httpx.Response:
        if request.url.params.get("flagConfigEtag") == V2:
            hinted.append(request)
            return httpx.Response(200, json={"metadata": {"version": V2}}) if confirm.is_set() else httpx.Response(503)
        body: dict[str, Any] = {"metadata": {"version": V1}}
        if request.headers.get("flagship-event-stream") == "sse":
            body["eventStreams"] = [{"type": "sse", "url": f"{STREAM}?ticket=t"}]
        return httpx.Response(200, json=body)

    respx.post(BULK).mock(side_effect=bulk)
    evaluation = respx.get(url__regex=r".*/evaluate\?.*").mock(
        side_effect=lambda request: httpx.Response(
            200, json={"flagKey": request.url.params["flagKey"], "value": value, "reason": "STATIC"}
        )
    )
    source = Stream([], later=[event(V2)])
    stream = respx.get(f"{STREAM}?ticket=t").mock(side_effect=lambda _request: stream_response(source))
    provider = FlagshipServerProvider(
        endpoint=ENDPOINT, auth_token="t", cache_ttl=60, configuration_events=True, retries=1, retry_delay=0.0
    )
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: stream.call_count >= 1)
        assert provider.resolve_string_details("sync", "").value == V1
        assert (await provider.resolve_string_details_async("async", "")).value == V1
        assert provider.resolve_string_details("sync", "").reason == Reason.CACHED
        assert (await provider.resolve_string_details_async("async", "")).reason == Reason.CACHED
        assert evaluation.call_count == 2

        value = V2
        source.release.set()
        wait_for(lambda: len(hinted) >= 14)
        # The change is unconfirmed: nothing cached before it may be served as current.
        assert STALE in seen and CHANGED not in seen and READY not in seen
        sync_details = provider.resolve_string_details("sync", "")
        async_details = await provider.resolve_string_details_async("async", "")
        assert (sync_details.value, sync_details.reason) == (V2, Reason.STATIC)
        assert (async_details.value, async_details.reason) == (V2, Reason.STATIC)
        assert stream.call_count == 1

        confirm.set()
        wait_for(lambda: CHANGED in seen)
        assert seen.index(READY) < seen.index(CHANGED)
        assert seen.count(CHANGED) == 1
        assert provider._pending_configuration_version is None
        settled = len(hinted)
        time.sleep(0.2)
        assert len(hinted) == settled
    finally:
        provider.shutdown()
