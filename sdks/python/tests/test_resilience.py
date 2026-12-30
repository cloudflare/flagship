"""How both providers keep serving flags, report their state, and recover when requests or streams fail."""

import itertools
import json
import queue
import socket
import threading
import time
from collections.abc import Callable, Iterator
from typing import Any

import httpx
import pytest
import respx
from openfeature import api
from openfeature.evaluation_context import EvaluationContext
from openfeature.event import ProviderEvent
from openfeature.exception import GeneralError, OpenFeatureError
from openfeature.provider import ProviderStatus

import flagship.client_provider as client_provider_module
import flagship.provider as provider_module
from flagship import FlagshipClientProvider, FlagshipServerProvider
from flagship.client import FlagshipClient
from flagship.sse import close_stream, settles_change

ENDPOINT = "https://api.example.com/v1/acct/apps/app/evaluate"
BULK = "https://api.example.com/v1/acct/apps/app/ofrep/v1/evaluate/flags"
STREAM = "https://events.example.com/stream"
STREAMS = [{"type": "sse", "url": STREAM}]

READY = ProviderEvent.PROVIDER_READY
STALE = ProviderEvent.PROVIDER_STALE
ERROR = ProviderEvent.PROVIDER_ERROR
CHANGED = ProviderEvent.PROVIDER_CONFIGURATION_CHANGED


def wait_for(predicate: Callable[[], bool], timeout: float = 5.0) -> None:
    deadline = time.monotonic() + timeout
    while not predicate():
        if time.monotonic() > deadline:
            raise AssertionError("condition not met")
        time.sleep(0.005)


def record(provider: Any) -> list[ProviderEvent]:
    seen: list[ProviderEvent] = []
    provider.attach(lambda _provider, kind, _details: seen.append(kind))
    return seen


class Stream(httpx.SyncByteStream):
    """Sends ``events``, then stays open until ``end`` is called, or until closed unless ``deaf``."""

    def __init__(self, events: list[str] | None = None, *, hold: bool = True, deaf: bool = False) -> None:
        self.events = events or []
        self.deaf = deaf
        self.done = threading.Event()
        if not hold:
            self.done.set()

    def __iter__(self) -> Iterator[bytes]:
        yield b": connected\n\n"
        for etag in self.events:
            yield f"data: {json.dumps({'type': 'refetchEvaluation', 'etag': etag})}\n\n".encode()
        self.done.wait(10)

    def end(self) -> None:
        self.done.set()

    def close(self) -> None:
        if not self.deaf:
            self.done.set()


def sse(stream: Stream) -> httpx.Response:
    return httpx.Response(200, headers={"content-type": "text/event-stream"}, stream=stream)


def bulk(
    value: Any = "v1", *, version: str | None = "v1", etag: str | None = '"e1"', streams: bool = True
) -> httpx.Response:
    body: dict[str, Any] = {"flags": [{"key": "f", "value": value, "variant": "v", "reason": "STATIC"}]}
    if version is not None:
        body["metadata"] = {"version": version}
    if streams:
        body["eventStreams"] = STREAMS
    return httpx.Response(200, json=body, headers={"etag": etag} if etag else {})


def definitions(version: str, request: httpx.Request) -> httpx.Response:
    flag = {"key": "f", "enabled": True, "default_variation": "only", "variations": {"only": version}, "rules": []}
    body: dict[str, Any] = {"flags": {"f": flag}, "metadata": {"version": version}}
    if request.headers.get("flagship-event-stream") == "sse":
        body["eventStreams"] = STREAMS
    return httpx.Response(200, json=body, headers={"etag": f'"{version}"'})


def local_provider(**options: Any) -> FlagshipServerProvider:
    options = {"local_evaluation": True, "configuration_events": True, "refresh_interval": 60, **options}
    return FlagshipServerProvider(endpoint=ENDPOINT, account_id="acct", auth_token="t", retries=0, **options)


def client_provider(**options: Any) -> FlagshipClientProvider:
    return FlagshipClientProvider(endpoint=ENDPOINT, auth_token="t", retries=0, **options)


@pytest.fixture(autouse=True)
def fast_timers(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(client_provider_module, "_RECONNECT_DELAY", 0.01)
    monkeypatch.setattr(client_provider_module, "_MIN_POLL_INTERVAL", 0.0)
    monkeypatch.setattr(provider_module, "_RECONNECT_DELAY", 0.01)


# ── Local definitions survive refused requests ───────────────────────────────


@pytest.mark.parametrize("status", [401, 403, 404])
@respx.mock
def test_a_refused_timer_refresh_keeps_the_definitions_goes_stale_and_recovers(status: int) -> None:
    refused = False

    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(status) if refused else definitions("v1", request)

    route = respx.get(url__regex=r".*/definitions.*").mock(side_effect=handler)
    provider = local_provider(configuration_events=False, refresh_interval=0.02)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        refused = True
        wait_for(lambda: STALE in seen)
        before = route.call_count
        wait_for(lambda: route.call_count >= before + 3)
        assert seen == [STALE]
        assert provider.resolve_string_details("f", "").value == "v1"
        refused = False
        wait_for(lambda: len(seen) == 2)
        assert seen == [STALE, READY]
    finally:
        provider.shutdown()


@pytest.mark.parametrize("status", [401, 403, 404])
@respx.mock
def test_a_refused_event_refresh_keeps_the_definitions_and_goes_stale(
    status: int, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(provider_module, "_EVENT_RETRY_DELAYS", (0.01,) * 5)
    refused = threading.Event()

    def handler(request: httpx.Request) -> httpx.Response:
        if request.url.params.get("flagConfigEtag"):
            refused.set()
        return httpx.Response(status) if refused.is_set() else definitions("v1", request)

    respx.get(url__regex=r".*/definitions.*").mock(side_effect=handler)
    respx.get(STREAM).mock(side_effect=lambda _request: sse(Stream(["v2"])))
    provider = local_provider()
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: STALE in seen)
        time.sleep(0.1)
        assert seen == [STALE]
        assert provider.resolve_string_details("f", "").value == "v1"
    finally:
        provider.shutdown()


@pytest.mark.parametrize("status", [401, 403])
@respx.mock
def test_a_refused_stream_url_keeps_the_definitions_and_goes_stale(status: int) -> None:
    respx.get(url__regex=r".*/definitions.*").mock(side_effect=lambda request: definitions("v1", request))
    healthy = False
    stream = respx.get(STREAM).mock(side_effect=lambda _r: sse(Stream()) if healthy else httpx.Response(status))
    provider = local_provider()
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: stream.call_count >= 3)
        assert seen == [STALE]
        assert provider.resolve_string_details("f", "").value == "v1"
        healthy = True
        wait_for(lambda: READY in seen)
        assert seen == [STALE, READY]
    finally:
        provider.shutdown()


@pytest.mark.parametrize("status", [401, 403, 404])
@respx.mock
def test_a_refused_first_load_still_fails_with_an_openfeature_error(status: int) -> None:
    respx.get(url__regex=r".*/definitions.*").mock(return_value=httpx.Response(status))
    provider = local_provider()
    with pytest.raises(Exception) as raised:
        provider.initialize(EvaluationContext())
    if status != 404:
        assert isinstance(raised.value, GeneralError)
    assert provider._snapshot is None
    provider.shutdown()


@pytest.mark.parametrize("status", [401, 403])
@respx.mock
def test_fetch_definitions_raises_general_error_when_not_authorized(status: int) -> None:
    route = respx.get(url__regex=r".*/definitions.*").mock(return_value=httpx.Response(status))
    client = FlagshipClient(endpoint=ENDPOINT, auth_token="t", retries=2, retry_delay=0.0)
    with pytest.raises(GeneralError, match="not authorized"):
        client.fetch_definitions()
    # Still never retried.
    assert route.call_count == 1
    client.close()


@respx.mock
def test_definitions_polls_do_not_alternate_with_stream_failures() -> None:
    route = respx.get(url__regex=r".*/definitions.*").mock(side_effect=lambda request: definitions("v1", request))
    stream = respx.get(STREAM).mock(return_value=httpx.Response(503))
    provider = local_provider(refresh_interval=0.02)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: stream.call_count >= 5 and route.call_count >= 20)
        assert provider.change_detection.fallback is True
        # The timer keeps the definitions current while the stream is unavailable.
        assert seen in ([STALE, READY], [STALE, READY, STALE, READY])
    finally:
        provider.shutdown()


# ── Change events ────────────────────────────────────────────────────────────


@pytest.mark.parametrize("local", [True, False])
@respx.mock
def test_a_newer_version_than_the_announced_one_settles_the_event(local: bool, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(provider_module, "_EVENT_RETRY_DELAYS", (0.01,) * 5)
    hinted: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        if request.url.params.get("flagConfigEtag") == "v2":
            hinted.append(request)
        version = "v3" if hinted else "v1"
        return definitions(version, request) if local else bulk(version, version=version)

    respx.get(url__regex=r".*/definitions.*").mock(side_effect=handler)
    respx.post(BULK).mock(side_effect=handler)
    respx.get(STREAM).mock(side_effect=lambda _request: sse(Stream(["v2"])))
    provider = local_provider(local_evaluation=local)
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: bool(hinted) and CHANGED in seen)
        time.sleep(0.2)
        # v3 replaced v2 before it was fetched, so there is nothing left to wait for.
        assert len(hinted) == 1
        assert provider._pending_configuration_version is None
        assert STALE not in seen
        if local:
            assert seen == [CHANGED]
            assert provider.resolve_string_details("f", "").value == "v3"
    finally:
        provider.shutdown()


@respx.mock
def test_client_a_newer_version_than_the_announced_one_settles_the_event(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(client_provider_module, "_HINT_RETRY_DELAYS", (0.01,) * 5)
    hinted: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        if request.url.params.get("flagConfigEtag") == "v2":
            hinted.append(request)
            # The first attempt is not answered, which says nothing about the change.
            return httpx.Response(503) if len(hinted) == 1 else bulk("v3", version="v3", etag='"e3"')
        return bulk()

    respx.post(BULK).mock(side_effect=handler)
    respx.get(STREAM).mock(side_effect=lambda _request: sse(Stream(["v2"])))
    provider = client_provider()
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: CHANGED in seen)
        time.sleep(0.2)
        assert len(hinted) == 2
        assert provider._pending_hint is None
        assert provider.resolve_string_details("f", "").value == "v3"
        assert seen == [STALE, READY, CHANGED]
    finally:
        provider.shutdown()


@pytest.mark.parametrize("kind", ["client", "local", "remote"])
@respx.mock
def test_an_unchanged_version_is_retried_a_bounded_number_of_times(kind: str, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(client_provider_module, "_HINT_RETRY_DELAYS", (0.01,) * 2)
    monkeypatch.setattr(provider_module, "_EVENT_RETRY_DELAYS", (0.01,) * 3)
    hinted: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        if request.url.params.get("flagConfigEtag") == "v2":
            hinted.append(request)
        return definitions("v1", request) if kind == "local" else bulk()

    respx.get(url__regex=r".*/definitions.*").mock(side_effect=handler)
    respx.post(BULK).mock(side_effect=handler)
    connections = itertools.count()
    respx.get(STREAM).mock(side_effect=lambda _r: sse(Stream(["v2"] if next(connections) == 0 else [])))
    provider: Any = client_provider() if kind == "client" else local_provider(local_evaluation=kind == "local")
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: len(hinted) >= 3)
        time.sleep(0.2)
        assert len(hinted) == 3
        pending = provider._pending_hint if kind == "client" else provider._pending_configuration_version
        assert pending is None
    finally:
        provider.shutdown()


@respx.mock
def test_a_newer_version_than_the_announced_one_clears_the_response_cache() -> None:
    value = "v1"

    def handler(request: httpx.Request) -> httpx.Response:
        nonlocal value
        if request.url.params.get("flagConfigEtag") == "v2":
            value = "v3"
        return bulk(version=value)

    respx.post(BULK).mock(side_effect=handler)
    respx.get(url__regex=r".*/evaluate\?.*").mock(
        side_effect=lambda _r: httpx.Response(200, json={"flagKey": "f", "value": value, "reason": "STATIC"})
    )
    announce = threading.Event()

    class Announced(Stream):
        def __iter__(self) -> Iterator[bytes]:
            yield b": connected\n\n"
            announce.wait(5)
            yield from super().__iter__()

    respx.get(STREAM).mock(side_effect=lambda _request: sse(Announced(["v2"])))
    provider = FlagshipServerProvider(
        endpoint=ENDPOINT, auth_token="t", cache_ttl=60, configuration_events=True, retries=0
    )
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: provider.change_detection.mode == "stream")
        assert provider.resolve_string_details("f", "").value == "v1"
        seen.clear()
        announce.set()
        wait_for(lambda: CHANGED in seen, timeout=2)
        assert provider.resolve_string_details("f", "").value == "v3"
    finally:
        announce.set()
        provider.shutdown()


@pytest.mark.parametrize("status", [401, 403])
@respx.mock
def test_a_refused_hint_does_not_stop_the_refresh_timer(status: int) -> None:
    refused = threading.Event()

    def handler(request: httpx.Request) -> httpx.Response:
        if request.url.params.get("flagConfigEtag"):
            refused.set()
            return httpx.Response(status)
        return definitions("v2" if refused.is_set() else "v1", request)

    respx.get(url__regex=r".*/definitions.*").mock(side_effect=handler)
    connections = itertools.count()
    # The stream works once and can't be reopened, so only the timer can pick up the change.
    respx.get(STREAM).mock(
        side_effect=lambda _r: sse(Stream(["v2"])) if next(connections) == 0 else httpx.Response(503)
    )
    provider = local_provider(refresh_interval=0.05)
    try:
        provider.initialize(EvaluationContext())
        wait_for(refused.is_set)
        wait_for(lambda: provider.resolve_string_details("f", "").value == "v2")
        assert provider._pending_configuration_version is None
    finally:
        provider.shutdown()


@pytest.mark.parametrize(
    ("version", "etag", "settled"),
    [
        (None, '"e2"', True),
        ("other", '"abc"', True),
        ("other", 'W/"abc"', True),
        ("abc", '"e2"', True),
        ("other", '"e2"', False),
    ],
)
def test_which_responses_settle_a_change(version: str | None, etag: str, settled: bool) -> None:
    assert settles_change('"abc"', version, etag) is settled
    assert settles_change("abc", version, etag) is settled
    # A version that differs from the one in use before settles it; that same version does not.
    assert settles_change("abc", version, etag, "before") is True
    assert settles_change("abc", version, etag, "other") is settled


@pytest.mark.parametrize(("version", "etag"), [(None, '"e2"'), ("numbered-2", '"abc"')])
@respx.mock
def test_an_event_from_a_generic_ofrep_server_costs_one_request(
    version: str | None, etag: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(client_provider_module, "_HINT_RETRY_DELAYS", (0.01,) * 5)
    hinted: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        if request.url.params.get("flagConfigEtag"):
            hinted.append(request)
            return bulk("v2", version=version, etag=etag)
        return bulk(version=version and "numbered-1")

    respx.post(BULK).mock(side_effect=handler)
    respx.get(STREAM).mock(side_effect=lambda _request: sse(Stream(['"abc"'])))
    provider = client_provider()
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: CHANGED in seen)
        time.sleep(0.2)
        assert len(hinted) == 1
        assert provider._pending_hint is None
        assert seen == [CHANGED]
    finally:
        provider.shutdown()


# ── Reconnect delay ──────────────────────────────────────────────────────────


class Waits(threading.Event):
    """A stop event that records timed waits and lets each one end almost at once."""

    def __init__(self) -> None:
        super().__init__()
        self.recorded: list[float] = []

    def wait(self, timeout: float | None = None) -> bool:
        if timeout is None:
            return super().wait()
        self.recorded.append(timeout)
        return super().wait(0.002)


@pytest.mark.parametrize(("events", "stable", "grows"), [([], 10.0, True), (["v1"], 10.0, False), ([], 0.0, False)])
@respx.mock
def test_server_reconnect_delay_starts_over_only_after_a_useful_stream(
    events: list[str], stable: float, grows: bool, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(provider_module, "_STABLE_STREAM_SECONDS", stable)
    monkeypatch.setattr(provider_module.random, "random", lambda: 0.5)
    respx.get(url__regex=r".*/definitions.*").mock(side_effect=lambda request: definitions("v1", request))
    respx.get(STREAM).mock(side_effect=lambda _request: sse(Stream(events, hold=False)))
    provider = local_provider(configuration_events=False)
    try:
        provider.initialize(EvaluationContext())
        stop = Waits()
        thread = threading.Thread(target=provider._event_loop, args=(provider._epoch, stop), daemon=True)
        thread.start()
        wait_for(lambda: len(stop.recorded) >= 5)
        stop.set()
        thread.join(5)
        expected = [0.01, 0.02, 0.04, 0.08] if grows else [0.01] * 4
        assert stop.recorded[:4] == pytest.approx(expected)
    finally:
        provider.shutdown()


@pytest.mark.parametrize(("events", "stable", "grows"), [([], 10.0, True), (["v1"], 10.0, False), ([], 0.0, False)])
@respx.mock
def test_client_reconnect_delay_starts_over_only_after_a_useful_stream(
    events: list[str], stable: float, grows: bool, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(client_provider_module, "_STABLE_STREAM_SECONDS", stable)
    monkeypatch.setattr(client_provider_module.random, "random", lambda: 0.5)
    respx.post(BULK).mock(side_effect=lambda _request: bulk())
    respx.get(STREAM).mock(side_effect=lambda _request: sse(Stream(events, hold=False)))
    provider = client_provider(change_detection="none")
    try:
        provider.initialize(EvaluationContext())
        session = client_provider_module._StreamSession(provider, provider._epoch, provider._stop, STREAMS)
        waits = Waits()
        session._retry_now = waits
        thread = threading.Thread(target=session.run, daemon=True)
        thread.start()
        wait_for(lambda: len(waits.recorded) >= 5)
        provider._stop.set()
        thread.join(5)
        expected = [0.01, 0.02, 0.04, 0.08] if grows else [0.01] * 4
        assert waits.recorded[:4] == pytest.approx(expected)
    finally:
        provider.shutdown()


# ── Provider state while a stream is down, and after identify() ──────────────


@pytest.mark.parametrize("failure", ["refused", "unadvertised"])
@respx.mock
def test_client_stays_stale_until_a_stream_is_connected(failure: str) -> None:
    down = False
    route = respx.post(BULK).mock(side_effect=lambda _r: bulk(streams=not (down and failure == "unadvertised")))
    first = Stream()
    connections = itertools.count()

    def connect(_request: httpx.Request) -> httpx.Response:
        if down:
            return httpx.Response(503)
        return sse(first if next(connections) == 0 else Stream())

    respx.get(STREAM).mock(side_effect=connect)
    provider = client_provider()
    seen = record(provider)
    try:
        provider.initialize(EvaluationContext())
        wait_for(lambda: provider._session is not None and provider._session.connected)
        down = True
        first.end()
        wait_for(lambda: route.call_count >= 6)
        # Every rediscovery succeeded, and none of them made the provider ready.
        assert seen == [STALE]
        down = False
        wait_for(lambda: READY in seen)
        assert seen == [STALE, READY]
        assert provider._session is not None and provider._session.connected
    finally:
        provider.shutdown()


@pytest.mark.parametrize(("failure", "status"), [(401, ProviderStatus.FATAL), (503, ProviderStatus.STALE)])
@respx.mock
def test_identify_makes_a_failed_provider_ready_again(failure: int, status: ProviderStatus) -> None:
    healthy = True
    respx.post(BULK).mock(side_effect=lambda _r: bulk(True, streams=False) if healthy else httpx.Response(failure))
    provider = client_provider(change_detection="polling", poll_interval=0.02)
    try:
        api.set_provider_and_wait(provider, "identify-recovers")
        client = api.get_client("identify-recovers")
        healthy = False
        wait_for(lambda: client.get_provider_status() == status)
        # One that fails changes nothing, and does not make the next one forget.
        with pytest.raises(Exception):
            provider.identify(EvaluationContext(targeting_key="b"))
        healthy = True
        provider.identify(EvaluationContext(targeting_key="c"))
        assert client.get_provider_status() == ProviderStatus.READY
        assert client.get_boolean_value("f", False) is True
    finally:
        api.clear_providers()


@pytest.mark.parametrize("failure", [400, 500])
@respx.mock
def test_identify_after_a_failed_initialize_reports_ready_once(failure: int) -> None:
    responses = iter([httpx.Response(failure), bulk(streams=False), bulk(streams=False)])
    respx.post(BULK).mock(side_effect=lambda _request: next(responses))
    provider = client_provider(change_detection="none")
    seen = record(provider)
    with pytest.raises(GeneralError):
        provider.initialize(EvaluationContext(targeting_key="a"))
    provider.identify(EvaluationContext(targeting_key="b"))
    assert seen == [READY, CHANGED]
    provider.identify(EvaluationContext(targeting_key="c"))
    assert seen.count(READY) == 1
    provider.shutdown()


# ── Public polling ───────────────────────────────────────────────────────────


@respx.mock
def test_a_retry_after_does_not_make_an_app_without_public_flags_poll_in_a_loop() -> None:
    responses = iter(
        [
            httpx.Response(401),
            httpx.Response(429, headers={"Retry-After": "0"}),
            httpx.Response(401),
        ]
    )
    respx.post(url__regex=r".*/public/ofrep/.*").mock(side_effect=lambda _request: next(responses))
    provider = FlagshipClientProvider(app_id="app", account_id="acct", retries=0)
    try:
        with pytest.raises(GeneralError):
            provider.initialize(EvaluationContext())
        provider._stream_fallback = "polling"
        provider._poll(provider._epoch)
        assert provider._next_poll_delay() == 0.0
        provider._poll(provider._epoch)
        delay = provider._next_poll_delay()
        assert delay is not None and delay >= 120.0
    finally:
        provider.shutdown()


# ── Closing streams ──────────────────────────────────────────────────────────


def test_close_stream_wakes_a_reader_blocked_on_the_socket() -> None:
    ours, theirs = socket.socketpair()
    received: queue.Queue[bytes] = queue.Queue()
    reader = threading.Thread(target=lambda: received.put(ours.recv(1)), daemon=True)

    class NetworkStream:
        def get_extra_info(self, name: str) -> Any:
            return ours if name == "socket" else None

    # Closing the response alone does not touch the socket here, as on platforms
    # where closing a socket leaves a blocked recv() asleep.
    response = httpx.Response(200, extensions={"network_stream": NetworkStream()}, stream=Stream())
    reader.start()
    time.sleep(0.05)
    try:
        close_stream(response)
        assert received.get(timeout=2) == b""
        assert response.is_closed
    finally:
        theirs.close()
        reader.join(2)
        ours.close()


@respx.mock
def test_a_reader_that_outlives_its_session_does_not_end_the_next_stream(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(client_provider_module, "_JOIN_TIMEOUT", 0.05)
    respx.post(BULK).mock(side_effect=lambda _request: bulk())
    leaked = Stream(deaf=True)
    connections = itertools.count()
    stream = respx.get(STREAM).mock(side_effect=lambda _r: sse(leaked if next(connections) == 0 else Stream()))
    provider = client_provider(inactivity_delay=0.01)
    try:
        provider.initialize(EvaluationContext())
        session = provider._session
        assert session is not None
        wait_for(lambda: session.connected)
        provider.pause()
        wait_for(lambda: not session.connected)
        provider.resume()
        wait_for(lambda: session.connected)
        leaked.end()
        time.sleep(0.2)
        assert session.connected
        assert stream.call_count == 2
    finally:
        leaked.end()
        provider.shutdown()


# ── Failed loads, rejected contexts and closed connections ───────────────────


@pytest.mark.parametrize("failure", [503, 404, "network"])
@pytest.mark.parametrize("load", ["initialize", "identify"])
@pytest.mark.parametrize("options", [{"change_detection": "polling"}, {"stream_fallback": "polling"}])
@respx.mock
def test_polling_recovers_a_load_that_failed(options: dict[str, Any], load: str, failure: int | str) -> None:
    failing = load == "initialize"

    def handler(_request: httpx.Request) -> httpx.Response:
        if not failing:
            return bulk()
        if isinstance(failure, int):
            return httpx.Response(failure)
        raise httpx.ConnectError("unreachable")

    route = respx.post(BULK).mock(side_effect=handler)
    respx.get(STREAM).mock(side_effect=lambda _request: sse(Stream()))
    provider = client_provider(poll_interval=0.02, **options)
    seen = record(provider)
    try:
        if load == "identify":
            provider.initialize(EvaluationContext())
            failing = True
        with pytest.raises(OpenFeatureError):
            getattr(provider, load)(EvaluationContext(targeting_key="user-1"))
        calls = route.call_count
        assert provider.change_detection.mode == "polling"
        wait_for(lambda: route.call_count >= calls + 2)
        assert READY not in seen

        failing = False
        wait_for(lambda: CHANGED in seen)
        assert seen == [READY, CHANGED]
        assert provider.resolve_string_details("f", "").value == "v1"
        assert json.loads(route.calls.last.request.content)["context"] == {"targetingKey": "user-1"}
        if "stream_fallback" in options:
            wait_for(lambda: provider.change_detection.mode == "stream")
    finally:
        provider.shutdown()


@pytest.mark.parametrize("status", [400, 401, 403])
@respx.mock
def test_polling_does_not_repeat_a_load_the_server_rejected(status: int) -> None:
    route = respx.post(BULK).mock(return_value=httpx.Response(status))
    provider = client_provider(change_detection="polling", poll_interval=0.02)
    try:
        with pytest.raises(OpenFeatureError):
            provider.initialize(EvaluationContext())
        time.sleep(0.1)
        assert route.call_count == 1
    finally:
        provider.shutdown()


@respx.mock
def test_a_load_that_failed_reports_the_missing_stream_once_it_succeeds() -> None:
    failing = True
    respx.post(BULK).mock(side_effect=lambda _r: httpx.Response(503) if failing else bulk(streams=False))
    provider = client_provider(stream_fallback="polling", poll_interval=0.02)
    try:
        with pytest.raises(GeneralError):
            provider.initialize(EvaluationContext())
        assert provider.change_detection.reason == "evaluation failed"
        failing = False
        wait_for(lambda: provider.change_detection.reason == "no event stream advertised")
        assert provider.change_detection.mode == "polling"
    finally:
        provider.shutdown()


@respx.mock
def test_resume_does_not_repeat_a_rejected_context() -> None:
    rejected = False
    public = "https://api.cloudflare.com/client/v4/accounts/acct/flagship/apps/app/public/ofrep/v1/evaluate/flags"
    route = respx.post(public).mock(side_effect=lambda _r: httpx.Response(400) if rejected else bulk(streams=False))
    provider = FlagshipClientProvider(app_id="app", account_id="acct", retries=0)
    try:
        provider.initialize(EvaluationContext())
        rejected = True
        provider.resume()
        assert route.call_count == 2
        provider.resume()
        assert route.call_count == 2

        rejected = False
        provider.identify(EvaluationContext(targeting_key="user-2"))
        assert provider.resolve_string_details("f", "").value == "v1"
        provider.resume()
        assert route.call_count == 4
    finally:
        provider.shutdown()


@respx.mock
def test_shutdown_closes_connections_and_the_client_provider_can_start_again() -> None:
    respx.post(BULK).mock(side_effect=lambda _request: bulk())
    respx.get(STREAM).mock(side_effect=lambda _request: sse(Stream()))
    provider = client_provider()
    for _ in range(2):
        provider.initialize(EvaluationContext())
        assert provider.resolve_string_details("f", "").value == "v1"
        wait_for(lambda: provider._session is not None and provider._session.connected)
        provider.shutdown()
        assert provider._client._sync_client.is_closed


@pytest.mark.parametrize("local", [True, False])
@respx.mock
def test_the_server_provider_can_start_again_after_shutdown(local: bool) -> None:
    respx.get(url__regex=r".*/definitions.*").mock(side_effect=lambda request: definitions("v1", request))
    respx.get(url__regex=r".*/evaluate\?.*").mock(
        return_value=httpx.Response(200, json={"flagKey": "f", "value": "v1", "reason": "STATIC"})
    )
    provider = local_provider(local_evaluation=local, configuration_events=False)
    for _ in range(2):
        provider.initialize(EvaluationContext())
        assert provider.resolve_string_details("f", "").value == "v1"
        provider.shutdown()
        assert provider._client._sync_client.is_closed


@respx.mock
async def test_shutdown_async_closes_both_transports_and_the_provider_can_start_again() -> None:
    respx.get(url__regex=r".*/definitions.*").mock(side_effect=lambda request: definitions("v1", request))
    provider = local_provider(configuration_events=False)
    for _ in range(2):
        provider.initialize(EvaluationContext())
        assert (await provider.resolve_string_details_async("f", "")).value == "v1"
        await provider.shutdown_async()
        assert provider._client._sync_client.is_closed
        assert provider._client._async_client.is_closed
